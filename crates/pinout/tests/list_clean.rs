//! `pinout list` and `pinout clean`, through the real binary, against
//! real objects in `/dev/shm` and real processes.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};

use shr::testing::ShmGuard;
use shr::{Mode, Queue};

fn pinout(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pinout"))
        .args(args)
        .env_remove("PINOUT_INSTANCE")
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The pid of a process that has exited and been reaped: a dead pinout.
fn dead_pid() -> u32 {
    let mut child = Command::new("/bin/true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// A process as an instance of `<app>_<owner>` would be: in its own
/// process group, carrying the marker.
fn survivor(app: &str, owner: u32) -> Child {
    Command::new("/bin/sleep")
        .arg("600")
        .env("PINOUT_INSTANCE", format!("{app}_{owner}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap()
}

/// Kills and reaps a child when dropped, so a failed test leaves nothing.
struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn manifest(app: &str, owner: u32, lines: &[String]) -> ShmGuard {
    let name = format!("pinout_ctl_{app}_{owner}.manifest");
    let mut body = format!("pinout {app} {owner} 1\n");
    for l in lines {
        body.push_str(l);
        body.push('\n');
    }
    std::fs::write(Path::new("/dev/shm").join(&name), body).unwrap();
    ShmGuard::for_name(name)
}

/// verifies: CLI-1c, CLI-1d, NF-7a, P-15a, CLI-3; spec: §14.2, §15.3
///
/// pinout was killed uncatchably. `list` shows the instance as dead;
/// `clean` stops its surviving process and destroys its objects; a second
/// `clean` is a no-op.
#[test]
fn list_and_clean_after_pinout_was_killed() {
    let owner = dead_pid();
    let app = format!("it{}-clean", std::process::id());
    let ctl = ShmGuard::for_name(format!("pinout_ctl_{app}_{owner}"));
    let (owned, kept) = (ShmGuard::new(), ShmGuard::new());
    drop(Queue::create(ctl.name(), 8, Mode::ReadWrite).unwrap());
    drop(Queue::create(owned.name(), 8, Mode::ReadWrite).unwrap());
    drop(shr::Map::create(kept.name(), 0).unwrap());
    let mut child = Reap(survivor(&app, owner));
    let man = manifest(
        &app,
        owner,
        &[
            format!("queue {} control control", ctl.name()),
            format!("queue {} owned work_q", owned.name()),
            format!("map {} persist settings", kept.name()),
            format!("proc server 0 {}", child.0.id()),
        ],
    );

    // list: text and JSON.
    let out = pinout(&["list"]);
    assert_eq!(out.status.code(), Some(0));
    let line = text(&out.stdout)
        .lines()
        .find(|l| l.starts_with(&app))
        .unwrap()
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(
        line,
        [app.clone(), owner.to_string(), "dead".into(), "-".into()]
    );
    let out = pinout(&["list", "--json"]);
    let all: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(all["v"], 1);
    let mine = all["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == app.as_str())
        .unwrap();
    assert_eq!(
        *mine,
        serde_json::json!({"id": app, "pid": owner, "alive": false, "uptime_s": null})
    );

    // clean.
    let out = pinout(&["clean", &app]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(
        said.contains(&format!("stopped processes: {}", child.0.id())),
        "{said}"
    );
    assert!(
        said.contains(&format!("removed {}", owned.name())),
        "{said}"
    );
    assert!(said.contains(&format!("removed {}", ctl.name())), "{said}");
    assert!(!said.contains("no manifest"), "{said}");
    // The process was terminated, not killed: it got SIGTERM first.
    let status = child.0.wait().unwrap();
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(15)
    );
    assert!(!ctl.exists() && !owned.exists() && !man.exists());
    assert!(kept.exists(), "a persistent object is never destroyed");

    // Nothing is listed any more, and cleaning again does nothing.
    assert!(!text(&pinout(&["list"]).stdout).contains(&app));
    for target in [app.clone(), format!("{app}:{owner}")] {
        let out = pinout(&["clean", &target]);
        assert_eq!(out.status.code(), Some(0));
        assert!(
            text(&out.stdout).contains("nothing to clean"),
            "{}",
            text(&out.stdout)
        );
    }
}

/// verifies: CLI-1d; spec: §8.3, §15.3
///
/// The reply queues of commands that were killed are removed, with or
/// without an instance to clean; those of a running command, and of
/// another application, are not.
#[test]
fn clean_removes_the_reply_queues_of_killed_commands() {
    let app = format!("it{}-reply", std::process::id());
    let reply = |app: &str, pid: u32, seq: u32| {
        let guard = ShmGuard::for_name(format!("pinout_reply_{app}_{pid}_{seq}"));
        drop(Queue::create(guard.name(), 16, Mode::Read).unwrap());
        guard
    };
    let dead = dead_pid();
    let running = reply(&app, std::process::id(), 1);
    let other = reply(&format!("{app}_x"), dead, 1);
    let left = [reply(&app, dead, 1), reply(&app, dead, 2)];

    let out = pinout(&["clean", &app]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    for q in &left {
        assert!(!q.exists());
        assert!(
            said.contains(&format!("{app}: removed {}", q.name())),
            "{said}"
        );
    }
    assert!(running.exists() && other.exists(), "{said}");
    let said = text(&pinout(&["clean", &app]).stdout);
    assert!(said.contains("nothing to clean"), "{said}");

    // Beside a dead instance.
    let ctl = ShmGuard::for_name(format!("pinout_ctl_{app}_{dead}"));
    drop(Queue::create(ctl.name(), 8, Mode::ReadWrite).unwrap());
    let left = reply(&app, dead, 3);
    let out = pinout(&["clean", &format!("{app}:{dead}")]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(!ctl.exists() && !left.exists());
    assert!(running.exists() && other.exists());
}

/// verifies: CLI-1d, NF-7a; spec: §5.5
#[test]
fn clean_without_a_manifest_says_it_used_the_fallback() {
    let owner = dead_pid();
    let app = format!("it{}-nomanifest", std::process::id());
    let ctl = ShmGuard::for_name(format!("pinout_ctl_{app}_{owner}"));
    drop(Queue::create(ctl.name(), 8, Mode::ReadWrite).unwrap());
    let out = pinout(&["clean", &format!("{app}:{owner}")]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("no manifest found"));
    assert!(!ctl.exists());
}

/// verifies: CLI-1g, CLI-3; spec: §14.1
#[test]
fn two_instances_of_one_application_must_be_told_apart() {
    let app = format!("it{}-twins", std::process::id());
    let (a, b) = (dead_pid(), dead_pid());
    let qa = ShmGuard::for_name(format!("pinout_ctl_{app}_{a}"));
    let qb = ShmGuard::for_name(format!("pinout_ctl_{app}_{b}"));
    drop(Queue::create(qa.name(), 8, Mode::ReadWrite).unwrap());
    drop(Queue::create(qb.name(), 8, Mode::ReadWrite).unwrap());
    let ma = manifest(&app, a, &[format!("queue {} control control", qa.name())]);
    let mb = manifest(&app, b, &[format!("queue {} control control", qb.name())]);

    let out = pinout(&["clean", &app]);
    assert_eq!(out.status.code(), Some(4));
    let err = text(&out.stderr);
    assert!(err.contains(&format!("name one as {app}:<pid>")), "{err}");
    assert!(
        err.contains(&a.to_string()) && err.contains(&b.to_string()),
        "{err}"
    );
    assert!(qa.exists() && qb.exists());

    assert_eq!(
        pinout(&["clean", &format!("{app}:{a}")]).status.code(),
        Some(0)
    );
    assert!(!qa.exists() && !ma.exists());
    assert!(qb.exists() && mb.exists());
    assert_eq!(pinout(&["clean", &app]).status.code(), Some(0));
    assert!(!qb.exists() && !mb.exists());
}

/// verifies: CLI-3; spec: §15.1
#[test]
fn a_malformed_target_is_a_usage_error() {
    let out = pinout(&["clean", "Not/An:Id"]);
    assert_eq!(out.status.code(), Some(64));
    assert!(text(&out.stderr).contains("expected <app_id> or <app_id>:<pid>"));
    assert_eq!(pinout(&["clean"]).status.code(), Some(64));
}

/// verifies: CLI-1c, CLI-1d; spec: §14.2
///
/// A pinout that runs from an executable with another name, reached
/// through a symbolic link, is known for a live one: `clean` does not
/// touch its application.
#[test]
fn a_pinout_with_another_name_is_alive() {
    // A hard link, not a copy: a copy is open for writing for a moment, and
    // a child that another test forks just then keeps it open, so that
    // starting it can fail with "text file busy". A hard link needs the
    // file system the binary is on.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let exe = dir.path().join("pinout-9.9.9");
    std::fs::hard_link(env!("CARGO_BIN_EXE_pinout"), &exe).unwrap();
    let link = dir.path().join("pinout");
    std::os::unix::fs::symlink(&exe, &link).unwrap();
    let app = format!("t{}_renamed", std::process::id());
    let config = dir.path().join("app.toml");
    std::fs::write(
        &config,
        format!(
            "format = 1\n[app]\nid = \"{app}\"\n[objects]\nq = {{}}\n\
             [[stage]]\nname = \"main\"\ngroups = [\"g\"]\n[process.g]\n\
             instances = 1\nworking_dir = \"/tmp\"\nexec = \"/bin/sleep\"\n\
             args = \"600\"\nsettle = \"20ms\"\n"
        ),
    )
    .unwrap();
    let log = dir.path().join("log");
    let mut owner = Command::new(&link)
        .arg("run")
        .arg(&config)
        .env_remove("PINOUT_INSTANCE")
        .stdout(std::fs::File::create(&log).unwrap())
        .stderr(std::fs::File::options().append(true).open(&log).unwrap())
        .spawn()
        .unwrap();
    let target = format!("{app}:{}", owner.id());
    let object = format!("q_{}", owner.id());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let running = || {
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("application is running")
    };
    while !running() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let list = text(&pinout(&["list"]).stdout);
    let clean = pinout(&["clean", &target]);
    let kept = shr::name_exists(&object);
    // Shut it down before anything is asserted.
    let stop = Command::new("kill")
        .args(["-TERM", &owner.id().to_string()])
        .status()
        .unwrap();
    let ended = owner.wait().unwrap();
    let line = list.lines().find(|l| l.starts_with(&app));
    assert!(line.is_some_and(|l| l.contains("alive")), "{list}");
    assert_eq!(clean.status.code(), Some(2), "{clean:?}");
    assert!(text(&clean.stderr).contains("is running"), "{clean:?}");
    assert!(kept);
    assert!(
        stop.success() && ended.success(),
        "{ended:?}: {}",
        std::fs::read_to_string(&log).unwrap()
    );
}
