//! Plans: config fields rendered for one application, group or slot.
//! Validation builds every plan in a dry run (CFG-10); the runtime builds
//! the same plans for real. One code path means a config that validates
//! renders the same way when it runs.

use std::time::Duration;

use crate::model::{
    Action, ActionKind, App, Critical, GroupId, Hook, InheritEnv, LogFormat, LogLevel, LogOutput,
    MINIMAL_ENV, ObjectId, ObjectSpec, Output, Ownership, RestartPolicy, Signal, StdinMode, Step,
    StepAction, Supervise, Text,
};
use crate::objects::{MapOptions, ObjectKind, ObjectOptions, QueueOptions};
use crate::vars::eval::{Evaluator, FieldError, Limit, Piece};
use crate::vars::scope::{ScopeId, ScopeKind};
use crate::vars::value::{Rendered, Tagged, UNKNOWN_TEXT, Value};

/// Collects field errors while a plan is built, so one pass reports them
/// all (CFG-2a).
#[derive(Debug)]
pub struct Collector<'e, 'a> {
    /// The evaluator.
    pub ev: &'e mut Evaluator<'a>,
    /// Errors so far.
    pub errors: Vec<FieldError>,
    /// True once a value was unknown (dry run) or failed.
    pub incomplete: bool,
}

impl<'e, 'a> Collector<'e, 'a> {
    /// A collector around an evaluator.
    pub fn new(ev: &'e mut Evaluator<'a>) -> Self {
        Self {
            ev,
            errors: Vec::new(),
            incomplete: false,
        }
    }

    fn fail(&mut self, e: FieldError) {
        self.incomplete = true;
        self.errors.push(e);
        let defs = self.ev.take_def_errors();
        self.errors.extend(defs);
    }

    /// Records an error.
    pub fn error(&mut self, at: &crate::diag::Origin, code: &'static str, message: String) {
        self.fail(FieldError {
            at: at.clone(),
            code,
            message,
            echo: false,
        });
    }

    /// Renders a string field; a failure yields unknown text.
    pub fn text(&mut self, f: &Text, at: ScopeId) -> Rendered {
        match self.ev.text(f, at) {
            Ok(r) => {
                self.incomplete |= r.unknown;
                r
            }
            Err(e) => {
                self.fail(e);
                Rendered {
                    text: UNKNOWN_TEXT.to_owned(),
                    secret: false,
                    unknown: true,
                }
            }
        }
    }

    fn opt_text(&mut self, f: Option<&Text>, at: ScopeId) -> Option<Rendered> {
        f.map(|f| self.text(f, at))
    }

    fn take<T>(&mut self, r: Result<Option<T>, FieldError>) -> Option<T> {
        match r {
            Ok(Some(v)) => Some(v),
            Ok(None) => {
                self.incomplete = true;
                None
            }
            Err(e) => {
                self.fail(e);
                None
            }
        }
    }

    /// Resolves an integer field.
    pub fn int(&mut self, f: &crate::model::IntField, at: ScopeId) -> Option<i64> {
        let r = self.ev.int(f, at);
        self.take(r)
    }

    fn u32(&mut self, f: &crate::model::IntField, at: ScopeId) -> u32 {
        self.int(f, at)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0)
    }

    fn i32(&mut self, f: &crate::model::IntField, at: ScopeId) -> i32 {
        self.int(f, at)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0)
    }

    /// Resolves a duration field.
    pub fn dur(&mut self, f: &crate::model::DurField, at: ScopeId) -> Duration {
        let r = self.ev.dur(f, at);
        self.take(r).unwrap_or_default()
    }

    /// Resolves a size field.
    pub fn size(&mut self, f: &crate::model::SizeField, at: ScopeId) -> u64 {
        let r = self.ev.size(f, at);
        self.take(r).unwrap_or(0)
    }

    fn limit(&mut self, f: Option<&crate::model::LimitField>, at: ScopeId) -> Option<Limit> {
        let f = f?;
        let r = self.ev.limit(f, at);
        self.take(r)
    }

    fn limits(&mut self, l: &crate::model::Limits, at: ScopeId) -> LimitsPlan {
        LimitsPlan {
            core: self.limit(l.core.as_ref(), at),
            stack: self.limit(l.stack.as_ref(), at),
            nofile: self.limit(l.nofile.as_ref(), at),
        }
    }

    /// Finishes: the plan if nothing failed, otherwise the errors.
    pub fn finish<T>(mut self, plan: T) -> Result<T, Vec<FieldError>> {
        let defs = self.ev.take_def_errors();
        self.errors.extend(defs);
        if self.errors.is_empty() {
            Ok(plan)
        } else {
            Err(self.errors)
        }
    }
}

/// Evaluates every variable whose level is that of `scope` and that is
/// visible from it, pinning the values (spec §4.4): global, stage and
/// group values at startup, instance values when a slot is created. A
/// counter defined anywhere with level `instance` is therefore drawn once
/// in each slot.
pub fn pin_scope(c: &mut Collector<'_, '_>, scope: ScopeId) {
    let app: &App = c.ev.app();
    let chain = c.ev.scopes().chain(scope);
    let Some((_, kind)) = chain.first().copied() else {
        return;
    };
    let level = kind.level();
    let mut seen: Vec<&str> = Vec::new();
    let overrides: Vec<String> =
        c.ev.scopes()
            .overrides(scope)
            .map(|(k, _)| k.to_owned())
            .collect();
    for (_, k) in &chain {
        let Some(site) = k.site() else { continue };
        let Some(defs) = app.defs(site) else { continue };
        for (name, def) in defs {
            if seen.contains(&name.as_str()) || overrides.contains(name) {
                continue;
            }
            seen.push(name);
            let l = app.level(site, name).unwrap_or(crate::vars::Level::Global);
            if l != level {
                continue;
            }
            if let Err(e) = c.ev.resolve_name(name, scope) {
                c.fail(FieldError::eval(&def.at, &e));
            } else {
                let defs = c.ev.take_def_errors();
                c.errors.extend(defs);
            }
        }
    }
}

