//! The status and describe documents (spec §12.5; O-5, I-1, I-2).
//!
//! The core knows the lifecycle; the runtime knows what it measures
//! (object metrics, what managed processes reported, dropped
//! notifications). The runtime hands its part over as a [`RuntimeInput`]:
//!
//! - for the `status` and `describe` commands the core asks for it with
//!   [`crate::Effect::GatherStatus`] and replies when
//!   [`crate::Event::StatusInput`] arrives;
//! - for HTTP the runtime calls [`Core::status`] or [`Core::describe`]
//!   directly.
//!
//! Both documents start with the format version `"v": 1` (X-4). Values
//! that are secret, or derived from a secret, appear as `"***"` (P-11e).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::Serialize;
use serde_json::Value as Json;

use crate::app::{AppState, Core, Cx, GroupRt};
use crate::control::{Reply, ReplyTo};
use crate::event::{Effect, SlotId, Time};
use crate::model::LogLevel;
use crate::objects::ObjectOptions;
use crate::plan::{CriticalPlan, ObjectPlan};
use crate::slot::Slot;
use crate::vars::secret::REDACTED;
use crate::vars::value::{Rendered, Tagged, Value};

/// The format version of both documents (X-4).
pub const VERSION: u32 = 1;

/// Which document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DocKind {
    /// The status document.
    Status,
    /// The describe document.
    Describe {
        /// With the metric samples of each object (`describe history`).
        history: bool,
    },
}

/// One sample of an object's metrics (I-3).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ObjectSample {
    /// Wall-clock time of the sample, in milliseconds since the epoch.
    pub at_ms: u64,
    /// Items in a queue, entries in a map.
    pub count: Option<u64>,
    /// Time since the object was last used.
    pub idle_ms: Option<u64>,
    /// Age of a queue's oldest item.
    pub head_age_ms: Option<u64>,
    /// Maps: the shared memory the map occupies, in bytes (I-3). Left
    /// out for other kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

/// What pinout measured of an instance's process (I-3). A value that
/// could not be read is left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct ResourcesDoc {
    /// Processor time used so far.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_ms: Option<u64>,
    /// Resident memory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rss_bytes: Option<u64>,
}

/// What the runtime knows about one object.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ObjectInput {
    /// Logical name.
    pub logical: String,
    /// The latest sample.
    pub latest: ObjectSample,
    /// Earlier samples, oldest first; used by `describe history`.
    pub history: Vec<ObjectSample>,
}

/// What the runtime knows about one instance.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SlotInput {
    /// Group name.
    pub group: String,
    /// Slot index.
    pub index: u32,
    /// What a managed process last reported as its status.
    pub status: Option<String>,
    /// What was measured of the process.
    pub resources: ResourcesDoc,
    /// The managed settings in force, if they differ from those the
    /// instance was started with (after `set`). Secret values must be
    /// given as `***`.
    pub settings: Option<Vec<(String, String)>>,
}

/// The runtime's part of a status or describe document. Everything is
/// optional: what is missing is shown as `null`, zero or empty.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RuntimeInput {
    /// Notifications that could not be written (O-7a).
    pub notifications_dropped: u64,
    /// Object metrics.
    pub objects: Vec<ObjectInput>,
    /// Per-instance data.
    pub slots: Vec<SlotInput>,
    /// Copies the fan-outs dropped (BB-7, spec §11.5): one entry per
    /// fan-out and lossy output that has dropped anything.
    pub fanout_drops: Vec<FanoutDrops>,
    /// Lines the output taps dropped (I-4, spec §12.6): one entry per
    /// output tap in place.
    pub output_tap_drops: Vec<OutputTapDrops>,
}

/// Lines an output tap could not add to its queue because the observer
/// was not reading fast enough (I-4, spec §12.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputTapDrops {
    /// The tap id.
    pub tap: u64,
    /// Lines dropped since the tap started.
    pub dropped: u64,
}

