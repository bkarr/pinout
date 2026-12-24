//! The checks around a launch (spec §7.3): the pre-check before it, and
//! the ready check or settle time after it.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use pinout_core::plan::{CheckPlan, ReadyPlan, tcp_address};

use super::shell::{self, CAPTURE_LIMIT, ShellResult, ShellSpec};
use crate::observe::log::InstanceLogger;
use crate::observe::output::ReadyLine;
use crate::os::pidfd::{ExitStatus, Process};
use crate::os::spawn::Env;

/// Where and how an instance's shell commands run: its checks and its
/// shell stop steps.
#[derive(Debug, Clone)]
pub struct ShellContext {
    /// The shell (`[app].shell`).
    pub shell: String,
    /// Working directory, normally the group's.
    pub cwd: Option<PathBuf>,
    /// Environment, normally the instance's.
    pub env: Env,
}

impl Default for ShellContext {
    fn default() -> Self {
        Self {
            shell: "/bin/sh".to_owned(),
            cwd: None,
            env: Env::Same,
        }
    }
}

impl ShellContext {
    /// The spec of one command run in this context.
    #[must_use]
    pub fn spec(&self, command: &str, timeout: Duration) -> ShellSpec {
        ShellSpec {
            shell: self.shell.clone(),
            command: command.to_owned(),
            cwd: self.cwd.clone(),
            env: self.env.clone(),
            timeout,
            capture: CAPTURE_LIMIT,
        }
    }
}

/// Why one attempt of a check did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckFailure {
    /// The command exited with another status than expected, or was killed.
    Status(ExitStatus),
    /// The attempt ran out of time (P-6b).
    TimedOut,
    /// The command could not be run.
    Error(String),
}

impl std::fmt::Display for CheckFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(st) => write!(f, "{st}"),
            Self::TimedOut => f.write_str("timed out"),
            Self::Error(e) => f.write_str(e),
        }
    }
}

/// How a pre-check went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// An attempt passed.
    Passed {
        /// Attempts made, from 1.
        attempts: u32,
    },
    /// Every attempt failed.
    Failed {
        /// Attempts made.
        attempts: u32,
        /// Why the last one failed.
        last: CheckFailure,
    },
}

/// How readiness went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadyOutcome {
    /// The instance is ready.
    Ready {
        /// Ready-check attempts made; 0 if there was nothing to run.
        attempts: u32,
    },
    /// Every attempt of the ready check failed.
    Failed {
        /// Attempts made.
        attempts: u32,
        /// Why the last one failed.
        last: CheckFailure,
    },
    /// The process exited first: the start fails at once (P-6a).
    Exited(ExitStatus),
}

/// The lines a failed command wrote, for the log: stderr if it wrote any,
/// else stdout, cut to a sensible length.
fn evidence(r: &ShellResult) -> String {
    let text = if r.stderr.trim().is_empty() {
        r.stdout.trim()
    } else {
        r.stderr.trim()
    };
    let mut out: String = text.chars().take(500).collect();
    if out.len() < text.len() {
        out.push('…');
    }
    out
}

/// What one attempt of a check does.
#[derive(Debug, Clone)]
enum Probe<'a> {
    /// A shell command that must exit with `expect`.
    Shell { command: &'a str, expect: i32 },
    /// A TCP address that must accept a connection (P-6d).
    Tcp(String),
    /// A path that must exist (P-6d).
    File(PathBuf),
}

async fn attempt(
    probe: &Probe<'_>,
    timeout: Duration,
    ctx: &ShellContext,
) -> Result<(), (CheckFailure, String)> {
    match probe {
        Probe::Shell { command, expect } => match shell::run(&ctx.spec(command, timeout)).await {
            Ok(r) if r.exited_with(*expect) => Ok(()),
            Ok(r) => {
                let failure = match r.end {
                    shell::ShellEnd::Exited(st) => CheckFailure::Status(st),
                    shell::ShellEnd::TimedOut => CheckFailure::TimedOut,
                };
                Err((failure, evidence(&r)))
            }
            Err(e) => Err((CheckFailure::Error(e.to_string()), String::new())),
        },
        Probe::Tcp(address) => {
            match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(address.as_str()))
                .await
            {
                Ok(Ok(stream)) if connected_to_itself(&stream) => {
                    // Closed with a reset: a socket in TIME_WAIT would keep
                    // the port from the process that is to listen on it.
                    let _ = stream.set_zero_linger();
                    Err((
                        CheckFailure::Error(format!("{address}: nothing listens")),
                        String::new(),
                    ))
                }
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err((
                    CheckFailure::Error(format!("{address}: {e}")),
                    String::new(),
                )),
                Err(_) => Err((CheckFailure::TimedOut, String::new())),
            }
        }
        Probe::File(path) => match std::fs::metadata(path) {
            Ok(_) => Ok(()),
            Err(e) => Err((
                CheckFailure::Error(format!("{}: {e}", path.display())),
                String::new(),
            )),
        },
    }
}

