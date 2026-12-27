//! The P2 scenarios of the catalogue (TESTING §8.3) around the control
//! plane: rolling restart, replies, reload and scaling.

use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;
use shr::{Mode, Queue, RecvBuf};

use crate::harness::{Run, alive, header, is_inst, msg, pinout_bin, shm_names, wait_until};
use crate::more::{json_of, rewrite, slots, text};

/// The position of the first record at or after `mark` about this
/// instance whose message `pred` accepts.
pub fn pos(
    records: &[Value],
    mark: usize,
    group: &str,
    index: u64,
    pred: impl Fn(&str) -> bool,
) -> Option<usize> {
    records
        .iter()
        .enumerate()
        .skip(mark)
        .find(|(_, r)| is_inst(r, group, index) && pred(msg(r)))
        .map(|(i, _)| i)
}

/// The slots of one group in a status document.
pub fn group_slots(doc: &Value, group: &str) -> Vec<Value> {
    slots(doc)
        .into_iter()
        .filter(|(g, _)| g == group)
        .map(|(_, s)| s)
        .collect()
}

/// The status document, by the control command; valid against its
/// schema (spec §12.5).
pub fn status(run: &Run) -> Value {
    let doc = json_of(&run.ctl_ok(&["status"]));
    crate::harness::assert_document_valid(pinout_core::docschema::Document::Status, &doc);
    doc
}

/// verifies: P-9, P-9a, P-9b; spec: §7.7
///
/// IT-05: `restart <group>` goes through the group in batches of
/// `restart_seq.batch`; a batch is stopped only when the one before it
/// is ready again.
#[test]
fn it_05_rolling_restart_in_batches() {
    let body = r#"
[[stage]]
name = "main"
groups = ["w"]

[process.w]
instances = 4
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "300ms"

[process.w.restart_seq]
batch = 2
"#;
    let mut run = Run::start("it05", body);
    run.wait_running();
    let before: Vec<u32> = (0..4).map(|i| run.pid_of(0, "w", i)).collect();
    let mark = run.mark();
    let out = run.ctl_ok(&["restart", "w"]);
    assert!(!out.is_empty());
    for i in 0..4 {
        run.wait_inst(mark, "w", i, "ready");
    }
    let records = run.records();
    let started: Vec<usize> = (0..4)
        .map(|i| pos(&records, mark, "w", i, |m| m == "started").unwrap())
        .collect();
    let ready: Vec<usize> = (0..4)
        .map(|i| pos(&records, mark, "w", i, |m| m == "ready").unwrap())
        .collect();
    let exited: Vec<usize> = (0..4)
        .map(|i| pos(&records, mark, "w", i, |m| m.starts_with("exited")).unwrap())
        .collect();
    // The order the instances were restarted in, and so the two batches.
    let mut order: Vec<usize> = (0..4).collect();
    order.sort_by_key(|i| exited[*i]);
    let (first, second) = order.split_at(2);
    let first_ready = first.iter().map(|i| ready[*i]).max().unwrap();
    for i in second {
        assert!(
            exited[*i] > first_ready,
            "w#{i} of the second batch was stopped before the first batch was ready: \
             exited {exited:?}, started {started:?}, ready {ready:?}"
        );
    }
    // And the same within each batch's own instances: nobody of the
    // second batch came back before the whole first batch had.
    let second_started = second.iter().map(|i| started[*i]).min().unwrap();
    assert!(first_ready < second_started);
    for (i, old) in before.iter().enumerate() {
        assert!(!alive(*old));
        assert_ne!(run.pid_of(mark, "w", i as u64), *old);
    }
    run.shutdown(0);
}

const ONE: &str = r#"
[[stage]]
name = "main"
groups = ["a", "slow"]

[process.a]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[process.slow]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"

[process.slow.ready]
command = "test -f {dir}/go"
interval = "20ms"
retries = 100000
"#;

