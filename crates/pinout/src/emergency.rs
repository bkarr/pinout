//! Emergency cleanup (spec §15.2, NF-7): what `main` does when the
//! supervisor itself has panicked and an orderly shutdown is impossible.
//!
//! It works from `main`'s copy of the manifest alone: SIGKILL to the
//! process group of every instance in its `proc` lines, destroy its
//! objects, remove the manifest and the pid file. It needs no supervisor,
//! no async runtime and no logger, and it does not panic.

use std::path::Path;

use crate::clean::{self, CleanReport};
use crate::discover::{self, Roots};
use crate::objects::manifest::Manifest;
use crate::os::pidfd::{PidFd, SIGKILL};

/// What the emergency cleanup did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EmergencyReport {
    /// Process groups that were sent SIGKILL (by leader pid).
    pub killed: Vec<u32>,
    /// `proc` lines that were skipped because the pid no longer belongs to
    /// a child of this pinout.
    pub skipped: Vec<u32>,
    /// Objects and files removed, and those that could not be.
    pub objects: CleanReport,
    /// True if a pid file was given and removed.
    pub pid_file_removed: bool,
}

/// Runs the emergency cleanup for this pinout's own manifest.
///
/// A pid from the manifest is only signalled if it is, right now, a child
/// of this process or carries this instance's marker: the manifest may be
/// up to 100 ms old, and a pid in it may since have been reaped and
/// reused. A child of ours that has not been reaped cannot have been.
pub fn cleanup(manifest: &Manifest, roots: &Roots, pid_file: Option<&Path>) -> EmergencyReport {
    let mut report = EmergencyReport::default();
    let me = std::process::id();
    let marker = clean::marker(&manifest.app_id, manifest.pid);
    for p in &manifest.procs {
        let Ok(fd) = PidFd::open(p.pid) else {
            report.skipped.push(p.pid);
            continue;
        };
        let ours = discover::parent_pid(&roots.proc, p.pid) == Some(me)
            || std::fs::read(roots.proc.join(p.pid.to_string()).join("environ"))
                .is_ok_and(|env| env.split(|b| *b == 0).any(|e| e == marker.as_bytes()));
        if ours && p.pid != me && fd.signal_group_while_unreaped(SIGKILL).is_ok() {
            report.killed.push(p.pid);
        } else {
            report.skipped.push(p.pid);
        }
    }
    clean::remove_objects(
        roots,
        Some(manifest),
        &manifest.app_id,
        manifest.pid,
        &mut report.objects,
    );
    if let Some(path) = pid_file {
        report.pid_file_removed = std::fs::remove_file(path).is_ok();
    }
    report
}

#[cfg(test)]
mod tests {
    use shr::testing::ShmGuard;
    use shr::{Mode, Queue};

    use super::*;
    use crate::objects::manifest::{ObjectLine, Role};
    use crate::os::pidfd::Process;
    use crate::os::spawn::{SpawnSpec, Stdio, spawn};
    use crate::testutil::{self, TIMEOUT};

    /// verifies: NF-6, NF-7; spec: §15.2
    #[tokio::test]
    async fn kills_every_group_and_destroys_every_object() {
        let me = std::process::id();
        let app = format!("t{me}e");
        let ctl = ShmGuard::for_name(pinout_core::objects::control_queue_name(&app, me));
        let (owned, persist) = (ShmGuard::new(), ShmGuard::new());
        drop(Queue::create(ctl.name(), 8, Mode::ReadWrite).unwrap());
        drop(Queue::create(owned.name(), 8, Mode::ReadWrite).unwrap());
        drop(shr::Map::create(persist.name(), 0).unwrap());

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let mut spec = SpawnSpec::command([
            testutil::testproc().to_str().unwrap(),
            "--write-pid",
            pidfile.to_str().unwrap(),
            "--ignore-term",
            "--fork-child",
            "--hang",
        ]);
        spec.stdin = Stdio::Null;
        spec.stdout = Stdio::Null;
        let instance = Process::new(spawn(spec).unwrap().pidfd).unwrap();
        let child = testutil::wait_pid_file(&dir.path().join("pid.child")).await;
        let _guard = testutil::KillOnDrop(vec![child]);
        // A stale line: pid 1 is nobody's child and carries no marker.
        let mut m = Manifest::new(&app, me, 1);
        for (name, role) in [
            (ctl.name(), Role::Control),
            (owned.name(), Role::Owned),
            (persist.name(), Role::Persist),
        ] {
            m.add_object(ObjectLine {
                kind: "queue".into(),
                physical: name.into(),
                role,
                logical: name.into(),
            });
        }
        m.set_proc("server", 0, instance.pid());
        m.set_proc("server", 1, 1);
        m.write(Path::new(shr::SHM_DIR)).unwrap();
        let manifest_file = ShmGuard::for_name(Manifest::file_name(&app, me));
        let pid_file = dir.path().join("pinout.pid");
        std::fs::write(&pid_file, me.to_string()).unwrap();

        let report = cleanup(&m, &Roots::default(), Some(&pid_file));
        assert_eq!(report.killed, [instance.pid()]);
        assert_eq!(report.skipped, [1]);
        assert!(report.pid_file_removed && !pid_file.exists());
        assert!(report.objects.failed.is_empty());
        assert!(!owned.exists() && !ctl.exists() && !manifest_file.exists());
        assert!(persist.exists());
        let st = tokio::time::timeout(TIMEOUT, instance.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st.signal(), Some(SIGKILL));
        testutil::wait_gone(child).await;

        // Running it again finds nothing left and does not fail.
        let again = cleanup(&m, &Roots::default(), Some(&pid_file));
        assert!(again.killed.is_empty() && again.objects.nothing_done());
        assert!(!again.pid_file_removed);
    }
}
