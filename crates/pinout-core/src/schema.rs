//! The config format as data (spec §3): one static table of every table
//! and key the validator reads, and what is generated from it — the JSON
//! Schema that `pinout schema` prints (CFG-8, CLI-1f) and the Markdown
//! config reference (NF-9).
//!
//! [`TABLES`] is the single source. A test (`tests/schema.rs`) holds it
//! against the validator in both directions, so the two cannot drift
//! apart unnoticed.

use std::fmt::Write as _;

use serde_json::{Map, Value, json};

use crate::model::{COMMANDS, EVENTS, SIGNALS};

/// Names matching this are valid variable and object names.
pub const IDENT: &str = "^[A-Za-z_][A-Za-z0-9_]*$";
/// Names matching this are valid group, job, watch and fanout names.
pub const NAME: &str = "^[A-Za-z_][A-Za-z0-9_-]*$";

/// A set of strings that the core defines elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// A log level.
    Level,
    /// A signal name, with or without the `SIG` prefix.
    Signal,
    /// A control command.
    Command,
    /// An event name.
    Event,
}

impl Choice {
    /// Every accepted spelling.
    #[must_use]
    pub fn values(self) -> Vec<String> {
        match self {
            Self::Level => ["debug", "info", "warning", "error", "critical"]
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            Self::Signal => {
                let mut out: Vec<String> = SIGNALS.iter().map(|s| s.name.to_owned()).collect();
                out.extend(
                    SIGNALS
                        .iter()
                        .filter_map(|s| s.name.strip_prefix("SIG"))
                        .map(str::to_owned),
                );
                out
            }
            Self::Command => COMMANDS.iter().map(|s| (*s).to_owned()).collect(),
            Self::Event => EVENTS.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Level => "log level",
            Self::Signal => "signal name",
            Self::Command => "control command",
            Self::Event => "event name",
        }
    }
}

/// The type of a key's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    /// A string. Every string is a template (spec §4.6).
    Str,
    /// `int*`: an integer in this range, or a string template that
    /// resolves to one.
    Int(i64, i64),
    /// `dur*`: integer seconds, or a string with a unit.
    Dur,
    /// `size*`: integer bytes, or a string with a unit.
    Size,
    /// A resource limit: `size*`, or `"unlimited"`.
    Limit,
    /// A boolean.
    Bool,
    /// One of these strings.
    Enum(&'static [&'static str]),
    /// One of a set of strings defined elsewhere in the core.
    Choice(Choice),
    /// The format version: the integer 1.
    Format,
    /// An array of values of this type.
    List(&'static Ty),
    /// A table with free keys, whose values have this type. The second
    /// field is the pattern the keys must match, if any.
    Map(&'static Ty, Option<&'static str>),
    /// The table of [`TABLES`] with this id.
    Table(&'static str),
    /// One of the tables of [`TABLES`] with these ids.
    Union(&'static [&'static str]),
    /// A value of any one of these types.
    AnyOf(&'static [Ty]),
    /// A variable definition (spec §4.3): a literal, or one of the
    /// tables of [`VAR_KINDS`].
    Var,
    /// A string template, or a number or boolean taken as its text.
    Scalar,
    /// Any TOML value.
    Any,
}

/// One key of a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    /// The key.
    pub name: &'static str,
    /// The type of its value.
    pub ty: Ty,
    /// True if the key must be present.
    pub required: bool,
    /// The default, as a TOML value (which for the values used here is
    /// also JSON), or as a phrase; empty if there is none.
    pub default: &'static str,
    /// One line of description.
    pub about: &'static str,
    /// The requirements behind the key, e.g. `"P-1, P-1b"`.
    pub refs: &'static str,
}

/// One table of the config format. Unknown keys are errors in every one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Table {
    /// The name other tables refer to it by.
    pub id: &'static str,
    /// Where it is written, for the reference.
    pub title: &'static str,
    /// One or two lines of description.
    pub about: &'static str,
    /// A short example in TOML, shown in the reference. Inserted into a
    /// minimal config (the tests' `examples` base), it must validate; one
    /// with `format = 1` is a whole config.
    pub example: &'static str,
    /// Its keys.
    pub keys: &'static [Key],
}

const fn opt(name: &'static str, ty: Ty, default: &'static str, about: &'static str) -> Key {
    Key {
        name,
        ty,
        required: false,
        default,
        about,
        refs: "",
    }
}

const fn req(name: &'static str, ty: Ty, about: &'static str) -> Key {
    Key {
        name,
        ty,
        required: true,
        default: "",
        about,
        refs: "",
    }
}

impl Key {
    const fn refs(mut self, refs: &'static str) -> Self {
        self.refs = refs;
        self
    }
}

const STRINGS: Ty = Ty::List(&Ty::Str);
const TEMPLATES: Ty = Ty::Map(&Ty::Str, None);
const VARS: Ty = Ty::Map(&Ty::Var, Some(IDENT));
const COUNT: i64 = 65_535;
const U32: i64 = 4_294_967_295;
const STEPS: Ty = Ty::List(&Ty::Union(&[
    "step_shell",
    "step_queue",
    "step_signal",
    "step_plain",
]));
const HOOKS: Ty = Ty::List(&Ty::AnyOf(&[Ty::Str, Ty::Table("hook")]));

const WAIT: Key = opt(
    "wait",
    Ty::Dur,
    "",
    "Time to wait for exit before the step runs.",
)
.refs("P-8a");
const ACTION_REQUIRED: Key = opt(
    "required",
    Ty::Bool,
    "false",
    "If true, a failure of the action is a failed start of the instance.",
)
.refs("P-7d");
const PER: Key = opt(
    "per",
    Ty::Enum(&["instance", "group", "stage", "global"]),
    "",
    "The level at which the variable is evaluated and pinned.",
)
.refs("NS-7c");
const SECRET: Key = opt(
    "secret",
    Ty::Bool,
    "false",
    "Keep the value out of logs, status and command lines.",
)
.refs("P-11d");

const OBJECT_OWNERSHIP: Key = opt(
    "ownership",
    Ty::Enum(&["owned", "exported", "imported"]),
    "\"owned\"",
    "Who creates and destroys the object.",
)
.refs("SO-2");
const OBJECT_NAME: Key = opt(
    "name",
    Ty::Str,
    "owned: \"<name>_${pinout.pid}\"; exported: \"<name>\"; imported: required",
    "Physical name template.",
)
.refs("SO-2a");
const OBJECT_PERSIST: Key = opt(
    "persist",
    Ty::Bool,
    "false",
    "Exported objects only: leave the object in place at exit.",
)
.refs("SO-2b");

/// The ids of the tables that are the kinds of variable definition. The
/// first key of each is the key that selects the kind.
pub const VAR_KINDS: &[&str] = &[
    "var_shell",
    "var_counter",
    "var_cycle",
    "var_map",
    "var_expr",
    "var_file",
    "var_literal",
];

/// The id of the table that is the whole config.
pub const ROOT: &str = "root";