/// Creates the instance scope of a new slot and pins its instance-level
/// values. `index` must never have been used in the group before.
pub fn new_slot(
    c: &mut Collector<'_, '_>,
    group: GroupId,
    index: u32,
    overrides: indexmap::IndexMap<String, Tagged>,
) -> Option<ScopeId> {
    let scope = c.ev.scopes_mut().add_instance(group, index, overrides)?;
    pin_scope(c, scope);
    Some(scope)
}

// ----- words -----

/// Splits a rendered command line into words by shell quoting rules,
/// without running a shell (P-1). Single quotes, double quotes and
/// backslashes are honoured. A word is secret if any part of it came from
/// a secret piece.
pub fn split_words(pieces: &[Piece]) -> Result<Vec<Rendered>, String> {
    #[derive(PartialEq, Clone, Copy)]
    enum Q {
        None,
        Single,
        Double,
    }
    let mut words = Vec::new();
    let mut cur = Rendered::default();
    let mut in_word = false;
    let mut quote = Q::None;
    let mut escaped = false;
    for piece in pieces {
        for c in piece.text.chars() {
            let push = |cur: &mut Rendered, c: char| {
                cur.text.push(c);
                cur.secret |= piece.secret;
            };
            if escaped {
                escaped = false;
                if quote == Q::Double && !matches!(c, '"' | '\\' | '$' | '`') {
                    push(&mut cur, '\\');
                }
                push(&mut cur, c);
                continue;
            }
            match (quote, c) {
                (Q::Single, '\'') | (Q::Double, '"') => quote = Q::None,
                (Q::Single, _) => push(&mut cur, c),
                (Q::None | Q::Double, '\\') => {
                    escaped = true;
                    in_word = true;
                }
                (Q::Double, _) => push(&mut cur, c),
                (Q::None, '\'') => {
                    quote = Q::Single;
                    in_word = true;
                }
                (Q::None, '"') => {
                    quote = Q::Double;
                    in_word = true;
                }
                (Q::None, c) if c.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                (Q::None, _) => {
                    push(&mut cur, c);
                    in_word = true;
                }
            }
        }
    }
    if quote != Q::None {
        return Err("unterminated quote".to_owned());
    }
    if escaped {
        return Err("trailing backslash".to_owned());
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

/// Joins a directory and a relative path, dropping `./` prefixes.
#[must_use]
pub fn join_path(dir: &str, rel: &str) -> String {
    if rel.starts_with('/') {
        return rel.to_owned();
    }
    let mut rel = rel;
    while let Some(rest) = rel.strip_prefix("./") {
        rel = rest.trim_start_matches('/');
    }
    if dir.ends_with('/') {
        format!("{dir}{rel}")
    } else {
        format!("{dir}/{rel}")
    }
}

/// Finds the file a command name stands for (P-2): a name containing `/`
/// is resolved against `cwd`; a bare name is searched for on `path_env`.
pub fn resolve_executable(
    host: &dyn crate::host::Host,
    cwd: &str,
    name: &str,
    path_env: Option<&str>,
) -> Result<String, String> {
    if name.is_empty() {
        return Err("empty command".to_owned());
    }
    if name.contains('/') {
        let full = join_path(cwd, name);
        return if host.is_executable(&full) {
            Ok(full)
        } else if host.is_file(&full) {
            Err(format!("`{full}` is not executable"))
        } else {
            Err(format!("`{full}` does not exist"))
        };
    }
    for dir in path_env
        .unwrap_or_default()
        .split(':')
        .filter(|d| !d.is_empty())
    {
        let full = join_path(dir, name);
        if host.is_executable(&full) {
            return Ok(full);
        }
    }
    Err(format!("`{name}` is not on PATH"))
}

// ----- application -----

/// A hook, rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookPlan {
    /// Shell command.
    pub command: Rendered,
    /// A failure aborts startup.
    pub required: bool,
    /// Time allowed.
    pub timeout: Duration,
}

/// Resolved resource limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LimitsPlan {
    /// Core dump size.
    pub core: Option<Limit>,
    /// Stack size.
    pub stack: Option<Limit>,
    /// Open files.
    pub nofile: Option<Limit>,
}

/// A job, rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobPlan {
    /// Name.
    pub name: String,
    /// Interval.
    pub interval: Option<Duration>,
    /// Calendar schedule, as written.
    pub schedule: Option<Rendered>,
    /// The schedule, parsed (H-5c).
    pub cron: Option<crate::cron::Schedule>,
    /// Working directory.
    pub working_dir: Rendered,
    /// Shell command.
    pub command: Rendered,
    /// Time allowed.
    pub timeout: Duration,
}

/// What a watch does on a change (H-6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchAction {
    /// `shutdown`
    Shutdown,
    /// `restart <selector>`
    Restart(String),
    /// `reload [<group>]`
    Reload(Option<String>),
}

impl WatchAction {
    /// Parses a rendered watch action.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut words = text.split_whitespace();
        let bad =
            || format!("{text:?} is not `shutdown`, `restart <selector>` or `reload [<group>]`");
        let action = match (words.next(), words.next()) {
            (Some("shutdown"), None) => Self::Shutdown,
            (Some("restart"), Some(sel)) => Self::Restart(sel.to_owned()),
            (Some("reload"), g) => Self::Reload(g.map(str::to_owned)),
            _ => return Err(bad()),
        };
        if words.next().is_some() {
            return Err(bad());
        }
        Ok(action)
    }
}

