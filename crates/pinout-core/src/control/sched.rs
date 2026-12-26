//! Command scheduling (spec §8.6, DESIGN §8.3).
//!
//! Each slot has one current operation and a FIFO of pending ones.
//! Operations on different slots proceed at the same time (C-3); those on
//! one slot run in arrival order (C-3a). An operation equal to the slot's
//! current one, or to its last pending one, is merged: dropped and logged
//! (C-3b). Shutdown empties every FIFO and abandons the current
//! operations (C-3c). `dispatch`, `doOp` and `opDone` are the actions of
//! `spec/lifecycle.qnt` with the same names.

use std::collections::{BTreeMap, VecDeque};

use indexmap::IndexMap;

use super::{Command, Reply, ReplyTo, Request, Selector, Source};
use crate::app::{AppState, Core, Cx, GroupRt};
use crate::event::{Effect, LogRecord, SlotId};
use crate::model::{GroupId, LogLevel};
use crate::plan::CriticalPlan;
use crate::reload::machine::OverlayChange;
use crate::slot::eval::{EvalKind, EvalResult};
use crate::slot::{After, Intent, SlotState};
use crate::status::DocKind;
use crate::vars::value::{Tagged, Value};

/// What an operation does to a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verb {
    /// `stop`
    Stop,
    /// `start`
    Start,
    /// `restart`
    Restart,
    /// Stop and delete (scale-down).
    Remove,
}

impl Verb {
    /// The model's name for it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Start => "start",
            Self::Restart => "restart",
            Self::Remove => "remove",
        }
    }
}

/// One operation on one slot. Two are equal, for merging, if their verbs
/// are.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Op {
    pub(crate) verb: Verb,
    run: u64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SlotOps {
    pub(crate) cur: Option<Op>,
    pub(crate) pending: VecDeque<Op>,
}

/// A command being carried out: its reply waits for its operations.
#[derive(Debug, Clone)]
struct Run {
    reply: Option<ReplyTo>,
    verb: &'static str,
    remaining: u32,
    rolling: u32,
    done: u32,
    failed: u32,
    merged: u32,
}

/// A group restart in batches (spec §7.7).
#[derive(Debug, Clone)]
struct Rolling {
    run: u64,
    group: GroupId,
    batch: u32,
    rest: VecDeque<SlotId>,
    current: Vec<SlotId>,
}

/// The scheduler's state.
#[derive(Debug, Clone, Default)]
pub struct Scheduler {
    pub(crate) per_slot: BTreeMap<SlotId, SlotOps>,
    runs: BTreeMap<u64, Run>,
    rolling: Vec<Rolling>,
    next_run: u64,
}

pub(crate) fn send(to: Option<&ReplyTo>, reply: Reply, cx: &mut Cx<'_>) {
    if let Some(to) = to {
        cx.fx.push(Effect::Reply {
            to: to.clone(),
            reply,
        });
    }
}

pub(crate) fn done(to: Option<&ReplyTo>, ok: bool, message: impl Into<String>, cx: &mut Cx<'_>) {
    send(
        to,
        Reply::Done {
            ok,
            message: message.into(),
        },
        cx,
    );
}

