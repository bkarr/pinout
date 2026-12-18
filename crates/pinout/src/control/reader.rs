//! Control readers (spec §8.1, DESIGN §8.1): one thread per control queue.
//!
//! A libshr wait blocks a thread, so each queue gets a thread of its own.
//! It waits for at most [`WAIT`] at a time, so that it notices a stop
//! request without being woken (NF-4), parses each item and forwards it to
//! the supervisor.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pinout_core::control::{Source, parse};
use pinout_core::event::Event;
use shr::{Mode, Queue, RecvBuf};
use tokio::sync::mpsc;

use crate::exec::{Ctx, panic_message};
use crate::observe::log::Logger;

/// The longest one wait on a control queue (spec §1.3).
pub const WAIT: Duration = Duration::from_millis(250);

/// A running reader thread.
#[derive(Debug)]
pub struct Reader {
    queue: String,
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

fn read_loop(
    queue: &Queue,
    source: &Source,
    stop: &AtomicBool,
    events: &mpsc::Sender<Event>,
    logger: &Logger,
) {
    let mut buf = RecvBuf::new();
    while !stop.load(Ordering::Acquire) {
        match queue.remove_timeout(&mut buf, WAIT) {
            Ok(Some(item)) => {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let request = parse::parse(item.bytes(), source);
                if events.blocking_send(Event::Command(request)).is_err() {
                    // The supervisor has gone: pinout is exiting.
                    return;
                }
            }
            Ok(None) => {}
            Err(e) => {
                logger.error(&format!("control queue: {e}"));
                // A failing queue must not make the thread spin.
                std::thread::sleep(WAIT);
            }
        }
    }
}

impl Reader {
    /// Opens the queue and starts its thread.
    ///
    /// # Errors
    ///
    /// The queue cannot be opened, or the thread cannot be started.
    pub fn start(physical: &str, source: Source, ctx: &Arc<Ctx>) -> io::Result<Self> {
        let queue = Queue::open(physical, Mode::Read).map_err(io::Error::other)?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let events = ctx.events.clone();
        let logger = ctx.logger.clone();
        let thread = std::thread::Builder::new()
            .name(format!("ctl:{physical}"))
            .spawn(move || {
                let run = std::panic::AssertUnwindSafe(|| {
                    read_loop(&queue, &source, &flag, &events, &logger);
                });
                if let Err(payload) = std::panic::catch_unwind(run) {
                    logger.critical(&format!(
                        "internal error: a control reader panicked: {}",
                        panic_message(payload.as_ref())
                    ));
                    let _ = events.blocking_send(Event::TaskPanicked("control reader".to_owned()));
                }
            })?;
        Ok(Self {
            queue: physical.to_owned(),
            stop,
            thread,
        })
    }

    /// The physical name of the queue it reads.
    #[must_use]
    pub fn queue(&self) -> &str {
        &self.queue
    }

    /// Stops the thread and waits for it. Blocking, for at most one
    /// [`WAIT`]; normally it returns at once, because the thread is woken
    /// with an item it then throws away.
    pub fn stop(self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(q) = Queue::open(&self.queue, Mode::Write) {
            let _ = q.add(b"\n");
        }
        let _ = self.thread.join();
    }
}