/// A watch, rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchPlan {
    /// Name.
    pub name: String,
    /// Path watched.
    pub path: Rendered,
    /// The action; `None` if it could not be rendered or parsed.
    pub action: Option<WatchAction>,
    /// Quiet time before acting.
    pub settle: Duration,
    /// Polling interval.
    pub poll: Duration,
}

/// Application-level settings, rendered against the global scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPlan {
    /// Application id.
    pub id: Rendered,
    /// Title.
    pub title: Option<Rendered>,
    /// Description.
    pub description: Option<Rendered>,
    /// Shell program.
    pub shell: Rendered,
    /// Pid file.
    pub pid_file: Option<Rendered>,
    /// Free-space warning threshold.
    pub shm_warn_free: u64,
    /// Control queue depth.
    pub control_depth: u32,
    /// Instances started or stopped at once.
    pub parallel: u32,
    /// Ceiling for one stage's shutdown.
    pub stage_stop_timeout: Duration,
    /// Object metric sampling interval.
    pub sample_interval: Duration,
    /// Log level.
    pub log_level: LogLevel,
    /// Log destination.
    pub log_output: LogOutput,
    /// Log file.
    pub log_path: Option<Rendered>,
    /// Log rotation size.
    pub log_max_size: u64,
    /// Rotated files kept.
    pub log_keep: u32,
    /// syslog facility.
    pub log_facility: String,
    /// syslog ident.
    pub log_ident: Rendered,
    /// Log line format.
    pub log_format: LogFormat,
    /// `/health` address.
    pub health_address: Rendered,
    /// Port; 0 = off.
    pub health_port: u16,
    /// `/status` and `/describe` address.
    pub detail_address: Rendered,
    /// HTTP status when degraded.
    pub degraded_status: u16,
    /// pinout's own limits.
    pub limits: LimitsPlan,
    /// pinout's own environment additions.
    pub env: Vec<(String, Rendered)>,
    /// at_start hooks.
    pub at_start: Vec<HookPlan>,
    /// at_ready hooks.
    pub at_ready: Vec<HookPlan>,
    /// at_exit hooks.
    pub at_exit: Vec<HookPlan>,
    /// Event hook timeouts, in `[[app.on_event]]` order.
    pub on_event_timeouts: Vec<Duration>,
    /// Lock directory and name.
    pub lock: Option<(Rendered, Rendered)>,
    /// Jobs.
    pub jobs: Vec<JobPlan>,
    /// Watches.
    pub watches: Vec<WatchPlan>,
}

fn hooks(c: &mut Collector<'_, '_>, list: &[Hook], at: ScopeId) -> Vec<HookPlan> {
    list.iter()
        .map(|h| HookPlan {
            command: c.text(&h.command, at),
            required: h.required,
            timeout: c.dur(&h.timeout, at),
        })
        .collect()
}

/// Renders the application-level settings.
pub fn app_plan(c: &mut Collector<'_, '_>) -> AppPlan {
    let app: &App = c.ev.app();
    let g = c.ev.scopes().global();
    let id = c.text(&app.id, g);
    if !id.unknown && !crate::objects::is_app_id(&id.text) {
        c.error(
            &app.id.at,
            "app::id",
            format!("application id {:?} must match [a-z0-9_-]+", id.display()),
        );
    }
    let log = &app.logging;
    let lock = app.lock.as_ref().map(|l| {
        let dir = c.text(&l.dir, g);
        let name = l.name.as_ref().map_or_else(|| id.clone(), |n| c.text(n, g));
        (dir, name)
    });
    // Event hook commands are rendered when an event fires; here they are
    // rendered with unknown event fields, to check everything else.
    let ev_table = Tagged {
        unknown: true,
        ..Tagged::plain(Value::Str(UNKNOWN_TEXT.to_owned()))
    };
    let mut on_event_timeouts = Vec::new();
    for h in &app.on_event {
        c.ev.set_extra("event", ev_table.clone());
        let was = c.incomplete;
        let _ = c.text(&h.command, g);
        c.incomplete = was;
        c.ev.clear_extras();
        on_event_timeouts.push(c.dur(&h.timeout, g));
    }
    AppPlan {
        title: c.opt_text(app.title.as_ref(), g),
        description: c.opt_text(app.description.as_ref(), g),
        shell: c.text(&app.shell, g),
        pid_file: c.opt_text(app.pid_file.as_ref(), g),
        shm_warn_free: c.size(&app.shm_warn_free, g),
        control_depth: c.u32(&app.control.depth, g),
        parallel: c.u32(&app.control.parallel, g),
        stage_stop_timeout: c.dur(&app.control.stage_stop_timeout, g),
        sample_interval: c.dur(&app.control.sample_interval, g),
        log_level: log.level,
        log_output: log.output,
        log_path: c.opt_text(log.path.as_ref(), g),
        log_max_size: c.size(&log.max_size, g),
        log_keep: c.u32(&log.keep, g),
        log_facility: log.facility.clone(),
        log_ident: log
            .ident
            .as_ref()
            .map_or_else(|| id.clone(), |t| c.text(t, g)),
        log_format: log.format,
        health_address: c.text(&app.health.address, g),
        health_port: u16::try_from(c.u32(&app.health.port, g)).unwrap_or(0),
        detail_address: c.text(&app.health.detail_address, g),
        degraded_status: u16::try_from(c.u32(&app.health.degraded_status, g)).unwrap_or(503),
        limits: c.limits(&app.limits, g),
        env: app
            .env
            .iter()
            .map(|(k, v)| (k.clone(), c.text(v, g)))
            .collect(),
        at_start: hooks(c, &app.hooks.at_start, g),
        at_ready: hooks(c, &app.hooks.at_ready, g),
        at_exit: hooks(c, &app.hooks.at_exit, g),
        on_event_timeouts,
        lock,
        jobs: app
            .jobs
            .iter()
            .map(|j| {
                let schedule = c.opt_text(j.schedule.as_ref(), g);
                let cron = match (&schedule, &j.schedule) {
                    (Some(s), Some(t)) if !s.unknown => {
                        match crate::cron::Schedule::parse(&s.text) {
                            Ok(p) => Some(p),
                            Err(m) => {
                                c.error(&t.at, "job::schedule", m);
                                None
                            }
                        }
                    }
                    _ => None,
                };
                JobPlan {
                    name: j.name.clone(),
                    interval: j.interval.as_ref().map(|i| c.dur(i, g)),
                    schedule,
                    cron,
                    working_dir: c.text(&j.working_dir, g),
                    command: c.text(&j.command, g),
                    timeout: c.dur(&j.timeout, g),
                }
            })
            .collect(),
        watches: app
            .watches
            .iter()
            .map(|w| {
                let action = c.text(&w.action, g);
                let parsed = if action.unknown {
                    None
                } else {
                    match WatchAction::parse(&action.text) {
                        Ok(a) => Some(a),
                        Err(m) => {
                            c.error(&w.action.at, "watch::action", m);
                            None
                        }
                    }
                };
                WatchPlan {
                    name: w.name.clone(),
                    path: c.text(&w.path, g),
                    action: parsed,
                    settle: c.dur(&w.settle, g),
                    poll: c.dur(&w.poll, g),
                }
            })
            .collect(),
        id,
    }
}

