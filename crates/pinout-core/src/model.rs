//! The validated application (DESIGN §5.1). Templates and expressions are
//! kept parsed, so they can be rendered later for each stage, group and
//! instance. Every field that accepts a template carries its origin, so an
//! error found at run time can still name file, line and key path.

use std::collections::HashMap;
use std::time::Duration;

use indexmap::IndexMap;

use crate::diag::Origin;
use crate::objects::ObjectKind;
use crate::vars::Level;
use crate::vars::expr::Expr;
use crate::vars::template::Template;
use crate::vars::value::Value;

/// Index of a stage in [`App::stages`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StageId(pub u32);
/// Index of a group in [`App::groups`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GroupId(pub u32);
/// Index of an object in [`App::objects`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId(pub u32);

/// A string field: a template and where it was written.
#[derive(Debug, Clone, PartialEq)]
pub struct Text {
    /// The parsed template.
    pub tpl: Template,
    /// Where it was written.
    pub at: Origin,
}

/// A literal number, or a template that must resolve to one (CFG-3a).
#[derive(Debug, Clone, PartialEq)]
pub enum Num<T> {
    /// Written as a number, or as a string without references.
    Lit(T),
    /// A string with references.
    Tpl(Template),
}

/// An integer field with its range.
#[derive(Debug, Clone, PartialEq)]
pub struct IntField {
    /// The value or template.
    pub spec: Num<i64>,
    /// Smallest allowed value.
    pub min: i64,
    /// Largest allowed value.
    pub max: i64,
    /// Where it was written (or the key it defaults for).
    pub at: Origin,
}

/// A duration field (CFG-3b).
#[derive(Debug, Clone, PartialEq)]
pub struct DurField {
    /// The value or template.
    pub spec: Num<Duration>,
    /// Where it was written.
    pub at: Origin,
}

/// A size field, in bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct SizeField {
    /// The value or template.
    pub spec: Num<u64>,
    /// Where it was written.
    pub at: Origin,
}

/// A resource limit: a number (or size), or `"unlimited"`.
#[derive(Debug, Clone, PartialEq)]
pub enum LimitField {
    /// No limit.
    Unlimited,
    /// A limit in bytes (or a count, for `nofile`).
    Value(SizeField),
}

/// Resource limits (H-3, P-12).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Limits {
    /// Core dump size.
    pub core: Option<LimitField>,
    /// Stack size.
    pub stack: Option<LimitField>,
    /// Open files.
    pub nofile: Option<LimitField>,
}

/// A literal value in the config whose strings are templates.
#[derive(Debug, Clone, PartialEq)]
pub enum LitValue {
    /// A string template.
    Str(Template),
    /// Integer.
    Int(i64),
    /// Float.
    Float(f64),
    /// Boolean.
    Bool(bool),
    /// List.
    List(Vec<LitValue>),
    /// Table.
    Table(IndexMap<String, LitValue>),
}

/// The declared type of a shell variable's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellType {
    /// The output with trailing newlines removed.
    String,
    /// The output parsed as an integer.
    Integer,
    /// One list element per line.
    Lines,
}

/// A list given inline or by reference.
#[derive(Debug, Clone, PartialEq)]
pub enum ListSrc {
    /// Inline elements.
    Items(Vec<LitValue>),
    /// A template that is one reference to a list.
    Ref(Template),
}

/// A table given inline or by reference.
#[derive(Debug, Clone, PartialEq)]
pub enum PairsSrc {
    /// Inline pairs.
    Table(IndexMap<String, LitValue>),
    /// A template that is one reference to a table.
    Ref(Template),
}

