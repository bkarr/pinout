//! The runtime (DESIGN §6): the supervisor task that owns the core, the
//! executor that carries out its effects, and the tasks they start.
//!
//! ```text
//! events (mpsc, 4096) ──► supervisor: core.handle(now, event) ──► effects ──► Executor
//!        ▲                                                                      │ spawns
//!        └──── timers, instance tasks, exit watchers, hooks, jobs, readers ◄────┘
//! ```
//!
//! Every task is started through [`spawn`], which turns a panic into
//! [`Event::TaskPanicked`] (spec §15.2).

pub mod fanout;
pub mod hooks;
pub mod instance;
pub mod managed;
pub mod objects;
pub mod supervisor;
pub mod tap;
pub mod timer;

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use pinout_core::event::{Event, SlotId, Time};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::observe::log::Logger;
use crate::observe::output::Output;

/// Events the supervisor's channel holds (DESIGN §6.1).
pub const EVENT_CAPACITY: usize = 4096;

/// Locks a mutex; a poisoned lock is taken as it is, because the data
/// behind every lock here stays consistent across a panic.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What every runtime task needs.
#[derive(Debug)]
pub struct Ctx {
    /// The supervisor's event channel.
    pub events: mpsc::Sender<Event>,
    /// pinout's log.
    pub logger: Logger,
    /// The origin of the core's clock.
    pub origin: tokio::time::Instant,
    /// Application id.
    pub app_id: String,
    /// The shell for every shell command (`[app].shell`).
    pub shell: String,
    /// The directory pinout was started in: relative paths of the config
    /// are resolved against it, also after `--daemon` has changed the
    /// working directory.
    pub base_dir: PathBuf,
    /// Lines of child output on their way to the log.
    pub output: mpsc::Sender<Output>,
    /// Rotation of per-slot output files: size and files kept (O-3).
    pub rotation: (u64, u32),
    /// The live instances, by slot.
    pub instances: Mutex<HashMap<SlotId, Arc<instance::Instance>>>,
    /// The objects and the manifest.
    pub objects: objects::Objects,
    /// The metric samples of every object (I-3).
    pub samples: crate::observe::metrics::Samples,
    /// The notification queue's writer (O-7).
    pub notifier: crate::observe::notify::Notifier,
    /// The fan-outs (BB-7).
    pub fanouts: fanout::Fanouts,
    /// The queue taps and output taps (MP-9, I-4).
    pub taps: tap::Taps,
    /// Which instances' output lines go to which output tap (I-4).
    pub out_taps: Arc<crate::observe::output::OutputTaps>,
}

impl Ctx {
    /// The current time on the core's clock.
    #[must_use]
    pub fn now(&self) -> Time {
        Time::from_origin(self.origin.elapsed())
    }

    /// Sends an event to the supervisor, waiting for room. An event for a
    /// supervisor that has gone is dropped: pinout is exiting.
    pub async fn send(&self, event: Event) {
        let _ = self.events.send(event).await;
    }

    /// `path` as an absolute path.
    #[must_use]
    pub fn abs(&self, path: &str) -> PathBuf {
        let p = Path::new(path);
        if p.is_absolute() {
            p.to_owned()
        } else {
            self.base_dir.join(p)
        }
    }
}

/// What a panic carried, as text.
#[must_use]
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".to_owned())
}

/// A future that ends with `Err` if the future inside panics.
pub struct CatchUnwind<F>(Pin<Box<F>>);

impl<F> std::fmt::Debug for CatchUnwind<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CatchUnwind")
    }
}

impl<F: Future> CatchUnwind<F> {
    /// Wraps a future.
    pub fn new(fut: F) -> Self {
        Self(Box::pin(fut))
    }
}

impl<F: Future> Future for CatchUnwind<F> {
    type Output = Result<F::Output, String>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = self.0.as_mut();
        match std::panic::catch_unwind(AssertUnwindSafe(|| inner.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(v)) => Poll::Ready(Ok(v)),
            Err(payload) => Poll::Ready(Err(panic_message(payload.as_ref()))),
        }
    }
}

/// Starts a runtime task (spec §15.2, DESIGN §14.3). If it panics, the
/// supervisor is told with [`Event::TaskPanicked`] and shuts the
/// application down in order; the panic goes no further.
pub fn spawn<F>(name: &'static str, ctx: &Arc<Ctx>, fut: F) -> JoinHandle<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let ctx = Arc::clone(ctx);
    tokio::spawn(async move {
        if let Err(message) = CatchUnwind::new(fut).await {
            ctx.logger.critical(&format!(
                "internal error: task `{name}` panicked: {message}"
            ));
            ctx.send(Event::TaskPanicked(name.to_owned())).await;
        }
    })
}

/// Runs blocking work on the blocking pool, as a task of [`spawn`]: a
/// panic in the work is reported in the same way.
pub fn spawn_blocking<F>(name: &'static str, ctx: &Arc<Ctx>, work: F) -> JoinHandle<()>
where
    F: FnOnce() -> Option<Event> + Send + 'static,
{
    let ctx2 = Arc::clone(ctx);
    spawn(name, ctx, async move {
        match tokio::task::spawn_blocking(work).await {
            Ok(Some(event)) => ctx2.send(event).await,
            Ok(None) => {}
            Err(e) => {
                ctx2.logger
                    .critical(&format!("internal error: task `{name}` failed: {e}"));
                ctx2.send(Event::TaskPanicked(name.to_owned())).await;
            }
        }
    })
}
