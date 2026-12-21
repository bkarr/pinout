//! Group fingerprints (spec §9 step 2, DESIGN §9, C-7a, C-7c).
//!
//! A group's fingerprint is a hash of its definition in a canonical text
//! form: every field of the group except `instances`, the name of its
//! stage, the application-level settings that go into a launch, and, for
//! every variable it refers to (directly or through other variables), that
//! variable's definition. Positions in the file are left out, so moving a
//! group or adding a comment changes nothing; changing a variable changes
//! the fingerprint of every group that uses it.
//!
//! The fingerprint is a function of the validated configuration alone: no
//! template is rendered for it. A value from a variable file or the
//! command line is part of the variable's definition, so a new value
//! counts as a change. A shell variable changes a fingerprint when its
//! command does, not when its output would.
//!
//! The hash is 128-bit FNV-1a, written out here to avoid a dependency (the
//! design names blake3). It only ever compares two configurations inside
//! one process; it is not stored or sent anywhere.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;

use crate::model::{
    Action, ActionKind, App, DefSite, DurField, Group, GroupId, IntField, LimitField, Limits,
    ListSrc, LitValue, Num, ObjectId, Output, PairsSrc, SizeField, Step, StepAction, Text, VarDef,
    VarKind, VarSource,
};
use crate::validate::{def_refs, lookup, tpl_refs};
use crate::vars::builtins::ROOT;
use crate::vars::template::Template;

/// A hash of a group's definition. Equal fingerprints mean a reload has
/// nothing to restart in the group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fingerprint(pub u128);

/// 128-bit FNV-1a.
#[must_use]
pub fn fnv128(bytes: &[u8]) -> u128 {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = OFFSET;
    for b in bytes {
        h ^= u128::from(*b);
        h = h.wrapping_mul(PRIME);
    }
    h
}

fn canon_lit(l: &LitValue, out: &mut String) {
    match l {
        LitValue::Str(t) => {
            let _ = write!(out, "s{:?}", t.to_string());
        }
        LitValue::Int(i) => {
            let _ = write!(out, "i{i}");
        }
        LitValue::Float(f) => {
            let _ = write!(out, "f{f:?}");
        }
        LitValue::Bool(b) => {
            let _ = write!(out, "b{b}");
        }
        LitValue::List(items) => {
            out.push('[');
            for i in items {
                canon_lit(i, out);
                out.push(',');
            }
            out.push(']');
        }
        LitValue::Table(t) => {
            out.push('{');
            for (k, v) in t {
                let _ = write!(out, "{k:?}=");
                canon_lit(v, out);
                out.push(',');
            }
            out.push('}');
        }
    }
}

fn canon_num<T: std::fmt::Debug>(n: &Num<T>) -> String {
    match n {
        Num::Lit(v) => format!("{v:?}"),
        Num::Tpl(t) => format!("t{:?}", t.to_string()),
    }
}

/// A variable definition without its position.
fn canon_def(def: &VarDef) -> String {
    let mut out = String::new();
    match &def.kind {
        VarKind::Value(v) => {
            let _ = write!(out, "value {v:?}");
        }
        VarKind::Literal(l) => {
            out.push_str("literal ");
            canon_lit(l, &mut out);
        }
        VarKind::Shell {
            command,
            ty,
            timeout,
        } => {
            let _ = write!(out, "shell {:?} {ty:?} {timeout:?}", command.to_string());
        }
        VarKind::Counter { start, step } => {
            let _ = write!(
                out,
                "counter {} {}",
                canon_num(&start.spec),
                canon_num(&step.spec)
            );
        }
        VarKind::Cycle(ListSrc::Items(items)) => {
            out.push_str("cycle ");
            canon_lit(&LitValue::List(items.clone()), &mut out);
        }
        VarKind::Cycle(ListSrc::Ref(t)) => {
            let _ = write!(out, "cycle ref {:?}", t.to_string());
        }
        VarKind::Map {
            key,
            pairs,
            default,
        } => {
            let _ = write!(out, "map {:?} ", key.to_string());
            match pairs {
                PairsSrc::Table(t) => canon_lit(&LitValue::Table(t.clone()), &mut out),
                PairsSrc::Ref(t) => {
                    let _ = write!(out, "ref {:?}", t.to_string());
                }
            }
            if let Some(d) = default {
                out.push_str(" default ");
                canon_lit(d, &mut out);
            }
        }
        VarKind::Expr(e) => {
            let _ = write!(out, "expr {e:?}");
        }
        VarKind::File(t) => {
            let _ = write!(out, "file {:?}", t.to_string());
        }
    }
    let _ = write!(out, " per={:?} secret={}", def.per, def.secret);
    out
}

