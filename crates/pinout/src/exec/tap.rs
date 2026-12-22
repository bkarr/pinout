//! Queue taps and output taps, the runtime's part (spec §10.7, §10.8,
//! §12.6; MP-9, I-4, SO-5).
//!
//! # Queue taps
//!
//! Each tap is one task that owns its two run-time queues and its tee, a
//! `pinout tee --from T --to <original> --copy C` child:
//!
//! ```text
//! StartTap ─► create T and C (manifest first) ─► spawn the tee ─► TapStarted
//!   tee exits by itself ─► restart it after a backoff
//!   "drops C=n" on its stdout ─► TeeDrops (the total over every tee of the tap)
//! AwaitTapDrained ─► add fences to T until the tee reports one ─► SIGTERM the
//!                    tee ─► it exits ─► TapDrained   (it is not started again)
//! StopTap ─► SIGTERM (SIGKILL after 10 s) ─► destroy T and C ─► TapStopped
//! ```
//!
//! **Drain detection.** T's count cannot say that T is empty: libshr
//! changes a queue's list, its count and its semaphores one after the
//! other, and a process killed in between (a writer, a tee) leaves them
//! disagreeing for good, either way: a count with no item, an item with
//! no count, or an item that no remove is let through to. So T is not
//! asked. When the core asks, no writer writes to T any more; the runtime
//! adds a *fence*, an item only this tap's tees know, behind everything
//! else. T is first in, first out, and a tee handles one item at a time:
//! once it takes a fence, all that was before it has been forwarded. A
//! tee never forwards a fence. Each add lets one more remove through, so
//! fences are added until one is reported, however many items are stuck.
//!
//! **What a tee restart costs.** The tee takes an item off T before it
//! offers it, so a tee that is killed loses at most the one item it held,
//! and never duplicates one: the next tee goes on with what is in T. A
//! tee that ends on SIGTERM loses nothing.
//!
//! The tee carries the instance marker and has a `proc` line in the
//! manifest under the group `pinout.tee`, and both queues are in the
//! manifest before they exist, so `clean` removes all three after a
//! crash of pinout.
//!
//! # Output taps
//!
//! ```text
//! output reader ── try_send ──► channel (1024) ──► writer thread ── non-blocking addv ──► queue
//! ```
//!
//! A line that finds the channel or the queue full is dropped and
//! counted; reading the child's output never waits for an observer.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use pinout_core::event::{Event, ManifestChange, OutputTapSlot, RuntimeQueue, SlotId};
use shr::{Mode, Queue, Type};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::fanout::{GROUP, KILL_AFTER};
use super::instance::start_output;
use super::{Ctx, lock, objects, spawn};
use crate::observe::log::Labels;
use crate::observe::output::{self, Source, TAP_LINES, TapLine};
use crate::os::pidfd::{Process, SIGKILL, SIGTERM};
use crate::os::spawn::{Env, SpawnSpec, Spawned, Stdio, spawn as spawn_process};
use crate::tee;

/// The manifest index of a tap's tee under [`GROUP`]: above every
/// fan-out's.
pub const INDEX_BASE: u32 = 1 << 16;
/// While draining: the time between two fences (see [`run_tap`]).
const FENCE_EVERY: Duration = Duration::from_millis(100);
/// Time a killed tee gets to be reaped.
const KILL_WAIT: Duration = Duration::from_secs(5);
const BACKOFF_INITIAL: Duration = Duration::from_millis(200);
const BACKOFF_MAX: Duration = Duration::from_secs(10);

/// What the executor asks of a tap's task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    Drain,
    Stop,
}

/// One queue tap, as the executor sees it.
#[derive(Debug)]
struct TapHandle {
    asks: mpsc::UnboundedSender<Ask>,
    task: Option<JoinHandle<()>>,
}

/// One output tap.
#[derive(Debug)]
struct OutTap {
    /// The writer thread ends when this and the readers' copies are gone.
    keep: mpsc::Sender<TapLine>,
    writer: JoinHandle<()>,
    /// Lines dropped so far: by a reader that found the channel full, or
    /// by the writer that found the queue full.
    dropped: Arc<AtomicU64>,
}

