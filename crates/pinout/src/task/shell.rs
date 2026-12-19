//! Running `sh -c <command>` (DESIGN §7.4): for pre-checks, ready checks,
//! shell stop steps, hooks, jobs and shell variables.
//!
//! The command runs in its own process group. When its time is up the
//! whole group is killed, so nothing it started is left behind. Its output
//! is captured up to a bound and read to the end beyond it, so the command
//! never blocks on a full pipe.

use std::io::{self, Read};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::observe::output::pipe_reader;
use crate::os::pidfd::{ExitStatus, PidFd, Process, SIGKILL};
use crate::os::spawn::{Env, SpawnError, SpawnSpec, Stdio, spawn};
use crate::os::sys::{self, PollIn};

/// Default bound on captured output: 64 KiB per stream.
pub const CAPTURE_LIMIT: usize = 64 * 1024;

/// How long to keep reading output after the command has exited. A
/// background process the command left behind may hold the pipe open for
/// ever; its output is not the command's.
const DRAIN_GRACE: Duration = Duration::from_millis(200);

/// One shell command to run.
#[derive(Debug, Clone)]
pub struct ShellSpec {
    /// The shell (`[app].shell`).
    pub shell: String,
    /// The command line passed to `shell -c`.
    pub command: String,
    /// Working directory; `None` keeps pinout's.
    pub cwd: Option<PathBuf>,
    /// Environment.
    pub env: Env,
    /// Time allowed. When it runs out the command's process group is
    /// killed.
    pub timeout: Duration,
    /// Bytes of each output stream kept.
    pub capture: usize,
}

impl ShellSpec {
    /// A command run with `/bin/sh` in pinout's own directory and
    /// environment.
    #[must_use]
    pub fn new(command: impl Into<String>, timeout: Duration) -> Self {
        Self {
            shell: "/bin/sh".to_owned(),
            command: command.into(),
            cwd: None,
            env: Env::Same,
            timeout,
            capture: CAPTURE_LIMIT,
        }
    }

    fn spawn_spec(&self, stderr: Stdio) -> SpawnSpec {
        let mut spec = SpawnSpec::shell(&self.shell, &self.command);
        spec.cwd.clone_from(&self.cwd);
        spec.env = self.env.clone();
        spec.stdout = Stdio::Pipe;
        spec.stderr = stderr;
        spec
    }
}

/// How a shell command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellEnd {
    /// It exited, or a signal that was not pinout's killed it.
    Exited(ExitStatus),
    /// It ran out of time and was killed.
    TimedOut,
}

/// The result of a shell command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellResult {
    /// How it ended.
    pub end: ShellEnd,
    /// Captured standard output, decoded lossily.
    pub stdout: String,
    /// Captured standard error; empty if it was not captured.
    pub stderr: String,
    /// True if either stream had more than the bound.
    pub truncated: bool,
}

impl ShellResult {
    /// The exit status; `None` if it timed out or a signal killed it.
    #[must_use]
    pub const fn code(&self) -> Option<i32> {
        match self.end {
            ShellEnd::Exited(st) => st.code(),
            ShellEnd::TimedOut => None,
        }
    }

    /// True if the command exited with `expect`.
    #[must_use]
    pub fn exited_with(&self, expect: i32) -> bool {
        self.code() == Some(expect)
    }

    /// `exit status 3`, `killed by signal 9 (SIGKILL)`, `timed out`.
    #[must_use]
    pub fn describe(&self) -> String {
        match self.end {
            ShellEnd::Exited(st) => st.to_string(),
            ShellEnd::TimedOut => "timed out".to_owned(),
        }
    }
}

/// Why a shell command could not be run at all.
#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    /// The shell could not be started.
    #[error(transparent)]
    Spawn(#[from] SpawnError),
    /// Waiting for it failed.
    #[error("cannot wait for the shell command: {0}")]
    Wait(#[from] io::Error),
}

#[derive(Debug)]
struct Capture {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl Capture {
    const fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
            truncated: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let room = self.limit.saturating_sub(self.buf.len());
        let take = bytes.get(..room).unwrap_or(bytes);
        self.buf.extend_from_slice(take);
        self.truncated |= take.len() < bytes.len();
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.buf).into_owned()
    }
}

