use crate::message::Message;
use crate::node::Node;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError, TrySendError};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Created,
    Running,
    Stopped,
    Crashed,
}

impl State {
    fn from_u8(v: u8) -> State {
        match v {
            0 => State::Created,
            1 => State::Running,
            2 => State::Stopped,
            _ => State::Crashed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliverError {
    Full,
    NotRunning,
    RateLimited,
    TooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub inbox_capacity: usize,
    pub max_msgs_per_sec: u32,
    pub max_message_bytes: usize,
    pub poll_interval: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            inbox_capacity: 256,
            max_msgs_per_sec: 1000,
            max_message_bytes: 1_048_576,
            poll_interval: Duration::from_millis(50),
        }
    }
}

#[derive(Debug, Default)]
struct Stats {
    received: AtomicU64,
    refused_full: AtomicU64,
    refused_rate: AtomicU64,
    refused_size: AtomicU64,
    handled: AtomicU64,
    sent: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StatsSnapshot {
    pub received: u64,
    pub refused_full: u64,
    pub refused_rate: u64,
    pub refused_size: u64,
    pub handled: u64,
    pub sent: u64,
}

// fenêtre d'une seconde pour limiter le débit des messages acceptés
struct RateWindow {
    start: Instant,
    count: u32,
}

pub struct Machine {
    pub id: u32,
    pub addr: String,
    limits: Limits,
    state: Arc<AtomicU8>,
    stop: Arc<AtomicBool>,
    inbox_tx: SyncSender<(String, Message)>,
    outbox_rx: Receiver<(String, Message)>,
    stats: Arc<Stats>,
    rate: Mutex<RateWindow>,
    handle: Option<JoinHandle<()>>,
}

impl Machine {
    pub fn spawn(mut node: Node, limits: Limits) -> Machine {
        let id = node.id;
        let addr = node.addr.clone();

        let state = Arc::new(AtomicU8::new(State::Created as u8));
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Stats::default());
        let (inbox_tx, inbox_rx) = mpsc::sync_channel::<(String, Message)>(limits.inbox_capacity);
        let (outbox_tx, outbox_rx) = mpsc::channel::<(String, Message)>();

        let state_t = Arc::clone(&state);
        let stop_t = Arc::clone(&stop);
        let stats_t = Arc::clone(&stats);
        let poll = limits.poll_interval;

