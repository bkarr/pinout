//! Integration scenarios (TESTING §8.3): the real `pinout` binary, real
//! libshr objects and `pinout-testproc` as every kind of component. One
//! test function per scenario of the catalogue.
//!
//! The performance measurements in `perf` are `#[ignore]`d; run them with
//! `cargo test -p pinout --release --test it -- --ignored --test-threads=1`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::string_slice,
    reason = "test code: a failed assumption should fail the test"
)]
#![cfg_attr(
    not(feature = "p2"),
    allow(
        dead_code,
        unused_imports,
        reason = "helpers of the scenarios that need the P2 features"
    )
)]

#[cfg(feature = "p2")]
mod cross;
#[cfg(feature = "p2")]
mod examples;
mod harness;
#[cfg(feature = "p2")]
mod m6;
mod more;
#[cfg(feature = "p2")]
mod p2;
#[cfg(feature = "p2")]
mod p2b;
mod perf;
#[cfg(feature = "p2")]
mod soak;

use std::process::Command;
use std::time::{Duration, Instant};

use harness::{
    Clock, Run, alive, free_port, header, http_get, is_inst, kill, msg, pinout_bin, shm_names,
    ts_millis, wait_file, wait_pid_file, wait_until,
};
use serde_json::Value;

/// A group of one instance that hangs until it is stopped.
const KEEP: &str = r#"
[process.keep]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
"#;

fn stage_started(r: &Value, stage: &str) -> bool {
    msg(r) == "stage-started" && r["fields"]["stage"] == stage
}

