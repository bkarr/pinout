//! Queue taps (spec §10.7, MP-9) and output taps (spec §12.6, I-4).
//!
//! A queue tap is the protocol of `spec/tap.qnt`, and its phases carry
//! the model's names:
//!
//! ```text
//! tap:     creating ──TapStarted──► tapping ──all acks──► tapped
//! untap:   tapped ──► holding ──all acks──► draining ──TapDrained──► switching
//!                 ──all acks──► releasing ──all acks──► stopping ──TapStopped──► gone
//! untap unordered:
//!          tapped ──► switching ──all acks──► draining_after ──TapDrained──► stopping
//! ```
//!
//! | model action | here |
//! |---|---|
//! | `startTap` | [`Event::TapStarted`](crate::Event) for a tap in `creating` |
//! | `tapComplete`, `holdComplete`, `switchComplete`, `releaseComplete` | the [`TapStep`] of the same name |
//! | `startUntap` | the `untap` command |
//! | `drainComplete`, `drainAfterSwitch` | [`Event::TapDrained`](crate::Event) |
//! | `handle(w)` | `ack` from the writer |
//! | `restart(w)` | the writer's exit, and its next `hello` |
//!
//! The model's `desiredTarget` and `desiredHeld` are the tap's
//! `target_tap` and `held`: every writer slot of the tap has the same
//! desired values, and a slot's handshake reads them from here
//! (`Core::tap_overlay`, `Core::tap_holds`), which is how a writer
//! that restarts during a tap or untap comes back pointing at the right
//! queue and in the right hold state. The model's `pending` is the
//! number of messages the tap has outstanding to a writer.
//!
//! The model leaves out refusals. Here: a `nack` or a timeout while
//! *tapping* fails the tap, and the writers that switched are switched
//! back (spec §10.7 step 4), by the steps of an unordered untap. A
//! refusal during an *untap* suspends it: the desired values stay, the
//! command is answered as failed, and the untap goes on when the writer
//! restarts (its handshake delivers the desired values) or `untap` is
//! sent again.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::json;

use super::{MsgKind, Owner};
use crate::app::{AppState, Core, Cx};
use crate::control::sched::{done, send};
use crate::control::{Reply, ReplyTo, Selector};
use crate::event::{Effect, Epoch, OutputTapSlot, RuntimeQueue, SlotId, SlotRef, TimerKey};
use crate::host::Host;
use crate::model::{DefSite, GroupId, LogLevel};
use crate::objects::{ObjectKind, ObjectOptions, runtime_object_name};
use crate::reload::fingerprint::Deps;
use crate::validate::lookup;

/// Time the runtime has to answer [`Effect::StopTap`] with
/// [`Event::TapStopped`](crate::Event) (and, at shutdown, a pending
/// [`Effect::StartTap`] before that): the tee's SIGTERM, its SIGKILL
/// after 10 s, the 5 s a killed process gets, and a margin. After it the
/// core gives the tap up, so that no `untap` and no shutdown hangs.
pub const TAP_STOP_TIMEOUT: Duration = Duration::from_secs(20);

/// Where a tap is. The names in the comments are the phases of
/// `spec/tap.qnt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TapPhase {
    /// `idle`: the queues and the tee are being created.
    Creating,
    /// `tapping`: the writers are being pointed at the tap queue.
    Tapping,
    /// `tapped`.
    Tapped,
    /// `holding`: the writers are being held.
    Holding,
    /// `draining`: held; the tap queue is draining.
    Draining,
    /// `switching`: the writers are being pointed back.
    Switching,
    /// `releasing`: the writers are being released.
    Releasing,
    /// `draining_after`: switched back without hold; the tap queue is
    /// draining.
    DrainingAfter,
    /// `done`: the tee is being stopped and the queues destroyed.
    Stopping,
}

impl TapPhase {
    /// The model's name for the phase.
    #[must_use]
    pub const fn model_name(self) -> &'static str {
        match self {
            Self::Creating => "idle",
            Self::Tapping => "tapping",
            Self::Tapped => "tapped",
            Self::Holding => "holding",
            Self::Draining => "draining",
            Self::Switching => "switching",
            Self::Releasing => "releasing",
            Self::DrainingAfter => "draining_after",
            Self::Stopping => "done",
        }
    }

    /// The phase as the status document shows it. The steps of the
    /// protocol are pinout's own business.
    #[must_use]
    pub const fn shown(self) -> &'static str {
        match self {
            Self::Creating | Self::Tapping => STARTING,
            Self::Tapped => ACTIVE,
            Self::Holding
            | Self::Draining
            | Self::Switching
            | Self::Releasing
            | Self::DrainingAfter
            | Self::Stopping => ENDING,
        }
    }
}

const STARTING: &str = "starting";
const ACTIVE: &str = "active";
const ENDING: &str = "ending";

