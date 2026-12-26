//! The reload machine (spec §9, DESIGN §9): the steps of
//! `spec/reload.qnt` as transitions of [`Core`].
//!
//! ```text
//! request ─► Loading ─► Creating ─► remove ─► removing ─► roll ─► scale ─► add ─► destroy ─► done
//!            LoadConfig  AddObjects  └──────────── the phases of the model ──────────────┘
//! ```
//!
//! `Loading` and `Creating` wait for the runtime; the model's
//! `beginReload` is the moment the added objects exist and the new
//! definitions of the kept groups are installed. From there every step is
//! one action of the model, under the model's name. [`Core::handle`] runs
//! them until none is enabled; the conformance tests run them one at a
//! time with [`Core::step_reload`].
//!
//! Each group carries the configuration its definition comes from
//! (`crate::app::GroupRt`), so installing a definition is replacing one
//! group's entry: unchanged groups are not touched (C-7a), and
//! `reload <group>` installs that group alone (C-7b).

use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;

use super::diff::{
    ConfigImage, Diff, FanoutImage, GroupChange, GroupEntry, ObjectChange, ObjectImage, diff,
};
use super::fingerprint::Deps;
use super::{LoadFailure, LoadJob, Loaded, cache_of, site_by_label, site_label};
use crate::app::{AppState, Core, Cx, GroupRt, HookRt, StageRt, WatchRt};
use crate::control::{Reply, ReplyTo};
use crate::event::{Effect, ObjectFailure, ObjectSet, SlotId};
use crate::model::{GroupId, LogLevel};
use crate::plan::CriticalPlan;
use crate::slot::{After, Intent, SlotState, Task};

/// What a reload applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Everything (`reload`).
    All,
    /// Only these groups (`reload <group>`, C-7b).
    Groups(BTreeSet<String>),
}

impl Scope {
    fn of(group: Option<String>) -> Self {
        group.map_or(Self::All, |g| Self::Groups(BTreeSet::from([g])))
    }

    fn merge(&mut self, other: Self) {
        match (&mut *self, other) {
            (Self::Groups(a), Self::Groups(b)) => a.extend(b),
            _ => *self = Self::All,
        }
    }
}

/// What a reload does with the overlay (spec §9 step 6, C-7f).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OverlayChange {
    /// Keep the one applied, if any, reading its file again.
    Keep,
    /// Apply this overlay, replacing the one applied.
    Apply(String),
    /// Remove the one applied.
    Remove,
}

impl OverlayChange {
    /// Queued requests merge: an explicit apply or remove wins over keep,
    /// and a later explicit one over an earlier one (C-7g).
    fn merge(&mut self, later: Self) {
        if later != Self::Keep {
            *self = later;
        }
    }
}

/// The overlay applied (spec §9 step 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppliedOverlay {
    /// Its path, as the command gave it.
    pub(crate) path: String,
    /// When it was applied.
    pub(crate) since: crate::event::Time,
    /// The groups it names.
    pub(crate) groups: Vec<String>,
}

/// Where a reload is. From `Remove` on, these are the phases of
/// `spec/reload.qnt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Phase {
    /// [`Effect::LoadConfig`] is out.
    Loading,
    /// [`Effect::AddObjects`] is out.
    Creating,
    /// `remove`
    Remove,
    /// `removing`
    Removing,
    /// `roll`
    Roll,
    /// `scale`
    Scale,
    /// `add`
    Add,
    /// `destroy`
    Destroy,
}

impl Phase {
    /// The model's name. Before `beginReload` the model has no reload.
    pub(crate) const fn model_name(self) -> &'static str {
        match self {
            Self::Loading | Self::Creating => "none",
            Self::Remove => "remove",
            Self::Removing => "removing",
            Self::Roll => "roll",
            Self::Scale => "scale",
            Self::Add => "add",
            Self::Destroy => "destroy",
        }
    }
}

/// A reload asked for and not yet begun.
#[derive(Debug, Clone)]
pub(crate) struct Request {
    scope: Scope,
    overlay: OverlayChange,
    replies: Vec<ReplyTo>,
    origin: String,
}

/// The reload in progress.
#[derive(Debug, Clone)]
pub(crate) struct Run {
    pub(crate) id: u64,
    scope: Scope,
    overlay: OverlayChange,
    replies: Vec<ReplyTo>,
    pub(crate) phase: Phase,
    loaded: Option<Box<Loaded>>,
    diff: Diff,
    /// Objects and group control queues to create before installing.
    added: Option<Arc<ObjectSet>>,
    /// True while the answer to `AddObjects` is outstanding after the
    /// definitions were installed (only with a mutant).
    late_objects: bool,
    /// Logical names of the objects to destroy (`objs \ cfg.objs`).
    pub(crate) doomed: Vec<String>,
    /// Slots of added groups not yet launched, one wave per stage.
    waves: VecDeque<Vec<SlotId>>,
    last_wave: Vec<SlotId>,
}

/// What the application is to be once the reload has settled: the `cfg`
/// of `spec/reload.qnt`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) groups: BTreeSet<String>,
    pub(crate) objects: BTreeSet<String>,
}

/// The reload state of the core.
#[derive(Debug, Clone, Default)]
pub(crate) struct ReloadRt {
    pub(crate) run: Option<Run>,
    pub(crate) queued: Option<Request>,
    next_id: u64,
    /// Reloads begun so far (`cfgIx`).
    pub(crate) applied: u64,
    /// `None` until the first reload: the configuration started with.
    pub(crate) target: Option<Target>,
    /// The overlay applied, if any.
    pub(crate) overlay: Option<AppliedOverlay>,
}

/// One step of a reload, by its name in `spec/reload.qnt`. For the
/// conformance tests.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadStep {
    /// `reloadRemove`
    Remove,
    /// `removeDone`
    RemoveDone,
    /// `rollStep(g)`; with a batch, the slot indices to restart, which
    /// must be a batch the core could have chosen.
    Roll {
        /// Group name.
        group: String,
        /// The batch, by slot index; `None` lets the core choose.
        batch: Option<Vec<u32>>,
    },
    /// `rollDone`
    RollDone,
    /// `reloadScale`
    Scale,
    /// `reloadAdd`
    Add,
    /// `destroyObj`, for one object by logical name.
    DestroyObj(String),
    /// `destroyDone`
    DestroyDone,
}

