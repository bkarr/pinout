//! pinout's own log (spec §12.1, O-1).
//!
//! A small purpose-built logger rather than `tracing`: pinout needs five
//! fixed levels, four instance fields, one output and a level that can be
//! changed while running, and nothing else. A [`Logger`] is a cheap handle
//! that is passed to whatever needs to log; there is no global state, so
//! tests can each capture their own records.
//!
//! Writing a record takes a lock and writes to the output directly. That
//! is right for pinout's own, sparse, records. Child output, which can
//! flood, never calls this from the task that reads the pipe: it goes
//! through the bounded hand-off of [`super::output`] (O-2c).

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::io::{self, Write as _};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use pinout_core::model::{LogFormat, LogLevel, LogOutput};
use pinout_core::plan::AppPlan;
use pinout_core::vars::secret::SecretSet;

use super::rotate::RotatingFile;
use super::time::{Utc, unix_millis};
use crate::os::sys;

/// Where syslog listens.
pub const SYSLOG_SOCKET: &str = "/dev/log";
/// Where journald listens.
pub const JOURNALD_SOCKET: &str = "/run/systemd/journal/socket";

/// The fields that identify a process instance on a record (O-1c).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Labels {
    /// Stage name; `None` for a tool group.
    pub stage: Option<String>,
    /// Group name.
    pub group: String,
    /// Slot index.
    pub index: u32,
    /// The process's pid, once it has one.
    pub pid: Option<u32>,
}

impl Labels {
    /// Labels for a slot that has no process yet.
    #[must_use]
    pub fn new(stage: Option<&str>, group: &str, index: u32) -> Self {
        Self {
            stage: stage.map(str::to_owned),
            group: group.to_owned(),
            index,
            pid: None,
        }
    }

    /// The same labels with a pid.
    #[must_use]
    pub fn with_pid(mut self, pid: u32) -> Self {
        self.pid = Some(pid);
        self
    }
}

/// `workers/server#3[48211]`.
impl fmt::Display for Labels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(stage) = &self.stage {
            write!(f, "{stage}/")?;
        }
        write!(f, "{}#{}", self.group, self.index)?;
        if let Some(pid) = self.pid {
            write!(f, "[{pid}]")?;
        }
        Ok(())
    }
}

/// Where records go.
#[derive(Debug, Clone)]
pub enum Target {
    /// stderr.
    Console,
    /// A file with size rotation (O-1a).
    File {
        /// The file.
        path: PathBuf,
        /// Rotation size in bytes; 0 = never.
        max_size: u64,
        /// Old files kept.
        keep: u32,
    },
    /// The local syslog daemon (O-1b).
    Syslog {
        /// Facility name: `local0` to `local7`, `daemon`, `user`, ...
        facility: String,
        /// The tag on each message.
        ident: String,
        /// The daemon's datagram socket, normally [`SYSLOG_SOCKET`].
        socket: PathBuf,
    },
    /// journald, with the instance fields as journal fields (O-1d).
    Journald {
        /// `SYSLOG_IDENTIFIER`.
        ident: String,
        /// journald's datagram socket, normally [`JOURNALD_SOCKET`].
        socket: PathBuf,
    },
    /// Nowhere.
    Null,
    /// A buffer in memory, for tests and for `check`.
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    Memory(MemoryLog),
}

/// A logger's settings.
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// Records below this level are dropped.
    pub level: LogLevel,
    /// The output.
    pub target: Target,
    /// Text or JSON lines (O-1e). Journald ignores it.
    pub format: LogFormat,
}

/// The socket of a logging daemon. Debug builds let a test stand in for
/// the daemon by naming another socket in the environment; a release
/// binary has no such switch.
fn socket_path(var: &str, default: &str) -> PathBuf {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os(var) {
        return PathBuf::from(path);
    }
    #[cfg(not(debug_assertions))]
    let _ = var;
    PathBuf::from(default)
}