/// True for a connection whose two ends are the same socket. The kernel
/// makes one when it happens to pick the port that is connected to as the
/// source port, which it can if the port is in its ephemeral range and
/// nothing listens on it.
fn connected_to_itself(stream: &tokio::net::TcpStream) -> bool {
    matches!((stream.local_addr(), stream.peer_addr()), (Ok(a), Ok(b)) if a == b)
}

/// One check: what both plan types have in common.
struct Check<'a> {
    what: &'a str,
    probe: Probe<'a>,
    retries: u32,
    interval: Duration,
    timeout: Duration,
}

/// Runs a check up to `1 + retries` times, `interval` apart.
async fn attempts(check: Check<'_>, ctx: &ShellContext, log: &InstanceLogger) -> CheckOutcome {
    let Check {
        what,
        probe,
        retries,
        interval,
        timeout,
    } = check;
    let total = retries.saturating_add(1);
    let mut n = 0u32;
    loop {
        n = n.saturating_add(1);
        match attempt(&probe, timeout, ctx).await {
            Ok(()) => return CheckOutcome::Passed { attempts: n },
            Err((last, output)) => {
                let fields: &[(&str, &dyn std::fmt::Display)] = if output.is_empty() {
                    &[]
                } else {
                    &[("output", &output)]
                };
                if n >= total {
                    log.log(
                        pinout_core::model::LogLevel::Warning,
                        &format!("{what} failed: {last} (attempt {n} of {total})"),
                        fields,
                    );
                    return CheckOutcome::Failed { attempts: n, last };
                }
                log.log(
                    pinout_core::model::LogLevel::Debug,
                    &format!("{what} not passed: {last} (attempt {n} of {total})"),
                    fields,
                );
            }
        }
        tokio::time::sleep(interval).await;
    }
}

/// Runs the pre-check of a launch (P-5): success is exit status
/// `expect_exit`; with `retries`, further attempts follow `interval` apart
/// (P-5b). Dropping the future kills a running attempt.
pub async fn pre_check(plan: &CheckPlan, ctx: &ShellContext, log: &InstanceLogger) -> CheckOutcome {
    let check = Check {
        what: "pre-check",
        probe: Probe::Shell {
            command: &plan.command.text,
            expect: plan.expect_exit,
        },
        retries: plan.retries,
        interval: plan.interval,
        timeout: plan.timeout,
    };
    attempts(check, ctx, log).await
}

/// True if the plan has a check to run: a command or a built-in check.
#[must_use]
pub fn has_check(plan: &ReadyPlan) -> bool {
    plan.command.is_some() || plan.tcp.is_some() || plan.file.is_some() || plan.line.is_some()
}

