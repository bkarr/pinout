//! Reads the TOML tree into the model (spec §3). Structure, types and
//! names are checked here; meaning is checked in `check`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;

use super::vars::{check_var_name, read_vars};
use crate::diag::Origin;
use crate::model::{
    Action, ActionKind, App, COMMANDS, Check, ControlCfg, Critical, DurField, EVENTS, EventHook,
    Fanout, Finish, Group, GroupControl, GroupId, Health, Hook, Hooks, InheritEnv, InstanceEval,
    Job, Limits, Liveness, Lock, LogFormat, LogLevel, LogOutput, Logging, MapAccess, MapSpec, Num,
    Object, ObjectId, ObjectSpec, Output, Ownership, QueueSpec, Ready, RestartPolicy, RestartSeq,
    SeedEntry, Signal, Stage, StageId, StdinMode, Step, StepAction, Supervise, Text, VarDef, Watch,
    WhenFull,
};
use crate::objects::{KINDS, ObjectKind};
use crate::raw::{Cx, Node, NodeKind, TableR, Val};
use crate::vars::template::Template;

/// The model as read, before the global scope is merged.
pub(super) struct Draft {
    pub(super) app: App,
    pub(super) config_vars: IndexMap<String, VarDef>,
    pub(super) variable_files: Vec<Text>,
}

const LEVELS: &[(&str, LogLevel)] = &[
    ("debug", LogLevel::Debug),
    ("info", LogLevel::Info),
    ("warning", LogLevel::Warning),
    ("error", LogLevel::Error),
    ("critical", LogLevel::Critical),
];

const U32: i64 = u32::MAX as i64;
const COUNT: i64 = 65_535;

