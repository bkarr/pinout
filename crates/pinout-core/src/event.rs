//! Events and effects: the whole interface between the pure supervisor
//! core and the runtime that drives it (DESIGN §6.2).
//!
//! The runtime turns everything that happens (a command, a signal, an
//! exit, a timer) into an [`Event`], stamps it with the time it observed
//! it, and passes it to [`crate::Core::handle`]. The core answers with a
//! list of [`Effect`]s. Each effect names the events the runtime must send
//! back when it has carried it out.
//!
//! Every event about a process carries a [`SlotRef`]: the slot and the
//! generation it belongs to. The core ignores events of an earlier
//! generation, and timers whose [`Epoch`] is no longer current, so late
//! news is harmless.

use std::sync::Arc;
use std::time::Duration;

use crate::control::{Reply, ReplyTo, Request};
use crate::model::LogLevel;
use crate::plan::{
    ActionPlan, HookPlan, JobPlan, LatePlan, LaunchPlan, ObjectPlan, StepPlan, WatchPlan,
};
use crate::slot::eval::{EvalDone, EvalJob};

/// A point on the runtime's monotonic clock, as an offset from an origin
/// the runtime chooses (normally its own start). The core never reads a
/// clock: time enters only as the `now` argument of
/// [`crate::Core::handle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Time(Duration);

impl Time {
    /// The origin.
    pub const ZERO: Self = Self(Duration::ZERO);

    /// The time `d` after the origin.
    #[must_use]
    pub const fn from_origin(d: Duration) -> Self {
        Self(d)
    }

    /// The time `ms` milliseconds after the origin.
    #[must_use]
    pub const fn from_millis(ms: u64) -> Self {
        Self(Duration::from_millis(ms))
    }

    /// The offset from the origin.
    #[must_use]
    pub const fn since_origin(self) -> Duration {
        self.0
    }

    /// This time plus `d`, saturating.
    #[must_use]
    pub fn plus(self, d: Duration) -> Self {
        Self(self.0.saturating_add(d))
    }

    /// The time from `earlier` to this time; zero if `earlier` is later.
    #[must_use]
    pub fn since(self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }
}

/// Identifies a slot for the life of the application instance. Never
/// reused, not even after the slot is deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SlotId(pub u32);

/// A launch generation. Generations are global and only grow, so a
/// [`SlotRef`] names one launch of one slot, for ever.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Gen(pub u64);

/// One launch of one slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SlotRef {
    /// The slot.
    pub slot: SlotId,
    /// The launch.
    pub generation: Gen,
}

/// Distinguishes the settings of one timer key. A timer event whose epoch
/// is not the latest one set for its key is ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Epoch(pub u64);

/// What a timer is for. Setting a key again replaces the earlier setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TimerKey {
    /// A slot's backoff delay is over (S-4).
    Backoff(SlotId),
    /// A slot has been ready for `backoff_reset` (S-4).
    ReadyReset(SlotId),
    /// A slot's `max_runtime` has expired (BB-4).
    MaxRuntime(SlotId),
    /// The stage being stopped has reached `stage_stop_timeout` (§6.3).
    StageStop,
    /// The processes killed at the ceiling have had their 5 s.
    StageKill,
    /// The processes killed by an escalation have had their 5 s.
    Escalate,
    /// A job is due (H-5).
    Job(u32),
}

/// How a process ended (S-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitStatus {
    /// It exited with this status.
    Code(i32),
    /// It was killed by a signal.
    Signal {
        /// The signal number.
        signal: i32,
        /// True if it dumped core.
        core: bool,
    },
}

impl ExitStatus {
    /// True unless the process exited with status 0.
    #[must_use]
    pub const fn is_failure(self) -> bool {
        !matches!(self, Self::Code(0))
    }
}

impl std::fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Code(c) => write!(f, "exit status {c}"),
            Self::Signal {
                signal,
                core: false,
            } => write!(f, "signal {signal}"),
            Self::Signal { signal, core: true } => write!(f, "signal {signal} (core dumped)"),
        }
    }
}

/// Why a launch produced no process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchFailure {
    /// The pre-check failed, with every retry used up (P-5).
    PreCheck(String),
    /// The process could not be spawned.
    Spawn(String),
    /// The core cancelled the launch before the process was spawned.
    Cancelled,
}

/// Result of the readiness phase (P-6, P-6c).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Ready: the check passed, or the settle time went by.
    Ok,
    /// Not ready: every attempt failed or timed out.
    Failed(String),
}

/// Result of the on-ready actions (P-7).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ActionsOutcome {
    /// Number of actions that failed (each already logged, P-7c).
    pub failed: u32,
    /// True if an action marked `required` failed (P-7d).
    pub required_failed: bool,
}

/// Why object creation failed (SO-4a).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectFailure {
    /// The physical name.
    pub name: String,
    /// True if the name already existed (exit code 3).
    pub exists: bool,
    /// What went wrong.
    pub message: String,
}

/// The three hook points (H-4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookPoint {
    /// Before objects are created.
    AtStart,
    /// When the application becomes Running.
    AtReady,
    /// After the last stage has stopped, before objects are destroyed.
    AtExit,
}