/// A variable's kind (spec §4.3).
#[derive(Debug, Clone, PartialEq)]
pub enum VarKind {
    /// A literal from a variable file or the command line: not a template.
    Value(Value),
    /// A literal in the config: strings are templates.
    Literal(LitValue),
    /// Output of a shell command.
    Shell {
        /// The command.
        command: Template,
        /// How to read its output.
        ty: ShellType,
        /// Time allowed.
        timeout: Duration,
    },
    /// An integer sequence.
    Counter {
        /// First value.
        start: IntField,
        /// Increment.
        step: IntField,
    },
    /// Round-robin over a list.
    Cycle(ListSrc),
    /// Lookup of a key in a table.
    Map {
        /// The key.
        key: Template,
        /// The table.
        pairs: PairsSrc,
        /// Value for a missing key.
        default: Option<LitValue>,
    },
    /// Integer expression.
    Expr(Expr),
    /// Contents of a file, trimmed (P-11c).
    File(Template),
}

/// Where a variable's winning definition came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarSource {
    /// `[vars]`, a stage's `vars` or a group's `vars`.
    Config,
    /// A file listed in `[app].variable_files`.
    VariableFile,
    /// A file named on the command line.
    CliFile,
    /// A `name=value` pair on the command line.
    CliPair,
    /// An object's logical name (NS-5).
    Object,
}

/// A variable definition.
#[derive(Debug, Clone, PartialEq)]
pub struct VarDef {
    /// What it is.
    pub kind: VarKind,
    /// Declared `per` (NS-7c).
    pub per: Option<Level>,
    /// Declared `secret = true` (P-11d).
    pub secret: bool,
    /// Where the winning definition came from.
    pub source: VarSource,
    /// Where it was written.
    pub at: Origin,
}

/// Where a variable is defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DefSite {
    /// The global scope.
    Global,
    /// A stage's `vars`.
    Stage(StageId),
    /// A group's `vars`.
    Group(GroupId),
}

/// Object ownership (SO-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    /// Created by and private to this application instance.
    Owned,
    /// Created under a stable name for others to import.
    Exported,
    /// Created by someone else.
    Imported,
}

impl Ownership {
    /// The config spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owned => "owned",
            Self::Exported => "exported",
            Self::Imported => "imported",
        }
    }
}

/// What a full map does (BB-8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WhenFull {
    /// Evict least-recently-written entries.
    #[default]
    Evict,
    /// Refuse the write.
    Fail,
}

/// Queue options as written (SO-6, SO-6a).
#[derive(Debug, Clone, PartialEq)]
pub struct QueueSpec {
    /// Maximum depth; 0 = unlimited.
    pub max_depth: IntField,
    /// Drop items when full.
    pub discard: bool,
    /// Adaptive LIFO.
    pub limit_lifo: bool,
    /// CoDel-style delay target.
    pub target_delay: Option<DurField>,
    /// Item age at which a time-limit event fires.
    pub time_limit: Option<DurField>,
    /// Depth at which a level event fires.
    pub level: Option<IntField>,
}

/// One seed entry (BB-1): a key template and a value whose strings are
/// templates.
#[derive(Debug, Clone, PartialEq)]
pub struct SeedEntry {
    /// The key.
    pub key: Text,
    /// The value; converted to bytes when the map is seeded (spec §11.1).
    pub value: LitValue,
}

/// Map options as written (SO-6b, BB-1, BB-2, BB-8).
#[derive(Debug, Clone, PartialEq)]
pub struct MapSpec {
    /// Maximum size in bytes; 0 = unlimited.
    pub max_size: SizeField,
    /// Inline seed entries.
    pub seed: Vec<SeedEntry>,
    /// Seed file path.
    pub seed_file: Option<Text>,
    /// Snapshot path.
    pub snapshot: Option<Text>,
    /// Behaviour when full.
    pub when_full: WhenFull,
}

/// Kind-specific options as written.
#[derive(Debug, Clone, PartialEq)]
pub enum ObjectSpec {
    /// A queue.
    Queue(QueueSpec),
    /// A map.
    Map(MapSpec),
    /// A kind without options (yet).
    None,
}

/// A shared object (spec §3.4).
#[derive(Debug, Clone, PartialEq)]
pub struct Object {
    /// Its id.
    pub id: ObjectId,
    /// Logical name; also a global variable (NS-5).
    pub name: String,
    /// Kind.
    pub kind: ObjectKind,
    /// Ownership.
    pub ownership: Ownership,
    /// Physical name template (SO-2a).
    pub physical: Text,
    /// Exported and kept at shutdown (SO-2b).
    pub persist: bool,
    /// Kind-specific options.
    pub spec: ObjectSpec,
    /// Where it was written.
    pub at: Origin,
}

