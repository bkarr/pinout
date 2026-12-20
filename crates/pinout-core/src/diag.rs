//! Diagnostics: errors and warnings with file, line, column and key path
//! (CFG-2), collected rather than returned one at a time (CFG-2a).

use std::fmt::Write as _;
use std::sync::Arc;

/// Whether a diagnostic fails validation (CLI-2d).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    /// Fails validation.
    Error,
    /// Printed, and fails validation only under `--strict`.
    Warning,
}

/// Index of a source file in [`Sources`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId(pub u32);

/// A byte range in a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    /// First byte.
    pub start: usize,
    /// One past the last byte.
    pub end: usize,
}

impl Span {
    /// A span from `start` to `end`.
    #[must_use]
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }
}

/// Where a config value came from: file, position and key path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// Source file.
    pub file: FileId,
    /// Position in it, when known.
    pub span: Option<Span>,
    /// Dotted key path, e.g. `process.writer.instances`.
    pub path: Arc<str>,
}

impl Origin {
    /// An origin with a key path and no position.
    #[must_use]
    pub fn bare(file: FileId, path: &str) -> Self {
        Self {
            file,
            span: None,
            path: Arc::from(path),
        }
    }
}

/// One diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diag {
    /// Error or warning.
    pub severity: Severity,
    /// Stable code from [`CODES`], e.g. `vars::cycle`.
    pub code: &'static str,
    /// Source file.
    pub file: FileId,
    /// Position in it, when known.
    pub span: Option<Span>,
    /// Dotted key path.
    pub path: String,
    /// What is wrong.
    pub message: String,
    /// How to fix it, when there is something useful to say.
    pub help: Option<String>,
}

/// One source text known to a validation run.
#[derive(Debug, Clone)]
pub struct SourceFile {
    /// Name shown in diagnostics.
    pub name: String,
    /// Full text (empty for sources that have no text, like the command line).
    pub text: String,
}

/// The source files of one validation run.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    files: Vec<SourceFile>,
}

impl Sources {
    /// An empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a source and returns its id.
    pub fn add(&mut self, name: &str, text: &str) -> FileId {
        let id = FileId(u32::try_from(self.files.len()).unwrap_or(u32::MAX));
        self.files.push(SourceFile {
            name: name.to_owned(),
            text: text.to_owned(),
        });
        id
    }

    /// The source with this id.
    #[must_use]
    pub fn get(&self, id: FileId) -> Option<&SourceFile> {
        self.files.get(usize::try_from(id.0).ok()?)
    }

    /// 1-based line and column (in characters) of a byte offset.
    #[must_use]
    pub fn line_col(&self, id: FileId, offset: usize) -> Option<(usize, usize)> {
        let text = &self.get(id)?.text;
        let mut end = offset.min(text.len());
        while !text.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        let before = text.get(..end)?;
        let line = before.matches('\n').count().saturating_add(1);
        let line_start = before.rfind('\n').map_or(0, |i| i.saturating_add(1));
        let col = before.get(line_start..)?.chars().count().saturating_add(1);
        Some((line, col))
    }
}

/// Collector of diagnostics.
#[derive(Debug, Clone, Default)]
pub struct Diagnostics {
    list: Vec<Diag>,
}

impl Diagnostics {
    /// An empty collector.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a diagnostic. Its severity is that of its code in [`CODES`].
    pub fn push(&mut self, code: &'static str, at: &Origin, message: impl Into<String>) {
        self.push_help(code, at, message, None);
    }

    /// Adds a diagnostic with a help text.
    pub fn push_help(
        &mut self,
        code: &'static str,
        at: &Origin,
        message: impl Into<String>,
        help: Option<String>,
    ) {
        let d = Diag {
            severity: severity_of(code),
            code,
            file: at.file,
            span: at.span,
            path: at.path.to_string(),
            message: message.into(),
            help,
        };
        // The same problem can be found by more than one pass, and once
        // per rendered instance; it is reported once.
        let same =
            |o: &Diag| o.code == d.code && o.file == d.file && o.span == d.span && o.path == d.path;
        if !self.list.iter().any(same) {
            self.list.push(d);
        }
    }

