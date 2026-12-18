//! Conformance with `spec/lifecycle.qnt` (DESIGN §15.3): the model's
//! invariants as functions over [`Core`], under the model's names, and
//! the projection of the core's state onto the model's variables.
//!
//! The model keeps the OS in its state (`alive`, `exits`, `readyMsgs`).
//! The core's counterpart is what it has been told and not yet seen
//! undone: its table of live processes holds a process from `Spawned` to
//! `Exited`, which is the model's `alive ∪ exits`.
//!
//! Two things the model leaves out are exempt here: a process that
//! survives SIGKILL (P-10b) is not counted as live once the core has
//! given up on it, and an escalated shutdown (C-6a) kills every stage at
//! once.

#![allow(
    non_snake_case,
    reason = "the invariants carry the names they have in spec/lifecycle.qnt"
)]

pub mod reload;
pub mod tap;

use crate::app::{AppState, Core};
use crate::event::{Gen, SlotId};
use crate::plan::CriticalPlan;
use crate::slot::{After, Intent, Slot, SlotState, Task};

/// One slot, as the model sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbstractSlot {
    /// Group name.
    pub group: String,
    /// Slot index.
    pub index: u32,
    /// `st`: idle starting ready stopping stopped backoff exited failed.
    pub st: &'static str,
    /// `gen`: the number of launches.
    pub generation: u64,
    /// `after`: stopped launch backoff shutdown.
    pub after: &'static str,
    /// `fails`: failures in the give-up window.
    pub fails: usize,
    /// `cur`: none stop start restart.
    pub cur: &'static str,
    /// `fifo`: pending operations.
    pub fifo: Vec<&'static str>,
    /// `intent`: run stop.
    pub intent: &'static str,
    /// Member of `everReady`.
    pub ever_ready: bool,
    /// Launch numbers of this slot's live processes (`alive ∪ exits`).
    pub live: Vec<u64>,
}

/// The core's state projected onto the variables of `spec/lifecycle.qnt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbstractState {
    /// `app`: init starting running stopping exited.
    pub app: &'static str,
    /// `stage`.
    pub stage: usize,
    /// `objects`.
    pub objects: bool,
    /// The slots, in creation order.
    pub slots: Vec<AbstractSlot>,
    /// `launchAgainstIntent`.
    pub launch_against_intent: bool,
    /// `launchWhileStopping`.
    pub launch_while_stopping: bool,
    /// `unexpectedExit`.
    pub unexpected_exit: bool,
}

const fn app_name(core: &Core) -> &'static str {
    match core.state {
        AppState::Init | AppState::StartHooks | AppState::Creating => "init",
        AppState::Starting => "starting",
        AppState::Running => "running",
        AppState::Stopping | AppState::ExitHooks => "stopping",
        AppState::Destroying | AppState::Exited => "exited",
    }
}

fn live_of(core: &Core, id: SlotId) -> impl Iterator<Item = (Gen, u64)> + '_ {
    let detached = core
        .slots
        .get(&id)
        .filter(|s| s.state == SlotState::Detached)
        .map(|s| s.generation);
    core.procs
        .range((id, Gen(0))..=(id, Gen(u64::MAX)))
        .filter(move |((_, g), _)| Some(*g) != detached)
        .map(|((_, g), p)| (*g, p.launch))
}

fn any_live(core: &Core) -> bool {
    core.slots
        .keys()
        .any(|id| live_of(core, *id).next().is_some())
}

impl Core {
    /// The projection onto the model's variables.
    #[must_use]
    pub fn abstract_state(&self) -> AbstractState {
        let slots = self
            .slots
            .values()
            .map(|s| {
                let ops = self.sched.per_slot.get(&s.id);
                AbstractSlot {
                    group: self
                        .group_rt(s.group)
                        .map(|g| g.name.clone())
                        .unwrap_or_default(),
                    index: s.index,
                    st: s.state.display(),
                    generation: s.launches,
                    after: s.after.model_name(),
                    fails: s.history.len(),
                    cur: ops
                        .and_then(|o| o.cur)
                        .map_or("none", |op| op.verb.as_str()),
                    fifo: ops
                        .map(|o| o.pending.iter().map(|op| op.verb.as_str()).collect())
                        .unwrap_or_default(),
                    intent: if s.intent == Intent::StoppedByCommand {
                        "stop"
                    } else {
                        "run"
                    },
                    ever_ready: s.ever_ready,
                    live: live_of(self, s.id).map(|(_, l)| l).collect(),
                }
            })
            .collect();
        AbstractState {
            app: app_name(self),
            stage: self.stage.min(self.nstages.saturating_sub(1)),
            objects: self.objects_exist,
            slots,
            launch_against_intent: self.ghost.launch_against_intent,
            launch_while_stopping: self.ghost.launch_while_stopping,
            unexpected_exit: self.ghost.unexpected_exit,
        }
    }
}

fn st(s: &Slot) -> &'static str {
    s.state.display()
}

/// P-10c: never two live processes of one slot.
#[must_use]
pub fn atMostOneLive(core: &Core) -> bool {
    core.slots.keys().all(|id| live_of(core, *id).count() <= 1)
}

