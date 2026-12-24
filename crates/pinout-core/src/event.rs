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
use crate::reload::{LoadFailure, LoadJob, Loaded};
use crate::slot::eval::{EvalDone, EvalJob};
use crate::status::{DocKind, RuntimeInput};
use crate::vars::value::Rendered;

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
    /// A watch has seen no further change for its settle time (H-6a); the
    /// index is into the watch list.
    WatchSettle(u32),
    /// A managed process has had its 10 s to send `hello` (spec §10.2).
    ManagedHello(SlotId),
    /// A managed process has had `ready.notify_timeout` to send `ready`
    /// (MP-5).
    ManagedReady(SlotId),
    /// The managed message with this id (`set`, `hold`, `release`) has had
    /// its 10 s to be answered (spec §10.3).
    ManagedAck(u64),
    /// The next liveness `ping` of a slot is due (MP-8).
    ManagedPing(SlotId),
    /// The `pong` of a slot's last `ping` is overdue (MP-8).
    ManagedPong(SlotId),
    /// The tap with this id has waited
    /// [`crate::managed::tap::TAP_STOP_TIMEOUT`] for
    /// [`Event::TapStopped`]: the core gives it up (see
    /// [`Effect::StopTap`]).
    TapStop(u64),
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

/// The names of the standard Linux signals, 1 to 31, numbered as on
/// x86_64 and aarch64, which number them alike. The real-time signals
/// above them have no fixed names (the C library reserves some of them).
const SIGNAL_NAMES: [&str; 31] = [
    "SIGHUP",
    "SIGINT",
    "SIGQUIT",
    "SIGILL",
    "SIGTRAP",
    "SIGABRT",
    "SIGBUS",
    "SIGFPE",
    "SIGKILL",
    "SIGUSR1",
    "SIGSEGV",
    "SIGUSR2",
    "SIGPIPE",
    "SIGALRM",
    "SIGTERM",
    "SIGSTKFLT",
    "SIGCHLD",
    "SIGCONT",
    "SIGSTOP",
    "SIGTSTP",
    "SIGTTIN",
    "SIGTTOU",
    "SIGURG",
    "SIGXCPU",
    "SIGXFSZ",
    "SIGVTALRM",
    "SIGPROF",
    "SIGWINCH",
    "SIGIO",
    "SIGPWR",
    "SIGSYS",
];

/// The name of signal `n`, such as `SIGSEGV`, if it is a standard one.
#[must_use]
pub fn signal_name(n: i32) -> Option<&'static str> {
    usize::try_from(n)
        .ok()
        .and_then(|i| i.checked_sub(1))
        .and_then(|i| SIGNAL_NAMES.get(i))
        .copied()
}

/// How a death by signal is written: `signal 11 (SIGSEGV)`,
/// `signal 11 (SIGSEGV, core dumped)`, `signal 40` (spec §12.5).
///
/// # Errors
///
/// When the formatter does.
pub fn write_signal(f: &mut std::fmt::Formatter<'_>, signal: i32, core: bool) -> std::fmt::Result {
    write!(f, "signal {signal}")?;
    match (signal_name(signal), core) {
        (Some(name), false) => write!(f, " ({name})"),
        (Some(name), true) => write!(f, " ({name}, core dumped)"),
        (None, false) => Ok(()),
        (None, true) => write!(f, " (core dumped)"),
    }
}

