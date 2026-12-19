//! Support for this crate's tests: the helper binary, waiting without
//! fixed sleeps, and leak checks.

#![allow(clippy::arithmetic_side_effects, reason = "test code")]

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::os::pidfd::PidFd;

/// A bound on how long a test waits for something that should happen at
/// once. It only limits how long a failure takes.
pub const TIMEOUT: Duration = Duration::from_secs(20);

/// The path of `pinout-testproc`, built on first use.
///
/// `PINOUT_TESTPROC` names a ready binary. Otherwise it is built with the
/// cargo that runs the tests, into the same target directory.
pub fn testproc() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        if let Some(p) = std::env::var_os("PINOUT_TESTPROC") {
            return PathBuf::from(p);
        }
        let start = std::env::current_exe().unwrap();
        let release = !cfg!(debug_assertions);
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = std::process::Command::new(cargo);
        cmd.args(["build", "--quiet", "-p", "pinout-testproc"])
            .current_dir(env!("CARGO_MANIFEST_DIR"));
        if release {
            cmd.arg("--release");
        }
        let status = cmd
            .status()
            .expect("cargo is needed to build pinout-testproc");
        assert!(status.success(), "building pinout-testproc failed");
        // The binary is in the profile directory, which is an ancestor of
        // `start`; how many levels up depends on cargo's layout.
        start
            .ancestors()
            .map(|dir| dir.join("pinout-testproc"))
            .find(|path| path.is_file())
            .unwrap_or_else(|| panic!("pinout-testproc was not built above {}", start.display()))
    })
}

/// True if `pid` is a running process (a zombie does not count).
pub fn alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // The state is the first field after the parenthesized command name.
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|state| state != "Z" && state != "X")
}

/// Waits until `path` holds a pid, and returns it.
pub async fn wait_pid_file(path: &Path) -> u32 {
    let text = wait_file(path).await;
    text.trim().parse().unwrap()
}

/// Waits until `path` exists and is not empty, and returns its text.
pub async fn wait_file(path: &Path) -> String {
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if !text.is_empty() {
                return text;
            }
        }
        assert!(
            start.elapsed() < TIMEOUT,
            "{} did not appear",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Waits, through a pidfd, until the process `pid` has exited. It need not
/// be a child of the test.
pub async fn wait_gone(pid: u32) {
    let Ok(fd) = PidFd::open(pid) else {
        return;
    };
    let exited = tokio::task::spawn_blocking(move || fd.wait_exited_blocking(Some(TIMEOUT)))
        .await
        .unwrap()
        .unwrap();
    assert!(exited, "process {pid} is still running");
}

/// SIGKILLs a process that is not a child of the test, if it still runs.
pub fn kill_stray(pid: u32) {
    if let Ok(fd) = PidFd::open(pid) {
        let _ = fd.send_signal(libc::SIGKILL);
    }
}

/// Kills the given stray processes when dropped, so a failing test leaves
/// nothing running.
#[derive(Debug, Default)]
pub struct KillOnDrop(pub Vec<u32>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for pid in &self.0 {
            kill_stray(*pid);
        }
    }
}