/// The taps of the running application.
#[derive(Debug, Default)]
pub struct Taps {
    queue: Mutex<HashMap<u64, TapHandle>>,
    output: Mutex<HashMap<u64, OutTap>>,
}

/// What [`pinout_core::Effect::StartTap`] names.
#[derive(Debug, Clone)]
pub struct TapSpec {
    /// The tap's number.
    pub tap: u64,
    /// T.
    pub tap_queue: RuntimeQueue,
    /// C.
    pub copy_queue: RuntimeQueue,
    /// Physical name of the tapped queue.
    pub to: String,
}

fn tee_index(tap: u64) -> u32 {
    INDEX_BASE.saturating_add(u32::try_from(tap).unwrap_or(u32::MAX))
}

fn launch(ctx: &Ctx, spec: &TapSpec, fence: &str) -> Result<Spawned, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find the pinout binary: {e}"))?;
    let argv: Vec<std::ffi::OsString> = vec![
        exe.clone().into(),
        "tee".into(),
        "--from".into(),
        (&spec.tap_queue.physical).into(),
        "--to".into(),
        (&spec.to).into(),
        "--copy".into(),
        (&spec.copy_queue.physical).into(),
        "--fence".into(),
        fence.into(),
    ];
    let mut s = SpawnSpec::command(argv);
    s.exe = Some(exe);
    s.stdin = Stdio::Null;
    s.stdout = Stdio::Pipe;
    s.stderr = Stdio::Pipe;
    s.env = Env::Inherit(vec![
        (
            "PINOUT_INSTANCE".into(),
            format!("{}_{}", ctx.app_id, std::process::id()).into(),
        ),
        ("PINOUT_APP".into(), (&ctx.app_id).into()),
        ("PINOUT_GROUP".into(), GROUP.into()),
    ]);
    spawn_process(s).map_err(|e| e.to_string())
}

/// What a tee has reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    /// Its count of dropped copies changed.
    Drops,
    /// The tee with this pid found nothing to take, twice in a row.
    Idle(u32),
    /// It took a fence.
    Fence,
}

/// A running tee.
struct Tee {
    process: Arc<Process>,
    pid: u32,
    reports: Option<JoinHandle<()>>,
}

/// The state of one tap's task.
struct Tap {
    ctx: Arc<Ctx>,
    spec: TapSpec,
    /// The text of this tap's fences: no other item has it.
    fence: String,
    tee: Option<Tee>,
    /// Drop counts of the tees that have ended, and of the one that runs.
    dropped_before: u64,
    dropped_now: Arc<AtomicU64>,
    reported: u64,
}

impl Tap {
    fn name(&self) -> String {
        format!("tap {}", self.spec.tap)
    }

    fn proc_line(&self, pid: u32, added: bool) {
        let (group, index) = (GROUP.to_owned(), tee_index(self.spec.tap));
        self.ctx.objects.record(&if added {
            ManifestChange::ProcAdded { group, index, pid }
        } else {
            ManifestChange::ProcRemoved { group, index, pid }
        });
    }

