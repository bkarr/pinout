//! Starting a child process (spec §7.2, DESIGN §7.4).
//!
//! Children are started with `std::process::Command`, never with
//! `tokio::process`: tokio reaps its children by itself, and pinout must be
//! the one that decides when a process-group leader is reaped (P-10a).
//! `std::process::Child` does not reap when dropped, so [`spawn`] hands
//! back a pidfd and lets the caller decide.
//!
//! # The death signal and threads
//!
//! `PR_SET_PDEATHSIG` fires when the **thread** that created the child
//! ends, not only when the whole of pinout dies. Call [`spawn`] with a
//! death signal only from a thread that lives as long as pinout does: the
//! main thread or a runtime worker, never a `spawn_blocking` thread, which
//! is retired when idle.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command};

use pinout_core::model::StdinMode;
use pinout_core::plan::{LaunchPlan, LimitsPlan, OutputPlan};

use super::pidfd::PidFd;
use super::sys::{self, RawResource, Resource, cvt};

/// Where a standard stream of the child goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stdio {
    /// A pipe whose other end [`spawn`] returns.
    #[default]
    Pipe,
    /// `/dev/null`.
    Null,
    /// pinout's own descriptor.
    Inherit,
}

impl Stdio {
    fn to_std(self) -> std::process::Stdio {
        match self {
            Self::Pipe => std::process::Stdio::piped(),
            Self::Null => std::process::Stdio::null(),
            Self::Inherit => std::process::Stdio::inherit(),
        }
    }
}

/// The child's environment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Env {
    /// pinout's environment plus these variables.
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    Inherit(Vec<(OsString, OsString)>),
    /// Exactly these variables.
    Exact(Vec<(OsString, OsString)>),
    /// pinout's environment, unchanged.
    #[default]
    Same,
}

/// A descriptor the child inherits at a fixed number (MP-1).
#[derive(Debug)]
pub struct ExtraFd {
    /// pinout's descriptor; closed in pinout once the child has it.
    pub fd: OwnedFd,
    /// The number it has in the child, above 2. Close-on-exec is cleared on
    /// the child's copy.
    pub target: RawFd,
}

/// Everything [`spawn`] needs to start one process.
#[derive(Debug, Default)]
pub struct SpawnSpec {
    /// The command line; `argv[0]` is the program unless `exe` is set.
    pub argv: Vec<OsString>,
    /// The file to execute, if already resolved. Otherwise `argv[0]` is
    /// used: a name with `/` relative to `cwd`, a bare name searched for on
    /// the child's `PATH`.
    pub exe: Option<PathBuf>,
    /// Working directory; `None` keeps pinout's.
    pub cwd: Option<PathBuf>,
    /// Environment.
    pub env: Env,
    /// stdin. With [`Stdio::Pipe`], pinout keeps the write end; dropping it
    /// is end-of-file for the child (P-13).
    pub stdin: Stdio,
    /// stdout.
    pub stdout: Stdio,
    /// stderr.
    pub stderr: Stdio,
    /// Niceness (P-12).
    pub nice: Option<i32>,
    /// Resource limits (P-12).
    pub limits: LimitsPlan,
    /// Signal the kernel sends the child when pinout dies (P-15).
    pub death_signal: Option<i32>,
    /// An extra inherited descriptor.
    pub extra_fd: Option<ExtraFd>,
}

impl SpawnSpec {
    /// A spec that runs `argv` with every default: pipes for the three
    /// streams, pinout's environment and working directory.
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn command<I, S>(argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self {
            argv: argv.into_iter().map(|s| s.as_ref().to_owned()).collect(),
            ..Self::default()
        }
    }