/// Runs the ready check of a freshly launched instance (P-6, P-6d): a
/// command, a TCP connection or a file, the first attempt at once, then
/// up to `retries` more, `interval` apart, each with its own `timeout`
/// (P-6b). An output line is waited for once, for `timeout` in all, among
/// the lines `lines` has kept and those still to come.
///
/// If the process exits at any point, the check is abandoned at once (the
/// running attempt is killed) and [`ReadyOutcome::Exited`] is returned
/// (P-6a). A plan without a check is ready at once: `notify` is the
/// managed channel's business.
///
/// # Errors
///
/// Waiting on the process failed.
pub async fn ready_check(
    plan: &ReadyPlan,
    ctx: &ShellContext,
    process: &Process,
    log: &InstanceLogger,
    lines: Option<&ReadyLine>,
) -> io::Result<ReadyOutcome> {
    let failed = |why: String| ReadyOutcome::Failed {
        attempts: 1,
        last: CheckFailure::Error(why),
    };
    let probe = if let Some(command) = &plan.command {
        Probe::Shell {
            command: &command.text,
            expect: plan.expect_exit,
        }
    } else if let Some(tcp) = &plan.tcp {
        match tcp_address(&tcp.text) {
            Ok(a) => Probe::Tcp(a),
            Err(e) => return Ok(failed(e)),
        }
    } else if let Some(file) = &plan.file {
        let path = PathBuf::from(&file.text);
        Probe::File(match &ctx.cwd {
            Some(cwd) if path.is_relative() => cwd.join(path),
            _ => path,
        })
    } else if let Some(pattern) = &plan.line {
        return line_check(plan, &pattern.text, process, log, lines).await;
    } else {
        return Ok(match process.exit_status() {
            Some(st) => ReadyOutcome::Exited(st),
            None => ReadyOutcome::Ready { attempts: 0 },
        });
    };
    let check = attempts(
        Check {
            what: "ready check",
            probe,
            retries: plan.retries,
            interval: plan.interval,
            timeout: plan.timeout,
        },
        ctx,
        log,
    );
    tokio::select! {
        biased;
        status = process.wait() => Ok(ReadyOutcome::Exited(status?)),
        outcome = check => Ok(match outcome {
            CheckOutcome::Passed { attempts } => ReadyOutcome::Ready { attempts },
            CheckOutcome::Failed { attempts, last } => ReadyOutcome::Failed { attempts, last },
        }),
    }
}

/// `ready.line` (P-6d): a line of the output matches, within `timeout`.
async fn line_check(
    plan: &ReadyPlan,
    pattern: &str,
    process: &Process,
    log: &InstanceLogger,
    lines: Option<&ReadyLine>,
) -> io::Result<ReadyOutcome> {
    let failed = |why: String| ReadyOutcome::Failed {
        attempts: 1,
        last: CheckFailure::Error(why),
    };
    let Some(lines) = lines else {
        return Ok(failed("pinout reads no output of this instance".to_owned()));
    };
    let re = match regex_lite::Regex::new(pattern) {
        Ok(re) => re,
        Err(e) => {
            lines.stop();
            return Ok(failed(format!(
                "`{pattern}` is not a regular expression: {e}"
            )));
        }
    };
    let outcome = tokio::select! {
        biased;
        status = process.wait() => ReadyOutcome::Exited(status?),
        line = tokio::time::timeout(plan.timeout, lines.wait_for(re)) => match line {
            Ok(line) => {
                log.log(
                    pinout_core::model::LogLevel::Debug,
                    "ready check passed",
                    &[("line", &line)],
                );
                ReadyOutcome::Ready { attempts: 1 }
            }
            Err(_) => {
                let timeout = pinout_core::units::print_duration(plan.timeout);
                let why = format!("no line matched `{pattern}` within {timeout}");
                log.log(
                    pinout_core::model::LogLevel::Warning,
                    &format!("ready check failed: {why}"),
                    &[],
                );
                failed(why)
            }
        },
    };
    lines.stop();
    Ok(outcome)
}

/// For an instance with no ready check: it is ready once it has stayed
/// alive for `settle` (P-6c).
///
/// # Errors
///
/// Waiting on the process failed.
pub async fn settle(settle: Duration, process: &Process) -> io::Result<ReadyOutcome> {
    Ok(match process.wait_for(settle).await? {
        Some(status) => ReadyOutcome::Exited(status),
        None => ReadyOutcome::Ready { attempts: 0 },
    })
}

