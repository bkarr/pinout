//! The tasks of one launch of an instance (spec §7, DESIGN §7.3 to §7.6):
//! launch, exit watcher, readiness, stop, kill and the on-stop actions.
//!
//! Each task takes what the core rendered, does its part, and reports
//! back with the events the effect's contract names. None of them decides
//! anything: what follows an exit or a failed check is the core's
//! business.

use std::process::{ChildStderr, ChildStdin, ChildStdout};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pinout_core::event::{
    ActionsOutcome, CheckOutcome, Event, ExitStatus, Gen, LaunchFailure, SlotRef,
};
use pinout_core::plan::{ActionPlan, LatePlan, LaunchPlan, OutputPlan, StepPlan, StepPlanAction};
use tokio::sync::{mpsc, watch};

use super::{Ctx, lock, managed, spawn};
use crate::observe::log::{InstanceLogger, Labels};
use crate::observe::output::{
    self, CHANNEL_LINES, FileSink, MAX_LINE, Output, ReadyLine, Source, Stream,
};
use crate::os::pidfd::{self, Process, SIGKILL};
use crate::os::spawn::{Env, ExtraFd, SpawnSpec, Spawned, spawn as spawn_process};
use crate::task::start::{self, ReadyOutcome, ShellContext};
use crate::task::stop::{self, KILL_WAIT, StopContext, StopOutcome};
use crate::task::{action, start::CheckOutcome as PreCheck};

/// How long an instance that has exited is remembered (see
/// [`watch_exit`]).
pub const LINGER: Duration = Duration::from_secs(10);

/// A launched instance: its process and what the later tasks need.
#[derive(Debug)]
pub struct Instance {
    /// The launch it belongs to.
    pub generation: Gen,
    /// The process.
    pub process: Arc<Process>,
    /// A logger that carries the instance's fields, pid included.
    pub log: InstanceLogger,
    /// The launch plan, shared with the core. The context of the
    /// instance's shell commands is made from it when one runs: a copy
    /// of the environment kept per instance would dominate pinout's
    /// memory with hundreds of instances (NF-5a).
    pub plan: Arc<LaunchPlan>,
    /// The write end of its stdin (P-13); dropped when it exits.
    stdin: Mutex<Option<ChildStdin>>,
    /// The sending side of its managed channel (MP-1); dropped when it
    /// exits.
    channel: Mutex<Option<managed::Channel>>,
    /// Its output, for a `ready.line` check (P-6d).
    ready_line: Option<Arc<ReadyLine>>,
}

impl Instance {
    /// Queues a line for the managed channel. An error if the instance
    /// has none, or the line could not be queued.
    fn managed_send(&self, line: String) -> Result<(), String> {
        match lock(&self.channel).as_ref() {
            None => Err("the instance has no managed channel".to_owned()),
            Some(c) if c.send(line) => Ok(()),
            Some(_) => Err("the managed channel is closed or not being read".to_owned()),
        }
    }
}

/// [`pinout_core::Effect::ManagedSend`]: queues `line` for the channel
/// of this launch. Dropped silently if the launch is over or its channel
/// is closed; the line is never logged, since it may hold a secret.
pub fn managed_send(ctx: &Ctx, slot: SlotRef, line: String) {
    if let Some(inst) = instance(ctx, slot) {
        if inst.managed_send(line).is_err() && inst.process.exit_status().is_none() {
            inst.log
                .debug("a managed message could not be queued and was dropped");
        }
    }
}

/// The instance of a launch, if it has a process.
fn instance(ctx: &Ctx, slot: SlotRef) -> Option<Arc<Instance>> {
    lock(&ctx.instances)
        .get(&slot.slot)
        .filter(|i| i.generation == slot.generation)
        .cloned()
}

/// The core's form of an exit status.
#[must_use]
pub const fn exit_status(status: pidfd::ExitStatus) -> ExitStatus {
    match status {
        pidfd::ExitStatus::Exited(code) => ExitStatus::Code(code),
        pidfd::ExitStatus::Signaled {
            signal,
            core_dumped,
        } => ExitStatus::Signal {
            signal,
            core: core_dumped,
        },
    }
}

/// Resolves when the launch has been cancelled.
async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|c| *c).await.is_err() {
        // The executor has forgotten the launch without cancelling it.
        std::future::pending::<()>().await;
    }
}

/// The context for an instance's shell commands when `needed`; else one
/// that costs nothing, for a call that will not run a command.
fn shell_if(ctx: &Ctx, plan: &LaunchPlan, needed: bool) -> ShellContext {
    if needed {
        shell_context(ctx, plan)
    } else {
        ShellContext {
            shell: ctx.shell.clone(),
            cwd: None,
            env: Env::Same,
        }
    }
}