/// The values of a tap's `phase` in the status document (spec §12.5), of
/// a queue tap and an output tap alike.
pub const SHOWN_PHASES: [&str; 3] = [STARTING, ACTIVE, ENDING];

/// The tap actions of `spec/tap.qnt` that pinout takes by itself, once
/// every writer has acknowledged. [`Core::handle`] runs them; the
/// conformance tests run them one at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TapStep {
    /// `tapComplete`
    TapComplete,
    /// `holdComplete`
    HoldComplete,
    /// `switchComplete`
    SwitchComplete,
    /// `releaseComplete`
    ReleaseComplete,
}

/// Every [`TapStep`].
pub const TAP_STEPS: [TapStep; 4] = [
    TapStep::TapComplete,
    TapStep::HoldComplete,
    TapStep::SwitchComplete,
    TapStep::ReleaseComplete,
];

/// A queue tap.
#[derive(Debug, Clone)]
pub(crate) struct Tap {
    pub(crate) id: u64,
    /// Logical name of the tapped queue.
    pub(crate) object: String,
    /// Its physical name.
    pub(crate) orig: String,
    /// T.
    pub(crate) tap_q: String,
    /// C.
    pub(crate) copy_q: String,
    /// Created `unordered`: its untap never holds (MP-9c).
    pub(crate) unordered: bool,
    /// The untap in progress holds the writers.
    pub(crate) hold: bool,
    pub(crate) phase: TapPhase,
    /// `desiredTarget` of every writer is the tap queue.
    pub(crate) target_tap: bool,
    /// `desiredHeld` of every writer.
    pub(crate) held: bool,
    /// The writer groups, each with the settings that refer to the queue.
    pub(crate) groups: Vec<(GroupId, Vec<String>)>,
    /// The reply target of the command in progress.
    reply: Option<ReplyTo>,
    verb: &'static str,
    /// Why the tap failed, while it is being reverted.
    failed: Option<String>,
    /// Writers that refused a step of the untap, with their reasons.
    pub(crate) refused: BTreeMap<SlotId, String>,
    /// Shutdown has begun: the protocol is over, the tee runs on until
    /// the objects go.
    pub(crate) ending: bool,
    /// The operator accepted reordering (`unordered`), or a failed tap
    /// is being reverted: per-writer order is not promised (MP-9c).
    pub(crate) reorder: bool,
    /// Copies the tee could not write.
    pub(crate) dropped: u64,
    /// The epoch of the timer that bounds the wait for the runtime's
    /// `TapStopped`; 0 while none is armed.
    stop_epoch: u64,
}

impl Tap {
    const fn shown_phase(&self) -> &'static str {
        if self.ending {
            ENDING
        } else {
            self.phase.shown()
        }
    }
}

/// An output tap.
#[derive(Debug, Clone)]
pub(crate) struct OutTap {
    pub(crate) queue: String,
    pub(crate) slots: Vec<SlotId>,
    pub(crate) selector: String,
    reply: Option<ReplyTo>,
    pub(crate) started: bool,
}

/// A writer slot of a tap, for tests and for the simulated environment
/// of [`crate::conform::tap`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TapWriter {
    /// Group name.
    pub group: String,
    /// Slot index.
    pub index: u32,
    /// The slot and its current generation.
    pub slot: SlotRef,
    /// The settings a tap of the object switches.
    pub settings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapMsg {
    Set,
    Hold,
    Release,
}

impl Core {
    fn tap_by_object(&self, object: &str) -> Option<&Tap> {
        self.mg.taps.values().find(|t| t.object == object)
    }

    /// The tap queue a setting of a group is switched to, if a tap has
    /// it switched.
    pub(crate) fn tap_overlay(&self, group: GroupId, name: &str) -> Option<&str> {
        self.mg
            .taps
            .values()
            .find(|t| {
                t.target_tap
                    && t.groups
                        .iter()
                        .any(|(g, names)| *g == group && names.iter().any(|n| n == name))
            })
            .map(|t| t.tap_q.as_str())
    }

    /// The object whose tap owns a setting of a group, switched or not.
    pub(crate) fn tap_controls(&self, group: GroupId, name: &str) -> Option<&str> {
        self.mg
            .taps
            .values()
            .find(|t| {
                t.groups
                    .iter()
                    .any(|(g, names)| *g == group && names.iter().any(|n| n == name))
            })
            .map(|t| t.object.as_str())
    }

    /// True if a tap holds the writers of this group.
    pub(crate) fn tap_holds(&self, group: GroupId) -> bool {
        self.mg
            .taps
            .values()
            .any(|t| t.held && t.groups.iter().any(|(g, _)| *g == group))
    }