/// Every table of the config format. The first is the top level.
pub static TABLES: &[Table] = &[
    Table {
        id: ROOT,
        example: r##"format = 1

[app]
id = "quotes"

[vars]
port = 8080

[objects.requests]
kind = "queue"

[[stage]]
name = "main"
groups = ["web"]

[process.web]
instances = 2
working_dir = "/srv/quotes"
exec = "/srv/quotes/bin/web"
args = "--port ${port} --queue ${requests}"
writes = ["requests"]"##,
        title: "Top level",
        about: "The top level of a config file.",
        keys: &[
            opt(
                "format",
                Ty::Format,
                "1",
                "Version of the config format. Optional, but recommended.",
            )
            .refs("X-3"),
            req(
                "app",
                Ty::Table("app"),
                "Identity and application-wide settings.",
            ),
            opt("vars", VARS, "{}", "Global variables.").refs("NS-1"),
            opt(
                "objects",
                Ty::Map(&Ty::Union(&["object_queue", "object_map"]), Some(IDENT)),
                "{}",
                "Shared objects, by logical name. The name is also a global variable.",
            )
            .refs("SO-1, NS-5"),
            opt(
                "stage",
                Ty::List(&Ty::Table("stage")),
                "",
                "The stages, in start order. A config needs at least one.",
            )
            .refs("ST-1"),
            opt(
                "process",
                Ty::Map(&Ty::Table("process"), Some(NAME)),
                "{}",
                "Process groups, by name.",
            )
            .refs("P-1"),
            opt(
                "job",
                Ty::Map(&Ty::Table("job"), Some(NAME)),
                "{}",
                "Scheduled jobs, by name.",
            ),
            opt(
                "watch",
                Ty::Map(&Ty::Table("watch"), Some(NAME)),
                "{}",
                "Change watches, by name.",
            ),
            opt(
                "fanout",
                Ty::Map(&Ty::Table("fanout"), Some(NAME)),
                "{}",
                "Queue fan-outs, by name.",
            ),
        ],
    },
    Table {
        id: "app",
        example: r##"[app]
id = "quotes"
title = "Quotes"
description = "Serves price quotes."
shell = "/bin/bash"
pid_file = "/run/quotes.pid"
shm_warn_free = "1GiB"
env = { TZ = "UTC" }"##,
        title: "`[app]`",
        about: "Identity and application-wide settings.",
        keys: &[
            req(
                "id",
                Ty::Str,
                "The application id: `[a-z0-9_-]+` after substitution. May use global variables.",
            )
            .refs("CFG-4a"),
            opt("title", Ty::Str, "", "A title, for people."),
            opt("description", Ty::Str, "", "A description, for people."),
            opt(
                "variable_files",
                STRINGS,
                "[]",
                "Variable files, loaded in order. A path may use variables from the files before it and from the command line.",
            )
            .refs("CFG-7"),
            opt(
                "shell",
                Ty::Str,
                "\"/bin/sh\"",
                "The shell for every shell command: shell variables, checks, steps, hooks, jobs.",
            ),
            opt(
                "notify",
                Ty::Str,
                "",
                "Logical name of the notification queue.",
            )
            .refs("O-7"),
            opt(
                "pid_file",
                Ty::Str,
                "",
                "Written after daemonizing, removed at exit.",
            )
            .refs("H-7b"),
            opt(
                "shm_warn_free",
                Ty::Size,
                "\"256MiB\"",
                "Warn at startup below this free space in `/dev/shm`.",
            )
            .refs("SO-7a"),
            opt(
                "finish",
                Ty::Table("app_finish"),
                "",
                "Shut down when the named groups have finished.",
            )
            .refs("BB-5"),
            opt("logging", Ty::Table("app_logging"), "", "pinout's own log."),
            opt(
                "health",
                Ty::Table("app_health"),
                "",
                "The HTTP health endpoint.",
            ),
            opt("limits", Ty::Table("limits"), "", "pinout's own resource limits."),
            opt(
                "env",
                TEMPLATES,
                "{}",
                "Environment variables for pinout and every child.",
            ),
            opt(
                "hooks",
                Ty::Table("app_hooks"),
                "",
                "Commands run at points of the application's life.",
            ),
            opt(
                "supervise",
                Ty::Table("supervise"),
                "",
                "Supervision defaults for every group.",
            ),
            opt(
                "control",
                Ty::Table("app_control"),
                "",
                "Control queue depth and parallelism.",
            ),
            opt("lock", Ty::Table("app_lock"), "", "Singleton lock."),
            opt(
                "on_event",
                Ty::List(&Ty::Table("app_on_event")),
                "[]",
                "Event hooks.",
            ),
        ],
    },
    Table {
        id: "app_finish",
        example: r##"[app.finish]
groups = ["crawler"]

[[stage]]
name = "crawl"
groups = ["crawler"]

[process.crawler]
instances = 4
working_dir = "/srv/crawl"
exec = "/srv/crawl/bin/crawl"
restart = "on-failure""##,
        title: "`[app.finish]`",
        about: "Shuts the application down when a set of groups has finished.",
        keys: &[
            req(
                "groups",
                STRINGS,
                "The groups to wait for. None may have `restart = \"always\"`.",
            )
            .refs("BB-5"),
            opt(
                "when",
                Ty::Enum(&["all-exited"]),
                "\"all-exited\"",
                "The condition.",
            ),
        ],
    },
    Table {
        id: "app_logging",
        example: r##"[app.logging]
level = "info"
output = "file"
path = "/var/log/quotes/pinout.log"
max_size = "50MiB"
keep = 5
format = "json""##,
        title: "`[app.logging]`",
        about: "Where and how pinout writes its log.",
        keys: &[
            opt(
                "level",
                Ty::Choice(Choice::Level),
                "\"info\"",
                "The lowest level written.",
            ),
            opt(
                "output",
                Ty::Enum(&["console", "file", "syslog", "journald", "null"]),
                "\"console\"",
                "Where the log goes.",
            ),
            opt(
                "path",
                Ty::Str,
                "",
                "The log file. Required when `output = \"file\"`.",
            ),
            opt(
                "max_size",
                Ty::Size,
                "\"10MiB\"",
                "File output: size at which the file is rotated.",
            ),
            opt(
                "keep",
                Ty::Int(0, 1000),
                "3",
                "File output: rotated files kept.",
            ),
            opt("facility", Ty::Str, "\"local0\"", "Syslog output: the facility."),
            opt("ident", Ty::Str, "", "Syslog and journald output: the identifier."),
            opt(
                "format",
                Ty::Enum(&["text", "json"]),
                "\"text\"",
                "The line format.",
            ),
        ],
    },
    Table {
        id: "app_health",
        example: r##"[app.health]
port = 8081
detail_address = "127.0.0.1"
degraded_status = 200"##,
        title: "`[app.health]`",
        about: "The HTTP health endpoint.",
        keys: &[
            opt("address", Ty::Str, "\"0.0.0.0\"", "Address `/health` is served on."),
            opt(
                "port",
                Ty::Int(0, 65_535),
                "0",
                "Port to listen on; 0 turns the endpoint off.",
            ),
            opt(
                "detail_address",
                Ty::Str,
                "\"127.0.0.1\"",
                "Address `/status` and `/describe` are served on.",
            ),
            opt(
                "degraded_status",
                Ty::Int(100, 599),
                "503",
                "HTTP status of `/health` while the application is degraded.",
            ),
        ],
    },
    Table {
        id: "limits",
        example: r##"[app.limits]
nofile = 65536
core = "unlimited"

[process.web.limits]
stack = "16MiB""##,
        title: "`[app.limits]` and `[process.<name>.limits]`",
        about: "Resource limits. Each is a size, or `\"unlimited\"`.",
        keys: &[
            opt("core", Ty::Limit, "", "Core file size.").refs("P-12"),
            opt("stack", Ty::Limit, "", "Stack size.").refs("P-12"),
            opt("nofile", Ty::Limit, "", "Number of open files.").refs("P-12"),
        ],
    },
    Table {
        id: "app_hooks",
        example: r##"[app.hooks]
at_start = ["mkdir -p /run/quotes"]
at_ready = ["logger quotes is up"]
at_exit = ["rm -rf /run/quotes"]"##,
        title: "`[app.hooks]`",
        about: "Commands run at points of the application's life. Each entry is a shell command, or a table.",
        keys: &[
            opt("at_start", HOOKS, "[]", "Run before the first stage starts."),
            opt("at_ready", HOOKS, "[]", "Run when the application is ready."),
            opt("at_exit", HOOKS, "[]", "Run after the last stage has stopped."),
        ],
    },
    Table {
        id: "hook",
        example: r##"[app.hooks]
at_start = [
  { command = "/srv/quotes/bin/migrate", required = true, timeout = "5m" },
]"##,
        title: "Hook (table form)",
        about: "One entry of `[app.hooks]`, when more than the command is given.",
        keys: &[
            req("command", Ty::Str, "The shell command."),
            opt(
                "required",
                Ty::Bool,
                "false",
                "If true, a failure of the hook is a failure of the application.",
            ),
            opt("timeout", Ty::Dur, "\"60s\"", "Time allowed."),
        ],
    },
    Table {
        id: "supervise",
        example: r##"[app.supervise]
backoff_initial = "500ms"
backoff_max = "30s"
give_up_after = 10

# The web servers never give up.
[process.web.supervise]
give_up_after = 0"##,
        title: "`[app.supervise]` and `[process.<name>.supervise]`",
        about: "Restart backoff and give-up. A group's table overrides the application's, key by key.",
        keys: &[
            opt("backoff_initial", Ty::Dur, "\"1s\"", "First restart delay.").refs("S-4"),
            opt("backoff_max", Ty::Dur, "\"60s\"", "Longest restart delay.").refs("S-4"),
            opt(
                "backoff_reset",
                Ty::Dur,
                "\"5m\"",
                "Time running after which the delay starts over.",
            )
            .refs("S-4"),
            opt(
                "give_up_after",
                Ty::Int(0, 1_000_000),
                "5",
                "Failures within the window after which the instance is failed; 0 = never.",
            )
            .refs("S-4a"),
            opt("give_up_window", Ty::Dur, "\"5m\"", "The window for `give_up_after`.")
                .refs("S-4a"),
            opt(
                "grace_min",
                Ty::Dur,
                "\"5s\"",
                "Least time a stop sequence is given.",
            )
            .refs("P-10"),
        ],
    },
    Table {
        id: "app_control",
        example: r##"[app.control]
depth = 4096
parallel = 16
stage_stop_timeout = "2m""##,
        title: "`[app.control]`",
        about: "The control queue and the pace of control work.",
        keys: &[
            opt("depth", Ty::Int(1, 1 << 20), "1024", "Control queue depth.").refs("SO-3b"),
            opt(
                "parallel",
                Ty::Int(1, COUNT),
                "64",
                "Instances started or stopped at once.",
            )
            .refs("ST-4"),
            opt(
                "stage_stop_timeout",
                Ty::Dur,
                "\"10m\"",
                "Ceiling for one stage's shutdown.",
            ),
            opt(
                "sample_interval",
                Ty::Dur,
                "\"10s\"",
                "Object metric sampling interval.",
            )
            .refs("I-3"),
        ],
    },
    Table {
        id: "app_lock",
        example: r##"[app.lock]
dir = "/run/lock"
name = "quotes""##,
        title: "`[app.lock]`",
        about: "A lock that keeps a second copy of the application from starting, on \
                this host or, with the directory on a shared filesystem such as NFS, on any \
                host. A second copy exits 3 (conflict). A lock left by a pinout of this host \
                that is no longer running is removed, with a warning.",
        keys: &[
            req(
                "dir",
                Ty::Str,
                "Directory of the lock file. It must exist. pinout also leaves \
                 `<name>.lock.break` in it.",
            )
            .refs("H-1"),
            opt(
                "name",
                Ty::Str,
                "the application id",
                "Name of the lock file, without `.lock`.",
            )
            .refs("H-1"),
        ],
    },
    Table {
        id: "app_on_event",
        example: r##"[[app.on_event]]
events = ["failed", "degraded"]
command = "/srv/quotes/bin/page-oncall"
timeout = "10s""##,
        title: "`[[app.on_event]]`",
        about: "A command run when one of the listed events happens.",
        keys: &[
            req("events", Ty::List(&Ty::Choice(Choice::Event)), "The events."),
            req("command", Ty::Str, "The shell command."),
            opt("timeout", Ty::Dur, "\"30s\"", "Time allowed."),
        ],
    },
    Table {
        id: "object_queue",
        example: r##"[objects.requests]
kind = "queue"
max_depth = 10000
level = 8000
target_delay = "200ms"
discard = true"##,
        title: "`[objects.<name>]`, kind `queue`",
        about: "A shared queue. `<name>` is the logical name, which is also a global variable.",
        keys: &[
            opt("kind", Ty::Enum(&["queue"]), "\"queue\"", "The kind of object."),
            OBJECT_OWNERSHIP,
            OBJECT_NAME,
            OBJECT_PERSIST,
            opt("max_depth", Ty::Int(0, U32), "0", "Maximum depth; 0 = unlimited.").refs("SO-6"),
            opt(
                "discard",
                Ty::Bool,
                "false",
                "Drop, instead of delivering, front items that exceeded `time_limit` or that the `target_delay` algorithm selected. Not a drop-when-full switch.",
            )
            .refs("SO-6a"),
            opt("limit_lifo", Ty::Bool, "false", "Adaptive LIFO.").refs("SO-6a"),
            opt("target_delay", Ty::Dur, "", "Delay target.").refs("SO-6a"),
            opt(
                "time_limit",
                Ty::Dur,
                "",
                "Item age at which a time-limit event fires.",
            )
            .refs("SO-6a"),
            opt("level", Ty::Int(0, U32), "", "Depth at which a level event fires.")
                .refs("SO-6a"),
        ],
    },
    Table {
        id: "object_map",
        example: r##"[objects.prices]
kind = "map"
ownership = "exported"
name = "quotes_prices"
max_size = "64MiB"
seed = { eur_usd = 1.08, market = "open" }
snapshot = "/var/lib/quotes/prices.json"
when_full = "fail""##,
        title: "`[objects.<name>]`, kind `map`",
        about: "A shared map. `<name>` is the logical name, which is also a global variable.",
        keys: &[
            req("kind", Ty::Enum(&["map"]), "The kind of object."),
            OBJECT_OWNERSHIP,
            OBJECT_NAME,
            OBJECT_PERSIST,
            opt("max_size", Ty::Size, "0", "Maximum size; 0 = unlimited.").refs("SO-6b"),
            opt(
                "seed",
                Ty::Map(&Ty::Any, None),
                "",
                "Entries written at creation. A value is any TOML value, or `{ base64 = \"…\", type = \"…\" }` for raw bytes.",
            )
            .refs("BB-1"),
            opt(
                "seed_file",
                Ty::Str,
                "",
                "A file of entries written at creation.",
            )
            .refs("BB-1"),
            opt("snapshot", Ty::Str, "", "Path template the map is written to at shutdown.").refs("BB-2"),
            opt(
                "when_full",
                Ty::Enum(&["evict", "fail"]),
                "\"evict\"",
                "What a write to a full map does.",
            )
            .refs("BB-8"),
        ],
    },
    Table {
        id: "stage",
        example: r##"[[stage]]
name = "storage"
groups = ["db"]
vars = { data_dir = "/var/lib/quotes" }

[process.db]
instances = 1
working_dir = "${data_dir}"
exec = "/usr/bin/quotes-db""##,
        title: "`[[stage]]`",
        about: "One stage. Stages start in file order and stop in reverse. Every group but a tool group is in exactly one stage.",
        keys: &[
            req("name", Ty::Str, "The stage's name, unique among stages.").refs("CFG-5"),
            req(
                "groups",
                STRINGS,
                "The groups of the stage, each a `[process.<name>]`.",
            )
            .refs("ST-1"),
            opt("vars", VARS, "{}", "Stage variables.").refs("NS-1b"),
        ],
    },
    Table {
        id: "process",
        example: r##"[process.web]
instances = 4
working_dir = "/srv/quotes"
exec = "/srv/quotes/bin/web"
args = "--port ${port}"
env = { RUST_LOG = "info" }
restart = "on-failure"
max_instances = 16
stderr_level = "warning"
vars = { port = { counter = { start = 8000 } } }"##,
        title: "`[process.<name>]`",
        about: "A process group: a number of instances of one program.",
        keys: &[
            opt(
                "instances",
                Ty::Int(0, COUNT),
                "required; in a tool group: 0",
                "Number of instances at startup.",
            )
            .refs("P-1, P-1b, I-5"),
            req("working_dir", Ty::Str, "Working directory (`~` is expanded).").refs("P-1"),
            req("exec", Ty::Str, "The program.").refs("P-1, P-2"),
            opt("args", Ty::Str, "\"\"", "Its arguments.").refs("P-1"),
            opt("prefix", Ty::Str, "\"\"", "Words put before the program.").refs("P-1"),
            opt("shell", Ty::Bool, "false", "Run the command line through the shell.")
                .refs("P-1a"),
            opt("env", TEMPLATES, "{}", "Environment variables.").refs("P-11"),
            opt(
                "inherit_env",
                Ty::AnyOf(&[Ty::Enum(&["all", "none"]), STRINGS]),
                "\"all\"",
                "What of pinout's environment the instances get: all, none, or the listed variables.",
            )
            .refs("P-11a"),
            opt(
                "allow_secret_args",
                Ty::Bool,
                "false",
                "Allow secret variables on the command line.",
            )
            .refs("P-11f"),
            opt("nice", Ty::Int(-20, 19), "", "Scheduling priority.").refs("P-12"),
            opt("limits", Ty::Table("limits"), "", "Resource limits.").refs("P-12"),
            opt(
                "stdin",
                Ty::Enum(&["pipe", "null"]),
                "\"pipe\"",
                "What standard input is connected to.",
            )
            .refs("P-13"),
            opt(
                "signal_group",
                Ty::Bool,
                "true",
                "Signal the instance's process group, not only the process.",
            )
            .refs("P-14"),
            opt(
                "death_signal",
                Ty::Choice(Choice::Signal),
                "",
                "Signal the kernel sends each instance if pinout dies.",
            )
            .refs("P-15"),
            opt(
                "restart",
                Ty::Enum(&["always", "on-failure", "never"]),
                "\"always\"",
                "When an exited instance is restarted.",
            )
            .refs("S-2"),
            opt(
                "critical",
                Ty::AnyOf(&[Ty::Bool, Ty::Table("process_critical")]),
                "false",
                "Whether the application fails when the group does.",
            )
            .refs("S-5, S-5a"),
            opt(
                "max_instances",
                Ty::Int(0, COUNT),
                "",
                "Ceiling for scale and start requests.",
            )
            .refs("S-9a, BB-6"),
            opt(
                "max_runtime",
                Ty::Dur,
                "",
                "Time after launch at which an instance is stopped, as a failed exit.",
            )
            .refs("BB-4"),
            opt(
                "read_only",
                STRINGS,
                "[]",
                "Maps the group may only read; each must also be in `reads`, and not in `writes` or `rw` in \
                 `control.maps`. The instances are told in `PINOUT_READ_ONLY` (`facts,plan`), and a managed \
                 group's also in the setting `read_only`, so that they open the maps read-only. `pinout map` \
                 run by an instance refuses to write them.",
            )
            .refs("BB-11"),
            opt(
                "stop",
                STEPS,
                "[{action=\"terminate\"},{action=\"kill\",wait=10}]",
                "The stop sequence.",
            )
            .refs("P-8, P-8b"),
            opt(
                "settle",
                Ty::Dur,
                "\"1s\"",
                "A group with no ready check is ready once an instance has stayed running this long.",
            )
            .refs("P-6c"),
            opt(
                "stdout_level",
                Ty::Choice(Choice::Level),
                "\"info\"",
                "Log level of lines from standard output.",
            )
            .refs("O-2"),
            opt(
                "stderr_level",
                Ty::Choice(Choice::Level),
                "\"error\"",
                "Log level of lines from standard error.",
            )
            .refs("O-2a"),
            opt(
                "output",
                Ty::Str,
                "\"log\"",
                "Where output goes: `\"log\"`, `\"null\"`, `\"inherit\"`, or a path template. A path \
                 has a `/` in it: `\"./web.log\"`.",
            )
            .refs("O-3"),
            opt("reads", STRINGS, "[]", "Objects the group reads.").refs("I-2"),
            opt("writes", STRINGS, "[]", "Objects the group writes.").refs("I-2"),
            opt("tool", Ty::Bool, "false", "A tool group: in no stage, started on request.")
                .refs("I-5"),
            opt(
                "control",
                Ty::Table("process_control"),
                "",
                "What the group's instances may ask of pinout.",
            )
            .refs("I-6, I-7, BB-9"),
            opt("managed", Ty::Bool, "false", "A managed group.").refs("MP-1"),
            opt(
                "settings",
                Ty::Map(&Ty::Scalar, None),
                "{}",
                "Settings sent to managed instances.",
            )
            .refs("MP-3"),
            opt("vars", VARS, "{}", "Group variables.").refs("NS-1"),
            opt(
                "pre_check",
                Ty::Table("process_pre_check"),
                "",
                "A check run before an instance is launched.",
            )
            .refs("P-5"),
            opt(
                "ready",
                Ty::Table("process_ready"),
                "",
                "How an instance is known to be ready.",
            )
            .refs("P-6, MP-5"),
            opt(
                "on_ready",
                Ty::List(&Ty::Union(&["action_queue", "action_map_put"])),
                "[]",
                "Actions done when an instance is ready.",
            )
            .refs("P-7, P-7a, P-7d"),
            opt(
                "on_stop",
                Ty::List(&Ty::Union(&[
                    "stop_action_queue",
                    "stop_action_map_put",
                    "action_map_remove",
                ])),
                "[]",
                "Actions done when an instance has stopped.",
            )
            .refs("P-7b"),
            opt(
                "restart_seq",
                Ty::Table("process_restart_seq"),
                "",
                "How a rolling restart proceeds.",
            )
            .refs("P-9"),
            opt(
                "supervise",
                Ty::Table("supervise"),
                "",
                "Overrides of `[app.supervise]`.",
            ),
            opt(
                "liveness",
                Ty::Table("process_liveness"),
                "",
                "Managed groups only: liveness probing.",
            )
            .refs("MP-8"),
        ],
    },
    Table {
        id: "process_critical",
        example: r##"# The application fails if fewer than two web servers are ready.
[process.web]
critical = { min_ready = 2 }"##,
        title: "`critical` (table form)",
        about: "A group that is critical only below a number of ready instances.",
        keys: &[req(
            "min_ready",
            Ty::Int(0, COUNT),
            "The application fails when fewer instances are ready.",
        )
        .refs("S-5a")],
    },
    Table {
        id: "process_control",
        example: r##"[objects.prices]
kind = "map"

[process.web.control]
allow = ["scale", "status"]
maps = { prices = "r" }"##,
        title: "`[process.<name>.control]`",
        about: "What the group's instances may ask of pinout.",
        keys: &[
            opt(
                "allow",
                Ty::List(&Ty::Choice(Choice::Command)),
                "[]",
                "Control commands the group may send, on a control queue of its own.",
            )
            .refs("I-6"),
            opt(
                "approve",
                Ty::Bool,
                "false",
                "Hold the commands that `allow` admits, except `status`, `describe`, `tap-output` and `untap-output`, until an operator \
                 runs `pinout ctl <target> approve <id>` or `deny <id>`. Held commands are logged with their \
                 id and listed by `pinout status`.",
            )
            .refs("I-7"),
            opt(
                "maps",
                Ty::Map(&Ty::Enum(&["r", "rw"]), None),
                "{}",
                "Maps the instances may reach through control, by logical name: read, or read and write.",
            )
            .refs("BB-9"),
        ],
    },
    Table {
        id: "process_pre_check",
        example: r##"[process.web.pre_check]
command = "pg_isready -h db"
retries = 10
interval = "1s""##,
        title: "`[process.<name>.pre_check]`",
        about: "A shell check run before an instance is launched.",
        keys: &[
            req("command", Ty::Str, "The shell command.").refs("P-5"),
            opt("expect_exit", Ty::Int(0, 255), "0", "The exit status that passes."),
            opt("retries", Ty::Int(0, 1_000_000), "0", "Extra attempts.").refs("P-5b"),
            opt("interval", Ty::Dur, "\"2s\"", "Time between attempts."),
            opt("timeout", Ty::Dur, "\"30s\"", "Time allowed per attempt."),
        ],
    },
    Table {
        id: "process_ready",
        example: r##"[process.web.ready]
command = "curl -fsS http://localhost:8080/health"
retries = 30
interval = "1s"
timeout = "2s""##,
        title: "`[process.<name>.ready]`",
        about: "How an instance is known to be ready: a shell check, a built-in check (a TCP port, a file, an output line), or on a managed group a `ready` message. A check has one of `command`, `tcp`, `file` and `line`; one is required unless `notify = true`.",
        keys: &[
            opt("command", Ty::Str, "", "The shell ready-check.").refs("P-6"),
            opt(
                "tcp",
                Ty::Str,
                "",
                "Ready when a TCP connection to this address succeeds: `port` (on 127.0.0.1) or `host:port`, an IPv6 host in brackets.",
            )
            .refs("P-6d"),
            opt(
                "file",
                Ty::Str,
                "",
                "Ready when this path exists; relative to the group's `working_dir`.",
            )
            .refs("P-6d"),
            opt(
                "line",
                Ty::Str,
                "",
                "Ready when a line of the instance's output (stdout or stderr) matches this regular expression, within `timeout`. The lines written before the check starts count, up to 1000. Needs `output` to be `log` or a file.",
            )
            .refs("P-6d"),
            opt(
                "expect_exit",
                Ty::Int(0, 255),
                "0",
                "The exit status that passes (`command`).",
            ),
            opt(
                "retries",
                Ty::Int(0, 1_000_000),
                "20",
                "Extra attempts (`command`, `tcp`, `file`).",
            ),
            opt("interval", Ty::Dur, "\"5s\"", "Time between attempts."),
            opt(
                "timeout",
                Ty::Dur,
                "\"30s\"",
                "Time allowed per attempt; for `line`, the whole wait.",
            )
            .refs("P-6b"),
            opt(
                "notify",
                Ty::Bool,
                "false",
                "Managed groups only: wait for the instance's `ready` message.",
            )
            .refs("MP-5"),
            opt(
                "notify_timeout",
                Ty::Dur,
                "\"60s\"",
                "Time allowed for the `ready` message.",
            )
            .refs("MP-5"),
        ],
    },
    Table {
        id: "process_restart_seq",
        example: r##"[process.web.restart_seq]
batch = 1
steps = [
  { action = "signal", signal = "HUP" },
  { action = "terminate", wait = "30s" },
  { action = "kill", wait = "5s" },
]"##,
        title: "`[process.<name>.restart_seq]`",
        about: "How a rolling restart proceeds.",
        keys: &[
            opt("steps", STEPS, "the `stop` sequence", "The steps that stop an instance.")
                .refs("P-9"),
            opt(
                "batch",
                Ty::Int(1, COUNT),
                "all instances",
                "Instances restarted at once.",
            )
            .refs("P-9a, P-9b"),
        ],
    },
    Table {
        id: "process_liveness",
        example: r##"[process.web]
managed = true

[process.web.liveness]
interval = "5s"
timeout = "2s""##,
        title: "`[process.<name>.liveness]`",
        about: "Managed groups only: liveness probing.",
        keys: &[
            opt("interval", Ty::Dur, "\"10s\"", "Time between probes.").refs("MP-8"),
            opt("timeout", Ty::Dur, "\"5s\"", "Time allowed for the answer.").refs("MP-8"),
        ],
    },
    Table {
        id: "action_queue",
        example: r##"[objects.registry]
kind = "queue"

[[process.web.on_ready]]
queue = "${registry}"
fields = ["up", "${pinout.group}", "${pinout.instance}"]"##,
        title: "Action: add an item to a queue",
        about: "An entry of `on_ready`.",
        keys: &[
            req("queue", Ty::Str, "Physical queue name template.").refs("P-7"),
            req("fields", STRINGS, "The fields of the item.").refs("P-7"),
            ACTION_REQUIRED,
        ],
    },
    Table {
        id: "action_map_put",
        example: r##"[objects.members]
kind = "map"

[[process.web.on_ready]]
map = "${members}"
key = "web-${pinout.instance}"
value = "${pinout.instance_pid}"
required = true"##,
        title: "Action: put an entry in a map",
        about: "An entry of `on_ready`.",
        keys: &[
            req("map", Ty::Str, "Physical map name template.").refs("P-7a"),
            req("key", Ty::Str, "The key.").refs("P-7a"),
            req("value", Ty::Str, "The value.").refs("P-7a"),
            ACTION_REQUIRED,
        ],
    },
    Table {
        id: "stop_action_queue",
        example: r##"[objects.registry]
kind = "queue"

[[process.web.on_stop]]
queue = "${registry}"
fields = ["down", "${pinout.group}", "${pinout.instance}"]"##,
        title: "Stop action: add an item to a queue",
        about: "An entry of `on_stop`. A failure is logged and never fails the stop.",
        keys: &[
            req("queue", Ty::Str, "Physical queue name template.").refs("P-7b"),
            req("fields", STRINGS, "The fields of the item.").refs("P-7b"),
        ],
    },
    Table {
        id: "stop_action_map_put",
        example: r##"[objects.members]
kind = "map"

[[process.web.on_stop]]
map = "${members}"
key = "web-${pinout.instance}"
value = "down""##,
        title: "Stop action: put an entry in a map",
        about: "An entry of `on_stop`. A failure is logged and never fails the stop.",
        keys: &[
            req("map", Ty::Str, "Physical map name template.").refs("P-7b"),
            req("key", Ty::Str, "The key.").refs("P-7b"),
            req("value", Ty::Str, "The value.").refs("P-7b"),
        ],
    },
    Table {
        id: "action_map_remove",
        example: r##"[objects.members]
kind = "map"

[[process.web.on_stop]]
map = "${members}"
remove = "web-${pinout.instance}""##,
        title: "Stop action: remove an entry from a map",
        about: "An entry of `on_stop`. A failure is logged and never fails the stop.",
        keys: &[
            req("map", Ty::Str, "Physical map name template.").refs("P-7b"),
            req("remove", Ty::Str, "The key to remove.").refs("P-7b"),
        ],
    },
    Table {
        id: "step_shell",
        example: r##"[[process.web.stop]]
action = "shell"
command = "curl -fsS -X POST http://localhost:8080/drain"
timeout = "20s"

[[process.web.stop]]
action = "terminate"
wait = "30s""##,
        title: "Step: `action = \"shell\"`",
        about: "Runs a shell command.",
        keys: &[
            req("action", Ty::Enum(&["shell"]), "What the step does.").refs("P-8"),
            req("command", Ty::Str, "The shell command."),
            opt("timeout", Ty::Dur, "\"60s\"", "Time allowed.").refs("P-8d"),
            WAIT,
        ],
    },
    Table {
        id: "step_queue",
        example: r##"[objects.commands]
kind = "queue"

[[process.web.stop]]
action = "queue"
queue = "${commands}"
command = "drain"

[[process.web.stop]]
action = "kill"
wait = "20s""##,
        title: "Step: `action = \"queue\"`",
        about: "Adds `command` as one item to `queue`.",
        keys: &[
            req("action", Ty::Enum(&["queue"]), "What the step does.").refs("P-8"),
            req("queue", Ty::Str, "Physical queue name template."),
            req("command", Ty::Str, "The item."),
            WAIT,
        ],
    },
    Table {
        id: "step_signal",
        example: r##"[[process.web.stop]]
action = "signal"
signal = "QUIT"

[[process.web.stop]]
action = "kill"
wait = "10s""##,
        title: "Step: `action = \"signal\"`",
        about: "Sends the named signal.",
        keys: &[
            req("action", Ty::Enum(&["signal"]), "What the step does.").refs("P-8"),
            req("signal", Ty::Choice(Choice::Signal), "The signal."),
            WAIT,
        ],
    },
    Table {
        id: "step_plain",
        example: r##"[process.web]
managed = true
stop = [
  { action = "request" },
  { action = "terminate", wait = "20s" },
  { action = "kill", wait = "5s" },
]"##,
        title: "Step: `action = \"terminate\"`, `\"kill\"` or `\"request\"`",
        about: "Sends SIGTERM, sends SIGKILL, or (managed groups only) sends `stop` on the channel.",
        keys: &[
            req(
                "action",
                Ty::Enum(&["terminate", "kill", "request"]),
                "What the step does.",
            )
            .refs("P-8, MP-7"),
            WAIT,
        ],
    },
    Table {
        id: "job",
        example: r##"[job.compact]
schedule = "30 2 * * *"      # 02:30 every day, local time
working_dir = "/srv/quotes"
command = "bin/compact --older-than 7d"
timeout = "30m"

[job.push_metrics]
interval = "1m"
working_dir = "/srv/quotes"
command = "bin/push-metrics""##,
        title: "`[job.<name>]`",
        about: "A shell command run every `interval`, or at the times of `schedule`; a job has one \
                of the two. Runs begin once the application is running and end when it shuts \
                down; a run that would start while the last is still going is skipped.",
        keys: &[
            opt("interval", Ty::Dur, "", "Time between runs."),
            opt(
                "schedule",
                Ty::Str,
                "",
                "A calendar schedule in place of `interval`, in the host's local time: five \
                 cron fields, `minute hour day-of-month month day-of-week` (`\"30 2 * * *\"` is \
                 02:30 every day), or `@hourly`, `@daily`, `@weekly`, `@monthly`, `@yearly`. A \
                 time that summer time skips runs at the change; one it repeats runs once.",
            )
            .refs("H-5c"),
            req("working_dir", Ty::Str, "Working directory."),
            req("command", Ty::Str, "The shell command."),
            opt("timeout", Ty::Dur, "\"60s\"", "Time allowed."),
        ],
    },
    Table {
        id: "watch",
        example: r##"[watch.deploy]
path = "/srv/quotes/current"
action = "restart web"
settle = "10s""##,
        title: "`[watch.<name>]`",
        about: "Does something when a file or directory changes.",
        keys: &[
            req("path", Ty::Str, "What to watch."),
            req("action", Ty::Str, "What to do: `shutdown`, `restart <selector>` or `reload [<group>]`."),
            opt(
                "settle",
                Ty::Dur,
                "\"5s\"",
                "Time without changes before the action runs.",
            ),
            opt("poll", Ty::Dur, "\"2s\"", "Time between looks at the path."),
        ],
    },
    Table {
        id: "fanout",
        example: r##"[objects.ticks]
kind = "queue"

[objects.ticks_audit]
kind = "queue"

[objects.ticks_live]
kind = "queue"

[fanout.ticks]
from = "ticks"
to = ["ticks_audit", "ticks_live"]
blocking = ["ticks_audit"]"##,
        title: "`[fanout.<name>]`",
        about: "Copies every item of one queue to several.",
        keys: &[
            req("from", Ty::Str, "Logical name of the input queue."),
            req("to", STRINGS, "Logical names of the output queues."),
            opt(
                "blocking",
                STRINGS,
                "[]",
                "Outputs, among those of `to`, that apply back-pressure: a full one is waited for.",
            ),
        ],
    },
    Table {
        id: "var_shell",
        example: r##"[vars]
revision = { shell = "git -C /srv/quotes rev-parse --short HEAD" }
cores = { shell = "nproc", type = "integer" }

[process.web]
env = { REVISION = "${revision}", WORKERS = "${cores}" }"##,
        title: "Variable: `shell`",
        about: "The output of a shell command.",
        keys: &[
            req("shell", Ty::Str, "The shell command."),
            opt(
                "type",
                Ty::Enum(&["string", "integer", "lines"]),
                "\"string\"",
                "How the output is read.",
            ),
            opt(
                "timeout",
                Ty::Dur,
                "\"30s\"",
                "Time allowed. A literal duration, not a template.",
            ),
            PER,
            SECRET,
        ],
    },
    Table {
        id: "var_counter",
        example: r##"[process.web]
args = "--port ${port}"
vars = { port = { counter = { start = 8000 } } }"##,
        title: "Variable: `counter`",
        about: "A number that steps at every draw.",
        keys: &[
            req("counter", Ty::Table("var_counter_spec"), "Start and step."),
            PER,
            SECRET,
        ],
    },
    Table {
        id: "var_cycle",
        example: r##"[vars]
hubs = ["hub-a:9000", "hub-b:9000"]

[process.web]
args = "--hub ${hub}"
vars = { hub = { cycle = "${hubs}" } }"##,
        title: "Variable: `cycle`",
        about: "The items of a list, in turn.",
        keys: &[
            req(
                "cycle",
                Ty::AnyOf(&[Ty::List(&Ty::Any), Ty::Str]),
                "The list, or one reference to a list such as `\"${hubs}\"`.",
            ),
            PER,
            SECRET,
        ],
    },
    Table {
        id: "var_map",
        example: r##"[vars]
region = "eu1"
ports = { eu1 = 8100, us2 = 8200 }
base_port = { map = "${region}", pairs = "${ports}", default = 8000 }

[process.web]
args = "--port ${base_port}""##,
        title: "Variable: `map`",
        about: "A lookup of a key in a table of pairs.",
        keys: &[
            req("map", Ty::Str, "The key to look up, a template."),
            req(
                "pairs",
                Ty::AnyOf(&[Ty::Map(&Ty::Any, None), Ty::Str]),
                "The table, or one reference to a table such as `\"${ports}\"`.",
            ),
            opt("default", Ty::Any, "", "The value when the key is not found."),
            PER,
            SECRET,
        ],
    },
    Table {
        id: "var_expr",
        example: r##"[vars]
servers = 8
batch = { expr = "max(1, ${servers} / 4)" }

[process.web]
instances = "${servers}"
restart_seq = { batch = "${batch}" }"##,
        title: "Variable: `expr`",
        about: "The value of an expression.",
        keys: &[req("expr", Ty::Str, "The expression."), PER, SECRET],
    },
    Table {
        id: "var_file",
        example: r##"[vars]
db_password = { file = "/run/secrets/db_password", secret = true }

[process.web]
env = { DB_PASSWORD = "${db_password}" }"##,
        title: "Variable: `file`",
        about: "The contents of a file.",
        keys: &[req("file", Ty::Str, "Path template."), PER, SECRET],
    },
    Table {
        id: "var_literal",
        example: r##"[vars]
# A table whose keys are names of kinds.
sources = { literal = { file = "/etc/quotes/a.csv", shell = "/bin/sh" } }
greeting = { literal = "hello", per = "global" }

[process.web]
args = "--source ${sources.file} --greeting ${greeting}""##,
        title: "Variable: `literal`",
        about: "A literal, written out in full. Needed for a table literal that has the name of a kind among its keys, and to give a literal `per` or `secret`.",
        keys: &[
            req(
                "literal",
                Ty::Any,
                "The value. Strings in it are templates.",
            ),
            PER,
            SECRET,
        ],
    },
    Table {
        id: "var_counter_spec",
        example: r##"[process.web]
args = "--port ${port}"
vars = { port = { counter = { start = 9000, step = 2 } } }"##,
        title: "`counter` (the table)",
        about: "Start and step of a counter variable.",
        keys: &[
            opt("start", Ty::Int(i64::MIN, i64::MAX), "0", "The first value."),
            opt(
                "step",
                Ty::Int(i64::MIN, i64::MAX),
                "1",
                "Added at every draw; not 0.",
            ),
        ],
    },
];