    /// The spec of one launch of an instance (spec §7.2).
    ///
    /// The plan's environment is complete (`inherit_env` applied, `PINOUT_*`
    /// markers added by the core), so the child gets exactly that.
    /// `output = "log"` and a file path both mean a pipe: the reader on
    /// pinout's side decides where the lines go (§12.2).
    #[must_use]
    pub fn from_launch(plan: &LaunchPlan) -> Self {
        let out = match plan.output {
            OutputPlan::Log | OutputPlan::File(_) => Stdio::Pipe,
            OutputPlan::Null => Stdio::Null,
            OutputPlan::Inherit => Stdio::Inherit,
        };
        Self {
            argv: plan.argv.iter().map(|w| OsString::from(&w.text)).collect(),
            exe: plan.exe.as_ref().map(PathBuf::from),
            cwd: Some(PathBuf::from(&plan.cwd.text)),
            env: Env::Exact(
                plan.env
                    .iter()
                    .map(|e| (OsString::from(&e.name), OsString::from(&e.value.text)))
                    .collect(),
            ),
            stdin: match plan.stdin {
                StdinMode::Pipe => Stdio::Pipe,
                StdinMode::Null => Stdio::Null,
            },
            stdout: out,
            stderr: out,
            nice: plan.nice,
            limits: plan.limits,
            death_signal: plan.death_signal.map(|s| s.number),
            extra_fd: None,
        }
    }

    /// The spec of `shell -c command`, with stdin from `/dev/null`.
    #[must_use]
    pub fn shell(shell: &str, command: &str) -> Self {
        Self {
            argv: vec![shell.into(), "-c".into(), command.into()],
            stdin: Stdio::Null,
            ..Self::default()
        }
    }
}

/// A started child.
#[derive(Debug)]
pub struct Spawned {
    /// Its pid, which is also its process group.
    pub pid: u32,
    /// Its pidfd. The child stays unreaped until someone reaps it through
    /// this (see [`super::pidfd::Process`]).
    pub pidfd: PidFd,
    /// The write end of its stdin, for [`Stdio::Pipe`].
    pub stdin: Option<ChildStdin>,
    /// The read end of its stdout, for [`Stdio::Pipe`].
    pub stdout: Option<ChildStdout>,
    /// The read end of its stderr, for [`Stdio::Pipe`].
    pub stderr: Option<ChildStderr>,
}

/// Why a spawn failed.
#[derive(Debug, thiserror::Error)]
pub enum SpawnError {
    /// The command line is empty.
    #[error("empty command line")]
    Empty,
    /// `fork`, a `pre_exec` step or `exec` failed; the error is the child's
    /// real `errno` (`ENOENT`, `EACCES`, ...).
    #[error("cannot start `{program}`: {source}")]
    Exec {
        /// The program.
        program: String,
        /// The error.
        source: io::Error,
    },
    /// The child started but no pidfd could be opened for it. It has been
    /// killed and reaped.
    #[error("cannot open a pidfd for pid {pid}: {source}")]
    PidFd {
        /// The child's pid.
        pid: u32,
        /// The error.
        source: io::Error,
    },
    /// The extra descriptor could not be set up.
    #[error("cannot pass descriptor {target} to the child: {source}")]
    ExtraFd {
        /// The number asked for.
        target: RawFd,
        /// The error.
        source: io::Error,
    },
}

impl SpawnError {
    /// The underlying OS error, if any.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn os_error(&self) -> Option<i32> {
        match self {
            Self::Empty => None,
            Self::Exec { source, .. }
            | Self::PidFd { source, .. }
            | Self::ExtraFd { source, .. } => source.raw_os_error(),
        }
    }
}

/// What the `pre_exec` hook needs, computed before the fork. Plain
/// integers only: the hook must not allocate.
#[derive(Clone, Copy)]
struct PreExec {
    parent: libc::pid_t,
    nice: Option<libc::c_int>,
    limits: [Option<(RawResource, libc::rlim_t)>; 3],
    death_signal: Option<libc::c_int>,
    extra_fd: Option<(RawFd, RawFd)>,
}