    /// The object of a tap that needs every writer of this group to
    /// support `hold` (MP-9a): an ordered tap, from its creation until
    /// its untap has switched the writers back and released them. A tap
    /// that is `unordered`, is being reverted, or is ending with the
    /// application needs none.
    pub(crate) fn tap_needs_hold(&self, group: GroupId) -> Option<&str> {
        self.mg
            .taps
            .values()
            .find(|t| {
                !t.reorder
                    && !t.ending
                    && !matches!(t.phase, TapPhase::Releasing | TapPhase::Stopping)
                    && t.groups.iter().any(|(g, _)| *g == group)
            })
            .map(|t| t.object.as_str())
    }

    /// The settings of a group whose templates refer to an object,
    /// directly or through variables (DESIGN §10.4).
    fn setting_refs(&self, group: GroupId, object: &str) -> Vec<String> {
        let Some(g) = self.group_rt(group) else {
            return Vec::new();
        };
        let Some(def) = g.def() else {
            return Vec::new();
        };
        let app = &g.app;
        let site = DefSite::Group(g.gid);
        let mut deps = Deps::new(app);
        def.settings
            .iter()
            .filter(|(_, text)| {
                text.tpl.refs().any(|r| {
                    let root = r.path.root.as_str();
                    lookup(app, site, root)
                        .and_then(|at| deps.deep(at, root))
                        .is_some_and(|d| d.objects.contains(object))
                })
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The installed groups that declare the object in `writes` (I-2).
    fn writer_groups(&self, object: &str) -> Vec<GroupId> {
        self.groups
            .iter()
            .enumerate()
            .filter(|(_, g)| g.installed && g.image.writes.iter().any(|w| w == object))
            .filter_map(|(i, _)| u32::try_from(i).ok().map(GroupId))
            .collect()
    }

    /// The writer slots a tap of `object` has, or would have.
    #[doc(hidden)]
    #[must_use]
    pub fn tap_writers(&self, object: &str) -> Vec<TapWriter> {
        let groups: Vec<(GroupId, Vec<String>)> = match self.tap_by_object(object) {
            Some(t) => t.groups.clone(),
            None => self
                .writer_groups(object)
                .into_iter()
                .map(|g| (g, self.setting_refs(g, object)))
                .collect(),
        };
        let mut out = Vec::new();
        for (gid, settings) in groups {
            let Some(g) = self.group_rt(gid) else {
                continue;
            };
            for s in g.slots.iter().filter_map(|id| self.slots.get(id)) {
                out.push(TapWriter {
                    group: g.name.clone(),
                    index: s.index,
                    slot: s.slot_ref(),
                    settings: settings.clone(),
                });
            }
        }
        out
    }

    fn slot_name(&self, id: SlotId) -> String {
        self.label(id).map_or_else(
            || format!("slot {}", id.0),
            |l| format!("{}#{}", l.group, l.index),
        )
    }

    fn rt_queue(&mut self, host: &dyn Host, max_depth: u32, discard: bool) -> RuntimeQueue {
        self.mg.next_rt = self.mg.next_rt.saturating_add(1);
        RuntimeQueue {
            physical: runtime_object_name(&self.app_plan.id.text, host.pid(), self.mg.next_rt),
            max_depth,
            discard,
        }
    }

    // ---------------------------------------------------------------- `tap`

    /// `tap <object> [unordered]`: the checks of spec §10.7 step 1
    /// (MP-9a), then the queues and the tee.
    pub(crate) fn tap_command(
        &mut self,
        object: &str,
        unordered: bool,
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) -> Result<(), String> {
        let Some(plan) = self.objects.objects.iter().find(|o| o.name == object) else {
            return Err(format!("no object `{object}`"));
        };
        if plan.kind != ObjectKind::Queue {
            return Err(format!(
                "`{object}` is a {}, not a queue",
                plan.kind.as_str()
            ));
        }
        let orig = plan.physical.text.clone();
        let depth = match &plan.options {
            ObjectOptions::Queue(q) => q.max_depth,
            _ => 0,
        };
        if let Some(t) = self.tap_by_object(object) {
            return Err(format!("`{object}` is already tapped (tap {})", t.id));
        }
        let writers = self.writer_groups(object);
        if writers.is_empty() {
            return Err(format!(
                "no group declares `{object}` in `writes`, so its writers are not known (I-2)"
            ));
        }
        let mut groups = Vec::new();
        for gid in writers {
            let Some(g) = self.group_rt(gid) else {
                continue;
            };
            if !g.def().is_some_and(|d| d.managed) {
                return Err(format!(
                    "writer group `{}` is not managed: it can be re-pointed only by a reload with a restart",
                    g.name
                ));
            }
            let settings = self.setting_refs(gid, object);
            if settings.is_empty() {
                return Err(format!(
                    "writer group `{}` has no setting that refers to `{object}`, so it cannot be re-pointed",
                    g.name
                ));
            }
            if !unordered {
                let no_hold = g
                    .slots
                    .iter()
                    .filter_map(|id| self.slots.get(id))
                    .find(|s| self.managed_open(s.id) && !s.managed.caps.hold);
                if let Some(s) = no_hold {
                    return Err(format!(
                        "writer {}#{} does not support `hold`; use `tap {object} unordered` if the consumers tolerate reordering",
                        g.name, s.index
                    ));
                }
            }
            groups.push((gid, settings));
        }
        self.mg.next_tap = self.mg.next_tap.saturating_add(1);
        let id = self.mg.next_tap;
        let tap_queue = self.rt_queue(cx.host, depth, false);
        let copy_queue = self.rt_queue(cx.host, depth, true);
        self.mg.taps.insert(
            id,
            Tap {
                id,
                object: object.to_owned(),
                orig: orig.clone(),
                tap_q: tap_queue.physical.clone(),
                copy_q: copy_queue.physical.clone(),
                unordered,
                hold: false,
                phase: TapPhase::Creating,
                target_tap: false,
                held: false,
                groups,
                reply: to.cloned(),
                verb: "tap",
                failed: None,
                refused: BTreeMap::new(),
                ending: false,
                reorder: unordered,
                dropped: 0,
                stop_epoch: 0,
            },
        );
        send(to, Reply::Accepted, cx);
        cx.fx.push(Effect::StartTap {
            tap: id,
            tap_queue,
            copy_queue,
            to: orig,
        });
        Ok(())
    }

    /// The model's `startTap`: T, C and the tee exist; point every
    /// writer at T.
    pub(crate) fn on_tap_started(&mut self, id: u64, result: Result<(), String>, cx: &mut Cx<'_>) {
        let Some(t) = self.mg.taps.get_mut(&id) else {
            return;
        };
        if t.phase != TapPhase::Creating {
            return;
        }
        match result {
            Err(why) => {
                let reply = t.reply.take();
                let object = t.object.clone();
                self.mg.taps.remove(&id);
                cx.log(
                    LogLevel::Error,
                    format!("tap of `{object}` failed: {why}"),
                    None,
                );
                done(
                    reply.as_ref(),
                    false,
                    format!("tap of `{object}` failed: {why}"),
                    cx,
                );
                self.tap_gone(cx);
            }
            Ok(()) if t.ending => self.tap_stop(id, cx),
            Ok(()) => {
                t.phase = TapPhase::Tapping;
                t.target_tap = true;
                self.tap_send_all(id, TapMsg::Set, None, cx);
                self.tap_restart_out_of_reach(id, cx);
            }
        }
    }

    /// The model's `relaunch` at `startTap`: a writer whose channel closed
    /// before the tap was left running unmanaged, and cannot be pointed at
    /// the tap queue. The tap waits for it (`tap_writer_out_of_reach`), so
    /// it is restarted, as a writer whose channel closes during a tap is.
    fn tap_restart_out_of_reach(&mut self, id: u64, cx: &mut Cx<'_>) {
        if cfg!(mutant = "tap_ignores_closed_writer") {
            return;
        }
        let Some(groups) = self.mg.taps.get(&id).map(|t| t.groups.clone()) else {
            return;
        };
        let mut out = Vec::new();
        for (gid, _) in groups {
            let slots = self
                .group_rt(gid)
                .map(|g| g.slots.clone())
                .unwrap_or_default();
            out.extend(slots.into_iter().filter(|slot| {
                self.slots.get(slot).is_some_and(|s| {
                    s.pid.is_some()
                        && s.managed.channel == super::Channel::Closed
                        && s.state != crate::slot::SlotState::Stopping
                })
            }));
        }
        for slot in out {
            cx.log(
                LogLevel::Warning,
                "a tap controls this instance, and its managed channel is closed: restarting it to get its channel back".to_owned(),
                self.label(slot),
            );
            self.restart_by_core(slot, cx);
        }
    }

    // -------------------------------------------------------------- `untap`

    /// `untap <object> [unordered]`: the model's `startUntap`.
    pub(crate) fn untap_command(
        &mut self,
        object: &str,
        unordered: bool,
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) -> Result<(), String> {
        let Some(t) = self.mg.taps.values_mut().find(|t| t.object == object) else {
            return Err(format!("`{object}` is not tapped"));
        };
        let id = t.id;
        match t.phase {
            TapPhase::Creating | TapPhase::Tapping => {
                Err(format!("the tap on `{object}` is still being set up"))
            }
            TapPhase::Tapped => {
                t.reply = to.cloned();
                t.verb = "untap";
                t.reorder = unordered || t.unordered;
                t.hold = !(t.reorder || cfg!(mutant = "untap_no_hold"));
                send(to, Reply::Accepted, cx);
                if t.hold {
                    t.held = true;
                    t.phase = TapPhase::Holding;
                    self.tap_send_all(id, TapMsg::Hold, None, cx);
                } else {
                    t.target_tap = false;
                    t.phase = TapPhase::Switching;
                    self.tap_send_all(id, TapMsg::Set, None, cx);
                }
                Ok(())
            }
            _ if !t.refused.is_empty() => {
                // A suspended untap: ask the writers that refused again.
                let again: Vec<SlotId> = std::mem::take(&mut t.refused).into_keys().collect();
                let msg = match t.phase {
                    TapPhase::Holding => TapMsg::Hold,
                    TapPhase::Releasing => TapMsg::Release,
                    _ => TapMsg::Set,
                };
                t.reply = to.cloned();
                t.verb = "untap";
                let groups = t.groups.clone();
                send(to, Reply::Accepted, cx);
                for slot in again {
                    let Some(group) = self.slots.get(&slot).map(|s| s.group) else {
                        continue;
                    };
                    if let Some((_, names)) = groups.iter().find(|(g, _)| *g == group) {
                        self.tap_send(id, slot, msg, names, cx);
                    }
                }
                Ok(())
            }
            _ => Err(format!("an untap of `{object}` is already in progress")),
        }
    }

    /// The model's `sendAll`: one message to every writer slot that has
    /// an open channel. The others get the desired values at their next
    /// handshake.
    fn tap_send_all(&mut self, id: u64, msg: TapMsg, except: Option<SlotId>, cx: &mut Cx<'_>) {
        let Some(groups) = self.mg.taps.get(&id).map(|t| t.groups.clone()) else {
            return;
        };
        for (gid, names) in groups {
            let slots = self
                .group_rt(gid)
                .map(|g| g.slots.clone())
                .unwrap_or_default();
            for slot in slots {
                if Some(slot) != except {
                    self.tap_send(id, slot, msg, &names, cx);
                }
            }
        }
    }

    fn tap_send(&mut self, id: u64, slot: SlotId, msg: TapMsg, names: &[String], cx: &mut Cx<'_>) {
        let owner = Owner::Tap(id);
        match msg {
            TapMsg::Set => {
                for name in names {
                    // The desired value, as the tap has just set it.
                    let Some(value) = self.managed_value(slot, name) else {
                        continue;
                    };
                    let kind = MsgKind::Set {
                        name: name.clone(),
                        value,
                    };
                    self.managed_post(slot, kind, None, owner, cx);
                }
            }
            TapMsg::Hold => {
                self.managed_post(slot, MsgKind::Hold, None, owner, cx);
            }
            TapMsg::Release => {
                // Another tap may still hold the same writers.
                let held = self
                    .slots
                    .get(&slot)
                    .is_some_and(|s| self.tap_holds(s.group));
                if !held {
                    self.managed_post(slot, MsgKind::Release, None, owner, cx);
                }
            }
        }
    }

    /// The model's `allAcked`, and no writer has refused, and no writer
    /// is out of reach.
    fn tap_all_acked(&self, t: &Tap) -> bool {
        t.refused.is_empty()
            && !self
                .mg
                .outstanding
                .values()
                .any(|o| o.owner == Owner::Tap(t.id))
            && !self.tap_writer_out_of_reach(t)
    }

    /// The model's `not(reachable(w))` for some writer of the tap: its
    /// process runs on with a closed channel, and until it exits it goes
    /// on writing where it was last told to, whatever the tap desires. Its
    /// messages are completed when it exits (its next launch gets the
    /// desired values), but no step of the tap may complete before, or an
    /// untap could stop the tee while the process still writes to the tap
    /// queue.
    fn tap_writer_out_of_reach(&self, t: &Tap) -> bool {
        if cfg!(mutant = "tap_ignores_closed_writer") {
            return false;
        }
        t.groups.iter().any(|(gid, _)| {
            self.group_rt(*gid).is_some_and(|g| {
                g.slots.iter().any(|id| {
                    self.slots.get(id).is_some_and(|s| {
                        s.pid.is_some() && s.managed.channel == super::Channel::Closed
                    })
                })
            })
        })
    }

    /// True if the model action is enabled for the tap of `object`.
    #[doc(hidden)]
    #[must_use]
    pub fn tap_step_enabled(&self, object: &str, step: TapStep) -> bool {
        self.tap_by_object(object)
            .is_some_and(|t| self.tap_can(t, step))
    }

    fn tap_can(&self, t: &Tap, step: TapStep) -> bool {
        let phase = match step {
            TapStep::TapComplete => TapPhase::Tapping,
            TapStep::HoldComplete => TapPhase::Holding,
            TapStep::SwitchComplete => TapPhase::Switching,
            TapStep::ReleaseComplete => TapPhase::Releasing,
        };
        !t.ending && t.phase == phase && self.tap_all_acked(t)
    }

    /// Runs one tap action of the model, if it is enabled.
    #[doc(hidden)]
    pub fn step_tap(
        &mut self,
        now: crate::Time,
        object: &str,
        step: TapStep,
        host: &dyn Host,
    ) -> Option<Vec<Effect>> {
        let id = self.tap_by_object(object).map(|t| t.id)?;
        if !self.tap_step_enabled(object, step) {
            return None;
        }
        let mut cx = Cx {
            now,
            host,
            fx: Vec::new(),
        };
        self.tap_run(id, step, &mut cx);
        Some(cx.fx)
    }

    fn tap_run(&mut self, id: u64, step: TapStep, cx: &mut Cx<'_>) {
        let Some(t) = self.mg.taps.get_mut(&id) else {
            return;
        };
        match step {
            TapStep::TapComplete => {
                t.phase = TapPhase::Tapped;
                let message = format!(
                    "tap {id} on `{}`: read the copies from {}",
                    t.object, t.copy_q
                );
                let data = json!({
                    "id": id,
                    "kind": "queue",
                    "of": t.object,
                    "queue": t.copy_q,
                    "tap_queue": t.tap_q,
                    "unordered": t.unordered,
                });
                if let Some(to) = t.reply.take() {
                    cx.fx.push(Effect::Reply {
                        to,
                        reply: Reply::Document { message, data },
                    });
                }
            }
            TapStep::HoldComplete => {
                t.phase = TapPhase::Draining;
                cx.fx.push(Effect::AwaitTapDrained { tap: id });
            }
            TapStep::SwitchComplete => {
                if t.hold {
                    t.held = false;
                    t.phase = TapPhase::Releasing;
                    self.tap_send_all(id, TapMsg::Release, None, cx);
                } else {
                    t.phase = TapPhase::DrainingAfter;
                    cx.fx.push(Effect::AwaitTapDrained { tap: id });
                }
            }
            TapStep::ReleaseComplete => self.tap_stop(id, cx),
        }
    }

    /// Runs every enabled tap action. True if one ran.
    pub(crate) fn advance_taps(&mut self, cx: &mut Cx<'_>) -> bool {
        if self.state != AppState::Running || self.mg.taps.is_empty() {
            return false;
        }
        let mut progressed = false;
        let ids: Vec<u64> = self.mg.taps.keys().copied().collect();
        for id in ids {
            for step in TAP_STEPS {
                if self.mg.taps.get(&id).is_some_and(|t| self.tap_can(t, step)) {
                    self.tap_run(id, step, cx);
                    progressed = true;
                }
            }
        }
        progressed
    }

    /// The model's `drainComplete` and `drainAfterSwitch`: T is empty
    /// and the tee has nothing in hand.
    pub(crate) fn on_tap_drained(&mut self, id: u64, cx: &mut Cx<'_>) {
        let Some(t) = self.mg.taps.get_mut(&id) else {
            return;
        };
        if t.ending {
            return;
        }
        match t.phase {
            TapPhase::Draining => {
                t.target_tap = false;
                t.phase = TapPhase::Switching;
                self.tap_send_all(id, TapMsg::Set, None, cx);
            }
            TapPhase::DrainingAfter => self.tap_stop(id, cx),
            _ => {}
        }
    }

    /// Ends a tap: asks the runtime to stop the tee and destroy T and C,
    /// and bounds the wait for its answer with [`TAP_STOP_TIMEOUT`].
    fn tap_stop(&mut self, id: u64, cx: &mut Cx<'_>) {
        let Some(t) = self.mg.taps.get_mut(&id) else {
            return;
        };
        t.phase = TapPhase::Stopping;
        cx.fx.push(Effect::StopTap { tap: id });
        self.tap_arm_stop(id, cx);
    }

    fn tap_arm_stop(&mut self, id: u64, cx: &mut Cx<'_>) {
        let epoch = self.epoch();
        if let Some(t) = self.mg.taps.get_mut(&id) {
            t.stop_epoch = epoch;
            cx.fx.push(Effect::SetTimer {
                key: TimerKey::TapStop(id),
                epoch: Epoch(epoch),
                at: cx.now.plus(TAP_STOP_TIMEOUT),
            });
        }
    }

    /// The tee is gone and T and C are destroyed: the tap is over.
    pub(crate) fn on_tap_stopped(&mut self, id: u64, cx: &mut Cx<'_>) {
        if self.mg.taps.get(&id).map(|t| t.phase) != Some(TapPhase::Stopping) {
            return;
        }
        self.tap_finish(id, false, cx);
    }

    /// [`TimerKey::TapStop`]: the runtime has not answered the end of a
    /// tap in [`TAP_STOP_TIMEOUT`]. The tap is given up, so that neither
    /// an `untap` nor the shutdown waits for ever; what is left of its
    /// queues goes with the application's objects.
    pub(crate) fn on_tap_stop_timer(&mut self, id: u64, epoch: Epoch, cx: &mut Cx<'_>) {
        let Some(t) = self.mg.taps.get(&id) else {
            return;
        };
        let waiting = t.phase == TapPhase::Stopping || (t.phase == TapPhase::Creating && t.ending);
        if t.stop_epoch != epoch.0 || !waiting {
            return;
        }
        cx.log(
            LogLevel::Error,
            format!(
                "tap {id} on `{}`: the tee and its queues were not reported gone within {}; giving the tap up",
                t.object,
                crate::units::print_duration(TAP_STOP_TIMEOUT)
            ),
            None,
        );
        self.tap_finish(id, true, cx);
    }

    fn tap_finish(&mut self, id: u64, timed_out: bool, cx: &mut Cx<'_>) {
        let Some(t) = self.mg.taps.remove(&id) else {
            return;
        };
        match (&t.failed, t.reply.as_ref()) {
            (None, Some(to)) if timed_out => done(
                Some(to),
                false,
                format!(
                    "untap of `{}`: the writers are back on the queue, but the tee was not reported stopped",
                    t.object
                ),
                cx,
            ),
            (Some(why), to) => done(
                to,
                false,
                format!("tap of `{}` failed and was reverted: {why}", t.object),
                cx,
            ),
            (None, Some(to)) => done(Some(to), true, format!("untap of `{}`: done", t.object), cx),
            (None, None) => {}
        }
        if !t.ending {
            cx.log(
                LogLevel::Info,
                format!("tap {id} on `{}` removed", t.object),
                None,
            );
        }
        self.tap_gone(cx);
    }

    pub(crate) fn on_tee_drops(&mut self, id: u64, dropped: u64) {
        if let Some(t) = self.mg.taps.get_mut(&id) {
            t.dropped = dropped;
        }
    }

    /// A writer answered a message of the tap, or the message is
    /// complete because the writer's launch is over.
    pub(crate) fn tap_message_done(
        &mut self,
        id: u64,
        slot: SlotId,
        kind: &MsgKind,
        result: Result<(), String>,
        cx: &mut Cx<'_>,
    ) {
        let Err(reason) = result else {
            return; // the step runs when every writer has answered
        };
        let who = self.slot_name(slot);
        let label = self.label(slot);
        let Some(t) = self.mg.taps.get_mut(&id) else {
            return;
        };
        if t.ending {
            return;
        }
        let text = format!("{who} refused `{}`: {reason}", kind.verb());
        if t.phase == TapPhase::Tapping {
            // Spec §10.7 step 4: revert the writers that switched, and
            // fail the command.
            cx.log(
                LogLevel::Error,
                format!("tap of `{}` failed: {text}; reverting", t.object),
                label,
            );
            t.failed = Some(text);
            t.reorder = true;
            t.target_tap = false;
            t.hold = false;
            t.phase = TapPhase::Switching;
            self.tap_send_all(id, TapMsg::Set, Some(slot), cx);
            return;
        }
        cx.log(
            LogLevel::Error,
            format!("untap of `{}` suspended: {text}", t.object),
            label,
        );
        let message = format!(
            "untap of `{0}` suspended: {text}; it goes on when the instance restarts, or send `untap {0}` again",
            t.object
        );
        t.refused.insert(slot, reason);
        if let Some(to) = t.reply.take() {
            done(Some(&to), false, message, cx);
        }
    }

    /// A writer's launch is over or the slot is gone: its refusal is
    /// moot, because its next handshake delivers the desired values.
    pub(crate) fn tap_writer_gone(&mut self, slot: SlotId) {
        for t in self.mg.taps.values_mut() {
            t.refused.remove(&slot);
        }
    }

    /// Shutdown: the commands in progress are answered, and the protocol
    /// stops. The tees run on, forwarding what the writers still write,
    /// until the stages have stopped.
    pub(crate) fn tap_shutdown(&mut self, cx: &mut Cx<'_>) {
        for t in self.mg.taps.values_mut() {
            t.ending = true;
            t.refused.clear();
            if let Some(to) = t.reply.take() {
                done(
                    Some(&to),
                    false,
                    format!("{}: dropped: shutdown", t.verb),
                    cx,
                );
            }
        }
        self.mg
            .outstanding
            .retain(|_, o| !matches!(o.owner, Owner::Tap(_)));
        for (id, t) in &mut self.mg.out_taps {
            if let Some(to) = t.reply.take() {
                done(
                    Some(&to),
                    false,
                    format!("tap-output {id}: dropped: shutdown"),
                    cx,
                );
            }
        }
    }

    /// The stages have stopped: end every tap that is left (SO-5). True
    /// if `DestroyObjects` must wait for a tee to stop.
    pub(crate) fn taps_end(&mut self, cx: &mut Cx<'_>) -> bool {
        for id in std::mem::take(&mut self.mg.out_taps).into_keys() {
            cx.fx.push(Effect::StopOutputTap { tap: id });
        }
        let ids: Vec<u64> = self.mg.taps.keys().copied().collect();
        for id in ids {
            let Some(t) = self.mg.taps.get_mut(&id) else {
                continue;
            };
            t.ending = true;
            match t.phase {
                // Its `StopTap` is out, and so is its timer.
                TapPhase::Stopping => {}
                // `TapStarted` is still to come, and `StopTap` follows
                // it: the wait for both is bounded from here.
                TapPhase::Creating => self.tap_arm_stop(id, cx),
                _ => self.tap_stop(id, cx),
            }
        }
        !self.mg.taps.is_empty()
    }

    /// A tap has gone: the objects can go once the last one has.
    fn tap_gone(&mut self, cx: &mut Cx<'_>) {
        if self.mg.destroy_wait && self.mg.taps.is_empty() && self.state == AppState::Destroying {
            self.mg.destroy_wait = false;
            cx.fx.push(Effect::DestroyObjects);
        }
    }

    // ---------------------------------------------------------- output taps

    /// `tap-output <selector>` (I-4, spec §12.6).
    pub(crate) fn tap_output_command(
        &mut self,
        selector: &Selector,
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) -> Result<(), String> {
        let ids = self.select(selector)?;
        let slots: Vec<OutputTapSlot> = ids
            .iter()
            .filter_map(|id| {
                let l = self.label(*id)?;
                Some(OutputTapSlot {
                    slot: *id,
                    stage: l.stage,
                    group: l.group,
                    index: l.index,
                })
            })
            .collect();
        self.mg.next_tap = self.mg.next_tap.saturating_add(1);
        let id = self.mg.next_tap;
        let queue = self.rt_queue(cx.host, self.objects.control_depth, true);
        self.mg.out_taps.insert(
            id,
            OutTap {
                queue: queue.physical.clone(),
                slots: ids,
                selector: selector.to_string(),
                reply: to.cloned(),
                started: false,
            },
        );
        send(to, Reply::Accepted, cx);
        cx.fx.push(Effect::StartOutputTap {
            tap: id,
            queue,
            slots,
        });
        Ok(())
    }

    pub(crate) fn on_output_tap_started(
        &mut self,
        id: u64,
        result: Result<(), String>,
        cx: &mut Cx<'_>,
    ) {
        let Some(t) = self.mg.out_taps.get_mut(&id) else {
            return;
        };
        if t.started {
            return;
        }
        match result {
            Ok(()) => {
                t.started = true;
                if let Some(to) = t.reply.take() {
                    cx.fx.push(Effect::Reply {
                        to,
                        reply: Reply::Document {
                            message: format!("output tap {id}: read the lines from {}", t.queue),
                            data: json!({
                                "id": id,
                                "kind": "output",
                                "of": t.selector,
                                "queue": t.queue,
                            }),
                        },
                    });
                }
            }
            Err(why) => {
                let reply = t.reply.take();
                self.mg.out_taps.remove(&id);
                cx.log(
                    LogLevel::Error,
                    format!("output tap {id} failed: {why}"),
                    None,
                );
                done(
                    reply.as_ref(),
                    false,
                    format!("output tap failed: {why}"),
                    cx,
                );
            }
        }
    }

    /// `untap-output <tap id>`.
    pub(crate) fn untap_output_command(
        &mut self,
        id: u64,
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) -> Result<(), String> {
        let Some(t) = self.mg.out_taps.remove(&id) else {
            return Err(format!("no output tap {id}"));
        };
        // A `tap-output` still waiting for its queue is answered too.
        done(
            t.reply.as_ref(),
            false,
            format!("output tap {id} removed before it started"),
            cx,
        );
        cx.fx.push(Effect::StopOutputTap { tap: id });
        send(to, Reply::Accepted, cx);
        done(to, true, format!("output tap {id} removed"), cx);
        Ok(())
    }

    /// The taps, for the status and describe documents.
    pub(crate) fn tap_docs(&self) -> Vec<crate::status::TapDoc> {
        let queue = self.mg.taps.values().map(|t| crate::status::TapDoc {
            id: t.id,
            kind: "queue",
            of: t.object.clone(),
            phase: t.shown_phase(),
            queue: t.copy_q.clone(),
            tap_queue: Some(t.tap_q.clone()),
            dropped: Some(t.dropped),
        });
        let output = self
            .mg
            .out_taps
            .iter()
            .map(|(id, t)| crate::status::TapDoc {
                id: *id,
                kind: "output",
                of: t.selector.clone(),
                phase: if t.started { ACTIVE } else { STARTING },
                queue: t.queue.clone(),
                tap_queue: None,
                dropped: None,
            });
        let mut all: Vec<_> = queue.chain(output).collect();
        all.sort_by_key(|t| t.id);
        all
    }

    /// True if a tap re-points settings of this group.
    pub(crate) fn tap_on_group(&self, group: GroupId) -> bool {
        self.mg
            .taps
            .values()
            .any(|t| !t.ending && t.groups.iter().any(|(g, _)| *g == group))
    }

    /// A slot is gone: output taps no longer list it.
    pub(crate) fn out_tap_slot_gone(&mut self, slot: SlotId) {
        for t in self.mg.out_taps.values_mut() {
            t.slots.retain(|s| *s != slot);
        }
    }
}
