//! Semantic checks (spec §14.3 steps 3 to 10): structure, the use of
//! every variable, and a dry run that renders every template.

use std::collections::HashMap;

use indexmap::IndexMap;

use super::vars::{FoundRef, lit_refs, lookup, tpl_refs};
use super::{Options, Resolved, ResolvedGroup};
use crate::diag::Origin;
use crate::host::{Host, ObjectProbe};
use crate::model::{
    Action, ActionKind, App, DefSite, DurField, EVENT_VARS, Group, IntField, LimitField, Limits,
    MapAccess, Num, ObjectSpec, Ownership, SizeField, Step, StepAction, Supervise, Text, WhenFull,
};
use crate::objects::{
    MAP_SIZE_UNIT, ObjectKind, ObjectOptions, control_queue_name, group_control_queue_name,
    physical_name_problem,
};
use crate::plan::{
    ActionPlan, ActionPlanKind, Collector, LatePlan, LaunchOptions, READ_ONLY_SETTING, StepPlan,
    StepPlanAction, app_plan, group_plan, late_plan, launch_plan, new_slot, object_plans,
    pin_scope,
};
use crate::raw::Cx;
use crate::vars::Level;
use crate::vars::builtins::{Builtin, ROOT};
use crate::vars::draws::Draws;
use crate::vars::eval::{Evaluator, Mode};
use crate::vars::scope::Scopes;
use crate::vars::secret::SecretSet;
use crate::vars::value::Rendered;

/// The built-in ready checks of a group's instances, as rendered (P-6d):
/// the first problem is reported, once for the group.
fn ready_checks(cx: &Cx<'_>, g: &Group, late: &[LatePlan]) {
    let Some(model) = &g.ready else { return };
    let problem = late
        .iter()
        .filter_map(|l| l.ready.as_ref())
        .find_map(crate::plan::ready_problem);
    if let Some((key, why)) = problem {
        let at = match key {
            "tcp" => model.tcp.as_ref(),
            "line" => model.line.as_ref(),
            _ => model.file.as_ref(),
        }
        .map_or(&g.at, |t| &t.at);
        cx.report("group::option", at, format!("ready.{key}: {why}"));
    }
}

