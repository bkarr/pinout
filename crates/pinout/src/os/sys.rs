//! Small system calls with safe faces.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use pinout_core::vars::eval::Limit;

/// Turns a `-1` return into the current `errno`.
pub(super) fn cvt(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// pinout's own pid as the C type.
#[must_use]
pub fn getpid() -> libc::pid_t {
    // SAFETY: getpid has no preconditions and cannot fail.
    unsafe { libc::getpid() }
}

/// A pid as the C type; `None` if it cannot be a real pid.
#[must_use]
pub fn pid_t(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|p| *p > 0)
}

/// Takes an exclusive `flock` on `file`, waiting for it; dropping or
/// closing the file releases it. (`File::lock` needs Rust 1.89; the
/// minimum is 1.85.)
pub fn flock_exclusive(file: &std::fs::File) -> io::Result<()> {
    loop {
        // SAFETY: the descriptor is open for the call, borrowed from `file`.
        let r = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if r == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// True if a process (or zombie) with this pid exists: `kill(pid, 0)`
/// succeeds or is refused for lack of permission (spec §14.2).
#[must_use]
pub fn pid_exists(pid: u32) -> bool {
    let Some(pid) = pid_t(pid) else { return false };
    // SAFETY: signal 0 delivers nothing; the call only checks the pid.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Sends `signal` to the process group `pgid`.
///
/// This is the raw call. It is only correct while the caller knows that
/// `pgid` still names the group it means: for a child, while its leader is
/// unreaped ([`super::pidfd::Process::signal_group`] enforces that); for a
/// foreign process, right after checking the leader through a pidfd.
/// Groups 0 and 1 and pinout's own group are refused.
pub fn killpg(pgid: u32, signal: i32) -> io::Result<()> {
    let pgid = pid_t(pgid)
        .filter(|p| *p > 1)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: getpgrp has no preconditions and cannot fail.
    if pgid == unsafe { libc::getpgrp() } {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    // SAFETY: plain system call on integers.
    cvt(unsafe { libc::killpg(pgid, signal) }).map(drop)
}

/// The process group of `pid`.
pub fn getpgid(pid: u32) -> io::Result<u32> {
    let pid = pid_t(pid).ok_or_else(|| io::Error::from_raw_os_error(libc::ESRCH))?;
    // SAFETY: plain system call on an integer.
    let pgid = cvt(unsafe { libc::getpgid(pid) })?;
    u32::try_from(pgid).map_err(|_| io::Error::from_raw_os_error(libc::ESRCH))
}

/// Free bytes available to unprivileged users on the filesystem holding
/// `path` (SO-7a).
#[must_use]
pub fn fs_free(path: &Path) -> Option<u64> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: an all-zero statvfs is a valid value for the call to fill.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is NUL-terminated and `st` is a valid out-pointer.
    cvt(unsafe { libc::statvfs(c.as_ptr(), &raw mut st) }).ok()?;
    st.f_bavail.checked_mul(st.f_frsize)
}

/// A resource that `[app.limits]` and a group's `limits` can set (P-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    /// Core dump size.
    Core,
    /// Stack size.
    Stack,
    /// Open files.
    Nofile,
}

/// The integer type `getrlimit` and `setrlimit` take for a resource:
/// glibc declares an enumeration for it, other C libraries a plain `int`.
#[cfg(target_env = "gnu")]
pub(super) type RawResource = libc::__rlimit_resource_t;
/// The integer type `getrlimit` and `setrlimit` take for a resource.
#[cfg(not(target_env = "gnu"))]
pub(super) type RawResource = libc::c_int;

impl Resource {
    pub(super) const fn raw(self) -> RawResource {
        match self {
            Self::Core => libc::RLIMIT_CORE,
            Self::Stack => libc::RLIMIT_STACK,
            Self::Nofile => libc::RLIMIT_NOFILE,
        }
    }
}

pub(super) fn raw_limit(limit: Limit) -> libc::rlim_t {
    match limit {
        Limit::Unlimited => libc::RLIM_INFINITY,
        Limit::Value(v) => libc::rlim_t::try_from(v).unwrap_or(libc::RLIM_INFINITY),
    }
}

/// Sets the soft limit of `resource` for the calling process, raising the
/// hard limit only if the soft one would not fit under it. Leaving the hard
/// limit alone lets a group ask for more than `[app.limits]` gave pinout.
///
/// Async-signal-safe: used between `fork` and `exec`.
pub(super) fn set_rlimit_raw(resource: RawResource, want: libc::rlim_t) -> io::Result<()> {
    let mut cur = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `cur` is a valid out-pointer.
    cvt(unsafe { libc::getrlimit(resource, &raw mut cur) })?;
    let new = libc::rlimit {
        rlim_cur: want,
        rlim_max: if want > cur.rlim_max {
            want
        } else {
            cur.rlim_max
        },
    };
    // SAFETY: `new` is a valid rlimit.
    cvt(unsafe { libc::setrlimit(resource, &raw const new) }).map(drop)
}

/// Sets a limit on pinout itself (H-3).
pub fn set_rlimit(resource: Resource, limit: Limit) -> io::Result<()> {
    set_rlimit_raw(resource.raw(), raw_limit(limit))
}

/// The soft limit of `resource` for pinout itself.
#[allow(dead_code, reason = "used by tests and by later milestones")]
pub fn get_rlimit(resource: Resource) -> io::Result<Limit> {
    let mut cur = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `cur` is a valid out-pointer.
    cvt(unsafe { libc::getrlimit(resource.raw(), &raw mut cur) })?;
    Ok(if cur.rlim_cur == libc::RLIM_INFINITY {
        Limit::Unlimited
    } else {
        Limit::Value(cur.rlim_cur)
    })
}

/// Clock ticks per second, the unit of the times in `/proc/<pid>/stat`.
#[must_use]
pub fn clock_ticks() -> u64 {
    // SAFETY: sysconf with a valid name has no preconditions.
    let n = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(n).ok().filter(|n| *n > 0).unwrap_or(100)
}

/// Makes a descriptor non-blocking.
#[allow(dead_code, reason = "used by tests and by later milestones")]
pub fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: `fd` is open for the duration of the borrow.
    let flags = cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) })?;
    // SAFETY: as above; the flags are those just read plus O_NONBLOCK.
    cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) }).map(drop)
}

