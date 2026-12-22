//! Slots: one per process instance (spec §7.1, DESIGN §7.1).

pub mod eval;
pub mod restart;

use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;

use indexmap::IndexMap;

use crate::event::{ExitStatus, Gen, SlotId, SlotRef, Time};
use crate::model::GroupId;
use crate::plan::{LatePlan, LaunchPlan};
use crate::vars::scope::ScopeId;
use crate::vars::value::Tagged;

/// The state of a slot. This is the diagram of spec §7.1, with the
/// pre-check and the launch as one state (both happen inside one
/// [`crate::Effect::Launch`]), and two states the specification describes
/// in prose: `Queued` and `Evaluating`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlotState {
    /// Created, never launched: its stage has not started yet.
    Idle,
    /// Launched, waiting for a place under the parallelism limit (ST-4).
    Queued,
    /// Its instance scope is being evaluated in a task.
    Evaluating,
    /// Pre-check and spawn are under way.
    Launching,
    /// The process runs; readiness is pending.
    Starting,
    /// The on-ready actions are running.
    OnReady,
    /// Ready.
    Ready,
    /// Being stopped; [`After`] says what follows.
    Stopping,
    /// Waiting to be launched again.
    Backoff {
        /// When.
        until: Time,
    },
    /// Exited, and its restart policy leaves it so (S-2b).
    Exited,
    /// Gave up, or failed under `restart = "never"` (S-4a, S-5).
    Failed,
    /// Stopped by command or by shutdown.
    Stopped,
    /// Survived SIGKILL (P-10b). Its exit watcher is still running.
    Detached,
}

impl SlotState {
    /// The displayed name (O-5): `starting`, `ready`, `backoff`,
    /// `stopping`, `stopped`, `exited`, `failed`; and `idle` before the
    /// first launch. These are also the state names of
    /// `spec/lifecycle.qnt`.
    #[must_use]
    pub const fn display(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Queued | Self::Evaluating | Self::Launching | Self::Starting | Self::OnReady => {
                "starting"
            }
            Self::Ready => "ready",
            Self::Stopping => "stopping",
            Self::Backoff { .. } => "backoff",
            Self::Exited => "exited",
            Self::Failed => "failed",
            Self::Stopped | Self::Detached => "stopped",
        }
    }

    /// True on the start path, before `Ready`.
    #[must_use]
    pub const fn is_start_path(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Evaluating | Self::Launching | Self::Starting | Self::OnReady
        )
    }

    /// True for the states a `start` applies to (C-2c), and that an
    /// operation can end in.
    #[must_use]
    pub const fn is_down(self) -> bool {
        matches!(
            self,
            Self::Idle | Self::Exited | Self::Failed | Self::Stopped
        )
    }
}

/// What a stop is followed by. It is written when a stop begins or is
/// re-targeted, and keeps its value afterwards (the `after` variable of
/// `spec/lifecycle.qnt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum After {
    /// Nothing: the slot stays stopped (`stop`).
    Stopped,
    /// A launch (`restart`, P-9c).
    Launch,
    /// A counted failure: backoff or give-up (a failed start whose
    /// process was still running, spec §7.6 step 5).
    Backoff,
    /// Nothing, because the application is shutting down.
    Shutdown,
    /// The restart policy, with the exit taken as a failure
    /// (`max_runtime`, BB-4).
    Expired,
    /// Deletion of the slot (scale-down, S-9).
    Delete,
}

impl After {
    /// The model's name for it. `Expired` and `Delete` are not modelled.
    #[must_use]
    pub const fn model_name(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Launch => "launch",
            Self::Backoff => "backoff",
            Self::Shutdown => "shutdown",
            Self::Expired => "expired",
            Self::Delete => "delete",
        }
    }
}

/// What the operator last asked of a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Intent {
    /// Keep it running, under its restart policy.
    Run,
    /// Keep it stopped (C-2b).
    StoppedByCommand,
    /// It is being removed (scale-down).
    Removing,
}

/// The runtime task of the current launch whose answer is outstanding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Task {
    /// None.
    None,
    /// `EvalInstance`: `SlotEvaluated` will come.
    Eval,
    /// `Launch`: `Spawned` or `LaunchFailed` will come.
    Launch,
    /// `AwaitReady`: `Readiness` (and `OnReady`) will come.
    Ready,
}