/// The size of a rolling-restart batch (C-7h, P-9a): `batch`, or the
/// whole group without one, capped so that `min_ready` instances stay up,
/// and at least 1. This is `effBatch` of `spec/reload.qnt`.
#[must_use]
pub fn effective_batch(batch: Option<u32>, existing: u32, min_ready: u32) -> u32 {
    let min_ready = if cfg!(mutant = "batch_ignores_min_ready") {
        0
    } else {
        min_ready
    };
    batch
        .unwrap_or(existing)
        .min(existing.saturating_sub(min_ready))
        .max(1)
}

fn reply_all(replies: &[ReplyTo], ok: bool, message: &str, cx: &mut Cx<'_>) {
    for to in replies {
        cx.fx.push(Effect::Reply {
            to: to.clone(),
            reply: Reply::Done {
                ok,
                message: message.to_owned(),
            },
        });
    }
}

impl Core {
    // ------------------------------------------------------------- requests

    /// The running configuration as the diff sees it.
    #[must_use]
    pub fn image(&self) -> ConfigImage {
        ConfigImage {
            app_id: self.app_plan.id.text.clone(),
            objects: self.objects.objects.iter().map(ObjectImage::of).collect(),
            groups: self
                .groups
                .iter()
                .filter(|g| g.installed)
                .map(|g| GroupEntry {
                    image: g.image.clone(),
                    instances: g.plan.instances,
                })
                .collect(),
            stages: self.stages.iter().filter_map(|s| s.name.clone()).collect(),
            fanouts: FanoutImage::all(&self.app),
        }
    }

    /// `reload [<group>]`, SIGHUP, or a watch (C-2g, C-6b): one reload at
    /// a time; a request during a reload is queued, and further ones
    /// merge into it (C-7g).
    pub(crate) fn request_reload(
        &mut self,
        group: Option<String>,
        overlay: OverlayChange,
        to: Option<&ReplyTo>,
        origin: &str,
        cx: &mut Cx<'_>,
    ) {
        if let Some(to) = to {
            cx.fx.push(Effect::Reply {
                to: to.clone(),
                reply: Reply::Accepted,
            });
        }
        let req = Request {
            scope: Scope::of(group),
            overlay,
            replies: to.cloned().into_iter().collect(),
            origin: origin.to_owned(),
        };
        if self.reload.run.is_none() {
            self.start_reload(req, cx);
            return;
        }
        let merged = self.reload.queued.is_some();
        match &mut self.reload.queued {
            Some(q) => {
                q.scope.merge(req.scope);
                q.overlay.merge(req.overlay);
                q.replies.extend(req.replies);
            }
            None => self.reload.queued = Some(req),
        }
        cx.log(
            LogLevel::Info,
            if merged {
                "reload merged with the one already queued".to_owned()
            } else {
                "reload queued: one is in progress".to_owned()
            },
            None,
        );
    }

    /// The job a reload would hand to the runtime now.
    #[doc(hidden)]
    #[must_use]
    pub fn clone_load_job(&self) -> Option<LoadJob> {
        Some(LoadJob {
            draws: self.draws.clone(),
            cache: cache_of(&self.app, &self.base),
            overlay: self.overlay_to_load(&OverlayChange::Keep),
        })
    }

    fn start_reload(&mut self, req: Request, cx: &mut Cx<'_>) {
        self.reload.next_id = self.reload.next_id.saturating_add(1);
        let id = self.reload.next_id;
        cx.log(
            LogLevel::Info,
            format!("reload {id} requested by {}: loading", req.origin),
            None,
        );
        match (&req.overlay, &self.reload.overlay) {
            (OverlayChange::Keep, Some(o)) => cx.log(
                LogLevel::Warning,
                format!("overlay {} is still applied", o.path),
                None,
            ),
            (OverlayChange::Remove, None) => cx.log(
                LogLevel::Info,
                format!("reload {id}: no overlay is applied; there is none to remove"),
                None,
            ),
            _ => {}
        }
        let overlay = self.overlay_to_load(&req.overlay);
        self.reload.run = Some(Run {
            id,
            scope: req.scope,
            overlay: req.overlay,
            replies: req.replies,
            phase: Phase::Loading,
            loaded: None,
            diff: Diff::default(),
            added: None,
            late_objects: false,
            doomed: Vec::new(),
            waves: VecDeque::new(),
            last_wave: Vec::new(),
        });
        cx.fx.push(Effect::LoadConfig {
            reload: id,
            job: Box::new(LoadJob {
                draws: self.draws.clone(),
                cache: cache_of(&self.app, &self.base),
                overlay,
            }),
        });
    }

    /// The overlay file a reload reads (spec §9 step 1).
    fn overlay_to_load(&self, change: &OverlayChange) -> Option<String> {
        match change {
            OverlayChange::Keep => self.reload.overlay.as_ref().map(|o| o.path.clone()),
            OverlayChange::Apply(path) => Some(path.clone()),
            OverlayChange::Remove => None,
        }
    }

    /// The reload has been accepted and its configuration is installed:
    /// the overlay it read is now the one applied. Applying and removing
    /// are logged with the groups, audited (spec §9 step 6).
    fn settle_overlay(&mut self, change: &OverlayChange, groups: &[String], cx: &mut Cx<'_>) {
        let names = |g: &[String]| {
            if g.is_empty() {
                "no group".to_owned()
            } else {
                g.join(", ")
            }
        };
        match change {
            OverlayChange::Keep => {
                if let Some(o) = self.reload.overlay.as_mut() {
                    o.groups = groups.to_vec();
                }
            }
            OverlayChange::Apply(path) => {
                let message = match self.reload.overlay.take() {
                    Some(old) if old.path != *path => format!(
                        "overlay {path} applied, in place of {}: {}",
                        old.path,
                        names(groups)
                    ),
                    _ => format!("overlay {path} applied: {}", names(groups)),
                };
                cx.audit(LogLevel::Info, message);
                self.reload.overlay = Some(AppliedOverlay {
                    path: path.clone(),
                    since: cx.now,
                    groups: groups.to_vec(),
                });
            }
            OverlayChange::Remove => {
                if let Some(old) = self.reload.overlay.take() {
                    cx.audit(
                        LogLevel::Info,
                        format!("overlay {} removed: {}", old.path, names(&old.groups)),
                    );
                }
            }
        }
    }