impl PreExec {
    /// Runs in the child between `fork` and `exec`.
    ///
    /// Only async-signal-safe functions are called (`sigprocmask`,
    /// `signal`, `setpriority`, `getrlimit`, `setrlimit`, `prctl`,
    /// `getppid`, `kill`, `_exit`, `dup2`, `fcntl`), and nothing is
    /// allocated: another thread of pinout may have held the allocator's
    /// lock at the moment of the fork. An error is returned as a bare
    /// `errno`, which `std` passes to the parent through its own pipe.
    fn run(self) -> io::Result<()> {
        // Start from a clean signal state (spec §7.2 step 6): nothing
        // blocked, nothing ignored.
        // SAFETY: an all-zero sigset_t is a valid argument to sigemptyset,
        // which initializes it.
        let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
        // SAFETY: `set` is a valid sigset_t; a null old-set is allowed.
        unsafe {
            libc::sigemptyset(&raw mut set);
            libc::sigprocmask(libc::SIG_SETMASK, &raw const set, std::ptr::null_mut());
        }
        for sig in 1..=64 {
            if sig != libc::SIGKILL && sig != libc::SIGSTOP {
                // SAFETY: resetting a disposition to the default is always
                // allowed; invalid numbers fail with EINVAL, ignored here.
                unsafe { libc::signal(sig, libc::SIG_DFL) };
            }
        }
        if let Some(nice) = self.nice {
            // SAFETY: plain system call; `who` 0 is the calling process.
            cvt(unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) })?;
        }
        for (resource, value) in self.limits.into_iter().flatten() {
            sys::set_rlimit_raw(resource, value)?;
        }
        if let Some(sig) = self.death_signal {
            let sig_arg = libc::c_ulong::try_from(sig)
                .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
            // SAFETY: PR_SET_PDEATHSIG takes the signal number as its one
            // argument.
            cvt(unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, sig_arg) })?;
            // If pinout died between the fork and the prctl, no signal will
            // ever come: deliver it now.
            // SAFETY: getppid, getpid, kill and _exit are async-signal-safe
            // and take plain integers.
            unsafe {
                if libc::getppid() != self.parent {
                    libc::kill(libc::getpid(), sig);
                    libc::_exit(127);
                }
            }
        }
        if let Some((from, to)) = self.extra_fd {
            if from == to {
                // SAFETY: `from` is open in the child (inherited); clearing
                // FD_CLOEXEC lets it survive the exec.
                cvt(unsafe { libc::fcntl(from, libc::F_SETFD, 0) })?;
            } else {
                // SAFETY: `from` is open in the child; dup2 makes `to` a
                // copy of it without close-on-exec, replacing a descriptor
                // inherited from pinout (see `occupy_fd`).
                cvt(unsafe { libc::dup2(from, to) })?;
            }
        }
        Ok(())
    }
}

fn limits(plan: LimitsPlan) -> [Option<(RawResource, libc::rlim_t)>; 3] {
    [
        (Resource::Core, plan.core),
        (Resource::Stack, plan.stack),
        (Resource::Nofile, plan.nofile),
    ]
    .map(|(r, l)| l.map(|l| (r.raw(), sys::raw_limit(l))))
}

