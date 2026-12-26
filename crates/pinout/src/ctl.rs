//! `pinout ctl` (spec §14.4, CLI-1b, CLI-1h): sends one control command
//! to a running application and waits for its outcome.
//!
//! ```text
//! ctl ──"@id=1 @reply=<q> @from=cli:<pid> restart server"──► control queue
//!     ◄── {"v":1,"id":1,"phase":"accepted"} ── reply queue (created and destroyed by ctl)
//!     ◄── {"v":1,"id":1,"phase":"done","ok":true,"message":"…"}
//! ```

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use pinout_core::control::{Command, Request, Source, parse};
use pinout_core::objects::{control_queue_name, reply_queue_name};
use shr::{Mode, Queue, RecvBuf};

use crate::cli::CtlArgs;
use crate::discover::{self, Instance, Prefer, Roots, Target, TargetError};
use crate::exit::ExitCode;
use crate::os::sys;

/// How long `ctl` waits for the outcome of `restart` and `reload`.
pub const LONG_TIMEOUT: Duration = Duration::from_secs(600);
/// How long it waits for any other command.
pub const SHORT_TIMEOUT: Duration = Duration::from_secs(30);
/// Depth of the reply queue (spec §8.3).
const REPLY_DEPTH: u32 = 16;
/// One wait on the reply queue; between waits the target is checked.
const POLL: Duration = Duration::from_millis(250);

/// Why `ctl` failed, with its exit code.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) code: ExitCode,
    pub(crate) message: String,
    pub(crate) candidates: Vec<Instance>,
}

/// What `ctl` prints of a reply that carries a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Show {
    /// The document as JSON (`pinout ctl`, `--json`).
    Data,
    /// The reply's text (`pinout status`, `pinout describe`).
    Text,
}

impl Failure {
    pub(crate) fn new(code: ExitCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            candidates: Vec::new(),
        }
    }
}

/// Finds the one running instance a target names (CLI-1g).
pub(crate) fn find(target: &str, roots: &Roots) -> Result<Instance, Failure> {
    let target = Target::parse(target).map_err(|e| Failure::new(ExitCode::Usage, e.to_string()))?;
    let instances = discover::scan(roots, false).map_err(|e| {
        Failure::new(
            ExitCode::Runtime,
            format!("cannot scan {}: {e}", roots.shm.display()),
        )
    })?;
    let instance = discover::resolve(&target, &instances, Prefer::Alive).map_err(|e| {
        let candidates = match &e {
            TargetError::Ambiguous { candidates, .. } => candidates.clone(),
            _ => Vec::new(),
        };
        Failure {
            code: ExitCode::Target,
            message: e.to_string(),
            candidates,
        }
    })?;
    if !instance.alive {
        return Err(Failure::new(
            ExitCode::Target,
            format!(
                "{}:{} is not running; `pinout clean {}:{}` removes what it left",
                instance.app_id, instance.pid, instance.app_id, instance.pid
            ),
        ));
    }
    Ok(instance)
}