async fn drain<R: AsyncRead + Unpin>(reader: Option<R>, into: &mut Capture) {
    let Some(mut reader) = reader else { return };
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => return,
            Ok(n) => into.push(chunk.get(..n).unwrap_or_default()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Kills the command's group if the future that runs it is dropped, and
/// leaves the reaping to a background task.
struct KillOnDrop(Option<Arc<Process>>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let Some(proc) = self.0.take() else { return };
        if proc.exit_status().is_some() {
            return;
        }
        let _ = proc.signal_group(SIGKILL);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = proc.wait().await;
            });
        }
    }
}

/// Runs a shell command and waits for it, for at most its timeout.
///
/// Cancel-safe: dropping the future kills the command's process group.
///
/// # Errors
///
/// The shell could not be started. A command that fails or times out is
/// not an error: see [`ShellResult::end`].
pub async fn run(spec: &ShellSpec) -> Result<ShellResult, ShellError> {
    let mut child = spawn(spec.spawn_spec(Stdio::Pipe))?;
    let proc = Arc::new(Process::new(child.pidfd)?);
    let mut guard = KillOnDrop(Some(Arc::clone(&proc)));
    let stdout = child.stdout.take().map(pipe_reader).transpose()?;
    let stderr = child.stderr.take().map(pipe_reader).transpose()?;
    let mut out = Capture::new(spec.capture);
    let mut err = Capture::new(spec.capture);

    let end = {
        let io = async { tokio::join!(drain(stdout, &mut out), drain(stderr, &mut err)) };
        tokio::pin!(io);
        let mut io_done = false;
        let waited = {
            let wait = proc.wait_for(spec.timeout);
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    r = &mut wait => break r,
                    _ = &mut io, if !io_done => io_done = true,
                }
            }
        };
        let end = match waited? {
            Some(status) => ShellEnd::Exited(status),
            None => {
                proc.signal_group(SIGKILL)?;
                proc.wait().await?;
                ShellEnd::TimedOut
            }
        };
        if !io_done {
            let _ = tokio::time::timeout(DRAIN_GRACE, &mut io).await;
        }
        end
    };
    guard.0 = None;
    Ok(ShellResult {
        end,
        stdout: out.text(),
        stderr: err.text(),
        truncated: out.truncated || err.truncated,
    })
}

