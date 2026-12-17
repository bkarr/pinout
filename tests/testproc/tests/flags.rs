//! `pinout-testproc` does what its flags say: the tests of pinout rely on
//! it, so it is tested itself.

use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(20);

fn testproc(args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_pinout-testproc"));
    c.args(args).stdin(Stdio::null());
    c
}

fn wait_file(path: &Path) -> String {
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
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn kill(mut child: Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

fn signal(pid: u32, sig: i32) {
    // SAFETY: plain system call; the pid is a live child of the test.
    assert_eq!(unsafe { libc::kill(pid.try_into().unwrap(), sig) }, 0);
}

/// verifies: NF-8a; spec: §16
#[test]
fn exits_with_the_code_asked_for() {
    assert_eq!(testproc(&[]).status().unwrap().code(), Some(0));
    assert_eq!(
        testproc(&["--exit-code", "7"]).status().unwrap().code(),
        Some(7)
    );
    // A crash is an exit with a failure status, after the delay.
    let start = Instant::now();
    let st = testproc(&["--crash-after", "100ms"]).status().unwrap();
    assert_eq!(st.code(), Some(1));
    assert!(start.elapsed() >= Duration::from_millis(100));
    let st = testproc(&["--crash-after", "1ms", "--exit-code", "42"])
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(42));
    let start = Instant::now();
    assert_eq!(
        testproc(&["--run-for", "50ms"]).status().unwrap().code(),
        Some(0)
    );
    assert!(start.elapsed() >= Duration::from_millis(50));
    // Usage errors are told apart from every behaviour above.
    assert_eq!(
        testproc(&["--no-such-flag"])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .code(),
        Some(64)
    );
    assert_eq!(
        testproc(&["--run-for", "soon"])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .code(),
        Some(64)
    );
}

/// verifies: NF-8a; spec: §16
#[test]
fn hang_and_ignore_term() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let mut child = testproc(&["--write-pid", pidfile.to_str().unwrap(), "--hang"])
        .spawn()
        .unwrap();
    assert_eq!(wait_file(&pidfile), child.id().to_string());
    assert!(child.try_wait().unwrap().is_none());
    signal(child.id(), libc::SIGTERM);
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));

    let pidfile = dir.path().join("pid2");
    let mut child = testproc(&[
        "--write-pid",
        pidfile.to_str().unwrap(),
        "--ignore-term",
        "--hang",
    ])
    .spawn()
    .unwrap();
    // The pid file is written after the signal is ignored.
    wait_file(&pidfile);
    signal(child.id(), libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        child.try_wait().unwrap().is_none(),
        "SIGTERM must be ignored"
    );
    signal(child.id(), libc::SIGKILL);
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
}

/// verifies: NF-8a; spec: §16
#[test]
fn becomes_ready_by_file_or_port() {
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("ready");
    let start = Instant::now();
    let child = testproc(&[
        "--ready-after",
        "100ms",
        "--ready-file",
        flag.to_str().unwrap(),
        "--hang",
    ])
    .spawn()
    .unwrap();
    assert!(!flag.exists());
    assert_eq!(wait_file(&flag), "ready");
    assert!(start.elapsed() >= Duration::from_millis(100));
    kill(child);

    // A free port: bind to 0, note the number, release it.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = testproc(&[
        "--ready-after",
        "50ms",
        "--ready-port",
        &port.to_string(),
        "--hang",
    ])
    .spawn()
    .unwrap();
    let start = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(start.elapsed() < TIMEOUT, "the port never opened");
        std::thread::sleep(Duration::from_millis(5));
    }
    kill(child);
}

/// verifies: NF-8a; spec: §16
#[test]
fn floods_prints_and_waits_for_stdin() {
    let out = testproc(&["--flood-lines", "1000", "--line-length", "40"])
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.lines().count(), 1000);
    assert!(text.lines().all(|l| l.len() == 40));
    assert!(text.starts_with("0 xxx") && text.lines().last().unwrap().starts_with("999 x"));

    let out = testproc(&["--print-env"])
        .env_clear()
        .env("ONLY", "this")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "ONLY=this\n");

    let out = testproc(&["--print-limits"]).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let keys: Vec<&str> = text
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, _)| k)
        .collect();
    assert_eq!(keys, ["nice", "core", "stack", "nofile"]);

    let mut child = testproc(&["--echo-stdin-eof", "--exit-code", "5"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"data\n").unwrap();
    std::thread::sleep(Duration::from_millis(30));
    assert!(child.try_wait().unwrap().is_none(), "stdin is still open");
    drop(stdin);
    assert_eq!(child.wait().unwrap().code(), Some(5));
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert_eq!(out, "stdin-eof\n");
}

/// verifies: NF-8a, P-14; spec: §16
#[test]
fn fork_child_leaves_a_process_in_the_same_group() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let st = testproc(&["--write-pid", pidfile.to_str().unwrap(), "--fork-child"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(st.success(), "the parent exits; the child stays");
    let parent: u32 = wait_file(&pidfile).parse().unwrap();
    let child: i32 = wait_file(&dir.path().join("pid.child")).parse().unwrap();
    assert_ne!(parent, child.unsigned_abs());
    // SAFETY: plain system calls on a pid that is alive (it hangs).
    unsafe {
        assert_eq!(
            libc::getpgid(child),
            libc::getpgid(0),
            "same group as its parent had"
        );
        assert_eq!(libc::kill(child, libc::SIGKILL), 0);
    }
}

/// verifies: NF-8a, C-1; spec: §16
#[test]
fn send_command_adds_to_a_queue() {
    let guard = shr::testing::ShmGuard::new();
    let q = shr::Queue::create(guard.name(), 4, shr::Mode::ReadWrite).unwrap();
    let st = testproc(&["--send-command", guard.name(), "restart server"])
        .status()
        .unwrap();
    assert!(st.success());
    let mut buf = shr::RecvBuf::new();
    assert_eq!(
        q.remove(&mut buf).unwrap().unwrap().bytes(),
        b"restart server"
    );
    // A missing queue is a failure of its own.
    let st = testproc(&["--send-command", "pinout_test_no_such_queue", "x"])
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(3));
}