fn shell_context(ctx: &Ctx, plan: &LaunchPlan) -> ShellContext {
    ShellContext {
        shell: ctx.shell.clone(),
        cwd: Some(ctx.abs(&plan.cwd.text)),
        env: Env::Exact(
            plan.env
                .iter()
                .map(|e| ((&e.name).into(), (&e.value.text).into()))
                .collect(),
        ),
    }
}

/// Starts the readers of a child's output (spec §12.2): into pinout's log,
/// or into the slot's own rotating file.
pub fn start_output(
    ctx: &Arc<Ctx>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    source: Source,
    file: Option<&str>,
) {
    let source = Arc::new(source);
    let tx = match file {
        None => ctx.output.clone(),
        Some(path) => {
            let path = ctx.abs(path);
            let (max_size, keep) = ctx.rotation;
            match FileSink::open(&path, max_size, keep) {
                Ok(sink) => {
                    let (tx, rx) = mpsc::channel::<Output>(CHANNEL_LINES);
                    let logger = ctx.logger.clone();
                    let name = path.display().to_string();
                    let started = std::thread::Builder::new()
                        .name("output-file".to_owned())
                        .spawn(move || {
                            if let Err(e) = sink.run(rx) {
                                logger.error(&format!("cannot write output file {name}: {e}"));
                            }
                        });
                    match started {
                        Ok(_) => tx,
                        Err(e) => {
                            ctx.logger.error(&format!(
                                "cannot start the writer of {}: {e}; output goes to the log",
                                path.display()
                            ));
                            ctx.output.clone()
                        }
                    }
                }
                Err(e) => {
                    ctx.logger.error(&format!(
                        "cannot open output file {}: {e}; output goes to the log",
                        path.display()
                    ));
                    ctx.output.clone()
                }
            }
        }
    };
    let streams = [
        (stdout.map(output::pipe_reader), Stream::Stdout),
        (stderr.map(output::pipe_reader), Stream::Stderr),
    ];
    for (reader, stream) in streams {
        match reader {
            None => {}
            Some(Ok(reader)) => {
                let (source, tx) = (Arc::clone(&source), tx.clone());
                spawn("output reader", ctx, async move {
                    output::pump(reader, source, stream, tx, MAX_LINE).await;
                });
            }
            Some(Err(e)) => ctx.logger.error(&format!(
                "cannot read the output of {}: {e}",
                source.short_name()
            )),
        }
    }
}