/// SO-4: objects exist whenever any process of the application runs.
#[must_use]
pub fn objectsWhileAlive(core: &Core) -> bool {
    core.objects_exist || !any_live(core)
}

/// ST-2: a slot is launched only after every slot of every earlier stage
/// has been ready; and the application runs only once every slot has
/// been ready. Slots added while running (`scale`, `start`) are not part
/// of startup.
#[must_use]
pub fn startupOrder(core: &Core) -> bool {
    let initial = || core.slots.values().filter(|s| s.initial);
    let ordered = core.slots.values().filter(|s| s.launches > 0).all(|s| {
        initial()
            .filter(|t| t.stage < s.stage)
            .all(|t| t.ever_ready)
    });
    let running = app_name(core) != "running"
        || initial()
            .filter(|t| t.stage < core.nstages)
            .all(|t| t.ever_ready);
    ordered && running
}

/// ST-3: a stage stops only after every stage above it has fully stopped.
#[must_use]
pub fn shutdownOrder(core: &Core) -> bool {
    if app_name(core) != "stopping" || core.escalated {
        return true;
    }
    core.slots
        .values()
        .filter(|s| s.stage > core.stage)
        .all(|s| st(s) == "stopped" && live_of(core, s.id).next().is_none())
}

/// C-2b: a slot whose last command was `stop` is never launched by policy.
#[must_use]
pub fn noLaunchAgainstIntent(core: &Core) -> bool {
    !core.ghost.launch_against_intent
}

/// C-3c, §6.3: nothing is launched once shutdown has begun.
#[must_use]
pub fn noLaunchWhileStopping(core: &Core) -> bool {
    !core.ghost.launch_while_stopping
}

/// Every exit of the current generation arrives in a state that expects it.
#[must_use]
pub fn noUnexpectedExit(core: &Core) -> bool {
    !core.ghost.unexpected_exit
}

/// Generations: a slot is ready only if a check of *this* generation
/// passed.
#[must_use]
pub fn readyMeansChecked(core: &Core) -> bool {
    core.slots
        .values()
        .all(|s| s.state != SlotState::Ready || s.checked)
}

/// A ready, starting or stopping slot has a process, or news of one on
/// the way: an outstanding task, or a place in the queue for the
/// parallelism limit.
#[must_use]
pub fn runningIsReal(core: &Core) -> bool {
    core.slots.values().all(|s| {
        !matches!(st(s), "ready" | "starting" | "stopping")
            || s.state == SlotState::Detached
            || s.busy()
            || s.state == SlotState::Queued
    })
}

/// A slot with no running state has no process.
#[must_use]
pub fn idleIsDead(core: &Core) -> bool {
    core.slots.values().all(|s| {
        !matches!(st(s), "idle" | "stopped" | "backoff" | "exited" | "failed")
            || (live_of(core, s.id).next().is_none()
                && (s.pid.is_none() || s.state == SlotState::Detached))
    })
}

/// S-4a: a slot in backoff hasn't reached the give-up count.
#[must_use]
pub fn giveUpBound(core: &Core) -> bool {
    core.slots.values().all(|s| {
        if !matches!(s.state, SlotState::Backoff { .. }) {
            return true;
        }
        let limit = core
            .group_rt(s.group)
            .map_or(0, |g| g.plan.supervise.give_up_after);
        limit == 0 || usize::try_from(limit).is_ok_and(|l| s.history.len() < l)
    })
}

/// S-5: a failed slot of a critical group means the application is
/// shutting down.
#[must_use]
pub fn criticalShutsDown(core: &Core) -> bool {
    app_name(core) != "running"
        || !core.slots.values().any(|s| {
            s.state == SlotState::Failed
                && core
                    .group_rt(s.group)
                    .is_some_and(|g| g.plan.critical == CriticalPlan::All)
        })
}

/// After exit: no processes, no objects, every slot stopped.
#[must_use]
pub fn exitedClean(core: &Core) -> bool {
    app_name(core) != "exited"
        || (!any_live(core)
            && !core.objects_exist
            && core.slots.values().all(|s| st(s) == "stopped"))
}

/// Running with nothing to do: waiting for the operator or a crash.
#[must_use]
pub fn quiescent(core: &Core) -> bool {
    core.state == AppState::Running
        && core.slots.values().all(|s| {
            matches!(st(s), "ready" | "stopped" | "exited" | "failed")
                && !s.on_stop_pending
                && core
                    .sched
                    .per_slot
                    .get(&s.id)
                    .is_none_or(|o| o.cur.is_none() && o.pending.is_empty())
        })
}

/// True if something outside the core still owes this slot an event, or
/// the core itself has it queued.
fn pending(core: &Core, s: &Slot) -> bool {
    // On-stop actions run after an exit from any state (P-7b).
    if s.on_stop_pending {
        return true;
    }
    match s.state {
        SlotState::Queued => s.queued,
        SlotState::Evaluating | SlotState::Launching => s.task != Task::None,
        // A managed instance may be waiting for `hello` or `ready`, with a
        // timer armed.
        SlotState::Starting | SlotState::OnReady => s.task != Task::None || s.managed.waiting(),
        SlotState::Stopping => {
            (s.pid.is_some() && (s.stop_issued || s.queued))
                || s.task == Task::Launch
                || s.on_stop_pending
        }
        SlotState::Backoff { .. } => core.state == AppState::Running && s.backoff_epoch != 0,
        SlotState::Ready
        | SlotState::Idle
        | SlotState::Exited
        | SlotState::Failed
        | SlotState::Stopped
        | SlotState::Detached => false,
    }
}