// ----- objects -----

/// One shared object, resolved (spec §5).
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectPlan {
    /// Its id.
    pub id: ObjectId,
    /// Logical name.
    pub name: String,
    /// Kind.
    pub kind: ObjectKind,
    /// Ownership.
    pub ownership: Ownership,
    /// Physical name.
    pub physical: Rendered,
    /// Kept at shutdown.
    pub persist: bool,
    /// Validated options.
    pub options: ObjectOptions,
    /// Inline seed entries: key and value, strings rendered (BB-1).
    pub seed: Vec<(Rendered, Tagged)>,
    /// Seed file.
    pub seed_file: Option<Rendered>,
    /// Snapshot path.
    pub snapshot: Option<Rendered>,
}

/// Resolves every object, in creation order.
pub fn object_plans(c: &mut Collector<'_, '_>) -> Vec<ObjectPlan> {
    let app: &App = c.ev.app();
    let g = c.ev.scopes().global();
    let mut out = Vec::with_capacity(app.objects.len());
    for o in &app.objects {
        let physical = c.text(&o.physical, g);
        let mut seed = Vec::new();
        let mut seed_file = None;
        let mut snapshot = None;
        let options = match &o.spec {
            ObjectSpec::Queue(q) => ObjectOptions::Queue(QueueOptions {
                max_depth: c.u32(&q.max_depth, g),
                discard: q.discard,
                limit_lifo: q.limit_lifo,
                target_delay: q.target_delay.as_ref().map(|d| c.dur(d, g)),
                time_limit: q.time_limit.as_ref().map(|d| c.dur(d, g)),
                level: q.level.as_ref().map(|l| c.u32(l, g)),
            }),
            ObjectSpec::Map(m) => {
                for e in &m.seed {
                    let key = c.text(&e.key, g);
                    match c.ev.eval_lit(&e.value, g) {
                        Ok(v) => {
                            c.incomplete |= v.unknown;
                            seed.push((key, v));
                        }
                        Err(err) => c.fail(FieldError::eval(&e.key.at, &err)),
                    }
                }
                seed_file = c.opt_text(m.seed_file.as_ref(), g);
                snapshot = c.opt_text(m.snapshot.as_ref(), g);
                ObjectOptions::Map(MapOptions {
                    max_size: c.size(&m.max_size, g),
                    when_full: m.when_full,
                })
            }
            ObjectSpec::None => ObjectOptions::None,
        };
        out.push(ObjectPlan {
            id: o.id,
            name: o.name.clone(),
            kind: o.kind,
            ownership: o.ownership,
            physical,
            persist: o.persist,
            options,
            seed,
            seed_file,
            snapshot,
        });
    }
    out
}

// ----- groups -----

/// Resolved criticality.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CriticalPlan {
    /// Not critical.
    No,
    /// Every instance must be ready.
    All,
    /// At least this many.
    MinReady(u32),
}

/// Resolved supervision policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisePlan {
    /// First backoff delay.
    pub backoff_initial: Duration,
    /// Largest backoff delay.
    pub backoff_max: Duration,
    /// Time in Ready after which backoff resets.
    pub backoff_reset: Duration,
    /// Failures before giving up; 0 = never.
    pub give_up_after: u32,
    /// The window.
    pub give_up_window: Duration,
    /// Minimum grace before the final SIGKILL.
    pub grace_min: Duration,
}

fn supervise(c: &mut Collector<'_, '_>, s: &Supervise, at: ScopeId) -> SupervisePlan {
    SupervisePlan {
        backoff_initial: c.dur(&s.backoff_initial, at),
        backoff_max: c.dur(&s.backoff_max, at),
        backoff_reset: c.dur(&s.backoff_reset, at),
        give_up_after: c.u32(&s.give_up_after, at),
        give_up_window: c.dur(&s.give_up_window, at),
        grace_min: c.dur(&s.grace_min, at),
    }
}

