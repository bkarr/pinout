//! Scenarios beyond the catalogue's first set: reload, status and
//! describe, watches, jobs, daemon mode, secrets, the log level command,
//! and the lost-supervisor path.

use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

use crate::harness::{
    self, Run, alive, fill, header, is_inst, msg, now_millis, pinout_bin, shm_names, ts_millis,
    wait_file, wait_pid_file, wait_until,
};

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The log records, one to a line.
fn record_lines(records: &[Value]) -> String {
    let mut out = String::new();
    for r in records {
        out.push_str(&r.to_string());
        out.push('\n');
    }
    out
}

/// Two groups; `{b_args}` is what a reload changes.
const TWO: &str = r#"
[[stage]]
name = "main"
groups = ["a", "b"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[process.b]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "B_ARGS --hang"
env = { MARK = "B_MARK" }
settle = "20ms"
"#;

fn two(b_args: &str, b_mark: &str) -> String {
    format!(
        "{}{}",
        header(""),
        TWO.replace("B_ARGS", b_args).replace("B_MARK", b_mark)
    )
}

pub fn rewrite(run: &Run, config: &str) {
    std::fs::write(run.path("app.toml"), fill(config, &run.id, run.dir.path())).unwrap();
}

/// verifies: C-7, C-7a, C-6c; spec: §9
///
/// A reload by command and by SIGHUP restarts exactly the group whose
/// definition changed; a config with errors changes nothing and the
/// sender gets the errors.
#[cfg(feature = "p2")]
#[test]
fn reload_by_command_and_by_sighup() {
    let mut run = Run::start_with("reload", &two("--print-env", "one"), &[]);
    run.wait_running();
    let a = run.pid_of(0, "a", 0);
    let b = run.pid_of(0, "b", 0);
    let printed = |mark: usize, value: &str| {
        let want = format!("MARK={value}");
        run.wait_after(mark, &want, |r| is_inst(r, "b", 0) && msg(r) == want);
    };
    printed(0, "one");

    // Nothing changed: nothing happens.
    let mark = run.mark();
    let out = run.ctl_ok(&["reload"]);
    assert!(out.contains("nothing changed"), "{out}");
    assert!(alive(a) && alive(b));

    // `b` changed: only `b` is restarted.
    rewrite(&run, &two("--print-env", "two"));
    let out = run.ctl_ok(&["reload"]);
    assert!(out.contains("1 changed"), "{out}");
    printed(mark, "two");
    let b2 = run.pid_of(mark, "b", 0);
    assert_ne!(b2, b);
    assert!(alive(a), "`a` did not change and must not be touched");
    assert!(!alive(b));

    // A config with errors: refused as a whole.
    let mark = run.mark();
    rewrite(&run, &two("--print-env ${no_such_variable}", "three"));
    let out = run.ctl(&["reload"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stdout));
    let said = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(said.contains("no_such_variable"), "{said}");
    assert!(alive(a) && alive(b2));
    run.assert_reload_started_nothing(mark);

    // SIGHUP is a reload as well.
    let mark = run.mark();
    rewrite(&run, &two("--print-env", "four"));
    run.signal("HUP");
    printed(mark, "four");
    assert!(alive(a));
    assert!(!alive(b2));
    run.wait_after(mark, "the reload to finish", |r| {
        msg(r).starts_with("reload") && msg(r).contains("done")
    });
    assert!(
        run.find(|r| is_inst(r, "a", 0) && msg(r).starts_with("exited"))
            .is_none()
    );
    run.shutdown(0);
}

/// verifies: C-7f; spec: §9 step 6, §12.5, §14.4
///
/// `reload overlay=<file>` from another directory: `ctl` makes the path
/// absolute, the overlay changes only the group it names, status shows
/// it, a plain reload keeps it and says so, and `reload no-overlay`
/// brings the config back.
#[cfg(feature = "p2")]
#[test]
fn an_overlay_is_applied_kept_and_removed() {
    let mut run = Run::start_with("overlay", &two("--print-env", "one"), &[]);
    run.wait_running();
    let a = run.pid_of(0, "a", 0);
    let printed = |mark: usize, value: &str| {
        let want = format!("MARK={value}");
        run.wait_after(mark, &want, |r| is_inst(r, "b", 0) && msg(r) == want);
    };
    printed(0, "one");
    let ops = run.path("ops");
    std::fs::create_dir(&ops).unwrap();
    std::fs::write(
        ops.join("debug.toml"),
        "[process.b.env]\nMARK = \"debug\"\n",
    )
    .unwrap();
    let ctl_in_ops = |args: &[&str]| {
        Command::new(pinout_bin())
            .current_dir(&ops)
            .arg("ctl")
            .arg(run.target())
            .args(args)
            .output()
            .unwrap()
    };

    // Applied: the relative path is ops/debug.toml, not pinout's own
    // directory's debug.toml.
    let mark = run.mark();
    let out = ctl_in_ops(&["reload", "overlay=debug.toml"]);
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    printed(mark, "debug");
    assert!(
        alive(a),
        "`a` is not in the overlay and must not be touched"
    );
    let path = ops.join("debug.toml").to_string_lossy().into_owned();
    run.wait_msg(&format!("overlay {path} applied: b"));
    let status = Command::new(pinout_bin())
        .args(["status", &run.target()])
        .output()
        .unwrap();
    let status = text(&status.stdout);
    assert!(
        status.contains(&format!("overlay {path} since ")),
        "{status}"
    );
    assert!(status.contains(": b\n"), "{status}");
    let doc = json_of(&run.ctl_ok(&["status"]));
    assert_eq!(doc["app"]["overlay"]["path"], path.as_str());
    assert_eq!(doc["app"]["overlay"]["groups"], serde_json::json!(["b"]));

    // A plain reload keeps it, and says so.
    let out = run.ctl_ok(&["reload"]);
    assert!(out.contains("nothing changed"), "{out}");
    run.wait_msg(&format!("overlay {path} is still applied"));

    // Removed: the config's value again.
    let mark = run.mark();
    run.ctl_ok(&["reload", "no-overlay"]);
    printed(mark, "one");
    run.wait_msg(&format!("overlay {path} removed: b"));
    let doc = json_of(&run.ctl_ok(&["status"]));
    assert!(doc["app"].get("overlay").is_none(), "{doc}");

    // Not with a group.
    let out = run.ctl(&["reload", "b", "overlay=/tmp/x.toml"]);
    assert_eq!(out.status.code(), Some(64), "{}", text(&out.stderr));
    run.shutdown(0);
}

pub fn json_of(out: &str) -> Value {
    serde_json::from_str(out).unwrap_or_else(|e| panic!("not JSON ({e}): {out}"))
}

/// Every slot object of a status or describe document.
pub fn slots(doc: &Value) -> Vec<(String, Value)> {
    let mut found = Vec::new();
    for stage in doc["stages"].as_array().unwrap() {
        for group in stage["groups"].as_array().unwrap() {
            for slot in group["slots"].as_array().unwrap() {
                found.push((group["name"].as_str().unwrap().to_owned(), slot.clone()));
            }
        }
    }
    found
}

/// verifies: O-5, O-5a, I-1, P-11d, P-11e; spec: §12.5, §4.9
///
/// `status` and `describe` answer over the control queue with the real
/// state; a secret value appears neither there nor in the log, whoever
/// writes it.
#[cfg(feature = "p2")]
#[test]
fn status_describe_and_secret_redaction() {
    const SECRET: &str = "s3cr3t-Value-91";
    let body = format!(
        r#"
[vars]
token = {{ shell = "echo {SECRET}", secret = true }}

[[stage]]
name = "main"
groups = ["a", "b"]

[process.a]
instances = 2
restart = "never"
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--print-env --hang"
env = {{ TOKEN = "${{token}}", PLAIN = "visible" }}
settle = "20ms"

[process.b]
instances = 1
working_dir = "{{dir}}"
exec = "/bin/sh"
args = '''-c "echo my token is $TOKEN; echo $TOKEN >&2; exec sleep 600"'''
env = {{ TOKEN = "${{token}}" }}
settle = "20ms"
"#
    );
    let mut run = Run::start("status", &body);
    run.wait_running();
    run.wait_for("b's line", |r| {
        is_inst(r, "b", 0) && msg(r).starts_with("my token is")
    });
    let pids = [run.pid_of(0, "a", 0), run.pid_of(0, "a", 1)];

    let status = json_of(&run.ctl_ok(&["status"]));
    assert_eq!(status["app"]["id"], run.id.as_str());
    assert_eq!(status["app"]["pid"], run.pid);
    assert_eq!(status["app"]["state"], "running");
    assert_eq!(status["app"]["degraded"], false);
    let all = slots(&status);
    assert_eq!(all.len(), 3);
    for (i, pid) in pids.iter().enumerate() {
        let (_, slot) = all
            .iter()
            .find(|(g, s)| g == "a" && s["index"] == i)
            .unwrap();
        assert_eq!(slot["pid"], *pid);
        assert_eq!(slot["state"], "ready");
    }

    // A failed instance shows.
    harness::kill(pids[1], "KILL");
    run.wait_inst(0, "a", 1, "failed");
    let status = json_of(&run.ctl_ok(&["status"]));
    assert_eq!(status["app"]["degraded"], true);
    let all = slots(&status);
    let (_, slot) = all
        .iter()
        .find(|(g, s)| g == "a" && s["index"] == 1)
        .unwrap();
    assert_eq!(slot["state"], "failed");
    assert!(slot["pid"].is_null());

    let describe_text = run.ctl_ok(&["describe"]);
    let describe = json_of(&describe_text);
    let all = slots(&describe);
    let (_, slot) = all
        .iter()
        .find(|(g, s)| g == "a" && s["index"] == 0)
        .unwrap();
    let argv: Vec<&str> = slot["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(argv[0].ends_with("pinout-testproc"), "{argv:?}");
    assert_eq!(&argv[1..], ["--print-env", "--hang"]);
    assert_eq!(slot["env"]["PLAIN"], "visible");
    assert_eq!(slot["env"]["TOKEN"], "***");

    // The secret is nowhere: not in a document, not in the log.
    assert!(!describe_text.contains(SECRET));
    assert!(!run.ctl_ok(&["status"]).contains(SECRET));
    std::thread::sleep(Duration::from_millis(100));
    let log: String = record_lines(&run.records());
    assert!(!log.contains(SECRET), "the secret is in the log");
    assert!(log.contains("my token is ***"));
    assert!(log.contains("TOKEN=***"));
    assert!(!run.other_output().join("\n").contains(SECRET));
    run.shutdown(0);
}

/// The record of an action of the watch in these tests.
fn fired(r: &Value) -> bool {
    msg(r).starts_with("command from watch") && msg(r).ends_with("restart b")
}

/// Notices when the system clock is set (WSL does so now and then): times
/// from before and after cannot be compared.
struct Clock(i64, std::time::Instant);

impl Clock {
    fn start() -> Self {
        Self(now_millis(), std::time::Instant::now())
    }

    fn was_set(&self) -> bool {
        let passed = i64::try_from(self.1.elapsed().as_millis()).unwrap();
        let set = (now_millis() - self.0 - passed).abs() > 15;
        if set {
            eprintln!("the system clock was set during the test: times not checked");
        }
        set
    }
}

/// Changes the watched path. Returns the time before and after, as
/// `ts_millis` has it.
fn change(run: &Run, n: usize) -> (i64, i64) {
    let before = now_millis();
    std::fs::write(run.path("current"), "x".repeat(n + 1)).unwrap();
    (before, now_millis())
}

/// Checks that no action since `mark` came less than the settle time after
/// a change, and returns how many there were. An action before a change is
/// in order: this test can be held up for longer than the settle time.
fn settled_actions(run: &Run, mark: usize, writes: &[(i64, i64)], settle: i64) -> usize {
    let records = run.records();
    let actions: Vec<i64> = records
        .iter()
        .skip(mark)
        .filter(|r| fired(r))
        .map(ts_millis)
        .collect();
    for at in &actions {
        for (before, after) in writes {
            assert!(
                at <= after || at - before >= settle - 20,
                "acted {} ms after a change; actions {actions:?}, changes {writes:?}",
                at - before
            );
        }
    }
    actions.len()
}

/// verifies: H-6a; spec: §13.4
///
/// With a poll slower than the settle time, a change can come after the
/// last poll and before the settle time is over. It is found all the
/// same, and must settle too.
#[test]
fn a_watch_does_not_act_on_a_change_no_poll_has_seen() {
    let body = r#"
[[stage]]
name = "main"
groups = ["b"]

[process.b]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[watch.deploy]
path = "{dir}/current"
action = "restart b"
settle = "1600ms"
poll = "2400ms"
"#;
    let id = harness::unique_id("watchpoll");
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("current"), "0").unwrap();
    let config = format!("{}{body}", header(""));
    let mut run = Run::start_in(id, dir, &config, &[]);
    run.wait_running();
    let mark = run.mark();
    // Seen by the poll at 2.4 s, and settled at 4 s; the next poll is at
    // 4.8 s. The second change is at 3.2 s.
    let clock = Clock::start();
    let mut writes = vec![change(&run, 1)];
    std::thread::sleep(Duration::from_millis(3200));
    writes.push(change(&run, 2));
    let last = writes[1].1;
    run.wait_after(mark, "an action after the last change", |r| {
        fired(r) && (ts_millis(r) > last || clock.was_set())
    });
    if !clock.was_set() {
        settled_actions(&run, mark, &writes, 1600);
    }
    run.shutdown(0);
}

/// verifies: H-6, H-6a; spec: §13.4
///
/// A watched path that changes several times in a row triggers its
/// action once, after it has been still for the settle time.
#[test]
fn a_watch_acts_once_after_the_settle_time() {
    let body = r#"
[[stage]]
name = "main"
groups = ["a", "b"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[process.b]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[watch.deploy]
path = "{dir}/current"
action = "restart b"
settle = "400ms"
poll = "20ms"
"#;
    let id = harness::unique_id("watch");
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("current"), "0").unwrap();
    let config = format!("{}{body}", header(""));
    let mut run = Run::start_in(id, dir, &config, &[]);
    run.wait_running();
    let a = run.pid_of(0, "a", 0);
    let mark = run.mark();
    // A deploy that takes a while: five changes, 60 ms apart.
    let clock = Clock::start();
    let mut writes = Vec::new();
    for n in 1..=5 {
        writes.push(change(&run, n));
        std::thread::sleep(Duration::from_millis(60));
    }
    let (at, _) = run.wait_after(mark, "the watch's action", fired);
    run.wait_inst(at, "b", 0, "ready");
    // Nothing more while the path is still.
    std::thread::sleep(Duration::from_millis(700));
    if !clock.was_set() {
        let acted = settled_actions(&run, mark, &writes, 400);
        // Once, unless this test was held up in the middle of the deploy
        // for so long that pinout had to take it for two.
        if writes.windows(2).all(|w| w[1].1 - w[0].0 < 380) {
            assert_eq!(acted, 1, "{writes:?}");
        }
    }
    assert!(alive(a));
    run.shutdown(0);
}

/// verifies: H-5, H-5a; spec: §13.3
///
/// Jobs run at a fixed rate with their output in the log; a run is
/// skipped while the one before is still going; a run that exceeds its
/// timeout is killed.
#[test]
fn jobs_fixed_rate_overlap_and_timeout() {
    let body = r#"
[vars]
word = "tock"

[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[job.tick]
interval = "200ms"
working_dir = "{dir}"
command = "echo tick ${word}; pwd > where"
timeout = "5s"

[job.slow]
interval = "150ms"
working_dir = "{dir}"
command = "sleep 0.5"
timeout = "5s"

[job.hang]
interval = "400ms"
working_dir = "{dir}"
command = "exec {testproc} --write-pid hang.pid --hang"
timeout = "150ms"
"#;
    let mut run = Run::start("jobs", body);
    run.wait_running();
    let tick = |r: &Value| r["group"] == "job:tick" && msg(r) == "tick tock";
    let mut at = 0;
    let mut stamps = Vec::new();
    for _ in 0..11 {
        let (i, r) = run.wait_after(at, "a tick", tick);
        stamps.push(ts_millis(&r));
        at = i + 1;
    }
    // Fixed rate: runs 200 ms apart. A stamp is when the run's output
    // reached the log, so one run that was slow to start, on a busy
    // machine, makes two gaps wrong; the median of ten is not moved by
    // that. (The exact schedule is checked in the core, on a virtual
    // clock.)
    let mut gaps: Vec<_> = stamps.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.sort_unstable();
    let median = gaps[gaps.len() / 2];
    assert!(
        (185..=215).contains(&median),
        "gaps between runs: {gaps:?} ms"
    );
    let here = wait_file(&run.path("where"));
    assert_eq!(
        std::fs::canonicalize(here.trim()).unwrap(),
        std::fs::canonicalize(run.dir.path()).unwrap()
    );

    run.wait_msg("job `slow`: previous run still going; skipped");
    let (_, timed_out) = run.wait_msg("job `hang` timed out");
    assert_eq!(timed_out["level"], "warning");
    let hung = wait_pid_file(&run.path("hang.pid"));
    // Jobs go on after a timeout, and stop with the application.
    let mark = run.mark();
    run.wait_after(mark, "another timeout", |r| {
        msg(r) == "job `hang` timed out"
    });
    run.shutdown(0);
    wait_until("the job's process to be gone", || !alive(hung));
    let after = run.mark();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(run.mark(), after, "nothing runs after the exit");
}

/// verifies: H-7a, H-7b, CLI-1; spec: §6.2
///
/// `--daemon` detaches: the command returns, the application runs in
/// its own session with its streams on `/dev/null`, writes its pid file
/// and removes it at exit; relative paths still mean the start
/// directory.
#[test]
fn daemon_mode_and_pid_file() {
    let id = harness::unique_id("daemon");
    let dir = tempfile::tempdir().unwrap();
    let config = r#"format = 1

[app]
id = "{id}"
pid_file = "run/pinout.pid"

[app.logging]
format = "json"
level = "debug"
output = "file"
path = "app.log"

[objects]
work_q = { max_depth = 4 }

[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 1
working_dir = "."
exec = "{testproc}"
args = "--write-pid a.pid --hang"
settle = "20ms"
"#;
    std::fs::create_dir(dir.path().join("run")).unwrap();
    std::fs::write(dir.path().join("app.toml"), fill(config, &id, dir.path())).unwrap();
    let out = Command::new(pinout_bin())
        .args(["run", "app.toml", "--daemon"])
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stderr), "");

    let pid = wait_pid_file(&dir.path().join("run/pinout.pid"));
    struct Cleanup(String, u32);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            harness::kill(self.1, "KILL");
            let _ = Command::new(pinout_bin())
                .args(["clean", "--force", &format!("{}:{}", self.0, self.1)])
                .output();
        }
    }
    let _cleanup = Cleanup(id.clone(), pid);
    assert!(alive(pid));
    // The child's relative paths resolved against the start directory.
    let child = wait_pid_file(&dir.path().join("a.pid"));
    wait_until("the application to run", || {
        std::fs::read_to_string(dir.path().join("app.log"))
            .is_ok_and(|l| l.contains("application is running"))
    });

    // Detached: its own session, no terminal, streams on /dev/null.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    let (ppid, session, tty): (u32, u32, i64) = (
        fields[1].parse().unwrap(),
        fields[3].parse().unwrap(),
        fields[4].parse().unwrap(),
    );
    assert_ne!(ppid, std::process::id());
    assert_ne!(session, 0);
    assert_ne!(
        session,
        {
            let me = std::fs::read_to_string("/proc/self/stat").unwrap();
            let f: Vec<&str> = me.rsplit_once(')').unwrap().1.split_whitespace().collect();
            f[3].parse::<u32>().unwrap()
        },
        "the daemon is still in the caller's session"
    );
    assert_eq!(tty, 0);
    for fd in 0..3 {
        let target = std::fs::read_link(format!("/proc/{pid}/fd/{fd}")).unwrap();
        assert_eq!(target.to_str(), Some("/dev/null"), "fd {fd}");
    }
    assert_eq!(
        std::fs::read_link(format!("/proc/{pid}/cwd"))
            .unwrap()
            .to_str(),
        Some("/")
    );

    let ctl = Command::new(pinout_bin())
        .args(["ctl", &format!("{id}:{pid}"), "shutdown"])
        .output()
        .unwrap();
    assert_eq!(ctl.status.code(), Some(0), "{}", text(&ctl.stderr));
    wait_until("the daemon to exit", || !alive(pid));
    wait_until("the child to exit", || !alive(child));
    assert!(
        !dir.path().join("run/pinout.pid").exists(),
        "the pid file stays"
    );
    assert_eq!(shm_names(&id), Vec::<String>::new());
    let log = std::fs::read_to_string(dir.path().join("app.log")).unwrap();
    assert!(log.contains("\"msg\":\"exit 0\""), "{log}");
}

