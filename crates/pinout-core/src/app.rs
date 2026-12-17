//! The supervisor core (DESIGN §6.3): the application state machine of
//! spec §6, its stages, and the slot transitions of spec §7.
//!
//! The core is shaped like `spec/lifecycle.qnt`. An [`Event`] is one
//! action of the outside world (the OS, a check, the operator, a timer).
//! After it, the core runs its own enabled actions (a stage becoming
//! ready, a stage being stopped, a command being dispatched or completed)
//! until none is left. Each of those is one action of the model, and the
//! functions that implement them carry the model's names in their
//! comments.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use crate::control::sched::Scheduler;
use crate::event::{
    ActionsOutcome, AppDisplay, CheckOutcome, Effect, Epoch, Event, ExitStatus, Gen, HookPoint,
    JobOutcome, LaunchFailure, LogRecord, ManifestChange, Notification, ObjectFailure, ObjectSet,
    Sig, SlotId, SlotLabel, SlotRef, Time, TimerKey,
};
use crate::host::Host;
use crate::model::{App, GroupId, InstanceEval, LogLevel};
use crate::objects::{control_queue_name, group_control_queue_name};
use crate::plan::{
    AppPlan, Collector, CriticalPlan, GroupPlan, HookPlan, JobPlan, ObjectPlan, StepPlan,
    StepPlanAction, WatchAction, WatchPlan, app_plan, group_plan, object_plans, pin_scope,
};
use crate::slot::eval::{EvalDone, EvalJob, EvalKind, EvalResult, evaluate};
use crate::slot::restart::{
    AppPhase, ExitDecision, ExitFrom, ExitInput, FailureDecision, count_failure, decide_exit,
};
use crate::slot::{After, Intent, Slot, SlotState, SlotView, Task};
use crate::vars::draws::Draws;
use crate::vars::eval::{Evaluator, FieldError, Mode};
use crate::vars::scope::Scopes;

/// Time a process gets to die after SIGKILL before it counts as
/// unkillable (spec §7.5).
pub const KILL_WAIT: Duration = Duration::from_secs(5);

/// The application state (spec §6.1). `Degraded` is `Running` with
/// [`Core::is_degraded`] set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppState {
    /// Before [`Event::Start`].
    Init,
    /// The at_start hooks are running.
    StartHooks,
    /// Objects are being created.
    Creating,
    /// Stages are being started, in order.
    Starting,
    /// Every stage is up.
    Running,
    /// Stages are being stopped, in reverse order.
    Stopping,
    /// The at_exit hooks are running.
    ExitHooks,
    /// Objects are being destroyed.
    Destroying,
    /// [`Effect::Exit`] has been emitted.
    Exited,
}

/// One of the core's own actions, by its name in `spec/lifecycle.qnt`.
/// [`Core::handle`] runs them itself; the conformance tests run them one
/// at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Internal {
    /// `stageReady`
    StageReady,
    /// `stopStage`
    StopStage,
    /// `stageStopped`
    StageStopped,
    /// `dispatch(s)`
    Dispatch(SlotId),
    /// `opDone(s)`
    OpDone(SlotId),
}

/// Ghost state: written by the core, read only by the invariants
/// (`spec/lifecycle.qnt` has the same three flags).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Ghost {
    pub(crate) launch_against_intent: bool,
    pub(crate) launch_while_stopping: bool,
    pub(crate) unexpected_exit: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct StageRt {
    /// `None` for the pseudo-stage of tool groups.
    pub(crate) name: Option<String>,
    pub(crate) slots: Vec<SlotId>,
    pub(crate) ready: u32,
    pub(crate) stopped: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct GroupRt {
    pub(crate) plan: GroupPlan,
    pub(crate) name: String,
    pub(crate) stage: usize,
    pub(crate) tool: bool,
    pub(crate) slots: Vec<SlotId>,
    pub(crate) next_index: u32,
    pub(crate) ready: u32,
    pub(crate) failed: u32,
}

#[derive(Debug, Clone)]
struct JobRt {
    plan: Arc<JobPlan>,
    running: bool,
    epoch: u64,
    due: Time,
}

/// A live process the core has been told about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Proc {
    pub(crate) pid: u32,
    pub(crate) launch: u64,
}

/// What one call works with: the time, the host, and the effects so far.
pub(crate) struct Cx<'a> {
    pub(crate) now: Time,
    pub(crate) host: &'a dyn Host,
    pub(crate) fx: Vec<Effect>,
}

impl Cx<'_> {
    pub(crate) fn log(&mut self, level: LogLevel, message: String, slot: Option<SlotLabel>) {
        self.fx.push(Effect::Log(LogRecord {
            level,
            message,
            slot,
            audit: false,
        }));
    }
}

/// The supervisor: all of pinout's decisions, and no I/O.
#[derive(Debug)]
pub struct Core {
    pub(crate) app: Arc<App>,
    pub(crate) app_plan: AppPlan,
    objects: Arc<ObjectSet>,
    pub(crate) scopes: Scopes,
    pub(crate) draws: Draws,
    pub(crate) state: AppState,
    pub(crate) degraded: bool,
    pub(crate) exit_code: u8,
    /// Stage being started or stopped (index into `stages`).
    pub(crate) stage: usize,
    pub(crate) nstages: usize,
    pub(crate) objects_exist: bool,
    pub(crate) escalated: bool,
    early_stop: bool,
    pub(crate) stages: Vec<StageRt>,
    pub(crate) groups: Vec<GroupRt>,
    pub(crate) slots: BTreeMap<SlotId, Slot>,
    next_slot: u32,
    next_gen: u64,
    next_epoch: u64,
    pub(crate) procs: BTreeMap<(SlotId, Gen), Proc>,
    pub(crate) sched: Scheduler,
    parallel: u32,
    inflight: u32,
    waitq: VecDeque<SlotId>,
    pump_needed: bool,
    pub(crate) review_needed: bool,
    stage_stop_epoch: u64,
    stage_kill_epoch: u64,
    escalate_epoch: u64,
    jobs: Vec<JobRt>,
    watches: Arc<[WatchPlan]>,
    at_start: Arc<[HookPlan]>,
    at_ready: Arc<[HookPlan]>,
    at_exit: Arc<[HookPlan]>,
    pub(crate) ghost: Ghost,
    pub(crate) dirty: Vec<SlotId>,
}

fn default_steps() -> Arc<[StepPlan]> {
    Arc::from(vec![
        StepPlan {
            action: StepPlanAction::Terminate,
            wait: Duration::ZERO,
        },
        StepPlan {
            action: StepPlanAction::Kill,
            wait: Duration::from_secs(10),
        },
    ])
}

impl Core {
    /// Builds the core for a validated application: evaluates the global,
    /// stage and group scopes for real (shell variables run through
    /// `host`, which is fine here: nothing else is running yet, spec
    /// §6.2 step 2), and renders the application, object and group plans.
    ///
    /// Nothing is started; send [`Event::Start`] to begin.
    pub fn new(app: Arc<App>, host: &dyn Host) -> Result<Self, Vec<FieldError>> {
        let mut scopes = Scopes::new(&app);
        let draws = Draws::new();
        let (app_p, objects, group_plans) = {
            let mut ev = Evaluator::new(&app, &mut scopes, &draws, host, Mode::Real);
            let mut c = Collector::new(&mut ev);
            let global = c.ev.scopes().global();
            pin_scope(&mut c, global);
            for s in &app.stages {
                if let Some(id) = c.ev.scopes().stage(s.id) {
                    pin_scope(&mut c, id);
                }
            }
            let app_p = app_plan(&mut c);
            let objects = object_plans(&mut c);
            // Startup order, tool groups last, as in validation, so
            // counters are drawn in the same order.
            let mut order: Vec<GroupId> = app
                .stages
                .iter()
                .flat_map(|s| s.groups.iter().copied())
                .collect();
            order.extend(
                app.groups
                    .iter()
                    .filter(|g| g.stage.is_none())
                    .map(|g| g.id),
            );
            let mut plans: BTreeMap<GroupId, GroupPlan> = BTreeMap::new();
            for gid in order {
                if let Some(id) = c.ev.scopes().group(gid) {
                    pin_scope(&mut c, id);
                }
                if let Some(p) = group_plan(&mut c, gid) {
                    plans.insert(gid, p);
                }
            }
            c.finish((app_p, objects, plans))?
        };
        Ok(Self::assemble(
            app,
            scopes,
            draws,
            app_p,
            objects,
            group_plans,
            host,
        ))
    }