impl LogConfig {
    /// The settings of `[app.logging]`.
    ///
    /// # Errors
    ///
    /// `output = "file"` without a `path`.
    pub fn from_plan(app: &AppPlan) -> Result<Self, LogError> {
        let target = match app.log_output {
            LogOutput::Console => Target::Console,
            LogOutput::Null => Target::Null,
            LogOutput::File => Target::File {
                path: app
                    .log_path
                    .as_ref()
                    .map(|p| PathBuf::from(&p.text))
                    .ok_or(LogError::NoPath)?,
                max_size: app.log_max_size,
                keep: app.log_keep,
            },
            LogOutput::Syslog => Target::Syslog {
                facility: app.log_facility.clone(),
                ident: app.log_ident.text.clone(),
                socket: socket_path("PINOUT_FAULT_SYSLOG_SOCKET", SYSLOG_SOCKET),
            },
            LogOutput::Journald => Target::Journald {
                ident: app.log_ident.text.clone(),
                socket: socket_path("PINOUT_FAULT_JOURNALD_SOCKET", JOURNALD_SOCKET),
            },
        };
        Ok(Self {
            level: app.log_level,
            target,
            format: app.log_format,
        })
    }
}

/// Why a logger could not be set up.
#[derive(Debug, thiserror::Error)]
pub enum LogError {
    /// File output without a path.
    #[error("log output is `file` but no path is set")]
    NoPath,
    /// An unknown syslog facility.
    #[error("unknown syslog facility `{0}`")]
    Facility(String),
    /// The output could not be opened.
    #[error("cannot open log output {what}: {source}")]
    Open {
        /// The file or socket.
        what: String,
        /// The error.
        source: io::Error,
    },
}

/// Records captured in memory.
#[derive(Debug, Clone, Default)]
pub struct MemoryLog(Arc<Mutex<Vec<String>>>);

impl MemoryLog {
    /// Every record so far, formatted, without the trailing newline.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn lines(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// True if any record contains `needle`.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn contains(&self, needle: &str) -> bool {
        self.lines().iter().any(|l| l.contains(needle))
    }

    fn push(&self, line: String) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line);
    }
}

const fn level_code(level: LogLevel) -> u8 {
    match level {
        LogLevel::Debug => 0,
        LogLevel::Info => 1,
        LogLevel::Warning => 2,
        LogLevel::Error => 3,
        LogLevel::Critical => 4,
    }
}

const fn level_from_code(code: u8) -> LogLevel {
    match code {
        0 => LogLevel::Debug,
        1 => LogLevel::Info,
        2 => LogLevel::Warning,
        3 => LogLevel::Error,
        _ => LogLevel::Critical,
    }
}

/// The level's name in configuration and in JSON records.
#[must_use]
pub const fn level_name(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Debug => "debug",
        LogLevel::Info => "info",
        LogLevel::Warning => "warning",
        LogLevel::Error => "error",
        LogLevel::Critical => "critical",
    }
}

/// The level's tag in text records, at most five characters.
#[must_use]
pub const fn level_tag(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Debug => "DEBUG",
        LogLevel::Info => "INFO",
        LogLevel::Warning => "WARN",
        LogLevel::Error => "ERROR",
        LogLevel::Critical => "CRIT",
    }
}

/// The syslog severity of a level (spec §12.1).
#[must_use]
pub const fn syslog_severity(level: LogLevel) -> u8 {
    match level {
        LogLevel::Critical => 2,
        LogLevel::Error => 3,
        LogLevel::Warning => 4,
        LogLevel::Info => 6,
        LogLevel::Debug => 7,
    }
}

/// The number of a syslog facility name (case-insensitive).
#[must_use]
pub fn syslog_facility(name: &str) -> Option<u8> {
    const NAMES: &[(&str, u8)] = &[
        ("kern", 0),
        ("user", 1),
        ("mail", 2),
        ("daemon", 3),
        ("auth", 4),
        ("syslog", 5),
        ("lpr", 6),
        ("news", 7),
        ("uucp", 8),
        ("cron", 9),
        ("authpriv", 10),
        ("ftp", 11),
        ("local0", 16),
        ("local1", 17),
        ("local2", 18),
        ("local3", 19),
        ("local4", 20),
        ("local5", 21),
        ("local6", 22),
        ("local7", 23),
    ];
    let lower = name.to_ascii_lowercase();
    NAMES.iter().find(|(n, _)| *n == lower).map(|(_, v)| *v)
}

