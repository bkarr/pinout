//! The notifier (spec §12.7, O-7, O-7a): lifecycle events as vectors on
//! the application's notification queue.
//!
//! ```text
//! supervisor ── try_send ──► channel (1024) ──► notifier thread ── non-blocking addv ──► queue
//!                  │ full: dropped, counted                              │ full: dropped, counted
//! ```
//!
//! The supervisor only hands a notification over; it never waits for the
//! queue, nor for the thread. Whatever cannot be written is dropped and
//! counted; the count is logged and shown in status.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pinout_core::event::Notification;
use shr::{Mode, Queue, Type};

use super::log::Logger;

/// Notifications waiting for the thread; more are dropped.
pub const CHANNEL: usize = 1024;

/// What is written for a field that does not apply. libshr has no empty
/// field, so the empty strings of [`Notification::fields`] become this.
pub const ABSENT: &str = "-";

/// The least time between two log lines about drops.
const LOG_EVERY: Duration = Duration::from_secs(1);

enum Message {
    Event(Box<[String; 7]>),
    /// Let go of the queue: it is about to be destroyed.
    Close(SyncSender<()>),
    /// End the thread.
    Quit,
}

#[derive(Debug, Default)]
struct Shared {
    dropped: AtomicU64,
    /// True while the queue exists.
    armed: AtomicBool,
}

/// The sending side.
#[derive(Debug)]
pub struct Notifier {
    tx: Option<SyncSender<Message>>,
    shared: Arc<Shared>,
    /// The handle of the thread, for the last drain.
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Event(_) => f.write_str("Event"),
            Self::Close(_) => f.write_str("Close"),
            Self::Quit => f.write_str("Quit"),
        }
    }
}

/// The fields as they are written: every one non-empty.
#[must_use]
pub fn wire(fields: &[String; 7]) -> Vec<&str> {
    fields
        .iter()
        .map(|f| if f.is_empty() { ABSENT } else { f.as_str() })
        .collect()
}

fn write(queue: &Queue, fields: &[String; 7]) -> Result<(), shr::ShrError> {
    let vector: Vec<(Type, &[u8])> = wire(fields)
        .into_iter()
        .map(|f| (Type::Utf8, f.as_bytes()))
        .collect();
    queue.addv(&vector, Type::Tuple)
}

fn run(name: &str, rx: &Receiver<Message>, shared: &Shared, logger: &Logger) {
    let mut queue: Option<Queue> = None;
    let mut logged = (0u64, None::<Instant>);
    while let Ok(message) = rx.recv() {
        match message {
            Message::Quit => break,
            Message::Close(done) => {
                queue = None;
                let _ = done.send(());
            }
            Message::Event(fields) => {
                if queue.is_none() {
                    queue = Queue::open(name, Mode::Write).ok();
                }
                let written = queue.as_ref().is_some_and(|q| write(q, &fields).is_ok());
                if !written {
                    shared.dropped.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
        let dropped = shared.dropped.load(Ordering::Acquire);
        let due = logged.1.is_none_or(|t| t.elapsed() >= LOG_EVERY);
        if dropped != logged.0 && due {
            logger.warning(&format!(
                "{dropped} notification(s) dropped so far: queue {name} is full or cannot be written"
            ));
            logged = (dropped, Some(Instant::now()));
        }
    }
    let dropped = shared.dropped.load(Ordering::Acquire);
    if dropped != logged.0 {
        logger.warning(&format!("{dropped} notification(s) dropped in all"));
    }
}

impl Notifier {
    /// A notifier for the queue with this physical name; without a name
    /// (no `[app].notify`) one that does nothing.
    ///
    /// # Errors
    ///
    /// The thread cannot be started.
    pub fn start(queue: Option<String>, logger: Logger) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let Some(name) = queue else {
            return Ok(Self {
                tx: None,
                shared,
                thread: Mutex::new(None),
            });
        };
        let (tx, rx) = sync_channel(CHANNEL);
        let theirs = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("notifier".to_owned())
            .spawn(move || run(&name, &rx, &theirs, &logger))?;
        Ok(Self {
            tx: Some(tx),
            shared,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// The queue exists from now on (`true`), or is about to be destroyed
    /// (`false`): then the thread lets go of it first. The latter waits
    /// for the thread, for at most a second; call it off the supervisor.
    pub fn arm(&self, on: bool) {
        self.shared.armed.store(on, Ordering::Release);
        if on {
            return;
        }
        if let Some(tx) = &self.tx {
            let (done_tx, done_rx) = sync_channel(1);
            if tx.try_send(Message::Close(done_tx)).is_ok() {
                let _ = done_rx.recv_timeout(Duration::from_secs(1));
            }
        }
    }

    /// Hands a notification over. Never waits.
    pub fn publish(&self, n: &Notification) {
        let Some(tx) = &self.tx else { return };
        if !self.shared.armed.load(Ordering::Acquire) {
            // Before the queue exists and after it has gone there is
            // nowhere to write to, and nobody to miss it.
            return;
        }
        match tx.try_send(Message::Event(Box::new(n.fields()))) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.shared.dropped.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    /// Notifications that could not be written (O-7a).
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Acquire)
    }

    /// Ends the thread once it has written what it was given. Blocking.
    pub fn finish(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Message::Quit);
        }
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(t) = thread {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use pinout_core::event::SlotLabel;
    use pinout_core::model::{LogFormat, LogLevel};
    use shr::RecvBuf;
    use shr::testing::ShmGuard;

    use super::*;

    fn ready(index: u32) -> Notification {
        Notification {
            name: "ready",
            slot: Some(SlotLabel {
                stage: Some("workers".to_owned()),
                group: "server".to_owned(),
                index,
                pid: Some(4242),
            }),
            stage: None,
            detail: String::new(),
        }
    }

    /// verifies: O-7, O-7a, X-4; spec: §12.7
    ///
    /// Notifications arrive as versioned vectors; a full queue never
    /// blocks the sender, and what is dropped is counted and logged.
    #[test]
    fn notifications_are_written_and_drops_counted() {
        let (logger, mem) = Logger::memory(LogLevel::Debug, LogFormat::Text);
        let g = ShmGuard::new();
        let q = Queue::create(g.name(), 2, Mode::ReadWrite).unwrap();
        let n = Notifier::start(Some(g.name().to_owned()), logger).unwrap();

        // Not armed: nothing is written, nothing counted.
        n.publish(&ready(0));
        n.arm(true);
        let start = Instant::now();
        for i in 1..=5 {
            n.publish(&ready(i));
        }
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "publish never waits"
        );
        n.arm(false);
        assert_eq!(n.dropped(), 3);
        n.finish();
        assert!(
            mem.contains("3 notification(s) dropped"),
            "{:?}",
            mem.lines()
        );

        let mut buf = RecvBuf::new();
        let item = q.remove(&mut buf).unwrap().unwrap().to_owned();
        let fields: Vec<String> = item
            .fields
            .iter()
            .map(|(_, b)| String::from_utf8(b.clone()).unwrap())
            .collect();
        assert_eq!(
            fields,
            ["1", "ready", "workers", "server", "1", "4242", ABSENT]
        );
        drop(q);
    }

    /// verifies: O-7; spec: §12.7
    #[test]
    fn without_a_queue_nothing_happens() {
        let n = Notifier::start(None, Logger::null()).unwrap();
        n.arm(true);
        n.publish(&ready(0));
        assert_eq!(n.dropped(), 0);
        n.finish();
    }
}
