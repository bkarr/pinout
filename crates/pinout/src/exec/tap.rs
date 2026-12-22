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
//! AwaitTapDrained ─► wait until T is empty ─► SIGTERM the tee ─► it exits
//!                    ─► T still empty ─► TapDrained   (the tee is not started again)
//!   T's depth still for 1 s ─► restart the tee (it forwards what it holds first)
//!   a tee started after the request says `idle`, T counts n ─► n items no
//!     remove can reach: add n placeholders, after which T is "empty" at n
//!     (see `recover_stranded`)
//! StopTap ─► SIGTERM (SIGKILL after 10 s) ─► destroy T and C ─► TapStopped
//! ```
//!
//! **Drain detection.** An `idle` line proves nothing about the moment
//! the core asks: the tee may have taken an item since it wrote it. What
//! does prove that nothing is in hand is the tee's exit: on SIGTERM it
//! forwards the item it holds, however long the original queue makes it
//! wait, and only then exits. When the core asks, no writer writes to T
//! any more, so T stays empty once it is; the tee is stopped then, and T
//! is looked at once more after it has gone.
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

use super::fanout::{GROUP, KILL_AFTER, depth};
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
/// How often the tap queue's depth is looked at while it drains.
pub const DRAIN_POLL: Duration = Duration::from_millis(20);
/// While draining: how long T's depth may stay the same before a tee
/// started before the drain request is replaced (see `run_tap`).
const STILL_FOR: Duration = Duration::from_secs(1);
/// What fills a token-less place in T (see [`recover_stranded`]): it is
/// never taken out, and goes with T.
const PLACEHOLDER: &[u8] = b"pinout: placeholder for a stranded item";
/// Time an add of a placeholder may wait for room.
const PLACEHOLDER_WAIT: Duration = Duration::from_secs(1);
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

