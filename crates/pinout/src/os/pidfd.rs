//! Pidfds: waiting for, reaping and signalling a process without ever
//! naming it by a pid that could have been recycled (P-10a, S-1).
//!
//! [`PidFd`] is the descriptor with its raw operations. [`Process`] wraps
//! the pidfd of a **child** for async use: any number of tasks can wait for
//! the exit, exactly one `waitid` reaps it, and signals to the child's
//! process group are only sent while the child is known to be unreaped.

use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;

use super::sys::{self, PollIn, cvt};

/// SIGTERM.
pub const SIGTERM: i32 = libc::SIGTERM;
/// SIGKILL.
pub const SIGKILL: i32 = libc::SIGKILL;

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitStatus {
    /// It exited with this status.
    Exited(i32),
    /// A signal killed it.
    Signaled {
        /// The signal.
        signal: i32,
        /// It left a core dump.
        core_dumped: bool,
    },
}

impl ExitStatus {
    /// True for exit status 0.
    #[must_use]
    pub const fn success(self) -> bool {
        matches!(self, Self::Exited(0))
    }

    /// The exit status, unless a signal killed the process.
    #[must_use]
    pub const fn code(self) -> Option<i32> {
        match self {
            Self::Exited(c) => Some(c),
            Self::Signaled { .. } => None,
        }
    }

    /// The signal that killed the process, if one did.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub const fn signal(self) -> Option<i32> {
        match self {
            Self::Exited(_) => None,
            Self::Signaled { signal, .. } => Some(signal),
        }
    }
}

impl fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exited(c) => write!(f, "exit status {c}"),
            Self::Signaled {
                signal,
                core_dumped,
            } => {
                f.write_str("killed by ")?;
                pinout_core::event::write_signal(f, *signal, *core_dumped)
            }
        }
    }
}

/// Whether a signal reached anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The signal was sent.
    Sent,
    /// The process had already exited; nothing was signalled.
    Gone,
}

/// A pidfd: a descriptor that names one process for as long as it is open,
/// whatever happens to the pid number.
#[derive(Debug)]
pub struct PidFd {
    fd: OwnedFd,
    pid: u32,
}

impl PidFd {
    /// Opens a pidfd for `pid`.
    ///
    /// The descriptor names whichever process has the pid at the time of
    /// the call. For a child that has not been reaped that is certain to be
    /// the child; for any other process the caller must check afterwards
    /// that it is the one meant (see [`crate::clean`]).
    pub fn open(pid: u32) -> io::Result<Self> {
        let raw = sys::pid_t(pid).ok_or_else(|| io::Error::from_raw_os_error(libc::ESRCH))?;
        // SAFETY: plain system call on integers; flags 0. The result is a
        // new descriptor (close-on-exec) or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0) };
        let fd = RawFd::try_from(fd).map_err(|_| io::Error::from_raw_os_error(libc::EBADF))?;
        cvt(fd)?;
        Ok(Self {
            // SAFETY: `fd` was just returned by pidfd_open and is owned by
            // nothing else.
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            pid,
        })
    }