    /// Spawns the tee and starts reading what it reports.
    fn start_tee(&mut self, said: &mpsc::UnboundedSender<Said>) -> Result<(), String> {
        let Spawned {
            pid,
            pidfd,
            stdout,
            stderr,
            ..
        } = launch(&self.ctx, &self.spec, &self.fence)?;
        let process = match Process::new(pidfd) {
            Ok(p) => Arc::new(p),
            Err(e) => {
                // It cannot be watched, so it must not be left running.
                if let Ok(fd) = crate::os::pidfd::PidFd::open(pid) {
                    let _ = fd.signal_group_while_unreaped(SIGKILL);
                    let _ = fd.wait_exited_blocking(Some(KILL_WAIT));
                    let _ = fd.try_reap();
                }
                return Err(format!("cannot watch pid {pid}: {e}"));
            }
        };
        self.proc_line(pid, true);
        self.ctx.logger.debug(&format!(
            "{}: tee started (pid {pid}): {} -> {} with copies to {}",
            self.name(),
            self.spec.tap_queue.physical,
            self.spec.to,
            self.spec.copy_queue.physical
        ));
        let labels = Labels::new(None, GROUP, tee_index(self.spec.tap)).with_pid(pid);
        start_output(&self.ctx, None, stderr, Source::new(labels), None);
        self.dropped_now = Arc::new(AtomicU64::new(0));
        let reports = stdout
            .and_then(|out| output::pipe_reader(out).ok())
            .map(|pipe| {
                let copy = self.spec.copy_queue.physical.clone();
                let (now, said, ctx, name) = (
                    Arc::clone(&self.dropped_now),
                    said.clone(),
                    Arc::clone(&self.ctx),
                    self.name(),
                );
                tokio::spawn(async move {
                    let mut lines = BufReader::new(pipe).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let event = match line.as_str() {
                            "idle" => Some(Said::Idle(pid)),
                            "fence" => Some(Said::Fence),
                            _ => None,
                        };
                        if let Some(event) = event {
                            let _ = said.send(event);
                            continue;
                        }
                        let Some(counts) = tee::parse_drops(&line) else {
                            continue;
                        };
                        for (queue, n) in counts {
                            if queue == copy {
                                now.store(n, Ordering::Release);
                                let _ = said.send(Said::Drops);
                            } else if n > 0 {
                                ctx.logger.error(&format!(
                                    "{name}: the tee could not forward {n} item(s) to {queue}"
                                ));
                            }
                        }
                    }
                })
            });
        self.tee = Some(Tee {
            process,
            pid,
            reports,
        });
        Ok(())
    }

    /// The tee has exited: its last reports are read and its count kept.
    async fn tee_gone(&mut self) {
        let Some(tee) = self.tee.take() else { return };
        if let Some(r) = tee.reports {
            // Ends at the end of the tee's stdout; a descendant holding
            // it open is not waited for.
            let abort = r.abort_handle();
            if tokio::time::timeout(Duration::from_secs(1), r)
                .await
                .is_err()
            {
                abort.abort();
            }
        }
        self.proc_line(tee.pid, false);
        self.dropped_before = self
            .dropped_before
            .saturating_add(self.dropped_now.swap(0, Ordering::AcqRel));
        self.report_drops().await;
    }

    /// Tells the core the total of dropped copies, when it has changed.
    async fn report_drops(&mut self) {
        let total = self
            .dropped_before
            .saturating_add(self.dropped_now.load(Ordering::Acquire));
        if total != self.reported {
            self.reported = total;
            self.ctx
                .send(Event::TeeDrops {
                    tap: self.spec.tap,
                    dropped: total,
                })
                .await;
        }
    }

    /// SIGTERM, then SIGKILL after [`KILL_AFTER`] (spec §10.8).
    async fn stop_tee(&mut self) {
        let Some(tee) = &self.tee else { return };
        let process = Arc::clone(&tee.process);
        let _ = process.signal(SIGTERM);
        if !matches!(process.wait_for(KILL_AFTER).await, Ok(Some(_))) {
            self.ctx.logger.warning(&format!(
                "{}: the tee did not stop in time; killing it",
                self.name()
            ));
            let _ = process.signal_group(SIGKILL);
            if !matches!(process.wait_for(KILL_WAIT).await, Ok(Some(_))) {
                self.ctx.logger.critical(&format!(
                    "{}: the tee (pid {}) survived SIGKILL; it is left running",
                    self.name(),
                    process.pid()
                ));
            }
        }
        self.tee_gone().await;
    }

    /// Adds a fence to T. False if T has no room for it.
    fn add_fence(&self) -> bool {
        Queue::open(&self.spec.tap_queue.physical, Mode::Write)
            .is_ok_and(|q| q.add(self.fence.as_bytes()).is_ok())
    }

    async fn destroy_queues(&self) {
        let (ctx, t, c) = (
            Arc::clone(&self.ctx),
            self.spec.tap_queue.physical.clone(),
            self.spec.copy_queue.physical.clone(),
        );
        let _ = tokio::task::spawn_blocking(move || {
            objects::destroy_runtime_queue(&ctx, &c);
            objects::destroy_runtime_queue(&ctx, &t);
        })
        .await;
    }
}

