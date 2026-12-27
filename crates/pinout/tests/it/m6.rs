//! The scenarios of managed processes and taps (TESTING §8.3: IT-24 to
//! IT-26), output taps, tool groups and group control queues.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use shr::{Mode, Queue, RecvBuf};

use crate::harness::{Run, alive, header, is_inst, kill, msg, pinout_bin, testproc, wait_until};
use crate::more::{json_of, text};
use crate::p2::status;

/// A result file of the sequence reader, parsed: the counters, and the
/// `stream` lines.
#[derive(Debug, Default, Clone)]
pub struct SeqResult {
    pub counters: BTreeMap<String, u64>,
    pub streams: Vec<String>,
    pub is_final: bool,
}

impl SeqResult {
    pub fn read(path: &Path) -> Self {
        let mut r = Self::default();
        for line in std::fs::read_to_string(path).unwrap_or_default().lines() {
            if line.starts_with("stream ") {
                r.streams.push(line.to_owned());
            } else if line == "final=true" {
                r.is_final = true;
            } else if let Some((k, v)) = line.split_once('=') {
                r.counters.insert(k.to_owned(), v.parse().unwrap());
            }
        }
        r
    }

    pub fn get(&self, key: &str) -> u64 {
        self.counters.get(key).copied().unwrap_or(0)
    }

    /// No item twice, none missing, and every stream that ended is whole.
    pub fn assert_complete(&self, what: &str) {
        for key in ["dups", "holes", "incomplete", "malformed"] {
            assert_eq!(self.get(key), 0, "{what}: {key} in {self:#?}");
        }
    }

    /// What must hold of a copy queue (spec §10.8): nothing twice, and
    /// nothing missing but what the tap counted as dropped because the
    /// queue was full (`dropped`, see [`dropped_copies`]); with `ordered`,
    /// nothing overtaken either.
    pub fn assert_copy(&self, dropped: u64, ordered: bool) {
        for key in ["dups", "malformed"] {
            assert_eq!(self.get(key), 0, "the copy queue: {key} in {self:#?}");
        }
        assert!(
            self.get("holes") <= dropped,
            "the copy queue: {dropped} copies were dropped, but {self:#?}"
        );
        if ordered {
            for key in ["reorders", "epoch_reorders"] {
                assert_eq!(self.get(key), 0, "the copy queue: {key} in {self:#?}");
            }
        }
    }

    /// Complete, and every stream in order.
    pub fn assert_ordered(&self, what: &str) {
        self.assert_complete(what);
        for key in ["jumps", "reorders", "epoch_reorders"] {
            assert_eq!(self.get(key), 0, "{what}: {key} in {self:#?}");
        }
    }
}

