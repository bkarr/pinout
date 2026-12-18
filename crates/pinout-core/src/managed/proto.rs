//! The managed channel's line grammar (spec §10.1, §10.2).
//!
//! A line is UTF-8 text without its final newline. Fields are separated
//! by single spaces. Where a message's last field is free text (`<text>`,
//! `<value>`, `<reason>`), it runs to the end of the line, spaces
//! included. Both directions can be parsed and rendered: pinout parses
//! [`In`] and renders [`Out`]; a managed process (and the test
//! environment) does the reverse.
//!
//! Parsing never fails: a line that is not a known message comes back as
//! [`In::Unknown`] or [`In::Malformed`] (likewise for [`Out`]), so a
//! newer process can run on an older pinout (MP-2).

use std::fmt::Write as _;

/// Longest line, in bytes, without the newline (spec §10.1: 16 KiB).
pub const MAX_LINE: usize = 16 * 1024;

/// The protocol version this pinout speaks. Version 1 is the only one
/// defined.
pub const VERSION: u32 = 1;

/// The version to use with a process that offers `theirs` (the highest
/// it speaks): the lower of the two, or `None` if there is none in
/// common (MP-2).
#[must_use]
pub fn negotiate(theirs: u32) -> Option<u32> {
    (theirs >= 1).then_some(theirs.min(VERSION))
}

/// What a managed process can do, as declared in `hello`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Caps {
    /// Sends `ready` (MP-5).
    pub ready: bool,
    /// Obeys `hold` and `release` (§10.7).
    pub hold: bool,
    /// Answers `ping` (MP-8).
    pub ping: bool,
    /// Obeys `stop` (MP-7).
    pub stop: bool,
}

impl Caps {
    /// Every capability.
    pub const ALL: Self = Self {
        ready: true,
        hold: true,
        ping: true,
        stop: true,
    };

    fn set(&mut self, word: &str) {
        match word {
            "ready" => self.ready = true,
            "hold" => self.hold = true,
            "ping" => self.ping = true,
            "stop" => self.stop = true,
            // A capability of a later version: ignored.
            _ => {}
        }
    }

    fn words(self) -> impl Iterator<Item = &'static str> {
        [
            (self.ready, "ready"),
            (self.hold, "hold"),
            (self.ping, "ping"),
            (self.stop, "stop"),
        ]
        .into_iter()
        .filter_map(|(on, w)| on.then_some(w))
    }
}

/// A message from a managed process to pinout.
#[derive(Debug, Clone, PartialEq)]
pub enum In {
    /// `hello <version> [cap…]`: the first message.
    Hello {
        /// The highest version the process speaks.
        version: u32,
        /// Its capabilities.
        caps: Caps,
    },
    /// `ready`: self-reported readiness (MP-5).
    Ready,
    /// `ack <id>`: a `set`, `hold` or `release` was applied.
    Ack(u64),
    /// `nack <id> <reason>`: it was refused.
    Nack {
        /// The message refused.
        id: u64,
        /// Why.
        reason: String,
    },
    /// `pong <id>`: the answer to `ping`.
    Pong(u64),
    /// `status <text>`: the latest status line (MP-6).
    Status(String),
    /// `metric <name>=<number> …`: the latest metric values (MP-6).
    Metric(Vec<(String, f64)>),
    /// A verb this version does not know. Ignored, never fatal.
    Unknown(String),
    /// A known verb with arguments that do not parse. Ignored likewise.
    Malformed {
        /// The verb, or empty for a line that is too long.
        verb: String,
        /// What is wrong.
        why: String,
    },
}

/// A message from pinout to a managed process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// `welcome <version>`: the version chosen.
    Welcome(u32),
    /// `reject <reason>`: the instance is refused (MP-2).
    Reject(String),
    /// `setting <name> <value>`: one of the full settings (MP-3).
    Setting {
        /// Setting name.
        name: String,
        /// Its value.
        value: String,
    },
    /// `settings-end`: the full settings have been sent.
    SettingsEnd,
    /// `set <id> <name> <value>`: change one setting (MP-4).
    Set {
        /// Echoed in `ack` or `nack`.
        id: u64,
        /// Setting name.
        name: String,
        /// The new value.
        value: String,
    },
    /// `hold <id>`: stop writing to outputs (§10.7).
    Hold(u64),
    /// `release <id>`: resume.
    Release(u64),
    /// `ping <id>` (MP-8).
    Ping(u64),
    /// `stop`: please exit (MP-7).
    Stop,
    /// A verb this version does not know.
    Unknown(String),
    /// A known verb with arguments that do not parse.
    Malformed {
        /// The verb.
        verb: String,
        /// What is wrong.
        why: String,
    },
}

