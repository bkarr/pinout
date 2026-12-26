//! Conformance with `spec/reload.qnt`: its invariants as functions over
//! [`Core`], under the model's names, and the projection of the core's
//! state onto the model's variables.
//!
//! As in the lifecycle model, the model's `alive ∪ exits` is the core's
//! table of processes spawned and not yet reported as exited. The model's
//! `cfg(v)`, the configuration being applied, is the core's reload
//! target: the group and object names the application has once the
//! reload has settled.
//!
//! The model has no tool groups, no `scale` command, and no slot states
//! `exited` and `failed`; where an invariant would say something wrong
//! about those, the function says how it treats them.

#![allow(
    non_snake_case,
    reason = "the invariants carry the names they have in spec/reload.qnt"
)]

use std::collections::BTreeSet;

use super::{Invariant, app_name, pending};
use crate::app::{Core, GroupRt};
use crate::model::GroupId;
use crate::plan::CriticalPlan;
use crate::slot::{After, SlotState};

/// An installed definition (`inst` of the model), and the group's place
/// in `instGroups`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbstractGroup {
    /// Group name.
    pub name: String,
    /// Member of `instGroups`.
    pub installed: bool,
    /// The definition installed for the group: its fingerprint. The
    /// model's `ver` is a number the configuration gives; this one tells
    /// definitions apart the same way, so a definition installed again
    /// (an overlay removed) is the one installed before.
    pub def_ver: u128,
    /// `uses`.
    pub uses: BTreeSet<String>,
    /// `count`.
    pub count: u32,
}

/// One slot, as the reload model sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbstractSlot {
    /// Group name.
    pub group: String,
    /// Slot index.
    pub index: u32,
    /// `st`: starting ready stopping stopped backoff (a slot that does
    /// not exist is `absent`); also idle, exited and failed, which the
    /// model does not have.
    pub st: &'static str,
    /// `after`: stopped launch delete; also backoff, which the model
    /// does not have (a failed start being stopped).
    pub after: &'static str,
    /// The [`AbstractGroup::def_ver`] the slot was last launched with.
    pub def_ver: u128,
    /// The command line it was last launched with; the test
    /// configurations put the model's `ver` there.
    pub argv: Vec<String>,
    /// `gen`: the number of launches.
    pub generation: u64,
    /// Member of `inRoll`.
    pub in_roll: bool,
}

/// A live process (`alive ∪ exits`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AbstractProc {
    /// Group name.
    pub group: String,
    /// Slot index.
    pub index: u32,
    /// The launch number.
    pub generation: u64,
    /// `uses`.
    pub uses: BTreeSet<String>,
}

/// The core's state projected onto the variables of `spec/reload.qnt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbstractState {
    /// `app`: starting running stopping exited (`init` before the
    /// objects exist, where the model has not begun).
    pub app: &'static str,
    /// `objs`: logical names of the objects that exist.
    pub objs: BTreeSet<String>,
    /// `instGroups` and `inst`.
    pub groups: Vec<AbstractGroup>,
    /// `cfgIx`: reloads begun so far.
    pub cfg_ix: u64,
    /// `phase`: none remove removing roll scale add destroy.
    pub phase: &'static str,
    /// `pending`.
    pub pending: bool,
    /// The slots that exist.
    pub slots: Vec<AbstractSlot>,
    /// `alive ∪ exits`.
    pub live: Vec<AbstractProc>,
    /// `faults`, as far as the core has heard of them.
    pub faults: u64,
    /// `cmds`.
    pub cmds: u64,
    /// `launchWhileStopping`.
    pub launch_while_stopping: bool,
    /// `deletedKept`.
    pub deleted_kept: bool,
    /// `unexpectedExit`.
    pub unexpected_exit: bool,
}

fn objs(core: &Core) -> BTreeSet<String> {
    if core.objects_exist {
        core.objects
            .objects
            .iter()
            .map(|o| o.name.clone())
            .collect()
    } else {
        BTreeSet::new()
    }
}

fn phase(core: &Core) -> &'static str {
    core.reload
        .run
        .as_ref()
        .map_or("none", |r| r.phase.model_name())
}