/// The command line as one control line. An argument that contains
/// spaces is percent-encoded, so it stays one argument (spec §8.2).
fn line_of(args: &CtlArgs) -> String {
    std::iter::once(&args.command)
        .chain(args.args.iter())
        .map(|a| a.replace(' ', "%20"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The default time to wait for a command's outcome (spec §14.4).
fn default_timeout(command: &Command) -> Duration {
    match command {
        Command::Restart(_) | Command::Reload(_) | Command::ReloadOverlay(_) => LONG_TIMEOUT,
        _ => SHORT_TIMEOUT,
    }
}

/// A reply queue that is destroyed when dropped.
struct ReplyQueue(Option<Queue>);

impl Drop for ReplyQueue {
    fn drop(&mut self) {
        if let Some(q) = self.0.take() {
            let _ = q.destroy();
        }
    }
}

/// One reply item.
pub(crate) struct ReplyItem {
    done: bool,
    /// The command succeeded.
    pub(crate) ok: bool,
    /// What happened.
    pub(crate) message: String,
    /// The document of `status` and `describe`, the tap of `tap-output`.
    pub(crate) data: Option<serde_json::Value>,
}

fn parse_reply(bytes: &[u8], id: u64) -> Option<ReplyItem> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if v.get("id").and_then(serde_json::Value::as_u64) != Some(id) {
        return None;
    }
    let phase = v.get("phase")?.as_str()?;
    Some(ReplyItem {
        done: phase == "done",
        ok: v
            .get("ok")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        message: v
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        data: v.get("data").filter(|d| !d.is_null()).cloned(),
    })
}

fn send(instance: &Instance, line: &str) -> Result<(), Failure> {
    send_to(
        instance,
        &control_queue_name(&instance.app_id, instance.pid),
        line,
    )
}

fn send_to(instance: &Instance, name: &str, line: &str) -> Result<(), Failure> {
    Queue::open(name, Mode::Write)
        .and_then(|q| q.add(line.as_bytes()))
        .map_err(|e| {
            let why = if e.is_full() {
                "its control queue is full".to_owned()
            } else if e.kind() == shr::ErrorKind::WrongKind {
                // libshr refuses a queue of another memory layout.
                format!(
                    "its control queue is not one of libshr {}: use the pinout it was started with, or stop it with SIGTERM",
                    shr::LIBSHR_VERSION
                )
            } else {
                e.to_string()
            };
            Failure::new(
                ExitCode::Runtime,
                format!("cannot send to {}:{}: {why}", instance.app_id, instance.pid),
            )
        })
}

fn ctl(
    args: &CtlArgs,
    roots: &Roots,
    show: Show,
    out: &mut dyn Write,
) -> Result<ExitCode, Failure> {
    let me = std::process::id();
    // Checked here, so a mistyped command is a usage error at once and
    // not a round trip.
    let mut request: Request = parse::parse(line_of(args).as_bytes(), &Source::Cli(me));
    // A relative overlay path is made absolute from here, where the
    // operator is (spec §9 step 6).
    if let Ok(Command::ReloadOverlay(Some(path))) = &mut request.command {
        if Path::new(path.as_str()).is_relative() {
            let cwd = std::env::current_dir().map_err(|e| {
                Failure::new(
                    ExitCode::Runtime,
                    format!("cannot make {path} absolute: the working directory: {e}"),
                )
            })?;
            *path = cwd.join(path.as_str()).to_string_lossy().into_owned();
        }
    }
    let command = match &request.command {
        Ok(c) => c.clone(),
        Err(why) => return Err(Failure::new(ExitCode::Usage, why.to_string())),
    };
    let timeout = match &args.timeout {
        None => default_timeout(&command),
        Some(text) => pinout_core::units::parse_duration(text)
            .map_err(|e| Failure::new(ExitCode::Usage, format!("--timeout: {e}")))?,
    };
    let instance = find(&args.target, roots)?;
    let render = |r: &Request| {
        parse::render_request(r)
            .ok_or_else(|| Failure::new(ExitCode::Usage, "the command cannot be sent"))
    };

    if args.no_wait {
        send(&instance, &render(&request)?)?;
        return Ok(ExitCode::Ok);
    }

    let queue = control_queue_name(&instance.app_id, instance.pid);
    let r = exchange(&instance, &queue, request, 1, timeout, roots)?;
    match &r.data {
        Some(data) if show == Show::Data || r.message.is_empty() => {
            let text = serde_json::to_string_pretty(data).unwrap_or_default();
            let _ = writeln!(out, "{text}");
        }
        _ if r.message.is_empty() => {}
        _ => {
            let _ = writeln!(out, "{}", r.message.trim_end_matches('\n'));
        }
    }
    Ok(if r.ok {
        ExitCode::Ok
    } else {
        ExitCode::Command
    })
}

/// Sends `request` on the control queue `queue` of `instance`, with a
/// reply queue of this process numbered `id`, and waits at most `timeout`
/// for its outcome (spec §8.3).
pub(crate) fn exchange(
    instance: &Instance,
    queue: &str,
    mut request: Request,
    id: u64,
    timeout: Duration,
    roots: &Roots,
) -> Result<ReplyItem, Failure> {
    let me = std::process::id();
    let reply_name = reply_queue_name(&instance.app_id, me, id);
    // Dropped after the queue: a signal that would end this process lets
    // it be destroyed first.
    let signals = sys::HeldTermination::new();
    let created = Queue::create(&reply_name, REPLY_DEPTH, Mode::Read).map_err(|e| {
        Failure::new(
            ExitCode::Runtime,
            format!("cannot create the reply queue: {e}"),
        )
    })?;
    let reply = ReplyQueue(Some(created));
    request.id = Some(id);
    request.reply = Some(reply_name);
    let line = parse::render_request(&request)
        .ok_or_else(|| Failure::new(ExitCode::Usage, "the command cannot be sent"))?;
    send_to(instance, queue, &line)?;

    let deadline = Instant::now().checked_add(timeout);
    let mut buf = RecvBuf::new();
    let mut gone_checks = 0u32;
    loop {
        let Some(queue) = reply.0.as_ref() else {
            return Err(Failure::new(ExitCode::Runtime, "the reply queue is gone"));
        };
        let item = queue
            .remove_timeout(&mut buf, POLL)
            .map_err(|e| Failure::new(ExitCode::Runtime, format!("cannot read the reply: {e}")))?;
        if let Some(r) = item.and_then(|i| parse_reply(i.bytes(), id)) {
            if r.done {
                return Ok(r);
            }
            continue;
        }
        if signals.requested() {
            return Err(Failure::new(ExitCode::Runtime, "interrupted"));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Failure::new(
                ExitCode::Runtime,
                format!(
                    "no outcome from {}:{} within {}; the command may still be running",
                    instance.app_id,
                    instance.pid,
                    pinout_core::units::print_duration(timeout)
                ),
            ));
        }
        // An instance that has gone will never answer. One more wait
        // after noticing, for a reply written just before it went.
        if !discover::owner_alive(roots, &instance.app_id, instance.pid) {
            gone_checks = gone_checks.saturating_add(1);
            if gone_checks > 1 {
                return Err(Failure::new(
                    ExitCode::Runtime,
                    format!(
                        "{}:{} exited before the command was done",
                        instance.app_id, instance.pid
                    ),
                ));
            }
        }
    }
}

/// Runs `pinout ctl`. Returns the exit code: 0 if the command succeeded,
/// 5 if it was delivered but failed, 4 if the target names no single
/// running instance.
pub fn run(args: &CtlArgs, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    run_as("ctl", args, Show::Data, out, err)
}

fn run_as(
    name: &str,
    args: &CtlArgs,
    show: Show,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    match ctl(args, &Roots::default(), show, out) {
        Ok(code) => code,
        Err(f) => {
            f.print(name, err);
            f.code
        }
    }
}

impl Failure {
    /// Writes the failure for the subcommand `name`.
    pub(crate) fn print(&self, name: &str, err: &mut dyn Write) {
        let _ = writeln!(err, "pinout {name}: {}", self.message);
        if !self.candidates.is_empty() {
            let _ = err.write_all(discover::list_text(&self.candidates).as_bytes());
        }
    }
}

/// `pinout status <target> [--json]` and `pinout describe <target>
/// [--json] [--history]` (CLI-1e, I-1): the `status` or `describe`
/// command, with its document printed as text or as JSON.
pub fn document(
    name: &str,
    target: &str,
    history: bool,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let args = CtlArgs {
        target: target.to_owned(),
        command: name.to_owned(),
        args: if history {
            vec!["history".to_owned()]
        } else {
            Vec::new()
        },
        no_wait: false,
        timeout: None,
    };
    let show = if json { Show::Data } else { Show::Text };
    run_as(name, &args, show, out, err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(command: &str, rest: &[&str]) -> CtlArgs {
        CtlArgs {
            target: "app".to_owned(),
            command: command.to_owned(),
            args: rest.iter().map(|s| (*s).to_owned()).collect(),
            no_wait: false,
            timeout: None,
        }
    }

    /// verifies: CLI-1b, C-1a; spec: §8.2, §14.4
    #[test]
    fn the_command_line_becomes_one_control_line() {
        assert_eq!(line_of(&args("restart", &["server#1"])), "restart server#1");
        // One argument with a space stays one argument.
        let line = line_of(&args("abort", &["disk is full"]));
        assert_eq!(line, "abort disk%20is%20full");
        let mut req = parse::parse(line.as_bytes(), &Source::Cli(42));
        assert_eq!(req.command, Ok(Command::Abort(Some("disk is full".into()))));
        req.id = Some(1);
        req.reply = Some("pinout_reply_app_42_1".to_owned());
        assert_eq!(
            parse::render_request(&req).unwrap(),
            "@id=1 @reply=pinout_reply_app_42_1 @from=cli:42 abort disk%20is%20full"
        );
        assert!(
            parse::parse(b"frobnicate", &Source::Cli(1))
                .command
                .is_err()
        );
    }

    /// verifies: CLI-1h; spec: §14.4
    #[test]
    fn restart_and_reload_wait_longer() {
        let cmd = |line: &str| {
            parse::parse(line.as_bytes(), &Source::Queue)
                .command
                .unwrap()
        };
        assert_eq!(default_timeout(&cmd("restart a")), LONG_TIMEOUT);
        assert_eq!(default_timeout(&cmd("reload")), LONG_TIMEOUT);
        assert_eq!(default_timeout(&cmd("stop a")), SHORT_TIMEOUT);
        assert_eq!(default_timeout(&cmd("shutdown")), SHORT_TIMEOUT);
    }

    /// verifies: CLI-1h; spec: §8.3
    #[test]
    fn replies_are_matched_by_id() {
        let done = br#"{"v":1,"id":1,"phase":"done","ok":false,"message":"no such group"}"#;
        let r = parse_reply(done, 1).unwrap();
        assert!(r.done && !r.ok);
        assert_eq!(r.message, "no such group");
        assert!(parse_reply(done, 2).is_none());
        let accepted = parse_reply(br#"{"v":1,"id":1,"phase":"accepted"}"#, 1).unwrap();
        assert!(!accepted.done);
        assert!(parse_reply(b"not json", 1).is_none());
    }

    /// verifies: CLI-1g, CLI-3; spec: §14.1
    #[test]
    fn a_target_that_names_nothing_is_exit_4() {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots {
            shm: dir.path().to_owned(),
            proc: "/proc".into(),
        };
        let f = find("nosuchapp", &roots).unwrap_err();
        assert_eq!(f.code, ExitCode::Target);
        let f = find("Bad Target", &roots).unwrap_err();
        assert_eq!(f.code, ExitCode::Usage);
    }
}