fn is_name(s: &str) -> bool {
    let b = s.as_bytes();
    b.first()
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn check_name(cx: &Cx<'_>, what: &str, name: &str, at: &Origin) {
    if !is_name(name) {
        cx.report(
            "names::invalid",
            at,
            format!("{what} name {name:?} must match [A-Za-z_][A-Za-z0-9_-]*"),
        );
    }
}

fn lit_text(text: &str, at: Origin) -> Text {
    Text {
        tpl: Template::parse(text).unwrap_or_default(),
        at,
    }
}

fn read_limits(table: Option<TableR<'_, '_, '_>>) -> Limits {
    let Some(mut t) = table else {
        return Limits::default();
    };
    let l = Limits {
        core: t.get("core").and_then(|v| v.limit_field()),
        stack: t.get("stack").and_then(|v| v.limit_field()),
        nofile: t.get("nofile").and_then(|v| v.limit_field()),
    };
    t.finish();
    l
}

fn read_env(table: Option<TableR<'_, '_, '_>>) -> IndexMap<String, Text> {
    read_named_texts(table, false)
}

/// A managed group's settings: like `env`, and a number or boolean is
/// taken as the text it reads as (MP-3).
fn read_settings(table: Option<TableR<'_, '_, '_>>) -> IndexMap<String, Text> {
    read_named_texts(table, true)
}

fn read_named_texts(table: Option<TableR<'_, '_, '_>>, scalars: bool) -> IndexMap<String, Text> {
    let mut out = IndexMap::new();
    let Some(mut t) = table else { return out };
    let cx = t.cx();
    for (name, key_at, v) in t.all() {
        if name.is_empty() || name.contains('=') || name.contains('\0') {
            cx.report(
                "names::invalid",
                &key_at,
                format!("{name:?} is not an environment variable name"),
            );
            continue;
        }
        let text = if scalars { v.scalar_text() } else { v.text() };
        if let Some(text) = text {
            out.insert(name.to_owned(), text);
        }
    }
    out
}

fn read_supervise(
    table: Option<TableR<'_, '_, '_>>,
    base: Option<&Supervise>,
    fallback: &Origin,
) -> Supervise {
    let def = |key: &str, ms: u64| DurField {
        spec: Num::Lit(Duration::from_millis(ms)),
        at: Origin {
            path: Arc::from(format!("{}.{key}", fallback.path)),
            ..fallback.clone()
        },
    };
    let base = base.cloned().unwrap_or_else(|| Supervise {
        backoff_initial: def("backoff_initial", 1_000),
        backoff_max: def("backoff_max", 60_000),
        backoff_reset: def("backoff_reset", 300_000),
        give_up_after: crate::model::IntField {
            spec: Num::Lit(5),
            min: 0,
            max: 1_000_000,
            at: Origin {
                path: Arc::from(format!("{}.give_up_after", fallback.path)),
                ..fallback.clone()
            },
        },
        give_up_window: def("give_up_window", 300_000),
        grace_min: def("grace_min", 5_000),
    });
    let Some(mut t) = table else { return base };
    let s = Supervise {
        backoff_initial: t.dur("backoff_initial").unwrap_or(base.backoff_initial),
        backoff_max: t.dur("backoff_max").unwrap_or(base.backoff_max),
        backoff_reset: t.dur("backoff_reset").unwrap_or(base.backoff_reset),
        give_up_after: t
            .int("give_up_after", 0, 1_000_000)
            .unwrap_or(base.give_up_after),
        give_up_window: t.dur("give_up_window").unwrap_or(base.give_up_window),
        grace_min: t.dur("grace_min").unwrap_or(base.grace_min),
    };
    t.finish();
    s
}

fn read_hook(v: &Val<'_, '_, '_>) -> Option<Hook> {
    if matches!(v.node.kind, NodeKind::Str(_)) {
        return Some(Hook {
            command: v.text()?,
            required: false,
            timeout: DurField {
                spec: Num::Lit(Duration::from_secs(60)),
                at: v.at.clone(),
            },
        });
    }
    let mut t = v.table()?;
    let command = t.req_text("command");
    let required = t.bool_or("required", false);
    let timeout = t.dur_or("timeout", 60_000);
    t.finish();
    Some(Hook {
        command: command?,
        required,
        timeout,
    })
}

fn read_hooks(table: Option<TableR<'_, '_, '_>>) -> Hooks {
    let Some(mut t) = table else {
        return Hooks::default();
    };
    let mut list = |key: &str| -> Vec<Hook> {
        t.get(key)
            .and_then(|v| v.array())
            .unwrap_or_default()
            .iter()
            .filter_map(read_hook)
            .collect()
    };
    let h = Hooks {
        at_start: list("at_start"),
        at_ready: list("at_ready"),
        at_exit: list("at_exit"),
    };
    t.finish();
    h
}

fn read_signal(v: &Val<'_, '_, '_>) -> Option<Signal> {
    let s = v.str()?;
    let sig = Signal::by_name(s);
    if sig.is_none() {
        v.cx.report(
            "config::value",
            &v.at,
            format!("{s:?} is not a known signal name"),
        );
    }
    sig
}

fn read_step(v: &Val<'_, '_, '_>) -> Option<Step> {
    #[derive(Clone, Copy)]
    enum A {
        Shell,
        Queue,
        Terminate,
        Kill,
        Signal,
        Request,
    }
    let mut t = v.table()?;
    let action = t.req("action").and_then(|a| {
        a.choice(&[
            ("shell", A::Shell),
            ("queue", A::Queue),
            ("terminate", A::Terminate),
            ("kill", A::Kill),
            ("signal", A::Signal),
            ("request", A::Request),
        ])
    });
    let wait = t.dur("wait");
    let action = match action {
        Some(A::Shell) => {
            let command = t.req_text("command");
            let timeout = t.dur_or("timeout", 60_000);
            command.map(|command| StepAction::Shell { command, timeout })
        }
        Some(A::Queue) => {
            let queue = t.req_text("queue");
            let command = t.req_text("command");
            queue
                .zip(command)
                .map(|(queue, command)| StepAction::Queue { queue, command })
        }
        Some(A::Terminate) => Some(StepAction::Terminate),
        Some(A::Kill) => Some(StepAction::Kill),
        Some(A::Signal) => t
            .req("signal")
            .and_then(|s| read_signal(&s))
            .map(StepAction::Signal),
        Some(A::Request) => Some(StepAction::Request),
        None => {
            // Avoid a cascade of unknown-key errors after a bad action.
            let _ = t.all();
            None
        }
    };
    t.finish();
    Some(Step {
        action: action?,
        wait,
        at: v.at.clone(),
    })
}

fn read_steps(v: Option<Val<'_, '_, '_>>) -> Option<Vec<Step>> {
    Some(v?.array()?.iter().filter_map(read_step).collect())
}

/// Reports a key of a later version: read, checked, and without effect.
fn not_implemented(cx: &Cx<'_>, at: &Origin, what: &str, instead: &str) {
    cx.report(
        "config::not_implemented",
        at,
        format!("{what} is accepted but not implemented in this version: {instead}"),
    );
}

fn read_action(v: &Val<'_, '_, '_>, on_stop: bool) -> Option<Action> {
    let mut t = v.table()?;
    let required = t.bool_or("required", false);
    if on_stop && required {
        v.cx.report(
            "group::on_stop_required",
            &t.key_origin("required"),
            "`required` has no effect in on_stop: a failed on-stop action is logged and never \
             fails the stop (only an on_ready action can be required)",
        );
    }
    let kind = if t.has("map") {
        let map = t.req_text("map");
        if t.has("remove") {
            let key = t.req_text("remove");
            if !on_stop {
                v.cx.report(
                    "group::option",
                    &t.key_origin("remove"),
                    "`remove` is only allowed in on_stop",
                );
            }
            map.zip(key)
                .map(|(map, key)| ActionKind::MapRemove { map, key })
        } else {
            let key = t.req_text("key");
            let value = t.req_text("value");
            map.zip(key)
                .zip(value)
                .map(|((map, key), value)| ActionKind::MapPut { map, key, value })
        }
    } else {
        let queue = t.req_text("queue");
        let fields: Vec<Text> = t
            .req("fields")
            .and_then(|f| f.array())
            .unwrap_or_default()
            .iter()
            .filter_map(Val::text)
            .collect();
        queue.map(|queue| ActionKind::QueuePut { queue, fields })
    };
    t.finish();
    Some(Action {
        kind: kind?,
        required,
        at: v.at.clone(),
    })
}

fn read_actions(v: Option<Val<'_, '_, '_>>, on_stop: bool) -> Vec<Action> {
    v.and_then(|v| v.array())
        .unwrap_or_default()
        .iter()
        .filter_map(|a| read_action(a, on_stop))
        .collect()
}

struct Names<'a> {
    objects: &'a HashMap<String, (ObjectId, ObjectKind)>,
}