/// Copies a fan-out could not write to one of its outputs because that
/// queue was full (BB-7, spec §11.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FanoutDrops {
    /// The fan-out's name in the config.
    pub fanout: String,
    /// Logical name of the output queue.
    pub output: String,
    /// Copies dropped since pinout started.
    pub dropped: u64,
}

/// `app` of the document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppDoc {
    /// The application id.
    pub id: String,
    /// pinout's pid.
    pub pid: u32,
    /// `starting`, `running`, `stopping` or `exited`.
    pub state: &'static str,
    /// Running with a failed instance in a non-critical group (S-5b).
    pub degraded: bool,
    /// Seconds since pinout started the application.
    pub uptime_s: u64,
    /// Notifications that could not be written (O-7a).
    pub notifications_dropped: u64,
    /// The overlay applied (spec §9 step 6); left out without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay: Option<OverlayDoc>,
}

/// The overlay applied (spec §9 step 6, C-7f).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverlayDoc {
    /// Its path, as the command gave it.
    pub path: String,
    /// Seconds since it was applied.
    pub since_s: u64,
    /// The groups it names.
    pub groups: Vec<String>,
}

/// What `describe` adds to a slot.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SlotDetail {
    /// The command line.
    pub argv: Vec<String>,
    /// The working directory.
    pub working_dir: String,
    /// The environment the configuration sets (what is inherited from
    /// pinout's own environment is not listed).
    pub env: serde_json::Map<String, Json>,
    /// The managed settings in force; `null` if the group is not managed.
    pub settings: Option<serde_json::Map<String, Json>>,
}

/// One instance.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SlotDoc {
    /// Slot index.
    pub index: u32,
    /// `idle`, `starting`, `ready`, `stopping`, `backoff`, `exited`,
    /// `failed` or `stopped`.
    pub state: &'static str,
    /// The process, if one is running.
    pub pid: Option<u32>,
    /// Number of launches so far.
    pub generation: u64,
    /// Seconds since the current process was started; `null` without one.
    pub uptime_s: Option<u64>,
    /// Launches after the first.
    pub restarts: u64,
    /// How the last process ended.
    pub last_exit: Option<String>,
    /// The values pinned for the instance, and its overrides.
    pub vars: serde_json::Map<String, Json>,
    /// What a managed process last reported.
    pub status: Option<String>,
    /// The metrics the managed process last reported, by name.
    pub metrics: BTreeMap<String, Json>,
    /// Messages of the managed process dropped for coming too fast.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_dropped: Option<u64>,
    /// What pinout measured of the process.
    pub resources: ResourcesDoc,
    /// Describe only.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub detail: Option<SlotDetail>,
}

/// One group.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GroupDoc {
    /// Group name.
    pub name: String,
    /// `false`, `true`, or `{"min_ready": n}`.
    pub critical: Json,
    /// Number of slots.
    pub instances: u32,
    /// Number of ready slots.
    pub ready: u32,
    /// The slots, by index.
    pub slots: Vec<SlotDoc>,
}

/// One stage.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StageDoc {
    /// Stage name.
    pub name: String,
    /// `pending`, `starting`, `started`, `stopping` or `stopped`.
    pub state: &'static str,
    /// Its groups.
    pub groups: Vec<GroupDoc>,
}

/// One object.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ObjectDoc {
    /// Logical name.
    pub logical: String,
    /// Kind.
    pub kind: &'static str,
    /// Physical name.
    pub physical: String,
    /// Ownership.
    pub ownership: &'static str,
    /// Items in a queue, entries in a map.
    pub count: Option<u64>,
    /// Time since last use.
    pub idle_ms: Option<u64>,
    /// Age of a queue's oldest item.
    pub head_age_ms: Option<u64>,
    /// Maps: the shared memory the map occupies, in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Describe only: the options.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Json>,
    /// `describe history` only: the samples, oldest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<ObjectSample>>,
}