/// Checks that need no evaluation: managed prerequisites, fan-out wiring,
/// read-only maps.
pub(super) fn structure(app: &App, cx: &Cx<'_>) {
    for g in &app.groups {
        if !g.managed {
            let need = |what: &str, at: &Origin| {
                cx.report(
                    "managed::required",
                    at,
                    format!("{what} needs `managed = true` on group `{}`", g.name),
                );
            };
            if g.ready.as_ref().is_some_and(|r| r.notify) {
                need("`ready.notify`", &g.at);
            }
            if g.liveness.is_some() {
                need("`liveness`", &g.at);
            }
            if let Some((_, t)) = g.settings.first() {
                need("`settings`", &t.at);
            }
            let restart = g
                .restart_seq
                .as_ref()
                .and_then(|r| r.steps.as_deref())
                .unwrap_or_default();
            for s in g.stop.iter().chain(restart) {
                if s.action == StepAction::Request {
                    need("a `request` step", &s.at);
                }
            }
        }
        if let Some(t) = g.ready.as_ref().and_then(|r| r.line.as_ref()) {
            if matches!(
                g.output,
                crate::model::Output::Null | crate::model::Output::Inherit
            ) {
                cx.report(
                    "group::option",
                    &t.at,
                    "ready.line: pinout reads no output of this group; \
                     use `output = \"log\"` or a file",
                );
            }
        }
        for ro in &g.read_only {
            let Some(o) = app.object(*ro) else { continue };
            if o.kind != ObjectKind::Map {
                cx.report(
                    "objects::use_kind",
                    &g.at,
                    format!("read_only: `{}` is not a map", o.name),
                );
            } else if !g.reads.contains(ro) {
                cx.report(
                    "group::option",
                    &g.at,
                    format!("read_only: `{}` must also be listed in `reads`", o.name),
                );
            } else if g.writes.contains(ro) {
                cx.report(
                    "group::option",
                    &g.at,
                    format!("read_only: `{}` is also in `writes`", o.name),
                );
            } else if g
                .control
                .iter()
                .flat_map(|c| c.maps.iter())
                .any(|(m, a)| m == ro && *a == MapAccess::ReadWrite)
            {
                cx.report(
                    "group::option",
                    &g.at,
                    format!("read_only: `{}` is `rw` in `control.maps`", o.name),
                );
            }
        }
        let clash = g.settings.iter().find(|(k, _)| *k == READ_ONLY_SETTING);
        if let Some((_, t)) = clash.filter(|_| g.managed && !g.read_only.is_empty()) {
            cx.report(
                "group::option",
                &t.at,
                format!(
                    "settings: `{READ_ONLY_SETTING}` is set by pinout from `read_only`; \
                     name this setting otherwise"
                ),
            );
        }
    }
    let name = |id| app.object(id).map_or("?", |o| o.name.as_str());
    for (i, f) in app.fanouts.iter().enumerate() {
        if f.to.contains(&f.from) {
            cx.report(
                "fanout::wiring",
                &f.at,
                format!("queue `{}` is both the source and an output", name(f.from)),
            );
        }
        for (j, out) in f.to.iter().enumerate() {
            if f.to.iter().take(j).any(|o| o == out) {
                cx.report(
                    "fanout::wiring",
                    &f.at,
                    format!("output `{}` is listed twice", name(*out)),
                );
            }
        }
        if app.fanouts.iter().take(i).any(|other| other.from == f.from) {
            cx.report(
                "fanout::wiring",
                &f.at,
                format!("queue `{}` already feeds another fan-out", name(f.from)),
            );
        }
        for g in &app.groups {
            for out in f.to.iter().filter(|o| g.writes.contains(o)) {
                cx.report(
                    "fanout::writer",
                    &f.at,
                    format!(
                        "group `{}` also writes to output `{}`; its items will mix with the fan-out's",
                        g.name,
                        name(*out)
                    ),
                );
            }
        }
    }
}

// ----- uses -----

struct Uses<'a> {
    app: &'a App,
    cx: &'a Cx<'a>,
    from: DefSite,
    tool: bool,
}