/// A stage (spec §3.5).
#[derive(Debug, Clone, PartialEq)]
pub struct Stage {
    /// Its id; stages start in id order and stop in reverse.
    pub id: StageId,
    /// Name.
    pub name: String,
    /// Its groups.
    pub groups: Vec<GroupId>,
    /// Stage variables (NS-1b).
    pub vars: IndexMap<String, VarDef>,
    /// Where it was written.
    pub at: Origin,
}

/// What a group inherits of pinout's environment (P-11a).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InheritEnv {
    /// Everything.
    All,
    /// Only `PATH HOME USER LANG TZ`.
    None,
    /// The listed names, and prefixes written `PREFIX*`.
    List(Vec<String>),
}

/// The names inherited under `inherit_env = "none"`.
pub const MINIMAL_ENV: &[&str] = &["PATH", "HOME", "USER", "LANG", "TZ"];

/// A process's stdin (P-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdinMode {
    /// A pipe held by pinout.
    Pipe,
    /// `/dev/null`.
    Null,
}

/// Restart policy (S-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartPolicy {
    /// Restart after every exit.
    Always,
    /// Restart after a failed exit.
    OnFailure,
    /// Never restart.
    Never,
}

/// Criticality (S-5, S-5a).
#[derive(Debug, Clone, PartialEq)]
pub enum Critical {
    /// Not critical.
    No,
    /// Every instance must be ready.
    Yes,
    /// At least this many instances must be ready.
    MinReady(IntField),
}

/// Log level (O-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    /// Debug.
    Debug,
    /// Info.
    Info,
    /// Warning.
    Warning,
    /// Error.
    Error,
    /// Critical.
    Critical,
}

/// Where a process's output goes (O-3).
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// Into pinout's log.
    Log,
    /// `/dev/null`.
    Null,
    /// pinout's own descriptors.
    Inherit,
    /// A rotating file per slot.
    File(Text),
}

/// A signal by name, with its Linux number (the same on x86_64 and aarch64).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signal {
    /// `SIGTERM` and so on.
    pub name: &'static str,
    /// The number.
    pub number: i32,
}

/// The signals a config may name.
pub const SIGNALS: &[Signal] = &[
    Signal {
        name: "SIGHUP",
        number: 1,
    },
    Signal {
        name: "SIGINT",
        number: 2,
    },
    Signal {
        name: "SIGQUIT",
        number: 3,
    },
    Signal {
        name: "SIGABRT",
        number: 6,
    },
    Signal {
        name: "SIGKILL",
        number: 9,
    },
    Signal {
        name: "SIGUSR1",
        number: 10,
    },
    Signal {
        name: "SIGUSR2",
        number: 12,
    },
    Signal {
        name: "SIGALRM",
        number: 14,
    },
    Signal {
        name: "SIGTERM",
        number: 15,
    },
    Signal {
        name: "SIGCONT",
        number: 18,
    },
    Signal {
        name: "SIGSTOP",
        number: 19,
    },
    Signal {
        name: "SIGWINCH",
        number: 28,
    },
];

impl Signal {
    /// Looks a signal up by name, with or without the `SIG` prefix.
    #[must_use]
    pub fn by_name(name: &str) -> Option<Self> {
        SIGNALS
            .iter()
            .find(|s| s.name == name || s.name.strip_prefix("SIG") == Some(name))
            .copied()
    }
}

/// What a stop or restart step does (spec §3.6).
#[derive(Debug, Clone, PartialEq)]
pub enum StepAction {
    /// Run a shell command.
    Shell {
        /// The command.
        command: Text,
        /// Time allowed (P-8d).
        timeout: DurField,
    },
    /// Add `command` as one item to `queue`.
    Queue {
        /// Physical queue name template.
        queue: Text,
        /// The item.
        command: Text,
    },
    /// SIGTERM.
    Terminate,
    /// SIGKILL.
    Kill,
    /// A named signal.
    Signal(Signal),
    /// Managed only: send `stop` on the channel (MP-7).
    Request,
}