const fn after_name(a: After) -> &'static str {
    match a {
        After::Launch => "launch",
        After::Delete => "delete",
        After::Backoff => "backoff",
        After::Stopped | After::Shutdown | After::Expired => "stopped",
    }
}

fn min_ready(g: &GroupRt) -> usize {
    match g.plan.critical {
        CriticalPlan::MinReady(n) => usize::try_from(n).unwrap_or(usize::MAX),
        _ => 0,
    }
}

impl Core {
    /// The projection onto the variables of `spec/reload.qnt`.
    #[must_use]
    pub fn reload_state(&self) -> AbstractState {
        let name =
            |g: crate::model::GroupId| self.group_rt(g).map(|g| g.name.clone()).unwrap_or_default();
        let mut live: Vec<AbstractProc> = self
            .live_uses()
            .filter_map(|(key, uses)| {
                let s = self.slots.get(&key.0)?;
                Some(AbstractProc {
                    group: name(s.group),
                    index: s.index,
                    generation: self.procs.get(key)?.launch,
                    uses: (**uses).clone(),
                })
            })
            .collect();
        live.sort();
        AbstractState {
            app: app_name(self),
            objs: objs(self),
            groups: self
                .groups
                .iter()
                .map(|g| AbstractGroup {
                    name: g.name.clone(),
                    installed: g.installed,
                    def_ver: g.def_ver,
                    uses: (*g.uses).clone(),
                    count: g.plan.instances,
                })
                .collect(),
            cfg_ix: self.reload.applied,
            phase: phase(self),
            pending: self.reload.queued.is_some(),
            slots: self
                .slots
                .values()
                .map(|s| AbstractSlot {
                    group: name(s.group),
                    index: s.index,
                    st: s.state.display(),
                    after: after_name(s.after),
                    def_ver: s.def_ver,
                    argv: s
                        .plan
                        .as_ref()
                        .map(|p| p.argv.iter().map(|a| a.text.clone()).collect())
                        .unwrap_or_default(),
                    generation: s.launches,
                    in_roll: s.reload_roll,
                })
                .collect(),
            live,
            faults: self.ghost.faults,
            cmds: self.ghost.cmds,
            launch_while_stopping: self.ghost.launch_while_stopping,
            deleted_kept: self.ghost.deleted_kept,
            unexpected_exit: self.ghost.unexpected_exit,
        }
    }
}

/// C-7d: every live process's objects exist.
#[must_use]
pub fn objectsForLive(core: &Core) -> bool {
    let objs = objs(core);
    core.live_uses().all(|(_, u)| u.is_subset(&objs))
}

/// C-7d: whatever is installed can be launched: its objects exist. Holds
/// from the moment the objects are created until they are destroyed.
#[must_use]
pub fn objectsForInstalled(core: &Core) -> bool {
    if !matches!(app_name(core), "starting" | "running" | "stopping") {
        return true;
    }
    let objs = objs(core);
    core.groups
        .iter()
        .filter(|g| g.installed)
        .all(|g| g.uses.is_subset(&objs))
}

/// A process of a group that's no longer installed is on its way out.
/// A process that survived SIGKILL and was given up on (P-10b) is exempt.
#[must_use]
pub fn removedGroupsStopping(core: &Core) -> bool {
    core.live_uses().all(|((id, _), _)| {
        core.slots.get(id).is_none_or(|s| {
            core.group_rt(s.group).is_some_and(|g| g.installed) || s.state == SlotState::Stopping
        })
    })
}

/// P-9a: no more than one batch of a group is being restarted at a time.
///
/// An operator's `scale`, which the model does not have, can delete slots
/// of the group while a batch restarts. The batch is held to the size it
/// was allowed when it began, not to what the slots left would allow.
#[must_use]
pub fn batchBound(core: &Core) -> bool {
    core.groups
        .iter()
        .zip(0u32..)
        .filter(|(g, _)| g.installed)
        .all(|(g, i)| {
            let now = u32::try_from(g.slots.len()).unwrap_or(u32::MAX);
            let then = core.ghost.roll_of.get(&GroupId(i)).copied().unwrap_or(0);
            let bound = Core::eff_batch_of(g, now.max(then));
            core.active_roll(g) <= usize::try_from(bound).unwrap_or(usize::MAX)
        })
}