impl std::fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Code(c) => write!(f, "exit status {c}"),
            Self::Signal { signal, core } => write_signal(f, signal, core),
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
    /// Answer to [`Effect::CheckWatch`]: the path is as the last poll saw
    /// it. The watch's action runs, unless it was armed again since.
    WatchQuiet {
        /// Index in the watch list.
        watch: u32,
        /// The effect's epoch.
        epoch: Epoch,
    },
    /// A runtime task panicked (DESIGN §14.3). Leads to an orderly abort.
    TaskPanicked(String),
    /// A watch observed a change of its path: inode, mtime, size or
    /// symlink target differ from the previous poll (spec §13.4). The
    /// index is into the list of [`Effect::StartWatches`]. Send one for
    /// every poll that sees a difference. The core waits for the watch's
    /// settle time without a further change, has the path looked at once
    /// more ([`Effect::CheckWatch`]), then runs its action (H-6a).
    WatchChanged(u32),
    /// Answer to [`Effect::LoadConfig`]: the new configuration, validated
    /// and evaluated, or the errors. `reload` echoes the effect's number;
    /// an answer with another number is ignored.
    ConfigLoaded {
        /// The reload it belongs to.
        reload: u64,
        /// The configuration, or why there is none.
        result: Result<Box<Loaded>, LoadFailure>,
    },
    /// Answer to [`Effect::AddObjects`]. On failure the runtime has
    /// already destroyed what that effect had created.
    ObjectsAdded {
        /// The reload it belongs to.
        reload: u64,
        /// What happened.
        result: Result<(), ObjectFailure>,
    },
    /// Answer to [`Effect::RunEventHook`]: the command has ended, however
    /// it ended (the runtime logs a failure or a timeout).
    EventHookDone {
        /// The hook, by its index in `[[app.on_event]]`.
        hook: u32,
    },
    /// Answer to [`Effect::GatherStatus`].
    StatusInput {
        /// Echoes the effect's number.
        request: u64,
        /// What only the runtime knows.
        input: Box<RuntimeInput>,
    },
    /// Answer to [`Effect::Snapshot`].
    SnapshotDone {
        /// Echoes the effect's number.
        request: u64,
        /// The number of entries written, or what went wrong.
        result: Result<u64, String>,
    },
    /// One line arrived on the managed channel of this launch (spec
    /// §10.1), given without its newline. The runtime sends every line,
    /// in order, and interprets none: the grammar, the handshake and the
    /// rate limit are the core's ([`crate::managed`]). The length limit
    /// is the reader's: a line longer than
    /// [`crate::managed::proto::MAX_LINE`] bytes is skipped up to its
    /// newline and logged, not sent (the core ignores one all the same).
    /// Bytes that are not UTF-8 are replaced, lossily.
    ManagedLine(SlotRef, String),
    /// The managed channel of this launch reached end-of-file or failed.
    /// Send it once, whether or not the process has exited; the core
    /// ignores it for a launch that is over. If the process lives on, it
    /// is treated as unmanaged until its next launch (spec §10.2); if a
    /// queue tap re-points its group, the core restarts it, since it
    /// could not be pointed back otherwise.
    ManagedClosed(SlotRef),
    /// Answer to [`Effect::StartTap`]: both queues exist and the tee has
    /// been spawned; or the reason there is no tap (everything the effect
    /// created has been destroyed again).
    TapStarted {
        /// The tap.
        tap: u64,
        /// What happened.
        result: Result<(), String>,
    },
    /// Answer to [`Effect::AwaitTapDrained`]: the tap queue is empty and
    /// the tee has nothing in hand, both observed after the effect was
    /// received.
    TapDrained {
        /// The tap.
        tap: u64,
    },
    /// Answer to [`Effect::StopTap`]: the tee is gone and both queues
    /// have been destroyed.
    TapStopped {
        /// The tap.
        tap: u64,
    },
    /// The tee of a tap reported its count of dropped copies (a `drops`
    /// line, spec §10.8). `dropped` is the total so far.
    TeeDrops {
        /// The tap.
        tap: u64,
        /// Copies not written because the copy queue was full.
        dropped: u64,
    },
    /// Answer to [`Effect::StartOutputTap`]: the queue exists and lines
    /// are being copied; or the reason there is no tap.
    OutputTapStarted {
        /// The tap.
        tap: u64,
        /// What happened.
        result: Result<(), String>,
    },
}