/// One record, ready for an output.
struct Record<'a> {
    millis: u64,
    level: LogLevel,
    labels: Option<&'a Labels>,
    message: &'a str,
    fields: &'a [(&'a str, String)],
}

impl Record<'_> {
    /// `workers/server#3[48211] ready (port=29001)`.
    fn body(&self) -> String {
        let mut out = String::new();
        if let Some(l) = self.labels {
            let _ = write!(out, "{l} ");
        }
        out.push_str(self.message);
        if !self.fields.is_empty() {
            out.push_str(" (");
            for (i, (k, v)) in self.fields.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{k}={v}");
            }
            out.push(')');
        }
        out
    }

    /// `2026-12-12T10:00:00.123Z INFO  workers/server#3[48211] ready (port=29001)`.
    fn text(&self) -> String {
        format!(
            "{} {:<5} {}",
            Utc::from_unix_millis(self.millis).rfc3339(),
            level_tag(self.level),
            self.body()
        )
    }

    fn json(&self) -> String {
        use serde_json::{Map, Value};
        let mut m = Map::new();
        m.insert(
            "ts".into(),
            Utc::from_unix_millis(self.millis).rfc3339().into(),
        );
        m.insert("level".into(), level_name(self.level).into());
        if let Some(l) = self.labels {
            if let Some(stage) = &l.stage {
                m.insert("stage".into(), stage.as_str().into());
            }
            m.insert("group".into(), l.group.as_str().into());
            m.insert("index".into(), l.index.into());
            if let Some(pid) = l.pid {
                m.insert("pid".into(), pid.into());
            }
        }
        m.insert("msg".into(), self.message.into());
        if !self.fields.is_empty() {
            let fields: Map<String, Value> = self
                .fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), Value::from(v.as_str())))
                .collect();
            m.insert("fields".into(), Value::Object(fields));
        }
        Value::Object(m).to_string()
    }

    fn line(&self, format: LogFormat) -> String {
        match format {
            LogFormat::Text => self.text(),
            LogFormat::Json => self.json(),
        }
    }
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// A connected datagram socket that reconnects once when a send fails (the
/// daemon may have been restarted).
#[derive(Debug)]
struct Datagram {
    path: PathBuf,
    sock: UnixDatagram,
}

impl Datagram {
    fn connect(path: &Path) -> io::Result<Self> {
        let sock = UnixDatagram::unbound()?;
        sock.connect(path)?;
        Ok(Self {
            path: path.to_owned(),
            sock,
        })
    }

    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.sock.send(bytes).is_ok() {
            return Ok(());
        }
        *self = Self::connect(&self.path)?;
        self.sock.send(bytes).map(drop)
    }
}

#[derive(Debug)]
enum Sink {
    Console,
    File(RotatingFile),
    Syslog {
        sock: Datagram,
        facility: u8,
        ident: String,
    },
    Journald {
        sock: Datagram,
        ident: String,
    },
    Null,
    Memory(MemoryLog),
}

/// Appends one journald field. A value with a newline uses the binary
/// form: name, newline, 64-bit little-endian length, value, newline.
fn journal_field(out: &mut Vec<u8>, name: &str, value: &str) {
    out.extend_from_slice(name.as_bytes());
    if value.contains('\n') {
        out.push(b'\n');
        let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
        out.extend_from_slice(&len.to_le_bytes());
    } else {
        out.push(b'=');
    }
    out.extend_from_slice(value.as_bytes());
    out.push(b'\n');
}

impl Sink {
    fn open(target: &Target) -> Result<Self, LogError> {
        let open_err = |what: &Path| {
            let what = what.display().to_string();
            move |source| LogError::Open { what, source }
        };
        Ok(match target {
            Target::Console => Self::Console,
            Target::Null => Self::Null,
            Target::Memory(m) => Self::Memory(m.clone()),
            Target::File {
                path,
                max_size,
                keep,
            } => Self::File(RotatingFile::open(path, *max_size, *keep).map_err(open_err(path))?),
            Target::Syslog {
                facility,
                ident,
                socket,
            } => Self::Syslog {
                facility: syslog_facility(facility)
                    .ok_or_else(|| LogError::Facility(facility.clone()))?,
                ident: ident.clone(),
                sock: Datagram::connect(socket).map_err(open_err(socket))?,
            },
            Target::Journald { ident, socket } => Self::Journald {
                ident: ident.clone(),
                sock: Datagram::connect(socket).map_err(open_err(socket))?,
            },
        })
    }