/// The table with this id.
#[must_use]
pub fn table(id: &str) -> Option<&'static Table> {
    TABLES.iter().find(|t| t.id == id)
}

// ----- JSON Schema -----

fn reference(id: &str) -> Value {
    json!({ "$ref": format!("#/definitions/{id}") })
}

fn strings(values: &[String]) -> Value {
    Value::Array(values.iter().map(|s| Value::String(s.clone())).collect())
}

/// An integer or a template string.
fn number(integer: Value, what: &str) -> Value {
    json!({
        "anyOf": [
            integer,
            { "type": "string", "description": what },
        ]
    })
}

fn ty_schema(ty: &Ty) -> Value {
    match ty {
        Ty::Str => json!({ "type": "string" }),
        Ty::Int(lo, hi) => {
            let mut int = Map::new();
            int.insert("type".to_owned(), json!("integer"));
            if *lo != i64::MIN {
                int.insert("minimum".to_owned(), json!(lo));
            }
            if *hi != i64::MAX {
                int.insert("maximum".to_owned(), json!(hi));
            }
            number(Value::Object(int), "a template that resolves to an integer")
        }
        Ty::Dur => number(
            json!({ "type": "integer", "minimum": 0, "description": "seconds" }),
            "a duration with a unit (ms, s, m, h), or a template that resolves to one",
        ),
        Ty::Size => number(
            json!({ "type": "integer", "minimum": 0, "description": "bytes" }),
            "a size with a unit (KiB, MiB, GiB), or a template that resolves to one",
        ),
        Ty::Limit => number(
            json!({ "type": "integer", "minimum": 0 }),
            "a size with a unit (KiB, MiB, GiB), a template that resolves to one, or \"unlimited\"",
        ),
        Ty::Bool => json!({ "type": "boolean" }),
        Ty::Enum(values) => json!({ "type": "string", "enum": values }),
        Ty::Choice(c) => json!({ "type": "string", "enum": strings(&c.values()) }),
        Ty::Format => json!({ "type": "integer", "enum": [1] }),
        Ty::List(item) => json!({ "type": "array", "items": ty_schema(item) }),
        Ty::Map(value, names) => {
            let mut m = Map::new();
            m.insert("type".to_owned(), json!("object"));
            if let Some(pattern) = names {
                m.insert("propertyNames".to_owned(), json!({ "pattern": pattern }));
            }
            m.insert("additionalProperties".to_owned(), ty_schema(value));
            Value::Object(m)
        }
        Ty::Table(id) => reference(id),
        Ty::Union(ids) => {
            json!({ "anyOf": ids.iter().map(|id| reference(id)).collect::<Vec<_>>() })
        }
        Ty::AnyOf(types) => {
            json!({ "anyOf": types.iter().map(ty_schema).collect::<Vec<_>>() })
        }
        Ty::Var => reference("var"),
        Ty::Scalar => json!({ "type": ["string", "number", "boolean"] }),
        Ty::Any => json!({}),
    }
}

