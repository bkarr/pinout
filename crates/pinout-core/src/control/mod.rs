//! Control (spec §8): the command line grammar, instance selectors and
//! the per-slot scheduler.

pub mod held;
pub mod parse;
pub mod sched;
pub mod select;

use crate::model::LogLevel;

/// Which instances a command acts on (spec §8.4).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Selector {
    /// `*`: every group except tool groups.
    All,
    /// A group, or some of its slots.
    Group {
        /// Group name.
        name: String,
        /// Which slots; `None` means all.
        qualifier: Option<Qualifier>,
    },
}

impl Selector {
    /// A whole group.
    #[must_use]
    pub fn group(name: &str) -> Self {
        Self::Group {
            name: name.to_owned(),
            qualifier: None,
        }
    }
}

/// As people read it: an instance is `group#index`, as in the log.
impl std::fmt::Display for Selector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::All => f.write_str("*"),
            Self::Group { name, qualifier } => match qualifier {
                None => f.write_str(name),
                Some(Qualifier::Pid(pid)) => write!(f, "{name} {pid}"),
                Some(Qualifier::Index(i)) => write!(f, "{name}#{i}"),
                Some(Qualifier::Var { name: var, value }) => write!(f, "{name} {var}={value}"),
            },
        }
    }
}

/// The part of a selector that picks slots within a group.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Qualifier {
    /// The slot whose current process has this pid.
    Pid(u32),
    /// `group#index`, or `group #index`.
    Index(u32),
    /// `name=value`: slots whose pinned value of `name` renders as `value`.
    Var {
        /// Variable name.
        name: String,
        /// Its rendering.
        value: String,
    },
}

/// A control command (spec §8.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `shutdown`
    Shutdown,
    /// `abort [reason…]`
    Abort(Option<String>),
    /// `stop <selector>`
    Stop(Selector),
    /// `start <selector>`
    Start(Selector),
    /// `start <group> <count> [name=value…]`
    StartNew {
        /// Group name.
        group: String,
        /// Number of new slots.
        count: u32,
        /// Overrides for the new slots (P-16).
        overrides: Vec<(String, String)>,
    },
    /// `restart <selector>`
    Restart(Selector),
    /// `scale <group> <n>`
    Scale {
        /// Group name.
        group: String,
        /// The new instance count.
        n: u32,
    },
    /// `reload [<group>]`
    Reload(Option<String>),
    /// `reload overlay=<path>` (the path) and `reload no-overlay`
    /// (`None`): spec §9 step 6, C-7f.
    ReloadOverlay(Option<String>),
    /// `status`
    Status,
    /// `describe [history]`
    Describe {
        /// Include metric history.
        history: bool,
    },
    /// `loglevel <level> [<group>]`
    LogLevel {
        /// The level.
        level: LogLevel,
        /// Only this group's output.
        group: Option<String>,
    },
    /// `set <selector> name=value…`. The selector may be `*`, a group, or
    /// a group with an index or a pid; a `name=value` qualifier would be
    /// indistinguishable from the first setting.
    Set {
        /// Which instances.
        selector: Selector,
        /// The settings.
        pairs: Vec<(String, String)>,
    },
    /// `tap <object> [unordered]`
    Tap {
        /// Logical object name.
        object: String,
        /// Do not preserve per-writer order.
        unordered: bool,
    },
    /// `untap <object> [unordered]`
    Untap {
        /// Logical object name.
        object: String,
        /// Do not preserve per-writer order.
        unordered: bool,
    },
    /// `tap-output <selector>`
    TapOutput(Selector),
    /// `untap-output <tap id>`
    UntapOutput(u64),
    /// `snapshot <object> [path]`
    Snapshot {
        /// Logical object name.
        object: String,
        /// Where to write it.
        path: Option<String>,
    },
    /// `approve <id>`
    Approve(u64),
    /// `deny <id>`
    Deny(u64),
}