/// The task of one queue tap, from [`pinout_core::Effect::StartTap`] to
/// the answer to [`pinout_core::Effect::StopTap`].
async fn run_tap(ctx: Arc<Ctx>, spec: TapSpec, mut asks: mpsc::UnboundedReceiver<Ask>) {
    let id = spec.tap;
    let (c, s) = (Arc::clone(&ctx), spec.clone());
    let created = tokio::task::spawn_blocking(move || {
        objects::create_runtime_queue(&c, &s.tap_queue, &format!("tap{}", s.tap))?;
        objects::create_runtime_queue(&c, &s.copy_queue, &format!("tap{}.copy", s.tap)).inspect_err(
            |_| {
                objects::destroy_runtime_queue(&c, &s.tap_queue.physical);
            },
        )
    })
    .await
    .unwrap_or_else(|e| Err(format!("internal error: {e}")));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let fence = format!("pinout:fence:{}:{nanos:x}", spec.tap_queue.physical);
    let mut tap = Tap {
        ctx: Arc::clone(&ctx),
        spec,
        fence,
        tee: None,
        dropped_before: 0,
        dropped_now: Arc::new(AtomicU64::new(0)),
        reported: 0,
    };
    let (said_tx, mut said_rx) = mpsc::unbounded_channel::<Said>();
    let started = created.and_then(|()| {
        tap.start_tee(&said_tx)
            .map_err(|e| format!("cannot start the tee: {e}"))
    });
    if let Err(why) = started {
        tap.destroy_queues().await;
        lock(&ctx.taps.queue).remove(&id);
        ctx.send(Event::TapStarted {
            tap: id,
            result: Err(why),
        })
        .await;
        return;
    }
    ctx.send(Event::TapStarted {
        tap: id,
        result: Ok(()),
    })
    .await;

    // Asked to say when the tap queue has drained; a tee has taken a
    // fence, so it has; the answer has been given.
    let (mut draining, mut fenced, mut drained) = (false, false, false);
    // The running tee has been told to end.
    let mut term_sent = false;
    // When the next fence is due.
    let mut fence_at = tokio::time::Instant::now();
    // While T refuses fences: how often the tee has said since that it
    // finds nothing to take.
    let mut stuck: Option<u32> = None;
    let mut backoff = BACKOFF_INITIAL;
    let mut tee_started = Instant::now();
    // When the tee is to be started again.
    let mut restart_at: Option<tokio::time::Instant> = None;
    loop {
        if fenced && !drained && tap.tee.is_none() {
            // Everything was forwarded, and nothing is in hand.
            drained = true;
            restart_at = None;
            ctx.send(Event::TapDrained { tap: id }).await;
        }
        if tap.tee.is_none() && !fenced {
            if let Some(at) = restart_at {
                if tokio::time::Instant::now() >= at {
                    restart_at = None;
                    term_sent = false;
                    stuck = stuck.map(|_| 0);
                    tee_started = Instant::now();
                    if let Err(e) = tap.start_tee(&said_tx) {
                        ctx.logger
                            .error(&format!("{}: cannot start the tee: {e}", tap.name()));
                        restart_at = tokio::time::Instant::now().checked_add(backoff);
                        backoff = backoff.saturating_mul(2).min(BACKOFF_MAX);
                    }
                }
            }
        }
        let process = tap.tee.as_ref().map(|t| Arc::clone(&t.process));
        tokio::select! {
            ask = asks.recv() => match ask {
                Some(Ask::Drain) => {
                    draining = true;
                    fence_at = tokio::time::Instant::now();
                    if drained {
                        (fenced, drained) = (false, false);
                        restart_at = Some(fence_at);
                    }
                }
                Some(Ask::Stop) | None => break,
            },
            status = async {
                match &process {
                    Some(p) => p.wait().await,
                    None => std::future::pending().await,
                }
            } => {
                tap.tee_gone().await;
                if !term_sent {
                    let how = status.map_or_else(|e| e.to_string(), |s| s.to_string());
                    ctx.logger.warning(&format!(
                        "{}: the tee ended unexpectedly ({how}); restarting it",
                        tap.name()
                    ));
                }
                if tee_started.elapsed() >= KILL_AFTER {
                    backoff = BACKOFF_INITIAL;
                }
                if !fenced {
                    restart_at = tokio::time::Instant::now().checked_add(backoff);
                    backoff = backoff.saturating_mul(2).min(BACKOFF_MAX);
                }
            }
            Some(said) = said_rx.recv() => {
                let lost = match said {
                    Said::Drops => {
                        tap.report_drops().await;
                        false
                    }
                    Said::Fence => {
                        fenced = draining;
                        false
                    }
                    Said::Idle(pid) => {
                        // T has no room for a fence, and yet the tee finds
                        // nothing to take. The second time it says so, its
                        // removes were made after the refusal: that much
                        // of T's room was lost with killed processes.
                        if tap.tee.as_ref().is_some_and(|t| t.pid == pid) {
                            stuck = stuck.map(|n| n.saturating_add(1));
                        }
                        draining && !fenced && stuck.is_some_and(|n| n >= 2)
                    }
                };
                if lost {
                    ctx.logger.error(&format!(
                        "{}: the tap queue takes and gives no more items (processes were killed in the middle of calls on it); items left in it are lost",
                        tap.name()
                    ));
                    fenced = true;
                }
                if fenced && !term_sent {
                    if let Some(p) = &process {
                        let _ = p.signal(SIGTERM);
                    }
                    term_sent = true;
                }
            }
            () = tokio::time::sleep_until(fence_at), if draining && !fenced => {
                stuck = if tap.add_fence() {
                    None
                } else {
                    stuck.or(Some(0))
                };
                fence_at = tokio::time::Instant::now()
                    .checked_add(FENCE_EVERY)
                    .unwrap_or(fence_at);
            }
            () = async {
                match restart_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            }, if tap.tee.is_none() && !fenced => {}
        }
    }
    tap.stop_tee().await;
    // What an observer of the copies has to know: whether it saw all.
    let dropped = tap.dropped_before;
    if dropped > 0 {
        ctx.logger.warning(&format!(
            "{}: ended; {dropped} copies were dropped in all (the copy queue was full)",
            tap.name()
        ));
    } else {
        ctx.logger
            .debug(&format!("{}: ended; no copy was dropped", tap.name()));
    }
    tap.destroy_queues().await;
    lock(&ctx.taps.queue).remove(&id);
    ctx.send(Event::TapStopped { tap: id }).await;
}