fn site_name(app: &App, site: DefSite) -> String {
    match site {
        DefSite::Global => "global".to_owned(),
        DefSite::Stage(s) => format!("stage:{}", app.stage(s).map_or("", |s| s.name.as_str())),
        DefSite::Group(g) => format!("group:{}", app.group(g).map_or("", |g| g.name.as_str())),
    }
}

/// A variable's definition together with everything it depends on.
#[derive(Debug, Clone)]
pub(crate) struct Deep {
    pub(crate) hash: u128,
    /// The objects reached through it (I-2).
    pub(crate) objects: Arc<BTreeSet<String>>,
}

/// Computes [`Deep`] for the variables of one configuration, with a memo.
#[derive(Debug)]
pub(crate) struct Deps<'a> {
    app: &'a App,
    memo: HashMap<(DefSite, String), Deep>,
}

impl<'a> Deps<'a> {
    pub(crate) fn new(app: &'a App) -> Self {
        Self {
            app,
            memo: HashMap::new(),
        }
    }

    /// The definition of `name` at `site`, with its dependencies.
    pub(crate) fn deep(&mut self, site: DefSite, name: &str) -> Option<Deep> {
        self.deep_at(site, name, 0)
    }

    fn deep_at(&mut self, site: DefSite, name: &str, depth: u32) -> Option<Deep> {
        let key = (site, name.to_owned());
        if let Some(d) = self.memo.get(&key) {
            return Some(d.clone());
        }
        let app = self.app;
        let def = app.defs(site)?.get(name)?;
        let mut text = canon_def(def);
        let _ = write!(text, " level={:?}", app.level(site, name));
        let mut objects = BTreeSet::new();
        if def.source == VarSource::Object {
            objects.insert(name.to_owned());
        }
        // Validation rejects cycles; the depth bound is a second defence.
        if depth < 64 {
            let mut roots: Vec<&str> = def_refs(def)
                .iter()
                .map(|r| r.path.root.as_str())
                .filter(|r| *r != ROOT)
                .collect();
            roots.sort_unstable();
            roots.dedup();
            for root in roots {
                let Some(at) = lookup(app, site, root) else {
                    continue;
                };
                if let Some(d) = self.deep_at(at, root, depth.saturating_add(1)) {
                    let _ = write!(text, "\n {root}@{}={:032x}", site_name(app, at), d.hash);
                    objects.extend(d.objects.iter().cloned());
                }
            }
        }
        let d = Deep {
            hash: fnv128(text.as_bytes()),
            objects: Arc::new(objects),
        };
        self.memo.insert(key, d.clone());
        Some(d)
    }
}

/// Builds the canonical text of a group and collects what it refers to.
struct Walk {
    out: String,
    roots: BTreeSet<String>,
}

impl Walk {
    fn lit(&mut self, label: &str, v: impl std::fmt::Debug) {
        let _ = writeln!(self.out, "{label}={v:?}");
    }

    fn tpl(&mut self, label: &str, t: &Template) {
        let mut refs = Vec::new();
        tpl_refs(t, &mut refs);
        for r in refs {
            if r.path.root != ROOT {
                self.roots.insert(r.path.root.clone());
            }
        }
        let _ = writeln!(self.out, "{label}=t{:?}", t.to_string());
    }

    fn text(&mut self, label: &str, t: &Text) {
        self.tpl(label, &t.tpl);
    }

    fn opt(&mut self, label: &str, t: Option<&Text>) {
        match t {
            Some(t) => self.text(label, t),
            None => self.lit(label, ()),
        }
    }

    fn num<T: std::fmt::Debug>(&mut self, label: &str, n: &Num<T>) {
        match n {
            Num::Lit(v) => self.lit(label, v),
            Num::Tpl(t) => self.tpl(label, t),
        }
    }

    fn int(&mut self, label: &str, f: &IntField) {
        self.num(label, &f.spec);
    }

    fn dur(&mut self, label: &str, f: &DurField) {
        self.num(label, &f.spec);
    }

    fn size(&mut self, label: &str, f: &SizeField) {
        self.num(label, &f.spec);
    }

    fn limit(&mut self, label: &str, l: Option<&LimitField>) {
        match l {
            None => self.lit(label, ()),
            Some(LimitField::Unlimited) => self.lit(label, "unlimited"),
            Some(LimitField::Value(s)) => self.size(label, s),
        }
    }

    fn limits(&mut self, l: &Limits) {
        self.limit("limits.core", l.core.as_ref());
        self.limit("limits.stack", l.stack.as_ref());
        self.limit("limits.nofile", l.nofile.as_ref());
    }

