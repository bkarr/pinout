//! The real [`Host`]: the filesystem, the environment and the shell.

pub mod daemon;
pub mod limits;
pub mod lock;
pub mod pidfile;
pub mod systemd;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pinout_core::host::{Host, ObjectProbe, ShellOutput};
use pinout_core::objects::ObjectKind;

use crate::os::sys;
use crate::task::shell::{self, ShellEnd, ShellSpec};

/// The most output of a shell variable's command that is kept: 1 MiB.
const SHELL_VALUE_LIMIT: usize = 1 << 20;

/// The machine pinout runs on.
///
/// `--daemon` changes the working directory to `/` (spec §13.5) after the
/// config has been validated. A host made with [`RealHost::in_dir`] keeps
/// resolving relative paths, and running shell variables, in the
/// directory pinout was started in.
#[derive(Debug, Clone, Default)]
pub struct RealHost {
    base: Option<PathBuf>,
}

impl RealHost {
    /// A host that resolves relative paths against `base` instead of the
    /// current working directory.
    #[must_use]
    pub fn in_dir(base: impl Into<PathBuf>) -> Self {
        Self {
            base: Some(base.into()),
        }
    }

    /// `path`, made absolute against the base directory if there is one.
    #[must_use]
    pub fn resolve(&self, path: &str) -> PathBuf {
        match &self.base {
            Some(base) if !path.starts_with('/') => base.join(path),
            _ => PathBuf::from(path),
        }
    }
}

impl Host for RealHost {
    fn env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn env_all(&self) -> Vec<(String, String)> {
        std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect()
    }

    fn hostname(&self) -> String {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_owned())
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("HOSTNAME").ok())
            .unwrap_or_else(|| "localhost".to_owned())
    }

    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn read_file(&self, path: &str) -> Result<String, String> {
        std::fs::read_to_string(self.resolve(path)).map_err(|e| e.to_string())
    }

    fn is_file(&self, path: &str) -> bool {
        std::fs::metadata(self.resolve(path)).is_ok_and(|m| m.is_file())
    }

    fn is_dir(&self, path: &str) -> bool {
        std::fs::metadata(self.resolve(path)).is_ok_and(|m| m.is_dir())
    }

    fn is_executable(&self, path: &str) -> bool {
        std::fs::metadata(self.resolve(path))
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }

    fn object(&self, physical: &str) -> ObjectProbe {
        // All kinds share one namespace: a name is taken if any file has
        // it, whatever it is (spec §1.5).
        if !shr::name_exists(physical) {
            return ObjectProbe::Absent;
        }
        ObjectProbe::Present {
            kind: shr::kind_of(physical).and_then(|k| ObjectKind::by_name(k.kind())),
        }
    }

    fn shm_free(&self) -> Option<u64> {
        sys::fs_free(Path::new(shr::SHM_DIR))
    }

    fn wall_clock(&self, _now: pinout_core::event::Time) -> jiff::Timestamp {
        jiff::Timestamp::now()
    }

    /// The system's zone (`TZ`, then `/etc/localtime`), or UTC if it
    /// cannot be found; `run` warns about that when a job needs it.
    fn time_zone(&self) -> jiff::tz::TimeZone {
        jiff::tz::TimeZone::try_system().unwrap_or(jiff::tz::TimeZone::UTC)
    }

    fn run_shell(
        &self,
        shell: &str,
        command: &str,
        timeout: Duration,
    ) -> Result<ShellOutput, String> {
        // Validation runs before the async runtime exists (spec §6.2
        // step 2), so this is the blocking form. The command gets its own
        // process group, and a timeout kills all of it.
        let mut spec = ShellSpec::new(command, timeout);
        shell.clone_into(&mut spec.shell);
        spec.cwd.clone_from(&self.base);
        spec.capture = SHELL_VALUE_LIMIT;
        let result = shell::run_blocking(&spec).map_err(|e| e.to_string())?;
        match result.end {
            ShellEnd::TimedOut => Err(format!(
                "timed out after {}",
                pinout_core::units::print_duration(timeout)
            )),
            ShellEnd::Exited(status) => Ok(ShellOutput {
                status: status.code(),
                stdout: result.stdout,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use shr::testing::ShmGuard;

    use super::*;

    /// verifies: SO-2, SO-2b; spec: §1.5
    #[test]
    fn objects_are_probed_by_presence_and_kind() {
        let host = RealHost::default();
        let (q, m, f) = (ShmGuard::new(), ShmGuard::new(), ShmGuard::new());
        assert_eq!(host.object(q.name()), ObjectProbe::Absent);
        drop(shr::Queue::create(q.name(), 1, shr::Mode::ReadWrite).unwrap());
        drop(shr::Map::create(m.name(), 0).unwrap());
        std::fs::write(shr::shm_path(f.name()).unwrap(), "not an object").unwrap();
        assert_eq!(
            host.object(q.name()),
            ObjectProbe::Present {
                kind: Some(ObjectKind::Queue)
            }
        );
        assert_eq!(
            host.object(m.name()),
            ObjectProbe::Present {
                kind: Some(ObjectKind::Map)
            }
        );
        // Something is there, but it is no object: the name is still taken.
        assert_eq!(host.object(f.name()), ObjectProbe::Present { kind: None });
        assert_eq!(host.object(""), ObjectProbe::Absent);
        assert_eq!(host.object("a/b"), ObjectProbe::Absent);
    }

    /// verifies: SO-7a; spec: §5.3
    #[test]
    fn shm_free_space_is_known() {
        assert!(RealHost::default().shm_free().is_some());
    }

    /// verifies: NS-2a; spec: §4.2
    #[test]
    fn shell_commands_run_with_a_timeout_that_kills_the_group() {
        let host = RealHost::default();
        let out = host
            .run_shell("/bin/sh", "echo value; exit 3", Duration::from_secs(20))
            .unwrap();
        assert_eq!(out.status, Some(3));
        assert_eq!(out.stdout, "value\n");

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        // The shell backgrounds a sleeper and waits: both are in the
        // command's process group and both must go.
        let cmd = format!("sleep 600 & echo $! > {}; wait", pidfile.display());
        let e = host
            .run_shell("/bin/sh", &cmd, Duration::from_millis(500))
            .unwrap_err();
        assert!(e.starts_with("timed out after"), "{e}");
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        if let Ok(fd) = crate::os::pidfd::PidFd::open(pid) {
            assert!(
                fd.wait_exited_blocking(Some(Duration::from_secs(20)))
                    .unwrap()
            );
        }
        assert!(
            host.run_shell("/nonexistent/sh", "true", Duration::from_secs(1))
                .is_err()
        );
    }
}