/// [`pinout_core::Effect::Launch`]: pre-check, spawn, exit watcher, output
/// readers (spec §7.2). Sends exactly one of `Spawned` and `LaunchFailed`.
pub async fn launch(
    ctx: Arc<Ctx>,
    slot: SlotRef,
    plan: Arc<LaunchPlan>,
    mut cancel: watch::Receiver<bool>,
) {
    let labels = Labels::new(plan.stage.as_deref(), &plan.group_name, plan.index);
    let log = ctx.logger.instance(labels.clone());
    let fail = |f: LaunchFailure| Event::LaunchFailed(slot, f);

    if let Some(check) = &plan.pre_check {
        let shell = shell_context(&ctx, &plan);
        let outcome = tokio::select! {
            biased;
            () = cancelled(&mut cancel) => None,
            o = start::pre_check(check, &shell, &log) => Some(o),
        };
        match outcome {
            None => return ctx.send(fail(LaunchFailure::Cancelled)).await,
            Some(PreCheck::Passed { .. }) => {}
            Some(PreCheck::Failed { attempts, last }) => {
                let why = format!("pre-check failed: {last} ({attempts} attempt(s))");
                return ctx.send(fail(LaunchFailure::PreCheck(why))).await;
            }
        }
    }
    if *cancel.borrow() {
        return ctx.send(fail(LaunchFailure::Cancelled)).await;
    }

    let mut spec = SpawnSpec::from_launch(&plan);
    spec.cwd = Some(ctx.abs(&plan.cwd.text));
    // A managed group: the child gets one end of a socket pair as fd 3
    // (MP-1); the plan's environment already announces it.
    let pending = if plan.settings.is_some() {
        match managed::pair() {
            Ok((theirs, ours)) => {
                spec.extra_fd = Some(ExtraFd {
                    fd: theirs,
                    target: managed::CHILD_FD,
                });
                Some(ours)
            }
            Err(e) => {
                let why = format!("cannot make the managed channel: {e}");
                return ctx.send(fail(LaunchFailure::Spawn(why))).await;
            }
        }
    } else {
        None
    };
    let child = match spawn_process(spec) {
        Ok(c) => c,
        Err(e) => return ctx.send(fail(LaunchFailure::Spawn(e.to_string()))).await,
    };
    let Spawned {
        pid,
        pidfd,
        stdin,
        stdout,
        stderr,
    } = child;
    let process = match Process::new(pidfd) {
        Ok(p) => Arc::new(p),
        Err(e) => {
            // Without a registered pidfd the exit could never be seen:
            // the process must not be left running. It is our child, not
            // yet reaped, so the pid is still its own.
            if let Ok(fd) = pidfd::PidFd::open(pid) {
                let _ = fd.signal_group_while_unreaped(SIGKILL);
                let _ = fd.wait_exited_blocking(Some(KILL_WAIT));
                let _ = fd.try_reap();
            }
            let why = format!("cannot watch pid {pid}: {e}");
            return ctx.send(fail(LaunchFailure::Spawn(why))).await;
        }
    };
    let log = log.with_pid(pid);
    let file = match &plan.output {
        OutputPlan::File(path) => Some(path.text.as_str()),
        _ => None,
    };
    // `output = "null"` and `"inherit"` have no reader: validation refuses
    // `ready.line` there.
    let ready_line = plan.ready_line.then(|| Arc::new(ReadyLine::default()));
    let source = Source::with_levels(labels.with_pid(pid), plan.stdout_level, plan.stderr_level)
        .tapped(slot.slot, Arc::clone(&ctx.out_taps))
        .watched(ready_line.clone());
    let (channel, reading) = match pending.map(|p| managed::start_writer(&ctx, p)) {
        Some((channel, reading)) => (Some(channel), Some(reading)),
        None => (None, None),
    };
    let inst = Arc::new(Instance {
        generation: slot.generation,
        process: Arc::clone(&process),
        log,
        plan: Arc::clone(&plan),
        stdin: Mutex::new(stdin),
        channel: Mutex::new(channel),
        ready_line,
    });
    lock(&ctx.instances).insert(slot.slot, Arc::clone(&inst));
    start_output(&ctx, stdout, stderr, source, file);

    // `Spawned` goes first, and only then are the watcher and the reader
    // of the managed channel started, so the supervisor never sees the
    // exit or a message of a process it has not heard of.
    ctx.send(Event::Spawned(slot, pid)).await;
    let reader = reading.map(|socket| {
        let shared = Arc::new(managed::Shared::default());
        let task = tokio::spawn(super::CatchUnwind::new(managed::read(
            Arc::clone(&ctx),
            slot,
            socket,
            Arc::clone(&shared),
            Arc::clone(&process),
            inst.log.clone(),
        )));
        (shared, task)
    });
    let c = Arc::clone(&ctx);
    spawn("exit watcher", &ctx, async move {
        watch_exit(c, slot, inst, reader).await;
    });
}

/// The reader of a launch's managed channel, as its exit watcher holds
/// it.
type ChannelReader = (
    Arc<managed::Shared>,
    tokio::task::JoinHandle<Result<bool, String>>,
);