    /// Every diagnostic, in the order found.
    #[must_use]
    pub fn all(&self) -> &[Diag] {
        &self.list
    }

    /// Number of errors.
    #[must_use]
    pub fn error_count(&self) -> usize {
        self.list
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .count()
    }

    /// Number of warnings.
    #[must_use]
    pub fn warning_count(&self) -> usize {
        self.list
            .iter()
            .filter(|d| d.severity == Severity::Warning)
            .count()
    }

    /// True if there is at least one error.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.error_count() > 0
    }

    /// True if a diagnostic with this code is present.
    #[must_use]
    pub fn has_code(&self, code: &str) -> bool {
        self.list.iter().any(|d| d.code == code)
    }

    /// Sorts by file and position, errors and warnings interleaved.
    pub fn sort(&mut self) {
        self.list
            .sort_by_key(|d| (d.file.0, d.span.map_or(usize::MAX, |s| s.start)));
    }

    /// Renders every diagnostic in the plain form, one per line.
    #[must_use]
    pub fn render_plain(&self, sources: &Sources) -> String {
        let mut out = String::new();
        for d in &self.list {
            out.push_str(&render_plain(d, sources));
            out.push('\n');
        }
        out
    }
}

/// The plain form `file:line:col: path: message` (CFG-2). Warnings have
/// `warning:` after the position.
#[must_use]
pub fn render_plain(d: &Diag, sources: &Sources) -> String {
    let mut out = String::new();
    let name = sources.get(d.file).map_or("<unknown>", |f| f.name.as_str());
    out.push_str(name);
    if let Some((line, col)) = d.span.and_then(|s| sources.line_col(d.file, s.start)) {
        let _ = write!(out, ":{line}:{col}");
    }
    out.push_str(": ");
    if d.severity == Severity::Warning {
        out.push_str("warning: ");
    }
    if !d.path.is_empty() {
        out.push_str(&d.path);
        out.push_str(": ");
    }
    out.push_str(&d.message);
    if let Some(h) = &d.help {
        let _ = write!(out, " ({h})");
    }
    out
}

/// One entry of the code table.
#[derive(Debug, Clone, Copy)]
pub struct CodeInfo {
    /// The code.
    pub code: &'static str,
    /// Its severity.
    pub severity: Severity,
    /// What it reports.
    pub summary: &'static str,
}

const fn e(code: &'static str, summary: &'static str) -> CodeInfo {
    CodeInfo {
        code,
        severity: Severity::Error,
        summary,
    }
}

const fn w(code: &'static str, summary: &'static str) -> CodeInfo {
    CodeInfo {
        code,
        severity: Severity::Warning,
        summary,
    }
}