/// [`run`] for code that has no async runtime: validation, which runs
/// single-threaded before the runtime exists (spec §6.2 step 2). Standard
/// output is captured; standard error goes to pinout's own.
///
/// # Errors
///
/// As [`run`].
pub fn run_blocking(spec: &ShellSpec) -> Result<ShellResult, ShellError> {
    let mut child = spawn(spec.spawn_spec(Stdio::Inherit))?;
    let pidfd: PidFd = child.pidfd;
    let mut stdout = child.stdout.take();
    let mut out = Capture::new(spec.capture);
    let deadline = Instant::now().checked_add(spec.timeout);
    let mut chunk = [0u8; 8192];

    // Read output and watch for the exit together, so a command that
    // writes more than a pipe holds cannot stall.
    let timed_out = loop {
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        if left.is_some_and(|l| l.is_zero()) {
            break true;
        }
        let mut fds = [
            PollIn {
                fd: Some(pidfd.as_fd()),
                ready: false,
            },
            PollIn {
                fd: stdout.as_ref().map(AsFd::as_fd),
                ready: false,
            },
        ];
        sys::poll_in(&mut fds, left)?;
        let [exited, readable] = fds.map(|f| f.ready);
        if readable {
            match stdout.as_mut().map(|s| s.read(&mut chunk)) {
                Some(Ok(n)) if n > 0 => out.push(chunk.get(..n).unwrap_or_default()),
                Some(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                _ => stdout = None,
            }
        }
        if exited {
            break false;
        }
    };
    if timed_out {
        pidfd.signal_group_while_unreaped(SIGKILL)?;
        pidfd.wait_exited_blocking(None)?;
    }
    let status = pidfd.try_reap()?;
    // Whatever is still in the pipe, without waiting on a process the
    // command may have left holding it open.
    if let Some(mut pipe) = stdout {
        let until = Instant::now().checked_add(DRAIN_GRACE);
        loop {
            let left = until.map(|d| d.saturating_duration_since(Instant::now()));
            let mut fds = [PollIn {
                fd: Some(pipe.as_fd()),
                ready: false,
            }];
            if left.is_some_and(|l| l.is_zero()) || sys::poll_in(&mut fds, left)? == 0 {
                break;
            }
            match pipe.read(&mut chunk) {
                Ok(n) if n > 0 => out.push(chunk.get(..n).unwrap_or_default()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                _ => break,
            }
        }
    }
    let end = match (timed_out, status) {
        (true, _) => ShellEnd::TimedOut,
        (false, Some(st)) => ShellEnd::Exited(st),
        (false, None) => {
            return Err(ShellError::Wait(io::Error::other(
                "the command exited but could not be reaped",
            )));
        }
    };
    Ok(ShellResult {
        end,
        stdout: out.text(),
        stderr: String::new(),
        truncated: out.truncated,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arithmetic_side_effects, reason = "test code")]
    use super::*;
    use crate::testutil::{self, TIMEOUT};

    fn sh(cmd: &str, timeout: Duration) -> ShellSpec {
        ShellSpec::new(cmd, timeout)
    }

    /// verifies: P-5, P-8d; spec: §7.3
    #[tokio::test]
    async fn status_and_output_are_captured() {
        let r = run(&sh("echo out; echo err >&2; exit 3", TIMEOUT))
            .await
            .unwrap();
        assert_eq!(r.end, ShellEnd::Exited(ExitStatus::Exited(3)));
        assert_eq!(r.code(), Some(3));
        assert!(r.exited_with(3) && !r.exited_with(0));
        assert_eq!(r.stdout, "out\n");
        assert_eq!(r.stderr, "err\n");
        assert!(!r.truncated);
        assert_eq!(r.describe(), "exit status 3");

        let r = run(&sh("kill -TERM $$", TIMEOUT)).await.unwrap();
        assert_eq!(r.code(), None);
        assert_eq!(r.describe(), "killed by signal 15 (SIGTERM)");
    }

    /// verifies: P-5, H-4; spec: §7.3
    #[tokio::test]
    async fn cwd_env_and_shell_are_applied() {
        let dir = tempfile::tempdir().unwrap();
        let mut spec = sh("echo $GREETING; pwd; echo $0", TIMEOUT);
        spec.cwd = Some(dir.path().to_owned());
        spec.env = Env::Exact(vec![
            ("GREETING".into(), "hello".into()),
            ("PATH".into(), "/bin:/usr/bin".into()),
        ]);
        spec.shell = "/bin/bash".into();
        if !std::path::Path::new("/bin/bash").exists() {
            spec.shell = "/bin/sh".into();
        }
        let r = run(&spec).await.unwrap();
        let lines: Vec<&str> = r.stdout.lines().collect();
        assert_eq!(lines[0], "hello");
        assert_eq!(
            std::fs::canonicalize(lines[1]).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
        assert_eq!(lines[2], spec.shell);

        let mut spec = sh("true", TIMEOUT);
        spec.shell = "/nonexistent/shell".into();
        assert!(matches!(run(&spec).await, Err(ShellError::Spawn(_))));
    }

    /// verifies: P-6b, P-8d, P-14; spec: §7.3
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        // The shell stays as a wrapper around the helper, which forks a
        // further child: three processes in the command's group.
        let cmd = format!(
            "{} --write-pid {} --fork-child --ignore-term --hang; true",
            testutil::testproc().display(),
            pidfile.display()
        );
        let started = Instant::now();
        let r = run(&sh(&cmd, Duration::from_secs(1))).await.unwrap();
        assert_eq!(r.end, ShellEnd::TimedOut);
        assert_eq!(r.describe(), "timed out");
        assert!(started.elapsed() < TIMEOUT);
        let inner = testutil::wait_pid_file(&pidfile).await;
        let grandchild = testutil::wait_pid_file(&dir.path().join("pid.child")).await;
        let _guard = testutil::KillOnDrop(vec![inner, grandchild]);
        testutil::wait_gone(inner).await;
        testutil::wait_gone(grandchild).await;
    }

    /// verifies: O-2c; spec: §12.2
    #[tokio::test]
    async fn output_beyond_the_bound_is_read_and_discarded() {
        let cmd = format!(
            "{} --flood-lines 20000 --line-length 100",
            testutil::testproc().display()
        );
        let mut spec = sh(&cmd, TIMEOUT);
        spec.capture = 1000;
        let r = run(&spec).await.unwrap();
        assert!(r.exited_with(0));
        assert_eq!(r.stdout.len(), 1000);
        assert!(r.truncated);
        assert!(r.stdout.starts_with("0 xxx"));
    }

    /// verifies: P-5; spec: §7.3
    #[tokio::test]
    async fn a_background_process_holding_the_pipe_does_not_stall_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let cmd = format!(
            "{} --write-pid {} --hang & echo done",
            testutil::testproc().display(),
            pidfile.display()
        );
        let started = Instant::now();
        let r = run(&sh(&cmd, TIMEOUT)).await.unwrap();
        assert!(r.exited_with(0));
        assert_eq!(r.stdout, "done\n");
        assert!(started.elapsed() < Duration::from_secs(10));
        // The helper is in the command's group, which nobody killed: do it
        // here so the test leaves nothing behind.
        let pid = testutil::wait_pid_file(&pidfile).await;
        testutil::kill_stray(pid);
        testutil::wait_gone(pid).await;
    }

    /// verifies: P-6a; spec: §7.3
    #[tokio::test]
    async fn dropping_the_future_kills_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let cmd = format!(
            "{} --write-pid {} --hang; true",
            testutil::testproc().display(),
            pidfile.display()
        );
        let spec = sh(&cmd, TIMEOUT);
        let wait = testutil::wait_pid_file(&pidfile);
        let pid = tokio::select! {
            _ = run(&spec) => panic!("the command cannot finish"),
            pid = wait => pid,
        };
        let _guard = testutil::KillOnDrop(vec![pid]);
        testutil::wait_gone(pid).await;
    }

    /// verifies: NS-2a; spec: §6.2
    #[test]
    fn blocking_form_captures_and_times_out() {
        let r = run_blocking(&sh("printf 'a b'; exit 4", TIMEOUT)).unwrap();
        assert_eq!(r.code(), Some(4));
        assert_eq!(r.stdout, "a b");

        // More output than a pipe holds, without a reader thread.
        let cmd = format!(
            "{} --flood-lines 5000 --line-length 100",
            testutil::testproc().display()
        );
        let mut spec = sh(&cmd, TIMEOUT);
        spec.capture = 1 << 20;
        let r = run_blocking(&spec).unwrap();
        assert!(r.exited_with(0));
        assert_eq!(r.stdout.len(), 5000 * 101);

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let cmd = format!(
            "{} --write-pid {} --fork-child --hang; true",
            testutil::testproc().display(),
            pidfile.display()
        );
        let r = run_blocking(&sh(&cmd, Duration::from_secs(1))).unwrap();
        assert_eq!(r.end, ShellEnd::TimedOut);
        for file in ["pid", "pid.child"] {
            let pid: u32 = std::fs::read_to_string(dir.path().join(file))
                .unwrap()
                .parse()
                .unwrap();
            let fd = PidFd::open(pid);
            if let Ok(fd) = fd {
                assert!(fd.wait_exited_blocking(Some(TIMEOUT)).unwrap());
            }
        }
    }
}