/// A group's group-level settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupPlan {
    /// The group.
    pub group: GroupId,
    /// Startup instance count.
    pub instances: u32,
    /// `false` if `instances` is unknown (dry run).
    pub instances_known: bool,
    /// Upper limit for `scale` and `start`.
    pub max_instances: Option<u32>,
    /// Criticality.
    pub critical: CriticalPlan,
    /// Restart batch size; `None` = all.
    pub batch: Option<u32>,
    /// Restart policy.
    pub restart: RestartPolicy,
    /// Supervision policy.
    pub supervise: SupervisePlan,
    /// Liveness interval and timeout.
    pub liveness: Option<(Duration, Duration)>,
}

/// Renders a group's group-level settings against its group scope.
pub fn group_plan(c: &mut Collector<'_, '_>, group: GroupId) -> Option<GroupPlan> {
    let app: &App = c.ev.app();
    let g = app.group(group)?;
    let at = c.ev.scopes().group(group)?;
    let inst = c.ev.int(&g.instances, at);
    let instances_known = matches!(inst, Ok(Some(_)));
    let instances = c
        .take(inst)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    let max_instances = g.max_instances.as_ref().map(|m| c.u32(m, at));
    if let (Some(max), true) = (max_instances, instances_known) {
        if instances > max && !c.incomplete {
            if let Some(m) = &g.max_instances {
                c.error(
                    &m.at,
                    "value::range",
                    format!("max_instances {max} is below instances {instances}"),
                );
            }
        }
    }
    Some(GroupPlan {
        group,
        instances,
        instances_known,
        max_instances,
        critical: match &g.critical {
            Critical::No => CriticalPlan::No,
            Critical::Yes => CriticalPlan::All,
            Critical::MinReady(f) => CriticalPlan::MinReady(c.u32(f, at)),
        },
        batch: g
            .restart_seq
            .as_ref()
            .and_then(|r| r.batch.as_ref())
            .map(|b| c.u32(b, at)),
        restart: g.restart,
        supervise: supervise(c, &g.supervise, at),
        liveness: g
            .liveness
            .as_ref()
            .map(|l| (c.dur(&l.interval, at), c.dur(&l.timeout, at))),
    })
}

/// One environment variable of a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvVar {
    /// Name.
    pub name: String,
    /// Value, with taint.
    pub value: Rendered,
    /// True if it comes from pinout's own environment (P-11a).
    pub inherited: bool,
}

/// Output routing, rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputPlan {
    /// Into pinout's log.
    Log,
    /// `/dev/null`.
    Null,
    /// pinout's descriptors.
    Inherit,
    /// A rotating file.
    File(Rendered),
}

/// A pre-check, rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckPlan {
    /// Shell command.
    pub command: Rendered,
    /// Exit status that means success.
    pub expect_exit: i32,
    /// Extra attempts.
    pub retries: u32,
    /// Time between attempts.
    pub interval: Duration,
    /// Time allowed per attempt.
    pub timeout: Duration,
}

/// Everything needed to start one launch of a slot (spec §7.2), rendered
/// before the process exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    /// The group.
    pub group: GroupId,
    /// Group name.
    pub group_name: String,
    /// Stage name; `None` for a tool group.
    pub stage: Option<String>,
    /// Slot index.
    pub index: u32,
    /// The command line. A word is marked secret if a secret went into it.
    pub argv: Vec<Rendered>,
    /// The file to execute, if `check_paths` was asked for and it was found.
    pub exe: Option<String>,
    /// Working directory (`~` expanded).
    pub cwd: Rendered,
    /// The complete environment, `inherit_env` applied.
    pub env: Vec<EnvVar>,
    /// stdin.
    pub stdin: StdinMode,
    /// Output routing.
    pub output: OutputPlan,
    /// Level of stdout lines.
    pub stdout_level: LogLevel,
    /// Level of stderr lines.
    pub stderr_level: LogLevel,
    /// The ready check waits for an output line (P-6d): the lines are kept
    /// from the start, until the pattern is known.
    pub ready_line: bool,
    /// Own process group.
    pub signal_group: bool,
    /// Niceness.
    pub nice: Option<i32>,
    /// Resource limits.
    pub limits: LimitsPlan,
    /// Death signal.
    pub death_signal: Option<Signal>,
    /// Managed settings to send after `welcome`; `None` if not managed.
    pub settings: Option<Vec<(String, Rendered)>>,
    /// Pre-check.
    pub pre_check: Option<CheckPlan>,
    /// Settle time.
    pub settle: Duration,
    /// Longest run time.
    pub max_runtime: Option<Duration>,
    /// True if a secret is on the command line and the group does not
    /// allow it (P-11f).
    pub secret_args: bool,
    /// False if a value was unknown (dry run only).
    pub complete: bool,
}

impl LaunchPlan {
    /// The command line with secret words shown as `***` (P-11e).
    #[must_use]
    pub fn display_command(&self) -> String {
        let words: Vec<String> = self
            .argv
            .iter()
            .map(|w| {
                let t = w.display();
                if t.is_empty() || t.contains(char::is_whitespace) {
                    format!("'{t}'")
                } else {
                    t.to_owned()
                }
            })
            .collect();
        words.join(" ")
    }

    /// The value of an environment variable of the launch.
    #[must_use]
    pub fn env_value(&self, name: &str) -> Option<&str> {
        self.env
            .iter()
            .rev()
            .find(|e| e.name == name)
            .map(|e| e.value.text.as_str())
    }
}

/// Options for [`launch_plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LaunchOptions {
    /// Check that the working directory and executable exist (P-2). This
    /// asks the host, so the supervisor leaves it to validation and to the
    /// spawning task.
    pub check_paths: bool,
}

fn expand_home(c: &Collector<'_, '_>, mut r: Rendered) -> Rendered {
    if r.unknown {
        return r;
    }
    if r.text == "~" || r.text.starts_with("~/") {
        if let Some(home) = c.ev.host().env("HOME") {
            let rest = r.text.get(1..).unwrap_or_default();
            r.text = format!("{home}{rest}");
        }
    }
    r
}