    fn assemble(
        app: Arc<App>,
        scopes: Scopes,
        draws: Draws,
        app_p: AppPlan,
        objects: Vec<ObjectPlan>,
        mut group_plans: BTreeMap<GroupId, GroupPlan>,
        host: &dyn Host,
    ) -> Self {
        let nstages = app.stages.len();
        let mut stages: Vec<StageRt> = app
            .stages
            .iter()
            .map(|s| StageRt {
                name: Some(s.name.clone()),
                ..StageRt::default()
            })
            .collect();
        stages.push(StageRt::default());
        let groups: Vec<GroupRt> = app
            .groups
            .iter()
            .map(|g| {
                let plan = group_plans.remove(&g.id).unwrap_or(GroupPlan {
                    group: g.id,
                    instances: 0,
                    instances_known: true,
                    max_instances: None,
                    critical: CriticalPlan::No,
                    batch: None,
                    restart: g.restart,
                    supervise: crate::plan::SupervisePlan {
                        backoff_initial: Duration::from_secs(1),
                        backoff_max: Duration::from_secs(60),
                        backoff_reset: Duration::from_secs(300),
                        give_up_after: 5,
                        give_up_window: Duration::from_secs(300),
                        grace_min: KILL_WAIT,
                    },
                    liveness: None,
                });
                GroupRt {
                    plan,
                    name: g.name.clone(),
                    stage: g
                        .stage
                        .and_then(|s| usize::try_from(s.0).ok())
                        .filter(|s| *s < nstages)
                        .unwrap_or(nstages),
                    tool: g.stage.is_none(),
                    slots: Vec::new(),
                    next_index: 0,
                    ready: 0,
                    failed: 0,
                }
            })
            .collect();
        let pid = host.pid();
        let object_set = ObjectSet {
            control: control_queue_name(&app_p.id.text, pid),
            control_depth: app_p.control_depth,
            group_controls: app
                .groups
                .iter()
                .filter(|g| g.control.is_some())
                .map(|g| {
                    (
                        g.name.clone(),
                        group_control_queue_name(&app_p.id.text, pid, &g.name),
                    )
                })
                .collect(),
            objects,
        };
        let jobs = app_p
            .jobs
            .iter()
            .map(|j| JobRt {
                plan: Arc::new(j.clone()),
                running: false,
                epoch: 0,
                due: Time::ZERO,
            })
            .collect();
        Self {
            parallel: app_p.parallel.max(1),
            watches: Arc::from(app_p.watches.clone()),
            at_start: Arc::from(app_p.at_start.clone()),
            at_ready: Arc::from(app_p.at_ready.clone()),
            at_exit: Arc::from(app_p.at_exit.clone()),
            jobs,
            app,
            app_plan: app_p,
            objects: Arc::new(object_set),
            scopes,
            draws,
            state: AppState::Init,
            degraded: false,
            exit_code: 0,
            stage: 0,
            nstages,
            objects_exist: false,
            escalated: false,
            early_stop: false,
            stages,
            groups,
            slots: BTreeMap::new(),
            next_slot: 0,
            next_gen: 0,
            next_epoch: 0,
            procs: BTreeMap::new(),
            sched: Scheduler::default(),
            inflight: 0,
            waitq: VecDeque::new(),
            pump_needed: false,
            review_needed: false,
            stage_stop_epoch: 0,
            stage_kill_epoch: 0,
            escalate_epoch: 0,
            ghost: Ghost::default(),
            dirty: Vec::new(),
        }
    }

    // ------------------------------------------------------------ entry points

    /// Applies one event at time `now` and returns what the runtime must
    /// do. This is the only way the core's state changes.
    ///
    /// `host` gives the environment, host name and pid for rendering the
    /// launch plans of groups that need no shell command; it is not asked
    /// to run anything. Groups that do need one are rendered by the
    /// runtime through [`Effect::EvalInstance`].
    pub fn handle(&mut self, now: Time, event: Event, host: &dyn Host) -> Vec<Effect> {
        let mut cx = Cx {
            now,
            host,
            fx: Vec::new(),
        };
        self.on_event(event, &mut cx);
        self.post_step(&mut cx);
        self.settle(&mut cx);
        cx.fx
    }

    /// Applies one event without running the core's own actions after
    /// it. For conformance tests, which run those one model step at a
    /// time with [`Core::step_internal`].
    #[doc(hidden)]
    pub fn step_event(&mut self, now: Time, event: Event, host: &dyn Host) -> Vec<Effect> {
        let mut cx = Cx {
            now,
            host,
            fx: Vec::new(),
        };
        self.dirty.clear();
        self.on_event(event, &mut cx);
        self.post_step(&mut cx);
        cx.fx
    }

    /// Runs one of the core's own actions, if it is enabled.
    #[doc(hidden)]
    pub fn step_internal(
        &mut self,
        now: Time,
        action: Internal,
        host: &dyn Host,
    ) -> Option<Vec<Effect>> {
        if !self.internal_enabled(action) {
            return None;
        }
        let mut cx = Cx {
            now,
            host,
            fx: Vec::new(),
        };
        self.dirty.clear();
        self.run_internal(action, &mut cx);
        self.post_step(&mut cx);
        Some(cx.fx)
    }

    /// True if the model action is enabled.
    #[doc(hidden)]
    #[must_use]
    pub fn internal_enabled(&self, action: Internal) -> bool {
        match action {
            Internal::StageReady => self.can_stage_ready(),
            Internal::StopStage => self.can_stop_stage(),
            Internal::StageStopped => self.can_stage_stopped(),
            Internal::Dispatch(s) => self.can_dispatch(s),
            Internal::OpDone(s) => self.can_op_done(s),
        }
    }

    fn run_internal(&mut self, action: Internal, cx: &mut Cx<'_>) {
        match action {
            Internal::StageReady => self.stage_ready(cx),
            Internal::StopStage => self.stop_stage(cx),
            Internal::StageStopped => self.stage_stopped(cx),
            Internal::Dispatch(s) => self.dispatch(s, cx),
            Internal::OpDone(s) => self.op_done(s, cx),
        }
    }

    /// Runs the core's own actions until none is enabled.
    fn settle(&mut self, cx: &mut Cx<'_>) {
        // Every action moves a slot or a stage forward, so this ends by
        // itself. The bound only keeps a defect from hanging the
        // supervisor.
        let mut budget = self.slots.len().saturating_mul(64).saturating_add(4096);
        loop {
            let mut progressed = true;
            if self.can_stage_ready() {
                self.stage_ready(cx);
            } else if self.can_stop_stage() {
                self.stop_stage(cx);
            } else if self.can_stage_stopped() {
                self.stage_stopped(cx);
            } else {
                progressed = false;
                for id in std::mem::take(&mut self.dirty) {
                    if self.can_op_done(id) {
                        self.op_done(id, cx);
                        progressed = true;
                    }
                    while self.can_dispatch(id) {
                        self.dispatch(id, cx);
                        progressed = true;
                        if self.can_op_done(id) {
                            self.op_done(id, cx);
                        }
                    }
                }
                if self.advance_rolling(cx) {
                    progressed = true;
                }
            }
            self.post_step(cx);
            budget = budget.saturating_sub(1);
            if budget == 0 {
                cx.log(
                    LogLevel::Critical,
                    "internal error: the supervisor did not settle".to_owned(),
                    None,
                );
                break;
            }
            if !progressed && self.dirty.is_empty() && !self.review_needed {
                break;
            }
        }
    }

    /// Bookkeeping after every step: hand out places under the
    /// parallelism limit, then re-evaluate criticality, degradation and
    /// the finish condition.
    fn post_step(&mut self, cx: &mut Cx<'_>) {
        while self.pump_needed {
            self.pump_needed = false;
            self.pump(cx);
        }
        if self.review_needed {
            self.review_needed = false;
            self.review(cx);
            while self.pump_needed {
                self.pump_needed = false;
                self.pump(cx);
            }
        }
    }

    // --------------------------------------------------------------- accessors

    /// The application state.
    #[must_use]
    pub const fn state(&self) -> AppState {
        self.state
    }

    /// True while Running with a failed instance (S-5b).
    #[must_use]
    pub const fn is_degraded(&self) -> bool {
        self.degraded
    }

    /// The state as shown to the outside.
    #[must_use]
    pub const fn display(&self) -> AppDisplay {
        match self.state {
            AppState::Init | AppState::StartHooks | AppState::Creating | AppState::Starting => {
                AppDisplay::Starting
            }
            AppState::Running if self.degraded => AppDisplay::Degraded,
            AppState::Running => AppDisplay::Running,
            AppState::Stopping | AppState::ExitHooks | AppState::Destroying => AppDisplay::Stopping,
            AppState::Exited => AppDisplay::Exited,
        }
    }