    /// Ends the reload in progress and starts the queued one, if any.
    fn finish_reload(&mut self, ok: bool, message: &str, cx: &mut Cx<'_>) {
        let Some(run) = self.reload.run.take() else {
            return;
        };
        cx.log(
            if ok { LogLevel::Info } else { LogLevel::Error },
            format!("reload {}: {message}", run.id),
            None,
        );
        reply_all(&run.replies, ok, message, cx);
        if self.state == AppState::Running {
            if let Some(req) = self.reload.queued.take() {
                self.start_reload(req, cx);
            }
        }
    }

    /// Spec §9 item 5: shutdown abandons the remaining steps and drops a
    /// queued reload.
    pub(crate) fn abandon_reload(&mut self, cx: &mut Cx<'_>) {
        let message = "reload abandoned: shutdown";
        if let Some(run) = self.reload.run.take() {
            cx.log(
                LogLevel::Warning,
                format!("reload {}: abandoned: shutdown", run.id),
                None,
            );
            reply_all(&run.replies, false, message, cx);
        }
        if let Some(q) = self.reload.queued.take() {
            reply_all(&q.replies, false, message, cx);
        }
        for s in self.slots.values_mut() {
            s.reload_roll = false;
        }
    }

    // -------------------------------------------------- loading and diffing

    /// Answer to [`Effect::LoadConfig`]: diff, reject or begin.
    pub(crate) fn on_config_loaded(
        &mut self,
        reload: u64,
        result: Result<Box<Loaded>, LoadFailure>,
        cx: &mut Cx<'_>,
    ) {
        let waiting = self
            .reload
            .run
            .as_ref()
            .is_some_and(|r| r.id == reload && r.phase == Phase::Loading);
        if !waiting {
            return;
        }
        let loaded = match result {
            Ok(l) => l,
            Err(f) => {
                // C-7: nothing changes; the errors go to the log and the
                // sender.
                for m in &f.messages {
                    cx.log(LogLevel::Error, format!("reload: {m}"), None);
                }
                let message = format!(
                    "rejected, nothing changed: the configuration has errors: {}",
                    f.messages.join("; ")
                );
                return self.finish_reload(false, &message, cx);
            }
        };
        let scope = self
            .reload
            .run
            .as_ref()
            .map_or(Scope::All, |r| r.scope.clone());
        let new = loaded.image();
        let full = diff(&self.image(), &new);
        let d = match &scope {
            Scope::All => {
                if let Some(why) = full.rejection() {
                    return self.finish_reload(
                        false,
                        &format!("rejected, nothing changed: {why}"),
                        cx,
                    );
                }
                full
            }
            Scope::Groups(names) => {
                if let Err(why) = self.check_scoped(names, &full, &new) {
                    return self.finish_reload(
                        false,
                        &format!("rejected, nothing changed: {why}"),
                        cx,
                    );
                }
                full.restrict(names)
            }
        };
        if d.is_empty() {
            if scope == Scope::All {
                self.install_app_level(&loaded, cx);
            }
            if let Some(change) = self.reload.run.as_ref().map(|r| r.overlay.clone()) {
                self.settle_overlay(&change, &loaded.overlay_groups, cx);
            }
            return self.finish_reload(true, "done: nothing changed", cx);
        }
        // What must exist before the new definitions are installed
        // (C-7d): added objects, and control queues of groups that get one.
        let pid = cx.host.pid();
        let wanted = Self::object_set(&loaded, pid);
        let mut objects = Vec::new();
        for (name, c) in &d.objects {
            if *c == ObjectChange::New {
                if let Some(p) = loaded.objects.iter().find(|p| p.name == *name) {
                    objects.push(p.clone());
                }
            }
        }
        let touched = |g: &str| {
            matches!(
                d.group(g),
                Some(GroupChange::New | GroupChange::Changed { .. })
            )
        };
        let group_controls: Vec<(String, String)> = wanted
            .group_controls
            .iter()
            .filter(|(g, _)| touched(g))
            .filter(|(g, _)| !self.objects.group_controls.iter().any(|(h, _)| h == g))
            .cloned()
            .collect();
        let doomed: Vec<String> = d
            .objects_that_are(&ObjectChange::Removed)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let added = (!objects.is_empty() || !group_controls.is_empty()).then(|| {
            Arc::new(ObjectSet {
                control: self.objects.control.clone(),
                control_depth: self.objects.control_depth,
                group_controls,
                objects,
            })
        });
        let Some(run) = self.reload.run.as_mut() else {
            return;
        };
        cx.log(
            LogLevel::Info,
            format!("reload {}: {}", run.id, d.summary()),
            None,
        );
        run.loaded = Some(loaded);
        run.diff = d;
        run.doomed = doomed;
        run.added = added.clone();
        match added {
            Some(objects) if cfg!(mutant = "objects_after_install") => {
                run.late_objects = true;
                cx.fx.push(Effect::AddObjects { reload, objects });
                self.begin_reload(cx);
            }
            Some(objects) => {
                run.phase = Phase::Creating;
                cx.fx.push(Effect::AddObjects { reload, objects });
            }
            None => self.begin_reload(cx),
        }
    }