    fn write(&mut self, r: &Record<'_>, format: LogFormat) -> io::Result<()> {
        match self {
            Self::Null => Ok(()),
            Self::Console => {
                let mut line = r.line(format);
                line.push('\n');
                io::stderr().lock().write_all(line.as_bytes())
            }
            Self::Memory(m) => {
                m.push(r.line(format));
                Ok(())
            }
            Self::File(f) => {
                let mut line = r.line(format);
                line.push('\n');
                f.write_record(line.as_bytes())
            }
            Self::Syslog {
                sock,
                facility,
                ident,
            } => {
                // <PRI>Mmm dd hh:mm:ss ident[pid]: message, the form the
                // local daemon expects on its socket. It stamps the level
                // and the time itself, so the message carries neither.
                let pri = u32::from(*facility)
                    .saturating_mul(8)
                    .saturating_add(u32::from(syslog_severity(r.level)));
                let mut msg = format!("<{pri}>");
                if let Some(t) = sys::local_time(r.millis / 1000) {
                    let month = usize::try_from(t.month)
                        .ok()
                        .and_then(|m| MONTHS.get(m))
                        .copied()
                        .unwrap_or("Jan");
                    let _ = write!(
                        msg,
                        "{month} {:>2} {:02}:{:02}:{:02} ",
                        t.day, t.hour, t.minute, t.second
                    );
                }
                let _ = write!(msg, "{ident}[{}]: ", std::process::id());
                match format {
                    LogFormat::Text => msg.push_str(&r.body()),
                    LogFormat::Json => msg.push_str(&r.json()),
                }
                sock.send(msg.as_bytes())
            }
            Self::Journald { sock, ident } => {
                let mut out = Vec::new();
                journal_field(&mut out, "MESSAGE", &r.body());
                journal_field(&mut out, "PRIORITY", &syslog_severity(r.level).to_string());
                journal_field(&mut out, "SYSLOG_IDENTIFIER", ident);
                if let Some(l) = r.labels {
                    if let Some(stage) = &l.stage {
                        journal_field(&mut out, "PINOUT_STAGE", stage);
                    }
                    journal_field(&mut out, "PINOUT_GROUP", &l.group);
                    journal_field(&mut out, "PINOUT_INDEX", &l.index.to_string());
                    if let Some(pid) = l.pid {
                        journal_field(&mut out, "PINOUT_PID", &pid.to_string());
                    }
                }
                sock.send(&out)
            }
        }
    }
}

#[derive(Debug)]
struct Inner {
    level: AtomicU8,
    /// Per-group levels (O-1f); they win over `level` for records that
    /// carry the group.
    group_levels: RwLock<BTreeMap<String, LogLevel>>,
    secrets: RwLock<SecretSet>,
    format: LogFormat,
    sink: Mutex<Sink>,
    /// Records that could not be written.
    lost: AtomicU64,
}

/// A handle on pinout's log. Clones share the output and the level.
#[derive(Debug, Clone)]
pub struct Logger(Arc<Inner>);

impl Logger {
    /// Opens the output and returns a logger for it.
    ///
    /// # Errors
    ///
    /// The file or socket cannot be opened, or the facility is unknown.
    pub fn new(config: &LogConfig) -> Result<Self, LogError> {
        Ok(Self(Arc::new(Inner {
            level: AtomicU8::new(level_code(config.level)),
            group_levels: RwLock::default(),
            secrets: RwLock::default(),
            format: config.format,
            sink: Mutex::new(Sink::open(&config.target)?),
            lost: AtomicU64::new(0),
        })))
    }

    #[allow(dead_code, reason = "used by tests and by later milestones")]
    fn with(target: Target, level: LogLevel, format: LogFormat) -> Self {
        // These targets open nothing, so this cannot fail; fall back to a
        // logger that discards if it somehow does.
        let sink = Sink::open(&target).unwrap_or(Sink::Null);
        Self(Arc::new(Inner {
            level: AtomicU8::new(level_code(level)),
            group_levels: RwLock::default(),
            secrets: RwLock::default(),
            format,
            sink: Mutex::new(sink),
            lost: AtomicU64::new(0),
        }))
    }