/// One descriptor to wait on in [`poll_in`].
#[derive(Debug, Clone, Copy)]
pub struct PollIn<'a> {
    /// The descriptor; `None` is skipped.
    pub fd: Option<BorrowedFd<'a>>,
    /// Set by [`poll_in`] if the descriptor is readable, at end of file or
    /// in error.
    pub ready: bool,
}

/// Waits until one of up to four descriptors is readable, or for `timeout`
/// (`None`: for ever). Returns the number that are ready; an interrupted
/// wait returns 0.
pub fn poll_in(fds: &mut [PollIn<'_>], timeout: Option<Duration>) -> io::Result<usize> {
    const MAX: usize = 4;
    let mut raw = [libc::pollfd {
        fd: -1,
        events: 0,
        revents: 0,
    }; MAX];
    if fds.len() > MAX {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    for (r, f) in raw.iter_mut().zip(fds.iter()) {
        if let Some(fd) = f.fd {
            r.fd = fd.as_raw_fd();
            r.events = libc::POLLIN;
        }
    }
    let ms = timeout.map_or(-1, |t| {
        // Round up, so a wait never ends before its deadline.
        let ms = t
            .as_millis()
            .saturating_add(u128::from(t.subsec_nanos() % 1_000_000 != 0));
        libc::c_int::try_from(ms).unwrap_or(libc::c_int::MAX)
    });
    let n = libc::nfds_t::try_from(fds.len()).unwrap_or(0);
    // SAFETY: `raw` holds at least `n` initialized pollfd values.
    let r = unsafe { libc::poll(raw.as_mut_ptr(), n, ms) };
    if r == -1 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::Interrupted {
            Ok(0)
        } else {
            Err(e)
        };
    }
    let mut ready = 0usize;
    for (r, f) in raw.iter().zip(fds.iter_mut()) {
        f.ready = f.fd.is_some() && r.revents != 0;
        if f.ready {
            ready = ready.saturating_add(1);
        }
    }
    Ok(ready)
}

/// Sets environment variables of pinout itself (H-3).
///
/// Changing the environment is unsound while another thread may read it,
/// so this refuses unless the process has exactly one thread. Call it from
/// `main` before the async runtime exists (spec §6.2 step 4).
pub fn set_env_single_threaded<'a>(
    vars: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(), String> {
    match thread_count() {
        Some(1) => {}
        Some(n) => {
            return Err(format!(
                "the environment cannot be changed with {n} threads running"
            ));
        }
        None => return Err("cannot tell whether other threads are running".to_owned()),
    }
    for (name, value) in vars {
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            return Err(format!("`{name}` is not a valid environment variable"));
        }
        // SAFETY: this is the only thread of the process (checked above),
        // so no other thread can be reading the environment.
        unsafe { std::env::set_var(name, value) };
    }
    Ok(())
}