/// S-5a: without failures or operator commands, a rolling restart keeps
/// at least `min_ready` instances of every group ready. Tool groups,
/// which the model does not have and which start after the application
/// is running, are left out.
#[must_use]
pub fn minReadyKept(core: &Core) -> bool {
    if phase(core) != "roll" || core.ghost.faults != 0 || core.ghost.cmds != 0 {
        return true;
    }
    core.groups
        .iter()
        .filter(|g| g.installed && !g.tool)
        .all(|g| usize::try_from(g.ready).unwrap_or(usize::MAX) >= min_ready(g).min(g.slots.len()))
}

/// P-9c: slots the new configuration keeps are restarted in place, never
/// deleted.
#[must_use]
pub fn slotsKept(core: &Core) -> bool {
    !core.ghost.deleted_kept
}

/// No launch after shutdown has begun.
#[must_use]
pub fn noLaunchWhileStopping(core: &Core) -> bool {
    !core.ghost.launch_while_stopping
}

/// No exit of a slot that has no process.
#[must_use]
pub fn noUnexpectedExit(core: &Core) -> bool {
    !core.ghost.unexpected_exit
}

/// Settled: running, no reload in progress, nothing in transition.
#[must_use]
pub fn settled(core: &Core) -> bool {
    app_name(core) == "running"
        && core.reload.run.is_none()
        && core
            .slots
            .values()
            .all(|s| matches!(s.state.display(), "ready" | "stopped"))
}

/// Once settled (and without operator commands), the application is
/// exactly the configuration: its objects, its groups, their counts and
/// definitions.
///
/// In the model a slot is `stopped` only by an operator command, so with
/// `cmds == 0` a settled state has ready slots only. The core has other
/// ways to stop a slot for good (a process that survives SIGKILL, P-10b;
/// `max_runtime`), so a state with a stopped slot is not held to this.
#[must_use]
pub fn converged(core: &Core) -> bool {
    if !settled(core)
        || core.ghost.cmds != 0
        || core.slots.values().any(|s| s.state != SlotState::Ready)
    {
        return true;
    }
    if let Some(target) = &core.reload.target {
        let installed: BTreeSet<String> = core
            .groups
            .iter()
            .filter(|g| g.installed)
            .map(|g| g.name.clone())
            .collect();
        if installed != target.groups || objs(core) != target.objects {
            return false;
        }
    }
    core.groups.iter().all(|g| {
        let slots = || g.slots.iter().filter_map(|id| core.slots.get(id));
        if g.installed {
            usize::try_from(g.plan.instances).is_ok_and(|n| n == g.slots.len())
                && slots().all(|s| s.state == SlotState::Ready && s.def_ver == g.def_ver)
        } else {
            g.slots.is_empty()
        }
    })
}

/// After exit: no processes, no objects.
#[must_use]
pub fn exitedClean(core: &Core) -> bool {
    app_name(core) != "exited" || (core.live_uses().next().is_none() && !core.objects_exist)
}

/// No stall: while a reload is in progress, one of its steps is enabled,
/// the runtime owes it an answer, or a slot is on its way somewhere.
#[must_use]
pub fn canProgress(core: &Core) -> bool {
    core.reload.run.is_none()
        || core.reload_can_act()
        || core
            .slots
            .values()
            .any(|s| pending(core, s) || core.can_dispatch(s.id) || core.can_op_done(s.id))
}

/// The invariants of `spec/reload.qnt` (its `safety`), by name.
pub const INVARIANTS: &[Invariant] = &[
    ("reload::objectsForLive", objectsForLive),
    ("reload::objectsForInstalled", objectsForInstalled),
    ("reload::removedGroupsStopping", removedGroupsStopping),
    ("reload::batchBound", batchBound),
    ("reload::minReadyKept", minReadyKept),
    ("reload::slotsKept", slotsKept),
    ("reload::noLaunchWhileStopping", noLaunchWhileStopping),
    ("reload::noUnexpectedExit", noUnexpectedExit),
    ("reload::converged", converged),
    ("reload::exitedClean", exitedClean),
    ("reload::canProgress", canProgress),
];