impl Names<'_> {
    fn object(&self, cx: &Cx<'_>, name: &str, at: &Origin) -> Option<(ObjectId, ObjectKind)> {
        let found = self.objects.get(name).copied();
        if found.is_none() {
            cx.report(
                "objects::unknown",
                at,
                format!("`{name}` is not a defined object"),
            );
        }
        found
    }

    fn objects(&self, cx: &Cx<'_>, list: &[(String, Origin)]) -> Vec<ObjectId> {
        list.iter()
            .filter_map(|(n, at)| self.object(cx, n, at).map(|(id, _)| id))
            .collect()
    }
}

fn read_object(
    cx: &Cx<'_>,
    id: ObjectId,
    name: &str,
    key_at: &Origin,
    v: &Val<'_, '_, '_>,
) -> Option<Object> {
    let mut t = v.table()?;
    let kind = match t.get("kind") {
        None => Some(ObjectKind::Queue),
        Some(k) => k.str().and_then(|s| {
            let found = ObjectKind::by_name(s);
            match found {
                None => {
                    let names: Vec<&str> = KINDS.iter().map(|k| k.name).collect();
                    cx.report(
                        "objects::kind",
                        &k.at,
                        format!("{s:?} is not an object kind (one of: {})", names.join(", ")),
                    );
                }
                Some(kind) if !kind.info().available => {
                    cx.report(
                        "objects::kind",
                        &k.at,
                        format!("object kind `{s}` is not available in this version"),
                    );
                }
                Some(_) => {}
            }
            found
        }),
    };
    let ownership = t.choice_or(
        "ownership",
        Ownership::Owned,
        &[
            ("owned", Ownership::Owned),
            ("exported", Ownership::Exported),
            ("imported", Ownership::Imported),
        ],
    );
    let physical = match (t.text("name"), ownership) {
        (Some(n), _) => Some(n),
        (None, Ownership::Owned) => {
            Some(lit_text(&format!("{name}_${{pinout.pid}}"), key_at.clone()))
        }
        (None, Ownership::Exported) => Some(lit_text(name, key_at.clone())),
        (None, Ownership::Imported) => {
            if !t.has("name") {
                cx.report(
                    "config::missing_key",
                    &t.key_origin("name"),
                    "an imported object needs `name`, its physical name",
                );
            }
            None
        }
    };
    let persist = t.bool_or("persist", false);
    if persist && ownership != Ownership::Exported {
        cx.report(
            "objects::option",
            &t.key_origin("persist"),
            "`persist` applies only to exported objects",
        );
    }
    // SO-6d: an option of another kind is an error.
    if let Some(kind) = kind {
        let keys: Vec<&str> = t.keys().collect();
        for key in keys {
            if let Some(owner) = ObjectKind::of_option(key).filter(|o| *o != kind) {
                cx.report(
                    "objects::option",
                    &t.key_origin(key),
                    format!(
                        "`{key}` applies to kind `{}`, not `{}`",
                        owner.as_str(),
                        kind.as_str()
                    ),
                );
                let _ = t.get(key);
            }
        }
    }
    let spec = match kind {
        Some(ObjectKind::Queue) => ObjectSpec::Queue(QueueSpec {
            max_depth: t.int_or("max_depth", 0, 0, U32),
            discard: t.bool_or("discard", false),
            limit_lifo: t.bool_or("limit_lifo", false),
            target_delay: t.dur("target_delay"),
            time_limit: t.dur("time_limit"),
            level: t.int("level", 0, U32),
        }),
        Some(ObjectKind::Map) => {
            let mut seed = Vec::new();
            if let Some(mut st) = t.table("seed") {
                for (key, kat, sv) in st.all() {
                    if let NodeKind::Table(entries) = &sv.node.kind {
                        let has = |k: &str| entries.iter().any(|e| e.key == k);
                        if has("base64") {
                            let strings = entries
                                .iter()
                                .all(|e| matches!(e.node.kind, NodeKind::Str(_)));
                            if !(has("type") && entries.len() == 2 && strings) {
                                cx.report(
                                    "seed::entry",
                                    &sv.at,
                                    "a raw seed value has exactly the keys `base64` and `type`, both strings",
                                );
                                continue;
                            }
                        }
                    }
                    let Some(tpl) = Val::new(cx, sv.node, &kat.path).template(key) else {
                        continue;
                    };
                    if let Some(value) = sv.lit() {
                        seed.push(SeedEntry {
                            key: Text { tpl, at: kat },
                            value,
                        });
                    }
                }
            }
            ObjectSpec::Map(MapSpec {
                max_size: t.size_or("max_size", 0),
                seed,
                seed_file: t.text("seed_file"),
                snapshot: t.text("snapshot"),
                when_full: t.choice_or(
                    "when_full",
                    WhenFull::Evict,
                    &[("evict", WhenFull::Evict), ("fail", WhenFull::Fail)],
                ),
            })
        }
        Some(ObjectKind::Skiplist) => ObjectSpec::None,
        None => {
            let _ = t.all();
            ObjectSpec::None
        }
    };
    t.finish();
    Some(Object {
        id,
        name: name.to_owned(),
        kind: kind?,
        ownership,
        physical: physical?,
        persist,
        spec,
        at: key_at.clone(),
    })
}