/// A signal delivered to pinout (C-6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sig {
    /// SIGTERM.
    Term,
    /// SIGINT.
    Int,
    /// SIGHUP.
    Hup,
}

/// How a job run ended (H-5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    /// It exited.
    Exited(ExitStatus),
    /// It ran into its timeout and was killed.
    TimedOut,
    /// It could not be started.
    Failed(String),
}

/// Everything that can happen to the core.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Event {
    /// Begin the run: at_start hooks, objects, stages (spec §6.2 from
    /// step 5). Sent once, first.
    Start,
    /// The hooks of [`Effect::RunHooks`] have all run.
    HooksDone {
        /// Which hooks.
        point: HookPoint,
        /// True if a hook marked `required` failed (H-4a).
        required_failed: bool,
    },
    /// Answer to [`Effect::CreateObjects`]. On failure the runtime has
    /// already destroyed what it had created (SO-4a).
    ObjectsCreated(Result<(), ObjectFailure>),
    /// Answer to [`Effect::DestroyObjects`]. Failures were logged (SO-4b).
    ObjectsDestroyed {
        /// Number of objects that could not be destroyed.
        failures: u32,
    },
    /// A control line, parsed (see [`crate::control::parse`]).
    Command(Request),
    /// A signal.
    Signal(Sig),
    /// Answer to [`Effect::EvalInstance`].
    SlotEvaluated(SlotRef, Box<EvalDone>),
    /// Answer to [`Effect::Launch`]: the process is running.
    Spawned(SlotRef, u32),
    /// Answer to [`Effect::Launch`]: there is no process.
    LaunchFailed(SlotRef, LaunchFailure),
    /// First answer to [`Effect::AwaitReady`].
    Readiness(SlotRef, CheckOutcome),
    /// Second answer to [`Effect::AwaitReady`], sent only after
    /// `Readiness(Ok)` and only if there are on-ready actions.
    OnReady(SlotRef, ActionsOutcome),
    /// The process has exited and has been reaped. Sent by the exit
    /// watcher for every process, whatever the core has done since.
    Exited(SlotRef, ExitStatus),
    /// Answer to [`Effect::Stop`] or [`Effect::Kill`] when the process
    /// survived SIGKILL (P-10b). Its exit watcher keeps running.
    StopDetached(SlotRef),
    /// Answer to [`Effect::RunOnStop`].
    OnStopDone(SlotRef),
    /// A timer set by [`Effect::SetTimer`] is due.
    Timer(TimerKey, Epoch),
    /// Answer to [`Effect::RunJob`].
    JobFinished {
        /// The job, by its index in the job list.
        job: u32,
        /// How it ended.
        outcome: JobOutcome,
    },
    /// A watch saw a settled change (H-6); the index is into the watch list.
    WatchFired(u32),
    /// A runtime task panicked (DESIGN §14.3). Leads to an orderly abort.
    TaskPanicked(String),
}

/// The objects to create, in order (spec §5.3).
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectSet {
    /// Physical name of the main control queue: created first, destroyed
    /// last (SO-3).
    pub control: String,
    /// Its depth (SO-3b).
    pub control_depth: u32,
    /// Group control queues: group name and physical name (I-6).
    pub group_controls: Vec<(String, String)>,
    /// The configured objects, in config order.
    pub objects: Vec<ObjectPlan>,
}

/// A line for pinout's log. Command audit lines (C-1c) have `audit` set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    /// Level.
    pub level: LogLevel,
    /// Text. Never contains secret values.
    pub message: String,
    /// The instance it is about, if any (O-1c).
    pub slot: Option<SlotLabel>,
    /// True for the audit trail of control commands.
    pub audit: bool,
}

/// The fields that identify an instance in logs and notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotLabel {
    /// Stage name; `None` for a tool group.
    pub stage: Option<String>,
    /// Group name.
    pub group: String,
    /// Slot index.
    pub index: u32,
    /// Pid of the launch concerned, if a process exists.
    pub pid: Option<u32>,
}

/// A lifecycle event for the notification queue and event hooks (spec
/// §12.7). `name` is one of [`crate::model::EVENTS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    /// The event name.
    pub name: &'static str,
    /// The instance, for instance events.
    pub slot: Option<SlotLabel>,
    /// The stage, for stage events.
    pub stage: Option<String>,
    /// Free text: an exit status, a state name, a reason.
    pub detail: String,
}

/// The application state as shown to the outside (health, systemd,
/// status).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppDisplay {
    /// Before and during startup.
    Starting,
    /// Every stage is up.
    Running,
    /// Running with a failed instance in a non-critical group (S-5b).
    Degraded,
    /// Shutting down.
    Stopping,
    /// Done; [`Effect::Exit`] follows or has been emitted.
    Exited,
}

impl AppDisplay {
    /// The name used in status documents and notifications.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Degraded => "degraded",
            Self::Stopping => "stopping",
            Self::Exited => "exited",
        }
    }
}