/// True if `name` can be a setting, metric or other single field: not
/// empty, and free of whitespace, control characters and `=`.
#[must_use]
pub fn is_field(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '=')
}

/// True if `text` can be the free text at the end of a line: no line
/// breaks (spec §10.1).
#[must_use]
pub fn is_text(text: &str) -> bool {
    !text.contains(['\n', '\r'])
}

fn id(token: &str) -> Option<u64> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    token.parse().ok()
}

fn version(token: &str) -> Option<u32> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    token.parse().ok()
}

/// Splits off the first field.
fn field(rest: &str) -> (&str, &str) {
    rest.split_once(' ').unwrap_or((rest, ""))
}

fn too_long<T>(make: impl Fn(String, String) -> T) -> T {
    make(
        String::new(),
        format!("the line is longer than {MAX_LINE} bytes"),
    )
}

impl In {
    fn bad(verb: &str, why: &str) -> Self {
        Self::Malformed {
            verb: verb.to_owned(),
            why: why.to_owned(),
        }
    }

    /// Parses one line, given without its newline.
    #[must_use]
    pub fn parse(line: &str) -> Self {
        if line.len() > MAX_LINE {
            return too_long(|verb, why| Self::Malformed { verb, why });
        }
        let (verb, rest) = field(line);
        let only_id = |make: fn(u64) -> Self| match id(rest) {
            Some(n) => make(n),
            None => Self::bad(verb, "expected one message id"),
        };
        match verb {
            "hello" => {
                let (v, caps_text) = field(rest);
                let Some(version) = version(v) else {
                    return Self::bad(verb, "expected a version number");
                };
                let mut caps = Caps::default();
                if !caps_text.is_empty() {
                    for word in caps_text.split(' ') {
                        caps.set(word);
                    }
                }
                Self::Hello { version, caps }
            }
            "ready" if rest.is_empty() && line == "ready" => Self::Ready,
            "ready" => Self::bad(verb, "takes no arguments"),
            "ack" => only_id(Self::Ack),
            "pong" => only_id(Self::Pong),
            "nack" => {
                let (n, reason) = field(rest);
                match id(n) {
                    Some(id) => Self::Nack {
                        id,
                        reason: reason.to_owned(),
                    },
                    None => Self::bad(verb, "expected a message id"),
                }
            }
            "status" => Self::Status(rest.to_owned()),
            "metric" => {
                let mut pairs = Vec::new();
                if rest.is_empty() {
                    return Self::bad(verb, "expected name=number");
                }
                for pair in rest.split(' ') {
                    let Some((name, value)) = pair.split_once('=') else {
                        return Self::bad(verb, "expected name=number");
                    };
                    let number = value.parse::<f64>().ok().filter(|n| n.is_finite());
                    let (true, Some(number)) = (is_field(name), number) else {
                        return Self::bad(verb, "expected name=number");
                    };
                    pairs.push((name.to_owned(), number));
                }
                Self::Metric(pairs)
            }
            other => Self::Unknown(other.to_owned()),
        }
    }

    /// The line for this message, without a newline. `Unknown` and
    /// `Malformed` render as their verb alone.
    #[must_use]
    pub fn render(&self) -> String {
        match self {
            Self::Hello { version, caps } => {
                let mut out = format!("hello {version}");
                for w in caps.words() {
                    out.push(' ');
                    out.push_str(w);
                }
                out
            }
            Self::Ready => "ready".to_owned(),
            Self::Ack(id) => format!("ack {id}"),
            Self::Nack { id, reason } if reason.is_empty() => format!("nack {id}"),
            Self::Nack { id, reason } => format!("nack {id} {reason}"),
            Self::Pong(id) => format!("pong {id}"),
            Self::Status(text) if text.is_empty() => "status".to_owned(),
            Self::Status(text) => format!("status {text}"),
            Self::Metric(pairs) => {
                let mut out = "metric".to_owned();
                for (name, value) in pairs {
                    let _ = write!(out, " {name}={value}");
                }
                out
            }
            Self::Unknown(verb) | Self::Malformed { verb, .. } => verb.clone(),
        }
    }
}

