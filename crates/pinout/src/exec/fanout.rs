//! Fan-outs (spec §11.5, BB-7; DESIGN §11): each one a `pinout tee`
//! child that pinout starts once the objects exist, restarts whenever it
//! exits, and stops after the last stage, with time to forward what is
//! left in its source.
//!
//! ```text
//! objects created ─► start(): one supervising task per fan-out
//!                       spawn `pinout tee --from … --to … --copy … --drain 5s`
//!                       stdout: "drops q=n …" ─► counters (log, status)
//!                       exit ─► restart after a backoff, unless stopping
//! last stage stopped ─► stop(): SIGTERM, wait for the drain, SIGKILL after 10 s
//! ```
//!
//! The children carry the instance marker in their environment and have a
//! `proc` line in the manifest under the group `pinout.tee`, so `clean`
//! and the emergency cleanup find them like any instance.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pinout_core::Core;
use pinout_core::event::ManifestChange;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::instance::start_output;
use super::{Ctx, lock, spawn};
use crate::observe::log::Labels;
use crate::observe::output::Source;
use crate::os::pidfd::{Process, SIGKILL, SIGTERM};
use crate::os::spawn::{Env, SpawnSpec, Spawned, Stdio, spawn as spawn_process};
use crate::tee;

/// The built-in group of the tee children (spec §10.8).
pub const GROUP: &str = "pinout.tee";
/// How long a stopping fan-out goes on forwarding what is left (§11.5).
pub const DRAIN: Duration = Duration::from_secs(5);
/// How long a tee gets after SIGTERM before SIGKILL (spec §10.8).
pub const KILL_AFTER: Duration = Duration::from_secs(10);
const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// One output of a fan-out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputSpec {
    /// Logical name.
    pub logical: String,
    /// Physical name.
    pub physical: String,
    /// True if the fan-out waits for room in it.
    pub blocking: bool,
}

/// One fan-out, with physical names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanoutSpec {
    /// Its name in the config.
    pub name: String,
    /// The source queue.
    pub from: String,
    /// The outputs.
    pub outputs: Vec<OutputSpec>,
}

/// The fan-outs of a configuration, with the physical names the core
/// resolved.
#[must_use]
pub fn specs(core: &Core) -> Vec<FanoutSpec> {
    let app = core.app();
    let objects = core.objects();
    let physical = |id: pinout_core::model::ObjectId| {
        objects
            .objects
            .iter()
            .find(|p| p.id == id)
            .map(|p| (p.name.clone(), p.physical.text.clone()))
    };
    app.fanouts
        .iter()
        .filter_map(|f| {
            let (_, from) = physical(f.from)?;
            let outputs =
                f.to.iter()
                    .filter_map(|id| {
                        let (logical, name) = physical(*id)?;
                        Some(OutputSpec {
                            logical,
                            physical: name,
                            blocking: f.blocking.contains(id),
                        })
                    })
                    .collect();
            Some(FanoutSpec {
                name: f.name.clone(),
                from,
                outputs,
            })
        })
        .collect()
}

/// The fan-outs of the running application.
#[derive(Debug, Default)]
pub struct Fanouts {
    specs: Mutex<Vec<FanoutSpec>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    running: Mutex<BTreeMap<u32, Arc<Process>>>,
    stopping: AtomicBool,
    stop: Notify,
    /// Dropped copies by fan-out and output (logical names).
    drops: Mutex<BTreeMap<(String, String), u64>>,
}

impl Fanouts {
    /// Sets what [`start`] will run.
    pub fn configure(&self, specs: Vec<FanoutSpec>) {
        *lock(&self.specs) = specs;
    }