/// No stall: the run is over, idle by design, or the core, the OS, a
/// check or a timer can still act.
#[must_use]
pub fn canProgress(core: &Core) -> bool {
    match core.state {
        AppState::Init
        | AppState::StartHooks
        | AppState::Creating
        | AppState::ExitHooks
        | AppState::Destroying
        | AppState::Exited => true,
        AppState::Starting | AppState::Running | AppState::Stopping => {
            quiescent(core)
                || core.can_stage_ready()
                || core.can_stop_stage()
                || core.can_stage_stopped()
                || core
                    .slots
                    .values()
                    .any(|s| pending(core, s) || core.can_dispatch(s.id) || core.can_op_done(s.id))
        }
    }
}

/// C-3b: an operation is never queued behind an equal one, and never
/// while an equal one is current and the queue is empty.
#[must_use]
pub fn noDuplicateOps(core: &Core) -> bool {
    core.sched.per_slot.values().all(|o| {
        let mut prev = o.cur.map(|c| c.verb);
        for op in &o.pending {
            if prev == Some(op.verb) {
                return false;
            }
            prev = Some(op.verb);
        }
        true
    })
}

/// C-3c: shutdown leaves no pending and no current operation.
#[must_use]
pub fn shutdownDropsOps(core: &Core) -> bool {
    matches!(
        core.state,
        AppState::Init | AppState::StartHooks | AppState::Creating | AppState::Running
    ) || core
        .sched
        .per_slot
        .values()
        .all(|o| o.cur.is_none() && o.pending.is_empty())
}

/// The O(1) counters of DESIGN §7.8 agree with a recount.
#[must_use]
pub fn countersConsistent(core: &Core) -> bool {
    let count = |ids: &[SlotId], f: fn(&Slot) -> bool| {
        ids.iter()
            .filter_map(|id| core.slots.get(id))
            .filter(|s| f(s))
            .count()
    };
    let same = |n: u32, m: usize| usize::try_from(n).is_ok_and(|n| n == m);
    core.stages.iter().all(|stage| {
        same(
            stage.ready,
            count(&stage.slots, |s| s.state == SlotState::Ready),
        ) && same(
            stage.stopped,
            count(&stage.slots, |s| {
                matches!(s.state, SlotState::Stopped | SlotState::Detached)
            }),
        )
    }) && core.groups.iter().all(|g| {
        same(g.ready, count(&g.slots, |s| s.state == SlotState::Ready))
            && same(g.failed, count(&g.slots, |s| s.state == SlotState::Failed))
    }) && core
        .stages
        .iter()
        .map(|s| s.slots.len())
        .fold(0usize, usize::saturating_add)
        == core.slots.len()
}

/// A stop in progress is never followed by a launch once shutdown has
/// begun (§8.6).
#[must_use]
pub fn noRelaunchPending(core: &Core) -> bool {
    core.state != AppState::Stopping
        || core
            .slots
            .values()
            .all(|s| s.state != SlotState::Stopping || s.after != After::Launch)
}

/// An invariant by name.
pub type Invariant = (&'static str, fn(&Core) -> bool);

/// The invariants of `spec/lifecycle.qnt` (its `safety`), by name.
pub const MODEL_INVARIANTS: &[Invariant] = &[
    ("atMostOneLive", atMostOneLive),
    ("objectsWhileAlive", objectsWhileAlive),
    ("startupOrder", startupOrder),
    ("shutdownOrder", shutdownOrder),
    ("noLaunchAgainstIntent", noLaunchAgainstIntent),
    ("noLaunchWhileStopping", noLaunchWhileStopping),
    ("noUnexpectedExit", noUnexpectedExit),
    ("readyMeansChecked", readyMeansChecked),
    ("runningIsReal", runningIsReal),
    ("idleIsDead", idleIsDead),
    ("giveUpBound", giveUpBound),
    ("criticalShutsDown", criticalShutsDown),
    ("exitedClean", exitedClean),
    ("canProgress", canProgress),
];

/// Invariants of the code that the model has no variables for.
pub const CODE_INVARIANTS: &[Invariant] = &[
    ("noDuplicateOps", noDuplicateOps),
    ("shutdownDropsOps", shutdownDropsOps),
    ("countersConsistent", countersConsistent),
];

/// The names of the invariants that do not hold.
#[must_use]
pub fn violations(core: &Core) -> Vec<&'static str> {
    MODEL_INVARIANTS
        .iter()
        .chain(CODE_INVARIANTS)
        .chain(reload::INVARIANTS)
        .filter(|(_, f)| !f(core))
        .map(|(n, _)| *n)
        .collect()
}