/// One step of a stop or restart sequence.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// What to do.
    pub action: StepAction,
    /// Time to wait for exit before the step runs (P-8a).
    pub wait: Option<DurField>,
    /// Where it was written.
    pub at: Origin,
}

/// A pre-check (P-5).
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    /// Shell command.
    pub command: Text,
    /// Exit status that means success.
    pub expect_exit: IntField,
    /// Extra attempts.
    pub retries: IntField,
    /// Time between attempts.
    pub interval: DurField,
    /// Time allowed per attempt.
    pub timeout: DurField,
}

/// A ready check (P-6, MP-5).
#[derive(Debug, Clone, PartialEq)]
pub struct Ready {
    /// Shell command, if any.
    pub command: Option<Text>,
    /// Built-in check: a TCP address that accepts connections, `port` or
    /// `host:port` (P-6d).
    pub tcp: Option<Text>,
    /// Built-in check: a path that exists (P-6d).
    pub file: Option<Text>,
    /// Built-in check: a regular expression that a line of the
    /// instance's output matches (P-6d).
    pub line: Option<Text>,
    /// Exit status that means success.
    pub expect_exit: IntField,
    /// Extra attempts.
    pub retries: IntField,
    /// Time between attempts.
    pub interval: DurField,
    /// Time allowed per attempt (P-6b).
    pub timeout: DurField,
    /// Wait for the managed `ready` message.
    pub notify: bool,
    /// Time allowed for it.
    pub notify_timeout: DurField,
}

/// What an on-ready or on-stop action does (spec §7.4).
#[derive(Debug, Clone, PartialEq)]
pub enum ActionKind {
    /// Add a vector of fields to a queue.
    QueuePut {
        /// Physical queue name template.
        queue: Text,
        /// The fields.
        fields: Vec<Text>,
    },
    /// Put a key and value into a map.
    MapPut {
        /// Physical map name template.
        map: Text,
        /// Key.
        key: Text,
        /// Value.
        value: Text,
    },
    /// Remove a key from a map (on-stop only).
    MapRemove {
        /// Physical map name template.
        map: Text,
        /// Key.
        key: Text,
    },
}

/// An on-ready or on-stop action.
#[derive(Debug, Clone, PartialEq)]
pub struct Action {
    /// What to do.
    pub kind: ActionKind,
    /// A failure fails the start (P-7d).
    pub required: bool,
    /// Where it was written.
    pub at: Origin,
}

/// A restart sequence (P-9).
#[derive(Debug, Clone, PartialEq)]
pub struct RestartSeq {
    /// Steps; `None` means the stop sequence.
    pub steps: Option<Vec<Step>>,
    /// Instances restarted at once; `None` means all.
    pub batch: Option<IntField>,
}

/// Supervision policy (spec §3.7), with app defaults already merged in.
#[derive(Debug, Clone, PartialEq)]
pub struct Supervise {
    /// First backoff delay.
    pub backoff_initial: DurField,
    /// Largest backoff delay.
    pub backoff_max: DurField,
    /// Time in Ready after which backoff resets.
    pub backoff_reset: DurField,
    /// Failures within the window before giving up; 0 = never.
    pub give_up_after: IntField,
    /// The window.
    pub give_up_window: DurField,
    /// Minimum grace before the final SIGKILL.
    pub grace_min: DurField,
}

/// Liveness pings (MP-8).
#[derive(Debug, Clone, PartialEq)]
pub struct Liveness {
    /// Time between pings.
    pub interval: DurField,
    /// Time allowed for the pong.
    pub timeout: DurField,
}

/// Access a group's control queue grants to a map (BB-9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapAccess {
    /// Read.
    Read,
    /// Read and write.
    ReadWrite,
}