/// Readiness of a freshly launched instance by whatever its plan says: the
/// ready check if it has one, otherwise the settle time.
///
/// # Errors
///
/// Waiting on the process failed.
pub async fn readiness(
    ready: Option<&ReadyPlan>,
    settle_time: Duration,
    ctx: &ShellContext,
    process: &Process,
    log: &InstanceLogger,
    lines: Option<&ReadyLine>,
) -> io::Result<ReadyOutcome> {
    match ready {
        Some(plan) if has_check(plan) => ready_check(plan, ctx, process, log, lines).await,
        Some(plan) if plan.notify => Ok(match process.exit_status() {
            Some(st) => ReadyOutcome::Exited(st),
            None => ReadyOutcome::Ready { attempts: 0 },
        }),
        _ => settle(settle_time, process).await,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arithmetic_side_effects, reason = "test code")]
    use std::time::Instant;

    use pinout_core::model::{LogFormat, LogLevel};
    use pinout_core::vars::value::Rendered;

    use super::*;
    use crate::observe::log::{Labels, Logger, MemoryLog};
    use crate::os::pidfd::SIGKILL;
    use crate::os::spawn::{SpawnSpec, Stdio, spawn};
    use crate::testutil::{self, TIMEOUT};

    const MS: Duration = Duration::from_millis(1);

    fn logger() -> (InstanceLogger, MemoryLog) {
        let (log, mem) = Logger::memory(LogLevel::Debug, LogFormat::Text);
        (log.instance(Labels::new(Some("s"), "server", 0)), mem)
    }

    fn check(command: &str, retries: u32, timeout: Duration) -> CheckPlan {
        CheckPlan {
            command: Rendered::plain(command),
            expect_exit: 0,
            retries,
            interval: 5 * MS,
            timeout,
        }
    }

    fn ready(command: &str, retries: u32, timeout: Duration) -> ReadyPlan {
        ReadyPlan {
            command: Some(Rendered::plain(command)),
            tcp: None,
            file: None,
            line: None,
            expect_exit: 0,
            retries,
            interval: 5 * MS,
            timeout,
            notify: false,
            notify_timeout: Duration::ZERO,
        }
    }

    fn testproc(args: &[&str]) -> Process {
        let mut argv = vec![testutil::testproc().to_str().unwrap().to_owned()];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        let mut spec = SpawnSpec::command(argv);
        spec.stdin = Stdio::Null;
        spec.stdout = Stdio::Null;
        spec.stderr = Stdio::Null;
        Process::new(spawn(spec).unwrap().pidfd).unwrap()
    }

    async fn kill(p: &Process) {
        p.signal_group(SIGKILL).unwrap();
        tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
    }

    /// verifies: P-5; spec: §7.3
    #[tokio::test]
    async fn pre_check_passes_on_the_expected_status() {
        let (log, mem) = logger();
        let ctx = ShellContext::default();
        let out = pre_check(&check("true", 0, TIMEOUT), &ctx, &log).await;
        assert_eq!(out, CheckOutcome::Passed { attempts: 1 });
        // Success is whatever status the config expects.
        let mut plan = check("exit 3", 0, TIMEOUT);
        plan.expect_exit = 3;
        assert_eq!(
            pre_check(&plan, &ctx, &log).await,
            CheckOutcome::Passed { attempts: 1 }
        );
        plan.expect_exit = 0;
        assert_eq!(
            pre_check(&plan, &ctx, &log).await,
            CheckOutcome::Failed {
                attempts: 1,
                last: CheckFailure::Status(ExitStatus::Exited(3))
            }
        );
        assert!(mem.contains("WARN  s/server#0 pre-check failed: exit status 3 (attempt 1 of 1)"));
    }

    /// verifies: P-5b; spec: §7.3
    #[tokio::test]
    async fn pre_check_retries_until_it_passes_or_runs_out() {
        let dir = tempfile::tempdir().unwrap();
        let (log, mem) = logger();
        let ctx = ShellContext {
            cwd: Some(dir.path().to_owned()),
            ..ShellContext::default()
        };
        // Each attempt leaves a mark; the third one passes.
        let cmd = "echo x >> tries; echo 'not yet' >&2; test $(wc -l < tries) -ge 3";
        let out = pre_check(&check(cmd, 5, TIMEOUT), &ctx, &log).await;
        assert_eq!(out, CheckOutcome::Passed { attempts: 3 });
        assert!(
            mem.contains("pre-check not passed: exit status 1 (attempt 2 of 6) (output=not yet)")
        );

        std::fs::remove_file(dir.path().join("tries")).unwrap();
        let out = pre_check(&check("echo x >> tries; false", 2, TIMEOUT), &ctx, &log).await;
        assert_eq!(
            out,
            CheckOutcome::Failed {
                attempts: 3,
                last: CheckFailure::Status(ExitStatus::Exited(1))
            }
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("tries"))
                .unwrap()
                .lines()
                .count(),
            3
        );
    }

    /// verifies: P-5; spec: §7.3
    #[tokio::test]
    async fn a_check_that_cannot_run_fails() {
        let (log, _) = logger();
        let ctx = ShellContext {
            shell: "/nonexistent/shell".into(),
            ..ShellContext::default()
        };
        let out = pre_check(&check("true", 1, TIMEOUT), &ctx, &log).await;
        assert!(matches!(
            out,
            CheckOutcome::Failed {
                attempts: 2,
                last: CheckFailure::Error(_)
            }
        ));
    }

    /// verifies: P-6; spec: §7.3
    #[tokio::test]
    async fn ready_check_waits_for_the_process_to_become_ready() {
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("ready");
        let p = testproc(&[
            "--ready-after",
            "100ms",
            "--ready-file",
            flag.to_str().unwrap(),
            "--hang",
        ]);
        let (log, _) = logger();
        let plan = ready(&format!("test -e {}", flag.display()), 10_000, TIMEOUT);
        let out = ready_check(&plan, &ShellContext::default(), &p, &log, None)
            .await
            .unwrap();
        let ReadyOutcome::Ready { attempts } = out else {
            panic!("{out:?}");
        };
        assert!(
            attempts > 1,
            "the first attempt runs before the file exists"
        );
        kill(&p).await;
    }

    /// verifies: P-6; spec: §7.3
    #[tokio::test]
    async fn ready_check_gives_up_after_its_retries() {
        let p = testproc(&["--hang"]);
        let (log, mem) = logger();
        let out = ready_check(
            &ready("false", 3, TIMEOUT),
            &ShellContext::default(),
            &p,
            &log,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            ReadyOutcome::Failed {
                attempts: 4,
                last: CheckFailure::Status(ExitStatus::Exited(1))
            }
        );
        assert!(mem.contains("ready check failed: exit status 1 (attempt 4 of 4)"));
        kill(&p).await;
    }

    /// verifies: P-6b; spec: §7.3
    #[tokio::test]
    async fn each_ready_attempt_has_its_own_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let p = testproc(&["--hang"]);
        let (log, _) = logger();
        let ctx = ShellContext {
            cwd: Some(dir.path().to_owned()),
            ..ShellContext::default()
        };
        // Every attempt hangs. With a per-attempt timeout the check still
        // makes all three attempts, and each is killed in turn.
        let started = Instant::now();
        let plan = ready("echo x >> tries; exec sleep 600", 2, 150 * MS);
        let out = ready_check(&plan, &ctx, &p, &log, None).await.unwrap();
        assert_eq!(
            out,
            ReadyOutcome::Failed {
                attempts: 3,
                last: CheckFailure::TimedOut
            }
        );
        assert!(started.elapsed() >= 450 * MS);
        assert!(started.elapsed() < TIMEOUT);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("tries"))
                .unwrap()
                .lines()
                .count(),
            3
        );

        // A slow first attempt does not use up the time of the second.
        std::fs::remove_file(dir.path().join("tries")).unwrap();
        let cmd = "echo x >> tries; test $(wc -l < tries) -ge 2 || exec sleep 600";
        let out = ready_check(&ready(cmd, 2, 150 * MS), &ctx, &p, &log, None)
            .await
            .unwrap();
        assert_eq!(out, ReadyOutcome::Ready { attempts: 2 });
        kill(&p).await;
    }

    /// verifies: P-6a; spec: §7.3
    #[tokio::test]
    async fn ready_check_aborts_at_once_when_the_process_exits() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("check.pid");
        let p = testproc(&["--crash-after", "100ms", "--exit-code", "42"]);
        let (log, _) = logger();
        // One attempt that would hang for the whole (long) timeout.
        let cmd = format!(
            "{} --write-pid {} --hang; true",
            testutil::testproc().display(),
            pidfile.display()
        );
        let started = Instant::now();
        let out = ready_check(
            &ready(&cmd, 100, TIMEOUT),
            &ShellContext::default(),
            &p,
            &log,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out, ReadyOutcome::Exited(ExitStatus::Exited(42)));
        assert!(started.elapsed() < TIMEOUT / 2);
        // The attempt that was running has been killed, not left behind.
        if let Ok(text) = std::fs::read_to_string(&pidfile) {
            let pid: u32 = text.trim().parse().unwrap();
            let _guard = testutil::KillOnDrop(vec![pid]);
            testutil::wait_gone(pid).await;
        }
    }

    /// verifies: P-6c, P-6a; spec: §7.3
    #[tokio::test]
    async fn settle_means_staying_alive() {
        let p = testproc(&["--hang"]);
        let out = settle(50 * MS, &p).await.unwrap();
        assert_eq!(out, ReadyOutcome::Ready { attempts: 0 });
        kill(&p).await;

        let p = testproc(&["--exit-code", "5"]);
        let out = settle(TIMEOUT, &p).await.unwrap();
        assert_eq!(out, ReadyOutcome::Exited(ExitStatus::Exited(5)));
    }

    /// verifies: P-6, P-6c; spec: §7.3
    #[tokio::test]
    async fn readiness_picks_the_check_or_the_settle_time() {
        let (log, _) = logger();
        let ctx = ShellContext::default();
        let p = testproc(&["--hang"]);
        let out = readiness(
            Some(&ready("true", 0, TIMEOUT)),
            TIMEOUT,
            &ctx,
            &p,
            &log,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out, ReadyOutcome::Ready { attempts: 1 });
        let out = readiness(None, 20 * MS, &ctx, &p, &log, None)
            .await
            .unwrap();
        assert_eq!(out, ReadyOutcome::Ready { attempts: 0 });
        kill(&p).await;
        let out = readiness(None, TIMEOUT, &ctx, &p, &log, None)
            .await
            .unwrap();
        assert!(matches!(out, ReadyOutcome::Exited(_)));
    }

    /// A plan with a built-in check in place of the command.
    fn builtin(set: impl FnOnce(&mut ReadyPlan), retries: u32, timeout: Duration) -> ReadyPlan {
        let mut plan = ready("unused", retries, timeout);
        plan.command = None;
        set(&mut plan);
        plan
    }

    /// verifies: P-6d; spec: §7.3
    ///
    /// Without a listener, a connection can be made to the very socket it
    /// comes from. That is not a port that accepts.
    #[tokio::test]
    async fn a_connection_to_itself_is_told_from_one_to_a_listener() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
        let own = socket.local_addr().unwrap();
        let itself = socket.connect(own).await.unwrap();
        assert!(connected_to_itself(&itself));
        // Closed this way, it leaves the port free, not in TIME_WAIT for a
        // minute. A process that another test starts just now can have a
        // copy of the socket until its `exec`.
        itself.set_zero_linger().unwrap();
        drop(itself);
        let listener = tokio::net::TcpSocket::new_v4().unwrap();
        let start = std::time::Instant::now();
        while let Err(e) = listener.bind(own) {
            assert!(start.elapsed() < Duration::from_secs(10), "{e}");
            tokio::time::sleep(5 * MS).await;
        }
        let listener = listener.listen(8).unwrap();
        let other = tokio::net::TcpStream::connect(own).await.unwrap();
        assert!(!connected_to_itself(&other));
        drop(listener);
    }

    /// verifies: P-6d; spec: §7.3
    #[tokio::test]
    async fn a_tcp_check_waits_for_the_port_to_accept() {
        let (log, mem) = logger();
        let ctx = ShellContext::default();
        let p = testproc(&["--hang"]);
        // A port that is taken from the start, so that no one else can get
        // it, and listened on a little later.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
        let port = socket.local_addr().unwrap().port();
        let listener = tokio::spawn(async move {
            tokio::time::sleep(100 * MS).await;
            let l = socket.listen(8).unwrap();
            let _ = l.accept().await;
        });
        let plan = builtin(
            |r| r.tcp = Some(Rendered::plain(port.to_string())),
            10_000,
            TIMEOUT,
        );
        let out = ready_check(&plan, &ctx, &p, &log, None).await.unwrap();
        let ReadyOutcome::Ready { attempts } = out else {
            panic!("{out:?}");
        };
        assert!(attempts > 1, "the first attempt is refused");
        listener.await.unwrap();

        // Nothing listens: each attempt fails, and says why. The port is
        // held by sockets that are bound and do not listen: a connection
        // to it is refused, and no one else (another test, or the kernel
        // picking it as the source port of a connection to itself) can get
        // it meanwhile. `localhost` may be either address.
        let held = tokio::net::TcpSocket::new_v4().unwrap();
        held.bind(([127, 0, 0, 1], 0).into()).unwrap();
        let port = held.local_addr().unwrap().port();
        let held6 = tokio::net::TcpSocket::new_v6().and_then(|s| {
            s.bind((std::net::Ipv6Addr::LOCALHOST, port).into())?;
            Ok(s)
        });
        let plan = builtin(
            |r| r.tcp = Some(Rendered::plain(format!("localhost:{port}"))),
            1,
            TIMEOUT,
        );
        let out = ready_check(&plan, &ctx, &p, &log, None).await.unwrap();
        assert!(
            matches!(&out, ReadyOutcome::Failed { attempts: 2, last: CheckFailure::Error(e) } if e.contains(&format!("localhost:{port}"))),
            "{out:?}"
        );
        assert!(mem.contains("ready check failed: localhost:"));
        drop((held, held6));

        // An address that is not one fails at once.
        let plan = builtin(|r| r.tcp = Some(Rendered::plain("no-port")), 5, TIMEOUT);
        let out = ready_check(&plan, &ctx, &p, &log, None).await.unwrap();
        assert!(
            matches!(out, ReadyOutcome::Failed { attempts: 1, .. }),
            "{out:?}"
        );
        kill(&p).await;
    }

    /// verifies: P-6d; spec: §7.3
    #[tokio::test]
    async fn a_file_check_waits_for_the_file_in_the_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (log, _) = logger();
        let ctx = ShellContext {
            cwd: Some(dir.path().to_owned()),
            ..ShellContext::default()
        };
        let p = testproc(&["--hang"]);
        let path = dir.path().join("up");
        let maker = tokio::spawn(async move {
            tokio::time::sleep(100 * MS).await;
            std::fs::write(path, "").unwrap();
        });
        let plan = builtin(|r| r.file = Some(Rendered::plain("up")), 10_000, TIMEOUT);
        let out = ready_check(&plan, &ctx, &p, &log, None).await.unwrap();
        let ReadyOutcome::Ready { attempts } = out else {
            panic!("{out:?}");
        };
        assert!(attempts > 1, "the first attempt finds no file");
        maker.await.unwrap();

        let plan = builtin(|r| r.file = Some(Rendered::plain("never")), 0, TIMEOUT);
        let out = ready_check(&plan, &ctx, &p, &log, None).await.unwrap();
        assert!(
            matches!(&out, ReadyOutcome::Failed { attempts: 1, last: CheckFailure::Error(e) } if e.contains("never")),
            "{out:?}"
        );
        kill(&p).await;
    }

    /// verifies: P-6d, P-6a; spec: §7.3
    #[tokio::test]
    async fn a_line_check_sees_lines_from_before_and_after_it_starts() {
        let (log, mem) = logger();
        let ctx = ShellContext::default();
        let p = testproc(&["--hang"]);
        let plan = builtin(
            |r| r.line = Some(Rendered::plain(r"listening on \d+$")),
            0,
            TIMEOUT,
        );

        // Written before the pattern was known.
        let lines = ReadyLine::default();
        lines.offer("starting");
        lines.offer("listening on 8080");
        let out = ready_check(&plan, &ctx, &p, &log, Some(&lines))
            .await
            .unwrap();
        assert_eq!(out, ReadyOutcome::Ready { attempts: 1 });
        assert!(mem.contains("ready check passed (line=listening on 8080)"));

        // Written while the check waits.
        let lines = std::sync::Arc::new(ReadyLine::default());
        let writer = std::sync::Arc::clone(&lines);
        let w = tokio::spawn(async move {
            tokio::time::sleep(50 * MS).await;
            writer.offer("listening on port");
            tokio::time::sleep(50 * MS).await;
            writer.offer("listening on 9090");
        });
        let out = ready_check(&plan, &ctx, &p, &log, Some(&lines))
            .await
            .unwrap();
        assert_eq!(out, ReadyOutcome::Ready { attempts: 1 });
        w.await.unwrap();

        // No matching line within `timeout`.
        let mut short = plan.clone();
        short.timeout = 100 * MS;
        let lines = ReadyLine::default();
        lines.offer("listening soon");
        let out = ready_check(&short, &ctx, &p, &log, Some(&lines))
            .await
            .unwrap();
        assert!(
            matches!(&out, ReadyOutcome::Failed { attempts: 1, last: CheckFailure::Error(e) } if e.starts_with("no line matched")),
            "{out:?}"
        );
        kill(&p).await;

        // The process exits first.
        let p = testproc(&["--exit-code", "7"]);
        let out = ready_check(&plan, &ctx, &p, &log, Some(&ReadyLine::default()))
            .await
            .unwrap();
        assert_eq!(out, ReadyOutcome::Exited(ExitStatus::Exited(7)));
    }
}
