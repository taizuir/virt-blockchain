use crate::message::Message;
use crate::node::Node;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TrySendError};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::Arc;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Created,
    Running,
    Stopped,
    Crashed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliverError {
    Full,
    NotRunning,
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

pub struct Machine {
    pub id: u32,
    pub addr: String,
    state: Arc<AtomicU8>,
    stop: Arc<AtomicBool>,
    inbox_tx: SyncSender<(String, Message)>,
    outbox_rx: Receiver<(String, Message)>,
    stats: Arc<Stats>,
    handle: Option<JoinHandle<()>>,
}
impl Machine {
    pub fn spawn(mut node: Node, limits: Limits) -> Machine {
        let id = node.id;
        let addr = node.addr.clone();

        let state = Arc::new(AtomicU8::new(State::Created as u8));
        state.store(State::Running as u8, Ordering::SeqCst);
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
                loop {
                    if stop_t.load(Ordering::SeqCst) {
                        break;
                    }
                    match inbox_rx.recv_timeout(poll) {
                        Ok((from, msg)) => {
                            let out = node.handle_message(msg, &from);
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
                state_t.store(State::Stopped as u8, Ordering::SeqCst);
            })
            .expect("could not start the machine thread");

        Machine {
            id,
            addr,
            state,
            stop,
            inbox_tx,
            outbox_rx,
            stats,
            handle: Some(handle),
        }
    }

    pub fn deliver(&self, from: String, message: Message) -> Result<(), DeliverError> {
        match self.inbox_tx.try_send((from, message)) {
            Ok(()) => {
                self.stats.received.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            Err(TrySendError::Full(_)) => {
                self.stats.refused_full.fetch_add(1, Ordering::SeqCst);
                Err(DeliverError::Full)
            }
            Err(TrySendError::Disconnected(_)) => Err(DeliverError::NotRunning),
        }
    }
}