/// verifies: O-1f; spec: §12.1
///
/// `loglevel` changes what is logged while running, for everything or
/// for the output of one group.
#[cfg(feature = "p2")]
#[test]
fn loglevel_changes_while_running() {
    let body = r#"
[[stage]]
name = "main"
groups = ["a", "b"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "/bin/sh"
args = '''-c "while :; do echo from-a; sleep 0.05; done"'''
stdout_level = "debug"
settle = "20ms"

[process.b]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
"#;
    let mut run = Run::start("loglevel", body);
    run.wait_running();
    let from_a = |r: &Value| is_inst(r, "a", 0) && msg(r) == "from-a";
    run.wait_for("a's debug lines", from_a);

    let out = run.ctl_ok(&["loglevel", "info"]);
    assert!(out.contains("info"), "{out}");
    // Lines already on their way may still come; then it is quiet.
    std::thread::sleep(Duration::from_millis(200));
    let mark = run.mark();
    run.ctl_ok(&["restart", "b"]);
    run.wait_inst(mark, "b", 0, "ready");
    std::thread::sleep(Duration::from_millis(200));
    let debug: Vec<Value> = run
        .records()
        .into_iter()
        .skip(mark)
        .filter(|r| r["level"] == "debug")
        .collect();
    assert!(debug.is_empty(), "debug records at level info: {debug:?}");

    // One group only.
    let mark = run.mark();
    run.ctl_ok(&["loglevel", "debug", "a"]);
    run.wait_after(mark, "a's lines again", from_a);
    let mark = run.mark();
    run.ctl_ok(&["restart", "b"]);
    run.wait_inst(mark, "b", 0, "ready");
    assert!(
        run.records()
            .iter()
            .skip(mark)
            .all(|r| r["level"] != "debug" || r["group"] == "a"),
        "only `a` is at debug"
    );

    let mark = run.mark();
    run.ctl_ok(&["loglevel", "debug"]);
    run.ctl_ok(&["restart", "b"]);
    run.wait_after(mark, "pinout's own debug records", |r| {
        is_inst(r, "b", 0) && msg(r) == "stop step: terminate"
    });
    assert_eq!(run.ctl(&["loglevel", "loud"]).status.code(), Some(64));
    run.shutdown(0);
}

/// verifies: NF-7, NF-7b, NF-6a; spec: §15.2
///
/// The supervisor is lost to a panic (injected; debug builds only):
/// pinout still stops every process, also those that ignore SIGTERM and
/// what they forked, destroys its objects and the manifest, and exits 2.
#[cfg(debug_assertions)]
#[test]
fn a_lost_supervisor_ends_in_emergency_cleanup_and_exit_2() {
    let body = r#"
[app]
id = "{id}"
pid_file = "pinout.pid"

[objects]
work_q = { max_depth = 4 }
shared = { ownership = "exported", name = "x{id}_shared" }

[[stage]]
name = "main"
groups = ["polite", "stubborn"]

[process.polite]
instances = 3
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[process.stubborn]
instances = 2
working_dir = "{dir}"
exec = "{testproc}"
args = "--ignore-term --fork-child --hang"
settle = "20ms"
"#;
    let config = format!("{}{body}", header("")).replacen("[app]\nid = \"{id}\"\n", "", 1);
    let id = harness::unique_id("lost");
    let dir = tempfile::tempdir().unwrap();
    let trigger = dir.path().join("panic-now");
    let mut run = Run::start_env(
        id,
        dir,
        &config,
        &[],
        &[("PINOUT_FAULT_SUPERVISOR_PANIC", trigger.to_str().unwrap())],
    );
    run.wait_running();
    let mut pids: Vec<u32> = (0..3).map(|i| run.pid_of(0, "polite", i)).collect();
    pids.extend((0..2).map(|i| run.pid_of(0, "stubborn", i)));
    let (names, procs) = run.leftovers();
    assert_eq!(procs.len(), 7, "five instances and two forked children");
    assert!(names.len() >= 4, "{names:?}");
    assert!(run.path("pinout.pid").exists());

    std::fs::write(&trigger, "").unwrap();
    // Any event wakes the supervisor.
    assert!(run.ctl(&["stop", "polite", "--no-wait"]).status.success());
    assert_eq!(run.wait_exit(), Some(2));
    let said = format!(
        "{}\n{}",
        record_lines(&run.records()),
        run.other_output().join("\n")
    );
    assert!(said.contains("emergency cleanup"), "{said}");
    assert!(said.contains("injected fault"), "{said}");
    wait_until("every process to be gone", || {
        pids.iter().all(|p| !alive(*p))
    });
    assert_eq!(run.leftovers(), (Vec::new(), Vec::new()));
    assert!(!run.path("pinout.pid").exists(), "the pid file stays");
    // Dropping `run` checks once more that nothing is left.
}

/// verifies: C-1, CLI-3; spec: §8.5
///
/// A build without the P2 features refuses the P2 control commands with
/// a message that says why, and carries out the P1 ones.
#[cfg(not(feature = "p2"))]
#[test]
fn a_p1_build_refuses_p2_commands() {
    let body = r#"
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
    let mut run = Run::start("p1only", body);
    run.wait_running();
    for args in [
        &["status"][..],
        &["describe"],
        &["reload"],
        &["scale", "a", "2"],
        &["loglevel", "info"],
        &["snapshot", "board"],
    ] {
        let out = run.ctl(args);
        assert_eq!(out.status.code(), Some(5), "{args:?}");
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            said.contains(&format!("`{}` is not available", args[0]))
                && said.contains("without the P2 features"),
            "{args:?}: {said}"
        );
    }
    let mark = run.mark();
    run.ctl_ok(&["restart", "a"]);
    run.wait_inst(mark, "a", 0, "ready");
    run.shutdown(0);
}