/// Makes pinout ignore SIGPIPE (spec §8.7), so a write to a closed pipe
/// or socket is an error to handle, never a signal that kills pinout.
/// Children get the default disposition back in [`super::spawn`].
pub fn ignore_sigpipe() {
    // SAFETY: SIG_IGN is a valid disposition for SIGPIPE, and setting it
    // touches no memory of this process.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
}

/// Set by SIGTERM and SIGINT once [`watch_termination`] has been called.
static TERMINATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn note_termination(_signal: libc::c_int) {
    // Storing to an atomic is async-signal-safe.
    TERMINATED.store(true, std::sync::atomic::Ordering::Release);
}

/// Makes SIGTERM and SIGINT set a flag instead of ending the process, for
/// the single-threaded modes of the binary that poll it between timed
/// waits (`pinout tee`, spec §10.8). Returns the flag.
pub fn watch_termination() -> &'static std::sync::atomic::AtomicBool {
    let handler = note_termination as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler is an `extern "C"` function that only stores
        // to an atomic, which is async-signal-safe; installing it touches
        // no memory of this process.
        unsafe { libc::signal(signal, handler) };
    }
    &TERMINATED
}

/// How many [`HeldTermination`]s there are.
static HOLDS: AtomicUsize = AtomicUsize::new(0);
/// The signal that came while there were any, or 0.
static HELD: AtomicI32 = AtomicI32::new(0);

/// Holds back the signals that end a command (SIGINT, SIGTERM, SIGHUP)
/// while it has something to remove first. When the last one is dropped,
/// a signal that came meanwhile ends the process, exactly as it would
/// have: its parent sees a process ended by that signal. While there is
/// none, the signals act at once. A signal that was ignored when the
/// process started (`nohup`) stays ignored.
#[derive(Debug)]
pub struct HeldTermination(());

impl HeldTermination {
    /// Starts to hold the signals back.
    #[must_use]
    pub fn new() -> Self {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        HOLDS.fetch_add(1, SeqCst);
        INSTALL.call_once(|| {
            let handler = hold_termination as extern "C" fn(libc::c_int) as libc::sighandler_t;
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                // SAFETY: the handler only calls async-signal-safe
                // functions and uses atomics; installing it touches no
                // memory of this process.
                unsafe {
                    if libc::signal(signal, handler) == libc::SIG_IGN {
                        libc::signal(signal, libc::SIG_IGN);
                    }
                }
            }
        });
        Self(())
    }

    /// True once such a signal has come: finish soon.
    #[must_use]
    pub fn requested(&self) -> bool {
        HELD.load(SeqCst) != 0
    }
}

impl Drop for HeldTermination {
    fn drop(&mut self) {
        // The count goes down before the signal is looked at, and the
        // handler does it the other way round, so that one of the two
        // sees what the other did.
        if HOLDS.fetch_sub(1, SeqCst) == 1 {
            let signal = HELD.load(SeqCst);
            if signal != 0 {
                end_by(signal);
            }
        }
    }
}

extern "C" fn hold_termination(signal: libc::c_int) {
    HELD.store(signal, SeqCst);
    if HOLDS.load(SeqCst) == 0 {
        end_by(signal);
    }
}

/// Ends this process by `signal`. Called from a handler, it does so as
/// the handler returns.
fn end_by(signal: libc::c_int) {
    // SAFETY: both calls are async-signal-safe and touch no memory of
    // this process.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// The number of threads of this process, from `/proc/self/status`.
#[must_use]
pub fn thread_count() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("Threads:"))
        .and_then(|n| n.trim().parse().ok())
}

/// Broken-down local time, for syslog's timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    /// Month, 0 to 11.
    pub month: u32,
    /// Day of the month, 1 to 31.
    pub day: u32,
    /// Hour.
    pub hour: u32,
    /// Minute.
    pub minute: u32,
    /// Second.
    pub second: u32,
}

