//! The one door to the outside world. Validation and evaluation ask a
//! [`Host`] for everything they cannot know by themselves: files,
//! environment, hostname, shared objects, shell commands. The core itself
//! never reads a clock, the filesystem or the environment.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::objects::ObjectKind;

/// Result of a shell command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutput {
    /// Exit status; `None` if killed by a signal.
    pub status: Option<i32>,
    /// Captured standard output.
    pub stdout: String,
}

/// What exists under a physical object name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectProbe {
    /// Nothing.
    Absent,
    /// Something exists, but the host cannot tell what it is. Validation
    /// gives it the benefit of the doubt where a kind is expected.
    Unverified,
    /// Something; `kind` is `None` if it is not a recognizable object.
    Present {
        /// The kind found.
        kind: Option<ObjectKind>,
    },
}

/// Everything the core needs from outside.
pub trait Host {
    /// One variable of pinout's environment.
    fn env(&self, name: &str) -> Option<String>;
    /// All of pinout's environment.
    fn env_all(&self) -> Vec<(String, String)>;
    /// The host name (possibly fully qualified).
    fn hostname(&self) -> String;
    /// pinout's pid.
    fn pid(&self) -> u32;
    /// Reads a text file.
    fn read_file(&self, path: &str) -> Result<String, String>;
    /// True if `path` is a regular file.
    fn is_file(&self, path: &str) -> bool;
    /// True if `path` is a directory.
    fn is_dir(&self, path: &str) -> bool;
    /// True if `path` is a regular file that may be executed.
    fn is_executable(&self, path: &str) -> bool;
    /// What exists under a physical object name.
    fn object(&self, physical: &str) -> ObjectProbe;
    /// Free bytes in `/dev/shm`, if known.
    fn shm_free(&self) -> Option<u64>;
    /// Runs `shell -c command` and waits, for at most `timeout`.
    fn run_shell(
        &self,
        shell: &str,
        command: &str,
        timeout: Duration,
    ) -> Result<ShellOutput, String>;
    /// The wall-clock time when the core's clock reads `now`: the real
    /// host ignores `now` and reads the system clock (H-5c).
    fn wall_clock(&self, now: crate::event::Time) -> jiff::Timestamp;
    /// The time zone calendar schedules are read in (H-5c).
    fn time_zone(&self) -> jiff::tz::TimeZone;
}

/// An in-memory [`Host`] for tests.
#[derive(Debug, Clone, Default)]
pub struct FakeHost {
    /// Wall-clock seconds since the epoch when the core's clock reads
    /// zero; the wall clock keeps pace with the core's.
    pub wall_origin: i64,
    /// The time zone; `None` is UTC.
    pub time_zone: Option<jiff::tz::TimeZone>,
    /// Environment.
    pub env: BTreeMap<String, String>,
    /// Host name.
    pub hostname: String,
    /// Pid.
    pub pid: u32,
    /// Text files.
    pub files: BTreeMap<String, String>,
    /// Directories.
    pub dirs: BTreeSet<String>,
    /// Executable files.
    pub executables: BTreeSet<String>,
    /// If true, every directory and executable exists.
    pub everything_exists: bool,
    /// Existing objects by physical name.
    pub objects: BTreeMap<String, Option<ObjectKind>>,
    /// Free bytes in `/dev/shm`.
    pub shm_free: Option<u64>,
    /// Shell results by command text.
    pub shell: BTreeMap<String, Result<ShellOutput, String>>,
    /// Every shell command run, in order.
    pub shell_log: RefCell<Vec<String>>,
}

impl FakeHost {
    /// A host named `testhost.example.com` with pid 4242 and a `PATH`.
    #[must_use]
    pub fn new() -> Self {
        let mut h = Self {
            hostname: "testhost.example.com".to_owned(),
            pid: 4242,
            // 2027-01-15T08:00:00Z.
            wall_origin: 1_800_000_000,
            ..Self::default()
        };
        h.env.insert("PATH".to_owned(), "/usr/bin:/bin".to_owned());
        h.env.insert("HOME".to_owned(), "/home/test".to_owned());
        h
    }

    /// Registers a shell command with a successful output.
    pub fn shell_ok(&mut self, command: &str, stdout: &str) {
        self.shell.insert(
            command.to_owned(),
            Ok(ShellOutput {
                status: Some(0),
                stdout: stdout.to_owned(),
            }),
        );
    }
}

impl Host for FakeHost {
    fn wall_clock(&self, now: crate::event::Time) -> jiff::Timestamp {
        let elapsed = now.since(crate::event::Time::ZERO);
        let signed = jiff::SignedDuration::try_from(elapsed).unwrap_or(jiff::SignedDuration::MAX);
        jiff::Timestamp::from_second(self.wall_origin)
            .ok()
            .and_then(|t| t.checked_add(signed).ok())
            .unwrap_or(jiff::Timestamp::MAX)
    }
    fn time_zone(&self) -> jiff::tz::TimeZone {
        self.time_zone.clone().unwrap_or(jiff::tz::TimeZone::UTC)
    }
    fn env(&self, name: &str) -> Option<String> {
        self.env.get(name).cloned()
    }
    fn env_all(&self) -> Vec<(String, String)> {
        self.env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
    fn hostname(&self) -> String {
        self.hostname.clone()
    }
    fn pid(&self) -> u32 {
        self.pid
    }
    fn read_file(&self, path: &str) -> Result<String, String> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| "no such file".to_owned())
    }
    fn is_file(&self, path: &str) -> bool {
        self.files.contains_key(path) || self.executables.contains(path)
    }
    fn is_dir(&self, path: &str) -> bool {
        self.everything_exists || self.dirs.contains(path)
    }
    fn is_executable(&self, path: &str) -> bool {
        self.everything_exists || self.executables.contains(path)
    }
    fn object(&self, physical: &str) -> ObjectProbe {
        self.objects
            .get(physical)
            .map_or(ObjectProbe::Absent, |k| ObjectProbe::Present { kind: *k })
    }
    fn shm_free(&self) -> Option<u64> {
        self.shm_free
    }
    fn run_shell(
        &self,
        _shell: &str,
        command: &str,
        _timeout: Duration,
    ) -> Result<ShellOutput, String> {
        self.shell_log.borrow_mut().push(command.to_owned());
        self.shell
            .get(command)
            .cloned()
            .unwrap_or_else(|| Err(format!("no fake result for {command:?}")))
    }
}