    /// The pid the descriptor was opened for.
    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    /// Sends `signal` to the process, and only to it (`pidfd_send_signal`).
    /// Signal 0 only checks that the process still exists; a zombie counts.
    pub fn send_signal(&self, signal: i32) -> io::Result<Delivery> {
        // SAFETY: the descriptor is open; a null siginfo asks the kernel to
        // build the default one, as kill(2) does.
        let r = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if r == -1 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ESRCH) {
                Ok(Delivery::Gone)
            } else {
                Err(e)
            };
        }
        Ok(Delivery::Sent)
    }

    /// Sends `signal` to the process group led by this process, after
    /// checking through the descriptor that the process still exists and
    /// still leads a group of its own. If it leads no group, only the
    /// process is signalled.
    ///
    /// The check and the `killpg` are two calls. For a **child** the gap is
    /// harmless as long as the caller does not reap it in between, because
    /// an unreaped leader keeps its pid, and so its pgid, reserved;
    /// [`Process::signal_group`] holds a lock that guarantees that. For a
    /// foreign process the gap is real but is as small as it can be made.
    pub fn signal_group_while_unreaped(&self, signal: i32) -> io::Result<Delivery> {
        if self.send_signal(0)? == Delivery::Gone {
            return Ok(Delivery::Gone);
        }
        match sys::getpgid(self.pid) {
            Ok(pgid) if pgid == self.pid => {}
            Ok(_) => return self.send_signal(signal),
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(Delivery::Gone),
            Err(e) => return Err(e),
        }
        match sys::killpg(self.pid, signal) {
            Ok(()) => Ok(Delivery::Sent),
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(Delivery::Gone),
            Err(e) => Err(e),
        }
    }

    /// Waits, blocking the thread, until the process has exited or
    /// `timeout` has passed (`None`: for ever). Returns `true` if it has
    /// exited. It is not reaped.
    pub fn wait_exited_blocking(&self, timeout: Option<Duration>) -> io::Result<bool> {
        let deadline = timeout.map(|t| std::time::Instant::now().checked_add(t));
        loop {
            let left = match deadline {
                None | Some(None) => None,
                Some(Some(d)) => Some(d.saturating_duration_since(std::time::Instant::now())),
            };
            let mut fds = [PollIn {
                fd: Some(self.fd.as_fd()),
                ready: false,
            }];
            if sys::poll_in(&mut fds, left)? > 0 {
                return Ok(true);
            }
            if left.is_some_and(|l| l.is_zero()) {
                return Ok(false);
            }
        }
    }

    /// Reaps the process if it has exited (`waitid(P_PIDFD, WNOHANG)`).
    /// Only a child can be reaped, and only once: afterwards its pid is
    /// free for reuse.
    pub fn try_reap(&self) -> io::Result<Option<ExitStatus>> {
        let id = libc::id_t::try_from(self.fd.as_raw_fd())
            .map_err(|_| io::Error::from_raw_os_error(libc::EBADF))?;
        // SAFETY: an all-zero siginfo_t is a valid value for waitid to fill.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid out-pointer and the descriptor is open.
        cvt(unsafe {
            libc::waitid(
                libc::P_PIDFD,
                id,
                &raw mut info,
                libc::WEXITED | libc::WNOHANG,
            )
        })?;
        // SAFETY: waitid succeeded, so it filled the SIGCHLD fields; with
        // WNOHANG and nothing to report, si_pid stays 0.
        let (pid, status) = unsafe { (info.si_pid(), info.si_status()) };
        if pid == 0 {
            return Ok(None);
        }
        Ok(Some(match info.si_code {
            libc::CLD_EXITED => ExitStatus::Exited(status),
            code => ExitStatus::Signaled {
                signal: status,
                core_dumped: code == libc::CLD_DUMPED,
            },
        }))
    }
}

impl AsFd for PidFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl AsRawFd for PidFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// A child process, watched through its pidfd.
///
/// Share it in an `Arc`: an exit watcher calls [`Process::wait`], stop and
/// start tasks call [`Process::wait_for`], [`Process::signal`] and
/// [`Process::signal_group`]. Whoever notices the exit first reaps the
/// child; everyone sees the same status.
///
/// Dropping a `Process` neither signals nor reaps the child.
#[derive(Debug)]
pub struct Process {
    fd: AsyncFd<PidFd>,
    /// `Some` once reaped. Held while signalling the group, so a group
    /// signal can never follow the reap (P-10a).
    reaped: Mutex<Option<ExitStatus>>,
    exited: watch::Sender<Option<ExitStatus>>,
}