/// Converts seconds since the epoch to local time.
#[must_use]
pub fn local_time(unix_secs: u64) -> Option<LocalTime> {
    // `time_t`, by inference from `localtime_r`: naming the type is
    // deprecated on musl (libc#1848).
    let t = unix_secs.try_into().ok()?;
    // SAFETY: an all-zero `tm` is a valid value for localtime_r to fill.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call; localtime_r is the
    // thread-safe form.
    let r = unsafe { libc::localtime_r(&raw const t, &raw mut tm) };
    if r.is_null() {
        return None;
    }
    Some(LocalTime {
        month: u32::try_from(tm.tm_mon).ok()?,
        day: u32::try_from(tm.tm_mday).ok()?,
        hour: u32::try_from(tm.tm_hour).ok()?,
        minute: u32::try_from(tm.tm_min).ok()?,
        second: u32::try_from(tm.tm_sec).ok()?,
    })
}

/// Makes sure descriptor `fd` is open in this process, by parking
/// `/dev/null` on it if it is free. Returns `true` if it was already open.
///
/// [`super::spawn`] needs this before it hands a child a descriptor at a
/// fixed number: the child's copy must replace something that came from
/// pinout, never one of the pipes `std::process` makes for the spawn
/// itself, which would otherwise be given the lowest free number.
pub(super) fn occupy_fd(fd: RawFd) -> io::Result<bool> {
    // SAFETY: F_GETFD on any integer is harmless; EBADF means "free".
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1 {
        return Ok(true);
    }
    let null = std::fs::File::open("/dev/null")?;
    if null.as_raw_fd() == fd {
        // Parked for the life of the process.
        std::mem::forget(null);
        return Ok(false);
    }
    // SAFETY: `null` is open; dup3 onto a free number creates that
    // descriptor and nothing else. Another thread may have taken the number
    // meanwhile, in which case dup3 replaces a descriptor pinout owns with
    // /dev/null; to rule that out, only do it when the number is still free.
    let r = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if r == -1 {
        // SAFETY: see above.
        cvt(unsafe { libc::dup3(null.as_raw_fd(), fd, libc::O_CLOEXEC) })?;
    }
    Ok(false)
}

/// Detaches the calling process from its terminal and session (H-7a):
/// double fork, `setsid`, `chdir("/")`, standard streams to `/dev/null`.
///
/// On success the caller continues **in the grandchild**; the original
/// process has exited with status 0. Only raw system calls are made, and no
/// memory is allocated.
///
/// The process must have exactly one thread: `fork` keeps only the calling
/// thread, so any other would vanish, perhaps holding a lock.
/// [`crate::host::daemon::daemonize`] checks that.
pub(crate) fn detach() -> io::Result<()> {
    const ROOT: &CStr = c"/";
    const NULL: &CStr = c"/dev/null";
    // SAFETY: the caller guarantees a single thread, so the child is a
    // complete copy of the process.
    match cvt(unsafe { libc::fork() })? {
        0 => {}
        // SAFETY: _exit is always safe; the original process is done.
        _ => unsafe { libc::_exit(0) },
    }
    // SAFETY: plain system call; the child of a fork is never a group
    // leader, so setsid succeeds.
    cvt(unsafe { libc::setsid() })?;
    // Fork again, so the daemon is not a session leader and can never
    // acquire a controlling terminal.
    // SAFETY: as for the first fork.
    match cvt(unsafe { libc::fork() })? {
        0 => {}
        // SAFETY: as above.
        _ => unsafe { libc::_exit(0) },
    }
    // SAFETY: `ROOT` is NUL-terminated.
    cvt(unsafe { libc::chdir(ROOT.as_ptr()) })?;
    // SAFETY: `NULL` is NUL-terminated.
    let null = cvt(unsafe { libc::open(NULL.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) })?;
    for target in 0..=2 {
        // SAFETY: `null` is open; dup2 onto the standard descriptors is the
        // point of the exercise. The copies do not have close-on-exec set.
        cvt(unsafe { libc::dup2(null, target) })?;
    }
    if null > 2 {
        // SAFETY: `null` was opened above and is not used again.
        drop(unsafe { OwnedFd::from_raw_fd(null) });
    }
    Ok(())
}