fn key_schema(key: &Key) -> Value {
    let inner = ty_schema(&key.ty);
    // Draft 7 ignores what stands next to a `$ref`.
    let mut m = match inner {
        Value::Object(m) if !m.contains_key("$ref") => m,
        other => {
            let mut m = Map::new();
            m.insert("allOf".to_owned(), json!([other]));
            m
        }
    };
    let mut text = key.about.to_owned();
    match serde_json::from_str::<Value>(key.default) {
        Ok(v) => {
            m.insert("default".to_owned(), v);
        }
        Err(_) if !key.default.is_empty() => {
            let _ = write!(text, " Default: {}.", key.default);
        }
        Err(_) => {}
    }
    if !key.refs.is_empty() {
        let _ = write!(text, " ({})", key.refs);
    }
    m.insert("description".to_owned(), Value::String(text));
    Value::Object(m)
}

fn table_schema(t: &Table) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("title".to_owned(), json!(t.title.replace('`', "")));
    m.insert("description".to_owned(), json!(t.about));
    m.insert("type".to_owned(), json!("object"));
    let props: Map<String, Value> = t
        .keys
        .iter()
        .map(|k| (k.name.to_owned(), key_schema(k)))
        .collect();
    m.insert("properties".to_owned(), Value::Object(props));
    let required: Vec<&str> = t
        .keys
        .iter()
        .filter(|k| k.required)
        .map(|k| k.name)
        .collect();
    if !required.is_empty() {
        m.insert("required".to_owned(), json!(required));
    }
    if t.id == "process" {
        // `instances` is required except in a tool group, which has none
        // unless it says so (I-5).
        m.insert(
            "if".to_owned(),
            json!({ "properties": { "tool": { "const": true } }, "required": ["tool"] }),
        );
        m.insert("else".to_owned(), json!({ "required": ["instances"] }));
    }
    m.insert("additionalProperties".to_owned(), json!(false));
    m
}