impl Uses<'_> {
    fn refs(&self, refs: &[FoundRef<'_>], at: &Origin, max: Level, event: bool) {
        let app = self.app;
        for r in refs {
            let p = r.path;
            if r.has_default && !p.is_env() {
                self.cx.report(
                    "template::default",
                    at,
                    format!("`${{{p}|…}}`: a default is only allowed for pinout.env"),
                );
            }
            if event && p.root == "event" {
                let ok = p.steps.len() == 1 && p.key(0).is_some_and(|k| EVENT_VARS.contains(&k));
                if !ok {
                    self.cx.report(
                        "vars::undefined",
                        at,
                        format!(
                            "`{p}` is not an event field (one of: {})",
                            EVENT_VARS.join(", ")
                        ),
                    );
                }
            } else if p.root == ROOT {
                match Builtin::classify(p) {
                    Err(m) => self.cx.report("vars::builtin", at, m),
                    Ok(b) => {
                        if b.level() > max || (b == Builtin::Stage && self.tool) {
                            let why = if b == Builtin::InstancePid {
                                "it exists only after the process has been spawned: in ready checks, on-ready and on-stop actions, and stop and restart steps"
                            } else if self.tool && b == Builtin::Stage {
                                "a tool group is in no stage"
                            } else {
                                "this value is evaluated at a less specific level"
                            };
                            self.cx.report(
                                "vars::builtin",
                                at,
                                format!("`{p}` is not available here: {why}"),
                            );
                        }
                    }
                }
            } else if let Some(site) = lookup(app, self.from, &p.root) {
                let level = app.level(site, &p.root).unwrap_or(Level::Global);
                if level > max {
                    self.cx.report(
                        "vars::level",
                        at,
                        format!(
                            "`{}` is evaluated per {}; it cannot be used in a value of {} level",
                            p.root,
                            level.as_str(),
                            max.as_str()
                        ),
                    );
                }
            } else {
                self.cx.report(
                    "vars::undefined",
                    at,
                    format!("undefined variable `{}`", p.root),
                );
            }
        }
    }

    fn tpl(&self, t: &crate::vars::template::Template, at: &Origin, max: Level) {
        let mut refs = Vec::new();
        tpl_refs(t, &mut refs);
        self.refs(&refs, at, max, false);
    }

    fn text(&self, t: &Text, max: Level) {
        self.tpl(&t.tpl, &t.at, max);
    }

    fn opt(&self, t: Option<&Text>, max: Level) {
        if let Some(t) = t {
            self.text(t, max);
        }
    }

    fn int(&self, f: &IntField, max: Level) {
        if let Num::Tpl(t) = &f.spec {
            self.tpl(t, &f.at, max);
        }
    }

    fn dur(&self, f: &DurField, max: Level) {
        if let Num::Tpl(t) = &f.spec {
            self.tpl(t, &f.at, max);
        }
    }

    fn size(&self, f: &SizeField, max: Level) {
        if let Num::Tpl(t) = &f.spec {
            self.tpl(t, &f.at, max);
        }
    }

    fn limits(&self, l: &Limits, max: Level) {
        for f in [&l.core, &l.stack, &l.nofile].into_iter().flatten() {
            if let LimitField::Value(s) = f {
                self.size(s, max);
            }
        }
    }

    fn supervise(&self, s: &Supervise, max: Level) {
        for d in [
            &s.backoff_initial,
            &s.backoff_max,
            &s.backoff_reset,
            &s.give_up_window,
            &s.grace_min,
        ] {
            self.dur(d, max);
        }
        self.int(&s.give_up_after, max);
    }

    fn steps(&self, steps: &[Step], max: Level) {
        for s in steps {
            if let Some(w) = &s.wait {
                self.dur(w, max);
            }
            match &s.action {
                StepAction::Shell { command, timeout } => {
                    self.text(command, max);
                    self.dur(timeout, max);
                }
                StepAction::Queue { queue, command } => {
                    self.text(queue, max);
                    self.text(command, max);
                }
                _ => {}
            }
        }
    }

    fn actions(&self, actions: &[Action], max: Level) {
        for a in actions {
            match &a.kind {
                ActionKind::QueuePut { queue, fields } => {
                    self.text(queue, max);
                    fields.iter().for_each(|f| self.text(f, max));
                }
                ActionKind::MapPut { map, key, value } => {
                    self.text(map, max);
                    self.text(key, max);
                    self.text(value, max);
                }
                ActionKind::MapRemove { map, key } => {
                    self.text(map, max);
                    self.text(key, max);
                }
            }
        }
    }

    fn group(&self, g: &Group) {
        const G: Level = Level::Group;
        const I: Level = Level::Instance;
        const L: Level = Level::InstanceSpawn;
        self.int(&g.instances, G);
        if let Some(m) = &g.max_instances {
            self.int(m, G);
        }
        if let crate::model::Critical::MinReady(m) = &g.critical {
            self.int(m, G);
        }
        if let Some(b) = g.restart_seq.as_ref().and_then(|r| r.batch.as_ref()) {
            self.int(b, G);
        }
        self.supervise(&g.supervise, G);
        if let Some(l) = &g.liveness {
            self.dur(&l.interval, G);
            self.dur(&l.timeout, G);
        }
        self.text(&g.working_dir, I);
        self.text(&g.exec, I);
        self.opt(g.args.as_ref(), I);
        self.opt(g.prefix.as_ref(), I);
        g.env.values().for_each(|t| self.text(t, I));
        g.settings.values().for_each(|t| self.text(t, I));
        if let Some(n) = &g.nice {
            self.int(n, I);
        }
        self.limits(&g.limits, I);
        if let Some(d) = &g.max_runtime {
            self.dur(d, I);
        }
        self.dur(&g.settle, I);
        if let crate::model::Output::File(t) = &g.output {
            self.text(t, I);
        }
        if let Some(p) = &g.pre_check {
            self.text(&p.command, I);
            self.int(&p.expect_exit, I);
            self.int(&p.retries, I);
            self.dur(&p.interval, I);
            self.dur(&p.timeout, I);
        }
        if let Some(r) = &g.ready {
            self.opt(r.command.as_ref(), L);
            self.opt(r.tcp.as_ref(), L);
            self.opt(r.file.as_ref(), L);
            self.opt(r.line.as_ref(), L);
            self.int(&r.expect_exit, L);
            self.int(&r.retries, L);
            self.dur(&r.interval, L);
            self.dur(&r.timeout, L);
            self.dur(&r.notify_timeout, L);
        }
        self.actions(&g.on_ready, L);
        self.actions(&g.on_stop, L);
        self.steps(&g.stop, L);
        if let Some(s) = g.restart_seq.as_ref().and_then(|r| r.steps.as_ref()) {
            self.steps(s, L);
        }
    }
}

