//! Replies (spec §8.3, DESIGN §8.4): one JSON item per reply, added to the
//! queue the requester named.
//!
//! Writing goes through a thread of its own, so the supervisor only hands
//! a reply over and never waits for a queue. A write that fails (the queue
//! is missing or full) is logged and dropped, never retried.

use std::sync::mpsc;

use pinout_core::control::{Reply, ReplyTo};
use shr::{Mode, Queue};

use crate::observe::log::Logger;

/// Reply queues kept open between a command's `accepted` and its `done`.
const OPEN_LIMIT: usize = 32;

/// The sending side: cheap to clone, never blocks.
#[derive(Debug, Clone)]
pub struct ReplyWriter {
    tx: mpsc::Sender<(ReplyTo, Reply)>,
}

/// Adds one reply item, without waiting.
fn write(open: &mut Vec<(String, Queue)>, to: &ReplyTo, reply: &Reply) -> Result<(), String> {
    let at = match open.iter().position(|(name, _)| *name == to.queue) {
        Some(i) => i,
        None => {
            let q = Queue::open(&to.queue, Mode::Write).map_err(|e| e.to_string())?;
            if open.len() >= OPEN_LIMIT {
                open.remove(0);
            }
            open.push((to.queue.clone(), q));
            open.len().saturating_sub(1)
        }
    };
    let result = match open.get(at) {
        Some((_, q)) => q
            .add(reply.to_json(to).as_bytes())
            .map_err(|e| e.to_string()),
        None => Ok(()),
    };
    // After the last reply of a command (`done`, with or without a
    // document) the requester destroys the queue: let go of it.
    if result.is_err() || reply.is_final() {
        open.remove(at);
    }
    result
}

impl ReplyWriter {
    /// Starts the writer thread. It ends when every sender is dropped,
    /// after writing what it was given; the handle lets the caller wait
    /// for that.
    ///
    /// # Errors
    ///
    /// The thread cannot be started.
    pub fn start(logger: Logger) -> std::io::Result<(Self, std::thread::JoinHandle<()>)> {
        let (tx, rx) = mpsc::channel::<(ReplyTo, Reply)>();
        let thread = std::thread::Builder::new()
            .name("replies".to_owned())
            .spawn(move || {
                let mut open: Vec<(String, Queue)> = Vec::new();
                while let Ok((to, reply)) = rx.recv() {
                    if let Err(e) = write(&mut open, &to, &reply) {
                        logger.warning(&format!("reply to {} dropped: {e}", to.queue));
                    }
                }
            })?;
        Ok((Self { tx }, thread))
    }

    /// Hands a reply to the writer.
    pub fn send(&self, to: ReplyTo, reply: Reply) {
        let _ = self.tx.send((to, reply));
    }
}

#[cfg(test)]
mod tests {
    use shr::RecvBuf;
    use shr::testing::ShmGuard;

    use super::*;
    use pinout_core::model::{LogFormat, LogLevel};

    /// verifies: CLI-1h; spec: §8.3
    #[test]
    fn replies_are_written_and_failures_dropped() {
        let (logger, mem) = Logger::memory(LogLevel::Debug, LogFormat::Text);
        let guard = ShmGuard::new();
        let q = Queue::create(guard.name(), 2, Mode::ReadWrite).unwrap();
        let to = ReplyTo {
            queue: guard.name().to_owned(),
            id: Some(7),
        };
        let mut open = Vec::new();
        write(&mut open, &to, &Reply::Accepted).unwrap();
        assert_eq!(open.len(), 1);
        let done = Reply::Done {
            ok: true,
            message: "fine".to_owned(),
        };
        write(&mut open, &to, &done).unwrap();
        assert!(open.is_empty(), "the queue is let go after `done`");
        let mut buf = RecvBuf::new();
        let first = q.remove(&mut buf).unwrap().unwrap().bytes().to_vec();
        assert_eq!(first, br#"{"v":1,"id":7,"phase":"accepted"}"#);
        let second = q.remove(&mut buf).unwrap().unwrap().bytes().to_vec();
        let v: serde_json::Value = serde_json::from_slice(&second).unwrap();
        assert_eq!(v["phase"], "done");
        assert_eq!(v["ok"], true);

        // A document is a last reply too (`status`, `describe`, `tap`).
        let document = Reply::Document {
            message: String::new(),
            data: serde_json::json!({ "v": 1 }),
        };
        write(&mut open, &to, &document).unwrap();
        assert!(open.is_empty(), "the queue is let go after a document");
        assert!(q.remove(&mut buf).unwrap().is_some());

        // A full queue and a missing queue are failures, not waits.
        write(&mut open, &to, &Reply::Accepted).unwrap();
        write(&mut open, &to, &Reply::Accepted).unwrap();
        assert!(write(&mut open, &to, &Reply::Accepted).is_err());
        let missing = ReplyTo {
            queue: format!("{}_missing", guard.name()),
            id: None,
        };
        assert!(write(&mut open, &missing, &done).is_err());

        // Through the thread: the failure is logged and nothing blocks.
        let (w, thread) = ReplyWriter::start(logger).unwrap();
        w.send(missing, done);
        drop(w);
        thread.join().unwrap();
        assert!(mem.contains("dropped"));
        drop(q);
    }
}
