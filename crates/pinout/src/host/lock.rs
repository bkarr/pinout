//! The singleton lock (H-1, spec §13.7): a lock file that works on a
//! shared network filesystem, because it relies on `link(2)` and link
//! counts, which NFS keeps exact, and not on `O_EXCL` or `flock`.
//!
//! Taking it: create `<dir>/<name>.<host>.<pid>` (our file) holding
//! `<host> <pid>`, hard-link it to `<dir>/<name>.lock`, and hold the lock
//! if and only if our file then has two links. NFS may report a `link`
//! that succeeded as failed, so the count decides, not the result.
//!
//! A lock left by a pinout of this host that is no longer alive is broken
//! once (H-1a). Breaking it is done holding an `flock` on
//! `<dir>/<name>.lock.break`, rereading the lock first: two pinouts that
//! start together after a crash would otherwise both break it, the second
//! removing the first one's fresh lock. A holder on another host cannot
//! be checked, and is never broken.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::os::sys;

/// A lock this pinout holds.
#[derive(Debug)]
pub struct SingletonLock {
    lock: PathBuf,
    own: PathBuf,
    holder: String,
}

/// Why the lock was not taken.
#[derive(Debug)]
pub enum LockError {
    /// Another pinout holds it: `holder` is the content of the lock file,
    /// `<host> <pid>`, or empty if it could not be read.
    Held { lock: PathBuf, holder: String },
    /// The lock directory could not be used.
    Io { path: PathBuf, error: io::Error },
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Held { lock, holder } => {
                match holder.split_once(' ') {
                    Some((host, pid)) => write!(
                        f,
                        "the lock {} is held by pid {pid} on {host}",
                        lock.display()
                    )?,
                    None => write!(f, "the lock {} is held", lock.display())?,
                }
                write!(
                    f,
                    "; if that pinout is gone, remove the file and start again"
                )
            }
            Self::Io { path, error } => write!(f, "lock {}: {error}", path.display()),
        }
    }
}

/// The holder a lock file names: `(host, pid)`.
fn parse_holder(text: &str) -> Option<(&str, u32)> {
    let (host, pid) = text.trim().split_once(' ')?;
    Some((host, pid.parse().ok()?))
}

/// A host name as part of a file name: `/` cannot be in it.
fn file_safe(host: &str) -> String {
    host.replace('/', "_")
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> LockError + '_ {
    move |error| LockError::Io {
        path: path.to_owned(),
        error,
    }
}

fn links(path: &Path) -> io::Result<u64> {
    std::fs::metadata(path).map(|m| m.nlink())
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

impl SingletonLock {
    /// Takes the lock `<dir>/<name>.lock` for `pid` on `host`. `warn` is
    /// told when a dead holder's lock is broken.
    pub fn acquire(
        dir: &Path,
        name: &str,
        host: &str,
        pid: u32,
        alive: impl Fn(u32) -> bool,
        mut warn: impl FnMut(String),
    ) -> Result<Self, LockError> {
        let lock = dir.join(format!("{name}.lock"));
        let own = dir.join(format!("{name}.{}.{pid}", file_safe(host)));
        let holder = format!("{host} {pid}");
        // A file of ours can only be left by a pinout of this host that
        // had our pid and is gone: we are that pid now.
        remove_if_there(&own).map_err(io_at(&own))?;
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&own)
            .map_err(io_at(&own))?;
        let written = f
            .write_all(format!("{holder}\n").as_bytes())
            .and_then(|()| f.sync_all());
        drop(f);
        let me = Self { lock, own, holder };
        written.map_err(io_at(&me.own))?;
        // From here, dropping `me` on an error removes our file.
        for attempt in 0..2 {
            // The result is not trusted (NFS); the link count is.
            let _ = std::fs::hard_link(&me.own, &me.lock);
            if links(&me.own).map_err(io_at(&me.own))? == 2 {
                return Ok(me);
            }
            let text = std::fs::read_to_string(&me.lock).unwrap_or_default();
            let stale =
                parse_holder(&text).is_some_and(|(h, p)| h == host && p != pid && !alive(p));
            if attempt > 0 || !stale {
                return Err(LockError::Held {
                    lock: me.lock.clone(),
                    holder: text.trim().to_owned(),
                });
            }
            me.break_stale(&text, dir, name, &mut warn)?;
        }
        Err(LockError::Held {
            lock: me.lock.clone(),
            holder: String::new(),
        })
    }

    /// Removes a dead holder's lock, if the lock still names it.
    fn break_stale(
        &self,
        seen: &str,
        dir: &Path,
        name: &str,
        warn: &mut impl FnMut(String),
    ) -> Result<(), LockError> {
        let guard_path = dir.join(format!("{name}.lock.break"));
        let guard = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&guard_path)
            .map_err(io_at(&guard_path))?;
        sys::flock_exclusive(&guard).map_err(io_at(&guard_path))?;
        // Under the guard: is it still the lock we judged stale?
        let now = std::fs::read_to_string(&self.lock).unwrap_or_default();
        if now == seen {
            warn(format!(
                "removing the lock {}: it names {}, which is no longer running",
                self.lock.display(),
                seen.trim()
            ));
            remove_if_there(&self.lock).map_err(io_at(&self.lock))?;
            if let Some((h, p)) = parse_holder(seen) {
                let theirs = dir.join(format!("{name}.{}.{p}", file_safe(h)));
                let _ = remove_if_there(&theirs);
            }
        }
        drop::<File>(guard);
        Ok(())
    }

    /// The lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.lock
    }

    /// Releases the lock: removes the lock file if it is still ours, then
    /// our file. Dropping the lock does the same.
    pub fn release(&self) {
        let ours = std::fs::read_to_string(&self.lock).is_ok_and(|t| t.trim() == self.holder)
            && links(&self.own).is_ok_and(|n| n == 2);
        if ours {
            let _ = std::fs::remove_file(&self.lock);
        }
        let _ = std::fs::remove_file(&self.own);
    }
}