/// The exit watcher (DESIGN §7.5): waits for the exit, reaps the process
/// exactly once, and reports it. Runs for every process, whatever the
/// core has done since.
async fn watch_exit(
    ctx: Arc<Ctx>,
    slot: SlotRef,
    inst: Arc<Instance>,
    reader: Option<ChannelReader>,
) {
    let status = loop {
        match inst.process.wait().await {
            Ok(status) => break status,
            Err(e) => {
                inst.log
                    .error(&format!("cannot wait for the process: {e}; trying again"));
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    // End-of-file on a stdin nobody reads any more.
    drop(lock(&inst.stdin).take());
    // The managed channel ends with the process: nothing more is written,
    // and the reader forwards what the process still sent, so its last
    // messages come before its exit.
    drop(lock(&inst.channel).take());
    let closed_told = match reader {
        None => None,
        Some((shared, task)) => {
            shared.process_exited();
            match task.await {
                Ok(Ok(told)) => Some(told),
                Ok(Err(message)) => {
                    ctx.logger.critical(&format!(
                        "internal error: task `managed reader` panicked: {message}"
                    ));
                    ctx.send(Event::TaskPanicked("managed reader".to_owned()))
                        .await;
                    Some(false)
                }
                Err(_) => Some(false),
            }
        }
    };
    ctx.send(Event::Exited(slot, exit_status(status))).await;
    if closed_told == Some(false) {
        // Sent once for every channel; the core ignores it for a launch
        // that is over.
        ctx.send(Event::ManagedClosed(slot)).await;
    }
    // The instance is kept a little longer, for the on-stop actions of
    // this launch (they log with its fields), and then forgotten, with
    // its pidfd: a slot that is never launched again (scaled away,
    // stopped for good) must not hold one for ever.
    drop(inst);
    tokio::time::sleep(LINGER).await;
    let mut all = lock(&ctx.instances);
    if all
        .get(&slot.slot)
        .is_some_and(|i| i.generation == slot.generation)
    {
        all.remove(&slot.slot);
    }
}

/// [`pinout_core::Effect::AwaitReady`]: the ready check or the settle
/// time, then the on-ready actions (spec §7.3). Says nothing more once
/// cancelled.
pub async fn await_ready(
    ctx: Arc<Ctx>,
    slot: SlotRef,
    settle: Duration,
    late: Arc<LatePlan>,
    mut cancel: watch::Receiver<bool>,
) {
    let Some(inst) = instance(&ctx, slot) else {
        let why = "internal error: no process to wait for".to_owned();
        return ctx
            .send(Event::Readiness(slot, CheckOutcome::Failed(why)))
            .await;
    };
    let shell = shell_if(&ctx, &inst.plan, late.ready.is_some());
    let outcome = tokio::select! {
        biased;
        () = cancelled(&mut cancel) => return,
        r = start::readiness(
            late.ready.as_ref(),
            settle,
            &shell,
            &inst.process,
            &inst.log,
            inst.ready_line.as_deref(),
        ) => r,
    };
    let outcome = match outcome {
        Ok(ReadyOutcome::Ready { .. }) => CheckOutcome::Ok,
        Ok(ReadyOutcome::Failed { attempts, last }) => CheckOutcome::Failed(format!(
            "ready check failed: {last} ({attempts} attempt(s))"
        )),
        // The exit watcher reports the exit, and the core fails the start
        // on that (P-6a).
        Ok(ReadyOutcome::Exited(_)) => return,
        Err(e) => CheckOutcome::Failed(format!("cannot wait for the process: {e}")),
    };
    let ready = outcome == CheckOutcome::Ok;
    ctx.send(Event::Readiness(slot, outcome)).await;
    if !ready || late.on_ready.is_empty() || *cancel.borrow() {
        return;
    }
    let result = match action::on_ready(&late.on_ready, &inst.log) {
        action::ActionsOutcome::Done { failed } => ActionsOutcome {
            failed: u32::try_from(failed).unwrap_or(u32::MAX),
            required_failed: false,
        },
        action::ActionsOutcome::RequiredFailed { .. } => ActionsOutcome {
            failed: 1,
            required_failed: true,
        },
    };
    ctx.send(Event::OnReady(slot, result)).await;
}

/// [`pinout_core::Effect::Stop`]: the stop algorithm of spec §7.5. The
/// exit itself is the exit watcher's to report.
pub async fn stop(
    ctx: Arc<Ctx>,
    slot: SlotRef,
    steps: Arc<[StepPlan]>,
    grace: Duration,
    signal_group: bool,
) {
    let Some(inst) = instance(&ctx, slot) else {
        // Already reaped and replaced; its `Exited` is on its way or has
        // been handled.
        return;
    };
    let uses_shell = steps
        .iter()
        .any(|s| matches!(s.action, StepPlanAction::Shell { .. }));
    let shell = shell_if(&ctx, &inst.plan, uses_shell);
    // The one line the runtime writes by itself (MP-7).
    let request = || inst.managed_send("stop".to_owned());
    let stop_ctx = StopContext {
        shell: &shell,
        signal_group,
        // The core has worked the grace period out; the steps' own waits
        // can only confirm it.
        grace_min: grace,
        kill_wait: KILL_WAIT,
        request: Some(&request),
    };
    match stop::stop(&inst.process, &steps, &stop_ctx, &inst.log).await {
        Ok(StopOutcome::Exited { .. }) => {}
        Ok(StopOutcome::Detached) => ctx.send(Event::StopDetached(slot)).await,
        Err(e) => inst.log.error(&format!("the stop sequence failed: {e}")),
    }
}

/// [`pinout_core::Effect::Kill`]: SIGKILL now; `StopDetached` if the
/// process is still there 5 s later.
pub async fn kill(ctx: Arc<Ctx>, slot: SlotRef, signal_group: bool) {
    let Some(inst) = instance(&ctx, slot) else {
        return;
    };
    if let Err(e) = inst.process.send(SIGKILL, signal_group) {
        inst.log.error(&format!("cannot send SIGKILL: {e}"));
    }
    match inst.process.wait_for(KILL_WAIT).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            inst.log.critical(
                "unkillable: the process survived SIGKILL; it is left running and watched",
            );
            ctx.send(Event::StopDetached(slot)).await;
        }
        Err(e) => inst.log.error(&format!("cannot wait for the process: {e}")),
    }
}

/// [`pinout_core::Effect::RunOnStop`]: the on-stop actions (P-7b).
pub async fn on_stop(ctx: Arc<Ctx>, slot: SlotRef, actions: Arc<[ActionPlan]>) {
    match instance(&ctx, slot) {
        Some(inst) => {
            action::on_stop(&actions, &inst.log);
        }
        None => {
            let log = ctx.logger.instance(Labels::default());
            action::on_stop(&actions, &log);
        }
    }
    ctx.send(Event::OnStopDone(slot)).await;
}