/// Checks every reference outside variable definitions: the name is
/// defined (CFG-10), and its level is available where it is used (NS-6a).
pub(super) fn uses(app: &App, cx: &Cx<'_>) {
    const G: Level = Level::Global;
    let u = Uses {
        app,
        cx,
        from: DefSite::Global,
        tool: false,
    };
    u.text(&app.id, G);
    u.opt(app.title.as_ref(), G);
    u.opt(app.description.as_ref(), G);
    u.text(&app.shell, G);
    u.opt(app.pid_file.as_ref(), G);
    u.size(&app.shm_warn_free, G);
    u.int(&app.control.depth, G);
    u.int(&app.control.parallel, G);
    u.dur(&app.control.stage_stop_timeout, G);
    u.dur(&app.control.sample_interval, G);
    u.opt(app.logging.path.as_ref(), G);
    u.size(&app.logging.max_size, G);
    u.int(&app.logging.keep, G);
    u.opt(app.logging.ident.as_ref(), G);
    u.text(&app.health.address, G);
    u.int(&app.health.port, G);
    u.text(&app.health.detail_address, G);
    u.int(&app.health.degraded_status, G);
    u.limits(&app.limits, G);
    app.env.values().for_each(|t| u.text(t, G));
    for h in app
        .hooks
        .at_start
        .iter()
        .chain(&app.hooks.at_ready)
        .chain(&app.hooks.at_exit)
    {
        u.text(&h.command, G);
        u.dur(&h.timeout, G);
    }
    for h in &app.on_event {
        let mut refs = Vec::new();
        tpl_refs(&h.command.tpl, &mut refs);
        u.refs(&refs, &h.command.at, G, true);
        u.dur(&h.timeout, G);
    }
    if let Some(l) = &app.lock {
        u.text(&l.dir, G);
        u.opt(l.name.as_ref(), G);
    }
    u.supervise(&app.supervise, G);
    for o in &app.objects {
        u.text(&o.physical, G);
        match &o.spec {
            ObjectSpec::Queue(q) => {
                u.int(&q.max_depth, G);
                for d in [&q.target_delay, &q.time_limit].into_iter().flatten() {
                    u.dur(d, G);
                }
                if let Some(l) = &q.level {
                    u.int(l, G);
                }
            }
            ObjectSpec::Map(m) => {
                u.size(&m.max_size, G);
                u.opt(m.seed_file.as_ref(), G);
                u.opt(m.snapshot.as_ref(), G);
                for e in &m.seed {
                    u.text(&e.key, G);
                    let mut refs = Vec::new();
                    lit_refs(&e.value, &mut refs);
                    u.refs(&refs, &e.key.at, G, false);
                }
            }
            ObjectSpec::None => {}
        }
    }
    for j in &app.jobs {
        if let Some(i) = &j.interval {
            u.dur(i, G);
        }
        u.opt(j.schedule.as_ref(), G);
        u.text(&j.working_dir, G);
        u.text(&j.command, G);
        u.dur(&j.timeout, G);
    }
    for w in &app.watches {
        u.text(&w.path, G);
        u.text(&w.action, G);
        u.dur(&w.settle, G);
        u.dur(&w.poll, G);
    }
    for g in &app.groups {
        Uses {
            app,
            cx,
            from: DefSite::Group(g.id),
            tool: g.stage.is_none(),
        }
        .group(g);
    }
}