impl Drop for SingletonLock {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(dir: &Path, pid: u32, alive: bool) -> (Result<SingletonLock, LockError>, Vec<String>) {
        let mut warned = Vec::new();
        let r = SingletonLock::acquire(dir, "demo", "hosta", pid, |_| alive, |w| warned.push(w));
        (r, warned)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// verifies: H-1; spec: §13.7
    #[test]
    fn taken_refused_while_held_and_released() {
        let dir = tempfile::tempdir().unwrap();
        let (a, _) = take(dir.path(), 100, true);
        let a = a.unwrap();
        assert_eq!(names(dir.path()), ["demo.hosta.100", "demo.lock"]);
        assert_eq!(std::fs::read_to_string(a.path()).unwrap(), "hosta 100\n");
        // A second pinout, while the first runs: refused, and leaves
        // nothing behind.
        let (b, warned) = take(dir.path(), 200, true);
        let Err(LockError::Held { holder, .. }) = b else {
            panic!("taken twice")
        };
        assert_eq!(holder, "hosta 100");
        assert!(warned.is_empty());
        assert_eq!(names(dir.path()), ["demo.hosta.100", "demo.lock"]);
        drop(a);
        assert!(names(dir.path()).is_empty());
        let (c, _) = take(dir.path(), 200, true);
        c.unwrap();
    }

    /// verifies: H-1a; spec: §13.7
    #[test]
    fn a_dead_holder_on_this_host_is_broken_once() {
        let dir = tempfile::tempdir().unwrap();
        // Left by pinout 100, killed.
        let (a, _) = take(dir.path(), 100, true);
        std::mem::forget(a.unwrap());
        let (b, warned) = take(dir.path(), 200, false);
        let b = b.unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("hosta 100"), "{warned:?}");
        assert_eq!(
            names(dir.path()),
            ["demo.hosta.200", "demo.lock", "demo.lock.break"]
        );
        drop(b);
        assert_eq!(names(dir.path()), ["demo.lock.break"]);
    }

    /// verifies: H-1a; spec: §13.7
    #[test]
    fn a_holder_on_another_host_is_never_broken() {
        let dir = tempfile::tempdir().unwrap();
        let mut warned = Vec::new();
        let other = SingletonLock::acquire(
            dir.path(),
            "demo",
            "hostb",
            100,
            |_| true,
            |w| warned.push(w),
        )
        .unwrap();
        std::mem::forget(other);
        let (r, warned) = take(dir.path(), 200, false);
        let Err(e @ LockError::Held { .. }) = r else {
            panic!("broke a lock of another host")
        };
        assert!(warned.is_empty());
        assert_eq!(
            e.to_string(),
            format!(
                "the lock {} is held by pid 100 on hostb; if that pinout is gone, remove the \
                 file and start again",
                dir.path().join("demo.lock").display()
            )
        );
    }

    /// verifies: H-1; spec: §13.7
    #[test]
    fn a_lock_that_is_no_longer_ours_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (a, _) = take(dir.path(), 100, true);
        let a = a.unwrap();
        // An operator removed it, and another pinout took it.
        std::fs::remove_file(a.path()).unwrap();
        let (b, _) = take(dir.path(), 200, true);
        let b = b.unwrap();
        drop(a);
        assert_eq!(names(dir.path()), ["demo.hosta.200", "demo.lock"]);
        drop(b);
    }

    /// verifies: H-1; spec: §13.7
    #[test]
    fn a_missing_directory_is_an_error_not_a_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let (r, _) = take(&dir.path().join("nowhere"), 100, true);
        assert!(matches!(r, Err(LockError::Io { .. })));
    }
}