/// A change to the `proc` lines of the manifest (spec §5.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestChange {
    /// An instance was spawned.
    ProcAdded {
        /// Group name.
        group: String,
        /// Slot index.
        index: u32,
        /// Its pid.
        pid: u32,
    },
    /// An instance was reaped.
    ProcRemoved {
        /// Group name.
        group: String,
        /// Slot index.
        index: u32,
        /// Its pid.
        pid: u32,
    },
}

/// Everything the runtime must do for the core. Each effect has one
/// executor, and names the events it sends back.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Effect {
    /// Run these hooks in order, each through the shell with its timeout.
    /// Send [`Event::HooksDone`] when all have run.
    RunHooks {
        /// Which hooks.
        point: HookPoint,
        /// The hooks.
        hooks: Arc<[HookPlan]>,
    },
    /// Create the objects in order and write the manifest. On a failure,
    /// destroy what was created. Send [`Event::ObjectsCreated`].
    CreateObjects(Arc<ObjectSet>),
    /// Destroy every object created, in reverse order, attempting each
    /// (SO-4b); then remove the manifest. Send [`Event::ObjectsDestroyed`].
    DestroyObjects,
    /// Run the job off the supervisor (it may run shell variables) with
    /// [`EvalJob::run`], and send [`Event::SlotEvaluated`] with the result.
    EvalInstance {
        /// The launch it is for.
        slot: SlotRef,
        /// The work.
        job: Box<EvalJob>,
    },
    /// Run the pre-check, if any, then spawn the process and start its
    /// exit watcher and output readers (spec §7.2). Send
    /// [`Event::Spawned`], or [`Event::LaunchFailed`] if there is no
    /// process: always exactly one of the two, also after a
    /// [`Effect::Cancel`].
    Launch {
        /// The launch.
        slot: SlotRef,
        /// Everything needed to spawn.
        plan: Arc<LaunchPlan>,
    },
    /// Wait for the process to be ready: the ready check with its
    /// retries, or the settle time (spec §7.3). Send
    /// [`Event::Readiness`]. If it was `Ok` and there are on-ready
    /// actions, run them and send [`Event::OnReady`]. Stop silently on
    /// [`Effect::Cancel`].
    AwaitReady {
        /// The launch.
        slot: SlotRef,
        /// The process.
        pid: u32,
        /// Settle time, used when `late.ready` is `None`.
        settle: Duration,
        /// The ready check and the on-ready actions, rendered with the pid.
        late: Arc<LatePlan>,
    },
    /// Abandon the `Launch` or `AwaitReady` task of this launch at its
    /// next step, killing any check command it runs. The instance process
    /// itself is not touched.
    Cancel {
        /// The launch.
        slot: SlotRef,
    },
    /// Run the stop algorithm of spec §7.5 on a live process. The exit
    /// itself is reported by the exit watcher as [`Event::Exited`]. Send
    /// [`Event::StopDetached`] only if the process survives SIGKILL.
    Stop {
        /// The launch.
        slot: SlotRef,
        /// The process.
        pid: u32,
        /// The steps: the stop sequence, or the restart sequence.
        steps: Arc<[StepPlan]>,
        /// Time to wait after the last step before SIGKILL (P-10).
        grace: Duration,
        /// Signal the whole process group (P-14).
        signal_group: bool,
    },
    /// Send SIGKILL now (escalation and the stage ceiling, §6.3). If the
    /// process is still alive 5 s later, send [`Event::StopDetached`].
    Kill {
        /// The launch.
        slot: SlotRef,
        /// The process.
        pid: u32,
        /// Signal the whole process group.
        signal_group: bool,
    },
    /// Run the on-stop actions (P-7b). Send [`Event::OnStopDone`].
    RunOnStop {
        /// The launch that ended.
        slot: SlotRef,
        /// The actions.
        actions: Arc<[ActionPlan]>,
    },
    /// Send [`Event::Timer`] with this key and epoch at `at`. A later
    /// setting of the same key replaces this one.
    SetTimer {
        /// What it is for.
        key: TimerKey,
        /// Echoed in the event.
        epoch: Epoch,
        /// When.
        at: Time,
    },
    /// Write one reply item (spec §8.3). A failed write is logged and
    /// dropped.
    Reply {
        /// Where.
        to: ReplyTo,
        /// What.
        reply: Reply,
    },
    /// Write a log line.
    Log(LogRecord),
    /// Publish a lifecycle event (O-7).
    Notify(Notification),
    /// The application state changed: update health, systemd and status.
    AppState(AppDisplay),
    /// Update the manifest's `proc` lines (coalesced by the runtime).
    Manifest(ManifestChange),
    /// Run one job now, with its timeout. Send [`Event::JobFinished`].
    RunJob {
        /// Index in the job list.
        job: u32,
        /// The job.
        plan: Arc<JobPlan>,
    },
    /// Stop every running job: SIGTERM, then SIGKILL after 5 s (H-5).
    StopJobs,
    /// Start watching (H-6). Each settled change is an
    /// [`Event::WatchFired`].
    StartWatches(Arc<[WatchPlan]>),
    /// Stop watching.
    StopWatches,
    /// Leave the supervisor loop and exit with this code (spec §15.1).
    /// Always the last effect.
    Exit(u8),
}