fn launch(ctx: &Ctx, spec: &TapSpec) -> Result<Spawned, String> {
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

/// Where a tee's reports go: a change in its count of dropped copies,
/// and its `idle` lines, by its pid.
struct ReportTo {
    drops: mpsc::UnboundedSender<()>,
    idle: mpsc::UnboundedSender<u32>,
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
    fn start_tee(&mut self, to: &ReportTo) -> Result<(), String> {
        let Spawned {
            pid,
            pidfd,
            stdout,
            stderr,
            ..
        } = launch(&self.ctx, &self.spec)?;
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
                let (now, drops, idle, ctx, name) = (
                    Arc::clone(&self.dropped_now),
                    to.drops.clone(),
                    to.idle.clone(),
                    Arc::clone(&self.ctx),
                    self.name(),
                );
                tokio::spawn(async move {
                    let mut lines = BufReader::new(pipe).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line == "idle" {
                            let _ = idle.send(pid);
                            continue;
                        }
                        let Some(counts) = tee::parse_drops(&line) else {
                            continue;
                        };
                        for (queue, n) in counts {
                            if queue == copy {
                                now.store(n, Ordering::Release);
                                let _ = drops.send(());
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

/// `n` items of T that no remove can take: libshr counts an item in the
/// queue and lets a remove through it in two steps, and a process killed
/// between them (a writer that has linked its item, or a tee that has
/// passed the gate) leaves an item counted that no remove is let through
/// to. Later adds do not mend it: each lets one remove through, to the
/// oldest item, so the queue stays that many behind. Adding `n`
/// placeholders lets the tee take the `n` oldest, the real items, and
/// leaves the placeholders behind, to be destroyed with T. An item for
/// which no placeholder could be added is lost; that is logged.
async fn recover_stranded(ctx: &Arc<Ctx>, tap: &str, queue: &str, n: i64) {
    let name = queue.to_owned();
    let added = tokio::task::spawn_blocking(move || {
        let Ok(q) = Queue::open(&name, Mode::Write) else {
            return 0;
        };
        let mut added = 0i64;
        while added < n {
            if !matches!(q.add_timeout(PLACEHOLDER, PLACEHOLDER_WAIT), Ok(true)) {
                break;
            }
            added = added.saturating_add(1);
        }
        added
    })
    .await
    .unwrap_or(0);
    let why = "a process was killed in the middle of a call on the queue";
    if added == n {
        ctx.logger.warning(&format!(
            "{tap}: {n} item(s) in the tap queue could not be taken out ({why}); recovered"
        ));
    } else {
        ctx.logger.error(&format!(
            "{tap}: {n} item(s) in the tap queue could not be taken out ({why}); {} of them are lost",
            n.saturating_sub(added)
        ));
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
    let mut tap = Tap {
        ctx: Arc::clone(&ctx),
        spec,
        tee: None,
        dropped_before: 0,
        dropped_now: Arc::new(AtomicU64::new(0)),
        reported: 0,
    };
    let (drops_tx, mut drops_rx) = mpsc::unbounded_channel::<()>();
    let (idle_tx, mut idle_rx) = mpsc::unbounded_channel::<u32>();
    let report_to = ReportTo {
        drops: drops_tx,
        idle: idle_tx,
    };
    let started = created.and_then(|()| {
        tap.start_tee(&report_to)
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

    // Asked to say when the tap queue has drained; the tee has been told
    // to end for that; the answer has been given.
    let (mut draining, mut term_sent, mut drained) = (false, false, false);
    let mut backoff = BACKOFF_INITIAL;
    let mut tee_started = Instant::now();
    // When the tee is to be started again.
    let mut restart_at: Option<tokio::time::Instant> = None;
    // Items of T that no remove can take (see `recover_stranded`): the
    // depth at which T counts as drained.
    let mut stranded: i64 = 0;
    // The running tee was started after the drain request: its `idle`
    // line rests on removes made after it.
    let mut fresh = false;
    // T's depth while draining, and since when it has not changed.
    let mut still = (-1i64, Instant::now());
    loop {
        if draining && !drained && tap.tee.is_none() {
            // No tee: nothing is in hand.
            let name = tap.spec.tap_queue.physical.clone();
            if depth(&name).unwrap_or(0) <= stranded {
                drained = true;
                restart_at = None;
                ctx.send(Event::TapDrained { tap: id }).await;
            } else if restart_at.is_none() {
                restart_at = Some(tokio::time::Instant::now());
            }
        }
        if tap.tee.is_none() && !drained {
            if let Some(at) = restart_at {
                if tokio::time::Instant::now() >= at {
                    restart_at = None;
                    term_sent = false;
                    tee_started = Instant::now();
                    if let Err(e) = tap.start_tee(&report_to) {
                        ctx.logger
                            .error(&format!("{}: cannot start the tee: {e}", tap.name()));
                        restart_at = tokio::time::Instant::now().checked_add(backoff);
                        backoff = backoff.saturating_mul(2).min(BACKOFF_MAX);
                    } else {
                        fresh = draining;
                    }
                }
            }
        }
        let process = tap.tee.as_ref().map(|t| Arc::clone(&t.process));
        let poll = draining && !term_sent && process.is_some();
        tokio::select! {
            ask = asks.recv() => match ask {
                Some(Ask::Drain) => {
                    draining = true;
                    drained = false;
                    fresh = false;
                    still = (-1, Instant::now());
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
                // After a drain request the queue is looked at first (the
                // top of the loop); a tee is started again only if items
                // are left.
                if !draining {
                    restart_at = tokio::time::Instant::now().checked_add(backoff);
                    backoff = backoff.saturating_mul(2).min(BACKOFF_MAX);
                }
            }
            Some(()) = drops_rx.recv() => tap.report_drops().await,
            () = tokio::time::sleep(DRAIN_POLL), if poll => {
                let name = tap.spec.tap_queue.physical.clone();
                let d = depth(&name).unwrap_or(0);
                if d != still.0 {
                    still = (d, Instant::now());
                }
                if d <= stranded {
                    // Empty, and it stays empty: the tee forwards what it
                    // holds and goes.
                    if let Some(p) = &process {
                        let _ = p.signal(SIGTERM);
                    }
                    term_sent = true;
                } else if !fresh && still.1.elapsed() >= STILL_FOR {
                    // Nothing moves, and this tee's `idle` line, if it
                    // gave one, may be older than the request: it is
                    // replaced by one whose line can be trusted. (A tee
                    // that waits for room in the original queue forwards
                    // what it holds first.)
                    ctx.logger.debug(&format!(
                        "{}: {d} item(s) left in the tap queue and none taken for {} ms; starting the tee again",
                        tap.name(),
                        STILL_FOR.as_millis()
                    ));
                    if let Some(p) = &process {
                        let _ = p.signal(SIGTERM);
                    }
                    term_sent = true;
                }
            }
            Some(pid) = idle_rx.recv() => {
                // A tee started after the request found nothing to take
                // twice in a row, and no writer writes to T any more:
                // whatever T still counts, no remove can reach.
                let current = tap.tee.as_ref().is_some_and(|t| t.pid == pid);
                if draining && !drained && !term_sent && fresh && current {
                    let d = depth(&tap.spec.tap_queue.physical).unwrap_or(0);
                    if d > stranded {
                        let n = d.saturating_sub(stranded);
                        recover_stranded(&ctx, &tap.name(), &tap.spec.tap_queue.physical, n).await;
                        stranded = d;
                    }
                }
            }
            () = async {
                match restart_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            }, if tap.tee.is_none() && !drained => {}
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