#[derive(Debug, Clone)]
pub(crate) struct Slot {
    pub(crate) id: SlotId,
    pub(crate) group: GroupId,
    pub(crate) index: u32,
    /// Index into the core's stage table; the tool pseudo-stage is last.
    pub(crate) stage: usize,
    pub(crate) scope: Option<ScopeId>,
    pub(crate) overrides: IndexMap<String, Tagged>,
    pub(crate) plan: Option<Arc<LaunchPlan>>,
    pub(crate) late: Option<Arc<LatePlan>>,
    pub(crate) generation: Gen,
    /// Number of launches so far (the model's `gen`).
    pub(crate) launches: u64,
    pub(crate) pid: Option<u32>,
    pub(crate) state: SlotState,
    pub(crate) after: After,
    pub(crate) intent: Intent,
    pub(crate) history: VecDeque<Time>,
    pub(crate) task: Task,
    /// Waiting in the queue for a place under the parallelism limit.
    pub(crate) queued: bool,
    /// Holds a place under the parallelism limit.
    pub(crate) permit: bool,
    /// A `Stop` effect has been issued for the current process.
    pub(crate) stop_issued: bool,
    /// A stop must use the restart sequence (P-9).
    pub(crate) restart_seq: bool,
    /// `Cancel` has been issued for the current launch.
    pub(crate) cancelled: bool,
    /// `RunOnStop` is out; the exit is handled at `OnStopDone`.
    pub(crate) on_stop_pending: bool,
    pub(crate) last_exit: Option<ExitStatus>,
    pub(crate) ever_ready: bool,
    pub(crate) ever_launched: bool,
    /// Ghost: a check of the current generation has passed.
    pub(crate) checked: bool,
    /// Down for a rolling restart (S-5a).
    pub(crate) rolling: bool,
    /// Created at startup, as opposed to by `scale` or `start`.
    pub(crate) initial: bool,
    pub(crate) backoff_epoch: u64,
    pub(crate) reset_epoch: u64,
    pub(crate) runtime_epoch: u64,
    /// Version of the group definition its launch plan was rendered from
    /// (the `ver` variable of `spec/reload.qnt`).
    pub(crate) def_ver: u128,
    /// The objects that definition uses.
    pub(crate) uses: Arc<BTreeSet<String>>,
    /// In the current batch of a reload's rolling restart (`inRoll`).
    pub(crate) reload_roll: bool,
    /// A reload installed a new definition: `plan` describes the process
    /// that is running, and the next launch renders a new one.
    pub(crate) replan: bool,
    /// Pid of the last process that ended, for notifications (O-7).
    pub(crate) last_pid: Option<u32>,
    /// When the current process was spawned, for status (O-5).
    pub(crate) spawned_at: Option<Time>,
    /// The managed channel and settings (spec §10).
    pub(crate) managed: crate::managed::ManagedRt,
}

impl Slot {
    pub(crate) fn new(id: SlotId, group: GroupId, index: u32, stage: usize) -> Self {
        Self {
            id,
            group,
            index,
            stage,
            scope: None,
            overrides: IndexMap::new(),
            plan: None,
            late: None,
            generation: Gen(0),
            launches: 0,
            pid: None,
            state: SlotState::Idle,
            after: After::Stopped,
            intent: Intent::Run,
            history: VecDeque::new(),
            task: Task::None,
            queued: false,
            permit: false,
            stop_issued: false,
            restart_seq: false,
            cancelled: false,
            on_stop_pending: false,
            last_exit: None,
            ever_ready: false,
            ever_launched: false,
            checked: false,
            rolling: false,
            initial: false,
            backoff_epoch: 0,
            reset_epoch: 0,
            runtime_epoch: 0,
            def_ver: 0,
            uses: Arc::new(BTreeSet::new()),
            reload_roll: false,
            replan: false,
            last_pid: None,
            spawned_at: None,
            managed: crate::managed::ManagedRt::default(),
        }
    }

    pub(crate) const fn slot_ref(&self) -> SlotRef {
        SlotRef {
            slot: self.id,
            generation: self.generation,
        }
    }

    /// True while something of the current launch is still owed to the
    /// core: a process, a task's answer, or the on-stop actions.
    pub(crate) fn busy(&self) -> bool {
        self.pid.is_some() || self.task != Task::None || self.on_stop_pending
    }
}

/// A read-only view of a slot, for status, tests and the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotView {
    /// The slot and its current generation.
    pub slot: SlotRef,
    /// Group name.
    pub group: String,
    /// Slot index.
    pub index: u32,
    /// Internal state.
    pub state: SlotState,
    /// Pid of the current process, if any.
    pub pid: Option<u32>,
    /// What the operator last asked.
    pub intent: Intent,
    /// Failures in the give-up window.
    pub failures: usize,
    /// Number of launches so far.
    pub launches: u64,
    /// How the last process ended.
    pub last_exit: Option<ExitStatus>,
}