impl Core {
    /// Handles one control queue item (spec §8).
    pub(crate) fn on_command(&mut self, req: Request, cx: &mut Cx<'_>) {
        let to = req.reply_to();
        let to = to.as_ref();
        // C-1c: every command is logged with its source.
        cx.fx.push(Effect::Log(LogRecord {
            level: LogLevel::Info,
            message: format!("command from {}: {}", req.source, req.text),
            slot: None,
            audit: true,
        }));
        let refuse = |why: String, cx: &mut Cx<'_>| {
            cx.fx.push(Effect::Log(LogRecord {
                level: LogLevel::Warning,
                message: format!("command rejected: {why}"),
                slot: None,
                audit: true,
            }));
            done(to, false, why, cx);
        };
        let command = match req.command {
            Ok(c) => c,
            Err(r) => return refuse(r.0, cx),
        };
        if let Source::Group(g) = &req.source {
            // I-6: a group's own queue accepts only what it allows.
            let allowed = self
                .group_by_name(g)
                .and_then(|g| self.group_rt(g))
                .and_then(GroupRt::def)
                .and_then(|g| g.control.as_ref())
                .is_some_and(|c| c.allow.iter().any(|a| a == command.verb()));
            if !allowed {
                return refuse(format!("group `{g}` may not send `{}`", command.verb()), cx);
            }
            // I-7: held for an operator's `approve` or `deny`.
            if let Command::Approve(id) | Command::Deny(id) = &command {
                if let Some(why) = self.own_decision(&req.source, *id) {
                    return refuse(why, cx);
                }
            }
            if self.needs_approval(g, &command) {
                let g = g.clone();
                return self.hold(&g, req.source, command, &req.text, to, cx);
            }
        }
        self.execute(command, &req.source, to, cx);
    }

    /// Carries out a command that may run: it passed the checks of
    /// [`Core::on_command`], or was approved (I-7).
    pub(crate) fn execute(
        &mut self,
        command: Command,
        source: &Source,
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) {
        let refuse = |why: String, cx: &mut Cx<'_>| {
            cx.audit(LogLevel::Warning, format!("command rejected: {why}"));
            done(to, false, why, cx);
        };
        match command {
            Command::Shutdown => {
                send(to, Reply::Accepted, cx);
                done(to, true, "shutting down", cx);
                self.request_shutdown(0, format!("shutdown requested by {source}"), cx);
            }
            Command::Abort(reason) => {
                send(to, Reply::Accepted, cx);
                done(to, true, "aborting", cx);
                let reason = reason.map(|r| format!(": {r}")).unwrap_or_default();
                self.request_shutdown(2, format!("abort requested by {source}{reason}"), cx);
            }
            // Looking is allowed in every state.
            Command::Status => self.request_document(DocKind::Status, to, cx),
            Command::Describe { history } => {
                self.request_document(DocKind::Describe { history }, to, cx);
            }
            Command::LogLevel { level, group } => {
                if let Some(g) = group.as_deref().filter(|g| self.group_by_name(g).is_none()) {
                    return refuse(format!("no group `{g}`"), cx);
                }
                let what = group
                    .as_ref()
                    .map_or_else(|| "pinout".to_owned(), |g| format!("group `{g}`"));
                cx.fx.push(Effect::SetLogLevel { level, group });
                send(to, Reply::Accepted, cx);
                done(
                    to,
                    true,
                    format!(
                        "log level of {what} is now {}",
                        format!("{level:?}").to_lowercase()
                    ),
                    cx,
                );
            }
            _ if self.state != AppState::Running => {
                let why = if matches!(
                    self.state,
                    AppState::Init | AppState::StartHooks | AppState::Creating | AppState::Starting
                ) {
                    "the application is still starting"
                } else {
                    "the application is shutting down"
                };
                refuse(format!("`{}` rejected: {why}", command.verb()), cx);
            }
            Command::Stop(sel) => self.slot_command(Verb::Stop, &sel, to, cx),
            Command::Start(sel) => self.slot_command(Verb::Start, &sel, to, cx),
            Command::Restart(sel) => self.slot_command(Verb::Restart, &sel, to, cx),
            Command::StartNew {
                group,
                count,
                overrides,
            } => {
                if let Err(why) = self.start_new(&group, count, &overrides, to, cx) {
                    refuse(why, cx);
                }
            }
            Command::Scale { group, n } => {
                if let Err(why) = self.scale(&group, n, to, cx) {
                    refuse(why, cx);
                }
            }
            Command::Reload(group) => {
                let origin = source.to_string();
                self.request_reload(group, OverlayChange::Keep, to, &origin, cx);
            }
            Command::ReloadOverlay(path) => {
                let origin = source.to_string();
                let change = path.map_or(OverlayChange::Remove, OverlayChange::Apply);
                self.request_reload(None, change, to, &origin, cx);
            }
            Command::Snapshot { object, path } => {
                if let Err(why) = self.request_snapshot(&object, path, to, cx) {
                    refuse(why, cx);
                }
            }
            Command::Set { selector, pairs } => {
                if let Err(why) = self.set_command(&selector, &pairs, to, cx) {
                    refuse(why, cx);
                }
            }
            Command::Tap { object, unordered } => {
                if let Err(why) = self.tap_command(&object, unordered, to, cx) {
                    refuse(why, cx);
                }
            }
            Command::Untap { object, unordered } => {
                if let Err(why) = self.untap_command(&object, unordered, to, cx) {
                    refuse(why, cx);
                }
            }
            Command::TapOutput(selector) => {
                // The selector as text, for the status document.
                let text = super::parse::render(&Command::TapOutput(selector.clone()));
                let text = text
                    .strip_prefix("tap-output ")
                    .map_or(text.clone(), str::to_owned);
                if let Err(why) = self.tap_output_command(&selector, text, to, cx) {
                    refuse(why, cx);
                }
            }
            Command::UntapOutput(id) => {
                if let Err(why) = self.untap_output_command(id, to, cx) {
                    refuse(why, cx);
                }
            }
            Command::Approve(id) | Command::Deny(id) => {
                let approve = matches!(command, Command::Approve(_));
                if let Err(why) = self.decide(id, approve, source, to, cx) {
                    refuse(why, cx);
                }
            }
        }
    }

    fn new_run(&mut self, verb: &'static str, to: Option<&ReplyTo>, cx: &mut Cx<'_>) -> u64 {
        self.sched.next_run = self.sched.next_run.saturating_add(1);
        let id = self.sched.next_run;
        self.sched.runs.insert(
            id,
            Run {
                reply: to.cloned(),
                verb,
                remaining: 0,
                rolling: 0,
                done: 0,
                failed: 0,
                merged: 0,
            },
        );
        send(to, Reply::Accepted, cx);
        id
    }

    fn slot_command(&mut self, verb: Verb, sel: &Selector, to: Option<&ReplyTo>, cx: &mut Cx<'_>) {
        let ids = match self.select(sel) {
            Ok(ids) => ids,
            Err(why) => {
                // C-1b: logged and ignored, with a reply of ok: false.
                cx.log(LogLevel::Warning, format!("command ignored: {why}"), None);
                return done(to, false, why, cx);
            }
        };
        self.ghost.cmds = self
            .ghost
            .cmds
            .saturating_add(u64::try_from(ids.len()).unwrap_or(u64::MAX));
        let run = self.new_run(verb.as_str(), to, cx);
        let whole_group = matches!(
            sel,
            Selector::All
                | Selector::Group {
                    qualifier: None,
                    ..
                }
        );
        if verb == Verb::Restart && whole_group {
            // P-9a: a whole group restarts in batches.
            let mut by_group: IndexMap<GroupId, Vec<SlotId>> = IndexMap::new();
            for id in ids {
                if let Some(s) = self.slots.get(&id) {
                    by_group.entry(s.group).or_default().push(id);
                }
            }
            for (group, ids) in by_group {
                let batch = self.group_rt(group).and_then(|g| g.plan.batch);
                match batch {
                    Some(b) if usize::try_from(b).is_ok_and(|b| b < ids.len()) => {
                        if let Some(r) = self.sched.runs.get_mut(&run) {
                            r.rolling = r.rolling.saturating_add(1);
                        }
                        self.sched.rolling.push(Rolling {
                            run,
                            group,
                            batch: b.max(1),
                            rest: ids.into(),
                            current: Vec::new(),
                        });
                    }
                    _ => {
                        for id in ids {
                            self.push_op(id, verb, run, cx);
                        }
                    }
                }
            }
        } else {
            for id in ids {
                self.push_op(id, verb, run, cx);
            }
        }
        self.run_progress(run, cx);
    }

    /// A restart the core asks for itself (liveness, MP-8): as if by
    /// `restart`, with nobody to answer.
    pub(crate) fn restart_by_core(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let run = self.new_run("restart", None, cx);
        self.push_op(id, Verb::Restart, run, cx);
        self.run_progress(run, cx);
    }

    /// The model's `command`: queue an operation, unless it merges with
    /// the current or the last pending one (C-3b).
    fn push_op(&mut self, id: SlotId, verb: Verb, run: u64, cx: &mut Cx<'_>) -> bool {
        let ops = self.sched.per_slot.entry(id).or_default();
        let dup = ops.cur.is_some_and(|c| c.verb == verb)
            || ops.pending.back().is_some_and(|l| l.verb == verb);
        if dup {
            if let Some(r) = self.sched.runs.get_mut(&run) {
                r.merged = r.merged.saturating_add(1);
            }
            let label = self.label(id);
            cx.log(
                LogLevel::Info,
                format!("`{}` merged with a request in progress", verb.as_str()),
                label,
            );
            return false;
        }
        ops.pending.push_back(Op { verb, run });
        if let Some(r) = self.sched.runs.get_mut(&run) {
            r.remaining = r.remaining.saturating_add(1);
        }
        self.dirty.push(id);
        true
    }

    pub(crate) fn can_dispatch(&self, id: SlotId) -> bool {
        self.state == AppState::Running
            && self.slots.contains_key(&id)
            && self
                .sched
                .per_slot
                .get(&id)
                .is_some_and(|o| o.cur.is_none() && !o.pending.is_empty())
    }

    /// The model's `dispatch`.
    pub(crate) fn dispatch(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some(op) = self
            .sched
            .per_slot
            .get_mut(&id)
            .and_then(|o| o.pending.pop_front())
        else {
            return;
        };
        let removing = self
            .slots
            .get(&id)
            .is_some_and(|s| s.intent == Intent::Removing);
        if removing && op.verb != Verb::Remove {
            // As in `spec/reload.qnt`: the slot goes, whatever is asked of
            // it meanwhile.
            let label = self.label(id);
            cx.log(
                LogLevel::Warning,
                format!(
                    "`{}` ignored: the instance is being removed",
                    op.verb.as_str()
                ),
                label,
            );
            self.dirty.push(id);
            return self.op_finished(op, false, cx);
        }
        if let Some(s) = self.slots.get_mut(&id) {
            s.intent = match op.verb {
                Verb::Stop => Intent::StoppedByCommand,
                Verb::Remove => Intent::Removing,
                Verb::Start | Verb::Restart => Intent::Run,
            };
        }
        self.review_needed = true;
        self.do_op(id, op, cx);
    }

    fn set_cur(&mut self, id: SlotId, op: Op) {
        self.sched.per_slot.entry(id).or_default().cur = Some(op);
        self.dirty.push(id);
    }

    /// The model's `doOp` (§8.5, §8.6).
    fn do_op(&mut self, id: SlotId, op: Op, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        let state = s.state;
        let live = state == SlotState::Ready || state.is_start_path();
        match op.verb {
            Verb::Stop | Verb::Remove => {
                let after = if op.verb == Verb::Stop {
                    After::Stopped
                } else {
                    After::Delete
                };
                if live {
                    s.after = after;
                    s.restart_seq = false;
                    self.set_cur(id, op);
                    self.set_state(id, SlotState::Stopping, cx);
                    self.drive_stop(id, cx);
                } else if state == SlotState::Stopping {
                    s.after = after;
                    self.set_cur(id, op);
                } else if state == SlotState::Detached {
                    s.after = after;
                    self.op_finished(op, false, cx);
                } else if matches!(state, SlotState::Backoff { .. })
                    && cfg!(mutant = "stop_keeps_backoff")
                {
                    self.op_finished(op, true, cx);
                } else {
                    // Backoff cancelled; or already down.
                    s.backoff_epoch = 0;
                    self.op_finished(op, true, cx);
                    if op.verb == Verb::Stop {
                        self.set_state(id, SlotState::Stopped, cx);
                    } else {
                        self.delete_slot(id, cx);
                    }
                }
            }
            Verb::Start => {
                if state.is_down() {
                    self.set_cur(id, op);
                    self.launch(id, cx);
                } else {
                    // Already running or restarting.
                    self.op_finished(op, true, cx);
                }
            }
            Verb::Restart => {
                // Bypasses backoff and clears the failed state (S-4b).
                s.history.clear();
                let stopping = matches!(state, SlotState::Stopping | SlotState::Detached);
                if live || stopping {
                    s.after = After::Launch;
                }
                if live {
                    s.restart_seq = true;
                }
                self.set_cur(id, op);
                if live {
                    self.set_state(id, SlotState::Stopping, cx);
                    self.drive_stop(id, cx);
                } else if !stopping {
                    self.launch(id, cx);
                }
            }
        }
    }

    pub(crate) fn can_op_done(&self, id: SlotId) -> bool {
        let Some(op) = self.sched.per_slot.get(&id).and_then(|o| o.cur) else {
            return false;
        };
        let Some(s) = self.slots.get(&id) else {
            return true;
        };
        match op.verb {
            Verb::Stop | Verb::Remove => {
                matches!(s.state, SlotState::Stopped | SlotState::Detached)
            }
            Verb::Start | Verb::Restart => matches!(
                s.state,
                SlotState::Ready
                    | SlotState::Backoff { .. }
                    | SlotState::Failed
                    | SlotState::Exited
                    | SlotState::Detached
            ),
        }
    }

    /// The model's `opDone`.
    pub(crate) fn op_done(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some(op) = self.sched.per_slot.get_mut(&id).and_then(|o| o.cur.take()) else {
            return;
        };
        self.dirty.push(id);
        let ok = self.slots.get(&id).is_none_or(|s| match op.verb {
            Verb::Stop | Verb::Remove => s.state == SlotState::Stopped,
            Verb::Start | Verb::Restart => {
                matches!(s.state, SlotState::Ready | SlotState::Exited)
            }
        });
        self.op_finished(op, ok, cx);
    }

    fn op_finished(&mut self, op: Op, ok: bool, cx: &mut Cx<'_>) {
        if let Some(r) = self.sched.runs.get_mut(&op.run) {
            r.remaining = r.remaining.saturating_sub(1);
            if ok {
                r.done = r.done.saturating_add(1);
            } else {
                r.failed = r.failed.saturating_add(1);
            }
        }
        self.run_progress(op.run, cx);
    }

    /// Sends the `done` reply once nothing of the command is left.
    fn run_progress(&mut self, run: u64, cx: &mut Cx<'_>) {
        let finished = self
            .sched
            .runs
            .get(&run)
            .is_some_and(|r| r.remaining == 0 && r.rolling == 0);
        if !finished {
            return;
        }
        let Some(r) = self.sched.runs.remove(&run) else {
            return;
        };
        let mut message = format!("{}: {} done", r.verb, r.done);
        if r.failed > 0 {
            message.push_str(&format!(", {} failed", r.failed));
        }
        if r.merged > 0 {
            message.push_str(&format!(", {} merged with a request in progress", r.merged));
        }
        done(r.reply.as_ref(), r.failed == 0, message, cx);
    }

    /// C-3c: pending operations are dropped and logged; current ones are
    /// abandoned (a running stop simply continues as part of shutdown).
    pub(crate) fn shutdown_scheduler(&mut self, cx: &mut Cx<'_>) {
        let per_slot = std::mem::take(&mut self.sched.per_slot);
        for (id, ops) in per_slot {
            for op in ops.pending {
                let label = self.label(id);
                cx.log(
                    LogLevel::Warning,
                    format!("`{}` dropped: shutdown", op.verb.as_str()),
                    label,
                );
            }
        }
        self.sched.rolling.clear();
        for (_, r) in std::mem::take(&mut self.sched.runs) {
            done(
                r.reply.as_ref(),
                false,
                format!("{}: dropped: shutdown", r.verb),
                cx,
            );
        }
    }

    /// A slot is gone: its operations end with it.
    pub(crate) fn slot_deleted(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some(ops) = self.sched.per_slot.remove(&id) else {
            return;
        };
        if let Some(op) = ops.cur {
            self.op_finished(op, op.verb == Verb::Remove, cx);
        }
        for op in ops.pending {
            self.op_finished(op, false, cx);
        }
    }

    /// Moves group restarts on: when every slot of a batch is ready or
    /// has failed, the next batch begins (P-9a).
    /// True while a `restart` of the group in batches is under way.
    pub(crate) fn command_rolling(&self, group: GroupId) -> bool {
        self.sched.rolling.iter().any(|r| r.group == group)
    }

    pub(crate) fn advance_rolling(&mut self, cx: &mut Cx<'_>) -> bool {
        if self.state != AppState::Running || self.sched.rolling.is_empty() {
            return false;
        }
        let mut progressed = false;
        let mut i = 0usize;
        while let Some(r) = self.sched.rolling.get(i) {
            let run = r.run;
            let settled = r.current.iter().all(|id| {
                let quiet = self.sched.per_slot.get(id).is_none_or(|o| {
                    o.cur.is_none_or(|c| c.run != run) && o.pending.iter().all(|p| p.run != run)
                });
                quiet
                    && self.slots.get(id).is_none_or(|s| {
                        matches!(
                            s.state,
                            SlotState::Ready
                                | SlotState::Failed
                                | SlotState::Exited
                                | SlotState::Stopped
                                | SlotState::Detached
                        )
                    })
            });
            if !settled {
                i = i.saturating_add(1);
                continue;
            }
            progressed = true;
            let group = r.group;
            let mut batch = r.batch;
            // C-7h: a batch never takes a `min_ready` group below its
            // threshold.
            if let Some(g) = self.group_rt(group) {
                if let CriticalPlan::MinReady(n) = g.plan.critical {
                    batch = batch.min(g.ready.saturating_sub(n).max(1));
                }
            }
            let Some(r) = self.sched.rolling.get_mut(i) else {
                break;
            };
            let finished: Vec<SlotId> = std::mem::take(&mut r.current);
            let mut next = Vec::new();
            let mut gone = 0u32;
            while u32::try_from(next.len()).is_ok_and(|n| n < batch) {
                let Some(id) = r.rest.pop_front() else { break };
                // Scaled away since the command came, or on its way out:
                // there is nothing to restart, and nothing to wait for.
                if self
                    .slots
                    .get(&id)
                    .is_none_or(|s| s.intent == Intent::Removing)
                {
                    gone = gone.saturating_add(1);
                    continue;
                }
                next.push(id);
            }
            r.current.clone_from(&next);
            let over = next.is_empty();
            if let Some(r) = self.sched.runs.get_mut(&run) {
                r.failed = r.failed.saturating_add(gone);
            }
            for id in finished {
                if let Some(s) = self.slots.get_mut(&id) {
                    s.rolling = false;
                }
            }
            for id in next {
                if self.push_op(id, Verb::Restart, run, cx) {
                    if let Some(s) = self.slots.get_mut(&id) {
                        s.rolling = true;
                    }
                }
            }
            if over {
                self.sched.rolling.remove(i);
                if let Some(r) = self.sched.runs.get_mut(&run) {
                    r.rolling = r.rolling.saturating_sub(1);
                }
                self.run_progress(run, cx);
            } else {
                i = i.saturating_add(1);
            }
            self.review_needed = true;
        }
        progressed
    }

    fn active_count(&self, group: GroupId) -> usize {
        self.group_rt(group).map_or(0, |g| {
            g.slots
                .iter()
                .filter_map(|id| self.slots.get(id))
                .filter(|s| s.intent != Intent::Removing)
                .count()
        })
    }

    fn check_limit(&self, group: GroupId, wanted: usize) -> Result<(), String> {
        let Some(g) = self.group_rt(group) else {
            return Ok(());
        };
        match g.plan.max_instances {
            Some(max) if usize::try_from(max).is_ok_and(|m| wanted > m) => Err(format!(
                "`{}` would have {wanted} instances; max_instances is {max}, current count is {}",
                g.name,
                self.active_count(group)
            )),
            _ => Ok(()),
        }
    }

    /// `scale <group> <n>` (S-9): new slots get the next indices and are
    /// started; the highest-numbered slots are stopped and deleted.
    fn scale(
        &mut self,
        group: &str,
        n: u32,
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) -> Result<(), String> {
        let gid = self
            .group_by_name(group)
            .ok_or_else(|| format!("no group `{group}`"))?;
        self.ghost.cmds = self.ghost.cmds.saturating_add(1);
        let wanted = usize::try_from(n).unwrap_or(usize::MAX);
        let current = self.active_count(gid);
        if wanted > current {
            self.check_limit(gid, wanted)?;
        }
        let run = self.new_run("scale", to, cx);
        if wanted > current {
            for _ in current..wanted {
                if let Some(id) = self.create_slot(gid) {
                    self.push_op(id, Verb::Start, run, cx);
                }
            }
        } else {
            let mut live: Vec<(u32, SlotId)> = self
                .group_rt(gid)
                .map(|g| g.slots.clone())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|id| self.slots.get(&id))
                .filter(|s| s.intent != Intent::Removing)
                .map(|s| (s.index, s.id))
                .collect();
            live.sort_unstable();
            for (_, id) in live.into_iter().skip(wanted) {
                self.push_op(id, Verb::Remove, run, cx);
            }
        }
        self.run_progress(run, cx);
        Ok(())
    }

    /// `start <group> <count> [name=value…]` (C-2d, P-16): new slots with
    /// overrides in their own scope.
    fn start_new(
        &mut self,
        group: &str,
        count: u32,
        overrides: &[(String, String)],
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) -> Result<(), String> {
        let gid = self
            .group_by_name(group)
            .ok_or_else(|| format!("no group `{group}`"))?;
        self.ghost.cmds = self.ghost.cmds.saturating_add(1);
        let wanted = self
            .active_count(gid)
            .saturating_add(usize::try_from(count).unwrap_or(usize::MAX));
        self.check_limit(gid, wanted)?;
        // P-16a: overrides can't redefine built-ins or object names.
        let mut values: IndexMap<String, Tagged> = IndexMap::new();
        for (name, value) in overrides {
            let root = name.split('.').next().unwrap_or_default();
            if root == crate::vars::builtins::ROOT {
                return Err(format!("`{name}` is a built-in and can't be overridden"));
            }
            if self.app.object_by_name(root).is_some() {
                return Err(format!(
                    "`{name}` is a shared object and can't be overridden"
                ));
            }
            values.insert(name.clone(), Tagged::plain(Value::Str(value.clone())));
        }
        let mut created = Vec::new();
        let mut problem = None;
        let inline = self.is_inline(gid);
        for _ in 0..count {
            let Some(id) = self.create_slot(gid) else {
                break;
            };
            created.push(id);
            let Some(s) = self.slots.get_mut(&id) else {
                continue;
            };
            s.overrides.clone_from(&values);
            if !inline {
                continue;
            }
            // Templates are re-checked with the overrides in place before
            // anything is launched.
            let index = s.index;
            let scope = self
                .group_rt_mut(gid)
                .and_then(|g| g.scopes.add_instance(g.gid, index, values.clone()));
            if let Some(s) = self.slots.get_mut(&id) {
                s.scope = scope;
            }
            let Some(scope) = scope else { continue };
            match self.eval_slot(gid, scope, EvalKind::Launch, cx.host) {
                Some(EvalResult::Launch(Ok(plan))) => {
                    if let Some(s) = self.slots.get_mut(&id) {
                        s.plan = Some(plan);
                    }
                }
                Some(EvalResult::Launch(Err(m))) => {
                    problem = Some(m);
                    break;
                }
                Some(EvalResult::Late(_)) | None => {}
            }
        }
        if let Some(m) = problem {
            for id in created {
                self.delete_slot(id, cx);
            }
            return Err(format!("nothing started: {m}"));
        }
        let run = self.new_run("start", to, cx);
        for id in created {
            self.push_op(id, Verb::Start, run, cx);
        }
        self.run_progress(run, cx);
        Ok(())
    }
}