impl Out {
    fn bad(verb: &str, why: &str) -> Self {
        Self::Malformed {
            verb: verb.to_owned(),
            why: why.to_owned(),
        }
    }

    /// Parses one line, given without its newline.
    #[must_use]
    pub fn parse(line: &str) -> Self {
        if line.len() > MAX_LINE {
            return too_long(|verb, why| Self::Malformed { verb, why });
        }
        let (verb, rest) = field(line);
        let only_id = |make: fn(u64) -> Self| match id(rest) {
            Some(n) => make(n),
            None => Self::bad(verb, "expected one message id"),
        };
        match verb {
            "welcome" => match version(rest) {
                Some(v) => Self::Welcome(v),
                None => Self::bad(verb, "expected a version number"),
            },
            "reject" => Self::Reject(rest.to_owned()),
            "setting" => {
                let (name, value) = field(rest);
                if is_field(name) {
                    Self::Setting {
                        name: name.to_owned(),
                        value: value.to_owned(),
                    }
                } else {
                    Self::bad(verb, "expected a setting name")
                }
            }
            "settings-end" if line == "settings-end" => Self::SettingsEnd,
            "stop" if line == "stop" => Self::Stop,
            "settings-end" | "stop" => Self::bad(verb, "takes no arguments"),
            "set" => {
                let (n, rest) = field(rest);
                let (name, value) = field(rest);
                match id(n) {
                    Some(id) if is_field(name) => Self::Set {
                        id,
                        name: name.to_owned(),
                        value: value.to_owned(),
                    },
                    _ => Self::bad(verb, "expected a message id and a setting name"),
                }
            }
            "hold" => only_id(Self::Hold),
            "release" => only_id(Self::Release),
            "ping" => only_id(Self::Ping),
            other => Self::Unknown(other.to_owned()),
        }
    }

    /// The line for this message, without a newline.
    #[must_use]
    pub fn render(&self) -> String {
        match self {
            Self::Welcome(v) => format!("welcome {v}"),
            Self::Reject(reason) if reason.is_empty() => "reject".to_owned(),
            Self::Reject(reason) => format!("reject {reason}"),
            Self::Setting { name, value } if value.is_empty() => format!("setting {name}"),
            Self::Setting { name, value } => format!("setting {name} {value}"),
            Self::SettingsEnd => "settings-end".to_owned(),
            Self::Set { id, name, value } if value.is_empty() => format!("set {id} {name}"),
            Self::Set { id, name, value } => format!("set {id} {name} {value}"),
            Self::Hold(id) => format!("hold {id}"),
            Self::Release(id) => format!("release {id}"),
            Self::Ping(id) => format!("ping {id}"),
            Self::Stop => "stop".to_owned(),
            Self::Unknown(verb) | Self::Malformed { verb, .. } => verb.clone(),
        }
    }

    /// The line for this message if it can be sent: its fields are
    /// well-formed and it fits [`MAX_LINE`]. Otherwise, what is wrong.
    pub fn line(&self) -> Result<String, String> {
        let (name, text) = match self {
            Self::Setting { name, value } | Self::Set { name, value, .. } => {
                (Some(name.as_str()), Some(value.as_str()))
            }
            Self::Reject(reason) => (None, Some(reason.as_str())),
            Self::Unknown(_) | Self::Malformed { .. } => {
                return Err("not a message".to_owned());
            }
            _ => (None, None),
        };
        if let Some(n) = name.filter(|n| !is_field(n)) {
            return Err(format!(
                "the name {n:?} is empty or has whitespace, control characters or `=`"
            ));
        }
        if text.is_some_and(|t| !is_text(t)) {
            return Err("the value contains a line break".to_owned());
        }
        let line = self.render();
        if line.len() > MAX_LINE {
            return Err(format!("the line would be longer than {MAX_LINE} bytes"));
        }
        Ok(line)
    }
}