/// A group's own control queue (I-6).
#[derive(Debug, Clone, PartialEq)]
pub struct GroupControl {
    /// Commands accepted.
    pub allow: Vec<String>,
    /// Hold accepted commands for approval (I-7, P3).
    pub approve: bool,
    /// Map access for `pinout map` and tools.
    pub maps: Vec<(ObjectId, MapAccess)>,
}

/// The commands of spec §8.5.
pub const COMMANDS: &[&str] = &[
    "shutdown",
    "abort",
    "stop",
    "start",
    "restart",
    "scale",
    "reload",
    "status",
    "describe",
    "loglevel",
    "set",
    "tap",
    "untap",
    "tap-output",
    "untap-output",
    "snapshot",
    "approve",
    "deny",
];

/// How a group's instance scopes are evaluated (DESIGN §5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceEval {
    /// No shell command is needed: evaluate inline.
    Inline,
    /// An instance-level shell variable is involved: evaluate in a task.
    Task,
}

/// A process group (spec §3.6).
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// Its id.
    pub id: GroupId,
    /// Name.
    pub name: String,
    /// Its stage; `None` for a tool group.
    pub stage: Option<StageId>,
    /// Tool group (I-5).
    pub tool: bool,
    /// Startup instance count (group level).
    pub instances: IntField,
    /// Working directory.
    pub working_dir: Text,
    /// Executable.
    pub exec: Text,
    /// Arguments.
    pub args: Option<Text>,
    /// Words before the executable.
    pub prefix: Option<Text>,
    /// Run through the shell (P-1a).
    pub shell: bool,
    /// Environment variables.
    pub env: IndexMap<String, Text>,
    /// Inherited environment.
    pub inherit_env: InheritEnv,
    /// Silences the secret-on-command-line warning (P-11f).
    pub allow_secret_args: bool,
    /// Niceness.
    pub nice: Option<IntField>,
    /// Resource limits.
    pub limits: Limits,
    /// stdin.
    pub stdin: StdinMode,
    /// Own process group, signalled as a whole (P-14).
    pub signal_group: bool,
    /// Signal sent to the process when pinout dies (P-15).
    pub death_signal: Option<Signal>,
    /// Restart policy.
    pub restart: RestartPolicy,
    /// Criticality.
    pub critical: Critical,
    /// Upper limit for `scale` and `start` (group level).
    pub max_instances: Option<IntField>,
    /// Longest run time of one launch (BB-4).
    pub max_runtime: Option<DurField>,
    /// Maps opened read-only (BB-11).
    pub read_only: Vec<ObjectId>,
    /// Stop sequence.
    pub stop: Vec<Step>,
    /// Time a process must stay alive to count as ready (P-6c).
    pub settle: DurField,
    /// Level of stdout lines.
    pub stdout_level: LogLevel,
    /// Level of stderr lines.
    pub stderr_level: LogLevel,
    /// Output routing.
    pub output: Output,
    /// Objects read (I-2).
    pub reads: Vec<ObjectId>,
    /// Objects written (I-2).
    pub writes: Vec<ObjectId>,
    /// Own control queue.
    pub control: Option<GroupControl>,
    /// Managed process (MP-1).
    pub managed: bool,
    /// Managed settings.
    pub settings: IndexMap<String, Text>,
    /// Group variables.
    pub vars: IndexMap<String, VarDef>,
    /// Pre-check.
    pub pre_check: Option<Check>,
    /// Ready check.
    pub ready: Option<Ready>,
    /// On-ready actions.
    pub on_ready: Vec<Action>,
    /// On-stop actions.
    pub on_stop: Vec<Action>,
    /// Restart sequence.
    pub restart_seq: Option<RestartSeq>,
    /// Supervision policy.
    pub supervise: Supervise,
    /// Liveness.
    pub liveness: Option<Liveness>,
    /// How instance scopes are evaluated.
    pub instance_eval: InstanceEval,
    /// Where it was written.
    pub at: Origin,
}

/// A hook (H-4).
#[derive(Debug, Clone, PartialEq)]
pub struct Hook {
    /// Shell command.
    pub command: Text,
    /// A failure aborts startup (H-4a).
    pub required: bool,
    /// Time allowed (H-4b).
    pub timeout: DurField,
}