    /// Dropped copies so far: fan-out, output, count.
    #[must_use]
    pub fn drops(&self) -> Vec<(String, String, u64)> {
        lock(&self.drops)
            .iter()
            .map(|((f, o), n)| (f.clone(), o.clone(), *n))
            .collect()
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
}

fn launch(ctx: &Arc<Ctx>, spec: &FanoutSpec) -> Result<Spawned, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find the pinout binary: {e}"))?;
    let mut argv: Vec<std::ffi::OsString> = vec![
        exe.clone().into(),
        "tee".into(),
        "--from".into(),
        (&spec.from).into(),
    ];
    for o in &spec.outputs {
        argv.push(if o.blocking { "--to" } else { "--copy" }.into());
        argv.push((&o.physical).into());
    }
    argv.push("--drain".into());
    argv.push(pinout_core::units::print_duration(DRAIN).into());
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

/// Reads the tee's report lines and keeps the drop counters. Blocking;
/// ends at the end of the stream.
fn read_reports(ctx: &Ctx, spec: &FanoutSpec, stdout: std::process::ChildStdout) {
    // The tee counts from zero each time it starts.
    let mut seen: BTreeMap<String, u64> = BTreeMap::new();
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let Some(counts) = tee::parse_drops(&line) else {
            continue;
        };
        for (physical, n) in counts {
            let before = seen.insert(physical.clone(), n).unwrap_or(0);
            let more = n.saturating_sub(before);
            if more == 0 {
                continue;
            }
            let logical = spec
                .outputs
                .iter()
                .find(|o| o.physical == physical)
                .map_or(physical, |o| o.logical.clone());
            let total = {
                let mut drops = lock(&ctx.fanouts.drops);
                let total = drops
                    .entry((spec.name.clone(), logical.clone()))
                    .or_insert(0);
                *total = total.saturating_add(more);
                *total
            };
            ctx.logger.warning(&format!(
                "fan-out `{}`: output `{logical}` is full: {total} item(s) dropped so far",
                spec.name
            ));
        }
    }
}

async fn supervise(ctx: Arc<Ctx>, index: u32, spec: FanoutSpec) {
    let f = &ctx.fanouts;
    let mut backoff = BACKOFF_INITIAL;
    while !f.stopping() {
        let started = Instant::now();
        match launch(&ctx, &spec) {
            Err(e) => ctx
                .logger
                .error(&format!("fan-out `{}`: cannot start: {e}", spec.name)),
            Ok(Spawned {
                pid,
                pidfd,
                stdout,
                stderr,
                ..
            }) => match Process::new(pidfd) {
                Err(e) => ctx.logger.error(&format!(
                    "fan-out `{}`: cannot watch pid {pid}: {e}",
                    spec.name
                )),
                Ok(process) => {
                    let process = Arc::new(process);
                    let proc_line = |added: bool| {
                        let (group, index) = (GROUP.to_owned(), index);
                        ctx.objects.record(&if added {
                            ManifestChange::ProcAdded { group, index, pid }
                        } else {
                            ManifestChange::ProcRemoved { group, index, pid }
                        });
                    };
                    proc_line(true);
                    lock(&f.running).insert(index, Arc::clone(&process));
                    ctx.logger.debug(&format!(
                        "fan-out `{}` started (pid {pid}): {} -> {} output(s)",
                        spec.name,
                        spec.from,
                        spec.outputs.len()
                    ));
                    let labels = Labels::new(None, GROUP, index).with_pid(pid);
                    start_output(&ctx, None, stderr, Source::new(labels), None);
                    let reader = stdout.map(|out| {
                        let (c, s) = (Arc::clone(&ctx), spec.clone());
                        tokio::task::spawn_blocking(move || read_reports(&c, &s, out))
                    });
                    // A stop request that arrived while it was starting.
                    if f.stopping() {
                        let _ = process.signal(SIGTERM);
                    }
                    let status = process.wait().await;
                    if let Some(r) = reader {
                        let _ = r.await;
                    }
                    lock(&f.running).remove(&index);
                    proc_line(false);
                    if f.stopping() {
                        return;
                    }
                    let how = status.map_or_else(|e| e.to_string(), |s| s.to_string());
                    ctx.logger.warning(&format!(
                        "fan-out `{}` ended unexpectedly ({how}); restarting it",
                        spec.name
                    ));
                }
            },
        }
        if started.elapsed() >= KILL_AFTER {
            backoff = BACKOFF_INITIAL;
        }
        tokio::select! {
            () = tokio::time::sleep(backoff) => {}
            () = f.stop.notified() => {}
        }
        backoff = backoff.saturating_mul(2).min(BACKOFF_MAX);
    }
    // The stop came while no tee was running (it had ended unexpectedly
    // and was waiting to be started again): what is left in the source is
    // still forwarded (spec §11.5).
    last_drain(&ctx, index, &spec).await;
}