#[allow(clippy::too_many_lines)] // one key after another, as in the table of spec §3.6
fn read_group(
    cx: &Cx<'_>,
    id: GroupId,
    name: &str,
    key_at: &Origin,
    v: &Val<'_, '_, '_>,
    names: &Names<'_>,
    app_supervise: &Supervise,
) -> Option<Group> {
    let mut t = v.table()?;
    let tool = t.bool_or("tool", false);
    let managed = t.bool_or("managed", false);
    // I-5: a tool group has no instances unless it says so.
    let instances = if tool {
        match t.get("instances") {
            Some(i) => i.int_field(0, COUNT),
            None => Some(crate::model::IntField {
                spec: Num::Lit(0),
                min: 0,
                max: COUNT,
                at: key_at.clone(),
            }),
        }
    } else {
        t.req("instances").and_then(|i| i.int_field(0, COUNT))
    };
    let working_dir = t.req_text("working_dir");
    let exec = t.req_text("exec");
    let inherit_env = match t.get("inherit_env") {
        None => InheritEnv::All,
        Some(i) => match &i.node.kind {
            NodeKind::Array(_) => {
                InheritEnv::List(i.strings().into_iter().map(|(s, _)| s).collect())
            }
            _ => match i.choice(&[("all", false), ("none", true)]) {
                Some(true) => InheritEnv::None,
                _ => InheritEnv::All,
            },
        },
    };
    let critical = match t.get("critical") {
        None => Critical::No,
        Some(c) if tool => {
            // I-5: a tool group is never critical.
            if !matches!(&c.node.kind, NodeKind::Bool(false)) {
                cx.report("config::value", &c.at, "a tool group cannot be critical");
            }
            Critical::No
        }
        Some(c) => match &c.node.kind {
            NodeKind::Bool(b) => {
                if *b {
                    Critical::Yes
                } else {
                    Critical::No
                }
            }
            NodeKind::Table(_) => {
                let mut ct = c.table()?;
                let min = ct.req("min_ready").and_then(|m| m.int_field(0, COUNT));
                ct.finish();
                min.map_or(Critical::Yes, Critical::MinReady)
            }
            _ => {
                cx.report(
                    "config::type",
                    &c.at,
                    "expected boolean or { min_ready = … }",
                );
                Critical::No
            }
        },
    };
    let output = match t.get("output") {
        None => Output::Log,
        Some(o) => match o.str() {
            Some("log") | None => Output::Log,
            Some("null") => Output::Null,
            Some("inherit") => Output::Inherit,
            Some(_) => o.text().map_or(Output::Log, Output::File),
        },
    };
    let control = t.table("control").map(|mut ct| {
        let allow: Vec<String> = ct
            .strings("allow")
            .into_iter()
            .filter_map(|(c, at)| {
                if COMMANDS.contains(&c.as_str()) {
                    Some(c)
                } else {
                    cx.report(
                        "control::command",
                        &at,
                        format!("`{c}` is not a control command"),
                    );
                    None
                }
            })
            .collect();
        let approve = ct.bool_or("approve", false);
        if approve {
            not_implemented(
                cx,
                &ct.key_origin("approve"),
                "`approve`",
                "commands from this queue are run at once, not held for approval",
            );
        }
        let mut maps = Vec::new();
        if let Some(mut mt) = ct.table("maps") {
            for (mname, kat, mv) in mt.all() {
                let access = mv.choice(&[("r", MapAccess::Read), ("rw", MapAccess::ReadWrite)]);
                match names.object(cx, mname, &kat) {
                    Some((oid, ObjectKind::Map)) => {
                        if let Some(a) = access {
                            maps.push((oid, a));
                        }
                    }
                    Some(_) => {
                        cx.report("objects::use_kind", &kat, format!("`{mname}` is not a map"))
                    }
                    None => {}
                }
            }
        }
        ct.finish();
        GroupControl {
            allow,
            approve,
            maps,
        }
    });
    let pre_check = t.table("pre_check").and_then(|mut ct| {
        let c = Check {
            command: ct.req_text("command")?,
            expect_exit: ct.int_or("expect_exit", 0, 0, 255),
            retries: ct.int_or("retries", 0, 0, 1_000_000),
            interval: ct.dur_or("interval", 2_000),
            timeout: ct.dur_or("timeout", 30_000),
        };
        ct.finish();
        Some(c)
    });
    let ready = t.table("ready").map(|mut rt| {
        let r = Ready {
            command: rt.text("command"),
            expect_exit: rt.int_or("expect_exit", 0, 0, 255),
            retries: rt.int_or("retries", 20, 0, 1_000_000),
            interval: rt.dur_or("interval", 5_000),
            timeout: rt.dur_or("timeout", 30_000),
            notify: rt.bool_or("notify", false),
            notify_timeout: rt.dur_or("notify_timeout", 60_000),
        };
        if r.command.is_none() && !r.notify && !rt.has("command") {
            cx.report(
                "config::missing_key",
                &rt.key_origin("command"),
                "a ready check needs `command`, or `notify = true` on a managed group",
            );
        }
        rt.finish();
        r
    });
    let stop = read_steps(t.get("stop")).unwrap_or_else(|| {
        let at = t.key_origin("stop");
        vec![
            Step {
                action: StepAction::Terminate,
                wait: None,
                at: at.clone(),
            },
            Step {
                action: StepAction::Kill,
                wait: Some(DurField {
                    spec: Num::Lit(Duration::from_secs(10)),
                    at: at.clone(),
                }),
                at,
            },
        ]
    });
    let restart_seq = t.table("restart_seq").map(|mut rt| {
        let r = RestartSeq {
            steps: read_steps(rt.get("steps")),
            batch: rt.int("batch", 1, COUNT),
        };
        rt.finish();
        r
    });
    let liveness = t.table("liveness").map(|mut lt| {
        let l = Liveness {
            interval: lt.dur_or("interval", 10_000),
            timeout: lt.dur_or("timeout", 5_000),
        };
        lt.finish();
        l
    });
    if !t.strings("read_only").is_empty() {
        not_implemented(
            cx,
            &t.key_origin("read_only"),
            "`read_only`",
            "the instances are only told, in PINOUT_READ_ONLY; nothing opens or checks a map \
             read-only on their behalf",
        );
    }
    let group = Group {
        id,
        name: name.to_owned(),
        stage: None,
        tool,
        args: t.text("args"),
        prefix: t.text("prefix"),
        shell: t.bool_or("shell", false),
        env: read_env(t.table("env")),
        inherit_env,
        allow_secret_args: t.bool_or("allow_secret_args", false),
        nice: t.int("nice", -20, 19),
        limits: read_limits(t.table("limits")),
        stdin: t.choice_or(
            "stdin",
            StdinMode::Pipe,
            &[("pipe", StdinMode::Pipe), ("null", StdinMode::Null)],
        ),
        signal_group: t.bool_or("signal_group", true),
        death_signal: t.get("death_signal").and_then(|s| read_signal(&s)),
        restart: t.choice_or(
            "restart",
            // I-5: a tool is started on demand and not brought back.
            if tool {
                RestartPolicy::Never
            } else {
                RestartPolicy::Always
            },
            &[
                ("always", RestartPolicy::Always),
                ("on-failure", RestartPolicy::OnFailure),
                ("never", RestartPolicy::Never),
            ],
        ),
        critical,
        max_instances: t.int("max_instances", 0, COUNT),
        max_runtime: t.dur("max_runtime"),
        read_only: names.objects(cx, &t.strings("read_only")),
        stop,
        settle: t.dur_or("settle", 1_000),
        stdout_level: t.choice_or("stdout_level", LogLevel::Info, LEVELS),
        stderr_level: t.choice_or("stderr_level", LogLevel::Error, LEVELS),
        output,
        reads: names.objects(cx, &t.strings("reads")),
        writes: names.objects(cx, &t.strings("writes")),
        control,
        managed,
        settings: read_settings(t.table("settings")),
        vars: read_vars(t.table("vars")),
        pre_check,
        ready,
        on_ready: read_actions(t.get("on_ready"), false),
        on_stop: read_actions(t.get("on_stop"), true),
        restart_seq,
        supervise: read_supervise(t.table("supervise"), Some(app_supervise), key_at),
        liveness,
        instance_eval: InstanceEval::Inline,
        instances: instances.clone().unwrap_or_else(|| crate::model::IntField {
            spec: Num::Lit(0),
            min: 0,
            max: COUNT,
            at: key_at.clone(),
        }),
        working_dir: working_dir
            .clone()
            .unwrap_or_else(|| lit_text("", key_at.clone())),
        exec: exec.clone().unwrap_or_else(|| lit_text("", key_at.clone())),
        at: key_at.clone(),
    };
    t.finish();
    // A group with a missing required key was reported; drop it, so later
    // passes do not report follow-on problems.
    instances.and(working_dir).and(exec).map(|_| group)
}