impl Command {
    /// The command word.
    #[must_use]
    pub const fn verb(&self) -> &'static str {
        match self {
            Self::Shutdown => "shutdown",
            Self::Abort(_) => "abort",
            Self::Stop(_) => "stop",
            Self::Start(_) | Self::StartNew { .. } => "start",
            Self::Restart(_) => "restart",
            Self::Scale { .. } => "scale",
            Self::Reload(_) | Self::ReloadOverlay(_) => "reload",
            Self::Status => "status",
            Self::Describe { .. } => "describe",
            Self::LogLevel { .. } => "loglevel",
            Self::Set { .. } => "set",
            Self::Tap { .. } => "tap",
            Self::Untap { .. } => "untap",
            Self::TapOutput(_) => "tap-output",
            Self::UntapOutput(_) => "untap-output",
            Self::Snapshot { .. } => "snapshot",
            Self::Approve(_) => "approve",
            Self::Deny(_) => "deny",
        }
    }
}

/// Where a command came from (C-1c).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Source {
    /// The CLI, with its pid (`@from=cli:<pid>`).
    Cli(u32),
    /// A group's own control queue (I-6).
    Group(String),
    /// The main control queue, sender unknown.
    Queue,
    /// Another `@from` value, as given.
    Other(String),
    /// A watch (H-6), by name.
    Watch(String),
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cli(pid) => write!(f, "cli:{pid}"),
            Self::Group(g) => write!(f, "group:{g}"),
            Self::Queue => f.write_str("queue"),
            Self::Other(s) => f.write_str(s),
            Self::Watch(w) => write!(f, "watch:{w}"),
        }
    }
}

/// Why a control line was not accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Rejection(pub String);

/// One control queue item, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// `@id`: correlates replies.
    pub id: Option<u64>,
    /// `@reply`: the queue to reply on.
    pub reply: Option<String>,
    /// The sender.
    pub source: Source,
    /// The command, or why the line was rejected. A rejected line keeps
    /// its reply target, so the sender still gets an answer.
    pub command: Result<Command, Rejection>,
    /// The line as received (lossy, and cut short if very long), for the
    /// audit log.
    pub text: String,
}

impl Request {
    /// A request made inside pinout, e.g. by a test.
    #[must_use]
    pub fn new(command: Command, source: Source) -> Self {
        Self {
            id: None,
            reply: None,
            source,
            text: parse::render(&command),
            command: Ok(command),
        }
    }

    /// Where replies go, if any were asked for.
    #[must_use]
    pub fn reply_to(&self) -> Option<ReplyTo> {
        self.reply.as_ref().map(|q| ReplyTo {
            queue: q.clone(),
            id: self.id,
        })
    }
}

/// A reply target (spec §8.3).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReplyTo {
    /// Physical name of the reply queue.
    pub queue: String,
    /// The `@id` to echo.
    pub id: Option<u64>,
}

/// One reply item (spec §8.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The command was accepted and is being carried out.
    Accepted,
    /// The command is finished, or was rejected.
    Done {
        /// Whether it succeeded.
        ok: bool,
        /// What happened.
        message: String,
    },
    /// The command is finished and has a document to show: `status` and
    /// `describe` (spec §8.3).
    Document {
        /// What happened.
        message: String,
        /// The JSON document, put in the reply's `data`.
        data: serde_json::Value,
    },
}

impl Reply {
    /// True for the last reply of a command: the requester may destroy
    /// the reply queue after it.
    #[must_use]
    pub const fn is_final(&self) -> bool {
        !matches!(self, Self::Accepted)
    }

    /// The JSON item written to the reply queue.
    #[must_use]
    pub fn to_json(&self, to: &ReplyTo) -> String {
        let mut obj = serde_json::Map::new();
        obj.insert("v".to_owned(), 1.into());
        if let Some(id) = to.id {
            obj.insert("id".to_owned(), id.into());
        }
        match self {
            Self::Accepted => {
                obj.insert("phase".to_owned(), "accepted".into());
            }
            Self::Done { ok, message } => {
                obj.insert("phase".to_owned(), "done".into());
                obj.insert("ok".to_owned(), (*ok).into());
                obj.insert("message".to_owned(), message.as_str().into());
            }
            Self::Document { message, data } => {
                obj.insert("phase".to_owned(), "done".into());
                obj.insert("ok".to_owned(), true.into());
                obj.insert("message".to_owned(), message.as_str().into());
                obj.insert("data".to_owned(), data.clone());
            }
        }
        serde_json::Value::Object(obj).to_string()
    }
}