/// The depth of a queue; `None` if it cannot be opened.
pub(super) fn depth(name: &str) -> Option<i64> {
    shr::Queue::open(name, shr::Mode::Read)
        .ok()
        .map(|q| q.count())
}

/// Runs one more tee for a fan-out that is stopping without one, if its
/// source holds items: until the source is empty, for at most [`DRAIN`].
async fn last_drain(ctx: &Arc<Ctx>, index: u32, spec: &FanoutSpec) {
    let f = &ctx.fanouts;
    if depth(&spec.from).unwrap_or(0) <= 0 {
        return;
    }
    let Ok(Spawned {
        pid, pidfd, stderr, ..
    }) = launch(ctx, spec)
    else {
        return;
    };
    let Ok(process) = Process::new(pidfd) else {
        return;
    };
    let process = Arc::new(process);
    let (group, i) = (GROUP.to_owned(), index);
    ctx.objects.record(&ManifestChange::ProcAdded {
        group: group.clone(),
        index: i,
        pid,
    });
    lock(&f.running).insert(index, Arc::clone(&process));
    ctx.logger.debug(&format!(
        "fan-out `{}`: forwarding what is left (pid {pid})",
        spec.name
    ));
    let labels = Labels::new(None, GROUP, index).with_pid(pid);
    start_output(ctx, None, stderr, Source::new(labels), None);
    // It is told to end only once the source is empty: a tee that has
    // not installed its handlers yet would die of the signal.
    let started = Instant::now();
    while started.elapsed() < DRAIN
        && process.exit_status().is_none()
        && depth(&spec.from).unwrap_or(0) > 0
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = process.signal(SIGTERM);
    let _ = process.wait().await;
    lock(&f.running).remove(&index);
    ctx.objects
        .record(&ManifestChange::ProcRemoved { group, index, pid });
}

/// Starts every fan-out (spec §6.2 step 6: after the objects, before the
/// first stage).
pub fn start(ctx: &Arc<Ctx>) {
    let specs = lock(&ctx.fanouts.specs).clone();
    let mut tasks = lock(&ctx.fanouts.tasks);
    for (i, spec) in specs.into_iter().enumerate() {
        let index = u32::try_from(i).unwrap_or(u32::MAX);
        tasks.push(spawn(
            "fan-out",
            ctx,
            supervise(Arc::clone(ctx), index, spec),
        ));
    }
}

/// Stops every fan-out and waits for it (spec §11.5): each forwards what
/// is left in its source, for at most [`DRAIN`], and exits; one that is
/// still there after [`KILL_AFTER`] is killed.
pub async fn stop(ctx: &Arc<Ctx>) {
    let f = &ctx.fanouts;
    f.stopping.store(true, Ordering::Release);
    f.stop.notify_waiters();
    let tasks: Vec<JoinHandle<()>> = std::mem::take(&mut *lock(&f.tasks));
    if tasks.is_empty() {
        return;
    }
    let running: Vec<Arc<Process>> = lock(&f.running).values().cloned().collect();
    for p in &running {
        let _ = p.signal(SIGTERM);
    }
    let all = async {
        for t in tasks {
            let _ = t.await;
        }
    };
    tokio::pin!(all);
    if tokio::time::timeout(KILL_AFTER, &mut all).await.is_err() {
        ctx.logger
            .warning("a fan-out did not stop in time; killing it");
        let running: Vec<Arc<Process>> = lock(&f.running).values().cloned().collect();
        for p in &running {
            let _ = p.signal_group(SIGKILL);
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut all).await;
    }
    let drops = f.drops();
    if !drops.is_empty() {
        let text: Vec<String> = drops
            .iter()
            .map(|(fanout, output, n)| format!("{fanout}/{output}={n}"))
            .collect();
        ctx.logger
            .info(&format!("fan-out drops in all: {}", text.join(" ")));
    }
}