    /// The exit code so far: the most severe reason seen (spec §15.1).
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.exit_code
    }

    /// The validated application.
    #[must_use]
    pub fn app(&self) -> &Arc<App> {
        &self.app
    }

    /// The application-level settings, rendered.
    #[must_use]
    pub const fn app_plan(&self) -> &AppPlan {
        &self.app_plan
    }

    /// The objects to create, in order.
    #[must_use]
    pub fn objects(&self) -> &Arc<ObjectSet> {
        &self.objects
    }

    /// A group's settings, rendered.
    #[must_use]
    pub fn group_plan(&self, group: GroupId) -> Option<&GroupPlan> {
        self.group_rt(group).map(|g| &g.plan)
    }

    /// Every slot, in creation order.
    #[must_use]
    pub fn slots(&self) -> Vec<SlotView> {
        self.slots.values().map(|s| self.view(s)).collect()
    }

    /// One slot by group name and index.
    #[must_use]
    pub fn slot_view(&self, group: &str, index: u32) -> Option<SlotView> {
        let g = self.groups.iter().find(|g| g.name == group)?;
        g.slots
            .iter()
            .filter_map(|id| self.slots.get(id))
            .find(|s| s.index == index)
            .map(|s| self.view(s))
    }

    fn view(&self, s: &Slot) -> SlotView {
        SlotView {
            slot: s.slot_ref(),
            group: self
                .group_rt(s.group)
                .map(|g| g.name.clone())
                .unwrap_or_default(),
            index: s.index,
            state: s.state,
            pid: s.pid,
            intent: s.intent,
            failures: s.history.len(),
            launches: s.launches,
            last_exit: s.last_exit,
        }
    }

    /// The live processes the core knows of: group, index, pid. These are
    /// the manifest's `proc` lines (spec §5.5).
    #[must_use]
    pub fn procs(&self) -> Vec<(String, u32, u32)> {
        self.procs
            .iter()
            .filter_map(|((id, _), p)| {
                let s = self.slots.get(id)?;
                let g = self.group_rt(s.group)?;
                Some((g.name.clone(), s.index, p.pid))
            })
            .collect()
    }

    /// The latest epoch set for a slot's backoff timer, for tests that
    /// fire it by hand.
    #[doc(hidden)]
    #[must_use]
    pub fn backoff_epoch(&self, slot: SlotId) -> Option<Epoch> {
        self.slots.get(&slot).map(|s| Epoch(s.backoff_epoch))
    }

    pub(crate) fn group_rt(&self, id: GroupId) -> Option<&GroupRt> {
        self.groups.get(usize::try_from(id.0).ok()?)
    }

    fn group_rt_mut(&mut self, id: GroupId) -> Option<&mut GroupRt> {
        self.groups.get_mut(usize::try_from(id.0).ok()?)
    }

    pub(crate) fn label(&self, id: SlotId) -> Option<SlotLabel> {
        let s = self.slots.get(&id)?;
        let g = self.group_rt(s.group)?;
        Some(SlotLabel {
            stage: self.stages.get(s.stage).and_then(|st| st.name.clone()),
            group: g.name.clone(),
            index: s.index,
            pid: s.pid,
        })
    }

    fn name_of(&self, id: SlotId) -> String {
        self.label(id).map_or_else(
            || format!("slot {}", id.0),
            |l| format!("{} #{}", l.group, l.index),
        )
    }

    pub(crate) const fn phase(&self) -> AppPhase {
        match self.state {
            AppState::Init | AppState::StartHooks | AppState::Creating | AppState::Starting => {
                AppPhase::Starting
            }
            AppState::Running => AppPhase::Running,
            AppState::Stopping | AppState::ExitHooks | AppState::Destroying | AppState::Exited => {
                AppPhase::Stopping
            }
        }
    }

    fn epoch(&mut self) -> u64 {
        self.next_epoch = self.next_epoch.saturating_add(1);
        self.next_epoch
    }

    fn notify(&self, cx: &mut Cx<'_>, name: &'static str, slot: Option<SlotId>, detail: String) {
        cx.fx.push(Effect::Notify(Notification {
            name,
            slot: slot.and_then(|s| self.label(s)),
            stage: None,
            detail,
        }));
    }

    fn notify_stage(&self, cx: &mut Cx<'_>, name: &'static str, stage: usize) {
        if let Some(n) = self.stages.get(stage).and_then(|s| s.name.clone()) {
            cx.fx.push(Effect::Notify(Notification {
                name,
                slot: None,
                stage: Some(n),
                detail: String::new(),
            }));
        }
    }

    fn app_state_changed(&self, cx: &mut Cx<'_>) {
        let d = self.display();
        cx.fx.push(Effect::AppState(d));
        self.notify(cx, "app-state", None, d.as_str().to_owned());
    }

    // ------------------------------------------------------------------ events

    fn on_event(&mut self, event: Event, cx: &mut Cx<'_>) {
        match event {
            Event::Start => self.on_start(cx),
            Event::HooksDone {
                point,
                required_failed,
            } => self.on_hooks_done(point, required_failed, cx),
            Event::ObjectsCreated(r) => self.on_objects_created(r, cx),
            Event::ObjectsDestroyed { failures } => self.on_objects_destroyed(failures, cx),
            Event::Command(req) => self.on_command(req, cx),
            Event::Signal(sig) => self.on_signal(sig, cx),
            Event::SlotEvaluated(r, done) => self.on_evaluated(r, *done, cx),
            Event::Spawned(r, pid) => self.on_spawned(r, pid, cx),
            Event::LaunchFailed(r, why) => self.on_launch_failed(r, &why, cx),
            Event::Readiness(r, outcome) => self.on_readiness(r, &outcome, cx),
            Event::OnReady(r, outcome) => self.on_on_ready(r, &outcome, cx),
            Event::Exited(r, status) => self.on_exited(r, status, cx),
            Event::StopDetached(r) => self.on_detached(r, cx),
            Event::OnStopDone(r) => self.on_stop_done(r, cx),
            Event::Timer(key, epoch) => self.on_timer(key, epoch, cx),
            Event::JobFinished { job, outcome } => self.on_job_finished(job, &outcome, cx),
            Event::WatchFired(i) => self.on_watch(i, cx),
            Event::TaskPanicked(name) => {
                self.request_shutdown(2, format!("internal error: task `{name}` panicked"), cx);
            }
        }
    }

    fn on_start(&mut self, cx: &mut Cx<'_>) {
        if self.state != AppState::Init {
            return;
        }
        cx.fx.push(Effect::AppState(AppDisplay::Starting));
        if self.at_start.is_empty() {
            self.create_objects(cx);
        } else {
            self.state = AppState::StartHooks;
            cx.fx.push(Effect::RunHooks {
                point: HookPoint::AtStart,
                hooks: Arc::clone(&self.at_start),
            });
        }
    }

    fn create_objects(&mut self, cx: &mut Cx<'_>) {
        self.state = AppState::Creating;
        cx.fx.push(Effect::CreateObjects(Arc::clone(&self.objects)));
    }

    fn exit_now(&mut self, code: u8, cx: &mut Cx<'_>) {
        self.exit_code = self.exit_code.max(code);
        self.state = AppState::Exited;
        cx.fx.push(Effect::AppState(AppDisplay::Exited));
        cx.fx.push(Effect::Exit(self.exit_code));
    }

    fn on_hooks_done(&mut self, point: HookPoint, required_failed: bool, cx: &mut Cx<'_>) {
        match (point, self.state) {
            (HookPoint::AtStart, AppState::StartHooks) => {
                if required_failed {
                    cx.log(
                        LogLevel::Critical,
                        "a required at_start hook failed: startup aborted".to_owned(),
                        None,
                    );
                    self.exit_now(2, cx);
                } else if self.early_stop {
                    self.exit_now(0, cx);
                } else {
                    self.create_objects(cx);
                }
            }
            (HookPoint::AtExit, AppState::ExitHooks) => self.destroy(cx),
            _ => {}
        }
    }

    /// The model's `createObjects`: objects exist, launch the first stage.
    fn on_objects_created(&mut self, r: Result<(), ObjectFailure>, cx: &mut Cx<'_>) {
        if self.state != AppState::Creating {
            return;
        }
        match r {
            Err(f) => {
                cx.log(
                    LogLevel::Critical,
                    format!("creating object `{}` failed: {}", f.name, f.message),
                    None,
                );
                self.exit_now(if f.exists { 3 } else { 2 }, cx);
            }
            Ok(()) => {
                self.objects_exist = true;
                if self.early_stop {
                    self.destroy(cx);
                    return;
                }
                self.state = AppState::Starting;
                for gi in 0..self.groups.len() {
                    let Some(g) = self.groups.get(gi) else {
                        continue;
                    };
                    let (gid, n) = (g.plan.group, g.plan.instances);
                    for _ in 0..n {
                        if let Some(id) = self.create_slot(gid) {
                            if let Some(s) = self.slots.get_mut(&id) {
                                s.initial = true;
                            }
                        }
                    }
                }
                self.stage = 0;
                self.launch_stage(0, cx);
            }
        }
    }

    fn on_objects_destroyed(&mut self, failures: u32, cx: &mut Cx<'_>) {
        if self.state != AppState::Destroying {
            return;
        }
        if failures > 0 {
            cx.log(
                LogLevel::Error,
                format!("{failures} object(s) could not be destroyed"),
                None,
            );
        }
        self.objects_exist = false;
        self.exit_now(0, cx);
    }

    fn on_signal(&mut self, sig: Sig, cx: &mut Cx<'_>) {
        match (sig, self.state) {
            (Sig::Hup, _) => cx.log(
                LogLevel::Info,
                "SIGHUP ignored: reload is not supported yet".to_owned(),
                None,
            ),
            (_, AppState::Stopping | AppState::ExitHooks) => self.escalate(cx),
            (_, AppState::Destroying | AppState::Exited) => {}
            (_, AppState::Running) => {
                self.request_shutdown(0, "signal received: shutting down".to_owned(), cx);
            }
            (
                _,
                AppState::Init | AppState::StartHooks | AppState::Creating | AppState::Starting,
            ) => {
                self.request_shutdown(2, "signal received during startup: aborting".to_owned(), cx);
            }
        }
    }

    /// Asks for an orderly shutdown from any state.
    pub(crate) fn request_shutdown(&mut self, code: u8, reason: String, cx: &mut Cx<'_>) {
        match self.state {
            AppState::Init => {
                cx.log(LogLevel::Info, reason, None);
                self.exit_now(code, cx);
            }
            AppState::StartHooks | AppState::Creating => {
                cx.log(LogLevel::Info, reason, None);
                self.exit_code = self.exit_code.max(code);
                self.early_stop = true;
            }
            _ => self.begin_shutdown(code, reason, cx),
        }
    }

    /// The model's `beginShutdown` (§6.3, C-3c): the only way into
    /// `Stopping`. A second call only raises the exit code.
    pub(crate) fn begin_shutdown(&mut self, code: u8, reason: String, cx: &mut Cx<'_>) {
        self.exit_code = self.exit_code.max(code);
        if !matches!(self.state, AppState::Starting | AppState::Running) {
            return;
        }
        let was_running = self.state == AppState::Running;
        cx.log(
            if code == 0 {
                LogLevel::Info
            } else {
                LogLevel::Critical
            },
            reason,
            None,
        );
        self.state = AppState::Stopping;
        self.degraded = false;
        let tools = self
            .stages
            .get(self.nstages)
            .is_some_and(|s| !s.slots.is_empty());
        self.stage = if tools {
            self.nstages
        } else {
            self.nstages.saturating_sub(1)
        };
        self.shutdown_scheduler(cx);
        for s in self.slots.values_mut() {
            s.rolling = false;
            // A stop in progress becomes final: no relaunch (§8.6).
            if s.state == SlotState::Stopping && !cfg!(mutant = "shutdown_relaunch") {
                s.after = After::Shutdown;
            }
        }
        if was_running {
            if !self.jobs.is_empty() {
                for j in &mut self.jobs {
                    j.epoch = 0;
                }
                cx.fx.push(Effect::StopJobs);
            }
            if !self.watches.is_empty() {
                cx.fx.push(Effect::StopWatches);
            }
        }
        self.app_state_changed(cx);
    }

    /// C-6a: SIGKILL everything that is left, skip at_exit, exit 2.
    fn escalate(&mut self, cx: &mut Cx<'_>) {
        self.exit_code = self.exit_code.max(2);
        if self.escalated {
            return;
        }
        self.escalated = true;
        cx.log(
            LogLevel::Critical,
            "second signal during shutdown: killing every remaining instance".to_owned(),
            None,
        );
        if self.state == AppState::ExitHooks {
            self.destroy(cx);
            return;
        }
        let ids: Vec<SlotId> = self.slots.keys().copied().collect();
        for id in ids {
            self.kill_slot(id, cx);
        }
        self.escalate_epoch = self.epoch();
        cx.fx.push(Effect::SetTimer {
            key: TimerKey::Escalate,
            epoch: Epoch(self.escalate_epoch),
            at: cx.now.plus(KILL_WAIT),
        });
    }

    /// Makes a slot stop for good, with SIGKILL if it has a process.
    fn kill_slot(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get(&id) else { return };
        let (state, pid, r) = (s.state, s.pid, s.slot_ref());
        if matches!(state, SlotState::Stopped | SlotState::Detached) {
            return;
        }
        if !s.busy() {
            if let Some(s) = self.slots.get_mut(&id) {
                s.backoff_epoch = 0;
            }
            self.set_state(id, SlotState::Stopped, cx);
            return;
        }
        let signal_group = self.signal_group(id);
        if let Some(s) = self.slots.get_mut(&id) {
            s.after = After::Shutdown;
            if matches!(s.task, Task::Launch | Task::Ready) && !s.cancelled {
                s.cancelled = true;
                cx.fx.push(Effect::Cancel { slot: r });
            }
            if s.task != Task::Launch {
                s.task = Task::None;
            }
            if pid.is_some() {
                s.stop_issued = true;
            }
        }
        if let Some(pid) = pid {
            cx.fx.push(Effect::Kill {
                slot: r,
                pid,
                signal_group,
            });
        }
        if state != SlotState::Stopping {
            self.set_state(id, SlotState::Stopping, cx);
        }
    }

    fn signal_group(&self, id: SlotId) -> bool {
        self.slots
            .get(&id)
            .and_then(|s| self.app.group(s.group))
            .is_some_and(|g| g.signal_group)
    }

    // ------------------------------------------------------------------ stages

    pub(crate) fn can_stage_ready(&self) -> bool {
        if self.state != AppState::Starting {
            return false;
        }
        let Some(st) = self.stages.get(self.stage) else {
            return false;
        };
        if cfg!(mutant = "stage_started_early") {
            return st
                .slots
                .iter()
                .filter_map(|id| self.slots.get(id))
                .all(|s| s.launches > 0);
        }
        usize::try_from(st.ready).is_ok_and(|r| r == st.slots.len())
    }

    /// The model's `stageReady`: launch the next stage, or the
    /// application is running (ST-2).
    fn stage_ready(&mut self, cx: &mut Cx<'_>) {
        self.notify_stage(cx, "stage-started", self.stage);
        let next = self.stage.saturating_add(1);
        if next >= self.nstages {
            self.enter_running(cx);
        } else {
            self.stage = next;
            self.launch_stage(next, cx);
        }
    }

    fn enter_running(&mut self, cx: &mut Cx<'_>) {
        self.state = AppState::Running;
        cx.log(LogLevel::Info, "application is running".to_owned(), None);
        self.app_state_changed(cx);
        if !self.at_ready.is_empty() {
            cx.fx.push(Effect::RunHooks {
                point: HookPoint::AtReady,
                hooks: Arc::clone(&self.at_ready),
            });
        }
        for i in 0..self.jobs.len() {
            let e = self.epoch();
            let Some(j) = self.jobs.get_mut(i) else {
                continue;
            };
            let Some(interval) = j.plan.interval.filter(|d| !d.is_zero()) else {
                continue;
            };
            j.epoch = e;
            j.due = cx.now.plus(interval);
            cx.fx.push(Effect::SetTimer {
                key: TimerKey::Job(u32::try_from(i).unwrap_or(u32::MAX)),
                epoch: Epoch(e),
                at: j.due,
            });
        }
        if !self.watches.is_empty() {
            cx.fx.push(Effect::StartWatches(Arc::clone(&self.watches)));
        }
        // Tool groups (I-5) are outside the stages: start them now.
        self.launch_stage(self.nstages, cx);
        self.review_needed = true;
    }

    fn launch_stage(&mut self, stage: usize, cx: &mut Cx<'_>) {
        let ids = self
            .stages
            .get(stage)
            .map(|s| s.slots.clone())
            .unwrap_or_default();
        for id in ids {
            self.launch(id, cx);
        }
    }

    fn needs_stop(s: &Slot) -> bool {
        !(matches!(s.state, SlotState::Stopped | SlotState::Detached)
            || (s.state == SlotState::Stopping && s.after == After::Shutdown))
    }

    pub(crate) fn can_stop_stage(&self) -> bool {
        self.state == AppState::Stopping
            && self.stages.get(self.stage).is_some_and(|st| {
                st.slots
                    .iter()
                    .filter_map(|id| self.slots.get(id))
                    .any(Self::needs_stop)
            })
    }

    /// The model's `stopStage`: stop every slot of the stage (§6.3 step 2).
    fn stop_stage(&mut self, cx: &mut Cx<'_>) {
        let ids = self
            .stages
            .get(self.stage)
            .map(|s| s.slots.clone())
            .unwrap_or_default();
        for id in ids {
            self.stop_slot(id, cx);
        }
        self.stage_stop_epoch = self.epoch();
        cx.fx.push(Effect::SetTimer {
            key: TimerKey::StageStop,
            epoch: Epoch(self.stage_stop_epoch),
            at: cx.now.plus(self.app_plan.stage_stop_timeout),
        });
    }

    /// The model's `stopSlot`.
    fn stop_slot(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        match s.state {
            SlotState::Detached => {}
            SlotState::Stopping => s.after = After::Shutdown,
            st if st == SlotState::Ready || st.is_start_path() => {
                s.after = After::Shutdown;
                s.restart_seq = false;
                self.set_state(id, SlotState::Stopping, cx);
                self.drive_stop(id, cx);
            }
            _ => {
                // idle, backoff (timer cancelled), exited, failed
                s.backoff_epoch = 0;
                self.set_state(id, SlotState::Stopped, cx);
            }
        }
    }

    pub(crate) fn can_stage_stopped(&self) -> bool {
        self.state == AppState::Stopping
            && self
                .stages
                .get(self.stage)
                .is_some_and(|st| usize::try_from(st.stopped).is_ok_and(|n| n == st.slots.len()))
    }

    /// The model's `stageStopped`: stop the stage below, or destroy the
    /// objects and exit (ST-3, SO-4).
    fn stage_stopped(&mut self, cx: &mut Cx<'_>) {
        self.stage_stop_epoch = 0;
        self.stage_kill_epoch = 0;
        self.notify_stage(cx, "stage-stopped", self.stage);
        if self.stage == 0 {
            if !self.escalated && !self.at_exit.is_empty() {
                self.state = AppState::ExitHooks;
                cx.fx.push(Effect::RunHooks {
                    point: HookPoint::AtExit,
                    hooks: Arc::clone(&self.at_exit),
                });
            } else {
                self.destroy(cx);
            }
        } else {
            self.stage = self.stage.saturating_sub(1);
        }
    }

    fn destroy(&mut self, cx: &mut Cx<'_>) {
        self.state = AppState::Destroying;
        self.objects_exist = false;
        cx.fx.push(Effect::DestroyObjects);
    }

    // ------------------------------------------------------------------- slots

    pub(crate) fn create_slot(&mut self, group: GroupId) -> Option<SlotId> {
        let id = SlotId(self.next_slot);
        let g = self.group_rt_mut(group)?;
        let index = g.next_index;
        g.next_index = g.next_index.saturating_add(1);
        g.slots.push(id);
        let stage = g.stage;
        self.next_slot = self.next_slot.saturating_add(1);
        self.slots.insert(id, Slot::new(id, group, index, stage));
        if let Some(st) = self.stages.get_mut(stage) {
            st.slots.push(id);
        }
        Some(id)
    }

    /// Removes a slot for good (scale-down, S-9). Its pinned values go
    /// with it; its index and counter values are not handed out again.
    pub(crate) fn delete_slot(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        self.set_state(id, SlotState::Idle, cx);
        let Some(s) = self.slots.remove(&id) else {
            return;
        };
        if let Some(scope) = s.scope {
            self.scopes.remove_instance(scope);
        }
        if s.permit {
            self.inflight = self.inflight.saturating_sub(1);
            self.pump_needed = true;
        }
        if let Some(g) = self.group_rt_mut(s.group) {
            g.slots.retain(|x| *x != id);
        }
        if let Some(st) = self.stages.get_mut(s.stage) {
            st.slots.retain(|x| *x != id);
        }
        self.slot_deleted(id, cx);
        self.review_needed = true;
    }

    /// Every change of a slot's state goes through here (DESIGN §7.1): it
    /// keeps the stage and group counters, publishes the event, and
    /// schedules the checks that depend on slot states.
    pub(crate) fn set_state(&mut self, id: SlotId, to: SlotState, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        let from = s.state;
        if from == to {
            return;
        }
        s.state = to;
        if to == SlotState::Ready {
            s.ever_ready = true;
        }
        let (group, stage) = (s.group, s.stage);
        let is_stopped = |x: SlotState| matches!(x, SlotState::Stopped | SlotState::Detached);
        if let Some(st) = self.stages.get_mut(stage) {
            if from == SlotState::Ready {
                st.ready = st.ready.saturating_sub(1);
            }
            if to == SlotState::Ready {
                st.ready = st.ready.saturating_add(1);
            }
            if is_stopped(from) {
                st.stopped = st.stopped.saturating_sub(1);
            }
            if is_stopped(to) {
                st.stopped = st.stopped.saturating_add(1);
            }
        }
        if let Some(g) = self.group_rt_mut(group) {
            if from == SlotState::Ready {
                g.ready = g.ready.saturating_sub(1);
            }
            if to == SlotState::Ready {
                g.ready = g.ready.saturating_add(1);
            }
            if from == SlotState::Failed {
                g.failed = g.failed.saturating_sub(1);
            }
            if to == SlotState::Failed {
                g.failed = g.failed.saturating_add(1);
            }
        }
        self.dirty.push(id);
        self.review_needed = true;
        let name = match to {
            SlotState::Starting => Some("started"),
            SlotState::Ready => Some("ready"),
            SlotState::Exited => Some("exited"),
            SlotState::Backoff { .. } => Some("backoff"),
            SlotState::Failed => Some("failed"),
            SlotState::Stopped => Some("stopped"),
            _ => None,
        };
        if let Some(name) = name {
            let detail = self
                .slots
                .get(&id)
                .and_then(|s| s.last_exit)
                .filter(|_| matches!(to, SlotState::Exited | SlotState::Failed))
                .map(|e| e.to_string())
                .unwrap_or_default();
            self.notify(cx, name, Some(id), detail);
        }
    }

    /// The model's `launch`: a new generation of the slot (§7.2).
    pub(crate) fn launch(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let stopping = self.phase() == AppPhase::Stopping;
        self.next_gen = self.next_gen.saturating_add(1);
        let generation = Gen(self.next_gen);
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        self.ghost.launch_against_intent |= s.intent == Intent::StoppedByCommand;
        self.ghost.launch_while_stopping |= stopping;
        s.generation = generation;
        s.launches = s.launches.saturating_add(1);
        s.ever_launched = true;
        s.checked = false;
        s.late = None;
        s.stop_issued = false;
        s.cancelled = false;
        s.restart_seq = false;
        s.task = Task::None;
        s.backoff_epoch = 0;
        self.set_state(id, SlotState::Queued, cx);
        self.enqueue(id);
    }

    fn enqueue(&mut self, id: SlotId) {
        if let Some(s) = self.slots.get_mut(&id) {
            if !s.queued {
                s.queued = true;
                self.waitq.push_back(id);
            }
            self.pump_needed = true;
        }
    }

    /// True if the slot holds, or now gets, a place under the limit.
    fn acquire(&mut self, id: SlotId) -> bool {
        let Some(s) = self.slots.get_mut(&id) else {
            return false;
        };
        if s.permit {
            return true;
        }
        if self.inflight < self.parallel {
            self.inflight = self.inflight.saturating_add(1);
            s.permit = true;
            true
        } else {
            self.enqueue(id);
            false
        }
    }

    fn release(&mut self, id: SlotId) {
        if let Some(s) = self.slots.get_mut(&id) {
            if s.permit {
                s.permit = false;
                self.inflight = self.inflight.saturating_sub(1);
                self.pump_needed = true;
            }
        }
    }

    /// Hands free places to waiting slots, oldest first (ST-4).
    fn pump(&mut self, cx: &mut Cx<'_>) {
        let stopping = self.phase() == AppPhase::Stopping;
        while self.inflight < self.parallel {
            let Some(id) = self.waitq.pop_front() else {
                break;
            };
            let Some(s) = self.slots.get_mut(&id) else {
                continue;
            };
            if !s.queued {
                continue;
            }
            s.queued = false;
            match s.state {
                // Nothing is launched once shutdown has begun (§6.3): the
                // slot waits for its stage to be stopped.
                SlotState::Queued if !stopping => {
                    if self.acquire(id) {
                        self.begin_start(id, cx);
                    }
                }
                SlotState::Stopping if s.pid.is_some() && !s.stop_issued => {
                    if self.acquire(id) {
                        self.issue_stop(id, cx);
                    }
                }
                _ => {}
            }
        }
    }

    /// The first step of the start path, with a place under the limit.
    fn begin_start(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        if s.plan.is_some() {
            self.emit_launch(id, cx);
            return;
        }
        let (group, index) = (s.group, s.index);
        let scope = match s.scope {
            Some(sc) => Some(sc),
            None => {
                let sc = self.scopes.add_instance(group, index, s.overrides.clone());
                s.scope = sc;
                sc
            }
        };
        let Some(scope) = scope else {
            self.start_failed_dead(id, "internal error: the group has no scope", cx);
            return;
        };
        let inline = self
            .app
            .group(group)
            .is_none_or(|g| g.instance_eval == InstanceEval::Inline);
        if inline {
            let r = evaluate(
                &self.app,
                &mut self.scopes,
                &self.draws,
                cx.host,
                scope,
                EvalKind::Launch,
            );
            match r {
                EvalResult::Launch(Ok(plan)) => {
                    if let Some(s) = self.slots.get_mut(&id) {
                        s.plan = Some(plan);
                    }
                    self.emit_launch(id, cx);
                }
                EvalResult::Launch(Err(m)) => self.start_failed_dead(id, &m, cx),
                EvalResult::Late(_) => {}
            }
        } else {
            let job = self.eval_job(scope, EvalKind::Launch);
            if let Some(s) = self.slots.get_mut(&id) {
                s.task = Task::Eval;
                let r = s.slot_ref();
                cx.fx.push(Effect::EvalInstance { slot: r, job });
            }
            self.set_state(id, SlotState::Evaluating, cx);
        }
    }

    fn eval_job(&self, scope: crate::vars::scope::ScopeId, kind: EvalKind) -> Box<EvalJob> {
        Box::new(EvalJob {
            app: Arc::clone(&self.app),
            scopes: self.scopes.chain_copy(scope),
            draws: self.draws.clone(),
            scope,
            kind,
        })
    }

    fn emit_launch(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        let Some(plan) = s.plan.clone() else { return };
        s.task = Task::Launch;
        cx.fx.push(Effect::Launch {
            slot: s.slot_ref(),
            plan,
        });
        self.set_state(id, SlotState::Launching, cx);
    }

    /// A start failed and left no process behind (pre-check, spawn,
    /// evaluation). It is a failed start like any other, already "exited".
    fn start_failed_dead(&mut self, id: SlotId, why: &str, cx: &mut Cx<'_>) {
        let label = self.label(id);
        cx.log(LogLevel::Error, format!("start failed: {why}"), label);
        if let Some(s) = self.slots.get_mut(&id) {
            s.task = Task::None;
            s.last_exit = None;
        }
        self.fail_start(id, cx);
        self.finish_exit(id, cx);
    }

    /// The model's `failStart`: a failed start is stopped first and
    /// counted afterwards (P-10c). During startup it aborts (S-6).
    fn fail_start(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        s.after = After::Backoff;
        s.restart_seq = false;
        self.set_state(id, SlotState::Stopping, cx);
        match self.phase() {
            AppPhase::Starting => {
                let name = self.name_of(id);
                self.begin_shutdown(2, format!("start of {name} failed: aborting startup"), cx);
            }
            AppPhase::Stopping => {
                if let Some(s) = self.slots.get_mut(&id) {
                    s.after = After::Shutdown;
                }
            }
            AppPhase::Running => {}
        }
    }

    /// Makes a slot in `Stopping` actually stop: cancel what is still
    /// starting, and run the stop sequence on the process if there is one.
    pub(crate) fn drive_stop(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        if matches!(s.task, Task::Launch | Task::Ready) && !s.cancelled {
            s.cancelled = true;
            cx.fx.push(Effect::Cancel { slot: s.slot_ref() });
        }
        if matches!(s.task, Task::Ready | Task::Eval) {
            // No answer is needed any more; a late one is ignored.
            s.task = Task::None;
        }
        if s.pid.is_some() {
            if !s.stop_issued && self.acquire(id) {
                self.issue_stop(id, cx);
            }
        } else if s.task == Task::Launch || s.on_stop_pending {
            // `Spawned`, `LaunchFailed` or `OnStopDone` will come.
        } else {
            self.finish_exit(id, cx);
        }
    }

    fn issue_stop(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let signal_group = self.signal_group(id);
        let grace_min = self
            .slots
            .get(&id)
            .and_then(|s| self.group_rt(s.group))
            .map_or(KILL_WAIT, |g| g.plan.supervise.grace_min);
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        let Some(pid) = s.pid else { return };
        let steps: Arc<[StepPlan]> = match &s.late {
            Some(l) => match (&l.restart, s.restart_seq) {
                (Some(r), true) => Arc::from(r.clone()),
                _ => Arc::from(l.stop.clone()),
            },
            None => default_steps(),
        };
        let longest = steps.iter().map(|x| x.wait).max().unwrap_or_default();
        let grace = longest.saturating_mul(2).max(grace_min);
        s.stop_issued = true;
        cx.fx.push(Effect::Stop {
            slot: s.slot_ref(),
            pid,
            steps,
            grace,
            signal_group,
        });
    }

    /// The model's `exitCurrent`: the current generation is gone (§7.6).
    fn finish_exit(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        self.release(id);
        let phase = self.phase();
        let Some(s) = self.slots.get(&id) else { return };
        let from = match s.state {
            SlotState::Stopping | SlotState::Detached => ExitFrom::Stopping(s.after),
            SlotState::Ready => ExitFrom::Ready,
            st if st.is_start_path() => ExitFrom::Start,
            _ => {
                self.ghost.unexpected_exit = true;
                let label = self.label(id);
                cx.log(
                    LogLevel::Error,
                    "internal error: exit of a slot that has no process".to_owned(),
                    label,
                );
                return;
            }
        };
        let decision = decide_exit(ExitInput {
            app: phase,
            from,
            intent: s.intent,
            policy: self
                .group_rt(s.group)
                .map_or(crate::model::RestartPolicy::Never, |g| g.plan.restart),
            failure: s.last_exit.is_none_or(ExitStatus::is_failure),
        });
        match decision {
            ExitDecision::Relaunch => self.launch(id, cx),
            ExitDecision::CountFailure => self.count_failure(id, cx),
            ExitDecision::Stopped => self.set_state(id, SlotState::Stopped, cx),
            ExitDecision::Exited => self.set_state(id, SlotState::Exited, cx),
            ExitDecision::Failed => self.mark_failed(id, cx),
            ExitDecision::AbortStartup => {
                self.set_state(id, SlotState::Exited, cx);
                let name = self.name_of(id);
                self.begin_shutdown(
                    2,
                    format!("{name} exited during startup: aborting startup"),
                    cx,
                );
            }
            ExitDecision::Delete => self.delete_slot(id, cx),
        }
    }

    /// The model's `countFailure`: backoff, or give up (S-4, S-4a, S-4c).
    fn count_failure(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some(sup) = self
            .slots
            .get(&id)
            .and_then(|s| self.group_rt(s.group))
            .map(|g| g.plan.supervise)
        else {
            return;
        };
        let epoch = self.epoch();
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        match count_failure(&mut s.history, cx.now, &sup) {
            FailureDecision::GiveUp => {
                let n = s.history.len();
                let label = self.label(id);
                cx.log(
                    LogLevel::Critical,
                    format!("giving up after {n} failures"),
                    label,
                );
                self.mark_failed(id, cx);
            }
            FailureDecision::Backoff(delay) => {
                let until = cx.now.plus(delay);
                s.backoff_epoch = epoch;
                cx.fx.push(Effect::SetTimer {
                    key: TimerKey::Backoff(id),
                    epoch: Epoch(epoch),
                    at: until,
                });
                self.set_state(id, SlotState::Backoff { until }, cx);
            }
        }
    }

    /// The model's `toFailed` (S-4a, S-5).
    fn mark_failed(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        self.set_state(id, SlotState::Failed, cx);
        let label = self.label(id);
        cx.log(LogLevel::Critical, "instance failed".to_owned(), label);
        let critical = self
            .slots
            .get(&id)
            .and_then(|s| self.group_rt(s.group))
            .is_some_and(|g| g.plan.critical == CriticalPlan::All);
        if critical && self.state == AppState::Running && !cfg!(mutant = "critical_no_shutdown") {
            let name = self.name_of(id);
            self.begin_shutdown(2, format!("critical instance {name} failed"), cx);
        }
    }

    fn become_ready(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let reset = self
            .slots
            .get(&id)
            .and_then(|s| self.group_rt(s.group))
            .map_or(Duration::ZERO, |g| g.plan.supervise.backoff_reset);
        let epoch = self.epoch();
        if let Some(s) = self.slots.get_mut(&id) {
            s.task = Task::None;
            s.reset_epoch = epoch;
            cx.fx.push(Effect::SetTimer {
                key: TimerKey::ReadyReset(id),
                epoch: Epoch(epoch),
                at: cx.now.plus(reset),
            });
        }
        self.set_state(id, SlotState::Ready, cx);
        self.release(id);
    }

    fn current(&self, r: SlotRef) -> bool {
        self.slots
            .get(&r.slot)
            .is_some_and(|s| s.generation == r.generation)
    }

    fn on_evaluated(&mut self, r: SlotRef, done: EvalDone, cx: &mut Cx<'_>) {
        let id = r.slot;
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        if s.generation != r.generation || s.task != Task::Eval {
            return;
        }
        s.task = Task::None;
        if s.scope == Some(done.scope) {
            self.scopes.adopt(done.scope, &done.scopes);
        }
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        match (s.state, done.result) {
            (SlotState::Evaluating, EvalResult::Launch(Ok(plan))) => {
                s.plan = Some(plan);
                self.emit_launch(id, cx);
            }
            (SlotState::Evaluating, EvalResult::Launch(Err(m))) => {
                self.start_failed_dead(id, &m, cx);
            }
            (SlotState::Starting, EvalResult::Late(Ok(late))) => {
                s.late = Some(late);
                self.emit_await_ready(id, cx);
            }
            (SlotState::Starting, EvalResult::Late(Err(m))) => {
                let label = self.label(id);
                cx.log(LogLevel::Error, format!("start failed: {m}"), label);
                self.fail_start(id, cx);
                self.drive_stop(id, cx);
            }
            _ => {}
        }
    }

    fn on_spawned(&mut self, r: SlotRef, pid: u32, cx: &mut Cx<'_>) {
        let id = r.slot;
        let orphan = Effect::Kill {
            slot: r,
            pid,
            signal_group: self.signal_group(id),
        };
        let Some(s) = self.slots.get_mut(&id) else {
            cx.fx.push(orphan);
            return;
        };
        self.procs.insert(
            (id, r.generation),
            Proc {
                pid,
                launch: s.launches,
            },
        );
        let (group, index) = (s.group, s.index);
        if let Some(g) = self.group_rt(group) {
            cx.fx.push(Effect::Manifest(ManifestChange::ProcAdded {
                group: g.name.clone(),
                index,
                pid,
            }));
        }
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        if s.generation != r.generation || s.task != Task::Launch {
            let label = self.label(id);
            cx.log(
                LogLevel::Error,
                format!("internal error: unexpected process {pid}; killing it"),
                label,
            );
            cx.fx.push(orphan);
            return;
        }
        s.pid = Some(pid);
        s.task = Task::None;
        let (state, scope) = (s.state, s.scope);
        let max_runtime = s.plan.as_ref().and_then(|p| p.max_runtime);
        match state {
            SlotState::Launching => {
                if let Some(d) = max_runtime {
                    let epoch = self.epoch();
                    if let Some(s) = self.slots.get_mut(&id) {
                        s.runtime_epoch = epoch;
                    }
                    cx.fx.push(Effect::SetTimer {
                        key: TimerKey::MaxRuntime(id),
                        epoch: Epoch(epoch),
                        at: cx.now.plus(d),
                    });
                }
                self.set_state(id, SlotState::Starting, cx);
                self.render_late(id, pid, cx);
            }
            SlotState::Stopping => {
                // The launch was cancelled too late: stop what it made.
                if let (Some(scope), true) = (scope, self.is_inline(group)) {
                    if let EvalResult::Late(Ok(late)) = evaluate(
                        &self.app,
                        &mut self.scopes,
                        &self.draws,
                        cx.host,
                        scope,
                        EvalKind::Late { pid },
                    ) {
                        if let Some(s) = self.slots.get_mut(&id) {
                            s.late = Some(late);
                        }
                    }
                }
                self.drive_stop(id, cx);
            }
            _ => cx.fx.push(orphan),
        }
    }

    fn is_inline(&self, group: GroupId) -> bool {
        self.app
            .group(group)
            .is_none_or(|g| g.instance_eval == InstanceEval::Inline)
    }

    /// Renders the parts of the plan that need the pid (DESIGN §7.2).
    fn render_late(&mut self, id: SlotId, pid: u32, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get(&id) else { return };
        let Some(scope) = s.scope else { return };
        if self.is_inline(s.group) {
            let r = evaluate(
                &self.app,
                &mut self.scopes,
                &self.draws,
                cx.host,
                scope,
                EvalKind::Late { pid },
            );
            match r {
                EvalResult::Late(Ok(late)) => {
                    if let Some(s) = self.slots.get_mut(&id) {
                        s.late = Some(late);
                    }
                    self.emit_await_ready(id, cx);
                }
                EvalResult::Late(Err(m)) => {
                    let label = self.label(id);
                    cx.log(LogLevel::Error, format!("start failed: {m}"), label);
                    self.fail_start(id, cx);
                    self.drive_stop(id, cx);
                }
                EvalResult::Launch(_) => {}
            }
        } else {
            self.scopes.bind_pid(scope, Some(pid));
            let job = self.eval_job(scope, EvalKind::Late { pid });
            if let Some(s) = self.slots.get_mut(&id) {
                s.task = Task::Eval;
                cx.fx.push(Effect::EvalInstance {
                    slot: s.slot_ref(),
                    job,
                });
            }
        }
    }

    fn emit_await_ready(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        let (Some(pid), Some(late)) = (s.pid, s.late.clone()) else {
            return;
        };
        s.task = Task::Ready;
        cx.fx.push(Effect::AwaitReady {
            slot: s.slot_ref(),
            pid,
            settle: s.plan.as_ref().map_or(Duration::ZERO, |p| p.settle),
            late,
        });
    }

    fn on_launch_failed(&mut self, r: SlotRef, why: &LaunchFailure, cx: &mut Cx<'_>) {
        let id = r.slot;
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        if s.generation != r.generation || s.task != Task::Launch {
            return;
        }
        s.task = Task::None;
        s.last_exit = None;
        match s.state {
            SlotState::Launching => {
                let text = match why {
                    LaunchFailure::PreCheck(m) => format!("pre-check failed: {m}"),
                    LaunchFailure::Spawn(m) => format!("spawn failed: {m}"),
                    LaunchFailure::Cancelled => "launch cancelled".to_owned(),
                };
                self.start_failed_dead(id, &text, cx);
            }
            SlotState::Stopping => self.finish_exit(id, cx),
            _ => {}
        }
    }

    /// The model's `onReady`.
    fn on_readiness(&mut self, r: SlotRef, outcome: &CheckOutcome, cx: &mut Cx<'_>) {
        let id = r.slot;
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        let current = s.generation == r.generation;
        if current && *outcome == CheckOutcome::Ok {
            s.checked = true;
        }
        // A result for an earlier generation is ignored (§8.6).
        if !(current || cfg!(mutant = "ready_ignores_gen")) || s.state != SlotState::Starting {
            return;
        }
        match outcome {
            CheckOutcome::Ok => {
                if s.late.as_ref().is_some_and(|l| !l.on_ready.is_empty()) {
                    self.set_state(id, SlotState::OnReady, cx);
                } else {
                    self.become_ready(id, cx);
                }
            }
            CheckOutcome::Failed(m) => {
                s.task = Task::None;
                let label = self.label(id);
                cx.log(LogLevel::Error, format!("not ready: {m}"), label);
                if cfg!(mutant = "failed_start_no_stop") && self.state == AppState::Running {
                    self.count_failure(id, cx);
                } else {
                    self.fail_start(id, cx);
                    self.drive_stop(id, cx);
                }
            }
        }
    }

    fn on_on_ready(&mut self, r: SlotRef, outcome: &ActionsOutcome, cx: &mut Cx<'_>) {
        let id = r.slot;
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        if s.generation != r.generation || s.state != SlotState::OnReady {
            return;
        }
        s.task = Task::None;
        if outcome.required_failed {
            let label = self.label(id);
            cx.log(
                LogLevel::Error,
                "a required on-ready action failed".to_owned(),
                label,
            );
            self.fail_start(id, cx);
            self.drive_stop(id, cx);
        } else {
            self.become_ready(id, cx);
        }
    }

    /// The model's `onExit`.
    fn on_exited(&mut self, r: SlotRef, status: ExitStatus, cx: &mut Cx<'_>) {
        let id = r.slot;
        if let Some(p) = self.procs.remove(&(id, r.generation)) {
            if let Some(l) = self.label(id) {
                cx.fx.push(Effect::Manifest(ManifestChange::ProcRemoved {
                    group: l.group,
                    index: l.index,
                    pid: p.pid,
                }));
            }
        }
        if !self.current(r) {
            return; // stale: ignore
        }
        let label = self.label(id);
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        let unplanned = s.state == SlotState::Ready || s.state.is_start_path();
        s.pid = None;
        s.last_exit = Some(status);
        s.stop_issued = false;
        s.runtime_epoch = 0;
        if s.task == Task::Ready && !s.cancelled {
            // P-6a: the start fails at once.
            s.cancelled = true;
            cx.fx.push(Effect::Cancel { slot: r });
        }
        if s.task != Task::Launch {
            s.task = Task::None;
        }
        let scope = s.scope;
        let expected = unplanned || matches!(s.state, SlotState::Stopping | SlotState::Detached);
        let on_stop: Option<Arc<[crate::plan::ActionPlan]>> = s
            .late
            .as_ref()
            .filter(|l| !l.on_stop.is_empty())
            .map(|l| Arc::from(l.on_stop.clone()));
        if let Some(scope) = scope {
            self.scopes.bind_pid(scope, None);
        }
        cx.log(
            if unplanned {
                LogLevel::Warning
            } else {
                LogLevel::Info
            },
            format!("exited: {status}"),
            label,
        );
        if !expected {
            self.ghost.unexpected_exit = true;
            return;
        }
        if let Some(actions) = on_stop {
            // P-7b: on-stop actions finish before any restart or backoff.
            if let Some(s) = self.slots.get_mut(&id) {
                s.on_stop_pending = true;
            }
            cx.fx.push(Effect::RunOnStop { slot: r, actions });
        } else {
            self.finish_exit(id, cx);
        }
    }

    fn on_stop_done(&mut self, r: SlotRef, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get_mut(&r.slot) else {
            return;
        };
        if s.generation != r.generation || !s.on_stop_pending {
            return;
        }
        s.on_stop_pending = false;
        self.finish_exit(r.slot, cx);
    }

    /// P-10b: the process survived SIGKILL. The slot counts as stopped;
    /// its exit watcher keeps running.
    fn on_detached(&mut self, r: SlotRef, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get(&r.slot) else {
            return;
        };
        if s.generation != r.generation || s.state != SlotState::Stopping || s.pid.is_none() {
            return;
        }
        self.detach(r.slot, cx);
    }

    fn detach(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let label = self.label(id);
        cx.log(
            LogLevel::Critical,
            "unkillable: the process survived SIGKILL; no longer waiting for it".to_owned(),
            label,
        );
        self.set_state(id, SlotState::Detached, cx);
        self.release(id);
        if self.state == AppState::Starting {
            // Its stage can never become ready (S-6).
            let name = self.name_of(id);
            self.begin_shutdown(
                2,
                format!("{name} could not be stopped during startup: aborting startup"),
                cx,
            );
        }
    }

    fn on_timer(&mut self, key: TimerKey, epoch: Epoch, cx: &mut Cx<'_>) {
        if epoch.0 == 0 {
            return;
        }
        match key {
            // The model's `backoffFire`.
            TimerKey::Backoff(id) => {
                let fire = self.slots.get(&id).is_some_and(|s| {
                    s.backoff_epoch == epoch.0 && matches!(s.state, SlotState::Backoff { .. })
                }) && (self.state == AppState::Running
                    || cfg!(mutant = "backoff_fires_in_shutdown"));
                if fire {
                    self.launch(id, cx);
                }
            }
            TimerKey::ReadyReset(id) => {
                if let Some(s) = self.slots.get_mut(&id) {
                    if s.reset_epoch == epoch.0 && s.state == SlotState::Ready {
                        s.history.clear();
                    }
                }
            }
            TimerKey::MaxRuntime(id) => {
                let Some(s) = self.slots.get_mut(&id) else {
                    return;
                };
                let running = s.pid.is_some()
                    && matches!(
                        s.state,
                        SlotState::Starting | SlotState::OnReady | SlotState::Ready
                    );
                if s.runtime_epoch != epoch.0 || !running {
                    return; // also: a stop already in progress (BB-4)
                }
                s.after = After::Expired;
                s.restart_seq = false;
                let d = s
                    .plan
                    .as_ref()
                    .and_then(|p| p.max_runtime)
                    .unwrap_or_default();
                let label = self.label(id);
                cx.log(
                    LogLevel::Warning,
                    format!(
                        "max_runtime expired after {}",
                        crate::units::print_duration(d)
                    ),
                    label,
                );
                self.set_state(id, SlotState::Stopping, cx);
                self.drive_stop(id, cx);
            }
            TimerKey::StageStop => {
                if self.stage_stop_epoch != epoch.0 || self.state != AppState::Stopping {
                    return;
                }
                cx.log(
                    LogLevel::Critical,
                    "stage_stop_timeout reached: killing the rest of the stage".to_owned(),
                    None,
                );
                let ids = self
                    .stages
                    .get(self.stage)
                    .map(|s| s.slots.clone())
                    .unwrap_or_default();
                for id in ids {
                    self.kill_slot(id, cx);
                }
                self.stage_kill_epoch = self.epoch();
                cx.fx.push(Effect::SetTimer {
                    key: TimerKey::StageKill,
                    epoch: Epoch(self.stage_kill_epoch),
                    at: cx.now.plus(KILL_WAIT),
                });
            }
            TimerKey::StageKill => {
                if self.stage_kill_epoch != epoch.0 || self.state != AppState::Stopping {
                    return;
                }
                let ids = self
                    .stages
                    .get(self.stage)
                    .map(|s| s.slots.clone())
                    .unwrap_or_default();
                self.detach_survivors(&ids, cx);
            }
            TimerKey::Escalate => {
                if self.escalate_epoch != epoch.0 || self.state != AppState::Stopping {
                    return;
                }
                let ids: Vec<SlotId> = self.slots.keys().copied().collect();
                self.detach_survivors(&ids, cx);
            }
            TimerKey::Job(i) => self.on_job_timer(i, epoch, cx),
        }
    }

    /// Gives up on what SIGKILL did not end within [`KILL_WAIT`].
    fn detach_survivors(&mut self, ids: &[SlotId], cx: &mut Cx<'_>) {
        for id in ids {
            let Some(s) = self.slots.get_mut(id) else {
                continue;
            };
            if s.state != SlotState::Stopping {
                continue;
            }
            if s.pid.is_some() {
                self.detach(*id, cx);
            } else {
                // A launch or on-stop answer never came: stop waiting.
                s.task = Task::None;
                s.on_stop_pending = false;
                self.finish_exit(*id, cx);
            }
        }
    }

    // -------------------------------------------------------- jobs and watches

    fn on_job_timer(&mut self, i: u32, epoch: Epoch, cx: &mut Cx<'_>) {
        if self.state != AppState::Running {
            return;
        }
        let next = self.epoch();
        let Some(j) = usize::try_from(i).ok().and_then(|u| self.jobs.get_mut(u)) else {
            return;
        };
        if j.epoch != epoch.0 {
            return;
        }
        // Fixed rate, measured from Running (H-5).
        let Some(interval) = j.plan.interval else {
            return;
        };
        j.epoch = next;
        j.due = j.due.plus(interval);
        cx.fx.push(Effect::SetTimer {
            key: TimerKey::Job(i),
            epoch: Epoch(next),
            at: j.due,
        });
        if j.running {
            let m = format!("job `{}`: previous run still going; skipped", j.plan.name);
            cx.log(LogLevel::Warning, m, None);
        } else {
            j.running = true;
            cx.fx.push(Effect::RunJob {
                job: i,
                plan: Arc::clone(&j.plan),
            });
        }
    }

    fn on_job_finished(&mut self, i: u32, outcome: &JobOutcome, cx: &mut Cx<'_>) {
        let Some(j) = usize::try_from(i).ok().and_then(|u| self.jobs.get_mut(u)) else {
            return;
        };
        j.running = false;
        let name = &j.plan.name;
        match outcome {
            JobOutcome::Exited(ExitStatus::Code(0)) => {}
            JobOutcome::Exited(st) => {
                cx.log(LogLevel::Warning, format!("job `{name}`: {st}"), None);
            }
            JobOutcome::TimedOut => {
                cx.log(LogLevel::Warning, format!("job `{name}` timed out"), None);
            }
            JobOutcome::Failed(m) => {
                cx.log(LogLevel::Warning, format!("job `{name}` failed: {m}"), None);
            }
        }
    }

    fn on_watch(&mut self, i: u32, cx: &mut Cx<'_>) {
        use crate::control::{Command, Request, Source};
        let Some(w) = usize::try_from(i).ok().and_then(|u| self.watches.get(u)) else {
            return;
        };
        let source = Source::Watch(w.name.clone());
        let command = match &w.action {
            Some(WatchAction::Shutdown) => Command::Shutdown,
            Some(WatchAction::Reload(g)) => Command::Reload(g.clone()),
            Some(WatchAction::Restart(sel)) => {
                let line = format!("restart {sel}");
                match crate::control::parse::parse(line.as_bytes(), &source).command {
                    Ok(c) => c,
                    Err(_) => return,
                }
            }
            None => return,
        };
        self.on_command(Request::new(command, source), cx);
    }
}