fn inherits(mode: &InheritEnv, name: &str) -> bool {
    match mode {
        InheritEnv::All => true,
        InheritEnv::None => MINIMAL_ENV.contains(&name),
        InheritEnv::List(list) => list.iter().any(|p| match p.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => p == name,
        }),
    }
}

/// Renders the launch plan of one slot against its instance scope. Every
/// instance-level variable it uses is drawn and pinned on the way.
pub fn launch_plan(
    c: &mut Collector<'_, '_>,
    scope: ScopeId,
    opts: LaunchOptions,
) -> Option<LaunchPlan> {
    let app: &App = c.ev.app();
    let Some(ScopeKind::Instance { group, index }) = c.ev.scopes().kind(scope) else {
        return None;
    };
    let g = app.group(group)?;
    let global = c.ev.scopes().global();
    let before = c.incomplete;
    c.incomplete = false;

    let cwd = c.text(&g.working_dir, scope);
    let cwd = expand_home(c, cwd);

    // Environment (spec §7.2 step 3).
    let mut env: Vec<EnvVar> = Vec::new();
    let set = |env: &mut Vec<EnvVar>, name: &str, value: Rendered, inherited: bool| {
        env.retain(|e| e.name != name);
        env.push(EnvVar {
            name: name.to_owned(),
            value,
            inherited,
        });
    };
    for (k, v) in c.ev.host().env_all() {
        if inherits(&g.inherit_env, &k) {
            set(&mut env, &k, Rendered::plain(v), true);
        }
    }
    for (k, t) in &app.env {
        if inherits(&g.inherit_env, k) {
            let v = c.text(t, global);
            set(&mut env, k, v, true);
        }
    }
    for (k, t) in &g.env {
        let v = c.text(t, scope);
        set(&mut env, k, v, false);
    }
    let id = c.text(&app.id, global);
    let pid = c.ev.host().pid();
    set(
        &mut env,
        "PINOUT_INSTANCE",
        Rendered::plain(format!("{}_{pid}", id.text)),
        false,
    );
    set(&mut env, "PINOUT_APP", Rendered::plain(id.text), false);
    set(
        &mut env,
        "PINOUT_GROUP",
        Rendered::plain(g.name.clone()),
        false,
    );
    set(
        &mut env,
        "PINOUT_INDEX",
        Rendered::plain(index.to_string()),
        false,
    );
    if g.managed {
        set(&mut env, "PINOUT_FD", Rendered::plain("3"), false);
    }
    if !g.read_only.is_empty() {
        set(
            &mut env,
            "PINOUT_READ_ONLY",
            Rendered::plain(read_only_names(app, g)),
            false,
        );
    }

    // Command line (spec §7.2 step 1).
    let pieces = |c: &mut Collector<'_, '_>, f: Option<&Text>| -> (Vec<Piece>, bool) {
        let Some(f) = f else {
            return (Vec::new(), false);
        };
        match c.ev.render_pieces(&f.tpl, scope) {
            Ok((p, unknown)) => {
                c.incomplete |= unknown;
                (p, unknown)
            }
            Err(e) => {
                c.fail(FieldError::eval(&f.at, &e));
                (Vec::new(), true)
            }
        }
    };
    let (prefix, prefix_unknown) = pieces(c, g.prefix.as_ref());
    let (args, args_unknown) = pieces(c, g.args.as_ref());
    let exec = c.text(&g.exec, scope);
    let secret_on_line = prefix.iter().chain(args.iter()).any(|p| p.secret);
    let mut argv: Vec<Rendered> = Vec::new();
    if g.shell {
        let shell = c.text(&app.shell, global);
        let join = |p: &[Piece]| p.iter().map(|x| x.text.as_str()).collect::<String>();
        let mut line = String::from("exec");
        for part in [join(&prefix), exec.text.clone(), join(&args)] {
            if !part.is_empty() {
                line.push(' ');
                line.push_str(&part);
            }
        }
        argv.push(shell);
        argv.push(Rendered::plain("-c"));
        argv.push(Rendered {
            text: line,
            secret: secret_on_line || exec.secret,
            unknown: prefix_unknown || args_unknown || exec.unknown,
        });
    } else {
        let split = |c: &mut Collector<'_, '_>, p: &[Piece], f: Option<&Text>, unknown: bool| {
            match split_words(p) {
                Ok(mut words) => {
                    for w in &mut words {
                        w.unknown = unknown && w.text.contains(UNKNOWN_TEXT);
                    }
                    words
                }
                Err(m) => {
                    if let Some(f) = f {
                        c.error(&f.at, "command::words", m);
                    }
                    Vec::new()
                }
            }
        };
        argv.extend(split(c, &prefix, g.prefix.as_ref(), prefix_unknown));
        argv.push(exec.clone());
        argv.extend(split(c, &args, g.args.as_ref(), args_unknown));
    }

    // Paths (P-2).
    let mut exe = None;
    if opts.check_paths && !cwd.unknown {
        if c.ev.host().is_dir(&cwd.text) {
            let path_env = env
                .iter()
                .find(|e| e.name == "PATH")
                .map(|e| e.value.text.clone());
            let check = |c: &mut Collector<'_, '_>, word: &Rendered, at: &crate::diag::Origin| {
                if word.unknown {
                    return None;
                }
                match resolve_executable(c.ev.host(), &cwd.text, &word.text, path_env.as_deref()) {
                    Ok(p) => Some(p),
                    Err(m) => {
                        c.error(at, "path::exec", m);
                        None
                    }
                }
            };
            if !g.shell {
                let _ = check(c, &exec, &g.exec.at);
            }
            if let Some(first) = argv.first().cloned() {
                let at = if g.shell {
                    &app.shell.at
                } else {
                    g.prefix
                        .as_ref()
                        .filter(|_| !prefix.is_empty())
                        .map_or(&g.exec.at, |p| &p.at)
                };
                exe = check(c, &first, at);
            }
        } else {
            c.error(
                &g.working_dir.at,
                "path::working_dir",
                format!("working directory `{}` does not exist", cwd.display()),
            );
        }
    }

    let plan = LaunchPlan {
        group,
        group_name: g.name.clone(),
        stage: g.stage.and_then(|s| app.stage(s)).map(|s| s.name.clone()),
        index,
        argv,
        exe,
        cwd,
        env,
        stdin: g.stdin,
        output: match &g.output {
            Output::Log => OutputPlan::Log,
            Output::Null => OutputPlan::Null,
            Output::Inherit => OutputPlan::Inherit,
            Output::File(t) => {
                let path = c.text(t, scope);
                if !path.unknown && !path.text.contains('/') {
                    c.error(
                        &t.at,
                        "group::option",
                        format!(
                            "output `{0}` is not `log`, `null` or `inherit`; for a file of that \
                             name write `./{0}`",
                            path.display()
                        ),
                    );
                }
                OutputPlan::File(path)
            }
        },
        stdout_level: g.stdout_level,
        stderr_level: g.stderr_level,
        ready_line: g.ready.as_ref().is_some_and(|r| r.line.is_some()),
        signal_group: g.signal_group,
        nice: g.nice.as_ref().map(|n| c.i32(n, scope)),
        limits: c.limits(&g.limits, scope),
        death_signal: g.death_signal,
        settings: g.managed.then(|| {
            let mut s: Vec<(String, Rendered)> = g
                .settings
                .iter()
                .map(|(k, t)| (k.clone(), c.text(t, scope)))
                .collect();
            if !g.read_only.is_empty() {
                s.push((
                    READ_ONLY_SETTING.to_owned(),
                    Rendered::plain(read_only_names(app, g)),
                ));
            }
            s
        }),
        pre_check: g.pre_check.as_ref().map(|p| CheckPlan {
            command: c.text(&p.command, scope),
            expect_exit: c.i32(&p.expect_exit, scope),
            retries: c.u32(&p.retries, scope),
            interval: c.dur(&p.interval, scope),
            timeout: c.dur(&p.timeout, scope),
        }),
        settle: c.dur(&g.settle, scope),
        max_runtime: g.max_runtime.as_ref().map(|d| c.dur(d, scope)),
        secret_args: secret_on_line && !g.allow_secret_args,
        complete: !c.incomplete,
    };
    c.incomplete |= before;
    Some(plan)
}