/// verifies: CLI-1h, CLI-1b, CLI-3; spec: §8.3, §14.4
///
/// IT-21: a command sent with a reply queue is answered with `accepted`
/// and then `done`; `ctl` exits 0 for a command that worked, 5 for one
/// that was delivered and failed, 2 when no outcome came in time, and 4
/// for a target that names no running instance.
#[test]
fn it_21_ctl_replies_timeouts_and_wrong_target() {
    let mut run = Run::start("it21", ONE);
    std::fs::write(run.path("go"), "").unwrap();
    run.wait_running();

    // The protocol itself: two reply items, both with the request's id.
    let reply_name = format!("{}_reply_test", run.id);
    let reply = Queue::create(&reply_name, 16, Mode::Read).unwrap();
    let control = Queue::open(&run.control_queue(), Mode::Write).unwrap();
    control
        .add(format!("@id=7 @reply={reply_name} @from=cli:1 restart a").as_bytes())
        .unwrap();
    let mut buf = RecvBuf::new();
    let mut next = || -> Value {
        let item = reply
            .remove_timeout(&mut buf, Duration::from_secs(20))
            .unwrap()
            .expect("a reply");
        serde_json::from_slice(item.bytes()).unwrap()
    };
    let accepted = next();
    assert_eq!(accepted["v"], 1);
    assert_eq!(accepted["id"], 7);
    assert_eq!(accepted["phase"], "accepted");
    let done = next();
    assert_eq!(
        (&done["id"], &done["phase"]),
        (&Value::from(7), &Value::from("done"))
    );
    assert_eq!(done["ok"], true, "{done}");
    assert!(done["message"].as_str().is_some_and(|m| !m.is_empty()));
    // A command that cannot be carried out: one `done`, not ok.
    control
        .add(format!("@id=8 @reply={reply_name} stop no_such_group").as_bytes())
        .unwrap();
    let refused = next();
    assert_eq!(refused["phase"], "done");
    assert_eq!(refused["ok"], false);
    reply.destroy().unwrap();

    // Through the CLI.
    let out = run.ctl(&["restart", "a"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        !text(&out.stdout).trim().is_empty(),
        "the outcome is printed"
    );
    let out = run.ctl(&["stop", "no_such_group"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("no_such_group"),
        "{}",
        text(&out.stdout)
    );

    // A restart that cannot finish in time: `slow` never gets ready again.
    std::fs::remove_file(run.path("go")).unwrap();
    let asked = Instant::now();
    let out = run.ctl(&["restart", "slow", "--timeout", "300ms"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stdout));
    assert!(
        text(&out.stderr).contains("no outcome"),
        "{}",
        text(&out.stderr)
    );
    assert!(asked.elapsed() < Duration::from_secs(10));
    // Without waiting it is only delivered.
    let out = run.ctl(&["restart", "a", "--no-wait"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(text(&out.stdout).is_empty());
    std::fs::write(run.path("go"), "").unwrap();

    // Wrong targets.
    let other_pid = format!("{}:{}", run.id, run.pid + 1);
    for target in ["no_such_app_anywhere", other_pid.as_str()] {
        let out = Command::new(pinout_bin())
            .args(["ctl", target, "status"])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(4),
            "{target}: {}",
            text(&out.stderr)
        );
    }
    assert!(shm_names(&reply_name).is_empty());
    run.shutdown(0);
}

/// The config of IT-22; the arguments are what a reload changes.
fn reload_config(
    b_mark: &str,
    c_count: u32,
    m_mark: &str,
    keep_depth: u32,
    second: bool,
) -> String {
    let (objects, groups, extra) = if second {
        (
            r#"
[objects.q_new]
max_depth = 8

[objects.reg_new]
kind = "map"
seed = { hello = "world" }
"#,
            r#"["a", "b", "c", "e", "m"]"#,
            r#"
[process.e]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
reads = ["q_new", "reg_new"]
"#,
        )
    } else {
        (
            r#"
[objects.q_old]
max_depth = 8
"#,
            r#"["a", "b", "c", "d", "m"]"#,
            r#"
[process.d]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
reads = ["q_old"]
"#,
        )
    };
    format!(
        r#"{header}
[objects.q_keep]
max_depth = {keep_depth}
{objects}
[[stage]]
name = "main"
groups = {groups}

[process.a]
instances = 1
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--hang"
settle = "20ms"
reads = ["q_keep"]

[process.b]
instances = 1
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--print-env --hang"
env = {{ MARK = "{b_mark}" }}
settle = "20ms"

[process.c]
instances = {c_count}
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--hang"
settle = "20ms"

[process.m]
instances = 3
critical = {{ min_ready = 2 }}
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--print-env --hang"
env = {{ MARK = "{m_mark}" }}
settle = "250ms"
{extra}"#,
        header = header("")
    )
}

/// verifies: C-7, C-7a, C-7b, C-7c, C-7d, C-7e, C-7g, C-7h, C-2g; spec: §9
///
/// IT-22: one reload applies every kind of difference: a new group, a
/// removed one, a changed one, a scaled one, an object added (and
/// seeded) and one removed, while an untouched group keeps running. A
/// critical group is rolled without going below `min_ready`. A changed
/// object option is refused as a whole. A reload asked for while one is
/// in progress is queued and applied after it.
#[test]
fn it_22_reload_applies_every_kind_of_difference() {
    let mut run = Run::start_with("it22", &reload_config("one", 2, "one", 8, false), &[]);
    run.wait_running();
    let pid = run.pid;
    let a = run.pid_of(0, "a", 0);
    let b = run.pid_of(0, "b", 0);
    let c: Vec<u32> = (0..2).map(|i| run.pid_of(0, "c", i)).collect();
    let d = run.pid_of(0, "d", 0);
    let manifest = format!("/dev/shm/pinout_ctl_{}_{pid}.manifest", run.id);
    assert!(std::path::Path::new(&format!("/dev/shm/q_old_{pid}")).exists());
    assert!(
        std::fs::read_to_string(&manifest)
            .unwrap()
            .contains("q_old")
    );

    let mark = run.mark();
    rewrite(&run, &reload_config("two", 3, "two", 8, true));
    let out = run.ctl_ok(&["reload"]);
    for part in ["1 new", "1 removed", "2 changed", "1 scaled"] {
        assert!(out.contains(part), "`{part}` missing from: {out}");
    }
    // Untouched: `a` and the two instances `c` already had.
    assert!(alive(a));
    assert!(c.iter().all(|p| alive(*p)));
    assert!(
        run.find(|r| is_inst(r, "a", 0) && msg(r).starts_with("exited"))
            .is_none()
    );
    // Changed: `b` runs the new definition. Removed: `d` is gone.
    assert!(!alive(b));
    run.wait_after(mark, "b's new environment", |r| {
        is_inst(r, "b", 0) && msg(r) == "MARK=two"
    });
    assert!(!alive(d));
    let doc = status(&run);
    assert!(group_slots(&doc, "d").is_empty(), "{doc}");
    assert_eq!(group_slots(&doc, "c").len(), 3);
    assert_eq!(group_slots(&doc, "e").len(), 1);
    assert!(group_slots(&doc, "e").iter().all(|s| s["state"] == "ready"));
    // Objects: one added, created and seeded; one removed and destroyed;
    // the manifest follows.
    assert!(std::path::Path::new(&format!("/dev/shm/q_new_{pid}")).exists());
    wait_until("q_old to be destroyed", || {
        !std::path::Path::new(&format!("/dev/shm/q_old_{pid}")).exists()
    });
    wait_until("the manifest to follow", || {
        let text = std::fs::read_to_string(&manifest).unwrap_or_default();
        text.contains("q_new") && text.contains("reg_new") && !text.contains("q_old")
    });
    let logical: Vec<&str> = doc["objects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["logical"].as_str().unwrap())
        .collect();
    assert!(
        logical.contains(&"q_keep") && logical.contains(&"q_new") && logical.contains(&"reg_new"),
        "{logical:?}"
    );
    let got = Command::new(pinout_bin())
        .args(["map", &run.target(), "reg_new", "get", "hello"])
        .output()
        .unwrap();
    assert_eq!(text(&got.stdout), "world\n", "{}", text(&got.stderr));

    // The critical group was rolled one instance at a time: with three
    // instances and `min_ready = 2`, no instance is stopped before the
    // one before it is ready again.
    for i in 0..3 {
        run.wait_after(mark, "m's new environment", |r| {
            is_inst(r, "m", i) && msg(r) == "MARK=two"
        });
        run.wait_inst(mark, "m", i, "ready");
    }
    let records = run.records();
    let exited: Vec<usize> = (0..3)
        .map(|i| pos(&records, mark, "m", i, |m| m.starts_with("exited")).unwrap())
        .collect();
    let ready: Vec<usize> = (0..3)
        .map(|i| pos(&records, mark, "m", i, |m| m == "ready").unwrap())
        .collect();
    let mut order: Vec<usize> = (0..3).collect();
    order.sort_by_key(|i| exited[*i]);
    for pair in order.windows(2) {
        assert!(
            ready[pair[0]] < exited[pair[1]],
            "m#{} was stopped before m#{} was ready again: exited {exited:?}, ready {ready:?}",
            pair[1],
            pair[0]
        );
    }
    assert!(
        records
            .iter()
            .skip(mark)
            .all(|r| !msg(r).contains("application is degraded")),
        "the roll kept the group above its threshold"
    );

    // A changed object option: refused as a whole, nothing happens.
    let mark = run.mark();
    rewrite(&run, &reload_config("three", 3, "two", 16, true));
    let out = run.ctl(&["reload"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stdout));
    let said = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(said.contains("q_keep"), "{said}");
    run.assert_reload_started_nothing(mark);

    // A reload during a reload is queued, and applied after it.
    let mark = run.mark();
    rewrite(&run, &reload_config("two", 3, "three", 8, true));
    let out = run.ctl(&["reload", "--no-wait"]);
    assert_eq!(out.status.code(), Some(0));
    run.wait_after(mark, "the first reload to start", |r| {
        r["group"] == "m" && msg(r).starts_with("exited")
    });
    rewrite(&run, &reload_config("four", 3, "three", 8, true));
    let out = run.ctl_ok(&["reload"]);
    assert!(!out.is_empty());
    run.wait_after(mark, "the queued reload", |r| {
        msg(r).contains("reload queued")
    });
    run.wait_after(mark, "b's last environment", |r| {
        is_inst(r, "b", 0) && msg(r) == "MARK=four"
    });
    for i in 0..3 {
        run.wait_after(mark, "m's last environment", |r| {
            is_inst(r, "m", i) && msg(r) == "MARK=three"
        });
    }
    let records = run.records();
    let m_done = (0..3)
        .map(|i| pos(&records, mark, "m", i, |m| m == "MARK=three").unwrap())
        .max()
        .unwrap();
    let b_new = pos(&records, mark, "b", 0, |m| m == "MARK=four").unwrap();
    assert!(m_done < b_new, "the queued reload ran after the first");
    assert!(alive(a), "`a` never changed");
    run.shutdown(0);
}

/// verifies: S-9, S-9a, BB-6, C-2d, C-2f, NS-3b; spec: §7.7, §11.4
///
/// IT-23: `scale` adds slots with new indexes and removes slots; an
/// index and a counter value are never used twice; a request beyond
/// `max_instances` is refused as a whole, with the limit and the count.
#[test]
fn it_23_scale_counters_and_max_instances() {
    let body = r#"
[[stage]]
name = "main"
groups = ["w"]

[process.w]
instances = 2
max_instances = 4
working_dir = "{dir}"
exec = "{testproc}"
args = "--print-env --hang"
env = { WID = "${seq}" }
settle = "20ms"

[process.w.vars]
seq = { counter = { start = 100, step = 1 } }
"#;
    let mut run = Run::start("it23", body);
    run.wait_running();
    let indexes = |doc: &Value| -> Vec<u64> {
        let mut found: Vec<u64> = group_slots(doc, "w")
            .iter()
            .map(|s| s["index"].as_u64().unwrap())
            .collect();
        found.sort_unstable();
        found
    };
    let wid = |run: &Run, index: u64| -> u64 {
        let (_, r) = run.wait_for("an instance's WID", |r| {
            is_inst(r, "w", index) && msg(r).starts_with("WID=")
        });
        msg(&r)["WID=".len()..]
            .parse()
            .unwrap_or_else(|_| panic!("not a number: {r}"))
    };
    let wait_count = |run: &Run, n: usize| {
        wait_until(&format!("{n} slots"), || {
            let doc = status(run);
            let slots = group_slots(&doc, "w");
            slots.len() == n && slots.iter().all(|s| s["state"] == "ready")
        });
    };
    assert_eq!(indexes(&status(&run)), [0, 1]);

    // Up.
    run.ctl_ok(&["scale", "w", "4"]);
    wait_count(&run, 4);
    assert_eq!(indexes(&status(&run)), [0, 1, 2, 3]);
    let mut ids: Vec<u64> = (0..4).map(|i| wid(&run, i)).collect();
    ids.sort_unstable();
    assert_eq!(ids, [100, 101, 102, 103]);

    // Beyond the limit: refused as a whole.
    let out = run.ctl(&["scale", "w", "5"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stdout));
    let said = text(&out.stdout);
    assert!(said.contains('4'), "the limit is given: {said}");
    let out = run.ctl(&["start", "w", "1"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stdout));
    assert_eq!(indexes(&status(&run)), [0, 1, 2, 3]);

    // Down.
    let pids: Vec<u32> = (0..4).map(|i| run.pid_of(0, "w", i)).collect();
    run.ctl_ok(&["scale", "w", "1"]);
    wait_count(&run, 1);
    let left = indexes(&status(&run));
    assert_eq!(left.len(), 1);
    wait_until("the removed instances to exit", || {
        pids.iter().filter(|p| alive(**p)).count() == 1
    });

    // Up again: new indexes and new counter values, never the old ones.
    run.ctl_ok(&["scale", "w", "3"]);
    wait_count(&run, 3);
    let now = indexes(&status(&run));
    assert_eq!(now, [left[0], 4, 5], "indexes are never reused");
    let mut ids = vec![wid(&run, 4), wid(&run, 5)];
    ids.sort_unstable();
    assert_eq!(ids, [104, 105], "counter values are never reused");
    // `start <group> <count>` creates slots the same way, within the limit.
    run.ctl_ok(&["start", "w", "1"]);
    wait_count(&run, 4);
    assert_eq!(indexes(&status(&run)), [left[0], 4, 5, 6]);
    assert_eq!(wid(&run, 6), 106);
    let out = run.ctl(&["start", "w", "2"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stdout));
    let said = text(&out.stdout);
    assert!(
        said.contains('4'),
        "the limit and the count are given: {said}"
    );
    run.shutdown(0);
}

/// verifies: C-1b, CLI-1b; spec: §8.4, §14.4
///
/// An instance is named in one word, so that a shell does not take its
/// index for a comment: unquoted, `b#1` is the instance, and only it is
/// restarted. The log prints the same word.
#[test]
fn an_instance_can_be_named_in_a_shell_without_quotes() {
    let mut run = Run::start(
        "shellname",
        r#"
[[stage]]
name = "s"
groups = ["b"]

[process.b]
instances = 2
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
"#,
    );
    run.wait_running();
    let before = slots(&json_of(&run.ctl_ok(&["status"])));
    let out = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            "{} ctl {} restart b#1",
            pinout_bin().display(),
            run.target()
        ))
        .output()
        .unwrap();
    assert_eq!(text(&out.stdout).trim(), "restart: 1 done");
    let after = slots(&json_of(&run.ctl_ok(&["status"])));
    assert_eq!(after[0].1["pid"], before[0].1["pid"], "b#0 was left alone");
    assert_ne!(after[1].1["pid"], before[1].1["pid"], "b#1 was restarted");
    let shown = Command::new(pinout_bin())
        .args(["status", &run.id])
        .output()
        .unwrap();
    assert!(text(&shown.stdout).contains("    b#1 ready pid "));
    run.shutdown(0);
}