fn stage_stopped(r: &Value, stage: &str) -> bool {
    msg(r) == "stage-stopped" && r["fields"]["stage"] == stage
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// verifies: ST-2, ST-3; spec: §6.2, §6.3
///
/// IT-01: three stages start in order, each waiting for the one before to
/// be ready, and stop in reverse.
#[test]
fn it_01_stages_start_in_order_and_stop_in_reverse() {
    let mut body = String::new();
    for (stage, group) in [("s1", "a"), ("s2", "b"), ("s3", "c")] {
        body.push_str(&format!(
            r#"
[[stage]]
name = "{stage}"
groups = ["{group}"]

[process.{group}]
instances = 2
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--ready-after 150ms --ready-file {{dir}}/{group}.ready --hang"

[process.{group}.ready]
command = "test -f {{dir}}/{group}.ready"
interval = "20ms"
retries = 500
"#
        ));
    }
    let mut run = Run::start("it01", &body);
    let (running, _) = run.wait_running();
    let records = run.records();
    let pos = |what: &str, pred: &dyn Fn(&Value) -> bool| {
        records
            .iter()
            .position(pred)
            .unwrap_or_else(|| panic!("no record: {what}"))
    };
    let last = |what: &str, pred: &dyn Fn(&Value) -> bool| {
        records
            .iter()
            .rposition(pred)
            .unwrap_or_else(|| panic!("no record: {what}"))
    };
    let mut before = 0;
    for (stage, group) in [("s1", "a"), ("s2", "b"), ("s3", "c")] {
        let first_start = pos("started", &|r| r["group"] == group && msg(r) == "started");
        let last_ready = last("ready", &|r| r["group"] == group && msg(r) == "ready");
        let started = pos("stage-started", &|r| stage_started(r, stage));
        // The stage begins only after the one before has started, and has
        // started only when every instance is ready.
        assert!(before <= first_start, "{group} was started too early");
        assert!(
            last_ready < started,
            "{stage} started before {group} was ready"
        );
        before = started;
    }
    assert!(before < running);

    let mark = run.mark();
    run.shutdown(0);
    let records = run.records();
    let after = |pred: &dyn Fn(&Value) -> bool| {
        records
            .iter()
            .enumerate()
            .skip(mark)
            .filter(|(_, r)| pred(r))
            .map(|(i, _)| i)
            .collect::<Vec<_>>()
    };
    let mut stage_done = mark;
    for (stage, group) in [("s3", "c"), ("s2", "b"), ("s1", "a")] {
        let steps = after(&|r| r["group"] == group && msg(r).starts_with("stop step"));
        let exits = after(&|r| r["group"] == group && msg(r).starts_with("exited:"));
        let stopped = after(&|r| stage_stopped(r, stage));
        assert_eq!(
            (steps.len(), exits.len(), stopped.len()),
            (2, 2, 1),
            "{stage}"
        );
        // Nothing of this stage is touched before the stage above is down.
        assert!(steps[0] > stage_done, "{group} was stopped too early");
        assert!(exits[1] < stopped[0]);
        stage_done = stopped[0];
    }
}

/// verifies: S-1, S-2, S-4, S-4a; spec: §7.6
///
/// IT-02: a crashing instance is restarted with doubling backoff, and
/// given up after N failures in the window.
#[test]
fn it_02_crash_restart_backoff_and_give_up() {
    let body = format!(
        r#"
[[stage]]
name = "main"
groups = ["a", "keep"]
{KEEP}
[process.a]
instances = 1
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--crash-after 150ms --exit-code 7"
settle = "20ms"

[process.a.supervise]
backoff_initial = "200ms"
backoff_max = "1s"
give_up_after = 4
give_up_window = "1m"
"#
    );
    let clock = Clock::start();
    let mut run = Run::start("it02", &body);
    run.wait_running();
    run.wait_msg("giving up after 4 failures");
    run.wait_inst(0, "a", 0, "failed");
    let records = run.records();
    let of_a = |m: &dyn Fn(&str) -> bool| -> Vec<&Value> {
        records
            .iter()
            .filter(|r| is_inst(r, "a", 0) && m(msg(r)))
            .collect()
    };
    let exits = of_a(&|m| m.starts_with("exited:"));
    let starts = of_a(&|m| m == "started");
    assert_eq!(exits.len(), 4, "four failures, then no more launches");
    assert_eq!(starts.len(), 4);
    for e in &exits {
        assert_eq!(
            msg(e),
            "exited: exit status 7",
            "the status is logged (S-1)"
        );
    }
    // Backoff after the k-th failure: min(max, initial × 2^(k-1)).
    for (k, expected) in [(1usize, 200i64), (2, 400), (3, 800)] {
        let waited = ts_millis(starts[k]) - ts_millis(exits[k - 1]);
        assert!(
            (expected - 5..expected + 300).contains(&waited) || clock.was_set(),
            "backoff {k}: waited {waited} ms, expected about {expected} ms"
        );
    }
    // A group that is not critical leaves the application degraded.
    run.wait_msg("application is degraded");
    assert!(!run.exited());
    run.shutdown(0);
}

/// verifies: S-5, S-5a; spec: §7.6
///
/// IT-03: a failed instance of a critical group shuts the application
/// down with exit 2; with `min_ready` only when too few are left.
#[test]
fn it_03_critical_failure_shuts_down_with_exit_2() {
    let body = format!(
        r#"
[[stage]]
name = "main"
groups = ["a", "keep"]
{KEEP}
[process.a]
instances = 1
critical = true
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--crash-after 200ms"
settle = "20ms"

[process.a.supervise]
give_up_after = 1
"#
    );
    let mut run = Run::start("it03a", &body);
    run.wait_running();
    run.wait_msg("critical instance");
    assert_eq!(run.wait_exit(), Some(2));
    // The rest was stopped in order on the way out.
    assert!(
        run.find(|r| is_inst(r, "keep", 0) && msg(r) == "stopped")
            .is_some()
    );
    drop(run);

    let body = r#"
[[stage]]
name = "main"
groups = ["w"]

[process.w]
instances = 3
critical = { min_ready = 2 }
restart = "never"
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
"#;
    let mut run = Run::start("it03b", body);
    run.wait_running();
    // One failure: two are still ready, which is enough.
    kill(run.pid_of(0, "w", 0), "KILL");
    run.wait_inst(0, "w", 0, "failed");
    run.wait_msg("application is degraded");
    assert!(!run.exited());
    // A second one: below the threshold.
    kill(run.pid_of(0, "w", 1), "KILL");
    run.wait_inst(0, "w", 1, "failed");
    assert_eq!(run.wait_exit(), Some(2));
}

/// verifies: S-5b, O-4, O-4a; spec: §12.4
///
/// IT-04: `/health` is 503 while starting, 200 when running, 503 when a
/// non-critical instance has failed, and 200 again once it is back.
#[test]
fn it_04_degraded_health_and_recovery() {
    let port = free_port();
    let body = format!(
        r#"
[app.health]
address = "127.0.0.1"
port = {port}

[[stage]]
name = "main"
groups = ["a", "slow"]

[process.a]
instances = 1
restart = "never"
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--hang"
settle = "20ms"

[process.slow]
instances = 1
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--hang"

[process.slow.ready]
command = "test -f {{dir}}/go"
interval = "20ms"
retries = 2000
"#
    );
    let mut run = Run::start("it04", &body);
    let health = || http_get(port, "/health");
    // Starting: the endpoint is up before the first stage is.
    wait_until("the health endpoint", || health().is_some());
    assert_eq!(health(), Some((503, "starting\n".to_owned())));
    assert_eq!(http_get(port, "/nothing").map(|r| r.0), Some(404));
    // The same listener is the detail address here: the documents are
    // served, also while starting.
    let (code, body) = http_get(port, "/status").unwrap();
    if cfg!(feature = "p2") {
        assert_eq!(code, 200, "{body}");
        let doc: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(doc["app"]["state"], "starting");
    } else {
        assert_eq!(code, 404, "the documents are a P2 feature");
    }
    std::fs::write(run.path("go"), "").unwrap();
    run.wait_running();
    wait_until("health 200", || {
        health() == Some((200, "running\n".to_owned()))
    });

    kill(run.pid_of(0, "a", 0), "KILL");
    run.wait_msg("application is degraded");
    wait_until("health 503", || {
        health() == Some((503, "degraded\n".to_owned()))
    });

    let mark = run.mark();
    run.ctl_ok(&["start", "a"]);
    run.wait_inst(mark, "a", 0, "ready");
    wait_until("health 200 again", || {
        health() == Some((200, "running\n".to_owned()))
    });
    run.shutdown(0);
}

/// verifies: P-8, P-8a, P-10; spec: §7.5
///
/// IT-06: the stop steps run in order, each after its wait; a process
/// that ignores SIGTERM gets SIGKILL after the grace period.
#[test]
fn it_06_stop_steps_in_order_then_sigkill_after_grace() {
    let body = r#"
[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--ignore-term --hang"
settle = "20ms"
stop = [
  { action = "shell", command = "date +%s%N > {dir}/step1" },
  { action = "shell", command = "test -f {dir}/step1 && date +%s%N > {dir}/step2", wait = "150ms" },
  { action = "terminate", wait = "150ms" },
]

[process.a.supervise]
grace_min = "400ms"
"#;
    let clock = Clock::start();
    let mut run = Run::start("it06", body);
    run.wait_running();
    let mark = run.mark();
    let out = run.ctl_ok(&["stop", "a"]);
    assert!(out.contains("stop"), "{out}");
    let (step1, r1) = run.wait_after(mark, "step 1", |r| msg(r).starts_with("stop step: shell"));
    let (step2, r2) = run.wait_after(step1 + 1, "step 2", |r| {
        msg(r).starts_with("stop step: shell")
    });
    let (term, r3) = run.wait_after(step2 + 1, "terminate", |r| msg(r) == "stop step: terminate");
    let (forced, r4) = run.wait_after(term + 1, "SIGKILL", |r| msg(r).contains("sending SIGKILL"));
    let (_, exit) = run.wait_after(forced, "exit", |r| msg(r).starts_with("exited:"));
    assert_eq!(msg(&exit), "exited: signal 9 (SIGKILL)");
    run.wait_inst(mark, "a", 0, "stopped");
    // Each step waited for the exit first (P-8a) …
    assert!(ts_millis(&r2) - ts_millis(&r1) >= 145 || clock.was_set());
    assert!(ts_millis(&r3) - ts_millis(&r2) >= 145 || clock.was_set());
    // … and the kill came after max(2 × longest wait, grace_min) (P-10).
    let grace = ts_millis(&r4) - ts_millis(&r3);
    assert!(
        (395..1500).contains(&grace) || clock.was_set(),
        "grace was {grace} ms"
    );
    let stamp = |name: &str| wait_file(&run.path(name)).trim().parse::<u128>().unwrap();
    // Step 2 ran only if step 1's file was there. A `date` without `%N`
    // (BusyBox) gives whole seconds, so the stamps may be equal.
    assert!(stamp("step1") <= stamp("step2") || clock.was_set());
    // Stopped by command: not a failure, and it stays stopped (C-2b).
    assert!(run.find(|r| msg(r).contains("degraded")).is_none());
    run.shutdown(0);
}

/// verifies: S-6, SO-4a; spec: §6.3
///
/// IT-07: a failed start in stage 2 stops stage 1, destroys every object
/// and exits 2.
#[test]
fn it_07_startup_failure_in_stage_two_aborts() {
    let body = r#"
[objects]
work_q = { max_depth = 4 }
shared = { ownership = "exported", name = "x{id}_shared" }

[[stage]]
name = "one"
groups = ["a"]

[[stage]]
name = "two"
groups = ["b"]

[process.a]
instances = 2
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[process.b]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--exit-code 3"
settle = "5s"
"#;
    let mut run = Run::start("it07", body);
    let (failed, _) = run.wait_msg("exited during startup");
    assert_eq!(run.wait_exit(), Some(2));
    assert!(run.find(|r| msg(r) == "application is running").is_none());
    for index in 0..2 {
        let (stopped, _) = run.wait_inst(0, "a", index, "stopped");
        assert!(stopped > failed);
    }
    let destroyed = run
        .records()
        .iter()
        .filter(|r| msg(r).starts_with("destroyed "))
        .count();
    assert_eq!(destroyed, 3, "control queue, work_q and shared");
    assert_eq!(shm_names(&run.id), Vec::<String>::new());
}

/// verifies: P-14, P-15; spec: §7.2, §7.5
///
/// IT-08: a shell wrapper and everything it forked die with the group
/// signal; when pinout itself is killed, a group with `death_signal`
/// gets that signal.
#[test]
fn it_08_process_groups_and_death_signal() {
    let body = r#"
[[stage]]
name = "main"
groups = ["wrap", "dies"]

[process.wrap]
instances = 1
working_dir = "{dir}"
exec = "/bin/sh"
args = '''-c "{testproc} --write-pid {dir}/one --hang & {testproc} --write-pid {dir}/two --fork-child --hang & wait"'''
settle = "20ms"

[process.dies]
instances = 1
death_signal = "SIGTERM"
working_dir = "{dir}"
exec = "{testproc}"
args = "--write-pid {dir}/dies --hang"
settle = "20ms"
"#;
    let mut run = Run::start("it08", body);
    run.wait_running();
    let wrapper = run.pid_of(0, "wrap", 0);
    let children = [
        wait_pid_file(&run.path("one")),
        wait_pid_file(&run.path("two")),
        wait_pid_file(&run.path("two.child")),
    ];
    assert!(children.iter().all(|p| alive(*p)));
    run.ctl_ok(&["stop", "wrap"]);
    run.wait_inst(0, "wrap", 0, "stopped");
    wait_until("the wrapper's whole group to be gone", || {
        !alive(wrapper) && children.iter().all(|p| !alive(*p))
    });

    // pinout dies without a chance to do anything.
    let dies = wait_pid_file(&run.path("dies"));
    assert!(alive(dies));
    run.expect_leftovers = true;
    run.signal("KILL");
    assert_eq!(run.wait_exit(), None);
    wait_until("the death signal", || !alive(dies));
}

/// verifies: NF-7a, CLI-1d; spec: §15.3
///
/// IT-09: after `kill -9` of pinout, `pinout clean` stops the processes
/// and removes the objects; a second clean finds nothing to do.
#[test]
fn it_09_clean_after_sigkill() {
    let body = r#"
[objects]
work_q = { max_depth = 4 }
shared = { ownership = "exported", name = "x{id}_shared" }

[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 3
working_dir = "{dir}"
exec = "{testproc}"
args = "--fork-child --hang"
settle = "20ms"
"#;
    let mut run = Run::start("it09", body);
    run.wait_running();
    let pids: Vec<u32> = (0..3).map(|i| run.pid_of(0, "a", i)).collect();
    // The manifest has caught up with the launches (within 100 ms).
    let manifest = format!("/dev/shm/{}.manifest", run.control_queue());
    wait_until("the manifest's proc lines", || {
        std::fs::read_to_string(&manifest)
            .is_ok_and(|m| m.lines().filter(|l| l.starts_with("proc ")).count() == 3)
    });
    run.expect_leftovers = true;
    run.signal("KILL");
    assert_eq!(run.wait_exit(), None);
    let (names, procs) = run.leftovers();
    assert!(
        names.len() >= 4,
        "control queue, manifest, two objects: {names:?}"
    );
    assert_eq!(procs.len(), 6, "three instances and their children");

    let list = Command::new(pinout_bin()).arg("list").output().unwrap();
    let line = text(&list.stdout)
        .lines()
        .find(|l| l.contains(&run.id))
        .map(str::to_owned)
        .expect("the dead instance is listed");
    assert!(line.contains("dead"), "{line}");

    let clean = |target: &str| {
        Command::new(pinout_bin())
            .args(["clean", target])
            .output()
            .unwrap()
    };
    let first = clean(&run.id);
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    assert_eq!(run.leftovers(), (Vec::new(), Vec::new()));
    assert!(pids.iter().all(|p| !alive(*p)));
    let second = clean(&run.target());
    assert_eq!(second.status.code(), Some(0), "{}", text(&second.stderr));
    assert!(
        text(&second.stdout).contains("nothing"),
        "{}",
        text(&second.stdout)
    );
}

/// Starts a process that gets the pid `want`, by setting the kernel's
/// next pid. `None` if this system does not allow it or another process
/// took the pid first.
fn process_with_pid(want: u32) -> Option<std::process::Child> {
    use std::os::unix::process::CommandExt;
    for _ in 0..20 {
        if std::fs::write("/proc/sys/kernel/ns_last_pid", (want - 1).to_string()).is_err() {
            return None;
        }
        let mut child = Command::new("/bin/sleep")
            .arg("600")
            .process_group(0)
            .spawn()
            .ok()?;
        if child.id() == want {
            return Some(child);
        }
        let _ = child.kill();
        let _ = child.wait();
        if alive(want) {
            return None;
        }
    }
    None
}

/// verifies: P-10a; spec: §7.5
///
/// IT-10: once a stopped leader has been reaped, its pid may belong to
/// anyone. An unrelated process is given that very pid (and process
/// group), and pinout is then made to stop, restart and kill the slot it
/// once ran there: the bystander must never be signalled.
///
/// Where the kernel does not let the test choose a pid, the bystander
/// part is skipped and only the slot's behaviour is checked.
#[test]
fn it_10_a_reused_pid_is_never_signalled() {
    let body = r#"
[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--ignore-term --hang"
settle = "20ms"
stop = [{ action = "terminate" }, { action = "kill", wait = "1s" }]
"#;
    // The wait before the kill step is the time the second signal below
    // has to arrive in, also on a busy machine.
    let mut run = Run::start("it10", body);
    run.wait_running();
    let old = run.pid_of(0, "a", 0);
    run.ctl_ok(&["stop", "a"]);
    let (stopped, _) = run.wait_inst(0, "a", 0, "stopped");
    assert!(!alive(old));

    let mut bystander = process_with_pid(old);
    if bystander.is_none() {
        eprintln!("it_10: cannot choose a pid here; the bystander check is skipped");
    }
    // Everything that could send a signal to the slot's old process.
    let _ = run.ctl(&["stop", "a"]);
    run.ctl_ok(&["restart", "a"]);
    let new = run.pid_of(stopped, "a", 0);
    assert_ne!(new, old);
    run.wait_inst(stopped, "a", 0, "ready");
    // The second signal is sent once the first has been acted on (the
    // stop step of this shutdown, not of the stops above): two signals
    // in a row could reach pinout as one.
    let mark = run.mark();
    run.signal("TERM");
    run.wait_after(mark, "the shutdown's stop step", |r| {
        msg(r).contains("stop step: terminate")
    });
    run.signal("TERM");
    assert_eq!(run.wait_exit(), Some(2), "escalated");
    if let Some(child) = bystander.as_mut() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the process that reused pid {old} was signalled"
        );
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

/// verifies: P-10c; spec: §7.2
///
/// IT-11: a restart never launches the new process before the old one
/// has exited, however long that takes.
#[test]
fn it_11_no_relaunch_before_exit() {
    let body = r#"
[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--ignore-term --hang"
settle = "20ms"
stop = [{ action = "terminate" }, { action = "kill", wait = "600ms" }]
"#;
    let mut run = Run::start("it11", body);
    run.wait_running();
    let old = run.pid_of(0, "a", 0);
    let mark = run.mark();
    let begun = Instant::now();
    let out = run.ctl_ok(&["restart", "a"]);
    assert!(out.contains("restart"), "{out}");
    let (exit, _) = run.wait_after(mark, "the old exit", |r| {
        is_inst(r, "a", 0) && msg(r).starts_with("exited:") && r["pid"] == old
    });
    let (start, started) = run.wait_after(mark, "the new start", |r| {
        is_inst(r, "a", 0) && msg(r) == "started"
    });
    assert!(exit < start, "relaunched before the old process had exited");
    assert_ne!(started["pid"], old);
    assert!(!alive(old));
    assert!(begun.elapsed() >= Duration::from_millis(600));
    run.wait_inst(start, "a", 0, "ready");
    run.signal("TERM");
    run.signal("TERM");
    run.wait_exit();
}

/// verifies: P-5, P-6, P-6b; spec: §7.3
///
/// IT-12: the pre-check gates the launch and is retried; each attempt of
/// the ready check has its own timeout; a pre-check that never passes
/// fails the start.
#[test]
fn it_12_pre_check_and_ready_check() {
    let body = r#"
[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--write-pid {dir}/a.pid --hang"

[process.a.pre_check]
command = "test -f {dir}/go"
retries = 1000
interval = "30ms"

[process.a.ready]
command = "test -f {dir}/ok || sleep 30"
timeout = "150ms"
interval = "20ms"
retries = 1000
"#;
    let clock = Clock::start();
    let mut run = Run::start("it12a", body);
    // Not launched while the pre-check fails.
    let (first, _) = run.wait_msg("pre-check not passed");
    run.wait_after(first + 1, "a second attempt", |r| {
        msg(r).contains("pre-check not passed")
    });
    assert!(!run.path("a.pid").exists());
    assert!(run.find(|r| msg(r) == "started").is_none());
    std::fs::write(run.path("go"), "").unwrap();
    run.wait_inst(0, "a", 0, "started");

    // Each attempt of the ready check is cut off at its own timeout.
    let timed_out = |r: &Value| msg(r).contains("ready check not passed: timed out");
    let (t1, r1) = run.wait_for("a ready attempt to time out", timed_out);
    let (_, r2) = run.wait_after(t1 + 1, "another one", timed_out);
    let apart = ts_millis(&r2) - ts_millis(&r1);
    assert!(
        (150..1500).contains(&apart) || clock.was_set(),
        "attempts {apart} ms apart"
    );
    assert!(run.find(|r| msg(r) == "ready").is_none());
    std::fs::write(run.path("ok"), "").unwrap();
    run.wait_inst(0, "a", 0, "ready");
    run.wait_running();
    run.shutdown(0);
    drop(run);

    let body = r#"
[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--write-pid {dir}/a.pid --hang"

[process.a.pre_check]
command = "exit 4"
retries = 2
interval = "20ms"
"#;
    let mut run = Run::start("it12b", body);
    run.wait_msg("pre-check failed: exit status 4 (attempt 3 of 3)");
    assert_eq!(run.wait_exit(), Some(2));
    assert!(!run.path("a.pid").exists(), "nothing was launched");
}

/// verifies: P-7, P-7d; spec: §7.3, §7.4
///
/// IT-13: an on-ready action writes its fields to a queue; a required
/// action that fails fails the start.
#[test]
fn it_13_on_ready_actions() {
    let body = r#"
[objects]
token_q = { max_depth = 8 }

[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 2
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[process.a.vars]
n = { counter = { start = 7 } }

[[process.a.on_ready]]
queue = "${token_q}"
fields = ["slot${n}", "${pinout.instance_pid}", "${pinout.app_id}"]
"#;
    let mut run = Run::start("it13a", body);
    run.wait_running();
    let pids = [run.pid_of(0, "a", 0), run.pid_of(0, "a", 1)];
    let q = shr::Queue::open(&format!("token_q_{}", run.pid), shr::Mode::Read).unwrap();
    let mut buf = shr::RecvBuf::new();
    let mut seen = Vec::new();
    for _ in 0..2 {
        let item = q
            .remove_timeout(&mut buf, harness::TIMEOUT)
            .unwrap()
            .unwrap();
        let fields: Vec<String> = item
            .fields
            .iter()
            .map(|(ty, bytes)| {
                assert_eq!(ty, shr::Type::Utf8);
                text(bytes)
            })
            .collect();
        seen.push(fields);
    }
    seen.sort();
    assert_eq!(
        seen,
        [
            vec!["slot7".to_owned(), pids[0].to_string(), run.id.clone()],
            vec!["slot8".to_owned(), pids[1].to_string(), run.id.clone()],
        ]
    );
    assert!(q.remove(&mut buf).unwrap().is_none());
    drop(q);
    run.shutdown(0);
    drop(run);

    // The queue holds one item; the second, required, write must fail.
    let body = r#"
[objects]
token_q = { max_depth = 1 }

[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[[process.a.on_ready]]
queue = "${token_q}"
fields = ["first"]

[[process.a.on_ready]]
queue = "${token_q}"
fields = ["second"]
required = true
"#;
    let mut run = Run::start("it13b", body);
    run.wait_msg("required on-ready action failed");
    assert_eq!(run.wait_exit(), Some(2));
    assert!(run.find(|r| msg(r) == "application is running").is_none());
    // The process that was already running was stopped first.
    run.wait_inst(0, "a", 0, "stopped");
}

/// The value of `NAME=` in the lines an instance printed, at or after
/// `mark`.
fn printed(run: &Run, mark: usize, group: &str, index: u64, name: &str) -> String {
    let prefix = format!("{name}=");
    let (_, r) = run.wait_after(mark, &prefix, |r| {
        is_inst(r, group, index) && msg(r).starts_with(&prefix)
    });
    msg(&r)[prefix.len()..].to_owned()
}

/// verifies: NS-3, P-9c, CFG-6; spec: §4.4
///
/// IT-14: each instance draws its own port; a restarted instance keeps
/// the one it had; a variable given on the command line wins.
#[test]
fn it_14_variables_pinned_across_restarts() {
    let body = r#"
[vars]
region = "dev"
port_base = 29000

[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 3
working_dir = "{dir}"
exec = "{testproc}"
args = "--print-env --hang"
env = { PORT = "${port}", REGION = "${region}", SLOT = "${pinout.instance}" }
settle = "20ms"

[process.a.vars]
port = { counter = { start = "${port_base}" } }
"#;
    let config = format!("{}{body}", header(""));
    let mut run = Run::start_with("it14", &config, &["region=eu9", "port_base=31000"]);
    run.wait_running();
    let mut ports = Vec::new();
    for i in 0..3 {
        assert_eq!(printed(&run, 0, "a", i, "REGION"), "eu9");
        ports.push(printed(&run, 0, "a", i, "PORT"));
    }
    let mut sorted = ports.clone();
    sorted.sort();
    assert_eq!(sorted, ["31000", "31001", "31002"]);

    let mark = run.mark();
    run.ctl_ok(&["restart", "a", "#1"]);
    run.wait_inst(mark, "a", 1, "ready");
    assert_eq!(
        printed(&run, mark, "a", 1, "PORT"),
        ports[1],
        "pinned (P-9c)"
    );
    // A crash keeps it too.
    let mark = run.mark();
    kill(run.pid_of(0, "a", 2), "KILL");
    run.wait_inst(mark, "a", 2, "ready");
    assert_eq!(printed(&run, mark, "a", 2, "PORT"), ports[2]);
    run.shutdown(0);
}

/// verifies: P-11, P-11a, P-12, P-15a; spec: §7.2
///
/// IT-15: the three `inherit_env` modes, the `PINOUT_*` markers, and
/// limits and niceness applied to the child.
#[test]
fn it_15_environment_limits_and_nice() {
    let body = r#"
[[stage]]
name = "main"
groups = ["all", "none", "some"]

[process.all]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--print-env --print-limits --hang"
env = { OWN = "x${pinout.instance}" }
nice = 5
limits = { nofile = 256, core = 0 }
settle = "20ms"

[process.none]
instances = 1
inherit_env = "none"
working_dir = "{dir}"
exec = "{testproc}"
args = "--print-env --print-limits --hang"
env = { OWN = "y" }
settle = "20ms"

[process.some]
instances = 2
inherit_env = ["IT15_KEEP", "IT15_PRE*"]
working_dir = "{dir}"
exec = "{testproc}"
args = "--print-env --hang"
settle = "20ms"
"#;
    let id = harness::unique_id("it15");
    let dir = tempfile::tempdir().unwrap();
    let config = format!("{}{body}", header(""));
    // The variables pinout itself is started with.
    let envs = [
        ("IT15_KEEP", "kept"),
        ("IT15_PREFIX_ONE", "one"),
        ("IT15_OTHER", "other"),
    ];
    let mut run = Run::start_env(id, dir, &config, &[], &envs);
    run.wait_running();
    let instance = format!("{}_{}", run.id, run.pid);
    let env_of = |group: &str, index: u64| -> Vec<String> {
        // The marker is the last thing every instance prints from its
        // environment that the test waits for.
        printed(&run, 0, group, index, "PINOUT_INDEX");
        printed(&run, 0, group, index, "PINOUT_INSTANCE");
        printed(&run, 0, group, index, "PINOUT_GROUP");
        printed(&run, 0, group, index, "PINOUT_APP");
        std::thread::sleep(Duration::from_millis(50));
        run.records()
            .iter()
            .filter(|r| is_inst(r, group, index) && r["level"] == "info" && msg(r).contains('='))
            .map(|r| msg(r).to_owned())
            .collect()
    };
    let has = |env: &[String], entry: &str| env.iter().any(|e| e == entry);

    let all = env_of("all", 0);
    for entry in [
        "IT15_KEEP=kept",
        "IT15_PREFIX_ONE=one",
        "IT15_OTHER=other",
        "OWN=x0",
        "PINOUT_GROUP=all",
        "PINOUT_INDEX=0",
        "nice=5",
        "nofile=256",
        "core=0",
    ] {
        assert!(has(&all, entry), "all: {entry} missing from {all:?}");
    }
    assert!(has(&all, &format!("PINOUT_INSTANCE={instance}")));
    assert!(has(&all, &format!("PINOUT_APP={}", run.id)));

    let none = env_of("none", 0);
    assert!(has(&none, "OWN=y") && has(&none, "PINOUT_GROUP=none"));
    assert!(has(&none, &format!("PINOUT_INSTANCE={instance}")));
    assert!(has(&none, "nice=0"), "{none:?}");
    for e in none.iter().filter(|e| !e.starts_with("PINOUT_")) {
        let name = e.split('=').next().unwrap();
        assert!(
            [
                "OWN", "PATH", "HOME", "USER", "LANG", "TZ", "nice", "core", "stack", "nofile"
            ]
            .contains(&name),
            "`none` inherited {e}"
        );
    }

    let some = env_of("some", 1);
    assert!(has(&some, "IT15_KEEP=kept") && has(&some, "IT15_PREFIX_ONE=one"));
    assert!(has(&some, "PINOUT_INDEX=1"));
    assert!(
        !some
            .iter()
            .any(|e| e.starts_with("IT15_OTHER=") || e.starts_with("PATH="))
    );
    run.shutdown(0);
}

/// verifies: O-2, O-2c; spec: §12.2
///
/// IT-16: a child that floods its output is never blocked; what pinout
/// cannot log in time is dropped, counted and reported.
#[test]
fn it_16_output_flood() {
    const LINES: u64 = 400_000;
    let body = format!(
        r#"
[[stage]]
name = "main"
groups = ["a", "keep"]
{KEEP}
[process.a]
instances = 1
restart = "never"
working_dir = "{{dir}}"
exec = "/bin/sh"
args = '''-c "sleep 0.3; exec {{testproc}} --flood-lines {LINES} --line-length 120"'''
settle = "20ms"
"#
    );
    let mut run = Run::start("it16", &body);
    run.wait_running();
    // The flood ends, so the child was never stuck on a full pipe.
    let (exit, r) = run.wait_for("the flood to end", |r| {
        is_inst(r, "a", 0) && msg(r).starts_with("exited:")
    });
    assert_eq!(msg(&r), "exited: exit status 0");
    // The log writer catches up; then every line is accounted for.
    let count = |run: &Run| -> (u64, u64) {
        let (mut lines, mut dropped) = (0u64, 0u64);
        for r in run.records().iter().filter(|r| is_inst(r, "a", 0)) {
            let m = msg(r);
            if let Some(rest) = m.strip_prefix("dropped ") {
                dropped += rest.split(' ').next().unwrap().parse::<u64>().unwrap();
            } else if r["level"] == "info" && m.len() == 120 {
                lines += 1;
            }
        }
        (lines, dropped)
    };
    wait_until("every line to be logged or counted", || {
        let (lines, dropped) = count(&run);
        lines + dropped == LINES
    });
    let (lines, dropped) = count(&run);
    assert!(dropped > 0, "nothing was dropped: the flood was too small");
    assert!(lines > 0);
    assert!(
        run.find(|r| msg(r).ends_with("lines from a#0") && r["level"] == "warning")
            .is_some()
    );
    let _ = exit;
    run.shutdown(0);
}

/// verifies: C-1, C-3b; spec: §8.1, §8.6
///
/// IT-17: processes send commands by writing a line to
/// `${pinout.control_q}`; a restart that arrives while the same restart
/// is in progress is merged with it.
#[test]
fn it_17_commands_from_a_process_and_merging() {
    let body = r#"
[[stage]]
name = "main"
groups = ["w", "sender"]

[process.w]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--ignore-term --hang"
settle = "20ms"
stop = [{ action = "terminate" }, { action = "kill", wait = "500ms" }]

[process.sender]
instances = 2
restart = "never"
working_dir = "{dir}"
exec = "/bin/sh"
args = '''-c "while [ ! -f {dir}/go ]; do sleep 0.02; done; exec {testproc} --send-command ${pinout.control_q} 'restart w'"'''
settle = "20ms"
"#;
    let mut run = Run::start("it17", body);
    run.wait_running();
    let first = run.pid_of(0, "w", 0);
    let mark = run.mark();
    std::fs::write(run.path("go"), "").unwrap();
    let from_queue = |r: &Value| msg(r) == "command from queue: restart w";
    let (c1, _) = run.wait_after(mark, "the first command", from_queue);
    run.wait_after(c1 + 1, "the second command", from_queue);
    run.wait_after(mark, "the merge", |r| {
        is_inst(r, "w", 0) && msg(r).contains("merged")
    });
    let (ready, _) = run.wait_inst(mark, "w", 0, "ready");
    // One restart, not two.
    std::thread::sleep(Duration::from_millis(300));
    let starts = run
        .records()
        .iter()
        .skip(mark)
        .filter(|r| is_inst(r, "w", 0) && msg(r) == "started")
        .count();
    assert_eq!(starts, 1);
    assert_ne!(run.pid_of(mark, "w", 0), first);
    let _ = ready;
    run.signal("TERM");
    run.signal("TERM");
    run.wait_exit();
}

/// verifies: C-3, NF-3; spec: §8.6
///
/// IT-18: a stop that takes 90 s in one group does not delay a command
/// for another group.
#[test]
fn it_18_a_slow_stop_does_not_delay_other_commands() {
    let body = r#"
[[stage]]
name = "main"
groups = ["slow", "fast"]

[process.slow]
instances = 2
working_dir = "{dir}"
exec = "{testproc}"
args = "--ignore-term --hang"
settle = "20ms"
stop = [{ action = "terminate" }, { action = "kill", wait = "90s" }]

[process.fast]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
"#;
    let clock = Clock::start();
    let mut run = Run::start("it18", body);
    run.wait_running();
    let out = run.ctl(&["stop", "slow", "--no-wait"]);
    assert!(out.status.success());
    run.wait_for("the slow stop to begin", |r| {
        r["group"] == "slow" && msg(r) == "stop step: terminate"
    });
    let mut worst = 0;
    for _ in 0..5 {
        let mark = run.mark();
        assert!(run.ctl(&["restart", "fast", "--no-wait"]).status.success());
        let (_, command) = run.wait_after(mark, "the command", |r| {
            msg(r).starts_with("command from") && msg(r).ends_with("restart fast")
        });
        let (_, acted) = run.wait_after(mark, "its first step", |r| {
            is_inst(r, "fast", 0) && msg(r) == "stop step: terminate"
        });
        worst = worst.max(ts_millis(&acted) - ts_millis(&command));
        run.wait_inst(mark, "fast", 0, "ready");
    }
    assert!(
        worst < 50 || clock.was_set(),
        "a command for `fast` waited {worst} ms"
    );
    // The slow group is still in its stop sequence.
    assert!(
        run.find(|r| r["group"] == "slow" && msg(r) == "stopped")
            .is_none()
    );
    run.signal("TERM");
    run.wait_msg("shutting down");
    run.signal("TERM");
    assert_eq!(run.wait_exit(), Some(2));
}

/// verifies: C-6, C-6a, C-6b; spec: §8.7
///
/// IT-19: SIGTERM shuts down in order with exit 0; SIGINT during startup
/// aborts; a second signal while stopping kills what is left and exits
/// 2; SIGHUP does not stop anything.
#[test]
fn it_19_signals() {
    let stubborn = r#"
[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 2
working_dir = "{dir}"
exec = "{testproc}"
args = "--ignore-term --fork-child --hang"
settle = "20ms"
stop = [{ action = "terminate" }, { action = "kill", wait = "90s" }]
"#;
    let polite = stubborn.replace("--ignore-term ", "");

    // SIGHUP, then SIGTERM.
    let mut run = Run::start("it19a", &polite);
    run.wait_running();
    run.signal("HUP");
    run.wait_for("SIGHUP in the log", |r| {
        msg(r).contains("SIGHUP") || msg(r).contains("reload")
    });
    assert!(!run.exited());
    assert!(run.find(|r| msg(r).starts_with("exited:")).is_none());
    run.signal("TERM");
    assert_eq!(run.wait_exit(), Some(0));
    assert!(
        run.find(|r| msg(r).contains("signal received: shutting down"))
            .is_some()
    );
    drop(run);

    // A second signal escalates.
    let mut run = Run::start("it19b", stubborn);
    run.wait_running();
    let pids = [run.pid_of(0, "a", 0), run.pid_of(0, "a", 1)];
    run.signal("TERM");
    run.wait_for("both stops to begin", |r| {
        is_inst(r, "a", 1) && msg(r) == "stop step: terminate"
    });
    run.wait_for("both stops to begin", |r| {
        is_inst(r, "a", 0) && msg(r) == "stop step: terminate"
    });
    let begun = Instant::now();
    run.signal("INT");
    assert_eq!(run.wait_exit(), Some(2));
    assert!(begun.elapsed() < Duration::from_secs(20));
    assert!(run.find(|r| msg(r).contains("second signal")).is_some());
    assert!(pids.iter().all(|p| !alive(*p)));
    drop(run);

    // A signal during startup aborts it.
    let starting = r#"
[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"

[process.a.ready]
command = "false"
interval = "50ms"
retries = 10000
"#;
    let mut run = Run::start("it19c", starting);
    run.wait_inst(0, "a", 0, "started");
    run.signal("INT");
    assert_eq!(run.wait_exit(), Some(2));
    assert!(run.find(|r| msg(r).contains("during startup")).is_some());
    assert!(run.find(|r| msg(r) == "application is running").is_none());
}

/// verifies: SO-3a, CLI-1g, CLI-1c; spec: §14.1, §14.2
///
/// IT-20: two instances of one application run side by side; `list`
/// shows both, a bare id is ambiguous (exit 4), and `<app>:<pid>` picks
/// one.
#[test]
fn it_20_two_instances_side_by_side() {
    let body = r#"
[objects]
work_q = { max_depth = 4 }

[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
"#;
    let config = format!("{}{body}", header(""));
    let id = harness::unique_id("it20");
    let mut one = Run::start_in(id.clone(), tempfile::tempdir().unwrap(), &config, &[]);
    let mut two = Run::start_in(id.clone(), tempfile::tempdir().unwrap(), &config, &[]);
    one.wait_running();
    two.wait_running();

    let list = Command::new(pinout_bin()).arg("list").output().unwrap();
    let rows: Vec<String> = text(&list.stdout)
        .lines()
        .filter(|l| l.starts_with(&id))
        .map(str::to_owned)
        .collect();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for run in [&one, &two] {
        assert!(
            rows.iter()
                .any(|r| r.contains(&run.pid.to_string()) && r.contains("alive"))
        );
    }
    let json = Command::new(pinout_bin())
        .args(["list", "--json"])
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    let mine = json["instances"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["id"] == id.as_str());
    assert_eq!(mine.count(), 2);

    // A bare id names two instances: pinout does not guess.
    let ambiguous = Command::new(pinout_bin())
        .args(["ctl", &id, "stop", "a"])
        .output()
        .unwrap();
    assert_eq!(ambiguous.status.code(), Some(4));
    let said = text(&ambiguous.stderr);
    assert!(said.contains(&one.pid.to_string()) && said.contains(&two.pid.to_string()));
    assert!(one.find(|r| msg(r).starts_with("command from")).is_none());

    // With the pid, exactly one is addressed.
    let out = two.ctl_ok(&["shutdown"]);
    assert!(out.contains("shutting down"), "{out}");
    assert_eq!(two.wait_exit(), Some(0));
    assert!(!one.exited());
    assert!(one.find(|r| msg(r).starts_with("command from")).is_none());
    // Now the bare id names the one that is left.
    let out = Command::new(pinout_bin())
        .args(["ctl", &id, "stop", "nosuchgroup"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(5), "delivered, and refused");
    one.wait_msg("command from cli:");
    let missing = Command::new(pinout_bin())
        .args(["ctl", &format!("{id}:{}", two.pid), "shutdown"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(4));
    one.shutdown(0);
}

/// verifies: SO-2b, SO-4a, CLI-3; spec: §5.3
///
/// IT-34: a name that is already taken is a conflict, exit 3, whether it
/// is found by validation or only when the object is created; nothing
/// else is left behind, and what was there is not touched.
#[test]
fn it_34_existing_object_name_is_exit_3() {
    // Found by validation: nothing is created at all.
    let taken = format!("x{}_taken", harness::unique_id("it34q"));
    let q = shr::Queue::create(&taken, 4, shr::Mode::ReadWrite).unwrap();
    q.add(b"precious").unwrap();
    let body = format!(
        r#"
[objects]
first = {{ max_depth = 4 }}
second = {{ ownership = "exported", name = "{taken}" }}

[[stage]]
name = "main"
groups = ["keep"]
{KEEP}"#
    );
    let mut run = Run::start("it34a", &body);
    assert_eq!(run.wait_exit(), Some(3));
    let said = run.other_output().join("\n");
    assert!(said.contains("already exists"), "{said}");
    assert_eq!(run.leftovers(), (Vec::new(), Vec::new()));
    assert!(run.find(|r| msg(r) == "started").is_none());
    drop(run);
    let mut buf = shr::RecvBuf::new();
    assert_eq!(q.remove(&mut buf).unwrap().unwrap().bytes(), b"precious");
    q.destroy().unwrap();

    // Found at creation: the name appears after validation (an at_start
    // hook takes it). What had been created is destroyed again.
    let body = format!(
        r#"
[app.hooks]
at_start = [": > /dev/shm/second_$PPID"]

[objects]
first = {{ max_depth = 4 }}
second = {{ max_depth = 4 }}
third = {{ max_depth = 4 }}

[[stage]]
name = "main"
groups = ["keep"]
{KEEP}"#
    );
    let mut run = Run::start("it34b", &body);
    assert_eq!(run.wait_exit(), Some(3));
    let squatter = format!("second_{}", run.pid);
    let (names, procs) = run.leftovers();
    assert_eq!(
        names,
        std::slice::from_ref(&squatter),
        "only what was there before"
    );
    assert!(procs.is_empty());
    assert!(
        run.find(|r| msg(r).contains("created queue `first`"))
            .is_some()
    );
    assert!(
        run.find(|r| msg(r).contains("destroyed queue `first`"))
            .is_some()
    );
    assert!(run.find(|r| msg(r).contains("`third`")).is_none());
    assert!(run.find(|r| msg(r) == "started").is_none());
    std::fs::remove_file(format!("/dev/shm/{squatter}")).unwrap();
}

/// verifies: NF-5; spec: §16
///
/// IT-35: 500 instances and 100 objects start, run and stop cleanly.
#[test]
fn it_35_five_hundred_instances_and_a_hundred_objects() {
    let mut run = perf::start_large("it35", 500, 100);
    run.wait_running();
    let (names, procs) = run.leftovers();
    assert_eq!(procs.len(), 500);
    // 100 objects, the control queue and the manifest.
    assert_eq!(names.len(), 102, "{names:?}");
    // It is alive and answers while that large.
    let out = run.ctl(&["stop", "nosuchgroup"]);
    assert_eq!(out.status.code(), Some(5));
    run.ctl_ok(&["restart", "g0", "#3"]);
    run.shutdown(0);
    let records = run.records();
    let count = |m: &str| records.iter().filter(|r| msg(r) == m).count();
    assert_eq!(count("started"), 501);
    assert_eq!(count("stopped"), 500);
}

/// verifies: H-1, H-1a, CLI-3; spec: §13.7
///
/// The singleton lock: a second pinout of the application is refused with
/// exit 3 while the first runs; a lock left by a pinout that was killed is
/// broken, with a warning, by the next one; a clean exit leaves no lock.
#[test]
fn the_singleton_lock_admits_one_pinout() {
    let locks = tempfile::tempdir().unwrap();
    let body = format!(
        r#"
[app.lock]
dir = "{}"
name = "demo"

[[stage]]
name = "main"
groups = ["keep"]
{KEEP}"#,
        locks.path().display()
    );
    let lock_files = || {
        let mut v: Vec<String> = std::fs::read_dir(locks.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "demo.lock.break")
            .collect();
        v.sort();
        v
    };

    let mut first = Run::start("lock1", &body);
    first.wait_running();
    first.wait_for("the lock", |r| msg(r).starts_with("holding the lock "));
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let holder = format!("{} {}", host.trim(), first.pid);
    assert_eq!(
        std::fs::read_to_string(locks.path().join("demo.lock")).unwrap(),
        format!("{holder}\n")
    );

    // A second one is refused before it creates anything.
    let mut second = Run::start("lock2", &body);
    assert_eq!(second.wait_exit(), Some(3));
    let said = second.other_output().join("\n");
    assert!(
        said.contains(&format!("is held by pid {} on {}", first.pid, host.trim())),
        "{said}"
    );
    assert!(second.find(|r| msg(r) == "started").is_none());
    drop(second);

    // The first is killed outright: its lock stays behind.
    harness::kill(first.pid, "KILL");
    first.expect_leftovers = true;
    let _ = first.wait_exit();
    assert_eq!(lock_files().len(), 2, "{:?}", lock_files());
    drop(first);

    // The next one breaks it, says so, and runs.
    let mut third = Run::start("lock3", &body);
    third.wait_running();
    let said = third.other_output().join("\n");
    assert!(
        said.contains("which is no longer running") && said.contains(&holder),
        "{said}"
    );
    third.shutdown(0);
    assert!(lock_files().is_empty(), "{:?}", lock_files());
}