// ----- dry run -----

struct Targets {
    by_name: HashMap<String, ObjectKind>,
}

impl Targets {
    fn check(&self, cx: &Cx<'_>, r: &Rendered, want: ObjectKind, at: &Origin) {
        if r.unknown {
            return;
        }
        match self.by_name.get(&r.text) {
            Some(k) if *k == want => {}
            Some(k) => cx.report(
                "objects::use_kind",
                at,
                format!("`{}` is a {}, but a {} is needed here", r.display(), k.as_str(), want.as_str()),
            ),
            None => cx.report(
                "objects::unknown",
                at,
                format!(
                    "`{}` is not the physical name of a defined {} (use e.g. \"${{name}}\" of an object)",
                    r.display(),
                    want.as_str()
                ),
            ),
        }
    }

    fn actions(&self, cx: &Cx<'_>, model: &[Action], plans: &[ActionPlan]) {
        for (a, p) in model.iter().zip(plans) {
            match &p.kind {
                ActionPlanKind::QueuePut { queue, .. } => {
                    self.check(cx, queue, ObjectKind::Queue, &a.at);
                }
                ActionPlanKind::MapPut { map, .. } | ActionPlanKind::MapRemove { map, .. } => {
                    self.check(cx, map, ObjectKind::Map, &a.at);
                }
            }
        }
    }

    fn steps(&self, cx: &Cx<'_>, model: &[Step], plans: &[StepPlan]) {
        for (s, p) in model.iter().zip(plans) {
            if let StepPlanAction::Queue { queue, .. } = &p.action {
                self.check(cx, queue, ObjectKind::Queue, &s.at);
            }
        }
    }

    fn late(&self, cx: &Cx<'_>, g: &Group, late: &LatePlan) {
        self.actions(cx, &g.on_ready, &late.on_ready);
        self.actions(cx, &g.on_stop, &late.on_stop);
        self.steps(cx, &g.stop, &late.stop);
        if let (Some(m), Some(p)) = (
            g.restart_seq.as_ref().and_then(|r| r.steps.as_ref()),
            late.restart.as_ref(),
        ) {
            self.steps(cx, m, p);
        }
    }
}