/// Reads the whole config.
#[allow(clippy::too_many_lines)] // one section after another, as in spec §3.2
pub(super) fn read_config(cx: &Cx<'_>, root: &Node) -> Option<Draft> {
    let rootv = Val::new(cx, root, "");
    let mut top = rootv.table()?;
    let format = match top.get("format") {
        None => 1,
        Some(f) => match &f.node.kind {
            NodeKind::Int(1) => 1,
            NodeKind::Int(n) => {
                cx.report(
                    "config::format",
                    &f.at,
                    format!("format {n} is not supported (this version reads format 1)"),
                );
                1
            }
            _ => {
                cx.report(
                    "config::type",
                    &f.at,
                    format!("expected integer, found {}", f.node.type_name()),
                );
                1
            }
        },
    };

    // [objects] first: other sections refer to objects by name.
    let mut objects: Vec<Object> = Vec::new();
    let mut object_ids: HashMap<String, (ObjectId, ObjectKind)> = HashMap::new();
    if let Some(mut ot) = top.table("objects") {
        for (name, key_at, v) in ot.all() {
            if !check_var_name(cx, name, &key_at) {
                continue;
            }
            let id = ObjectId(u32::try_from(objects.len()).unwrap_or(u32::MAX));
            if let Some(o) = read_object(cx, id, name, &key_at, &v) {
                object_ids.insert(name.to_owned(), (id, o.kind));
                objects.push(o);
            }
        }
    }
    let names = Names {
        objects: &object_ids,
    };

    // [app]
    let app_origin = top.key_origin("app");
    let mut at = top.req("app").and_then(|a| a.table());
    let mut variable_files = Vec::new();
    let mut id = None;
    let mut title = None;
    let mut description = None;
    let mut shell = None;
    let mut notify = None;
    let mut pid_file = None;
    let mut shm_warn_free = None;
    let mut finish_names: Vec<(String, Origin)> = Vec::new();
    let mut has_finish = false;
    let mut logging_t = None;
    let mut health_t = None;
    let mut limits = Limits::default();
    let mut env = IndexMap::new();
    let mut hooks = Hooks::default();
    let mut supervise_t = None;
    let mut control_t = None;
    let mut lock = None;
    let mut on_event = Vec::new();
    if let Some(a) = at.as_mut() {
        id = a.req_text("id");
        title = a.text("title");
        description = a.text("description");
        variable_files = a
            .get("variable_files")
            .and_then(|v| v.array())
            .unwrap_or_default()
            .iter()
            .filter_map(Val::text)
            .collect();
        shell = a.text("shell");
        if let Some(n) = a.get("notify") {
            if let Some(s) = n.str() {
                match names.objects.get(s) {
                    Some((oid, ObjectKind::Queue)) => notify = Some(*oid),
                    _ => cx.report(
                        "app::notify",
                        &n.at,
                        format!("`{s}` is not a defined queue"),
                    ),
                }
            }
        }
        pid_file = a.text("pid_file");
        shm_warn_free = Some(a.size_or("shm_warn_free", 256 << 20));
        if let Some(mut ft) = a.table("finish") {
            has_finish = true;
            finish_names = ft.req("groups").map(|g| g.strings()).unwrap_or_default();
            let _ = ft.get("when").and_then(|w| w.choice(&[("all-exited", ())]));
            ft.finish();
        }
        logging_t = a.table("logging");
        health_t = a.table("health");
        limits = read_limits(a.table("limits"));
        env = read_env(a.table("env"));
        hooks = read_hooks(a.table("hooks"));
        supervise_t = a.table("supervise");
        control_t = a.table("control");
        if a.has("lock") {
            not_implemented(
                cx,
                &a.key_origin("lock"),
                "`[app.lock]`",
                "no lock is taken, and a second copy of the application starts normally",
            );
        }
        lock = a.table("lock").and_then(|mut lt| {
            let l = Lock {
                dir: lt.req_text("dir")?,
                name: lt.text("name"),
            };
            lt.finish();
            Some(l)
        });
        for h in a
            .get("on_event")
            .and_then(|v| v.array())
            .unwrap_or_default()
        {
            let Some(mut ht) = h.table() else { continue };
            let events: Vec<String> = ht
                .req("events")
                .map(|e| e.strings())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(e, eat)| {
                    if EVENTS.contains(&e.as_str()) {
                        Some(e)
                    } else {
                        cx.report(
                            "config::value",
                            &eat,
                            format!("`{e}` is not an event (one of: {})", EVENTS.join(", ")),
                        );
                        None
                    }
                })
                .collect();
            let command = ht.req_text("command");
            let timeout = ht.dur_or("timeout", 30_000);
            ht.finish();
            if let Some(command) = command {
                on_event.push(EventHook {
                    events,
                    command,
                    timeout,
                });
            }
        }
    }
    let sub_origin = |key: &str| Origin {
        path: Arc::from(format!("app.{key}")),
        ..app_origin.clone()
    };
    let supervise = read_supervise(supervise_t, None, &sub_origin("supervise"));
    let logging = match logging_t {
        Some(mut t) => {
            let l = Logging {
                level: t.choice_or("level", LogLevel::Info, LEVELS),
                output: t.choice_or(
                    "output",
                    LogOutput::Console,
                    &[
                        ("console", LogOutput::Console),
                        ("file", LogOutput::File),
                        ("syslog", LogOutput::Syslog),
                        ("journald", LogOutput::Journald),
                        ("null", LogOutput::Null),
                    ],
                ),
                path: t.text("path"),
                max_size: t.size_or("max_size", 10 << 20),
                keep: t.int_or("keep", 3, 0, 1000),
                facility: t
                    .get("facility")
                    .and_then(|f| f.str().map(str::to_owned))
                    .unwrap_or_else(|| "local0".to_owned()),
                ident: t.text("ident"),
                format: t.choice_or(
                    "format",
                    LogFormat::Text,
                    &[("text", LogFormat::Text), ("json", LogFormat::Json)],
                ),
            };
            if l.output == LogOutput::File && !t.has("path") {
                cx.report(
                    "config::missing_key",
                    &t.key_origin("path"),
                    "file output needs `path`",
                );
            }
            t.finish();
            l
        }
        None => {
            let o = sub_origin("logging");
            Logging {
                level: LogLevel::Info,
                output: LogOutput::Console,
                path: None,
                max_size: crate::model::SizeField {
                    spec: Num::Lit(10 << 20),
                    at: o.clone(),
                },
                keep: crate::model::IntField {
                    spec: Num::Lit(3),
                    min: 0,
                    max: 1000,
                    at: o,
                },
                facility: "local0".to_owned(),
                ident: None,
                format: LogFormat::Text,
            }
        }
    };
    let health = match health_t {
        Some(mut t) => {
            let h = Health {
                address: t.text_or("address", "0.0.0.0"),
                port: t.int_or("port", 0, 0, 65_535),
                detail_address: t.text_or("detail_address", "127.0.0.1"),
                degraded_status: t.int_or("degraded_status", 503, 100, 599),
            };
            t.finish();
            h
        }
        None => {
            let o = sub_origin("health");
            Health {
                address: lit_text("0.0.0.0", o.clone()),
                port: crate::model::IntField {
                    spec: Num::Lit(0),
                    min: 0,
                    max: 65_535,
                    at: o.clone(),
                },
                detail_address: lit_text("127.0.0.1", o.clone()),
                degraded_status: crate::model::IntField {
                    spec: Num::Lit(503),
                    min: 100,
                    max: 599,
                    at: o,
                },
            }
        }
    };
    let control = match control_t {
        Some(mut t) => {
            let c = ControlCfg {
                depth: t.int_or("depth", 1024, 1, 1 << 20),
                parallel: t.int_or("parallel", 64, 1, COUNT),
                stage_stop_timeout: t.dur_or("stage_stop_timeout", 600_000),
                sample_interval: t.dur_or("sample_interval", 10_000),
            };
            t.finish();
            c
        }
        None => {
            let o = sub_origin("control");
            let d = |ms: u64| DurField {
                spec: Num::Lit(Duration::from_millis(ms)),
                at: o.clone(),
            };
            ControlCfg {
                depth: crate::model::IntField {
                    spec: Num::Lit(1024),
                    min: 1,
                    max: 1 << 20,
                    at: o.clone(),
                },
                parallel: crate::model::IntField {
                    spec: Num::Lit(64),
                    min: 1,
                    max: COUNT,
                    at: o.clone(),
                },
                stage_stop_timeout: d(600_000),
                sample_interval: d(10_000),
            }
        }
    };
    if let Some(a) = at {
        a.finish();
    }

    let config_vars = read_vars(top.table("vars"));

    // [process.<name>]
    let mut groups: Vec<Group> = Vec::new();
    if let Some(mut pt) = top.table("process") {
        for (name, key_at, v) in pt.all() {
            check_name(cx, "group", name, &key_at);
            let gid = GroupId(u32::try_from(groups.len()).unwrap_or(u32::MAX));
            if let Some(g) = read_group(cx, gid, name, &key_at, &v, &names, &supervise) {
                groups.push(g);
            }
        }
    }

    // [[stage]]
    let mut stages: Vec<Stage> = Vec::new();
    let stage_origin = top.key_origin("stage");
    let stage_vals = top.get("stage").and_then(|s| s.array()).unwrap_or_default();
    for sv in &stage_vals {
        let Some(mut st) = sv.table() else { continue };
        let sid = StageId(u32::try_from(stages.len()).unwrap_or(u32::MAX));
        let name_v = st.req("name");
        let name = name_v.as_ref().and_then(Val::str).map(str::to_owned);
        if let (Some(n), Some(nv)) = (&name, &name_v) {
            check_name(cx, "stage", n, &nv.at);
            if stages.iter().any(|s| s.name == *n) {
                cx.report(
                    "names::duplicate",
                    &nv.at,
                    format!("stage `{n}` is defined twice"),
                );
            }
        }
        let listed = st
            .req("groups")
            .map_or_else(|| (Vec::new(), sv.at.clone()), |g| (g.strings(), g.at));
        let mut members = Vec::new();
        for (gname, gat) in &listed.0 {
            match groups.iter_mut().find(|g| g.name == *gname) {
                None => cx.report(
                    "stage::unknown_group",
                    gat,
                    format!("`{gname}` is not a defined group"),
                ),
                Some(g) if g.tool => cx.report(
                    "stage::tool_in_stage",
                    gat,
                    format!("`{gname}` is a tool group and cannot be in a stage"),
                ),
                Some(g) if g.stage.is_some() => cx.report(
                    "stage::group_twice",
                    gat,
                    format!("group `{gname}` is already in a stage"),
                ),
                Some(g) => {
                    g.stage = Some(sid);
                    members.push(g.id);
                }
            }
        }
        if listed.0.is_empty() && st.has("groups") {
            cx.report("stage::none", &listed.1, "a stage needs at least one group");
        }
        let vars = read_vars(st.table("vars"));
        st.finish();
        stages.push(Stage {
            id: sid,
            name: name.unwrap_or_else(|| format!("stage{}", sid.0)),
            groups: members,
            vars,
            at: sv.at.clone(),
        });
    }
    if stages.is_empty() {
        cx.report(
            "stage::none",
            &stage_origin,
            "a config needs at least one [[stage]]",
        );
    }
    for g in &groups {
        if !g.tool && g.stage.is_none() {
            cx.report(
                "stage::group_unstaged",
                &g.at,
                format!("group `{}` is in no stage (every group but a tool group must be in exactly one)", g.name),
            );
        }
    }

    // [app].finish, now that groups are known.
    let finish = has_finish.then(|| Finish {
        groups: finish_names
            .iter()
            .filter_map(|(n, fat)| match groups.iter().find(|g| g.name == *n) {
                None => {
                    cx.report(
                        "finish::group",
                        fat,
                        format!("`{n}` is not a defined group"),
                    );
                    None
                }
                Some(g) if g.restart == RestartPolicy::Always => {
                    cx.report(
                        "finish::group",
                        fat,
                        format!("group `{n}` has restart = \"always\" and never finishes"),
                    );
                    None
                }
                Some(g) => Some(g.id),
            })
            .collect(),
    });

    // [job.<name>]
    let mut jobs = Vec::new();
    if let Some(mut jt) = top.table("job") {
        for (name, key_at, v) in jt.all() {
            check_name(cx, "job", name, &key_at);
            let Some(mut t) = v.table() else { continue };
            let interval = t.dur("interval");
            if t.has("schedule") {
                not_implemented(
                    cx,
                    &t.key_origin("schedule"),
                    "`schedule`",
                    "the job never runs; use `interval`",
                );
            }
            let schedule = t.text("schedule");
            if t.has("interval") == t.has("schedule") {
                cx.report(
                    "config::missing_key",
                    &t.key_origin("interval"),
                    "a job needs `interval` (or `schedule`, but not both)",
                );
            }
            let working_dir = t.req_text("working_dir");
            let command = t.req_text("command");
            let timeout = t.dur_or("timeout", 60_000);
            t.finish();
            if let (Some(working_dir), Some(command)) = (working_dir, command) {
                jobs.push(Job {
                    name: name.to_owned(),
                    interval,
                    schedule,
                    working_dir,
                    command,
                    timeout,
                    at: key_at,
                });
            }
        }
    }

    // [watch.<name>]
    let mut watches = Vec::new();
    if let Some(mut wt) = top.table("watch") {
        for (name, key_at, v) in wt.all() {
            check_name(cx, "watch", name, &key_at);
            let Some(mut t) = v.table() else { continue };
            let path = t.req_text("path");
            let action = t.req_text("action");
            let settle = t.dur_or("settle", 5_000);
            let poll = t.dur_or("poll", 2_000);
            t.finish();
            if let (Some(path), Some(action)) = (path, action) {
                watches.push(Watch {
                    name: name.to_owned(),
                    path,
                    action,
                    settle,
                    poll,
                    at: key_at,
                });
            }
        }
    }

    // [fanout.<name>]
    let mut fanouts = Vec::new();
    if let Some(mut ft) = top.table("fanout") {
        for (name, key_at, v) in ft.all() {
            check_name(cx, "fanout", name, &key_at);
            let Some(mut t) = v.table() else { continue };
            let queue = |n: &str, qat: &Origin| match names.object(cx, n, qat) {
                Some((oid, ObjectKind::Queue)) => Some(oid),
                Some(_) => {
                    cx.report("objects::use_kind", qat, format!("`{n}` is not a queue"));
                    None
                }
                None => None,
            };
            let from = t
                .req("from")
                .and_then(|f| f.str().and_then(|s| queue(s, &f.at)));
            let to_names = t.req("to").map(|v| v.strings()).unwrap_or_default();
            let to: Vec<ObjectId> = to_names
                .iter()
                .filter_map(|(n, qat)| queue(n, qat))
                .collect();
            let mut blocking = Vec::new();
            for (n, bat) in t.strings("blocking") {
                if to_names.iter().any(|(tn, _)| *tn == n) {
                    blocking.extend(queue(&n, &bat));
                } else {
                    cx.report(
                        "fanout::wiring",
                        &bat,
                        format!("blocking output `{n}` is not listed in `to`"),
                    );
                }
            }
            t.finish();
            if let Some(from) = from {
                fanouts.push(Fanout {
                    name: name.to_owned(),
                    from,
                    to,
                    blocking,
                    at: key_at,
                });
            }
        }
    }
    top.finish();

    let app = App {
        format,
        id: id.unwrap_or_else(|| lit_text("app", app_origin.clone())),
        title,
        description,
        shell: shell.unwrap_or_else(|| lit_text("/bin/sh", sub_origin("shell"))),
        notify,
        pid_file,
        shm_warn_free: shm_warn_free.unwrap_or_else(|| crate::model::SizeField {
            spec: Num::Lit(256 << 20),
            at: sub_origin("shm_warn_free"),
        }),
        finish,
        control,
        logging,
        health,
        limits,
        env,
        hooks,
        supervise,
        lock,
        on_event,
        globals: IndexMap::new(),
        objects,
        stages,
        groups,
        jobs,
        watches,
        fanouts,
        levels: HashMap::new(),
    };
    Some(Draft {
        app,
        config_vars,
        variable_files,
    })
}