/// The managed setting that tells a group's instances which maps to open
/// read-only (spec §11.8, BB-11); `PINOUT_READ_ONLY` tells every instance.
pub const READ_ONLY_SETTING: &str = "read_only";

/// A group's `read_only` maps, comma-separated, by their logical names.
fn read_only_names(app: &App, g: &crate::model::Group) -> String {
    let names: Vec<&str> = g
        .read_only
        .iter()
        .filter_map(|o| app.object(*o))
        .map(|o| o.name.as_str())
        .collect();
    names.join(",")
}

/// A ready check, rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyPlan {
    /// Shell command.
    pub command: Option<Rendered>,
    /// TCP address to connect to (P-6d).
    pub tcp: Option<Rendered>,
    /// Path that must exist (P-6d).
    pub file: Option<Rendered>,
    /// Pattern an output line must match (P-6d).
    pub line: Option<Rendered>,
    /// Exit status that means success.
    pub expect_exit: i32,
    /// Extra attempts.
    pub retries: u32,
    /// Time between attempts.
    pub interval: Duration,
    /// Time allowed per attempt.
    pub timeout: Duration,
    /// Wait for the managed `ready` message.
    pub notify: bool,
    /// Time allowed for it.
    pub notify_timeout: Duration,
}

/// The address a `ready.tcp` check connects to (P-6d): `port` means
/// `127.0.0.1:port`; otherwise `host:port`, where the host is a name, an
/// IPv4 address or a bracketed IPv6 address.
///
/// # Errors
///
/// What is wrong with it, for a validation error or the log.
pub fn tcp_address(text: &str) -> Result<String, String> {
    let port = |p: &str| match p.parse::<u16>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("`{p}` is not a port number (1 to 65535)")),
    };
    let text = text.trim();
    if text.bytes().all(|b| b.is_ascii_digit()) && !text.is_empty() {
        return port(text).map(|n| format!("127.0.0.1:{n}"));
    }
    let Some((host, p)) = text.rsplit_once(':') else {
        return Err(format!("`{text}` is not `port` or `host:port`"));
    };
    if host.is_empty() || host.contains(char::is_whitespace) {
        return Err(format!("`{text}` has no host before the port"));
    }
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        return Err(format!(
            "`{text}`: write an IPv6 address in brackets, `[::1]:{p}`"
        ));
    }
    port(p).map(|_| text.to_owned())
}

/// What is wrong with the rendered built-in ready checks of an instance
/// (P-6d): the key, and why. Unknown (dry-run) values are not judged.
#[must_use]
pub fn ready_problem(ready: &ReadyPlan) -> Option<(&'static str, String)> {
    if let Some(t) = ready.tcp.as_ref().filter(|t| !t.unknown) {
        if let Err(e) = tcp_address(&t.text) {
            return Some(("tcp", e));
        }
    }
    if let Some(t) = ready.line.as_ref().filter(|t| !t.unknown) {
        if let Err(e) = regex_lite::Regex::new(&t.text) {
            return Some(("line", format!("not a regular expression: {e}")));
        }
    }
    if let Some(t) = ready.file.as_ref().filter(|t| !t.unknown) {
        if t.text.is_empty() {
            return Some(("file", "the path is empty".to_owned()));
        }
    }
    None
}