/// Starts a process in its own process group (P-14) and opens a pidfd for
/// it.
///
/// The call returns once the child has reached `exec`, so a missing or
/// non-executable program is reported here, not as an exit. It does not
/// block for longer than a fork and an exec take, and may be called from
/// an async task.
pub fn spawn(spec: SpawnSpec) -> Result<Spawned, SpawnError> {
    let program: OsString = match (&spec.exe, spec.argv.first()) {
        (_, None) => return Err(SpawnError::Empty),
        (Some(exe), _) => exe.clone().into_os_string(),
        (None, Some(first)) => first.clone(),
    };
    let mut cmd = Command::new(&program);
    if let Some(arg0) = spec.argv.first() {
        cmd.arg0(arg0);
    }
    cmd.args(spec.argv.iter().skip(1));
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    match &spec.env {
        Env::Same => {}
        Env::Inherit(vars) => {
            cmd.envs(vars.iter().map(|(k, v)| (k, v)));
        }
        Env::Exact(vars) => {
            cmd.env_clear();
            cmd.envs(vars.iter().map(|(k, v)| (k, v)));
        }
    }
    cmd.stdin(spec.stdin.to_std())
        .stdout(spec.stdout.to_std())
        .stderr(spec.stderr.to_std())
        .process_group(0);

    let extra_fd = match &spec.extra_fd {
        None => None,
        Some(extra) => {
            let err = |source| SpawnError::ExtraFd {
                target: extra.target,
                source,
            };
            if extra.target <= 2 {
                return Err(err(io::Error::from_raw_os_error(libc::EINVAL)));
            }
            sys::occupy_fd(extra.target).map_err(err)?;
            Some((extra.fd.as_raw_fd(), extra.target))
        }
    };
    let hook = PreExec {
        parent: sys::getpid(),
        nice: spec.nice,
        limits: limits(spec.limits),
        death_signal: spec.death_signal,
        extra_fd,
    };
    // SAFETY: the hook runs in the forked child before exec. It makes only
    // async-signal-safe calls and does not allocate (see `PreExec::run`);
    // everything it uses is `Copy` data captured before the fork.
    unsafe {
        cmd.pre_exec(move || hook.run());
    }

    let mut child = cmd.spawn().map_err(|source| SpawnError::Exec {
        program: program.to_string_lossy().into_owned(),
        source,
    })?;
    let pid = child.id();
    // The child is ours and unreaped, so the pid cannot have been reused.
    let pidfd = match PidFd::open(pid) {
        Ok(fd) => fd,
        Err(source) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SpawnError::PidFd { pid, source });
        }
    };
    Ok(Spawned {
        pid,
        pidfd,
        stdin: child.stdin.take(),
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
    })
    // `child` is dropped here: std neither kills nor reaps on drop, and
    // `spec.extra_fd` closes pinout's copy of the extra descriptor.
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arithmetic_side_effects, reason = "test code")]
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use pinout_core::vars::eval::Limit;

    use super::*;
    use crate::os::pidfd::{ExitStatus, Process, SIGKILL, SIGTERM};
    use crate::testutil::{self, TIMEOUT};

    fn testproc(args: &[&str]) -> SpawnSpec {
        let mut argv = vec![testutil::testproc().to_str().unwrap().to_owned()];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        SpawnSpec::command(argv)
    }

    async fn output_of(spec: SpawnSpec) -> (ExitStatus, String) {
        let mut s = spawn(spec).unwrap();
        let p = Process::new(s.pidfd).unwrap();
        let mut out = s.stdout.take().unwrap();
        drop(s.stdin.take());
        let text = tokio::task::spawn_blocking(move || {
            let mut t = String::new();
            out.read_to_string(&mut t).unwrap();
            t
        });
        let st = tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
        (st, text.await.unwrap())
    }

    /// verifies: P-1, P-14; spec: §7.2
    #[tokio::test]
    async fn child_leads_its_own_process_group() {
        let s = spawn(testproc(&["--hang"])).unwrap();
        assert_eq!(sys::getpgid(s.pid).unwrap(), s.pid);
        assert_ne!(sys::getpgid(std::process::id()).unwrap(), s.pid);
        let p = Process::new(s.pidfd).unwrap();
        p.signal(SIGKILL).unwrap();
        p.wait().await.unwrap();
    }

    /// verifies: P-1; spec: §7.2
    #[tokio::test]
    async fn exec_failure_reports_the_real_errno() {
        let e = spawn(SpawnSpec::command(["/nonexistent/pinout-test-program"])).unwrap_err();
        assert_eq!(e.os_error(), Some(libc::ENOENT));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain");
        std::fs::write(&file, "not a program").unwrap();
        let e = spawn(SpawnSpec::command([file.as_os_str()])).unwrap_err();
        assert_eq!(e.os_error(), Some(libc::EACCES));
        assert!(matches!(
            spawn(SpawnSpec::default()),
            Err(SpawnError::Empty)
        ));
    }

    /// verifies: P-1, P-2; spec: §7.2
    #[tokio::test]
    async fn bare_name_is_found_on_the_childs_path_and_cwd_applies() {
        let dir = tempfile::tempdir().unwrap();
        let mut spec = SpawnSpec::command(["sh", "-c", "pwd"]);
        spec.cwd = Some(dir.path().to_owned());
        spec.env = Env::Exact(vec![("PATH".into(), "/bin:/usr/bin".into())]);
        let (st, out) = output_of(spec).await;
        assert!(st.success());
        assert_eq!(
            std::fs::canonicalize(out.trim()).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
        // With an empty PATH in the child the same name is not found.
        let mut spec = SpawnSpec::command(["sh", "-c", "pwd"]);
        spec.env = Env::Exact(vec![("PATH".into(), "/nonexistent".into())]);
        assert_eq!(spawn(spec).unwrap_err().os_error(), Some(libc::ENOENT));
    }

    /// verifies: P-11, P-11a, P-15a; spec: §7.2
    #[tokio::test]
    async fn exact_environment_is_all_the_child_sees() {
        let mut spec = testproc(&["--print-env"]);
        spec.env = Env::Exact(vec![
            ("PINOUT_INSTANCE".into(), "demo_4242".into()),
            ("PINOUT_GROUP".into(), "server".into()),
            ("PORT".into(), "29001".into()),
        ]);
        let (st, out) = output_of(spec).await;
        assert!(st.success());
        let mut lines: Vec<&str> = out.lines().collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            [
                "PINOUT_GROUP=server",
                "PINOUT_INSTANCE=demo_4242",
                "PORT=29001"
            ]
        );

        let mut spec = testproc(&["--print-env"]);
        spec.env = Env::Inherit(vec![("PINOUT_TEST_EXTRA".into(), "x".into())]);
        let (_, out) = output_of(spec).await;
        assert!(out.lines().any(|l| l == "PINOUT_TEST_EXTRA=x"));
        assert!(out.lines().any(|l| l.starts_with("PATH=")));
    }

    /// verifies: P-1, P-11, P-11a, P-12, P-13, P-15a; spec: §7.2
    ///
    /// From config text to a running process: the core renders the launch
    /// plans, `from_launch` turns each into a spawn, and the helper prints
    /// what it was given.
    #[tokio::test]
    async fn a_launch_plan_from_config_reaches_the_child_intact() {
        const CONFIG: &str = r#"
format = 1

[app]
id = "demo"

[[stage]]
name = "main"
groups = ["all", "none", "some"]

[process.all]
instances   = 1
working_dir = "/"
exec        = "TESTPROC"
args        = "--print-env --print-limits"
env         = { PORT = "2900${pinout.instance}", GREETING = "hello world" }
nice        = 3
limits      = { nofile = 77, core = 0 }

[process.none]
instances   = 1
working_dir = "/"
exec        = "TESTPROC"
args        = "--print-env --echo-stdin-eof"
inherit_env = "none"
stdin       = "null"

[process.some]
instances   = 1
working_dir = "/"
exec        = "TESTPROC"
args        = "--print-env"
inherit_env = ["KEEP_ME", "PFX_*"]
"#;
        let config = CONFIG.replace("TESTPROC", testutil::testproc().to_str().unwrap());
        let mut host = pinout_core::host::FakeHost::new();
        host.everything_exists = true;
        for (k, v) in [
            ("KEEP_ME", "1"),
            ("PFX_A", "a"),
            ("PFX_B", "b"),
            ("DROP_ME", "x"),
        ] {
            host.env.insert(k.to_owned(), v.to_owned());
        }
        let outcome = pinout_core::validate(
            &pinout_core::Input {
                config_name: "app.toml",
                config_text: &config,
                cli_vars: &[],
                options: pinout_core::Options {
                    run_shell: false,
                    check_owned: false,
                },
                overlay: None,
            },
            &host,
        );
        let problems = outcome.diags.render_plain(&outcome.sources);
        assert_eq!(outcome.diags.error_count(), 0, "{problems}");
        let resolved = outcome.resolved.unwrap();
        assert_eq!(resolved.groups.len(), 3, "{problems}");
        let mut seen = std::collections::BTreeMap::new();
        for group in &resolved.groups {
            let plan = &group.slots[0];
            let spec = SpawnSpec::from_launch(plan);
            // `null` stdin gives the child end-of-file at once, so the
            // group that waits for it exits by itself.
            assert_eq!(spec.stdin == Stdio::Null, plan.group_name == "none");
            let (st, out) = output_of(spec).await;
            assert!(st.success(), "{}: {out}", plan.group_name);
            let lines: Vec<String> = out.lines().map(str::to_owned).collect();
            seen.insert(plan.group_name.clone(), lines);
        }
        let has = |group: &str, line: &str| seen[group].iter().any(|l| l == line);
        let names = |group: &str| -> Vec<String> {
            let mut n: Vec<String> = seen[group]
                .iter()
                .filter_map(|l| l.split_once('='))
                .map(|(k, _)| k.to_owned())
                .filter(|k| !["nice", "core", "stack", "nofile"].contains(&k.as_str()))
                .collect();
            n.sort();
            n
        };
        // The markers are always there (P-15a), whatever is inherited.
        for group in ["all", "none", "some"] {
            assert!(has(group, "PINOUT_INSTANCE=demo_4242"), "{:?}", seen[group]);
            assert!(has(group, "PINOUT_APP=demo"));
            assert!(has(group, &format!("PINOUT_GROUP={group}")));
            assert!(has(group, "PINOUT_INDEX=0"));
        }
        // all: pinout's whole environment plus the group's own (P-11).
        assert!(has("all", "PORT=29000") && has("all", "GREETING=hello world"));
        assert!(
            has("all", "DROP_ME=x") && has("all", "KEEP_ME=1") && has("all", "HOME=/home/test")
        );
        // ... and its limits and niceness (P-12).
        assert!(has("all", "nice=3") && has("all", "nofile=77") && has("all", "core=0"));
        // none: only the minimal set that exists, and the markers (P-11a).
        assert_eq!(
            names("none"),
            [
                "HOME",
                "PATH",
                "PINOUT_APP",
                "PINOUT_GROUP",
                "PINOUT_INDEX",
                "PINOUT_INSTANCE"
            ]
        );
        assert!(has("none", "stdin-eof"));
        // a list: names and prefixes.
        assert_eq!(
            names("some"),
            [
                "KEEP_ME",
                "PFX_A",
                "PFX_B",
                "PINOUT_APP",
                "PINOUT_GROUP",
                "PINOUT_INDEX",
                "PINOUT_INSTANCE"
            ]
        );
    }

    /// verifies: P-12; spec: §7.2
    #[tokio::test]
    async fn limits_and_nice_are_applied_before_exec() {
        let mut spec = testproc(&["--print-limits"]);
        spec.nice = Some(7);
        spec.limits = LimitsPlan {
            core: Some(Limit::Value(0)),
            stack: Some(Limit::Value(4 * 1024 * 1024)),
            nofile: Some(Limit::Value(123)),
        };
        let (st, out) = output_of(spec).await;
        assert!(st.success(), "{out}");
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines.contains(&"nice=7"), "{out}");
        assert!(lines.contains(&"core=0"), "{out}");
        assert!(lines.contains(&"stack=4194304"), "{out}");
        assert!(lines.contains(&"nofile=123"), "{out}");
        // pinout's own limit is untouched.
        assert_ne!(
            sys::get_rlimit(Resource::Nofile).unwrap(),
            Limit::Value(123)
        );
    }

    /// verifies: P-12; spec: §7.2
    #[tokio::test]
    async fn a_limit_that_cannot_be_set_fails_the_spawn() {
        // A negative niceness needs privilege.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let mut spec = testproc(&["--print-limits"]);
        spec.nice = Some(-5);
        let e = spawn(spec).unwrap_err();
        assert!(matches!(e.os_error(), Some(libc::EACCES | libc::EPERM)));
    }

    /// verifies: P-13; spec: §7.2
    #[tokio::test]
    async fn dropping_stdin_is_end_of_file_for_the_child() {
        let mut s = spawn(testproc(&["--echo-stdin-eof", "--exit-code", "9"])).unwrap();
        let p = Process::new(s.pidfd).unwrap();
        let mut stdin = s.stdin.take().unwrap();
        stdin.write_all(b"still here\n").unwrap();
        // Holding the pipe open keeps the child running.
        assert_eq!(p.wait_for(Duration::from_millis(50)).await.unwrap(), None);
        drop(stdin);
        let st = tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st, ExitStatus::Exited(9));
    }

    /// verifies: P-13; spec: §7.2
    #[tokio::test]
    async fn null_stdin_reads_end_of_file_at_once() {
        let mut spec = testproc(&["--echo-stdin-eof"]);
        spec.stdin = Stdio::Null;
        let s = spawn(spec).unwrap();
        assert!(s.stdin.is_none());
        let p = Process::new(s.pidfd).unwrap();
        let st = tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(st.success());
    }

    /// verifies: P-15; spec: §7.2
    ///
    /// The kernel sends the death signal when the thread that spawned the
    /// child ends, which is how pinout's death looks to the child.
    #[tokio::test]
    async fn death_signal_arrives_when_the_parent_thread_dies() {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let parent = std::thread::spawn(move || {
            let mut spec = testproc(&["--hang"]);
            spec.death_signal = Some(SIGTERM);
            spec.stdin = Stdio::Null;
            spec.stdout = Stdio::Null;
            spec.stderr = Stdio::Null;
            tx.send(spawn(spec).unwrap()).unwrap();
            // Stay alive until the test has seen the child running.
            let _ = wait.recv();
        });
        let s = rx.await.unwrap();
        let p = Process::new(s.pidfd).unwrap();
        assert_eq!(p.wait_for(Duration::from_millis(50)).await.unwrap(), None);
        go.send(()).unwrap();
        parent.join().unwrap();
        let st = tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st.signal(), Some(SIGTERM));
    }

    /// verifies: P-15; spec: §7.2
    #[tokio::test]
    async fn without_a_death_signal_the_child_outlives_its_parent_thread() {
        let s = std::thread::spawn(|| {
            let mut spec = testproc(&["--hang"]);
            spec.stdin = Stdio::Null;
            spec.stdout = Stdio::Null;
            spawn(spec).unwrap()
        })
        .join()
        .unwrap();
        let p = Process::new(s.pidfd).unwrap();
        assert_eq!(p.wait_for(Duration::from_millis(100)).await.unwrap(), None);
        p.signal(SIGKILL).unwrap();
        p.wait().await.unwrap();
    }

    /// verifies: MP-1; spec: §7.2
    #[tokio::test]
    async fn extra_descriptor_arrives_at_its_fixed_number() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut spec = SpawnSpec::command(["/bin/sh", "-c", "echo hello >&3; cat <&3 >/dev/null"]);
        spec.stdout = Stdio::Null;
        spec.extra_fd = Some(ExtraFd {
            fd: theirs.into(),
            target: 3,
        });
        let s = spawn(spec).unwrap();
        let p = Process::new(s.pidfd).unwrap();
        let mut ours = ours;
        let mut buf = [0u8; 6];
        ours.set_read_timeout(Some(TIMEOUT)).unwrap();
        ours.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello\n");
        // Closing pinout's end is end-of-file for the child (MP-1).
        drop(ours);
        let st = tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(st.success());
    }

    /// verifies: P-1; spec: §7.2
    #[tokio::test]
    async fn ignored_signals_are_reset_in_the_child() {
        // The test harness (like pinout) ignores SIGPIPE. The child must
        // start with the default disposition, so the signal kills it.
        let (st, out) = output_of(SpawnSpec::command([
            "/bin/sh",
            "-c",
            "kill -PIPE $$; echo survived",
        ]))
        .await;
        assert_eq!(st.signal(), Some(libc::SIGPIPE), "{out}");
    }

    /// verifies: NF-2; spec: §7.2
    ///
    /// Spawns many children while other threads allocate, to expose a
    /// `pre_exec` hook that allocates or takes a lock (TESTING §9.3).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_is_safe_next_to_allocating_threads() {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let noise: Vec<_> = (0..4)
            .map(|_| {
                let stop = std::sync::Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let v: Vec<String> = (0..64).map(|i| format!("noise {i}")).collect();
                        std::hint::black_box(v);
                    }
                })
            })
            .collect();
        for _ in 0..200 {
            let mut spec = SpawnSpec::command(["/bin/true"]);
            spec.stdin = Stdio::Null;
            spec.stdout = Stdio::Null;
            spec.stderr = Stdio::Null;
            spec.nice = Some(1);
            spec.limits.nofile = Some(Limit::Value(64));
            let s = spawn(spec).unwrap();
            let p = Process::new(s.pidfd).unwrap();
            let st = tokio::time::timeout(TIMEOUT, p.wait())
                .await
                .unwrap()
                .unwrap();
            assert!(st.success());
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for n in noise {
            n.join().unwrap();
        }
    }
}