/// The keys that select the kind of a variable definition.
#[must_use]
pub fn var_kind_keys() -> Vec<&'static str> {
    VAR_KINDS
        .iter()
        .filter_map(|id| table(id)?.keys.first().map(|k| k.name))
        .collect()
}

fn var_schema() -> Value {
    let mut any: Vec<Value> = vec![
        json!({
            "description": "a literal; strings in it are templates",
            "type": ["string", "integer", "number", "boolean", "array"],
        }),
        json!({
            "description": "a table literal with none of the kind keys",
            "type": "object",
            "propertyNames": { "not": { "enum": var_kind_keys() } },
        }),
    ];
    any.extend(VAR_KINDS.iter().map(|id| reference(id)));
    json!({
        "title": "Variable definition",
        "anyOf": any,
    })
}

/// The JSON Schema (draft 7) of the config format (CFG-8).
///
/// It is closed (`additionalProperties: false`) wherever the validator
/// rejects unknown keys, and open where the keys are the user's: variable
/// tables, `env`, `settings`, seed tables and the like. A config the
/// validator accepts is valid against it; the reverse does not hold, since
/// the validator also checks what a schema cannot (names that must be
/// defined, templates, ranges of resolved values).
#[must_use]
pub fn json_schema() -> Value {
    let mut definitions = Map::new();
    let mut root = Map::new();
    root.insert(
        "$schema".to_owned(),
        json!("http://json-schema.org/draft-07/schema#"),
    );
    for t in TABLES {
        if t.id == ROOT {
            let mut m = table_schema(t);
            m.insert("title".to_owned(), json!("pinout configuration"));
            root.append(&mut m);
        } else {
            definitions.insert(t.id.to_owned(), Value::Object(table_schema(t)));
        }
    }
    definitions.insert("var".to_owned(), var_schema());
    root.insert("definitions".to_owned(), Value::Object(definitions));
    Value::Object(root)
}