/// Renders every template against a dry-run scope chain (CFG-10), then
/// checks what was rendered: ranges, paths, objects, and the warnings.
#[allow(clippy::too_many_lines)] // the steps of spec §14.3, in order
pub(super) fn dry_run(app: &App, cx: &Cx<'_>, host: &dyn Host, options: Options) -> Resolved {
    let mut scopes = Scopes::new(app);
    // A dry run draws from its own counter state and consumes nothing.
    let draws = Draws::new().snapshot();
    let mut ev = Evaluator::new(
        app,
        &mut scopes,
        &draws,
        host,
        Mode::DryRun {
            run_shell: options.run_shell,
        },
    );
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

    // Groups in startup order, tool groups last, so counters are drawn in
    // the order a real start draws them.
    let mut order: Vec<&Group> = app
        .stages
        .iter()
        .flat_map(|s| s.groups.iter())
        .filter_map(|g| app.group(*g))
        .collect();
    order.extend(app.groups.iter().filter(|g| g.stage.is_none()));
    let mut by_group: IndexMap<u32, ResolvedGroup> = IndexMap::new();
    let mut probes: Vec<&Group> = Vec::new();
    for g in &order {
        if let Some(id) = c.ev.scopes().group(g.id) {
            pin_scope(&mut c, id);
        }
        let Some(plan) = group_plan(&mut c, g.id) else {
            continue;
        };
        let mut slots = Vec::new();
        let mut late = Vec::new();
        for index in 0..plan.instances {
            let Some(scope) = new_slot(&mut c, g.id, index, IndexMap::new()) else {
                continue;
            };
            slots.extend(launch_plan(
                &mut c,
                scope,
                LaunchOptions { check_paths: true },
            ));
            late.extend(late_plan(&mut c, scope));
        }
        if slots.is_empty() {
            probes.push(g);
        }
        by_group.insert(g.id.0, ResolvedGroup { plan, slots, late });
    }
    // A group that starts no instance (or an unknown number) still has
    // every template checked, against one slot that is then discarded.
    let mut probe_late: Vec<(&Group, LatePlan)> = Vec::new();
    for g in probes {
        let index = by_group.get(&g.id.0).map_or(0, |r| r.plan.instances);
        if let Some(scope) = new_slot(&mut c, g.id, index, IndexMap::new()) {
            let _ = launch_plan(&mut c, scope, LaunchOptions { check_paths: true });
            if let Some(l) = late_plan(&mut c, scope) {
                probe_late.push((g, l));
            }
            c.ev.scopes_mut().remove_instance(scope);
        }
    }
    let secrets = c.ev.take_secrets();
    let errors = c.finish(()).err().unwrap_or_default();
    let static_cycle = cx.diags.borrow().has_code("vars::cycle");
    for e in errors {
        if e.echo || (static_cycle && e.code == "vars::cycle") {
            continue;
        }
        cx.report(e.code, &e.at, e.message);
    }

    // Objects (spec §5.2).
    let pid = host.pid();
    let mut targets = Targets {
        by_name: HashMap::new(),
    };
    if !app_p.id.unknown {
        targets
            .by_name
            .insert(control_queue_name(&app_p.id.text, pid), ObjectKind::Queue);
        for g in app.groups.iter().filter(|g| g.control.is_some()) {
            targets.by_name.insert(
                group_control_queue_name(&app_p.id.text, pid, &g.name),
                ObjectKind::Queue,
            );
        }
    }
    for (i, o) in objects.iter().enumerate() {
        let Some(model) = app.object(o.id) else {
            continue;
        };
        let at = &model.physical.at;
        if o.physical.unknown {
            continue;
        }
        let name = o.physical.text.as_str();
        if let Some(problem) = physical_name_problem(name) {
            cx.report(
                "objects::name",
                at,
                format!("physical name `{name}` {problem}"),
            );
            continue;
        }
        if objects
            .iter()
            .take(i)
            .any(|p| !p.physical.unknown && p.physical.text == name)
        {
            cx.report(
                "objects::name",
                at,
                format!("physical name `{name}` is used by two objects"),
            );
            continue;
        }
        targets.by_name.insert(name.to_owned(), o.kind);
        let wrong = |found: Option<ObjectKind>| {
            cx.report(
                "objects::wrong_kind",
                at,
                format!(
                    "`{name}` exists but is {}, not a {}",
                    found.map_or_else(
                        || "not a shared object".to_owned(),
                        |k| format!("a {}", k.as_str())
                    ),
                    o.kind.as_str()
                ),
            );
        };
        match (o.ownership, host.object(name)) {
            (Ownership::Imported, ObjectProbe::Absent) => cx.report(
                "objects::missing",
                at,
                format!("imported {} `{name}` does not exist", o.kind.as_str()),
            ),
            (Ownership::Imported, ObjectProbe::Present { kind }) => {
                if kind != Some(o.kind) {
                    wrong(kind);
                }
            }
            (Ownership::Exported, ObjectProbe::Present { kind }) if o.persist => {
                if kind != Some(o.kind) {
                    wrong(kind);
                }
            }
            (Ownership::Imported, ObjectProbe::Unverified) => {}
            (Ownership::Exported, ObjectProbe::Unverified) if o.persist => {}
            (Ownership::Owned, ObjectProbe::Present { .. } | ObjectProbe::Unverified)
                if !options.check_owned => {}
            (
                Ownership::Owned | Ownership::Exported,
                ObjectProbe::Present { .. } | ObjectProbe::Unverified,
            ) => cx.report(
                "objects::exists",
                at,
                format!(
                    "`{name}` already exists (another instance holds it, or a crashed one left it behind)"
                ),
            ),
            (Ownership::Owned | Ownership::Exported, ObjectProbe::Absent) => {}
        }
    }
    for (gid, r) in &by_group {
        let Some(g) = app.group(crate::model::GroupId(*gid)) else {
            continue;
        };
        for l in &r.late {
            targets.late(cx, g, l);
        }
        ready_checks(cx, g, &r.late);
    }
    for (g, l) in &probe_late {
        targets.late(cx, g, l);
        ready_checks(cx, g, std::slice::from_ref(l));
    }

    // The lock's directory (H-1): the lock is taken in it at startup.
    if let (Some(l), Some((dir, _))) = (&app.lock, &app_p.lock) {
        if !dir.unknown && !host.is_dir(&dir.text) {
            cx.report(
                "path::lock_dir",
                &l.dir.at,
                format!("lock directory `{}` does not exist", dir.display()),
            );
        }
    }

    // Paths of jobs.
    for (j, p) in app.jobs.iter().zip(&app_p.jobs) {
        if !p.working_dir.unknown && !host.is_dir(&p.working_dir.text) {
            cx.report(
                "path::working_dir",
                &j.working_dir.at,
                format!(
                    "working directory `{}` does not exist",
                    p.working_dir.display()
                ),
            );
        }
    }

    // Warnings (spec §14.3 step 10).
    for (gid, r) in &by_group {
        let Some(g) = app.group(crate::model::GroupId(*gid)) else {
            continue;
        };
        if r.slots.iter().any(|s| s.secret_args) {
            let at = g
                .args
                .as_ref()
                .or(g.prefix.as_ref())
                .map_or(&g.at, |t| &t.at);
            cx.diags.borrow_mut().push_help(
                "secret::args",
                at,
                format!(
                    "a secret is substituted into the command line of group `{}`, where `ps` and /proc show it",
                    g.name
                ),
                Some("pass it in `env` instead, or set allow_secret_args = true".to_owned()),
            );
        }
    }
    if let Some(free) = host.shm_free() {
        if free < app_p.shm_warn_free {
            cx.report(
                "shm::space",
                &app.shm_warn_free.at,
                format!(
                    "/dev/shm has {} free, less than shm_warn_free ({})",
                    crate::units::print_size(free),
                    crate::units::print_size(app_p.shm_warn_free)
                ),
            );
        }
    }
    for o in &objects {
        let ObjectOptions::Map(m) = &o.options else {
            continue;
        };
        // libshr sizes a map in whole pages and refuses anything else at
        // creation (SO-6b): found here, not when the application starts.
        if m.max_size.checked_rem(MAP_SIZE_UNIT) != Some(0) {
            if let Some(model) = app.object(o.id) {
                let at = match &model.spec {
                    ObjectSpec::Map(spec) => &spec.max_size.at,
                    _ => &model.at,
                };
                cx.report(
                    "objects::option",
                    at,
                    format!(
                        "max_size is {} bytes: a map's size limit must be 0 (no limit) or a multiple of {MAP_SIZE_UNIT} bytes",
                        m.max_size
                    ),
                );
            }
        }
        let used = app
            .groups
            .iter()
            .any(|g| g.reads.contains(&o.id) || g.writes.contains(&o.id));
        if m.max_size > 0 && m.when_full == WhenFull::Evict && used {
            if let Some(model) = app.object(o.id) {
                cx.report(
                    "map::eviction",
                    &model.at,
                    "max_size set; when full, the map evicts entries silently (set when_full = \"fail\" to refuse writes instead)",
                );
            }
        }
    }

    let mut set = SecretSet::new();
    set.extend(secrets);
    let groups = app
        .groups
        .iter()
        .filter_map(|g| by_group.shift_remove(&g.id.0))
        .collect();
    Resolved {
        app: app_p,
        objects,
        groups,
        secrets: set,
    }
}
