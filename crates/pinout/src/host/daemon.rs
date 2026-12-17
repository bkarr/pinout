//! `--daemon` (spec §13.5, §6.2 step 3, H-7a).

use std::io;

use crate::os::sys;

/// Detaches pinout from its terminal and session: double fork, `setsid`,
/// `chdir("/")`, standard streams to `/dev/null`. On success the caller is
/// the daemon; the process that was started has exited with status 0.
///
/// Must be called before the async runtime (or any other thread) exists:
/// `fork` keeps only the calling thread. Relative paths must have been
/// made absolute before, because the working directory changes.
///
/// # Errors
///
/// The process has more than one thread, or a system call failed. If the
/// first fork has already happened, the error is seen in the child only.
pub fn daemonize() -> io::Result<()> {
    match sys::thread_count() {
        Some(1) => sys::detach(),
        Some(n) => Err(io::Error::other(format!(
            "cannot daemonize with {n} threads running"
        ))),
        None => Err(io::Error::other(
            "cannot daemonize: unable to tell whether other threads are running",
        )),
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        unsafe_code,
        reason = "the test forks so that the detach can be watched from outside"
    )]
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::MetadataExt;

    use super::*;

    /// verifies: H-7a; spec: §6.2
    #[test]
    fn refuses_once_threads_exist() {
        // The test harness is multi-threaded.
        let e = daemonize().unwrap_err();
        assert!(e.to_string().contains("threads"), "{e}");
    }

    /// verifies: H-7, H-7a; spec: §13.5
    ///
    /// The detach is run in a forked copy of the test process (which, in
    /// the copy, has one thread). The daemon reports about itself through
    /// a pipe, using only raw system calls.
    #[test]
    fn the_daemon_is_detached() {
        let mut fds = [0; 2];
        // SAFETY: `fds` is a valid array of two ints.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: both were just returned by pipe2 and are owned by nobody.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let null_rdev = std::fs::metadata("/dev/null").unwrap().rdev();
        // SAFETY: getsid/getpid cannot fail for the calling process.
        let (my_sid, my_pid) = unsafe { (libc::getsid(0), libc::getpid()) };

        // SAFETY: the child calls only async-signal-safe functions (the
        // detach, getpid, getsid, getppid, fstat, getcwd, write, _exit)
        // and never returns into the test harness.
        let original = unsafe { libc::fork() };
        assert!(original >= 0);
        if original == 0 {
            let ok = sys::detach().is_ok();
            // SAFETY: plain system calls on integers and valid buffers.
            unsafe {
                let mut st: libc::stat = std::mem::zeroed();
                let stdio_null =
                    (0..=2).all(|fd| libc::fstat(fd, &raw mut st) == 0 && st.st_rdev == null_rdev);
                let mut cwd = [0u8; 8];
                let root = !libc::getcwd(cwd.as_mut_ptr().cast(), cwd.len()).is_null()
                    && cwd[0] == b'/'
                    && cwd[1] == 0;
                let report: [i32; 6] = [
                    i32::from(ok),
                    libc::getpid(),
                    libc::getsid(0),
                    libc::getppid(),
                    i32::from(stdio_null),
                    i32::from(root),
                ];
                libc::write(
                    write.as_raw_fd(),
                    report.as_ptr().cast(),
                    std::mem::size_of_val(&report),
                );
                libc::_exit(0);
            }
        }
        drop(write);
        // The process that was "started" exits at once with status 0,
        // which is what a shell waiting for `pinout run --daemon` sees.
        let mut status = 0;
        // SAFETY: `original` is our child; `status` is a valid out-pointer.
        assert_eq!(
            unsafe { libc::waitpid(original, &raw mut status, 0) },
            original
        );
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);

        let mut bytes = Vec::new();
        std::fs::File::from(read).read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 24, "the daemon did not report");
        let n: Vec<i32> = bytes
            .chunks_exact(4)
            .map(|c| i32::from_ne_bytes(c.try_into().unwrap()))
            .collect();
        let (ok, pid, sid, ppid, stdio_null, root) = (n[0], n[1], n[2], n[3], n[4], n[5]);
        assert_eq!(ok, 1);
        // A new session, which the daemon does not lead (so it can never
        // acquire a controlling terminal), and not the original process.
        assert_ne!(sid, my_sid);
        assert_ne!(sid, pid);
        assert_ne!(pid, original);
        // Its parent, the session leader, has exited or is about to: it is
        // not the test.
        assert_ne!(ppid, my_pid);
        assert_eq!(stdio_null, 1, "standard streams go to /dev/null");
        assert_eq!(root, 1, "working directory is /");
    }
}