/// An edge of the data-flow graph (I-2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Edge {
    /// The group that writes; absent if nothing declares a write, and on
    /// inferred edges.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The object.
    pub object: String,
    /// The group that reads; absent likewise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// True if it comes from `reads` and `writes`; false if it was
    /// inferred from a template that names the object.
    pub declared: bool,
    /// On inferred edges: the group whose templates name the object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// The status document, and with `graph` the describe document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusDoc {
    /// Format version (X-4).
    pub v: u32,
    /// The application.
    pub app: AppDoc,
    /// The stages, in start order.
    pub stages: Vec<StageDoc>,
    /// The tool groups.
    pub tools: Vec<GroupDoc>,
    /// The objects, in creation order.
    pub objects: Vec<ObjectDoc>,
    /// Describe only: the data-flow graph.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<Vec<Edge>>,
    /// The taps in place (MP-9, I-4); left out when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub taps: Vec<TapDoc>,
    /// Copies dropped by the fan-outs (BB-7); left out when there are
    /// none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fanout_drops: Vec<FanoutDrops>,
    /// Commands held for approval (I-7); left out when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<crate::control::held::HeldDoc>,
}

/// A tap (spec §10.7, §12.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TapDoc {
    /// The tap id.
    pub id: u64,
    /// `queue` or `output`.
    pub kind: &'static str,
    /// The tapped queue, or the selector of an output tap.
    pub of: String,
    /// One of [`crate::managed::tap::SHOWN_PHASES`].
    pub phase: &'static str,
    /// Physical name of the queue an observer reads.
    pub queue: String,
    /// Queue taps: physical name of the tap queue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tap_queue: Option<String>,
    /// Copies the tee of a queue tap could not write, or lines an output
    /// tap could not add to its queue; left out when not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped: Option<u64>,
}

impl StatusDoc {
    /// The document as JSON.
    #[must_use]
    pub fn to_json(&self) -> Json {
        serde_json::to_value(self).unwrap_or(Json::Null)
    }

    /// The document as text for a terminal.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let a = &self.app;
        let _ = writeln!(
            out,
            "{} (pid {}): {}{}, up {}",
            a.id,
            a.pid,
            a.state,
            if a.degraded { ", degraded" } else { "" },
            span(a.uptime_s)
        );
        if let Some(o) = &a.overlay {
            let _ = write!(out, "overlay {} since {}", o.path, span(o.since_s));
            if !o.groups.is_empty() {
                let _ = write!(out, ": {}", o.groups.join(", "));
            }
            out.push('\n');
        }
        if a.notifications_dropped > 0 {
            let _ = writeln!(out, "notifications dropped: {}", a.notifications_dropped);
        }
        for d in &self.fanout_drops {
            let _ = writeln!(
                out,
                "fan-out {}: {} copies for {} dropped",
                d.fanout, d.dropped, d.output
            );
        }
        for h in &self.held {
            let _ = writeln!(
                out,
                "held {} from group {} for {}: {}",
                h.id,
                h.group,
                span(h.age_s),
                h.command
            );
        }
        for t in &self.taps {
            let _ = write!(
                out,
                "tap {} ({} of {}): {}, on {}",
                t.id, t.kind, t.of, t.phase, t.queue
            );
            if let Some(n) = t.dropped {
                let _ = write!(out, ", {n} dropped");
            }
            out.push('\n');
        }
        for s in &self.stages {
            let _ = writeln!(out, "stage {}: {}", s.name, s.state);
            for g in &s.groups {
                group_text(&mut out, g);
            }
        }
        if !self.tools.is_empty() {
            let _ = writeln!(out, "tools:");
            for g in &self.tools {
                group_text(&mut out, g);
            }
        }
        if !self.objects.is_empty() {
            let _ = writeln!(out, "objects:");
        }
        for o in &self.objects {
            let _ = write!(
                out,
                "  {} ({} {}, {})",
                o.logical, o.kind, o.physical, o.ownership
            );
            for (label, v) in [
                ("count", o.count),
                ("idle_ms", o.idle_ms),
                ("head_age_ms", o.head_age_ms),
                ("size_bytes", o.size_bytes),
            ] {
                if let Some(v) = v {
                    let _ = write!(out, " {label}={v}");
                }
            }
            if let Some(opts) = o.options.as_ref().and_then(Json::as_object) {
                for (k, v) in opts {
                    let _ = write!(out, " {k}={v}");
                }
            }
            out.push('\n');
            for h in o.history.iter().flatten() {
                let _ = writeln!(
                    out,
                    "    at {}: count={} idle_ms={} head_age_ms={}",
                    h.at_ms,
                    opt(h.count),
                    opt(h.idle_ms),
                    opt(h.head_age_ms)
                );
            }
        }
        if let Some(graph) = &self.graph {
            let _ = writeln!(out, "graph:");
            for e in graph {
                if e.declared {
                    let _ = writeln!(
                        out,
                        "  {} -> [{}] -> {}",
                        e.from.as_deref().unwrap_or("?"),
                        e.object,
                        e.to.as_deref().unwrap_or("?")
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "  {} -- [{}] (inferred)",
                        e.group.as_deref().unwrap_or("?"),
                        e.object
                    );
                }
            }
        }
        out
    }
}