    /// A logger that writes text to stderr.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn console(level: LogLevel) -> Self {
        Self::with(Target::Console, level, LogFormat::Text)
    }

    /// A logger that discards everything.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn null() -> Self {
        Self::with(Target::Null, LogLevel::Critical, LogFormat::Text)
    }

    /// A logger that keeps its records in memory, and the buffer.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn memory(level: LogLevel, format: LogFormat) -> (Self, MemoryLog) {
        let mem = MemoryLog::default();
        (Self::with(Target::Memory(mem.clone()), level, format), mem)
    }

    /// The level for records without a group override.
    #[must_use]
    pub fn level(&self) -> LogLevel {
        level_from_code(self.0.level.load(Ordering::Relaxed))
    }

    /// Changes the level while running (O-1f): for everything, or for the
    /// records of one group.
    pub fn set_level(&self, level: LogLevel, group: Option<&str>) {
        match group {
            None => self.0.level.store(level_code(level), Ordering::Relaxed),
            Some(g) => {
                self.0
                    .group_levels
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(g.to_owned(), level);
            }
        }
    }

    /// Removes a group's own level, so the general one applies again.
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn clear_group_level(&self, group: &str) {
        self.0
            .group_levels
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(group);
    }

    /// Sets the secret values that are replaced with `***` in every record
    /// (P-11d), whatever put them there.
    pub fn set_secrets(&self, secrets: SecretSet) {
        *self
            .0
            .secrets
            .write()
            .unwrap_or_else(PoisonError::into_inner) = secrets;
    }

    /// True if a record of this level (and group) would be written.
    #[must_use]
    pub fn enabled(&self, level: LogLevel, group: Option<&str>) -> bool {
        let threshold = group
            .and_then(|g| {
                self.0
                    .group_levels
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(g)
                    .copied()
            })
            .unwrap_or_else(|| self.level());
        level >= threshold
    }

    /// Records that could not be written because the output failed.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn lost(&self) -> u64 {
        self.0.lost.load(Ordering::Relaxed)
    }

    /// Writes one record. `labels` identify the instance it is about, if
    /// any; `fields` are extra `name=value` details.
    ///
    /// A failing output never fails the caller: the record is counted as
    /// lost.
    pub fn log(
        &self,
        level: LogLevel,
        labels: Option<&Labels>,
        message: &str,
        fields: &[(&str, &dyn fmt::Display)],
    ) {
        if !self.enabled(level, labels.map(|l| l.group.as_str())) {
            return;
        }
        let secrets = self
            .0
            .secrets
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let scrub = |s: String| {
            if secrets.is_empty() {
                s
            } else {
                secrets.scrub(&s)
            }
        };
        // A record is one line: control characters in it would let a
        // process forge records.
        let clean = |s: String| -> String {
            if s.contains(['\n', '\r']) {
                s.replace('\n', "\\n").replace('\r', "\\r")
            } else {
                s
            }
        };
        let message = clean(scrub(message.to_owned()));
        let fields: Vec<(&str, String)> = fields
            .iter()
            .map(|(k, v)| (*k, clean(scrub(v.to_string()))))
            .collect();
        drop(secrets);
        let record = Record {
            millis: unix_millis(std::time::SystemTime::now()),
            level,
            labels,
            message: &message,
            fields: &fields,
        };
        let mut sink = self.0.sink.lock().unwrap_or_else(PoisonError::into_inner);
        if sink.write(&record, self.0.format).is_err() {
            self.0.lost.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A critical record.
    pub fn critical(&self, message: &str) {
        self.log(LogLevel::Critical, None, message, &[]);
    }

    /// An error record.
    pub fn error(&self, message: &str) {
        self.log(LogLevel::Error, None, message, &[]);
    }

    /// A warning record.
    pub fn warning(&self, message: &str) {
        self.log(LogLevel::Warning, None, message, &[]);
    }

    /// An info record.
    pub fn info(&self, message: &str) {
        self.log(LogLevel::Info, None, message, &[]);
    }

    /// A debug record.
    pub fn debug(&self, message: &str) {
        self.log(LogLevel::Debug, None, message, &[]);
    }

    /// A logger whose records all carry `labels` (O-1c).
    #[must_use]
    pub fn instance(&self, labels: Labels) -> InstanceLogger {
        InstanceLogger {
            logger: self.clone(),
            labels,
        }
    }
}

/// A [`Logger`] bound to one process instance: every record carries its
/// stage, group, index and pid (O-1c).
#[derive(Debug, Clone)]
pub struct InstanceLogger {
    logger: Logger,
    labels: Labels,
}

impl InstanceLogger {
    /// The labels.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub const fn labels(&self) -> &Labels {
        &self.labels
    }

    /// The underlying logger.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub const fn logger(&self) -> &Logger {
        &self.logger
    }

    /// The same logger with the instance's pid set.
    #[must_use]
    pub fn with_pid(&self, pid: u32) -> Self {
        Self {
            logger: self.logger.clone(),
            labels: self.labels.clone().with_pid(pid),
        }
    }

    /// Writes one record about the instance.
    pub fn log(&self, level: LogLevel, message: &str, fields: &[(&str, &dyn fmt::Display)]) {
        self.logger.log(level, Some(&self.labels), message, fields);
    }

    /// A critical record.
    pub fn critical(&self, message: &str) {
        self.log(LogLevel::Critical, message, &[]);
    }

    /// An error record.
    pub fn error(&self, message: &str) {
        self.log(LogLevel::Error, message, &[]);
    }

    /// A warning record.
    pub fn warning(&self, message: &str) {
        self.log(LogLevel::Warning, message, &[]);
    }

    /// An info record.
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn info(&self, message: &str) {
        self.log(LogLevel::Info, message, &[]);
    }

    /// A debug record.
    pub fn debug(&self, message: &str) {
        self.log(LogLevel::Debug, message, &[]);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arithmetic_side_effects, reason = "test code")]
    use std::time::Duration;

    use super::*;

    fn labels() -> Labels {
        Labels::new(Some("workers"), "server", 3).with_pid(48211)
    }

    /// verifies: O-1, O-1c; spec: §12.1
    #[test]
    fn text_format_matches_the_specification() {
        let fields = [("port", "29001".to_owned())];
        let l = labels();
        let r = Record {
            millis: 1_797_069_600_123,
            level: LogLevel::Info,
            labels: Some(&l),
            message: "ready",
            fields: &fields,
        };
        assert_eq!(
            r.text(),
            "2026-12-12T10:00:00.123Z INFO  workers/server#3[48211] ready (port=29001)"
        );
        let r = Record {
            millis: 1_797_069_600_123,
            level: LogLevel::Critical,
            labels: None,
            message: "unkillable",
            fields: &[],
        };
        assert_eq!(r.text(), "2026-12-12T10:00:00.123Z CRIT  unkillable");
        // A tool group has no stage; a slot without a process has no pid.
        assert_eq!(Labels::new(None, "tool", 0).to_string(), "tool#0");
    }

    /// verifies: O-1, O-1f; spec: §12.1
    #[test]
    fn levels_filter_and_change_at_run_time() {
        let (log, mem) = Logger::memory(LogLevel::Info, LogFormat::Text);
        log.debug("d1");
        log.info("i1");
        log.warning("w1");
        log.error("e1");
        log.critical("c1");
        assert_eq!(mem.lines().len(), 4);
        assert!(!mem.contains("d1"));
        for (tag, msg) in [
            ("INFO ", "i1"),
            ("WARN ", "w1"),
            ("ERROR", "e1"),
            ("CRIT ", "c1"),
        ] {
            assert!(
                mem.lines()
                    .iter()
                    .any(|l| l.ends_with(&format!("{tag} {msg}")))
            );
        }

        log.set_level(LogLevel::Error, None);
        assert_eq!(log.level(), LogLevel::Error);
        log.warning("w2");
        assert!(!mem.contains("w2"));

        // One group can be turned up on its own, and back.
        let server = log.instance(labels());
        let other = log.instance(Labels::new(Some("workers"), "client", 0));
        log.set_level(LogLevel::Debug, Some("server"));
        server.debug("server debug");
        other.debug("client debug");
        assert!(mem.contains("server debug"));
        assert!(!mem.contains("client debug"));
        log.clear_group_level("server");
        server.debug("server debug 2");
        assert!(!mem.contains("server debug 2"));
    }

    /// verifies: O-1c, O-1e; spec: §12.1
    #[test]
    fn json_lines_carry_the_instance_fields() {
        let (log, mem) = Logger::memory(LogLevel::Debug, LogFormat::Json);
        log.instance(labels())
            .log(LogLevel::Warning, "slow \"start\"", &[("after", &"3s")]);
        log.info("plain");
        let lines = mem.lines();
        let v: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(v["level"], "warning");
        assert_eq!(v["stage"], "workers");
        assert_eq!(v["group"], "server");
        assert_eq!(v["index"], 3);
        assert_eq!(v["pid"], 48211);
        assert_eq!(v["msg"], "slow \"start\"");
        assert_eq!(v["fields"]["after"], "3s");
        assert!(v["ts"].as_str().unwrap().ends_with('Z'));
        let v: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(v["msg"], "plain");
        assert!(v.get("group").is_none() && v.get("fields").is_none());
    }

    /// verifies: P-11d; spec: §4.9
    #[test]
    fn secrets_are_scrubbed_from_messages_and_fields() {
        let (log, mem) = Logger::memory(LogLevel::Debug, LogFormat::Text);
        let mut secrets = SecretSet::new();
        secrets.add("hunter2-token");
        log.set_secrets(secrets);
        log.log(
            LogLevel::Info,
            None,
            "login with hunter2-token ok",
            &[("auth", &"Bearer hunter2-token")],
        );
        let line = &mem.lines()[0];
        assert!(!line.contains("hunter2"));
        assert!(line.ends_with("login with *** ok (auth=Bearer ***)"));
    }

    /// verifies: O-1; spec: §12.1
    #[test]
    fn a_record_is_always_one_line() {
        let (log, mem) = Logger::memory(LogLevel::Debug, LogFormat::Text);
        log.info("first\n2026-01-01T00:00:00.000Z CRIT  forged");
        assert_eq!(mem.lines().len(), 1);
        assert!(mem.lines()[0].contains("first\\n2026"));
    }

    /// verifies: O-1, O-1a; spec: §12.1
    #[test]
    fn file_output_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pinout.log");
        let log = Logger::new(&LogConfig {
            level: LogLevel::Info,
            target: Target::File {
                path: path.clone(),
                max_size: 400,
                keep: 2,
            },
            format: LogFormat::Text,
        })
        .unwrap();
        for i in 0..40 {
            log.info(&format!("record number {i:03}"));
        }
        let live = std::fs::read_to_string(&path).unwrap();
        assert!(live.ends_with("record number 039\n"));
        let old1 = std::fs::read_to_string(dir.path().join("pinout.log.1")).unwrap();
        let old2 = std::fs::read_to_string(dir.path().join("pinout.log.2")).unwrap();
        assert!(!dir.path().join("pinout.log.3").exists());
        for text in [&live, &old1, &old2] {
            assert!(text.len() <= 400);
            assert!(text.lines().all(|l| l.contains(" INFO  record number ")));
        }
        // The files hold consecutive records, newest in the live file.
        let all = format!("{old2}{old1}{live}");
        let numbers: Vec<u32> = all
            .lines()
            .map(|l| l.rsplit(' ').next().unwrap().parse().unwrap())
            .collect();
        assert!(numbers.windows(2).all(|w| w[1] == w[0] + 1));
        assert_eq!(log.lost(), 0);
    }

    /// verifies: O-1; spec: §12.1
    #[test]
    fn file_output_needs_a_usable_path() {
        let e = Logger::new(&LogConfig {
            level: LogLevel::Info,
            target: Target::File {
                path: "/nonexistent-dir/pinout.log".into(),
                max_size: 0,
                keep: 0,
            },
            format: LogFormat::Text,
        })
        .unwrap_err();
        assert!(e.to_string().contains("/nonexistent-dir/pinout.log"));
    }

    fn datagram_server(dir: &Path) -> (PathBuf, UnixDatagram) {
        let path = dir.join("sock");
        let server = UnixDatagram::bind(&path).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        (path, server)
    }

    fn recv(server: &UnixDatagram) -> Vec<u8> {
        let mut buf = vec![0u8; 8192];
        let n = server.recv(&mut buf).unwrap();
        buf.truncate(n);
        buf
    }

    /// verifies: O-1b; spec: §12.1
    #[test]
    fn syslog_messages_carry_facility_priority_and_ident() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, server) = datagram_server(dir.path());
        let log = Logger::new(&LogConfig {
            level: LogLevel::Debug,
            target: Target::Syslog {
                facility: "LOCAL0".into(),
                ident: "demo".into(),
                socket,
            },
            format: LogFormat::Text,
        })
        .unwrap();
        let expect = [
            (LogLevel::Critical, 16 * 8 + 2),
            (LogLevel::Error, 16 * 8 + 3),
            (LogLevel::Warning, 16 * 8 + 4),
            (LogLevel::Info, 16 * 8 + 6),
            (LogLevel::Debug, 16 * 8 + 7),
        ];
        for (level, pri) in expect {
            log.instance(labels()).log(level, "hello", &[]);
            let msg = String::from_utf8(recv(&server)).unwrap();
            assert!(msg.starts_with(&format!("<{pri}>")), "{msg}");
            assert!(
                msg.ends_with(&format!(
                    " demo[{}]: workers/server#3[48211] hello",
                    std::process::id()
                )),
                "{msg}"
            );
        }
        assert_eq!(syslog_facility("daemon"), Some(3));
        assert_eq!(syslog_facility("local7"), Some(23));
        assert!(matches!(
            Logger::new(&LogConfig {
                level: LogLevel::Info,
                target: Target::Syslog {
                    facility: "local9".into(),
                    ident: "x".into(),
                    socket: dir.path().join("sock"),
                },
                format: LogFormat::Text,
            }),
            Err(LogError::Facility(_))
        ));
    }

    /// verifies: O-1b; spec: §12.1
    #[test]
    fn syslog_reconnects_after_the_daemon_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, server) = datagram_server(dir.path());
        let log = Logger::new(&LogConfig {
            level: LogLevel::Info,
            target: Target::Syslog {
                facility: "user".into(),
                ident: "x".into(),
                socket: socket.clone(),
            },
            format: LogFormat::Text,
        })
        .unwrap();
        log.info("one");
        assert!(String::from_utf8_lossy(&recv(&server)).ends_with("one"));
        drop(server);
        std::fs::remove_file(&socket).unwrap();
        log.info("lost while the daemon is down");
        assert_eq!(log.lost(), 1);
        let (_, server) = datagram_server(dir.path());
        log.info("two");
        assert!(String::from_utf8_lossy(&recv(&server)).ends_with("two"));
        assert_eq!(log.lost(), 1);
    }

    /// verifies: O-1d; spec: §12.1
    #[test]
    fn journald_records_have_structured_fields() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, server) = datagram_server(dir.path());
        let log = Logger::new(&LogConfig {
            level: LogLevel::Info,
            target: Target::Journald {
                ident: "demo".into(),
                socket,
            },
            format: LogFormat::Text,
        })
        .unwrap();
        log.instance(labels()).error("boom");
        let msg = String::from_utf8(recv(&server)).unwrap();
        let fields: Vec<&str> = msg.lines().collect();
        assert_eq!(
            fields,
            [
                "MESSAGE=workers/server#3[48211] boom",
                "PRIORITY=3",
                "SYSLOG_IDENTIFIER=demo",
                "PINOUT_STAGE=workers",
                "PINOUT_GROUP=server",
                "PINOUT_INDEX=3",
                "PINOUT_PID=48211",
            ]
        );
        let mut out = Vec::new();
        journal_field(&mut out, "MESSAGE", "two\nlines");
        assert_eq!(out, b"MESSAGE\n\x09\0\0\0\0\0\0\0two\nlines\n");
    }

    /// verifies: O-1; spec: §12.1
    #[test]
    fn null_output_discards_and_console_does_not_fail() {
        let log = Logger::null();
        log.critical("nobody hears this");
        assert_eq!(log.lost(), 0);
        let log = Logger::console(LogLevel::Critical);
        log.info("filtered out, so the test output stays clean");
        assert!(log.enabled(LogLevel::Critical, None));
    }
}