/// How many copies the tap that ended after `mark` said it had dropped:
/// its copy queue was full, the observer slower than the flow (which
/// happens on a busy machine). Waits for the tap's end.
pub fn dropped_copies(run: &Run, mark: usize) -> u64 {
    let (_, ended) = run.wait_after(mark, "the tap to end", |r| {
        msg(r).starts_with("tap ") && msg(r).contains(": ended; ")
    });
    msg(&ended)
        .split(": ended; ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

/// Three sequence writers of the queue `q` and a checking reader.
/// `{wargs}` are further arguments of the writers.
pub const TAP_APP: &str = r#"
[objects]
q = { max_depth = 64 }

[[stage]]
name = "sink"
groups = ["reader"]

[[stage]]
name = "source"
groups = ["w"]

[process.reader]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--read-check ${q} --result {dir}/orig.result"
reads = ["q"]
settle = "20ms"
stop = [{ action = "terminate" }]

[process.w]
instances = 3
working_dir = "{dir}"
exec = "{testproc}"
args = "--managed --write-seq output --seq-interval 300us {wargs}"
managed = true
settings = { output = "${q}" }
writes = ["q"]
settle = "20ms"
stop = [{ action = "request" }, { action = "terminate", wait = "5s" }]
"#;

/// A sequence reader on a copy queue, run by the test itself. It is
/// killed if the test ends without [`CopyReader::finish`].
pub struct CopyReader {
    child: Option<Child>,
    result: PathBuf,
}

impl CopyReader {
    pub fn start(queue: &str, result: &Path) -> Self {
        let child = Command::new(testproc())
            .args(["--read-check", queue, "--from-any", "--result"])
            .arg(result)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self {
            child: Some(child),
            result: result.to_owned(),
        }
    }

    pub fn items(&self) -> u64 {
        SeqResult::read(&self.result).get("items")
    }

    /// Ends the reader, which first takes what is left in the queue, and
    /// returns its last result.
    pub fn finish(mut self) -> SeqResult {
        let mut child = self.child.take().unwrap();
        kill(child.id(), "TERM");
        child.wait().unwrap();
        let r = SeqResult::read(&self.result);
        assert!(r.is_final, "{r:?}");
        r
    }
}

impl Drop for CopyReader {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The reply of a `tap` command: the tap's number and the copy queue. Up
/// to 0.4.3 they were called `tap` and `copy`; the cross-version tests
/// still meet that.
pub fn tap_reply(text: &str) -> (u64, String) {
    let v = json_of(text);
    (
        v["id"]
            .as_u64()
            .or_else(|| v["tap"].as_u64())
            .unwrap_or_else(|| panic!("{text}")),
        v["queue"]
            .as_str()
            .or_else(|| v["copy"].as_str())
            .unwrap_or_else(|| panic!("{text}"))
            .to_owned(),
    )
}

fn items(run: &Run, file: &str) -> u64 {
    SeqResult::read(&run.path(file)).get("items")
}

/// Waits until the reader behind `file` has seen `more` further items.
pub fn flow(run: &Run, file: &str, more: u64) {
    let from = items(run, file);
    wait_until(&format!("{more} more items in {file}"), || {
        items(run, file) >= from + more
    });
}

/// verifies: MP-9, MP-9a, MP-9b, MP-4, SO-5; spec: §10.7, §10.8, §5.4
///
/// IT-25: a queue is tapped and untapped while three writers write to it
/// without a pause. The consumer sees every item of every writer once
/// and in order; the observer's copy has every item written while the
/// tap was in place, in order. A writer restarted in the middle comes
/// back writing to the tap queue.
#[test]
fn it_25_tap_and_untap_under_load() {
    let mut run = Run::start("tap", &TAP_APP.replace("{wargs}", ""));
    run.wait_running();
    flow(&run, "orig.result", 500);

    let reply = run.ctl_ok(&["tap", "q"]);
    let (tap, copy) = tap_reply(&reply);
    assert!(Queue::open(&copy, Mode::Read).is_ok(), "{copy}");
    let copy_result = run.path("copy.result");
    let reader = CopyReader::start(&copy, &copy_result);
    flow(&run, "orig.result", 1000);
    wait_until("copies", || reader.items() > 500);

    // The tap is shown, with its queues, and both are in the manifest.
    let doc = status(&run);
    assert_eq!(doc["taps"][0]["id"], tap, "{doc}");
    let manifest =
        std::fs::read_to_string(format!("/dev/shm/{}.manifest", run.control_queue())).unwrap();
    assert!(
        manifest.contains(&format!("queue {copy} runtime")),
        "{manifest}"
    );

    // A writer restarts while tapped: its new launch writes to the tap
    // queue from its first item (MP-4).
    let mark = run.mark();
    run.ctl_ok(&["restart", "w", "#1"]);
    run.wait_inst(mark, "w", 1, "ready");
    flow(&run, "orig.result", 1000);
    // The checking reader writes its count every 100 ms, so `flow` is
    // approximate; the copy's own count says what passed the tap.
    wait_until("copies", || reader.items() > 1000);

    let mark = run.mark();
    run.ctl_ok(&["untap", "q"]);
    let dropped = dropped_copies(&run, mark);
    flow(&run, "orig.result", 500);
    let copied = reader.finish();
    assert!(
        Queue::open(&copy, Mode::Read).is_err(),
        "the copy queue is gone"
    );

    run.shutdown(0);
    let orig = SeqResult::read(&run.path("orig.result"));
    assert!(orig.is_final, "{orig:?}");
    orig.assert_ordered("the tapped queue");
    // Four launches: three writers, one of them twice; all ended in order.
    assert_eq!(orig.get("streams"), 4, "{orig:#?}");
    assert_eq!(orig.get("ended"), 4, "{orig:#?}");
    copied.assert_copy(dropped, true);
    assert_eq!(copied.get("streams"), 4, "{copied:#?}");
    assert!(copied.get("items") > 1000, "{copied:#?}");
}

// ------------------------------------------------------------------ IT-24

/// One managed instance `m` that records what it is told. `{margs}` are
/// further arguments, `{extra}` further keys of the group.
pub const MANAGED: &str = r#"
[objects]
q = {}

[[stage]]
name = "main"
groups = ["m"]

[process.m]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--managed --settings-file {dir}/settings --managed-log {dir}/mlog {margs}"
managed = true
settings = { level = "info", output = "${q}", greeting = "hello world" }
settle = "20ms"
{extra}
"#;

fn managed(name: &str, margs: &str, extra: &str) -> Run {
    Run::start(
        name,
        &MANAGED.replace("{margs}", margs).replace("{extra}", extra),
    )
}

/// The settings file of the testproc, as a map, once it has `key`.
fn settings_with(run: &Run, key: &str, value: &str) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    wait_until(&format!("{key}={value} in the settings file"), || {
        found = std::fs::read_to_string(run.path("settings"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        found.get(key).map(String::as_str) == Some(value)
    });
    found
}

/// The lines of the testproc's protocol log.
fn mlog(run: &Run) -> Vec<String> {
    std::fs::read_to_string(run.path("mlog"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn wait_mlog(run: &Run, line: &str) {
    wait_until(&format!("`{line}` in the protocol log"), || {
        mlog(run).iter().any(|l| l == line)
    });
}

/// The one slot of group `m` in a status or describe document.
fn slot_m(doc: &Value) -> Value {
    crate::more::slots(doc)
        .into_iter()
        .find(|(g, _)| g == "m")
        .map(|(_, s)| s)
        .unwrap_or_else(|| panic!("no slot of `m` in {doc}"))
}

fn describe(run: &Run) -> Value {
    json_of(&run.ctl_ok(&["describe"]))
}

/// The settings of group `m`'s slot in a describe document.
fn described_settings(run: &Run) -> Value {
    let doc = describe(run);
    let slot = slot_m(&doc);
    assert!(slot["settings"].is_object(), "{slot}");
    slot["settings"].clone()
}

/// verifies: MP-1, MP-2, MP-3; spec: §10.1, §10.2, §10.3, §7.2
///
/// IT-24: a managed instance gets the channel as fd 3, announced in its
/// environment; its `hello` is answered with `welcome 1` and the full
/// settings, rendered for the instance, and only then is it ready.
#[test]
fn it_24_handshake_delivers_the_settings() {
    let mut run = managed("mhello", "--print-env", "");
    run.wait_running();
    let settings = settings_with(&run, "configured", "true");
    assert_eq!(settings["level"], "info");
    assert_eq!(settings["greeting"], "hello world");
    assert_eq!(settings["output"], format!("q_{}", run.pid));
    assert_eq!(settings["held"], "false");
    let log = mlog(&run);
    assert_eq!(log[0], "> hello 1 ready hold ping stop", "{log:?}");
    assert_eq!(log[1], "< welcome 1", "{log:?}");
    assert_eq!(log[5], "< settings-end", "{log:?}");
    assert_eq!(
        log.iter().filter(|l| l.starts_with("< setting ")).count(),
        3
    );
    run.wait_for("PINOUT_FD in the environment", |r| {
        is_inst(r, "m", 0) && msg(r) == "PINOUT_FD=3"
    });
    // The settings in force are part of `describe` (MP-4, I-1).
    let shown = described_settings(&run);
    assert_eq!(shown["level"], "info", "{shown}");
    assert_eq!(shown["greeting"], "hello world", "{shown}");
    run.shutdown(0);
}

/// verifies: BB-11, MP-3; spec: §11.8, §10.3
///
/// A managed group's read-only maps reach its instances twice: in
/// `PINOUT_READ_ONLY`, and in the setting `read_only` after its own.
#[test]
fn read_only_maps_are_told_to_a_managed_instance() {
    let extra = "reads = [\"facts\", \"plan\"]\nread_only = [\"facts\", \"plan\"]\n\
                 [objects.facts]\nkind = \"map\"\n[objects.plan]\nkind = \"map\"\n";
    let mut run = managed("mro", "--print-env", extra);
    run.wait_running();
    let settings = settings_with(&run, "read_only", "facts,plan");
    assert_eq!(settings["level"], "info");
    run.wait_for("PINOUT_READ_ONLY in the environment", |r| {
        is_inst(r, "m", 0) && msg(r) == "PINOUT_READ_ONLY=facts,plan"
    });
    let log = mlog(&run);
    let sent: Vec<&str> = log
        .iter()
        .filter_map(|l| l.strip_prefix("< setting "))
        .collect();
    assert_eq!(sent.last(), Some(&"read_only facts,plan"), "{log:?}");
    run.shutdown(0);
}

/// verifies: MP-2; spec: §10.2
///
/// IT-24: pinout answers `hello` with the version it will use: the
/// lower of the two. A process that offers no version pinout speaks is
/// told `reject` with the reason, and its start fails.
#[test]
fn it_24_the_version_is_negotiated_or_the_instance_rejected() {
    let mut run = managed("mnewer", "--hello-version 7", "");
    run.wait_running();
    wait_mlog(&run, "< welcome 1");
    assert_eq!(mlog(&run)[0], "> hello 7 ready hold ping stop");
    run.shutdown(0);

    let mut run = managed(
        "mversion",
        "--hello-version 0",
        "restart = \"never\"\ncritical = true",
    );
    run.wait_for("the rejection", |r| {
        msg(r).contains("protocol version 0 is not supported")
    });
    // The start of a critical group failed: startup is aborted.
    assert_eq!(run.wait_exit(), Some(2));
    // The process is told why with `reject`, but it is stopped at once
    // (a failed start), so it may be gone before it reads the line: all
    // it can have been told is the rejection.
    let told: Vec<String> = mlog(&run)
        .into_iter()
        .filter(|l| l.starts_with("< ") && l != "< EOF")
        .collect();
    assert!(
        told.iter()
            .all(|l| l.starts_with("< reject ") && l.contains("version 0")),
        "{told:?}"
    );
}

/// verifies: MP-1, X-2; spec: §10.1, §10.2
///
/// IT-24: capabilities and messages this pinout does not know, and a
/// line over the length limit, are ignored and said once; the instance
/// runs on, and what follows on the channel is still understood.
#[test]
fn it_24_unknown_and_oversized_messages_are_ignored() {
    let long = "x".repeat(17 * 1024);
    let mut run = managed(
        "munknown",
        &format!(
            "--cap telepathy --send-raw frobnicate%201 --send-raw {long} --send-raw frobnicate%202 --status alive"
        )
        .replace("%20", "-"),
        "",
    );
    run.wait_running();
    run.wait_for("the unknown message", |r| {
        is_inst(r, "m", 0) && msg(r).contains("unknown managed message `frobnicate-1` ignored")
    });
    run.wait_for("the long line", |r| {
        is_inst(r, "m", 0) && msg(r).contains("longer than 16384 bytes was skipped")
    });
    wait_until("the status after them", || {
        slot_m(&status(&run))["status"] == "alive"
    });
    // Said once per instance.
    let unknown = run
        .records()
        .iter()
        .filter(|r| msg(r).contains("unknown managed message"))
        .count();
    assert_eq!(unknown, 1);
    // The long line is nowhere in the log.
    assert!(!run.records().iter().any(|r| msg(r).contains(&long[..200])));
    run.shutdown(0);
}

/// verifies: MP-4, CLI-1h; spec: §10.3
///
/// IT-24: `set` changes a setting of the running instance, which
/// acknowledges it; the reply says so, `describe` shows the new value,
/// and a restart of the instance delivers it again.
#[test]
fn it_24_set_is_acknowledged_and_survives_a_restart() {
    let mut run = managed("mset", "", "");
    run.wait_running();
    settings_with(&run, "configured", "true");
    let out = run.ctl(&["set", "m", "level=debug", "greeting=good day"]);
    assert!(out.status.success(), "{out:?}");
    let settings = settings_with(&run, "level", "debug");
    assert_eq!(settings["greeting"], "good day");
    assert!(
        mlog(&run)
            .iter()
            .any(|l| l.starts_with("< set ") && l.ends_with(" level debug")),
        "{:?}",
        mlog(&run)
    );
    assert_eq!(described_settings(&run)["level"], "debug");

    // A new launch is given the changed values in its handshake.
    std::fs::remove_file(run.path("mlog")).unwrap();
    std::fs::remove_file(run.path("settings")).unwrap();
    let mark = run.mark();
    run.ctl_ok(&["restart", "m"]);
    run.wait_inst(mark, "m", 0, "ready");
    let settings = settings_with(&run, "configured", "true");
    assert_eq!(settings["level"], "debug");
    assert_eq!(settings["greeting"], "good day");
    assert_eq!(settings["output"], format!("q_{}", run.pid));
    assert!(mlog(&run).contains(&"< setting level debug".to_owned()));
    assert_eq!(described_settings(&run)["level"], "debug");
    run.shutdown(0);
}

/// verifies: MP-4, CLI-1h; spec: §10.3
///
/// IT-24: a `nack` reverts the setting: the command fails with the
/// process's reason, `describe` shows the old value, and so does the
/// next launch.
#[test]
fn it_24_a_nack_reverts_the_setting() {
    let mut run = managed("mnack", "--nack level", "");
    run.wait_running();
    settings_with(&run, "configured", "true");
    let out = run.ctl(&["set", "m", "level=debug"]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("refused by --nack"), "{text}");
    assert_eq!(described_settings(&run)["level"], "info");
    // A setting it accepts still changes.
    run.ctl_ok(&["set", "m", "greeting=hi"]);
    assert_eq!(described_settings(&run)["greeting"], "hi");

    std::fs::remove_file(run.path("settings")).unwrap();
    let mark = run.mark();
    run.ctl_ok(&["restart", "m"]);
    run.wait_inst(mark, "m", 0, "ready");
    let settings = settings_with(&run, "configured", "true");
    assert_eq!(settings["level"], "info");
    assert_eq!(settings["greeting"], "hi");
    run.shutdown(0);
}

/// verifies: MP-4, CLI-1h; spec: §10.3
///
/// IT-24: a `set` that is not answered within 10 s is reverted, and the
/// command fails saying so.
#[test]
fn it_24_an_unanswered_set_times_out_and_reverts() {
    let mut run = managed("mtimeout", "--no-ack", "");
    run.wait_running();
    settings_with(&run, "configured", "true");
    let started = Instant::now();
    let out = run.ctl(&["set", "m", "level=debug"]);
    let took = started.elapsed();
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    assert!(
        took >= Duration::from_secs(9) && took < Duration::from_secs(20),
        "{took:?}"
    );
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("no answer"), "{text}");
    assert_eq!(described_settings(&run)["level"], "info");
    run.shutdown(0);
}

/// verifies: MP-8; spec: §10.4
///
/// IT-24: an instance that stops answering `ping` is taken for hung and
/// restarted, as if `restart` had been asked for it. The timeout leaves a
/// loaded runner time to answer the pings before the hang: with 300 ms, a
/// helper that stalled in its handshake was restarted before its first
/// `pong`.
#[test]
fn it_24_a_hung_instance_is_restarted() {
    let mut run = managed(
        "mlive",
        "--pong-count 3",
        "[process.m.liveness]\ninterval = \"200ms\"\ntimeout = \"2s\"",
    );
    run.wait_running();
    let first = run.pid_of(0, "m", 0);
    let pongs = |run: &Run| {
        mlog(run)
            .iter()
            .filter(|l| l.starts_with("> pong "))
            .count()
    };
    wait_until("three pongs from the first process", || pongs(&run) >= 3);
    let (at, _) = run.wait_for("the hang", |r| {
        is_inst(r, "m", 0) && msg(r).contains("liveness: no `pong` within 2s: restarting")
    });
    let second = run.pid_of(at, "m", 0);
    assert_ne!(first, second);
    wait_until("the first process to be gone", || !alive(first));
    run.shutdown(0);
}

/// verifies: MP-8; spec: §10.4
///
/// A stopped (SIGSTOP) instance cannot answer either: the hang is found
/// and the instance replaced (TESTING §10.3).
#[test]
fn it_24_a_frozen_instance_is_restarted() {
    let mut run = managed(
        "mfrozen",
        "",
        // A timeout a loaded CPU cannot miss: under the one-CPU stress
        // runs, 300 ms was missed and the instance replaced before the test
        // froze it.
        "[process.m.liveness]\ninterval = \"100ms\"\ntimeout = \"2s\"",
    );
    run.wait_running();
    let first = run.pid_of(0, "m", 0);
    // Any answer: ping numbers run on across instances, so had the first
    // been replaced, `ping 1` would never be answered.
    wait_until("a `pong` in the protocol log", || {
        mlog(&run).iter().any(|l| l.starts_with("> pong "))
    });
    let mark = run.mark();
    kill(first, "STOP");
    run.wait_after(mark, "the hang", |r| msg(r).contains("liveness: no `pong`"));
    let second = run.pid_of(mark, "m", 0);
    assert_ne!(first, second);
    wait_until("the frozen process to be gone", || !alive(first));
    run.shutdown(0);
}

/// verifies: MP-5; spec: §10.4, §7.3
///
/// IT-24: with `ready.notify`, the instance is ready when it says so,
/// not before; one that never says so fails its start.
#[test]
fn it_24_readiness_is_reported_by_the_process() {
    let clock = crate::harness::Clock::start();
    let mut run = managed(
        "mready",
        "--ready-after 400ms",
        "[process.m.ready]\nnotify = true\nnotify_timeout = \"10s\"",
    );
    let (_, started) = run.wait_inst(0, "m", 0, "started");
    let (_, ready) = run.wait_inst(0, "m", 0, "ready");
    let waited = crate::harness::ts_millis(&ready) - crate::harness::ts_millis(&started);
    assert!(
        (380..5000).contains(&waited) || clock.was_set(),
        "{waited} ms"
    );
    wait_mlog(&run, "> ready");
    run.shutdown(0);

    let mut run = managed(
        "mnever",
        "--never-ready",
        "restart = \"never\"\ncritical = true\n[process.m.ready]\nnotify = true\nnotify_timeout = \"300ms\"",
    );
    run.wait_for("the failed start", |r| {
        msg(r).contains("no `ready` within `ready.notify_timeout`")
    });
    assert_eq!(run.wait_exit(), Some(2));
}

/// verifies: MP-7, P-8a; spec: §10.5, §7.5
///
/// IT-24: a `request` stop step sends `stop` on the channel, and a
/// process that honours it exits without a signal. A process that did
/// not declare the `stop` capability is not asked: the step is skipped
/// with a log line, and the next step stops it.
#[test]
fn it_24_the_request_step_asks_the_process_to_stop() {
    let stop = "stop = [{ action = \"request\" }, { action = \"terminate\", wait = \"10s\" }]";
    let mut run = managed("mstop", "--ignore-term", stop);
    run.wait_running();
    let pid = run.pid_of(0, "m", 0);
    let mark = run.mark();
    let started = Instant::now();
    run.ctl_ok(&["stop", "m"]);
    run.wait_after(mark, "the exit", |r| {
        is_inst(r, "m", 0) && msg(r) == "exited: exit status 0"
    });
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!alive(pid));
    wait_mlog(&run, "< stop");
    run.shutdown(0);

    let mut run = managed("mnostop", "--no-cap stop", stop);
    run.wait_running();
    let mark = run.mark();
    run.ctl_ok(&["stop", "m"]);
    run.wait_after(mark, "the skipped step", |r| {
        msg(r).contains("stop step `request` skipped: the process did not declare the `stop`")
    });
    run.wait_after(mark, "the exit", |r| {
        is_inst(r, "m", 0) && msg(r) == "exited: signal 15 (SIGTERM)"
    });
    assert!(!mlog(&run).contains(&"< stop".to_owned()));
    run.shutdown(0);
}

/// verifies: MP-6, O-5, I-1; spec: §10.6, §12.5
///
/// IT-24: the latest `status` text and metric values of an instance are
/// shown in `status` and `describe`; messages beyond 50 a second are
/// dropped and counted.
#[test]
fn it_24_status_and_metrics_are_shown() {
    let mut run = managed(
        "mstatus",
        "--status warming-up --metric depth=3 --metric rate=1.5 --flood-status 500",
        "",
    );
    run.wait_running();
    let mut slot = Value::Null;
    // The flood may still be arriving when the first drops are counted:
    // wait until most of it has been.
    wait_until("the status and the metrics", || {
        slot = slot_m(&status(&run));
        slot["status"]
            .as_str()
            .is_some_and(|s| s.starts_with("flood "))
            && slot["messages_dropped"].as_u64().is_some_and(|n| n >= 400)
    });
    assert_eq!(slot["metrics"]["depth"], 3.0, "{slot}");
    assert_eq!(slot["metrics"]["rate"], 1.5, "{slot}");
    let dropped = slot["messages_dropped"].as_u64().unwrap();
    assert!((400..500).contains(&dropped), "{slot}");
    run.wait_for("the rate limit", |r| {
        msg(r).contains("managed messages arrive faster than 50 a second")
    });
    let described = slot_m(&describe(&run));
    assert!(described["status"].as_str().unwrap().starts_with("flood "));
    assert_eq!(described["metrics"]["depth"], 3.0, "{described}");
    // The text form shows them too.
    let text = String::from_utf8(
        Command::new(pinout_bin())
            .args(["status", &run.target()])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(text.contains("flood "), "{text}");
    run.shutdown(0);
}

/// verifies: MP-1, P-13; spec: §10.1
///
/// IT-24: when pinout dies, the instance reads end-of-file on its
/// channel.
#[test]
fn it_24_the_channel_ends_when_pinout_dies() {
    let mut run = managed("meof", "--ignore-term", "");
    run.wait_running();
    let pid = run.pid_of(0, "m", 0);
    settings_with(&run, "configured", "true");
    run.signal("KILL");
    run.wait_exit();
    run.expect_leftovers = true;
    wait_mlog(&run, "< EOF");
    wait_until("the instance to end", || !alive(pid));
}

/// verifies: MP-2; spec: §10.2
///
/// A managed process that says nothing for 10 s after its launch fails
/// its start.
#[test]
fn it_24_a_silent_process_fails_its_start() {
    // Before the launch, so that a slow launch cannot make the 10 s look
    // shorter.
    let started = Instant::now();
    let mut run = managed(
        "msilent",
        "--no-hello --hang",
        "restart = \"never\"\ncritical = true",
    );
    run.wait_for("the failed start", |r| msg(r).contains("no `hello`"));
    assert!(started.elapsed() >= Duration::from_secs(9));
    assert_eq!(run.wait_exit(), Some(2));
}

// ------------------------------------------------------- taps: more cases

/// verifies: MP-9c; spec: §10.7
///
/// IT-26: an unordered untap does not hold the writers. Under load no
/// item is lost and none arrives twice; a writer's items may be
/// reordered around the switch.
#[test]
fn it_26_unordered_untap_loses_and_duplicates_nothing() {
    let mut run = Run::start("untap", &TAP_APP.replace("{wargs}", ""));
    run.wait_running();
    flow(&run, "orig.result", 300);
    for round in 0..3 {
        let (_, copy) = tap_reply(&run.ctl_ok(&["tap", "q"]));
        let copy_result = run.path(&format!("copy{round}.result"));
        let reader = CopyReader::start(&copy, &copy_result);
        flow(&run, "orig.result", 600);
        // `flow` is approximate (the count is written every 100 ms); the
        // copy's own count says what passed the tap.
        wait_until("copies", || reader.items() > 300);
        let mark = run.mark();
        let reply = run.ctl_ok(&["untap", "q", "unordered"]);
        assert!(reply.contains("untap of `q`: done"), "{reply}");
        let dropped = dropped_copies(&run, mark);
        flow(&run, "orig.result", 300);
        let copied = reader.finish();
        copied.assert_copy(dropped, false);
        assert!(copied.get("items") > 300, "{copied:#?}");
        assert!(Queue::open(&copy, Mode::Read).is_err());
    }
    run.shutdown(0);
    let orig = SeqResult::read(&run.path("orig.result"));
    assert!(orig.is_final, "{orig:?}");
    orig.assert_complete("the tapped queue");
    assert_eq!(orig.get("ended"), 3, "{orig:#?}");
    assert_eq!(orig.get("epoch_reorders"), 0, "{orig:#?}");
}

/// Whether [`killed_when`] works here: it does not where a call cannot be
/// run one instruction at a time (see testproc's `MAX_STEPS`).
fn calls_can_be_stepped() -> bool {
    let name = format!("it_steps_{}", std::process::id());
    let q = Queue::create(&name, 1, Mode::ReadWrite).unwrap();
    let out = Command::new(testproc())
        .args(["--kill-when", "linked", "--traced-add", &name, "x"])
        .output();
    q.destroy().unwrap();
    let out = out.unwrap();
    let can = out.status.success();
    assert!(
        can || (cfg!(target_arch = "aarch64") && out.status.code() == Some(3)),
        "{}",
        text(&out.stderr)
    );
    can
}

/// Has a process make one call on `queue` (add `item`, or remove one) and
/// be killed at the very point of the call where the queue is `state`:
/// `linked` or `unlinked` (see testproc's `--kill-when`).
fn killed_when(state: &str, queue: &str, item: Option<&str>) {
    let mut c = Command::new(testproc());
    c.args(["--kill-when", state]);
    match item {
        Some(item) => c.args(["--traced-add", queue, item]),
        None => c.args(["--traced-remove", queue]),
    };
    let out = c.output().unwrap();
    assert!(out.status.success(), "{state}: {}", text(&out.stderr));
}

/// verifies: MP-9; spec: §10.7
///
/// A process killed in the middle of a call on the tap queue leaves
/// steps of the call undone. The queue's count is right all the same
/// (libshr 0.21.0), the untap ends, every item in the tap queue reaches
/// the original, and nothing else does.
#[test]
fn an_untap_drains_a_tap_queue_a_process_was_killed_in() {
    if !calls_can_be_stepped() {
        eprintln!("skipped: a libshr call cannot be single-stepped here");
        return;
    }
    // The managed writers write nothing: the test does.
    let app = TAP_APP.replace(
        "--managed --write-seq output --seq-interval 300us",
        "--managed",
    );
    let mut run = Run::start("strand", &app.replace("{wargs}", ""));
    run.wait_running();
    let put = |q: &str, item: &str| Queue::open(q, Mode::Write).unwrap().add(item.as_bytes());
    for case in 0..3 {
        let reply = run.ctl_ok(&["tap", "q"]);
        let v = json_of(&reply);
        let name = v["tap_queue"].as_str().unwrap().to_owned();
        let copy = v["queue"].as_str().unwrap().to_owned();
        let t = Queue::open(&name, Mode::Read).unwrap();
        let stream = format!("case{case}.0");
        let (first, second) = (format!("{stream}:0"), format!("{stream}:1"));
        // How many items must arrive.
        let want = match case {
            // On the list, but no waiting remove was woken for it.
            0 => {
                killed_when("linked", &name, Some(&first));
                1
            }
            // The same, and a whole item behind it.
            1 => {
                killed_when("linked", &name, Some(&first));
                put(&name, &second).unwrap();
                2
            }
            // A tee killed after it took the item off the list. The item
            // was in its hand, and is lost.
            _ => {
                // This tap's tee, not the one before: the log can be read
                // later than the reply.
                let from = format!("): {name} -> ");
                let (_, started) = run.wait_for("the tee", |r| {
                    msg(r).contains("tee started (pid ") && msg(r).contains(&from)
                });
                let tee: u32 = msg(&started)
                    .split_once("(pid ")
                    .and_then(|(_, rest)| rest.split_once(')'))
                    .and_then(|(pid, _)| pid.parse().ok())
                    .unwrap();
                kill(tee, "STOP");
                wait_until("the tee to be stopped", || {
                    std::fs::read_to_string(format!("/proc/{tee}/stat"))
                        .is_ok_and(|s| s.rsplit_once(')').unwrap().1.starts_with(" T"))
                });
                // Stopped, it does not run to take this one.
                put(&name, "junk").unwrap();
                killed_when("unlinked", &name, None);
                assert_eq!(t.count(), 0);
                kill(tee, "CONT");
                0
            }
        };
        let before = items(&run, "orig.result");
        let reply = run.ctl_ok(&["untap", "q"]);
        assert!(reply.contains("untap of `q`: done"), "case {case}: {reply}");
        assert!(Queue::open(&name, Mode::Read).is_err());
        assert!(Queue::open(&copy, Mode::Read).is_err());
        // An item straight to the original shows that all before it came.
        put(&format!("q_{}", run.pid), &format!("after{case}.0:0")).unwrap();
        wait_until(&format!("case {case}: the items"), || {
            items(&run, "orig.result") > before + want
        });
        assert_eq!(items(&run, "orig.result"), before + want + 1, "case {case}");
    }
    run.shutdown(0);
    let orig = SeqResult::read(&run.path("orig.result"));
    for key in ["malformed", "holes", "dups", "jumps"] {
        assert_eq!(orig.get(key), 0, "{key} in {orig:#?}");
    }
}

/// verifies: MP-9, MP-9a, MP-9c; spec: §10.7
///
/// Writers that do not support `hold` can be tapped only `unordered`:
/// the ordered tap is refused with the way out, and the unordered tap
/// and its untap lose and duplicate nothing.
#[test]
fn a_writer_without_hold_is_tapped_only_unordered() {
    let mut run = Run::start("nohold", &TAP_APP.replace("{wargs}", "--no-cap hold"));
    run.wait_running();
    flow(&run, "orig.result", 300);
    let out = run.ctl(&["tap", "q"]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains("does not support `hold`") && text.contains("tap q unordered"),
        "{text}"
    );
    assert!(status(&run)["taps"].as_array().is_none_or(Vec::is_empty));

    let (_, copy) = tap_reply(&run.ctl_ok(&["tap", "q", "unordered"]));
    let copy_result = run.path("copy.result");
    let reader = CopyReader::start(&copy, &copy_result);
    flow(&run, "orig.result", 600);
    let mark = run.mark();
    run.ctl_ok(&["untap", "q"]);
    let dropped = dropped_copies(&run, mark);
    flow(&run, "orig.result", 300);
    reader.finish().assert_copy(dropped, false);
    run.shutdown(0);
    let orig = SeqResult::read(&run.path("orig.result"));
    orig.assert_complete("the tapped queue");
    assert_eq!(orig.get("ended"), 3, "{orig:#?}");
}

/// verifies: MP-9a, I-2; spec: §10.7
///
/// A tap is refused, with the reason, when a writer of the queue is not
/// managed, when no group declares that it writes to it, and when the
/// object is not a queue. Nothing is created for a refused tap.
#[test]
fn a_tap_is_refused_for_unmanaged_or_undeclared_writers() {
    let body = r#"
[objects]
plain = {}
nobody = {}
board = { kind = "map" }

[[stage]]
name = "main"
groups = ["u"]

[process.u]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang ${plain} ${nobody}"
writes = ["plain"]
settle = "20ms"
"#
    .replace("--hang ${plain} ${nobody}", "--hang");
    let mut run = Run::start("refuse", &body);
    run.wait_running();
    let before = crate::harness::shm_names(&format!("_{}", run.pid));
    for (object, why) in [
        ("plain", "writer group `u` is not managed"),
        ("nobody", "no group declares `nobody` in `writes`"),
        ("board", "`board` is a map, not a queue"),
        ("nothing", "no object `nothing`"),
    ] {
        let out = run.ctl(&["tap", object]);
        assert_eq!(out.status.code(), Some(5), "{object}: {out:?}");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(text.contains(why), "{object}: {text}");
    }
    let out = run.ctl(&["untap", "plain"]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    assert_eq!(crate::harness::shm_names(&format!("_{}", run.pid)), before);
    run.shutdown(0);
}

/// The pid of the tee of the application's one tap, from the manifest.
fn tee_pid(run: &Run) -> u32 {
    let manifest = format!("/dev/shm/{}.manifest", run.control_queue());
    let mut pid = 0;
    wait_until("the tee's proc line", || {
        pid = std::fs::read_to_string(&manifest)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.strip_prefix("proc pinout.tee "))
            .filter_map(|l| l.split_whitespace().nth(1)?.parse().ok())
            .next()
            .unwrap_or(0);
        pid != 0 && alive(pid)
    });
    pid
}

/// verifies: MP-9, MP-9b; spec: §10.7, §10.8
///
/// The tee is supervised: killed in the middle of the traffic, it is
/// started again and goes on with what is in the tap queue. Nothing is
/// duplicated, and at most the one item the dead tee held is lost.
#[test]
fn a_killed_tee_is_restarted_and_duplicates_nothing() {
    let mut run = Run::start("teekill", &TAP_APP.replace("{wargs}", ""));
    run.wait_running();
    let (_, copy) = tap_reply(&run.ctl_ok(&["tap", "q"]));
    let copy_result = run.path("copy.result");
    let reader = CopyReader::start(&copy, &copy_result);
    flow(&run, "orig.result", 500);
    let first = tee_pid(&run);
    kill(first, "KILL");
    run.wait_msg("the tee ended unexpectedly (killed by signal 9 (SIGKILL)); restarting it");
    wait_until("the new tee", || tee_pid(&run) != first);
    flow(&run, "orig.result", 1000);
    run.ctl_ok(&["untap", "q"]);
    flow(&run, "orig.result", 300);
    let copied = reader.finish();
    run.shutdown(0);
    let orig = SeqResult::read(&run.path("orig.result"));
    assert!(orig.is_final);
    for r in [&orig, &copied] {
        assert_eq!(r.get("dups"), 0, "{r:#?}");
        assert_eq!(r.get("reorders"), 0, "{r:#?}");
    }
    assert!(orig.get("holes") <= 1, "{orig:#?}");
    // The copy may miss more than the item the dead tee held: what did
    // not fit into the copy queue while the new tee caught up with the
    // tap queue (the tap counts those).
}

/// verifies: MP-9, SO-5; spec: §10.7, §6.3, §5.4
///
/// A tap that is still in place at shutdown is ended by it: the tee is
/// stopped and the run-time queues are destroyed before the objects go.
/// The same holds when the shutdown arrives in the middle of an untap.
#[test]
fn taps_end_with_the_application() {
    let mut run = Run::start("tapend", &TAP_APP.replace("{wargs}", ""));
    run.wait_running();
    let (_, copy) = tap_reply(&run.ctl_ok(&["tap", "q"]));
    flow(&run, "orig.result", 300);
    let tee = tee_pid(&run);
    run.shutdown(0);
    assert!(!alive(tee));
    assert!(Queue::open(&copy, Mode::Read).is_err());
    // The harness checks on the way out that nothing is left in /dev/shm.

    let mut run = Run::start("tapend2", &TAP_APP.replace("{wargs}", ""));
    run.wait_running();
    run.ctl_ok(&["tap", "q"]);
    flow(&run, "orig.result", 300);
    let tee = tee_pid(&run);
    let untap = Command::new(pinout_bin())
        .args(["ctl", &run.target(), "untap", "q"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    run.shutdown(0);
    let _ = untap.wait_with_output();
    assert!(!alive(tee));
}

/// verifies: NF-7a, CLI-1d, SO-5; spec: §15.3, §5.4, §5.5
///
/// After `kill -9` of pinout during a tap, `pinout clean` stops the tee
/// with the instances and removes the tap queue and the copy queue with
/// the other objects: all of them are in the manifest.
#[test]
fn clean_after_sigkill_during_a_tap() {
    let mut run = Run::start("tapclean", &TAP_APP.replace("{wargs}", ""));
    run.wait_running();
    let reply = json_of(&run.ctl_ok(&["tap", "q"]));
    let (tap_q, copy) = (
        reply["tap_queue"].as_str().unwrap().to_owned(),
        reply["queue"].as_str().unwrap().to_owned(),
    );
    flow(&run, "orig.result", 300);
    let tee = tee_pid(&run);
    run.expect_leftovers = true;
    run.signal("KILL");
    assert_eq!(run.wait_exit(), None);
    assert!(alive(tee), "the tee outlives pinout");
    assert!(Queue::open(&tap_q, Mode::Read).is_ok());
    assert!(Queue::open(&copy, Mode::Read).is_ok());

    let clean = Command::new(pinout_bin())
        .args(["clean", &run.target()])
        .output()
        .unwrap();
    assert!(clean.status.success(), "{clean:?}");
    wait_until("the tee to be gone", || !alive(tee));
    assert!(Queue::open(&tap_q, Mode::Read).is_err());
    assert!(Queue::open(&copy, Mode::Read).is_err());
    let (names, pids) = run.leftovers();
    assert!(names.is_empty() && pids.is_empty(), "{names:?} {pids:?}");
}

// ------------------------------------------------------------ output taps

/// Takes one vector item from a queue, as its fields.
fn take_fields(queue: &Queue, wait: Duration) -> Option<Vec<String>> {
    let mut buf = RecvBuf::new();
    let item = queue.remove_timeout(&mut buf, wait).unwrap()?;
    Some(
        item.fields
            .iter()
            .map(|(_, f)| String::from_utf8_lossy(f).into_owned())
            .collect(),
    )
}

/// verifies: I-4, SO-5; spec: §12.6, §5.4
///
/// `tap-output` copies every line the selected instances write, of
/// stdout and stderr and across restarts, to a run-time queue, as
/// `[stage, group, index, pid, out|err, line]`, without taking it from
/// the log; other instances are not copied. `untap-output` ends it and
/// destroys the queue. A queue nobody reads costs lines, not progress.
#[test]
fn an_output_tap_copies_the_lines_of_the_selected_instances() {
    let body = r#"
[[stage]]
name = "main"
groups = ["talk", "other"]

[process.talk]
instances = 2
working_dir = "{dir}"
exec = "/bin/sh"
args = "{dir}/talk.sh"
settle = "20ms"

[process.other]
instances = 1
working_dir = "{dir}"
exec = "/bin/sh"
args = "{dir}/talk.sh"
settle = "20ms"
"#;
    let id = crate::harness::unique_id("outtap");
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("talk.sh"),
        "n=0\nwhile :; do n=$((n+1)); echo \"out $PINOUT_GROUP $n\"; echo \"err $PINOUT_GROUP $n\" >&2; sleep 0.02; done\n",
    )
    .unwrap();
    let mut run = Run::start_in(id, dir, &format!("{}{body}", header("")), &[]);
    run.wait_running();
    let reply = json_of(&run.ctl_ok(&["tap-output", "talk", "#1"]));
    let (tap, name) = (
        reply["id"].as_u64().unwrap(),
        reply["queue"].as_str().unwrap().to_owned(),
    );
    let queue = Queue::open(&name, Mode::Read).unwrap();
    let pid = run.pid_of(0, "talk", 1);
    let mut seen = (0, 0);
    let mut last_out = 0u64;
    while seen.0 < 20 || seen.1 < 20 {
        let f = take_fields(&queue, Duration::from_secs(10)).expect("a line");
        assert_eq!(f.len(), 6, "{f:?}");
        assert_eq!(&f[..4], ["main", "talk", "1", &pid.to_string()], "{f:?}");
        let n: u64 = f[5].rsplit(' ').next().unwrap().parse().unwrap();
        match f[4].as_str() {
            "out" => {
                assert_eq!(f[5], format!("out talk {n}"));
                // Every line, in order.
                assert!(last_out == 0 || n == last_out + 1, "{f:?} after {last_out}");
                last_out = n;
                seen.0 += 1;
            }
            "err" => {
                assert_eq!(f[5], format!("err talk {n}"));
                seen.1 += 1;
            }
            other => panic!("stream {other:?}"),
        }
    }
    // The lines still reach the log.
    run.wait_for("a tapped line in the log", |r| {
        is_inst(r, "talk", 1) && msg(r) == format!("out talk {last_out}")
    });

    // The tap follows the slot across a restart.
    let mark = run.mark();
    run.ctl_ok(&["restart", "talk", "#1"]);
    let new_pid = run.pid_of(mark, "talk", 1);
    wait_until("a line of the new launch", || {
        take_fields(&queue, Duration::from_secs(10))
            .is_some_and(|f| f[3] == new_pid.to_string() && f[5] == "out talk 1")
    });

    // Nobody reads for a while: the instance is not held up.
    drop(queue);
    let mark = run.mark();
    run.wait_after(mark, "progress without a reader", |r| {
        is_inst(r, "talk", 1)
            && msg(r)
                .strip_prefix("out talk ")
                .and_then(|n| n.parse::<u64>().ok())
                .is_some_and(|n| n > 100)
    });

    let out = run.ctl(&["untap-output", &tap.to_string()]);
    assert!(out.status.success(), "{out:?}");
    wait_until("the queue to be destroyed", || {
        Queue::open(&name, Mode::Read).is_err()
    });
    let out = run.ctl(&["untap-output", &tap.to_string()]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");

    // A tap that is left is ended by the shutdown.
    let reply = json_of(&run.ctl_ok(&["tap-output", "*"]));
    let left = reply["queue"].as_str().unwrap().to_owned();
    assert!(Queue::open(&left, Mode::Read).is_ok());
    run.shutdown(0);
    assert!(Queue::open(&left, Mode::Read).is_err());
}

// ------------------------------------------- tool groups, control queues

/// verifies: I-5; spec: §3.6, §6.3, §8.5
///
/// A tool group has no instance until one is started on demand; it is
/// outside the stages, and at shutdown it is stopped first.
#[test]
fn a_tool_group_starts_on_demand_and_stops_first() {
    let body = r#"
[[stage]]
name = "main"
groups = ["keep"]

[process.keep]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[process.agent]
tool = true
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang --write-pid {dir}/agent.pid"
settle = "20ms"
"#;
    let mut run = Run::start("tool", body);
    run.wait_running();
    assert!(!run.path("agent.pid").exists());
    let doc = status(&run);
    let tools = doc["tools"].as_array().unwrap_or_else(|| panic!("{doc}"));
    assert_eq!(tools[0]["name"], "agent", "{doc}");
    assert_eq!(tools[0]["slots"].as_array().unwrap().len(), 0, "{doc}");

    run.ctl_ok(&["start", "agent", "1"]);
    let pid = crate::harness::wait_pid_file(&run.path("agent.pid"));
    run.wait_inst(0, "agent", 0, "ready");
    let doc = status(&run);
    assert_eq!(
        doc["tools"][0]["slots"].as_array().unwrap().len(),
        1,
        "{doc}"
    );
    assert_eq!(doc["app"]["state"], "running", "{doc}");
    // `*` does not reach a tool group.
    let mark = run.mark();
    run.ctl_ok(&["restart", "*"]);
    run.wait_inst(mark, "keep", 0, "ready");
    assert!(alive(pid));

    run.shutdown(0);
    let records = run.records();
    let at = |group: &str| {
        records
            .iter()
            .position(|r| r["group"] == group && msg(r) == "stopped")
            .unwrap_or_else(|| panic!("{group} was not stopped"))
    };
    assert!(at("agent") < at("keep"), "the tool group goes first");
    // A tool group that stopped by itself is not a failure of the run.
    assert!(!alive(pid));
}

/// verifies: I-6, C-1c; spec: §8.1
///
/// A group with `control = { allow = [...] }` has a control queue of its
/// own, which `${pinout.control_q}` names for it. A command on its list
/// is carried out and audited with the group as its source; any other
/// is rejected and logged.
#[test]
fn a_group_control_queue_takes_only_the_allowed_commands() {
    let body = r#"
[[stage]]
name = "main"
groups = ["keep", "victim"]

[process.keep]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[process.victim]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[process.agent]
tool = true
working_dir = "{dir}"
exec = "{testproc}"
args = "--write-pid {dir}/q.${pinout.control_q} --hang"
control = { allow = ["status", "stop"] }
settle = "20ms"
"#;
    let mut run = Run::start("gctl", body);
    run.wait_running();
    run.ctl_ok(&["start", "agent", "1"]);
    run.wait_inst(0, "agent", 0, "ready");
    // The queue the agent was given is its own, not the main one.
    let name = std::fs::read_dir(run.dir.path())
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .find_map(|n| n.strip_prefix("q.").map(str::to_owned))
        .expect("the agent's control queue");
    assert_ne!(name, run.control_queue());
    assert!(name.contains(&run.id), "{name}");
    let queue = Queue::open(&name, Mode::Write).unwrap();

    let keep = run.pid_of(0, "keep", 0);
    let mark = run.mark();
    queue.add(b"restart keep").unwrap();
    run.wait_after(mark, "the rejection", |r| {
        msg(r).contains("group `agent` may not send `restart`")
    });
    queue.add(b"shutdown").unwrap();
    run.wait_after(mark, "the second rejection", |r| {
        msg(r).contains("group `agent` may not send `shutdown`")
    });

    queue.add(b"stop victim").unwrap();
    let (_, audit) = run.wait_after(mark, "the audit line", |r| {
        r["fields"]["audit"] == "true" && msg(r).contains("stop victim")
    });
    assert!(msg(&audit).contains("group:agent"), "{audit}");
    run.wait_inst(mark, "victim", 0, "stopped");
    assert!(alive(keep), "the refused restart did not happen");
    assert!(
        run.find(|r| is_inst(r, "keep", 0) && msg(r) == "stopped")
            .is_none()
    );
    run.shutdown(0);
}

/// verifies: I-7, I-6, C-1c; spec: §8.1, §8.8, §12.5
///
/// With `approve = true`, a command from the group's queue waits: it is
/// logged with its id, listed by `status`, and carried out only when an
/// operator runs `pinout ctl <target> approve <id>`; `deny` drops it.
#[test]
fn a_held_group_command_runs_when_approved() {
    let body = r#"
[[stage]]
name = "main"
groups = ["victim", "spared"]

[process.victim]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[process.spared]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"

[process.agent]
tool = true
working_dir = "{dir}"
exec = "{testproc}"
args = "--write-pid {dir}/q.${pinout.control_q} --hang"
control = { allow = ["stop"], approve = true }
settle = "20ms"
"#;
    let mut run = Run::start("gheld", body);
    run.wait_running();
    run.ctl_ok(&["start", "agent", "1"]);
    run.wait_inst(0, "agent", 0, "ready");
    let name = std::fs::read_dir(run.dir.path())
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .find_map(|n| n.strip_prefix("q.").map(str::to_owned))
        .expect("the agent's control queue");
    let queue = Queue::open(&name, Mode::Write).unwrap();

    let victim = run.pid_of(0, "victim", 0);
    let spared = run.pid_of(0, "spared", 0);
    let mark = run.mark();
    queue.add(b"stop victim").unwrap();
    queue.add(b"stop spared").unwrap();
    let (_, held) = run.wait_after(mark, "the held line", |r| {
        msg(r).contains("command 1 from group:agent held for approval")
    });
    assert!(
        msg(&held).contains(&format!(
            "stop victim (`pinout ctl {} approve 1` or `deny 1`)",
            run.id
        )),
        "{held}"
    );
    run.wait_after(mark, "the second held line", |r| {
        msg(r).contains("command 2 from group:agent held for approval: stop spared")
    });
    let doc = status(&run);
    assert_eq!(doc["held"][0]["id"], 1, "{doc}");
    assert_eq!(doc["held"][0]["command"], "stop victim", "{doc}");
    assert_eq!(doc["held"][1]["group"], "agent", "{doc}");
    let shown = Command::new(pinout_bin())
        .args(["status", &run.target()])
        .output()
        .unwrap();
    assert!(
        text(&shown.stdout).contains("held 1 from group agent for "),
        "{}",
        text(&shown.stdout)
    );
    assert!(alive(victim), "nothing runs before approval");

    assert!(
        run.ctl_ok(&["approve", "1"])
            .contains("approved 1: stop victim")
    );
    run.wait_inst(mark, "victim", 0, "stopped");
    assert!(run.ctl_ok(&["deny", "2"]).contains("denied 2: stop spared"));
    let out = run.ctl(&["approve", "2"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    let said = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(said.contains("no command 2 is held for approval"), "{said}");
    assert!(alive(spared), "a denied command does not run");
    assert!(
        run.find(|r| is_inst(r, "spared", 0) && msg(r) == "stopped")
            .is_none()
    );
    let doc = status(&run);
    assert!(doc.get("held").is_none(), "{doc}");
    run.shutdown(0);
}

/// verifies: BB-7; spec: §11.5
///
/// A fan-out whose tee has died and is waiting to be started again when
/// the application shuts down still forwards what is left in its
/// source, as a fan-out that runs does.
#[test]
fn a_fanout_without_a_tee_at_shutdown_still_forwards_what_is_left() {
    let out = format!("x{}_out", crate::harness::unique_id("fodrain"));
    let guard = shr::testing::ShmGuard::for_name(out.clone());
    let body = format!(
        r#"
[objects.src]
max_depth = 512

[objects.kept]
ownership = "exported"
persist = true
name = "{out}"

[fanout.spread]
from = "src"
to = ["kept"]
blocking = ["kept"]

[[stage]]
name = "main"
groups = ["keep"]

[process.keep]
instances = 1
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--hang"
settle = "20ms"
"#
    );
    let mut run = Run::start("fodrain", &body);
    run.wait_running();
    let (_, started) = run.wait_for("the fan-out to start", |r| {
        msg(r).starts_with("fan-out `spread` started (pid ")
    });
    let pid: u32 = msg(&started)
        .split("(pid ")
        .nth(1)
        .and_then(|rest| rest.split(')').next()?.parse().ok())
        .unwrap();
    // Give the tee the time to be idle, so that it holds no item.
    std::thread::sleep(Duration::from_millis(600));
    kill(pid, "KILL");
    run.wait_msg("fan-out `spread` ended unexpectedly");
    let src = Queue::open(&format!("src_{}", run.pid), Mode::Write).unwrap();
    for i in 0..100 {
        src.add(format!("m{i}").as_bytes()).unwrap();
    }
    // Within the backoff of the fan-out: no tee runs.
    run.shutdown(0);
    let kept = Queue::open(&out, Mode::Read).unwrap();
    let mut buf = RecvBuf::new();
    for i in 0..100 {
        let item = kept.remove(&mut buf).unwrap().expect("every item");
        assert_eq!(item.bytes(), format!("m{i}").as_bytes());
    }
    drop(guard);
}

// ---------------------------------------------------------- `pinout tee`

/// verifies: MP-9b, BB-7; spec: §10.8
///
/// `pinout tee` by itself: every item reaches the `--to` queue in order;
/// a full `--copy` queue costs copies, which the `drops` line counts;
/// `idle` is written once nothing is left; SIGTERM ends it with status 0.
#[test]
fn tee_cli_reports_drops_and_idle() {
    use std::io::{BufRead as _, BufReader};
    let names: Vec<String> = ["from", "to", "copy"]
        .iter()
        .map(|n| format!("{}_{n}", crate::harness::unique_id("tee")))
        .collect();
    let guards: Vec<shr::testing::ShmGuard> = names
        .iter()
        .map(|n| shr::testing::ShmGuard::for_name(n.clone()))
        .collect();
    let from = Queue::create(&names[0], 0, Mode::ReadWrite).unwrap();
    let to = Queue::create(&names[1], 0, Mode::ReadWrite).unwrap();
    let copy = Queue::create(&names[2], 3, Mode::ReadWrite).unwrap();
    for i in 0..10 {
        from.add(format!("item{i}").as_bytes()).unwrap();
    }
    let mut tee = Command::new(pinout_bin())
        .args([
            "tee", "--from", &names[0], "--to", &names[1], "--copy", &names[2],
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Not left behind if an assertion fails.
    struct KillAtEnd(u32);
    impl Drop for KillAtEnd {
        fn drop(&mut self) {
            if alive(self.0) {
                kill(self.0, "KILL");
            }
        }
    }
    let _at_end = KillAtEnd(tee.id());
    let mut lines = BufReader::new(tee.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "idle");
    assert_eq!(from.count(), 0);
    let mut buf = RecvBuf::new();
    for i in 0..10 {
        let item = to.remove(&mut buf).unwrap().unwrap();
        assert_eq!(item.bytes(), format!("item{i}").as_bytes());
    }
    assert_eq!(copy.count(), 3);

    // A later item: `idle` again after it, and the count of drops by then.
    std::thread::sleep(Duration::from_millis(1100));
    from.add(b"late").unwrap();
    let mut said = Vec::new();
    for line in lines.by_ref() {
        let line = line.unwrap();
        let idle = line == "idle";
        said.push(line);
        if idle {
            break;
        }
    }
    assert_eq!(said.last().unwrap(), "idle", "{said:?}");
    assert_eq!(
        said[said.len() - 2],
        format!("drops {}=8", names[2]),
        "{said:?}"
    );
    assert!(said.iter().rev().skip(1).all(|l| l.starts_with("drops ")));
    assert_eq!(to.remove(&mut buf).unwrap().unwrap().bytes(), b"late");

    kill(tee.id(), "TERM");
    let out = tee.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    drop(guards);

    // Without an output there is nothing to do: a usage error.
    let out = Command::new(pinout_bin())
        .args(["tee", "--from", "nowhere"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(64), "{out:?}");
    // A source that does not exist is a runtime failure.
    let out = Command::new(pinout_bin())
        .args(["tee", "--from", &names[0], "--to", &names[1]])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}