    /// `reload <group>` touches nothing but the named groups, so what
    /// they need must be there already.
    fn check_scoped(
        &self,
        names: &BTreeSet<String>,
        full: &Diff,
        new: &ConfigImage,
    ) -> Result<(), String> {
        for name in names {
            let Some(change) = full.group(name) else {
                return Err(format!(
                    "no group `{name}` in the running application or in the configuration"
                ));
            };
            if !matches!(change, GroupChange::New | GroupChange::Changed { .. }) {
                continue;
            }
            let Some(entry) = new.groups.iter().find(|g| g.image.name == *name) else {
                continue;
            };
            for o in &entry.image.uses {
                let exists = self.objects.objects.iter().any(|p| p.name == *o);
                let same = !matches!(
                    full.objects.iter().find(|(n, _)| n == o),
                    Some((_, ObjectChange::Changed(_)))
                );
                if !exists || !same {
                    return Err(format!(
                        "group `{name}` uses object `{o}`, which is new or changed in the \
                         configuration; `reload {name}` applies only the group, so reload \
                         everything instead"
                    ));
                }
            }
            if let Some(stage) = &entry.image.stage {
                if !self
                    .stages
                    .iter()
                    .any(|s| s.name.as_deref() == Some(stage.as_str()))
                {
                    return Err(format!(
                        "group `{name}` is in stage `{stage}`, which is new in the \
                         configuration; reload everything instead"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Answer to [`Effect::AddObjects`].
    pub(crate) fn on_objects_added(
        &mut self,
        reload: u64,
        result: Result<(), ObjectFailure>,
        cx: &mut Cx<'_>,
    ) {
        let Some(run) = self.reload.run.as_mut().filter(|r| r.id == reload) else {
            return;
        };
        let late = std::mem::take(&mut run.late_objects);
        if !late && run.phase != Phase::Creating {
            return;
        }
        match result {
            Err(f) => {
                let message = format!(
                    "failed, nothing changed: creating object `{}`: {}",
                    f.name, f.message
                );
                self.finish_reload(false, &message, cx);
            }
            Ok(()) if late => self.adopt_objects(),
            Ok(()) => self.begin_reload(cx),
        }
    }

    /// The added objects exist: they are part of the application.
    fn adopt_objects(&mut self) {
        let Some(added) = self.reload.run.as_mut().and_then(|r| r.added.take()) else {
            return;
        };
        let set = Arc::make_mut(&mut self.objects);
        set.objects.extend(added.objects.iter().cloned());
        set.group_controls
            .extend(added.group_controls.iter().cloned());
    }

    // ------------------------------------------------------ the model steps

    /// The model's `beginReload`: the added objects exist; install the
    /// new definitions of the kept groups (spec §9 item 5). From here on
    /// any launch of a kept group's slot uses the new definition.
    fn begin_reload(&mut self, cx: &mut Cx<'_>) {
        if !cfg!(mutant = "objects_after_install") {
            self.adopt_objects();
        }
        let Some(mut run) = self.reload.run.take() else {
            return;
        };
        self.reload.applied = self.reload.applied.saturating_add(1);
        if let Some(loaded) = run.loaded.as_deref() {
            self.settle_overlay(&run.overlay, &loaded.overlay_groups, cx);
            if run.scope == Scope::All {
                self.install_app_level(loaded, cx);
            }
            for (name, change) in &run.diff.groups {
                match change {
                    GroupChange::Changed { .. } => self.install_changed(name, loaded),
                    GroupChange::Scaled { to, .. } => {
                        if let Some(g) = self.group_by_name(name).and_then(|i| self.group_rt_mut(i))
                        {
                            g.plan.instances = *to;
                            g.plan.instances_known = true;
                        }
                    }
                    GroupChange::New | GroupChange::Removed | GroupChange::Untouched => {}
                }
            }
        }
        // The target: what the application is once this has settled.
        let mut target = self.reload.target.take().unwrap_or_else(|| Target {
            groups: self
                .groups
                .iter()
                .filter(|g| g.installed)
                .map(|g| g.name.clone())
                .collect(),
            objects: self
                .objects
                .objects
                .iter()
                .map(|o| o.name.clone())
                .filter(|o| {
                    run.added
                        .as_ref()
                        .is_none_or(|a| !a.objects.iter().any(|p| p.name == *o))
                })
                .collect(),
        });
        for (name, change) in &run.diff.groups {
            match change {
                GroupChange::New => {
                    target.groups.insert(name.clone());
                }
                GroupChange::Removed => {
                    target.groups.remove(name);
                }
                _ => {}
            }
        }
        for (name, change) in &run.diff.objects {
            match change {
                ObjectChange::New => {
                    target.objects.insert(name.clone());
                }
                ObjectChange::Removed => {
                    target.objects.remove(name);
                }
                _ => {}
            }
        }
        self.reload.target = Some(target);
        for s in self.slots.values_mut() {
            s.reload_roll = false;
        }
        run.phase = Phase::Remove;
        self.reload.run = Some(run);
        self.review_needed = true;
    }

    /// Installs the new definition of a kept group. Its slots keep their
    /// indices and their pinned values, except the values of variables
    /// whose own definition changed (C-7c, spec §9 step 4.3).
    fn install_changed(&mut self, name: &str, loaded: &Loaded) {
        let Some(gi) = self.group_by_name(name) else {
            return;
        };
        let Some(new_gid) = loaded.app.group_by_name(name).map(|g| g.id) else {
            return;
        };
        let Some(old) = self.group_rt(gi) else { return };
        let Some(mut fresh) = GroupRt::of(loaded, new_gid, old.stage) else {
            return;
        };
        fresh.slots.clone_from(&old.slots);
        fresh.next_index = old.next_index;
        fresh.ready = old.ready;
        fresh.failed = old.failed;
        let mut moved = Vec::new();
        {
            let mut was = Deps::new(&old.app);
            let mut now = Deps::new(&loaded.app);
            for id in &old.slots {
                let Some(s) = self.slots.get(id) else {
                    continue;
                };
                let Some(scope) = s.scope else { continue };
                let mut keep = Vec::new();
                for (site, var, _) in old.scopes.pins(scope) {
                    let same = site_label(&old.app, site)
                        .and_then(|l| site_by_label(&loaded.app, &l))
                        .filter(|to| match (was.deep(site, var), now.deep(*to, var)) {
                            (Some(a), Some(b)) => a.hash == b.hash,
                            _ => false,
                        });
                    if let Some(to) = same {
                        keep.push(((site, var.to_owned()), (to, var.to_owned())));
                    }
                }
                let new_scope =
                    fresh
                        .scopes
                        .migrate_instance(new_gid, s.index, &old.scopes, scope, |k| {
                            keep.iter()
                                .find(|(from, _)| from == k)
                                .map(|(_, to)| to.clone())
                        });
                moved.push((*id, new_scope));
            }
        }
        for (id, scope) in moved {
            if let Some(s) = self.slots.get_mut(&id) {
                s.scope = scope;
                // The next launch renders the new definition.
                s.replan = true;
            }
        }
        if let Some(g) = self.group_rt_mut(gi) {
            *g = fresh;
        }
    }

    /// Application-level settings of the new configuration (a full
    /// reload only): hooks, jobs, watches, the finish condition, the
    /// parallelism limit. Settings the runtime reads once at startup
    /// (logging, the health endpoint, the pid file, the lock, the control
    /// queue depth) take effect at the next start; a difference is logged.
    fn install_app_level(&mut self, loaded: &Loaded, cx: &mut Cx<'_>) {
        let (old, new) = (&self.app_plan, &loaded.app_plan);
        let startup_only = old.log_level != new.log_level
            || old.log_output != new.log_output
            || old.log_path != new.log_path
            || old.log_format != new.log_format
            || old.health_address != new.health_address
            || old.health_port != new.health_port
            || old.detail_address != new.detail_address
            || old.pid_file != new.pid_file
            || old.lock != new.lock
            || old.control_depth != new.control_depth;
        if startup_only {
            cx.log(
                LogLevel::Warning,
                "reload: changes to [app.logging], [app.health], [app.lock], pid_file or the \
                 control queue depth take effect at the next start"
                    .to_owned(),
                None,
            );
        }
        let jobs_changed = old.jobs != new.jobs;
        let watches_changed = old.watches != new.watches;
        self.app = Arc::clone(&loaded.app);
        self.app_plan = loaded.app_plan.clone();
        self.base = loaded.scopes.clone();
        self.draws = loaded.draws.clone();
        self.parallel = self.app_plan.parallel.max(1);
        self.hook_rt = vec![HookRt::default(); self.app.on_event.len()];
        self.install_hooks();
        if jobs_changed && self.state == AppState::Running {
            self.replace_jobs(cx);
        }
        if watches_changed && self.state == AppState::Running {
            if !self.watches.is_empty() {
                cx.fx.push(Effect::StopWatches);
            }
            self.watches = Arc::from(self.app_plan.watches.clone());
            self.watch_rt = vec![WatchRt::default(); self.watches.len()];
            if !self.watches.is_empty() {
                cx.fx.push(Effect::StartWatches(Arc::clone(&self.watches)));
            }
        }
    }

    /// The stage order of the configuration in force, for later
    /// shutdowns (C-7e): every slot is put in its group's stage.
    fn rebuild_stages(&mut self) {
        let mut stages: Vec<StageRt> = self
            .app
            .stages
            .iter()
            .map(|s| StageRt {
                name: Some(s.name.clone()),
                ..StageRt::default()
            })
            .collect();
        let nstages = stages.len();
        stages.push(StageRt::default());
        for g in &mut self.groups {
            g.stage = g
                .image
                .stage
                .as_ref()
                .and_then(|n| stages.iter().position(|s| s.name.as_ref() == Some(n)))
                .unwrap_or(nstages);
            g.tool = g.image.stage.is_none();
        }
        for s in self.slots.values_mut() {
            let stage = usize::try_from(s.group.0)
                .ok()
                .and_then(|i| self.groups.get(i))
                .map_or(nstages, |g| g.stage);
            s.stage = stage;
            if let Some(st) = stages.get_mut(stage) {
                st.slots.push(s.id);
                if s.state == SlotState::Ready {
                    st.ready = st.ready.saturating_add(1);
                }
                if matches!(s.state, SlotState::Stopped | SlotState::Detached) {
                    st.stopped = st.stopped.saturating_add(1);
                }
            }
        }
        self.stages = stages;
        self.nstages = nstages;
        if self.state == AppState::Running {
            self.stage = nstages.saturating_sub(1);
        }
    }

    /// The model's `stopSlot`, for the reload's own stops: `after` is
    /// `Launch` (rolling restart) or `Delete` (removed group, scale-down).
    fn reload_stop_slot(&mut self, id: SlotId, after: After, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get(&id) else { return };
        let (state, group, index) = (s.state, s.group, s.index);
        if after == After::Delete {
            // Ghost (`deletedKept`): is this a slot the target keeps?
            let kept = self.group_rt(group).is_some_and(|g| {
                let rank = g
                    .slots
                    .iter()
                    .filter_map(|x| self.slots.get(x))
                    .filter(|x| x.index < index)
                    .count();
                g.installed && u32::try_from(rank).is_ok_and(|r| r < g.plan.instances)
            });
            self.ghost.deleted_kept |= kept;
        }
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        if after == After::Delete {
            s.intent = Intent::Removing;
        }
        if state == SlotState::Ready || state.is_start_path() {
            s.after = after;
            s.restart_seq = after == After::Launch;
            self.set_state(id, SlotState::Stopping, cx);
            self.drive_stop(id, cx);
        } else if state == SlotState::Stopping {
            s.after = after;
        } else if after == After::Delete {
            // Backoff (its timer dies with the slot), stopped, exited,
            // failed, never launched, or unkillable.
            s.backoff_epoch = 0;
            self.delete_slot(id, cx);
        }
    }

    fn slot_display(&self, id: SlotId) -> &'static str {
        self.slots.get(&id).map_or("absent", |s| s.state.display())
    }

    /// False for a slot the configuration being applied no longer has:
    /// its group was removed, or the reload lowers the group's count
    /// below it and has not come to scaling yet. Such a slot is not
    /// started again when its backoff ends (`backoffFire` of the model).
    pub(crate) fn slot_belongs(&self, id: SlotId) -> bool {
        let Some(s) = self.slots.get(&id) else {
            return false;
        };
        let Some(g) = self.group_rt(s.group) else {
            return false;
        };
        if !g.installed {
            return false;
        }
        let scaling = self.reload.run.as_ref().is_some_and(|r| {
            matches!(
                r.phase,
                Phase::Remove | Phase::Removing | Phase::Roll | Phase::Scale
            ) && matches!(
                r.diff.group(&g.name),
                Some(GroupChange::Changed { .. } | GroupChange::Scaled { .. })
            )
        });
        if !scaling {
            return true;
        }
        let rank = g
            .slots
            .iter()
            .filter_map(|x| self.slots.get(x))
            .filter(|x| x.intent != Intent::Removing && x.index < s.index)
            .count();
        u32::try_from(rank).is_ok_and(|r| r < g.plan.instances)
    }

    /// Slots running a definition older than the installed one.
    pub(crate) fn stale(&self, g: &GroupRt) -> Vec<SlotId> {
        g.slots
            .iter()
            .copied()
            .filter(|id| {
                self.slots.get(id).is_some_and(|s| {
                    matches!(s.state.display(), "starting" | "ready") && s.def_ver != g.def_ver
                })
            })
            .collect()
    }

    /// Slots of the group's current batch that are still on their way.
    pub(crate) fn active_roll(&self, g: &GroupRt) -> usize {
        g.slots
            .iter()
            .filter_map(|id| self.slots.get(id))
            .filter(|s| s.reload_roll && matches!(s.state.display(), "stopping" | "starting"))
            .count()
    }

    /// `effBatch(g)`.
    pub(crate) fn eff_batch(g: &GroupRt) -> u32 {
        Self::eff_batch_of(g, u32::try_from(g.slots.len()).unwrap_or(u32::MAX))
    }

    /// `effBatch(g)` for a group with `existing` slots.
    pub(crate) fn eff_batch_of(g: &GroupRt, existing: u32) -> u32 {
        let min_ready = match g.plan.critical {
            CriticalPlan::MinReady(n) => n,
            _ => 0,
        };
        effective_batch(g.plan.batch, existing, min_ready)
    }

    fn phase_is(&self, phase: Phase) -> bool {
        self.reload.run.as_ref().is_some_and(|r| r.phase == phase)
    }

    fn set_phase(&mut self, phase: Phase) {
        if let Some(r) = self.reload.run.as_mut() {
            r.phase = phase;
        }
    }

    /// The ready slots of a group a rolling restart may take next, in
    /// index order.
    fn roll_candidates(&self, g: &GroupRt) -> Vec<(u32, SlotId)> {
        let mut cand: Vec<(u32, SlotId)> = self
            .stale(g)
            .into_iter()
            .filter_map(|id| self.slots.get(&id))
            .filter(|s| s.state == SlotState::Ready)
            .map(|s| (s.index, s.id))
            .collect();
        cand.sort_unstable();
        cand
    }

    pub(crate) fn can_roll_step(&self, gi: GroupId) -> bool {
        let Some(g) = self.group_rt(gi) else {
            return false;
        };
        self.phase_is(Phase::Roll)
            && g.installed
            && self.active_roll(g) == 0
            && !self.roll_candidates(g).is_empty()
            // A `restart` of the group in batches has the floor.
            && !self.command_rolling(gi)
    }

    /// The model's `rollStep(g)`: restart the next batch in place (P-9c).
    fn roll_step(&mut self, gi: GroupId, pick: Option<&[u32]>, cx: &mut Cx<'_>) -> bool {
        let Some(g) = self.group_rt(gi) else {
            return false;
        };
        let cand = self.roll_candidates(g);
        let k = usize::try_from(Self::eff_batch(g))
            .unwrap_or(usize::MAX)
            .min(cand.len());
        let batch: Vec<SlotId> = match pick {
            None => cand.iter().take(k).map(|(_, id)| *id).collect(),
            Some(indices) => {
                let chosen: Vec<SlotId> = cand
                    .iter()
                    .filter(|(i, _)| indices.contains(i))
                    .map(|(_, id)| *id)
                    .collect();
                if chosen.len() != k || indices.len() != k {
                    return false;
                }
                chosen
            }
        };
        let slots = g.slots.clone();
        self.ghost
            .roll_of
            .insert(gi, u32::try_from(slots.len()).unwrap_or(u32::MAX));
        for id in slots {
            if let Some(s) = self.slots.get_mut(&id) {
                s.reload_roll = false;
            }
        }
        for id in batch {
            if cfg!(mutant = "roll_deletes_slots") {
                self.reload_stop_slot(id, After::Delete, cx);
                continue;
            }
            self.reload_stop_slot(id, After::Launch, cx);
            if let Some(s) = self.slots.get_mut(&id) {
                s.reload_roll = true;
            }
        }
        self.review_needed = true;
        true
    }

    pub(crate) fn can_roll_done(&self) -> bool {
        self.phase_is(Phase::Roll)
            && self
                .groups
                .iter()
                .filter(|g| g.installed)
                .all(|g| self.stale(g).is_empty() && self.active_roll(g) == 0)
    }

    /// The model's `rollDone`.
    fn roll_done(&mut self) {
        self.ghost.roll_of.clear();
        for s in self.slots.values_mut() {
            s.reload_roll = false;
        }
        self.set_phase(Phase::Scale);
        self.review_needed = true;
    }

    /// Stops what is left of the removed groups: tool groups first, then
    /// in reverse stage order (spec §9 step 4.2), one stage at a time.
    fn remove_next_rank(&mut self, cx: &mut Cx<'_>) -> bool {
        let top = self
            .groups
            .iter()
            .filter(|g| !g.installed && !g.slots.is_empty())
            .map(|g| g.stage)
            .max();
        let Some(top) = top else { return false };
        let ids: Vec<SlotId> = self
            .groups
            .iter()
            .filter(|g| !g.installed && g.stage == top)
            .flat_map(|g| g.slots.iter().copied())
            .filter(|id| {
                self.slots
                    .get(id)
                    .is_some_and(|s| !(s.state == SlotState::Stopping && s.after == After::Delete))
            })
            .collect();
        let acted = !ids.is_empty();
        for id in ids {
            self.reload_stop_slot(id, After::Delete, cx);
        }
        acted
    }

    /// The model's `reloadRemove`: removed groups are no longer installed
    /// and their slots are stopped and deleted. They are never relaunched.
    fn reload_remove(&mut self, cx: &mut Cx<'_>) {
        let removed: Vec<String> = self.reload.run.as_ref().map_or_else(Vec::new, |r| {
            r.diff
                .groups
                .iter()
                .filter(|(_, c)| *c == GroupChange::Removed)
                .map(|(n, _)| n.clone())
                .collect()
        });
        for name in removed {
            if let Some(g) = self.group_by_name(&name).and_then(|i| self.group_rt_mut(i)) {
                g.installed = false;
            }
        }
        self.remove_next_rank(cx);
        self.set_phase(Phase::Removing);
    }

    pub(crate) fn can_remove_done(&self) -> bool {
        self.phase_is(Phase::Removing)
            && (cfg!(mutant = "roll_before_removed_exit")
                || self
                    .groups
                    .iter()
                    .all(|g| g.installed || g.slots.is_empty()))
    }

    /// The model's `removeDone`. The new stage order is installed here:
    /// no slot of a removed group is left to place.
    fn remove_done(&mut self) {
        self.rebuild_stages();
        self.set_phase(Phase::Roll);
    }

    /// The model's `reloadScale` (S-9): start missing slots and delete
    /// surplus ones of the groups whose count the reload changes.
    fn reload_scale(&mut self, cx: &mut Cx<'_>) {
        let names: Vec<String> = self.reload.run.as_ref().map_or_else(Vec::new, |r| {
            r.diff
                .groups
                .iter()
                .filter(|(_, c)| {
                    matches!(c, GroupChange::Changed { .. } | GroupChange::Scaled { .. })
                })
                .map(|(n, _)| n.clone())
                .collect()
        });
        for name in names {
            let Some(gi) = self.group_by_name(&name) else {
                continue;
            };
            let Some(g) = self.group_rt(gi) else { continue };
            let wanted = usize::try_from(g.plan.instances).unwrap_or(usize::MAX);
            let mut live: Vec<(u32, SlotId)> = g
                .slots
                .iter()
                .filter_map(|id| self.slots.get(id))
                .filter(|s| s.intent != Intent::Removing)
                .map(|s| (s.index, s.id))
                .collect();
            live.sort_unstable();
            if live.len() < wanted {
                for _ in live.len()..wanted {
                    if let Some(id) = self.create_slot(gi) {
                        self.launch(id, cx);
                    }
                }
            } else {
                for (_, id) in live.into_iter().skip(wanted) {
                    self.reload_stop_slot(id, After::Delete, cx);
                }
            }
        }
        self.set_phase(Phase::Add);
    }

    /// The model's `reloadAdd`: install the added groups and start them,
    /// in stage order (spec §9 step 4.5, C-7e).
    fn reload_add(&mut self, cx: &mut Cx<'_>) {
        let Some(mut run) = self.reload.run.take() else {
            return;
        };
        let nstages = self.nstages;
        let mut by_stage: Vec<(usize, Vec<SlotId>)> = Vec::new();
        if let Some(loaded) = run.loaded.as_deref() {
            for (name, change) in &run.diff.groups {
                if *change != GroupChange::New {
                    continue;
                }
                let Some(gid) = loaded.app.group_by_name(name).map(|g| g.id) else {
                    continue;
                };
                let Some(mut fresh) = GroupRt::of(loaded, gid, nstages) else {
                    continue;
                };
                fresh.stage = fresh
                    .image
                    .stage
                    .as_ref()
                    .and_then(|n| self.stages.iter().position(|s| s.name.as_ref() == Some(n)))
                    .unwrap_or(nstages);
                // A group that was removed earlier keeps its place, and
                // its slot indices are not handed out again.
                let place = self
                    .groups
                    .iter()
                    .position(|g| g.name == *name && g.slots.is_empty());
                let gi = match place {
                    Some(i) => {
                        if let Some(g) = self.groups.get_mut(i) {
                            fresh.next_index = g.next_index;
                            *g = fresh;
                        }
                        i
                    }
                    None => {
                        self.groups.push(fresh);
                        self.groups.len().saturating_sub(1)
                    }
                };
                let gi = GroupId(u32::try_from(gi).unwrap_or(u32::MAX));
                let Some(g) = self.group_rt(gi) else { continue };
                let (stage, n) = (g.stage, g.plan.instances);
                let mut ids = Vec::new();
                for _ in 0..n {
                    if let Some(id) = self.create_slot(gi) {
                        ids.push(id);
                    }
                }
                match by_stage.iter_mut().find(|(s, _)| *s == stage) {
                    Some((_, list)) => list.extend(ids),
                    None => by_stage.push((stage, ids)),
                }
            }
        }
        by_stage.sort_by_key(|(s, _)| *s);
        run.waves = by_stage.into_iter().map(|(_, ids)| ids).collect();
        run.loaded = None;
        run.phase = Phase::Destroy;
        self.reload.run = Some(run);
        // Control queues nothing is entitled to any more.
        let wanted: Vec<String> = self
            .groups
            .iter()
            .filter(|g| g.installed && g.def().is_some_and(|d| d.control.is_some()))
            .map(|g| g.name.clone())
            .collect();
        let gone: Vec<(String, String)> = self
            .objects
            .group_controls
            .iter()
            .filter(|(g, _)| !wanted.contains(g))
            .cloned()
            .collect();
        if !gone.is_empty() {
            let set = Arc::make_mut(&mut self.objects);
            set.group_controls.retain(|c| !gone.contains(c));
            cx.fx.push(Effect::RemoveObjects(Arc::new(ObjectSet {
                control: self.objects.control.clone(),
                control_depth: self.objects.control_depth,
                group_controls: gone,
                objects: Vec::new(),
            })));
        }
        self.next_wave(cx);
        self.review_needed = true;
    }

    fn can_next_wave(&self) -> bool {
        self.reload.run.as_ref().is_some_and(|r| {
            r.phase == Phase::Destroy
                && !r.waves.is_empty()
                && r.last_wave
                    .iter()
                    .all(|id| !matches!(self.slot_display(*id), "starting" | "stopping"))
        })
    }

    /// Starts the added groups of the next stage.
    fn next_wave(&mut self, cx: &mut Cx<'_>) {
        let Some(ids) = self.reload.run.as_mut().and_then(|r| r.waves.pop_front()) else {
            return;
        };
        for id in &ids {
            self.launch(*id, cx);
        }
        if let Some(r) = self.reload.run.as_mut() {
            r.last_wave = ids;
        }
    }

    /// The removed objects that nothing uses any more: no installed
    /// definition and no live process, including one that is still being
    /// stopped with an older definition (C-7d).
    pub(crate) fn destroyable(&self) -> Vec<String> {
        let Some(run) = self
            .reload
            .run
            .as_ref()
            .filter(|r| r.phase == Phase::Destroy)
        else {
            return Vec::new();
        };
        run.doomed
            .iter()
            .filter(|o| self.objects.objects.iter().any(|p| p.name == **o))
            .filter(|o| {
                !self
                    .groups
                    .iter()
                    .any(|g| g.installed && g.uses.contains(*o))
            })
            .filter(|o| {
                cfg!(mutant = "destroy_ignores_live")
                    || !(self.live_uses().any(|(_, u)| u.contains(*o))
                        || self
                            .slots
                            .values()
                            .any(|s| s.task == Task::Launch && s.uses.contains(*o)))
            })
            .cloned()
            .collect()
    }

    /// The processes the core still counts as live, with the objects
    /// they use. One that survived SIGKILL and was given up on (P-10b)
    /// is not among them.
    pub(crate) fn live_uses(
        &self,
    ) -> impl Iterator<Item = (&(SlotId, crate::event::Gen), &Arc<BTreeSet<String>>)> {
        self.proc_uses.iter().filter(|((id, generation), _)| {
            // A slot deleted while its process could not be killed has
            // left the table.
            self.slots
                .get(id)
                .is_some_and(|s| !(s.state == SlotState::Detached && s.generation == *generation))
        })
    }

    /// The model's `destroyObj`.
    fn destroy_obj(&mut self, name: &str, cx: &mut Cx<'_>) {
        let set = Arc::make_mut(&mut self.objects);
        let Some(i) = set.objects.iter().position(|p| p.name == name) else {
            return;
        };
        let plan = set.objects.remove(i);
        cx.log(
            LogLevel::Info,
            format!("reload: object `{name}` is no longer used: destroying it"),
            None,
        );
        cx.fx.push(Effect::RemoveObjects(Arc::new(ObjectSet {
            control: self.objects.control.clone(),
            control_depth: self.objects.control_depth,
            group_controls: Vec::new(),
            objects: vec![plan],
        })));
    }

    /// A reload is complete only once removed objects are gone and every
    /// slot it started or restarted is ready, backing off or failed
    /// (C-7g): a queued reload, and the reply, see the result.
    pub(crate) fn can_destroy_done(&self) -> bool {
        let Some(run) = self
            .reload
            .run
            .as_ref()
            .filter(|r| r.phase == Phase::Destroy)
        else {
            return false;
        };
        let objects_gone = !run
            .doomed
            .iter()
            .any(|o| self.objects.objects.iter().any(|p| p.name == *o));
        let settled = cfg!(mutant = "reload_done_early")
            || (run.waves.is_empty()
                && self.slots.values().all(|s| {
                    s.state.display() != "starting"
                        // Being restarted, or a failed start on its
                        // way to backoff.
                        && !(s.state == SlotState::Stopping
                            && matches!(s.after, After::Launch | After::Backoff))
                }));
        objects_gone && settled
    }

    /// The model's `destroyDone`.
    fn destroy_done(&mut self, cx: &mut Cx<'_>) {
        let summary = self
            .reload
            .run
            .as_ref()
            .map(|r| r.diff.summary())
            .unwrap_or_default();
        let count = |f: fn(SlotState) -> bool| self.slots.values().filter(|s| f(s.state)).count();
        let backing_off = count(|s| matches!(s, SlotState::Backoff { .. }));
        let failed = count(|s| s == SlotState::Failed);
        let mut message = format!("done: {summary}");
        if backing_off > 0 {
            message.push_str(&format!("; {backing_off} instance(s) backing off"));
        }
        if failed > 0 {
            message.push_str(&format!("; {failed} instance(s) failed"));
        }
        self.finish_reload(true, &message, cx);
    }

    /// Runs the next enabled step of the reload, if there is one.
    pub(crate) fn advance_reload(&mut self, cx: &mut Cx<'_>) -> bool {
        let Some(phase) = self.reload.run.as_ref().map(|r| r.phase) else {
            return false;
        };
        match phase {
            Phase::Loading | Phase::Creating => false,
            Phase::Remove => {
                self.reload_remove(cx);
                true
            }
            Phase::Removing => {
                let acted = self.remove_next_rank(cx);
                if self.can_remove_done() {
                    self.remove_done();
                    true
                } else {
                    acted
                }
            }
            Phase::Roll => {
                let mut acted = false;
                for i in 0..self.groups.len() {
                    let gi = GroupId(u32::try_from(i).unwrap_or(u32::MAX));
                    if self.can_roll_step(gi) {
                        acted |= self.roll_step(gi, None, cx);
                    }
                }
                if !acted && self.can_roll_done() {
                    self.roll_done();
                    acted = true;
                }
                acted
            }
            Phase::Scale => {
                self.reload_scale(cx);
                true
            }
            Phase::Add => {
                self.reload_add(cx);
                true
            }
            Phase::Destroy => {
                if self.can_next_wave() {
                    self.next_wave(cx);
                    return true;
                }
                let gone = self.destroyable();
                if !gone.is_empty() {
                    for o in gone {
                        self.destroy_obj(&o, cx);
                    }
                    return true;
                }
                if self.can_destroy_done() {
                    self.destroy_done(cx);
                    return true;
                }
                false
            }
        }
    }

    /// True if a step of the reload is enabled, or the runtime owes it an
    /// answer.
    pub(crate) fn reload_can_act(&self) -> bool {
        let Some(run) = self.reload.run.as_ref() else {
            return false;
        };
        match run.phase {
            Phase::Loading | Phase::Creating | Phase::Remove | Phase::Scale | Phase::Add => true,
            Phase::Removing => self.can_remove_done(),
            Phase::Roll => {
                self.can_roll_done()
                    || (0..self.groups.len())
                        .any(|i| self.can_roll_step(GroupId(u32::try_from(i).unwrap_or(u32::MAX))))
            }
            Phase::Destroy => {
                self.can_next_wave() || !self.destroyable().is_empty() || self.can_destroy_done()
            }
        }
    }

    // ------------------------------------------------- one step at a time

    /// True if the model step is enabled.
    #[doc(hidden)]
    #[must_use]
    pub fn reload_enabled(&self, step: &ReloadStep) -> bool {
        match step {
            ReloadStep::Remove => self.phase_is(Phase::Remove),
            ReloadStep::RemoveDone => self.can_remove_done(),
            ReloadStep::Roll { group, .. } => self
                .group_by_name(group)
                .is_some_and(|gi| self.can_roll_step(gi)),
            ReloadStep::RollDone => self.can_roll_done(),
            ReloadStep::Scale => self.phase_is(Phase::Scale),
            ReloadStep::Add => self.phase_is(Phase::Add),
            ReloadStep::DestroyObj(o) => self.destroyable().contains(o),
            ReloadStep::DestroyDone => self.can_destroy_done(),
        }
    }

    /// Runs one step of the reload, if it is enabled. For the
    /// conformance tests.
    #[doc(hidden)]
    pub fn step_reload(
        &mut self,
        now: crate::event::Time,
        step: &ReloadStep,
        host: &dyn crate::host::Host,
    ) -> Option<Vec<Effect>> {
        if !self.reload_enabled(step) {
            return None;
        }
        let mut cx = Cx {
            now,
            host,
            fx: Vec::new(),
        };
        self.dirty.clear();
        match step {
            ReloadStep::Remove => self.reload_remove(&mut cx),
            ReloadStep::RemoveDone => self.remove_done(),
            ReloadStep::Roll { group, batch } => {
                let gi = self.group_by_name(group)?;
                if !self.roll_step(gi, batch.as_deref(), &mut cx) {
                    return None;
                }
            }
            ReloadStep::RollDone => self.roll_done(),
            ReloadStep::Scale => self.reload_scale(&mut cx),
            ReloadStep::Add => self.reload_add(&mut cx),
            ReloadStep::DestroyObj(o) => self.destroy_obj(o, &mut cx),
            ReloadStep::DestroyDone => self.destroy_done(&mut cx),
        }
        self.post_step(&mut cx);
        Some(cx.fx)
    }
}