/// Every diagnostic code the core can produce. A test checks that each has
/// a config that triggers it.
pub const CODES: &[CodeInfo] = &[
    e("toml::syntax", "the file is not valid TOML"),
    e(
        "config::unknown_key",
        "a key that the format does not define",
    ),
    e("config::type", "a value of the wrong type"),
    e("config::missing_key", "a required key is absent"),
    e("config::value", "a value outside the allowed set"),
    e("config::format", "an unsupported `format` number"),
    e("template::syntax", "a malformed template"),
    e(
        "template::default",
        "a `|default` on something other than pinout.env",
    ),
    e("expr::syntax", "a malformed expression"),
    e("units::duration", "a malformed duration"),
    e("units::size", "a malformed size"),
    e(
        "names::invalid",
        "a name with characters that are not allowed",
    ),
    e("names::duplicate", "a name used twice within its kind"),
    e(
        "names::clash",
        "a variable with the name of a shared object",
    ),
    e(
        "names::reserved",
        "a definition of the reserved name `pinout`",
    ),
    e("stage::none", "no stage, or a stage without groups"),
    e(
        "stage::unknown_group",
        "a stage lists a group that is not defined",
    ),
    e(
        "stage::group_twice",
        "a group listed in more than one stage, or twice",
    ),
    e(
        "stage::group_unstaged",
        "a non-tool group that is in no stage",
    ),
    e("stage::tool_in_stage", "a tool group listed in a stage"),
    e(
        "cli::bad_var",
        "an argument that is neither name=value nor a file",
    ),
    e("varfile::missing", "a variable file that cannot be read"),
    e("varfile::syntax", "a variable file that cannot be parsed"),
    e(
        "varfile::path",
        "a variable file path that refers to [vars]",
    ),
    e("vars::kind", "a malformed variable definition"),
    e("vars::undefined", "a reference to an undefined variable"),
    e(
        "vars::cycle",
        "variables that depend on each other in a cycle",
    ),
    e(
        "vars::per",
        "`per` less specific than the variable's dependencies",
    ),
    e(
        "vars::level",
        "a value used where its evaluation level is not available",
    ),
    e(
        "vars::builtin",
        "an unknown built-in, or one used where it is not available",
    ),
    e(
        "vars::eval",
        "a template or variable that fails to evaluate",
    ),
    e("vars::shell", "a shell variable whose command fails"),
    e(
        "vars::env",
        "a missing environment variable without a default",
    ),
    e(
        "value::not_number",
        "a value that does not resolve to a number",
    ),
    e("value::range", "a number outside its range"),
    e("app::id", "an application id that is not [a-z0-9_-]+"),
    e("app::notify", "`notify` does not name a queue"),
    e(
        "path::working_dir",
        "a working directory that does not exist",
    ),
    e(
        "job::schedule",
        "a job's `schedule` that is not a valid calendar schedule",
    ),
    e(
        "path::lock_dir",
        "the directory of `[app.lock]` does not exist",
    ),
    e(
        "path::exec",
        "an executable that is missing or not executable",
    ),
    e(
        "command::words",
        "a command line that cannot be split into words",
    ),
    e("objects::kind", "an unknown or unavailable object kind"),
    e(
        "objects::option",
        "an option that does not apply to the object's kind or ownership",
    ),
    e(
        "objects::name",
        "an invalid, reserved or duplicate physical name",
    ),
    e(
        "objects::exists",
        "an owned or exported object that already exists",
    ),
    e("objects::missing", "an imported object that does not exist"),
    e(
        "objects::wrong_kind",
        "an existing object of a different kind",
    ),
    e(
        "objects::unknown",
        "a reference to an object that is not defined",
    ),
    e(
        "objects::use_kind",
        "an object of the wrong kind for its use",
    ),
    e(
        "managed::required",
        "a managed-only feature on an unmanaged group",
    ),
    e("group::option", "group options that contradict each other"),
    e(
        "control::command",
        "an unknown command in a control allow-list",
    ),
    e("seed::entry", "a malformed map seed entry"),
    e("finish::group", "a finish condition that can never hold"),
    e("fanout::wiring", "a fan-out whose queues are not distinct"),
    e(
        "watch::action",
        "a watch action that is not a valid command",
    ),
    w("secret::args", "a secret on a command line"),
    w("shm::space", "little free space in /dev/shm"),
    w("map::eviction", "a size-limited map that evicts silently"),
    w("fanout::writer", "a group writes to a fan-out output"),
    w(
        "group::on_stop_required",
        "`required` on an on_stop action, where it has no effect",
    ),
    w(
        "config::not_implemented",
        "a key that is accepted but not implemented in this version",
    ),
];

/// Severity of a code; unknown codes count as errors.
#[must_use]
pub fn severity_of(code: &str) -> Severity {
    CODES
        .iter()
        .find(|c| c.code == code)
        .map_or(Severity::Error, |c| c.severity)
}