/// [`pinout_core::Effect::StartTap`].
pub fn start(ctx: &Arc<Ctx>, spec: TapSpec) {
    let (tx, rx) = mpsc::unbounded_channel();
    let id = spec.tap;
    let mut taps = lock(&ctx.taps.queue);
    let task = spawn("tap", ctx, run_tap(Arc::clone(ctx), spec, rx));
    taps.insert(
        id,
        TapHandle {
            asks: tx,
            task: Some(task),
        },
    );
}

/// [`pinout_core::Effect::AwaitTapDrained`]. Nothing for a tap that is
/// not there: the core has no such tap either.
pub fn await_drained(ctx: &Ctx, tap: u64) {
    if let Some(t) = lock(&ctx.taps.queue).get(&tap) {
        let _ = t.asks.send(Ask::Drain);
    }
}

/// [`pinout_core::Effect::StopTap`]: always answered with
/// [`Event::TapStopped`], also for a tap the runtime does not have.
pub fn stop(ctx: &Arc<Ctx>, tap: u64) {
    let known = lock(&ctx.taps.queue)
        .get(&tap)
        .is_some_and(|t| t.asks.send(Ask::Stop).is_ok());
    if !known {
        let c = Arc::clone(ctx);
        spawn("tap", ctx, async move {
            c.send(Event::TapStopped { tap }).await;
        });
    }
}