    fn steps(&mut self, label: &str, steps: &[Step]) {
        self.lit(label, steps.len());
        for (i, s) in steps.iter().enumerate() {
            let l = format!("{label}[{i}]");
            match &s.action {
                StepAction::Shell { command, timeout } => {
                    self.text(&format!("{l}.shell"), command);
                    self.dur(&format!("{l}.timeout"), timeout);
                }
                StepAction::Queue { queue, command } => {
                    self.text(&format!("{l}.queue"), queue);
                    self.text(&format!("{l}.command"), command);
                }
                StepAction::Terminate => self.lit(&l, "terminate"),
                StepAction::Kill => self.lit(&l, "kill"),
                StepAction::Signal(sig) => self.lit(&l, sig.name),
                StepAction::Request => self.lit(&l, "request"),
            }
            match &s.wait {
                Some(w) => self.dur(&format!("{l}.wait"), w),
                None => self.lit(&format!("{l}.wait"), ()),
            }
        }
    }

    fn actions(&mut self, label: &str, actions: &[Action]) {
        self.lit(label, actions.len());
        for (i, a) in actions.iter().enumerate() {
            let l = format!("{label}[{i}]");
            self.lit(&format!("{l}.required"), a.required);
            match &a.kind {
                ActionKind::QueuePut { queue, fields } => {
                    self.text(&format!("{l}.queue"), queue);
                    for (j, f) in fields.iter().enumerate() {
                        self.text(&format!("{l}.field[{j}]"), f);
                    }
                }
                ActionKind::MapPut { map, key, value } => {
                    self.text(&format!("{l}.map"), map);
                    self.text(&format!("{l}.key"), key);
                    self.text(&format!("{l}.value"), value);
                }
                ActionKind::MapRemove { map, key } => {
                    self.text(&format!("{l}.remove"), map);
                    self.text(&format!("{l}.key"), key);
                }
            }
        }
    }

    fn group(&mut self, app: &App, g: &Group) {
        let names = |ids: &[ObjectId]| -> Vec<&str> {
            ids.iter()
                .filter_map(|o| app.object(*o))
                .map(|o| o.name.as_str())
                .collect()
        };
        self.lit("name", &g.name);
        self.lit(
            "stage",
            g.stage.and_then(|s| app.stage(s)).map(|s| s.name.as_str()),
        );
        self.lit("tool", g.tool);
        // `instances` is left out: a count-only change scales (C-7a).
        self.text("working_dir", &g.working_dir);
        self.text("exec", &g.exec);
        self.opt("args", g.args.as_ref());
        self.opt("prefix", g.prefix.as_ref());
        self.lit("shell", g.shell);
        for (k, v) in &g.env {
            self.text(&format!("env.{k}"), v);
        }
        self.lit("inherit_env", &g.inherit_env);
        self.lit("allow_secret_args", g.allow_secret_args);
        match &g.nice {
            Some(n) => self.int("nice", n),
            None => self.lit("nice", ()),
        }
        self.limits(&g.limits);
        self.lit("stdin", g.stdin);
        self.lit("signal_group", g.signal_group);
        self.lit("death_signal", g.death_signal.map(|s| s.name));
        self.lit("restart", g.restart);
        match &g.critical {
            crate::model::Critical::No => self.lit("critical", false),
            crate::model::Critical::Yes => self.lit("critical", true),
            crate::model::Critical::MinReady(f) => self.int("critical.min_ready", f),
        }
        match &g.max_instances {
            Some(m) => self.int("max_instances", m),
            None => self.lit("max_instances", ()),
        }
        match &g.max_runtime {
            Some(d) => self.dur("max_runtime", d),
            None => self.lit("max_runtime", ()),
        }
        self.lit("read_only", names(&g.read_only));
        self.steps("stop", &g.stop);
        self.dur("settle", &g.settle);
        self.lit("stdout_level", g.stdout_level);
        self.lit("stderr_level", g.stderr_level);
        match &g.output {
            Output::File(t) => self.text("output.file", t),
            Output::Log => self.lit("output", "log"),
            Output::Null => self.lit("output", "null"),
            Output::Inherit => self.lit("output", "inherit"),
        }
        self.lit("reads", names(&g.reads));
        self.lit("writes", names(&g.writes));
        match &g.control {
            None => self.lit("control", ()),
            Some(c) => {
                self.lit("control.allow", &c.allow);
                self.lit("control.approve", c.approve);
                for (id, access) in &c.maps {
                    self.lit(
                        "control.maps",
                        (app.object(*id).map(|o| o.name.as_str()), access),
                    );
                }
            }
        }
        self.lit("managed", g.managed);
        for (k, v) in &g.settings {
            self.text(&format!("settings.{k}"), v);
        }
        match &g.pre_check {
            None => self.lit("pre_check", ()),
            Some(p) => {
                self.text("pre_check.command", &p.command);
                self.int("pre_check.expect_exit", &p.expect_exit);
                self.int("pre_check.retries", &p.retries);
                self.dur("pre_check.interval", &p.interval);
                self.dur("pre_check.timeout", &p.timeout);
            }
        }
        match &g.ready {
            None => self.lit("ready", ()),
            Some(r) => {
                self.opt("ready.command", r.command.as_ref());
                self.opt("ready.tcp", r.tcp.as_ref());
                self.opt("ready.file", r.file.as_ref());
                self.opt("ready.line", r.line.as_ref());
                self.int("ready.expect_exit", &r.expect_exit);
                self.int("ready.retries", &r.retries);
                self.dur("ready.interval", &r.interval);
                self.dur("ready.timeout", &r.timeout);
                self.lit("ready.notify", r.notify);
                self.dur("ready.notify_timeout", &r.notify_timeout);
            }
        }
        self.actions("on_ready", &g.on_ready);
        self.actions("on_stop", &g.on_stop);
        match &g.restart_seq {
            None => self.lit("restart_seq", ()),
            Some(r) => {
                match &r.steps {
                    Some(s) => self.steps("restart_seq.steps", s),
                    None => self.lit("restart_seq.steps", ()),
                }
                match &r.batch {
                    Some(b) => self.int("restart_seq.batch", b),
                    None => self.lit("restart_seq.batch", ()),
                }
            }
        }
        let s = &g.supervise;
        self.dur("supervise.backoff_initial", &s.backoff_initial);
        self.dur("supervise.backoff_max", &s.backoff_max);
        self.dur("supervise.backoff_reset", &s.backoff_reset);
        self.int("supervise.give_up_after", &s.give_up_after);
        self.dur("supervise.give_up_window", &s.give_up_window);
        self.dur("supervise.grace_min", &s.grace_min);
        match &g.liveness {
            None => self.lit("liveness", ()),
            Some(l) => {
                self.dur("liveness.interval", &l.interval);
                self.dur("liveness.timeout", &l.timeout);
            }
        }
    }
}