// ----- Markdown reference -----

fn cell(text: &str) -> String {
    text.replace('|', "\\|")
}

fn title_of(id: &str) -> &'static str {
    table(id).map_or("?", |t| t.title)
}

fn ty_text(ty: &Ty) -> String {
    let quoted = |values: &mut dyn Iterator<Item = String>| -> String {
        values
            .map(|v| format!("`\"{v}\"`"))
            .collect::<Vec<_>>()
            .join(" | ")
    };
    match ty {
        Ty::Str => "string".to_owned(),
        Ty::Int(..) => "int*".to_owned(),
        Ty::Dur => "dur*".to_owned(),
        Ty::Size => "size*".to_owned(),
        Ty::Limit => "size* | `\"unlimited\"`".to_owned(),
        Ty::Bool => "bool".to_owned(),
        Ty::Enum(values) => quoted(&mut values.iter().map(|v| (*v).to_owned())),
        Ty::Choice(Choice::Level) => quoted(&mut Choice::Level.values().into_iter()),
        Ty::Choice(c) => c.label().to_owned(),
        Ty::Format => "`1`".to_owned(),
        Ty::List(item) => format!("[{}]", ty_text(item)),
        Ty::Map(value, _) => match value {
            Ty::Str => "table of strings".to_owned(),
            Ty::Var => "table of variable definitions".to_owned(),
            Ty::Scalar => "table of strings, numbers or booleans".to_owned(),
            Ty::Any => "table".to_owned(),
            Ty::Table(id) => format!("tables by name: {}", title_of(id)),
            Ty::Union(_) => format!("tables by name: {}", ty_text(value)),
            other => format!("table of {}", ty_text(other)),
        },
        Ty::Table(id) => format!("table: {}", title_of(id)),
        Ty::Union(ids) => ids
            .iter()
            .map(|id| title_of(id))
            .collect::<Vec<_>>()
            .join(" | "),
        Ty::AnyOf(types) => types.iter().map(ty_text).collect::<Vec<_>>().join(" | "),
        Ty::Var => "variable definition".to_owned(),
        Ty::Scalar => "string | number | bool".to_owned(),
        Ty::Any => "any".to_owned(),
    }
}