/// `[app.hooks]`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Hooks {
    /// Before objects are created.
    pub at_start: Vec<Hook>,
    /// When the application becomes Running.
    pub at_ready: Vec<Hook>,
    /// Before objects are destroyed.
    pub at_exit: Vec<Hook>,
}

/// The events of spec §12.7.
pub const EVENTS: &[&str] = &[
    "started",
    "ready",
    "exited",
    "backoff",
    "failed",
    "stopped",
    "stage-started",
    "stage-stopped",
    "app-state",
    "degraded",
    "recovered",
];

/// The `${event.*}` names an event hook's command may use.
pub const EVENT_VARS: &[&str] = &[
    "name",
    "stage",
    "group",
    "index",
    "pid",
    "detail",
    "coalesced",
];

/// An event hook (O-7b).
#[derive(Debug, Clone, PartialEq)]
pub struct EventHook {
    /// Events that trigger it.
    pub events: Vec<String>,
    /// Shell command; may use `${event.*}`.
    pub command: Text,
    /// Time allowed.
    pub timeout: DurField,
}

/// Log destination (O-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogOutput {
    /// stderr.
    Console,
    /// A rotating file.
    File,
    /// syslog.
    Syslog,
    /// journald.
    Journald,
    /// Nowhere.
    Null,
}

/// Log line format (O-1e).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    /// Text.
    Text,
    /// JSON lines.
    Json,
}

/// `[app.logging]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Logging {
    /// Level.
    pub level: LogLevel,
    /// Destination.
    pub output: LogOutput,
    /// File path, for file output.
    pub path: Option<Text>,
    /// Rotation size.
    pub max_size: SizeField,
    /// Rotated files kept.
    pub keep: IntField,
    /// syslog facility.
    pub facility: String,
    /// syslog ident; defaults to the application id.
    pub ident: Option<Text>,
    /// Line format.
    pub format: LogFormat,
}

/// `[app.health]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Health {
    /// Address of `/health`.
    pub address: Text,
    /// Port; 0 = off.
    pub port: IntField,
    /// Address of `/status` and `/describe`.
    pub detail_address: Text,
    /// HTTP status when degraded.
    pub degraded_status: IntField,
}

/// `[app.control]`.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlCfg {
    /// Control queue depth.
    pub depth: IntField,
    /// Instances started or stopped at once.
    pub parallel: IntField,
    /// Ceiling for one stage's shutdown.
    pub stage_stop_timeout: DurField,
    /// Object metric sampling interval.
    pub sample_interval: DurField,
}

/// `[app.lock]` (H-1, P3).
#[derive(Debug, Clone, PartialEq)]
pub struct Lock {
    /// Lock directory.
    pub dir: Text,
    /// Lock name; defaults to the application id.
    pub name: Option<Text>,
}

/// `[app].finish` (BB-5).
#[derive(Debug, Clone, PartialEq)]
pub struct Finish {
    /// Groups that must all have exited.
    pub groups: Vec<GroupId>,
}

/// A scheduled job (H-5).
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    /// Name.
    pub name: String,
    /// Fixed interval.
    pub interval: Option<DurField>,
    /// Calendar schedule (H-5c, P3).
    pub schedule: Option<Text>,
    /// Working directory.
    pub working_dir: Text,
    /// Shell command.
    pub command: Text,
    /// Time allowed.
    pub timeout: DurField,
    /// Where it was written.
    pub at: Origin,
}

/// A change watch (H-6).
#[derive(Debug, Clone, PartialEq)]
pub struct Watch {
    /// Name.
    pub name: String,
    /// Path watched.
    pub path: Text,
    /// Control command injected on a change.
    pub action: Text,
    /// Quiet time before acting.
    pub settle: DurField,
    /// Polling interval.
    pub poll: DurField,
    /// Where it was written.
    pub at: Origin,
}