fn opt(v: Option<u64>) -> String {
    v.map_or_else(|| "-".to_owned(), |v| v.to_string())
}

/// `1d2h`, `3h4m`, `5m6s`, `7s`.
fn span(secs: u64) -> String {
    let (d, h, m, s) = (
        secs / 86_400,
        secs % 86_400 / 3600,
        secs % 3600 / 60,
        secs % 60,
    );
    if d > 0 {
        format!("{d}d{h}h")
    } else if h > 0 {
        format!("{h}h{m}m")
    } else if m > 0 {
        format!("{m}m{s}s")
    } else {
        format!("{s}s")
    }
}

fn group_text(out: &mut String, g: &GroupDoc) {
    let critical = match &g.critical {
        Json::Bool(true) => ", critical".to_owned(),
        Json::Object(o) => o
            .get("min_ready")
            .map(|n| format!(", min_ready {n}"))
            .unwrap_or_default(),
        _ => String::new(),
    };
    let _ = writeln!(
        out,
        "  {}: {}/{} ready{critical}",
        g.name, g.ready, g.instances
    );
    for s in &g.slots {
        let _ = write!(out, "    {}#{} {}", g.name, s.index, s.state);
        if let Some(pid) = s.pid {
            let _ = write!(out, " pid {pid}");
        }
        if let Some(up) = s.uptime_s {
            let _ = write!(out, " up {}", span(up));
        }
        if s.restarts > 0 {
            let _ = write!(out, " restarts {}", s.restarts);
        }
        if let Some(e) = &s.last_exit {
            let _ = write!(out, " last exit: {e}");
        }
        if let Some(st) = &s.status {
            let _ = write!(out, " status: {st}");
        }
        out.push('\n');
        if !s.vars.is_empty() {
            let vars: Vec<String> = s.vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
            let _ = writeln!(out, "      vars: {}", vars.join(" "));
        }
        if let Some(d) = &s.detail {
            let _ = writeln!(out, "      argv: {}", d.argv.join(" "));
            let _ = writeln!(out, "      working_dir: {}", d.working_dir);
            for (k, v) in &d.env {
                let _ = writeln!(out, "      env {k}={}", v.as_str().unwrap_or_default());
            }
            for (k, v) in d.settings.iter().flatten() {
                let _ = writeln!(out, "      setting {k}={}", v.as_str().unwrap_or_default());
            }
        }
    }
}