/// The reply queue of the command `pid`, once it is there.
pub fn reply_queue(run: &Run, pid: u32) -> String {
    let name = format!("pinout_reply_{}_{pid}_", run.id);
    wait_until("the reply queue", || !shm_names(&name).is_empty());
    shm_names(&name).remove(0)
}

/// verifies: CLI-1b, CLI-1d; spec: §8.3, §14.4, §15.3
///
/// A command that is interrupted while it waits for its answer removes
/// its reply queue, and still ends by the signal. An ignored signal stays
/// ignored. What a killed command leaves, `clean` removes.
#[test]
fn an_interrupted_command_removes_its_reply_queue() {
    use std::os::unix::process::ExitStatusExt as _;
    let mut run = Run::start_with("reply", &two("", ""), &[]);
    run.wait_running();
    // Nothing is answered meanwhile.
    run.signal("STOP");
    let target = run.target();
    let ctl = |before: &str| {
        Command::new("/bin/sh")
            .args(["-c", &format!("{before} exec \"$0\" ctl \"$1\" restart a")])
            .arg(pinout_bin())
            .arg(&target)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    for (name, number) in [("INT", 2), ("TERM", 15), ("HUP", 1)] {
        let mut child = ctl("");
        let queue = reply_queue(&run, child.id());
        harness::kill(child.id(), name);
        assert_eq!(child.wait().unwrap().signal(), Some(number), "{name}");
        assert!(shm_names(&queue).is_empty(), "SIG{name} left {queue}");
    }
    let mut child = ctl("trap '' HUP;");
    let queue = reply_queue(&run, child.id());
    harness::kill(child.id(), "HUP");
    std::thread::sleep(Duration::from_millis(600));
    assert!(child.try_wait().unwrap().is_none(), "SIGHUP was ignored");
    harness::kill(child.id(), "KILL");
    child.wait().unwrap();
    assert_eq!(shm_names(&queue), std::slice::from_ref(&queue));

    run.signal("CONT");
    run.shutdown(0);
    let out = Command::new(pinout_bin())
        .args(["clean", &run.id])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains(&format!("removed {queue}")));
    assert!(shm_names(&queue).is_empty());
}