/// A queue fan-out (BB-7).
#[derive(Debug, Clone, PartialEq)]
pub struct Fanout {
    /// Name.
    pub name: String,
    /// Source queue.
    pub from: ObjectId,
    /// Output queues.
    pub to: Vec<ObjectId>,
    /// Outputs that apply back-pressure.
    pub blocking: Vec<ObjectId>,
    /// Where it was written.
    pub at: Origin,
}

/// The validated application.
#[derive(Debug, Clone, PartialEq)]
pub struct App {
    /// `format` (X-3).
    pub format: u32,
    /// Application id template (CFG-4a).
    pub id: Text,
    /// Title.
    pub title: Option<Text>,
    /// Description.
    pub description: Option<Text>,
    /// Shell for every shell command.
    pub shell: Text,
    /// Notification queue (O-7).
    pub notify: Option<ObjectId>,
    /// Pid file (H-7b).
    pub pid_file: Option<Text>,
    /// Free-space warning threshold for `/dev/shm`.
    pub shm_warn_free: SizeField,
    /// Finish condition.
    pub finish: Option<Finish>,
    /// `[app.control]`.
    pub control: ControlCfg,
    /// `[app.logging]`.
    pub logging: Logging,
    /// `[app.health]`.
    pub health: Health,
    /// `[app.limits]`.
    pub limits: Limits,
    /// `[app.env]`.
    pub env: IndexMap<String, Text>,
    /// `[app.hooks]`.
    pub hooks: Hooks,
    /// `[app.supervise]`.
    pub supervise: Supervise,
    /// `[app.lock]`.
    pub lock: Option<Lock>,
    /// `[[app.on_event]]`.
    pub on_event: Vec<EventHook>,
    /// The merged global scope (spec §4.2), object names included.
    pub globals: IndexMap<String, VarDef>,
    /// Shared objects, in config order (the creation order, SO-3).
    pub objects: Vec<Object>,
    /// Stages, in start order.
    pub stages: Vec<Stage>,
    /// Groups, tool groups included.
    pub groups: Vec<Group>,
    /// Jobs.
    pub jobs: Vec<Job>,
    /// Watches.
    pub watches: Vec<Watch>,
    /// Fan-outs.
    pub fanouts: Vec<Fanout>,
    /// Evaluation level of every definition (spec §4.3).
    pub levels: HashMap<(DefSite, String), Level>,
}

impl App {
    /// The group with this id.
    #[must_use]
    pub fn group(&self, id: GroupId) -> Option<&Group> {
        self.groups.get(usize::try_from(id.0).ok()?)
    }

    /// The stage with this id.
    #[must_use]
    pub fn stage(&self, id: StageId) -> Option<&Stage> {
        self.stages.get(usize::try_from(id.0).ok()?)
    }

    /// The object with this id.
    #[must_use]
    pub fn object(&self, id: ObjectId) -> Option<&Object> {
        self.objects.get(usize::try_from(id.0).ok()?)
    }

    /// The group with this name.
    #[must_use]
    pub fn group_by_name(&self, name: &str) -> Option<&Group> {
        self.groups.iter().find(|g| g.name == name)
    }

    /// The object with this logical name.
    #[must_use]
    pub fn object_by_name(&self, name: &str) -> Option<&Object> {
        self.objects.iter().find(|o| o.name == name)
    }

    /// The definitions made at a site.
    #[must_use]
    pub fn defs(&self, site: DefSite) -> Option<&IndexMap<String, VarDef>> {
        match site {
            DefSite::Global => Some(&self.globals),
            DefSite::Stage(s) => self.stage(s).map(|s| &s.vars),
            DefSite::Group(g) => self.group(g).map(|g| &g.vars),
        }
    }

    /// The evaluation level of a definition.
    #[must_use]
    pub fn level(&self, site: DefSite, name: &str) -> Option<Level> {
        self.levels.get(&(site, name.to_owned())).copied()
    }

    /// True if any group has its own control queue (I-6).
    #[must_use]
    pub fn has_group_control(&self) -> bool {
        self.groups.iter().any(|g| g.control.is_some())
    }
}