        let handle = thread::Builder::new()
            .name(format!("machine-{}", id))
            .spawn(move || {
                state_t.store(State::Running as u8, Ordering::SeqCst);
                let mut final_state = State::Stopped;
                loop {
                    if stop_t.load(Ordering::SeqCst) {
                        break;
                    }
                    match inbox_rx.recv_timeout(poll) {
                        Ok((from, msg)) => {
                            // une panique du nœud ne doit pas laisser l'état à Running
                            let result = panic::catch_unwind(AssertUnwindSafe(|| {
                                node.handle_message(msg, &from)
                            }));
                            let out = match result {
                                Ok(out) => out,
                                Err(_) => {
                                    final_state = State::Crashed;
                                    break;
                                }
                            };
                            stats_t.handled.fetch_add(1, Ordering::SeqCst);
                            let mut outbox_closed = false;
                            for (dest, m) in out {
                                if outbox_tx.send((dest, m)).is_err() {
                                    outbox_closed = true;
                                    break;
                                }
                                stats_t.sent.fetch_add(1, Ordering::SeqCst);
                            }
                            if outbox_closed {
                                break;
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                state_t.store(final_state as u8, Ordering::SeqCst);
            })
            .expect("could not start the machine thread");

        Machine {
            id,
            addr,
            limits,
            state,
            stop,
            inbox_tx,
            outbox_rx,
            stats,
            rate: Mutex::new(RateWindow {
                start: Instant::now(),
                count: 0,
            }),
            handle: Some(handle),
        }
    }

    pub fn state(&self) -> State {
        State::from_u8(self.state.load(Ordering::SeqCst))
    }

    pub fn stats(&self) -> StatsSnapshot {
        let s = &self.stats;
        StatsSnapshot {
            received: s.received.load(Ordering::SeqCst),
            refused_full: s.refused_full.load(Ordering::SeqCst),
            refused_rate: s.refused_rate.load(Ordering::SeqCst),
            refused_size: s.refused_size.load(Ordering::SeqCst),
            handled: s.handled.load(Ordering::SeqCst),
            sent: s.sent.load(Ordering::SeqCst),
        }
    }

    pub fn deliver(&self, from: String, message: Message) -> Result<(), DeliverError> {
        if matches!(self.state(), State::Stopped | State::Crashed) {
            return Err(DeliverError::NotRunning);
        }
        if message.encode().len() > self.limits.max_message_bytes {
            self.stats.refused_size.fetch_add(1, Ordering::SeqCst);
            return Err(DeliverError::TooLarge);
        }
        // on réserve une place dans la fenêtre, rendue si la boîte est pleine
        {
            let mut rate = self.rate.lock().unwrap();
            if rate.start.elapsed() >= Duration::from_secs(1) {
                rate.start = Instant::now();
                rate.count = 0;
            }
            if rate.count >= self.limits.max_msgs_per_sec {
                self.stats.refused_rate.fetch_add(1, Ordering::SeqCst);
                return Err(DeliverError::RateLimited);
            }
            rate.count += 1;
        }
        let release = || {
            let mut rate = self.rate.lock().unwrap();
            rate.count = rate.count.saturating_sub(1);
        };
        match self.inbox_tx.try_send((from, message)) {
            Ok(()) => {
                self.stats.received.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            Err(TrySendError::Full(_)) => {
                release();
                self.stats.refused_full.fetch_add(1, Ordering::SeqCst);
                Err(DeliverError::Full)
            }
            Err(TrySendError::Disconnected(_)) => {
                release();
                Err(DeliverError::NotRunning)
            }
        }
    }

    // un message que le nœud veut envoyer, s'il y en a un
    pub fn try_recv_outgoing(&self) -> Option<(String, Message)> {
        match self.outbox_rx.try_recv() {
            Ok(m) => Some(m),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => None,
        }
    }

    // vide la boîte d'envoi : à appeler régulièrement, sinon elle grossit sans fin
    pub fn drain_outgoing(&self) -> Vec<(String, Message)> {
        self.outbox_rx.try_iter().collect()
    }

    // arrête le thread et attend sa fin ; sans effet la deuxième fois
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet::{Transaction, Wallet};

    fn addr(port: u16) -> String {
        format!("127.0.0.1:{port}")
    }

    fn address(w: &Wallet) -> String {
        hex::encode(w.public_key.to_bytes())
    }

    fn signed_tx(from: &Wallet, to: &Wallet, count: u64) -> Transaction {
        let mut tx = Transaction::new(address(from), address(to), 1);
        tx.count = count;
        tx.sign(from);
        tx
    }

    fn fast_limits() -> Limits {
        Limits {
            poll_interval: Duration::from_millis(5),
            ..Limits::default()
        }
    }

    fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        false
    }

    fn node_with_peers(peers: &[u16]) -> Node {
        let mut n = Node::new(1, addr(7001), 1);
        for p in peers {
            n.add_peer(addr(*p));
        }
        n
    }

    #[test]
    fn machine_runs_then_stops() {
        let mut m = Machine::spawn(node_with_peers(&[]), fast_limits());
        assert!(wait_until(|| m.state() == State::Running));
        m.stop();
        assert_eq!(m.state(), State::Stopped);
        m.stop();
        assert_eq!(
            m.deliver(addr(7002), Message::GetChain),
            Err(DeliverError::NotRunning)
        );
    }

    #[test]
    fn outgoing_messages_can_be_drained() {
        let (a, b) = (Wallet::new(), Wallet::new());
        let m = Machine::spawn(node_with_peers(&[7002, 7003]), fast_limits());
        m.deliver(addr(7002), Message::NewTransaction(signed_tx(&a, &b, 0)))
            .unwrap();
        let mut out = vec![];
        assert!(wait_until(|| {
            out.extend(m.drain_outgoing());
            !out.is_empty()
        }));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, addr(7003));
        let s = m.stats();
        assert_eq!((s.received, s.handled, s.sent), (1, 1, 1));
        assert!(m.try_recv_outgoing().is_none());
    }

    #[test]
    fn get_chain_gets_an_answer_through_the_outbox() {
        let m = Machine::spawn(node_with_peers(&[]), fast_limits());
        m.deliver(addr(7009), Message::GetChain).unwrap();
        let mut got = None;
        assert!(wait_until(|| {
            got = m.try_recv_outgoing();
            got.is_some()
        }));
        let (dest, msg) = got.unwrap();
        assert_eq!(dest, addr(7009));
        assert!(matches!(msg, Message::Chain(c) if c.len() == 1));
    }

    #[test]
    fn rate_limit_refuses_extra_messages() {
        let limits = Limits {
            max_msgs_per_sec: 3,
            ..fast_limits()
        };
        let m = Machine::spawn(node_with_peers(&[]), limits);
        for _ in 0..3 {
            assert_eq!(m.deliver(addr(7002), Message::GetChain), Ok(()));
        }
        assert_eq!(
            m.deliver(addr(7002), Message::GetChain),
            Err(DeliverError::RateLimited)
        );
        assert_eq!(m.stats().refused_rate, 1);
    }

    #[test]
    fn oversized_message_is_refused() {
        let limits = Limits {
            max_message_bytes: 16,
            ..fast_limits()
        };
        let m = Machine::spawn(node_with_peers(&[]), limits);
        let (a, b) = (Wallet::new(), Wallet::new());
        assert_eq!(
            m.deliver(addr(7002), Message::NewTransaction(signed_tx(&a, &b, 0))),
            Err(DeliverError::TooLarge)
        );
        assert_eq!(m.deliver(addr(7002), Message::GetChain), Ok(()));
        assert_eq!(m.stats().refused_size, 1);
    }

    #[test]
    fn full_inbox_is_reported() {
        let limits = Limits {
            inbox_capacity: 1,
            max_msgs_per_sec: u32::MAX,
            ..fast_limits()
        };
        // on envoie bien plus vite que le thread ne traite
        let m = Machine::spawn(node_with_peers(&[]), limits);
        let full = (0..10_000)
            .map(|_| m.deliver(addr(7002), Message::GetChain))
            .filter(|r| *r == Err(DeliverError::Full))
            .count() as u64;
        assert!(full >= 1);
        assert_eq!(m.stats().refused_full, full);
    }

    #[test]
    fn panicking_node_marks_the_machine_crashed() {
        let mut node = node_with_peers(&[]);
        let block = node.chain.access_last().clone();
        node.chain.chain.clear(); // access_last() paniquera
        let m = Machine::spawn(node, fast_limits());
        m.deliver(addr(7002), Message::NewBlock(block)).unwrap();
        assert!(wait_until(|| m.state() == State::Crashed));
        assert_eq!(
            m.deliver(addr(7002), Message::GetChain),
            Err(DeliverError::NotRunning)
        );
    }
}