/// What a reload needs to know about a group's definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupImage {
    /// Group name.
    pub name: String,
    /// Its stage; `None` for a tool group.
    pub stage: Option<String>,
    /// The fingerprint of the definition.
    pub fingerprint: Fingerprint,
    /// Logical names of the objects it uses: declared in `reads`,
    /// `writes`, `read_only` and `control.maps`, or referred to in its
    /// templates, directly or through variables (I-2).
    pub uses: BTreeSet<String>,
    /// Objects in `reads`.
    pub reads: Vec<String>,
    /// Objects in `writes`.
    pub writes: Vec<String>,
}

/// The image of one group of a validated configuration.
#[must_use]
pub fn group_image(app: &App, group: GroupId) -> Option<GroupImage> {
    let mut deps = Deps::new(app);
    image_with(app, group, &mut deps)
}

pub(crate) fn image_with(app: &App, group: GroupId, deps: &mut Deps<'_>) -> Option<GroupImage> {
    let g = app.group(group)?;
    let mut w = Walk {
        out: String::new(),
        roots: BTreeSet::new(),
    };
    w.group(app, g);
    let site = DefSite::Group(group);
    let mut uses: BTreeSet<String> = BTreeSet::new();
    let mut text = std::mem::take(&mut w.out);
    for root in &w.roots {
        let Some(at) = lookup(app, site, root) else {
            continue;
        };
        if let Some(d) = deps.deep(at, root) {
            let _ = writeln!(text, "var {root}@{}={:032x}", site_name(app, at), d.hash);
            uses.extend(d.objects.iter().cloned());
        }
    }
    // What the application contributes to every launch (spec §7.2).
    let mut a = Walk {
        out: String::new(),
        roots: BTreeSet::new(),
    };
    for (k, v) in &app.env {
        a.text(&format!("app.env.{k}"), v);
    }
    if g.shell {
        a.text("app.shell", &app.shell);
    }
    text.push_str(&a.out);
    for root in &a.roots {
        if let Some(d) = deps.deep(DefSite::Global, root) {
            let _ = writeln!(text, "appvar {root}={:032x}", d.hash);
        }
    }
    let name = |id: &ObjectId| app.object(*id).map(|o| o.name.clone());
    let reads: Vec<String> = g.reads.iter().filter_map(name).collect();
    let writes: Vec<String> = g.writes.iter().filter_map(name).collect();
    uses.extend(reads.iter().cloned());
    uses.extend(writes.iter().cloned());
    uses.extend(g.read_only.iter().filter_map(name));
    uses.extend(
        g.control
            .iter()
            .flat_map(|c| c.maps.iter())
            .filter_map(|(id, _)| name(id)),
    );
    Some(GroupImage {
        name: g.name.clone(),
        stage: g.stage.and_then(|s| app.stage(s)).map(|s| s.name.clone()),
        fingerprint: Fingerprint(fnv128(text.as_bytes())),
        uses,
        reads,
        writes,
    })
}