/// Ends every tap that is left and waits for it: the last thing before
/// the application's objects are destroyed. The core has ended them by
/// then as a rule; this is for the ones it gave up waiting for.
pub async fn stop_all(ctx: &Arc<Ctx>) {
    let tasks: Vec<JoinHandle<()>> = lock(&ctx.taps.queue)
        .values_mut()
        .filter_map(|t| {
            let _ = t.asks.send(Ask::Stop);
            t.task.take()
        })
        .collect();
    for t in tasks {
        let _ = t.await;
    }
    ctx.out_taps.clear();
    let writers: Vec<OutTap> = lock(&ctx.taps.output).drain().map(|(_, t)| t).collect();
    for t in writers {
        let writer = t.writer;
        drop(t.keep);
        let _ = writer.await;
    }
}

/// The writer of an output tap: adds each line to the queue without
/// waiting for room, and destroys the queue when the tap has ended.
/// Blocking.
fn write_output(
    ctx: &Ctx,
    tap: u64,
    physical: &str,
    mut rx: mpsc::Receiver<TapLine>,
    dropped: &AtomicU64,
) {
    let queue = Queue::open(physical, Mode::Write);
    if let Err(e) = &queue {
        ctx.logger
            .error(&format!("output tap {tap}: cannot open {physical}: {e}"));
    }
    let mut warned = 0u64;
    while let Some(line) = rx.blocking_recv() {
        let fields: Vec<(Type, &[u8])> = line.iter().map(|f| (Type::Utf8, f.as_bytes())).collect();
        let added = queue
            .as_ref()
            .is_ok_and(|q| q.addv(&fields, Type::Tuple).is_ok());
        if !added {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
        let n = dropped.load(Ordering::Relaxed);
        // Said at the first drop and then at every tenfold.
        if n > 0 && n >= warned.saturating_mul(10).max(1) {
            warned = n;
            ctx.logger.warning(&format!(
                "output tap {tap}: its queue is not being read fast enough: {n} line(s) dropped so far"
            ));
        }
    }
    drop(queue);
    let n = dropped.load(Ordering::Relaxed);
    objects::destroy_runtime_queue(ctx, physical);
    ctx.logger.info(&format!(
        "output tap {tap} ended: {n} line(s) dropped in all"
    ));
}

/// [`pinout_core::Effect::StartOutputTap`]: the queue, then the copying.
pub fn start_output_tap(ctx: &Arc<Ctx>, tap: u64, queue: RuntimeQueue, slots: &[OutputTapSlot]) {
    let c = Arc::clone(ctx);
    let ids: Vec<SlotId> = slots.iter().map(|s| s.slot).collect();
    spawn("output tap", ctx, async move {
        let (b, q) = (Arc::clone(&c), queue.clone());
        let created = tokio::task::spawn_blocking(move || {
            objects::create_runtime_queue(&b, &q, &format!("outtap{tap}"))
        })
        .await
        .unwrap_or_else(|e| Err(format!("internal error: {e}")));
        if created.is_ok() {
            let (tx, rx) = mpsc::channel::<TapLine>(TAP_LINES);
            let dropped = Arc::new(AtomicU64::new(0));
            let (b, d) = (Arc::clone(&c), Arc::clone(&dropped));
            let writer = tokio::task::spawn_blocking(move || {
                write_output(&b, tap, &queue.physical, rx, &d);
            });
            c.out_taps.add(tap, &ids, &tx, &dropped);
            lock(&c.taps.output).insert(
                tap,
                OutTap {
                    keep: tx,
                    writer,
                    dropped,
                },
            );
        }
        c.send(Event::OutputTapStarted {
            tap,
            result: created,
        })
        .await;
    });
}

/// The lines each output tap in place has dropped so far, by tap id
/// (status document, spec §12.5).
#[must_use]
pub fn output_drops(ctx: &Ctx) -> Vec<(u64, u64)> {
    let mut all: Vec<(u64, u64)> = lock(&ctx.taps.output)
        .iter()
        .map(|(tap, t)| (*tap, t.dropped.load(Ordering::Relaxed)))
        .collect();
    all.sort_unstable();
    all
}

/// [`pinout_core::Effect::StopOutputTap`]: the copying stops at once;
/// the writer adds what it still holds and destroys the queue.
pub fn stop_output_tap(ctx: &Ctx, tap: u64) {
    ctx.out_taps.remove(tap);
    drop(lock(&ctx.taps.output).remove(&tap));
}