fn value_json(v: &Value) -> Json {
    match v {
        Value::Str(s) => Json::String(s.clone()),
        Value::Int(i) => Json::from(*i),
        Value::Float(f) => serde_json::Number::from_f64(*f).map_or(Json::Null, Json::Number),
        Value::Bool(b) => Json::Bool(*b),
        Value::List(l) => Json::Array(l.iter().map(value_json).collect()),
        Value::Table(t) => {
            Json::Object(t.iter().map(|(k, v)| (k.clone(), value_json(v))).collect())
        }
    }
}

fn tagged_json(t: &Tagged) -> Json {
    if t.secret {
        Json::String(REDACTED.to_owned())
    } else {
        value_json(&t.value)
    }
}

fn shown(r: &Rendered) -> String {
    r.display().to_owned()
}

fn millis(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn options_json(o: &ObjectOptions) -> Json {
    let mut m = serde_json::Map::new();
    match o {
        ObjectOptions::Queue(q) => {
            m.insert("max_depth".to_owned(), q.max_depth.into());
            m.insert("discard".to_owned(), q.discard.into());
            m.insert("limit_lifo".to_owned(), q.limit_lifo.into());
            if let Some(d) = q.target_delay {
                m.insert("target_delay_ms".to_owned(), millis(d).into());
            }
            if let Some(d) = q.time_limit {
                m.insert("time_limit_ms".to_owned(), millis(d).into());
            }
            if let Some(l) = q.level {
                m.insert("level".to_owned(), l.into());
            }
        }
        ObjectOptions::Map(o) => {
            m.insert("max_size".to_owned(), o.max_size.into());
            m.insert(
                "when_full".to_owned(),
                match o.when_full {
                    crate::model::WhenFull::Evict => "evict",
                    crate::model::WhenFull::Fail => "fail",
                }
                .into(),
            );
        }
        ObjectOptions::None => {}
    }
    Json::Object(m)
}

/// The data-flow graph of a set of groups (I-2): for every object, an
/// edge from each group that declares a write to each group that declares
/// a read; a one-sided edge where only one side is declared; and an
/// undirected edge, `declared: false`, for a group whose templates name
/// the object without declaring a direction.
#[must_use]
pub fn graph<'a>(
    objects: impl IntoIterator<Item = &'a str>,
    groups: &[&crate::reload::fingerprint::GroupImage],
) -> Vec<Edge> {
    let mut out = Vec::new();
    for o in objects {
        let has = |list: &[String]| list.iter().any(|x| x == o);
        let writers: Vec<&str> = groups
            .iter()
            .filter(|g| has(&g.writes))
            .map(|g| g.name.as_str())
            .collect();
        let readers: Vec<&str> = groups
            .iter()
            .filter(|g| has(&g.reads))
            .map(|g| g.name.as_str())
            .collect();
        let edge = |from: Option<&str>, to: Option<&str>| Edge {
            from: from.map(str::to_owned),
            object: o.to_owned(),
            to: to.map(str::to_owned),
            declared: true,
            group: None,
        };
        if readers.is_empty() {
            out.extend(writers.iter().map(|w| edge(Some(w), None)));
        } else if writers.is_empty() {
            out.extend(readers.iter().map(|r| edge(None, Some(r))));
        } else {
            for w in &writers {
                out.extend(readers.iter().map(|r| edge(Some(w), Some(r))));
            }
        }
        for g in groups {
            if g.uses.contains(o) && !has(&g.reads) && !has(&g.writes) {
                out.push(Edge {
                    from: None,
                    object: o.to_owned(),
                    to: None,
                    declared: false,
                    group: Some(g.name.clone()),
                });
            }
        }
    }
    out
}