fn range_text(ty: &Ty) -> Option<String> {
    match ty {
        Ty::Int(lo, hi) if *lo != i64::MIN && *hi != i64::MAX => Some(format!("{lo} to {hi}")),
        _ => None,
    }
}

fn default_text(key: &Key) -> String {
    if key.required {
        "required".to_owned()
    } else if key.default.is_empty() {
        "—".to_owned()
    } else if serde_json::from_str::<Value>(key.default).is_ok() || key.default.starts_with('[') {
        format!("`{}`", key.default)
    } else {
        key.default.to_owned()
    }
}

/// The title of the reference's section on variable definitions.
const VAR_DEFS: &str = "Variable definitions";

/// The anchor GitHub gives a heading: lower case, spaces as hyphens, and
/// every other character but letters, digits, `-` and `_` dropped.
fn anchor(title: &str) -> String {
    title
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            '-' | '_' => Some(c),
            c if c.is_alphanumeric() => Some(c.to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

/// The config reference, as Markdown, rendered from [`TABLES`] (NF-9).
#[must_use]
pub fn reference_markdown() -> String {
    let mut out = String::new();
    out.push_str(
        "# pinout configuration reference\n\
         \n\
         A config is one TOML file. A key that is not listed here is an error.\n\
         \n\
         - Every string is a template: `${name}` is replaced by the value of a variable.\n\
         - `int*` is an integer, or a string template that resolves to one.\n\
         - `dur*` is a duration: integer seconds, or a string with a unit (`ms`, `s`, `m`, `h`).\n\
         - `size*` is a size: integer bytes, or a string with a unit (`KiB`, `MiB`, `GiB`).\n\
         - A signal name is written with or without `SIG`: `\"SIGTERM\"` or `\"TERM\"`.\n",
    );
    let _ = writeln!(
        out,
        "- A control command is one of: {}.",
        COMMANDS.join(", ")
    );
    let _ = writeln!(out, "- An event name is one of: {}.", EVENTS.join(", "));
    out.push_str("\n## Contents\n\n");
    for t in TABLES {
        let _ = writeln!(out, "- [{}](#{})", t.title, anchor(t.title));
        if t.id == ROOT {
            let _ = writeln!(out, "- [{VAR_DEFS}](#{})", anchor(VAR_DEFS));
        }
    }
    for t in TABLES {
        let _ = write!(out, "\n## {}\n\n{}\n\n", t.title, t.about);
        out.push_str("| Key | Type | Default | Description |\n|---|---|---|---|\n");
        for k in t.keys {
            let mut about = k.about.to_owned();
            if let Some(r) = range_text(&k.ty) {
                let _ = write!(about, " Range: {r}.");
            }
            if !k.refs.is_empty() {
                let _ = write!(about, " ({})", k.refs);
            }
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} |",
                k.name,
                cell(&ty_text(&k.ty)),
                cell(&default_text(k)),
                cell(&about),
            );
        }
        let _ = write!(out, "\n```toml\n{}\n```\n", t.example);
        if t.id == ROOT {
            out.push_str(
                "\n## Variable definitions\n\
                 \n\
                 An entry of a `vars` table is a literal (any TOML value; strings in it are \
                 templates), or a table with exactly one of the kind keys below. A table \
                 with none of them is a table literal.\n",
            );
            let _ = writeln!(
                out,
                "\nKind keys: {}.",
                var_kind_keys()
                    .iter()
                    .map(|k| format!("`{k}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    out
}