/// An action, rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionPlanKind {
    /// Add a vector of fields to a queue.
    QueuePut {
        /// Physical queue name.
        queue: Rendered,
        /// Fields.
        fields: Vec<Rendered>,
    },
    /// Put into a map.
    MapPut {
        /// Physical map name.
        map: Rendered,
        /// Key.
        key: Rendered,
        /// Value.
        value: Rendered,
    },
    /// Remove from a map.
    MapRemove {
        /// Physical map name.
        map: Rendered,
        /// Key.
        key: Rendered,
    },
}

/// An on-ready or on-stop action, rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionPlan {
    /// What to do.
    pub kind: ActionPlanKind,
    /// A failure fails the start.
    pub required: bool,
}

/// A step's action, rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepPlanAction {
    /// Run a shell command.
    Shell {
        /// The command.
        command: Rendered,
        /// Time allowed.
        timeout: Duration,
    },
    /// Add an item to a queue.
    Queue {
        /// Physical queue name.
        queue: Rendered,
        /// The item.
        command: Rendered,
    },
    /// SIGTERM.
    Terminate,
    /// SIGKILL.
    Kill,
    /// A named signal.
    Signal(Signal),
    /// Send `stop` on the managed channel.
    Request,
}

/// A stop or restart step, rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepPlan {
    /// What to do.
    pub action: StepPlanAction,
    /// Time to wait for exit before the step runs.
    pub wait: Duration,
}

/// The parts of a slot's plan that may use `pinout.instance_pid`, so they
/// are rendered once the process has been spawned (NS-6a).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatePlan {
    /// Ready check.
    pub ready: Option<ReadyPlan>,
    /// On-ready actions.
    pub on_ready: Vec<ActionPlan>,
    /// On-stop actions.
    pub on_stop: Vec<ActionPlan>,
    /// Stop sequence.
    pub stop: Vec<StepPlan>,
    /// Restart sequence; `None` means the stop sequence.
    pub restart: Option<Vec<StepPlan>>,
    /// False if a value was unknown (dry run only).
    pub complete: bool,
}

fn steps(c: &mut Collector<'_, '_>, list: &[Step], at: ScopeId) -> Vec<StepPlan> {
    list.iter()
        .map(|s| StepPlan {
            wait: s.wait.as_ref().map(|w| c.dur(w, at)).unwrap_or_default(),
            action: match &s.action {
                StepAction::Shell { command, timeout } => StepPlanAction::Shell {
                    command: c.text(command, at),
                    timeout: c.dur(timeout, at),
                },
                StepAction::Queue { queue, command } => StepPlanAction::Queue {
                    queue: c.text(queue, at),
                    command: c.text(command, at),
                },
                StepAction::Terminate => StepPlanAction::Terminate,
                StepAction::Kill => StepPlanAction::Kill,
                StepAction::Signal(s) => StepPlanAction::Signal(*s),
                StepAction::Request => StepPlanAction::Request,
            },
        })
        .collect()
}

fn actions(c: &mut Collector<'_, '_>, list: &[Action], at: ScopeId) -> Vec<ActionPlan> {
    list.iter()
        .map(|a| ActionPlan {
            required: a.required,
            kind: match &a.kind {
                ActionKind::QueuePut { queue, fields } => ActionPlanKind::QueuePut {
                    queue: c.text(queue, at),
                    fields: fields.iter().map(|f| c.text(f, at)).collect(),
                },
                ActionKind::MapPut { map, key, value } => ActionPlanKind::MapPut {
                    map: c.text(map, at),
                    key: c.text(key, at),
                    value: c.text(value, at),
                },
                ActionKind::MapRemove { map, key } => ActionPlanKind::MapRemove {
                    map: c.text(map, at),
                    key: c.text(key, at),
                },
            },
        })
        .collect()
}

/// Renders the late parts of a slot's plan. Call it after
/// [`crate::vars::scope::Scopes::bind_pid`]; pins made before are reused, so
/// `${port}` here is the port the process was launched with.
pub fn late_plan(c: &mut Collector<'_, '_>, scope: ScopeId) -> Option<LatePlan> {
    let app: &App = c.ev.app();
    let Some(ScopeKind::Instance { group, .. }) = c.ev.scopes().kind(scope) else {
        return None;
    };
    let g = app.group(group)?;
    let before = c.incomplete;
    c.incomplete = false;
    let plan = LatePlan {
        ready: g.ready.as_ref().map(|r| ReadyPlan {
            command: r.command.as_ref().map(|t| c.text(t, scope)),
            tcp: r.tcp.as_ref().map(|t| c.text(t, scope)),
            file: r.file.as_ref().map(|t| c.text(t, scope)),
            line: r.line.as_ref().map(|t| c.text(t, scope)),
            expect_exit: c.i32(&r.expect_exit, scope),
            retries: c.u32(&r.retries, scope),
            interval: c.dur(&r.interval, scope),
            timeout: c.dur(&r.timeout, scope),
            notify: r.notify,
            notify_timeout: c.dur(&r.notify_timeout, scope),
        }),
        on_ready: actions(c, &g.on_ready, scope),
        on_stop: actions(c, &g.on_stop, scope),
        stop: steps(c, &g.stop, scope),
        restart: g
            .restart_seq
            .as_ref()
            .and_then(|r| r.steps.as_ref())
            .map(|s| steps(c, s, scope)),
        complete: !c.incomplete,
    };
    c.incomplete |= before;
    Some(plan)
}