impl Core {
    fn app_state_name(&self) -> &'static str {
        match self.state {
            AppState::Init | AppState::StartHooks | AppState::Creating | AppState::Starting => {
                "starting"
            }
            AppState::Running => "running",
            AppState::Stopping | AppState::ExitHooks | AppState::Destroying => "stopping",
            AppState::Exited => "exited",
        }
    }

    fn stage_state_name(&self, i: usize) -> &'static str {
        match self.state {
            AppState::Init | AppState::StartHooks | AppState::Creating => "pending",
            AppState::Starting if i < self.stage => "started",
            AppState::Starting if i == self.stage => "starting",
            AppState::Starting => "pending",
            AppState::Running => "started",
            AppState::Stopping if i < self.stage => "started",
            AppState::Stopping if i == self.stage => "stopping",
            AppState::Stopping | AppState::ExitHooks | AppState::Destroying | AppState::Exited => {
                "stopped"
            }
        }
    }

    fn slot_doc(
        &self,
        now: Time,
        g: &GroupRt,
        s: &Slot,
        input: &RuntimeInput,
        describe: bool,
    ) -> SlotDoc {
        let rt = input
            .slots
            .iter()
            .find(|x| x.group == g.name && x.index == s.index);
        let mut vars = serde_json::Map::new();
        if let Some((scopes, scope)) = self.slot_scope(s) {
            for (_, name, value) in scopes.pins(scope) {
                vars.insert(name.to_owned(), tagged_json(value));
            }
            for (name, value) in scopes.overrides(scope) {
                vars.insert(name.to_owned(), tagged_json(value));
            }
        } else {
            for (name, value) in &s.overrides {
                vars.insert(name.clone(), tagged_json(value));
            }
        }
        vars.sort_keys();
        let detail = describe.then(|| {
            let plan = s.plan.as_deref();
            SlotDetail {
                argv: plan
                    .map(|p| p.argv.iter().map(shown).collect())
                    .unwrap_or_default(),
                working_dir: plan.map(|p| shown(&p.cwd)).unwrap_or_default(),
                env: plan
                    .map(|p| {
                        p.env
                            .iter()
                            .filter(|e| !e.inherited)
                            .map(|e| (e.name.clone(), Json::String(shown(&e.value))))
                            .collect()
                    })
                    .unwrap_or_default(),
                // The core knows the settings in force (MP-4, I-1): the
                // plan's, as changed by `set` and by taps.
                settings: self
                    .managed_settings_shown(s.id)
                    .map(|list| {
                        list.into_iter()
                            .map(|(k, v)| (k, Json::String(v)))
                            .collect()
                    })
                    .or_else(|| {
                        rt.and_then(|r| r.settings.as_ref()).map(|list| {
                            list.iter()
                                .map(|(k, v)| (k.clone(), Json::String(v.clone())))
                                .collect()
                        })
                    })
                    .or_else(|| {
                        plan.and_then(|p| p.settings.as_ref()).map(|list| {
                            list.iter()
                                .map(|(k, v)| (k.clone(), Json::String(shown(v))))
                                .collect()
                        })
                    }),
            }
        });
        SlotDoc {
            index: s.index,
            state: s.state.display(),
            pid: s.pid,
            generation: s.launches,
            uptime_s: s
                .spawned_at
                .filter(|_| s.pid.is_some())
                .map(|t| now.since(t).as_secs()),
            restarts: s.launches.saturating_sub(1),
            last_exit: s.last_exit.map(|e| e.to_string()),
            vars,
            // MP-6: the latest `status` and `metric` of the managed
            // process.
            status: rt
                .and_then(|r| r.status.clone())
                .or_else(|| s.managed.status.clone()),
            metrics: s
                .managed
                .metrics
                .iter()
                .filter_map(|(k, v)| {
                    serde_json::Number::from_f64(*v).map(|n| (k.clone(), Json::Number(n)))
                })
                .collect(),
            messages_dropped: Some(s.managed.dropped).filter(|n| *n > 0),
            resources: rt.map(|r| r.resources).unwrap_or_default(),
            detail,
        }
    }

    fn group_doc(&self, now: Time, g: &GroupRt, input: &RuntimeInput, describe: bool) -> GroupDoc {
        let mut slots: Vec<&Slot> = g.slots.iter().filter_map(|id| self.slots.get(id)).collect();
        slots.sort_by_key(|s| s.index);
        GroupDoc {
            name: g.name.clone(),
            critical: match g.plan.critical {
                CriticalPlan::No => Json::Bool(false),
                CriticalPlan::All => Json::Bool(true),
                CriticalPlan::MinReady(n) => serde_json::json!({ "min_ready": n }),
            },
            instances: u32::try_from(slots.len()).unwrap_or(u32::MAX),
            ready: g.ready,
            slots: slots
                .into_iter()
                .map(|s| self.slot_doc(now, g, s, input, describe))
                .collect(),
        }
    }

    fn object_doc(p: &ObjectPlan, input: &RuntimeInput, kind: DocKind) -> ObjectDoc {
        let rt = input.objects.iter().find(|o| o.logical == p.name);
        let latest = rt.map(|o| o.latest.clone()).unwrap_or_default();
        ObjectDoc {
            logical: p.name.clone(),
            kind: p.kind.as_str(),
            physical: shown(&p.physical),
            ownership: p.ownership.as_str(),
            count: latest.count,
            idle_ms: latest.idle_ms,
            head_age_ms: latest.head_age_ms,
            size_bytes: latest.size_bytes,
            options: matches!(kind, DocKind::Describe { .. }).then(|| options_json(&p.options)),
            history: matches!(kind, DocKind::Describe { history: true })
                .then(|| rt.map(|o| o.history.clone()).unwrap_or_default()),
        }
    }

    /// Builds a document. `pid` is pinout's own.
    #[must_use]
    pub fn document(&self, now: Time, pid: u32, kind: DocKind, input: &RuntimeInput) -> StatusDoc {
        let describe = matches!(kind, DocKind::Describe { .. });
        // A removed group is shown until its last instance is gone.
        let shown_groups = |stage: usize| -> Vec<GroupDoc> {
            self.groups
                .iter()
                .filter(|g| g.stage == stage && (g.installed || !g.slots.is_empty()))
                .map(|g| self.group_doc(now, g, input, describe))
                .collect()
        };
        let stages = self
            .stages
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                Some(StageDoc {
                    name: s.name.clone()?,
                    state: self.stage_state_name(i),
                    groups: shown_groups(i),
                })
            })
            .collect();
        let images: Vec<_> = self
            .groups
            .iter()
            .filter(|g| g.installed)
            .map(|g| &g.image)
            .collect();
        StatusDoc {
            v: VERSION,
            app: AppDoc {
                id: self.app_plan.id.display().to_owned(),
                pid,
                state: self.app_state_name(),
                degraded: self.degraded,
                uptime_s: self.started_at.map_or(0, |t| now.since(t).as_secs()),
                notifications_dropped: input.notifications_dropped,
                overlay: self.reload.overlay.as_ref().map(|o| OverlayDoc {
                    path: o.path.clone(),
                    since_s: now.since(o.since).as_secs(),
                    groups: o.groups.clone(),
                }),
            },
            stages,
            tools: shown_groups(self.nstages),
            objects: self
                .objects
                .objects
                .iter()
                .map(|p| Self::object_doc(p, input, kind))
                .collect(),
            graph: describe.then(|| {
                graph(
                    self.objects.objects.iter().map(|o| o.name.as_str()),
                    &images,
                )
            }),
            taps: self
                .tap_docs()
                .into_iter()
                .map(|mut t| {
                    if t.kind == "output" {
                        t.dropped = input
                            .output_tap_drops
                            .iter()
                            .find(|d| d.tap == t.id)
                            .map(|d| d.dropped);
                    }
                    t
                })
                .collect(),
            fanout_drops: input
                .fanout_drops
                .iter()
                .filter(|d| d.dropped > 0)
                .cloned()
                .collect(),
            held: self.held.docs(now),
        }
    }

    /// The status document (O-5).
    #[must_use]
    pub fn status(&self, now: Time, pid: u32, input: &RuntimeInput) -> StatusDoc {
        self.document(now, pid, DocKind::Status, input)
    }

    /// The describe document (I-1, I-2).
    #[must_use]
    pub fn describe(&self, now: Time, pid: u32, history: bool, input: &RuntimeInput) -> StatusDoc {
        self.document(now, pid, DocKind::Describe { history }, input)
    }

    /// `status` and `describe`: ask the runtime for its part.
    pub(crate) fn request_document(
        &mut self,
        kind: DocKind,
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) {
        let Some(to) = to else {
            // Nobody to answer.
            return;
        };
        self.next_request = self.next_request.saturating_add(1);
        let request = self.next_request;
        self.pending_docs.insert(request, (kind, to.clone()));
        cx.fx.push(Effect::Reply {
            to: to.clone(),
            reply: Reply::Accepted,
        });
        cx.fx.push(Effect::GatherStatus { request, kind });
    }

    /// Answer to [`Effect::GatherStatus`].
    pub(crate) fn on_status_input(&mut self, request: u64, input: &RuntimeInput, cx: &mut Cx<'_>) {
        let Some((kind, to)) = self.pending_docs.remove(&request) else {
            return;
        };
        let doc = self.document(cx.now, cx.host.pid(), kind, input);
        cx.fx.push(Effect::Reply {
            to,
            reply: Reply::Document {
                message: doc.to_text(),
                data: doc.to_json(),
            },
        });
    }

    /// `snapshot <object> [path]` (BB-2).
    pub(crate) fn request_snapshot(
        &mut self,
        object: &str,
        path: Option<String>,
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) -> Result<(), String> {
        let Some(plan) = self.objects.objects.iter().find(|o| o.name == object) else {
            return Err(format!("no object `{object}`"));
        };
        if plan.kind != crate::objects::ObjectKind::Map {
            return Err(format!(
                "object `{object}` is a {}; only a map can be snapshotted",
                plan.kind.as_str()
            ));
        }
        let Some(path) = path.or_else(|| plan.snapshot.as_ref().map(|p| p.text.clone())) else {
            return Err(format!(
                "object `{object}` has no `snapshot` path; give one: snapshot {object} <path>"
            ));
        };
        self.next_request = self.next_request.saturating_add(1);
        let request = self.next_request;
        self.pending_snapshots
            .insert(request, (object.to_owned(), path.clone(), to.cloned()));
        if let Some(to) = to {
            cx.fx.push(Effect::Reply {
                to: to.clone(),
                reply: Reply::Accepted,
            });
        }
        cx.fx.push(Effect::Snapshot {
            request,
            app: self.app_plan.id.text.clone(),
            object: object.to_owned(),
            physical: plan.physical.text.clone(),
            path,
        });
        Ok(())
    }

    /// Answer to [`Effect::Snapshot`].
    pub(crate) fn on_snapshot_done(
        &mut self,
        request: u64,
        result: Result<u64, String>,
        cx: &mut Cx<'_>,
    ) {
        let Some((object, path, to)) = self.pending_snapshots.remove(&request) else {
            return;
        };
        let (ok, message) = match result {
            Ok(n) => (
                true,
                format!("snapshot of `{object}`: {n} entries written to {path}"),
            ),
            Err(e) => (
                false,
                format!("snapshot of `{object}` to {path} failed: {e}"),
            ),
        };
        cx.log(
            if ok { LogLevel::Info } else { LogLevel::Error },
            message.clone(),
            None,
        );
        if let Some(to) = to {
            cx.fx.push(Effect::Reply {
                to,
                reply: Reply::Done { ok, message },
            });
        }
    }

    /// The slot ids of a group, for documents and tests.
    #[doc(hidden)]
    #[must_use]
    pub fn group_slot_ids(&self, group: &str) -> Vec<SlotId> {
        self.group_by_name(group)
            .and_then(|g| self.group_rt(g))
            .map(|g| g.slots.clone())
            .unwrap_or_default()
    }
}