impl Process {
    /// Registers a child's pidfd with the tokio reactor. Must be called
    /// inside a runtime.
    pub fn new(pidfd: PidFd) -> io::Result<Self> {
        // SAFETY: `PidFd` owns its descriptor: it stays open, and
        // `as_raw_fd` returns the same number, until the `AsyncFd` (and with
        // it the `PidFd`) is dropped.
        let fd = unsafe { AsyncFd::register_with_interest(pidfd, Interest::READABLE) }?;
        Ok(Self {
            fd,
            reaped: Mutex::new(None),
            exited: watch::Sender::new(None),
        })
    }

    fn state(&self) -> MutexGuard<'_, Option<ExitStatus>> {
        self.reaped.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The child's pid. Once [`Process::exit_status`] is `Some` the number
    /// may belong to another process.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn pid(&self) -> u32 {
        self.fd.get_ref().pid()
    }

    /// The exit status, once the child has been reaped.
    #[must_use]
    pub fn exit_status(&self) -> Option<ExitStatus> {
        *self.state()
    }

    /// A channel that changes to `Some(status)` when the child is reaped.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn subscribe(&self) -> watch::Receiver<Option<ExitStatus>> {
        self.exited.subscribe()
    }

    fn reap(&self) -> io::Result<Option<ExitStatus>> {
        let mut state = self.state();
        if state.is_none() {
            *state = self.fd.get_ref().try_reap()?;
            if state.is_some() {
                self.exited.send_replace(*state);
            }
        }
        Ok(*state)
    }

    /// Waits for the child to exit and reaps it. Cancel-safe, and callable
    /// from any number of tasks.
    pub async fn wait(&self) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.exit_status() {
                return Ok(status);
            }
            let mut ready = self.fd.readable().await?;
            if let Some(status) = self.reap()? {
                return Ok(status);
            }
            ready.clear_ready();
        }
    }

    /// Waits up to `timeout` for the child to exit. `None` means it was
    /// still running when the time ran out.
    pub async fn wait_for(&self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
        match tokio::time::timeout(timeout, self.wait()).await {
            Ok(status) => status.map(Some),
            Err(_) => Ok(None),
        }
    }

    /// Sends `signal` to the child alone, through the pidfd.
    pub fn signal(&self, signal: i32) -> io::Result<Delivery> {
        let state = self.state();
        if state.is_some() {
            return Ok(Delivery::Gone);
        }
        self.fd.get_ref().send_signal(signal)
    }

    /// Sends `signal` to the child's process group (P-14).
    ///
    /// The group is named by the child's pid, which is only certain to be
    /// the child's while the child is unreaped. The reap takes the same
    /// lock as this call, so once the child has been reaped no group signal
    /// is sent, and until then the pgid cannot have been recycled.
    pub fn signal_group(&self, signal: i32) -> io::Result<Delivery> {
        let state = self.state();
        if state.is_some() {
            return Ok(Delivery::Gone);
        }
        self.fd.get_ref().signal_group_while_unreaped(signal)
    }

    /// [`Process::signal_group`] if `group`, else [`Process::signal`].
    pub fn send(&self, signal: i32, group: bool) -> io::Result<Delivery> {
        if group {
            self.signal_group(signal)
        } else {
            self.signal(signal)
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arithmetic_side_effects, reason = "test code")]
    use std::sync::Arc;

    use super::*;
    use crate::os::spawn::{SpawnSpec, Stdio, spawn};
    use crate::testutil::{self, TIMEOUT};

    /// verifies: O-5; spec: §12.5
    ///
    /// The core's signal names match the C library's numbers on this
    /// platform.
    #[test]
    fn signal_names_match_the_platform() {
        let signals = [
            (libc::SIGHUP, "SIGHUP"),
            (libc::SIGINT, "SIGINT"),
            (libc::SIGQUIT, "SIGQUIT"),
            (libc::SIGILL, "SIGILL"),
            (libc::SIGTRAP, "SIGTRAP"),
            (libc::SIGABRT, "SIGABRT"),
            (libc::SIGBUS, "SIGBUS"),
            (libc::SIGFPE, "SIGFPE"),
            (libc::SIGKILL, "SIGKILL"),
            (libc::SIGUSR1, "SIGUSR1"),
            (libc::SIGSEGV, "SIGSEGV"),
            (libc::SIGUSR2, "SIGUSR2"),
            (libc::SIGPIPE, "SIGPIPE"),
            (libc::SIGALRM, "SIGALRM"),
            (libc::SIGTERM, "SIGTERM"),
            (libc::SIGSTKFLT, "SIGSTKFLT"),
            (libc::SIGCHLD, "SIGCHLD"),
            (libc::SIGCONT, "SIGCONT"),
            (libc::SIGSTOP, "SIGSTOP"),
            (libc::SIGTSTP, "SIGTSTP"),
            (libc::SIGTTIN, "SIGTTIN"),
            (libc::SIGTTOU, "SIGTTOU"),
            (libc::SIGURG, "SIGURG"),
            (libc::SIGXCPU, "SIGXCPU"),
            (libc::SIGXFSZ, "SIGXFSZ"),
            (libc::SIGVTALRM, "SIGVTALRM"),
            (libc::SIGPROF, "SIGPROF"),
            (libc::SIGWINCH, "SIGWINCH"),
            (libc::SIGIO, "SIGIO"),
            (libc::SIGPWR, "SIGPWR"),
            (libc::SIGSYS, "SIGSYS"),
        ];
        for (number, name) in signals {
            assert_eq!(pinout_core::event::signal_name(number), Some(name));
        }
        assert_eq!(pinout_core::event::signal_name(libc::SIGRTMIN()), None);
    }

    fn sleeper() -> Process {
        let s = spawn(SpawnSpec::command(["/bin/sleep", "600"])).unwrap();
        Process::new(s.pidfd).unwrap()
    }

    /// verifies: S-1, NF-3; spec: §1.3
    #[tokio::test]
    async fn exit_status_is_decoded() {
        let s = spawn(SpawnSpec::command(["/bin/sh", "-c", "exit 7"])).unwrap();
        let p = Process::new(s.pidfd).unwrap();
        assert_eq!(p.wait().await.unwrap(), ExitStatus::Exited(7));
        // A second wait returns the same status without touching the pid.
        assert_eq!(p.wait().await.unwrap(), ExitStatus::Exited(7));
        assert_eq!(p.exit_status(), Some(ExitStatus::Exited(7)));
    }

    /// verifies: S-1; spec: §7.4
    #[tokio::test]
    async fn signal_and_core_flag_are_decoded() {
        let p = sleeper();
        assert_eq!(p.signal(SIGTERM).unwrap(), Delivery::Sent);
        let st = tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            st,
            ExitStatus::Signaled {
                signal: SIGTERM,
                core_dumped: false
            }
        );
        assert_eq!(st.signal(), Some(SIGTERM));
        assert!(!st.success());
    }

    /// verifies: S-1; spec: §1.3
    #[tokio::test]
    async fn many_waiters_one_reap() {
        let p = Arc::new(sleeper());
        let mut rx = p.subscribe();
        let waiters: Vec<_> = (0..8)
            .map(|_| {
                let p = Arc::clone(&p);
                tokio::spawn(async move { p.wait().await.unwrap() })
            })
            .collect();
        assert_eq!(p.wait_for(Duration::from_millis(20)).await.unwrap(), None);
        p.signal(SIGKILL).unwrap();
        for w in waiters {
            let st = tokio::time::timeout(TIMEOUT, w).await.unwrap().unwrap();
            assert_eq!(st.signal(), Some(SIGKILL));
        }
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().and_then(ExitStatus::signal), Some(SIGKILL));
    }

    /// verifies: P-10a; spec: §7.5
    #[tokio::test]
    async fn nothing_is_signalled_after_the_reap() {
        let p = sleeper();
        let pid = p.pid();
        p.signal(SIGKILL).unwrap();
        tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
        // The pid is now free for reuse; neither form may signal it. This
        // is decided by the reaped flag, before any system call.
        assert_eq!(p.signal(SIGKILL).unwrap(), Delivery::Gone);
        assert_eq!(p.signal_group(SIGKILL).unwrap(), Delivery::Gone);
        assert_eq!(p.send(SIGTERM, true).unwrap(), Delivery::Gone);
        assert!(!testutil::alive(pid));
    }

    /// verifies: P-10a; spec: §7.5
    ///
    /// A pidfd keeps naming the process it was opened for. After that
    /// process is gone, a signal through the pidfd reports `Gone` and
    /// reaches nothing, even while another process is running.
    #[tokio::test]
    async fn a_stale_pidfd_signals_no_one() {
        let s = spawn(SpawnSpec::command(["/bin/sh", "-c", "exit 0"])).unwrap();
        let stale = PidFd::open(s.pid).unwrap();
        let p = Process::new(s.pidfd).unwrap();
        p.wait().await.unwrap();
        let bystander = sleeper();
        assert_eq!(stale.send_signal(SIGKILL).unwrap(), Delivery::Gone);
        assert_eq!(
            stale.signal_group_while_unreaped(SIGKILL).unwrap(),
            Delivery::Gone
        );
        assert_eq!(
            bystander.wait_for(Duration::from_millis(50)).await.unwrap(),
            None
        );
        bystander.signal(SIGKILL).unwrap();
        bystander.wait().await.unwrap();
    }

    /// verifies: P-14; spec: §7.5
    ///
    /// The group signal reaches a `sh -c` wrapper's child and a forked
    /// grandchild, including after the leader itself has exited but has not
    /// been reaped yet.
    #[tokio::test]
    async fn group_signal_reaches_wrapper_and_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        // sh stays as the wrapper (two commands, so it cannot exec).
        let cmd = format!(
            "{} --write-pid {} --fork-child --hang; true",
            testutil::testproc().display(),
            pidfile.display()
        );
        let mut spec = SpawnSpec::command(["/bin/sh", "-c", cmd.as_str()]);
        spec.stdout = Stdio::Null;
        let s = spawn(spec).unwrap();
        let p = Process::new(s.pidfd).unwrap();
        let inner = testutil::wait_pid_file(&pidfile).await;
        let grandchild = testutil::wait_pid_file(&dir.path().join("pid.child")).await;
        assert_ne!(inner, p.pid());
        assert!(testutil::alive(inner) && testutil::alive(grandchild));

        assert_eq!(p.signal_group(SIGKILL).unwrap(), Delivery::Sent);
        let st = tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st.signal(), Some(SIGKILL));
        testutil::wait_gone(inner).await;
        testutil::wait_gone(grandchild).await;
    }

    /// verifies: P-14, P-10a; spec: §7.5
    #[tokio::test]
    async fn group_signal_works_while_the_leader_is_a_zombie() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        // The leader forks a child and exits at once.
        let mut spec = SpawnSpec::command([
            testutil::testproc().to_str().unwrap(),
            "--write-pid",
            pidfile.to_str().unwrap(),
            "--fork-child",
        ]);
        spec.stdout = Stdio::Null;
        let s = spawn(spec).unwrap();
        let grandchild = testutil::wait_pid_file(&dir.path().join("pid.child")).await;
        // Wait for the leader to exit, without reaping it.
        let pidfd = s.pidfd;
        let pidfd = tokio::task::spawn_blocking(move || {
            assert!(pidfd.wait_exited_blocking(Some(TIMEOUT)).unwrap());
            pidfd
        })
        .await
        .unwrap();
        let p = Process::new(pidfd).unwrap();
        assert!(testutil::alive(grandchild));
        assert_eq!(p.signal_group(SIGKILL).unwrap(), Delivery::Sent);
        testutil::wait_gone(grandchild).await;
        assert_eq!(p.wait().await.unwrap(), ExitStatus::Exited(0));
        assert_eq!(p.signal_group(SIGKILL).unwrap(), Delivery::Gone);
    }
}