/// A queue pinout creates while the application runs, for a tap (SO-5,
/// spec §5.4). The runtime records it in the manifest before creating it
/// and removes it from the manifest after destroying it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeQueue {
    /// Physical name.
    pub physical: String,
    /// Maximum depth; 0 = unlimited.
    pub max_depth: u32,
    /// Drop items when full, so that a slow observer never blocks.
    pub discard: bool,
}

/// One instance whose output an output tap copies (I-4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputTapSlot {
    /// The slot. The tap follows it across restarts.
    pub slot: SlotId,
    /// Stage name; `None` for a tool group.
    pub stage: Option<String>,
    /// Group name.
    pub group: String,
    /// Slot index.
    pub index: u32,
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

/// The format version that leads every notification message (X-4).
pub const NOTIFICATION_VERSION: &str = "1";

impl Notification {
    /// The stage the event is about: the stage itself for a stage event,
    /// the instance's stage for an instance event, else empty.
    #[must_use]
    pub fn stage_name(&self) -> &str {
        self.stage
            .as_deref()
            .or_else(|| self.slot.as_ref().and_then(|s| s.stage.as_deref()))
            .unwrap_or_default()
    }

    /// The message as written to the notification queue (O-7, spec
    /// §12.7): the vector `["1", event, stage, group, index, pid,
    /// detail]`. Fields that do not apply are empty strings.
    #[must_use]
    pub fn fields(&self) -> [String; 7] {
        let slot = self.slot.as_ref();
        [
            NOTIFICATION_VERSION.to_owned(),
            self.name.to_owned(),
            self.stage_name().to_owned(),
            slot.map(|s| s.group.clone()).unwrap_or_default(),
            slot.map(|s| s.index.to_string()).unwrap_or_default(),
            slot.and_then(|s| s.pid)
                .map(|p| p.to_string())
                .unwrap_or_default(),
            self.detail.clone(),
        ]
    }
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
    /// Start watching (H-6): every `poll`, record inode, mtime, size and
    /// symlink target of each path, and send [`Event::WatchChanged`] when
    /// they differ from the previous poll. The settle time is the core's
    /// business (H-6a). After a reload the list may be sent again; it
    /// replaces the earlier one.
    StartWatches(Arc<[WatchPlan]>),
    /// The settle time of a watch is over: look at its path now, whenever
    /// its next poll is due. Send [`Event::WatchChanged`] if it differs
    /// from what the last poll saw, else [`Event::WatchQuiet`].
    CheckWatch {
        /// Index in the watch list.
        watch: u32,
        /// To be echoed.
        epoch: Epoch,
    },
    /// Stop watching.
    StopWatches,
    /// Leave the supervisor loop and exit with this code (spec §15.1).
    /// Always the last effect.
    Exit(u8),
    /// Load the configuration again for a reload (spec §9 step 1, C-7):
    /// re-read the config file and the variable files, re-apply the
    /// original command-line values, validate the whole result, and run
    /// `job` on the validated application, all off the supervisor
    /// ([`LoadJob::load`] does the last two). Nothing is changed by this.
    /// Send [`Event::ConfigLoaded`] with the same `reload` number: the
    /// [`Loaded`] configuration, or the diagnostics as text.
    LoadConfig {
        /// Echoed in the event.
        reload: u64,
        /// The evaluation to run on the validated application.
        job: Box<LoadJob>,
    },
    /// A reload adds objects (C-7d): create them in order, exactly as
    /// [`Effect::CreateObjects`] does for the first set (seeding included),
    /// and add them to the manifest. On a failure destroy what this
    /// effect created. Send [`Event::ObjectsAdded`] with the same number.
    /// The objects are part of the application from then on, so
    /// [`Effect::DestroyObjects`] destroys them with the rest.
    AddObjects {
        /// Echoed in the event.
        reload: u64,
        /// What to create.
        objects: Arc<ObjectSet>,
    },
    /// A reload removes objects that nothing uses any more (C-7d):
    /// destroy them, attempting each and logging failures (SO-4b), and
    /// take them out of the manifest. There is no answer. Objects whose
    /// ownership is `imported`, or exported with `persist`, are only
    /// closed, as at shutdown.
    RemoveObjects(Arc<ObjectSet>),
    /// Run an event hook (O-7b): `command` through the shell, killed
    /// after `timeout`. Send [`Event::EventHookDone`] when it has ended.
    /// The core never asks for a second run of a hook before the first
    /// has been answered.
    RunEventHook {
        /// The hook, by its index in `[[app.on_event]]`.
        hook: u32,
        /// The command, with the `${event.*}` values filled in.
        command: Rendered,
        /// Time allowed.
        timeout: Duration,
    },
    /// Change the log level while running (O-1f): of pinout's log, or,
    /// with a group, of that group's output lines only.
    SetLogLevel {
        /// The level.
        level: LogLevel,
        /// Only this group.
        group: Option<String>,
    },
    /// A `status` or `describe` command needs what only the runtime
    /// knows (object metrics, wall-clock uptime, dropped notifications,
    /// managed status). Fill in a [`RuntimeInput`] and send
    /// [`Event::StatusInput`] with the same number; the core then builds
    /// the document and replies. For HTTP the runtime needs no effect: it
    /// calls [`crate::Core::status`] or [`crate::Core::describe`] itself.
    GatherStatus {
        /// Echoed in the event.
        request: u64,
        /// Which document.
        kind: DocKind,
    },
    /// Write a snapshot of a map (BB-2, spec §11.2) to `path`: scan the
    /// map, build the document with [`crate::board::snapshot::write`],
    /// write it to a temporary file in the target directory and rename
    /// it. Send [`Event::SnapshotDone`] with the same number.
    Snapshot {
        /// Echoed in the event.
        request: u64,
        /// The application id, for the document's header.
        app: String,
        /// Logical object name.
        object: String,
        /// Physical object name.
        physical: String,
        /// Where to write it.
        path: String,
    },
    /// Write `line` and a newline on the managed channel of this launch
    /// (spec §10.1). The line may hold a secret setting in clear: never
    /// log it. If the channel is closed or the launch is over, drop the
    /// line silently. There is no answer.
    ///
    /// The channel itself is the runtime's: for a [`Effect::Launch`]
    /// whose plan has `settings` (the group is managed), create a stream
    /// socket pair, give the child one end as fd 3 (the plan's
    /// environment already has `PINOUT_FD=3`), keep the other, and from
    /// the moment [`Event::Spawned`] has been sent forward every line
    /// read as [`Event::ManagedLine`], and end-of-file as
    /// [`Event::ManagedClosed`]. The runtime sends nothing on the channel
    /// by itself, with one exception: a `request` step of a
    /// [`Effect::Stop`] writes the line `stop` (MP-7). The core leaves
    /// `request` steps out of the steps it hands over when the process
    /// did not declare the `stop` capability or its channel is closed.
    ManagedSend {
        /// The launch.
        slot: SlotRef,
        /// The line, without a newline.
        line: String,
    },
    /// Begin a queue tap (spec §10.7 steps 2 and 3): record both queues
    /// in the manifest and create them, then run the tee, `pinout tee
    /// --from <tap_queue> --to <to> --copy <copy_queue>`, as a supervised
    /// child of pinout: restarted whenever it exits (it is not an
    /// instance and has no slot), its output logged. Send
    /// [`Event::TapStarted`] when the tee has been spawned for the first
    /// time, or with the reason if a queue could not be created or the
    /// tee could not be spawned (destroy what was created). While the tee
    /// runs, send [`Event::TeeDrops`] for its `drops` lines.
    StartTap {
        /// Echoed in every event about the tap.
        tap: u64,
        /// T: the queue the writers are switched to. `discard` is false.
        tap_queue: RuntimeQueue,
        /// C: the observer's queue. `discard` is true.
        copy_queue: RuntimeQueue,
        /// Physical name of the tapped queue.
        to: String,
    },
    /// Tell the core when the tap queue has drained (spec §10.7, untap):
    /// send [`Event::TapDrained`] once everything in the tap queue has
    /// been forwarded **and** the tee has nothing in hand, both as of some
    /// moment after this effect arrived. When the core emits this, no
    /// writer writes to the tap queue any more. Neither an `idle` line the
    /// tee wrote earlier (it may have taken an item since) nor the queue's
    /// count (wrong for good once a process was killed in the middle of a
    /// call) proves it; an item added behind the others and seen by the
    /// tee does.
    AwaitTapDrained {
        /// The tap.
        tap: u64,
    },
    /// End a queue tap (spec §10.7, last step): stop the tee (SIGTERM,
    /// SIGKILL after 10 s) and do not restart it, destroy both queues and
    /// take them out of the manifest, then send [`Event::TapStopped`].
    /// At shutdown the core emits this for every tap that is left and
    /// waits for the answers before [`Effect::DestroyObjects`].
    ///
    /// The wait is bounded: if [`Event::TapStopped`] has not come within
    /// [`crate::managed::tap::TAP_STOP_TIMEOUT`] (20 s), the core logs an
    /// error, forgets the tap and goes on (an `untap` is answered as
    /// failed; a shutdown proceeds to [`Effect::DestroyObjects`]). A
    /// `TapStopped` or `TapStarted` that arrives later is ignored. So
    /// [`Effect::DestroyObjects`] must itself end whatever is left of a
    /// tap: kill a tee that still runs and destroy every run-time queue
    /// still recorded (SO-5). At shutdown the same bound covers a tap
    /// whose [`Effect::StartTap`] is still unanswered.
    StopTap {
        /// The tap.
        tap: u64,
    },
    /// Begin an output tap (I-4, spec §12.6): record the queue in the
    /// manifest and create it, then add every line read from the stdout
    /// and stderr of the listed slots' processes (present and future
    /// launches) to it with a non-blocking write, as the vector `[stage,
    /// group, index, pid, "out"|"err", line]`. Send
    /// [`Event::OutputTapStarted`].
    StartOutputTap {
        /// Echoed in the event, and named by [`Effect::StopOutputTap`].
        tap: u64,
        /// The queue. `discard` is true.
        queue: RuntimeQueue,
        /// Whose output.
        slots: Vec<OutputTapSlot>,
    },
    /// End an output tap: stop copying, destroy its queue and take it out
    /// of the manifest. There is no answer. At shutdown the core emits
    /// this for every output tap that is left, before
    /// [`Effect::DestroyObjects`].
    StopOutputTap {
        /// The tap.
        tap: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::{ExitStatus, signal_name};

    /// verifies: O-5; spec: §12.5
    ///
    /// A death by signal is written with the number and the name; a
    /// real-time signal has no name and keeps its number alone.
    #[test]
    fn exit_status_names_the_signal() {
        let text = |status: ExitStatus| status.to_string();
        assert_eq!(text(ExitStatus::Code(3)), "exit status 3");
        assert_eq!(
            text(ExitStatus::Signal {
                signal: 15,
                core: false
            }),
            "signal 15 (SIGTERM)"
        );
        assert_eq!(
            text(ExitStatus::Signal {
                signal: 11,
                core: true
            }),
            "signal 11 (SIGSEGV, core dumped)"
        );
        assert_eq!(
            text(ExitStatus::Signal {
                signal: 40,
                core: false
            }),
            "signal 40"
        );
        assert_eq!(
            text(ExitStatus::Signal {
                signal: 40,
                core: true
            }),
            "signal 40 (core dumped)"
        );
        assert_eq!(signal_name(1), Some("SIGHUP"));
        assert_eq!(signal_name(9), Some("SIGKILL"));
        assert_eq!(signal_name(31), Some("SIGSYS"));
        assert_eq!(signal_name(0), None);
        assert_eq!(signal_name(32), None);
        assert_eq!(signal_name(-1), None);
    }
}
