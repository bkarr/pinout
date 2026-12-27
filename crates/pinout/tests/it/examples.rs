//! The example applications of `examples/`, end to end (TESTING §10.1):
//! each is run as shipped, driven with load and by an operator, shut
//! down, and its outputs are checked.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::Duration;

use serde_json::Value;
use shr::{Mode, Queue};

use crate::harness::{Run, alive, is_inst, msg, pinout_bin, testproc, unique_id, wait_until};
use crate::more::{json_of, text};
use crate::p2::{group_slots, status};

/// What the tests add to an example's config: the log as JSON records on
/// stderr, which is how the harness follows a run.
const LOGGING: &str = r#"
[app.logging]
format = "json"
level = "debug"
"#;

pub fn example_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples")
        .join(name)
        .canonicalize()
        .unwrap()
}

/// The example's config, as shipped, plus [`LOGGING`].
pub fn config_of(name: &str) -> String {
    let shipped = std::fs::read_to_string(example_dir(name).join("app.toml")).unwrap();
    format!("{shipped}{LOGGING}")
}

/// Starts an example under a unique application id, in a directory of
/// its own.
pub fn start(name: &str, config: &str, vars: &[String]) -> Run {
    let suffix = format!("_{}", unique_id(name));
    let id = format!("{name}{suffix}");
    let dir = tempfile::tempdir().unwrap();
    let mut args = vec![
        format!("run={suffix}"),
        format!("here={}", example_dir(name).display()),
        format!("base={}", dir.path().display()),
        format!("pinout_bin={}", pinout_bin().display()),
        format!("testproc_bin={}", testproc().display()),
    ];
    args.extend(vars.iter().cloned());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    Run::start_in(id, dir, config, &args)
}

fn map(run: &Run, object: &str, args: &[&str]) -> Output {
    Command::new(pinout_bin())
        .args(["map", &run.target(), object])
        .args(args)
        .output()
        .unwrap()
}

/// A map's entries, from `dump`: key to the rest of the line.
fn dump(run: &Run, object: &str, prefix: &str) -> BTreeMap<String, String> {
    let out = map(run, object, &["dump", prefix]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    text(&out.stdout)
        .lines()
        .map(|l| {
            let (k, v) = l.split_once('\t').unwrap();
            (k.to_owned(), v.to_owned())
        })
        .collect()
}

/// The entries of a snapshot file: key to value, as JSON.
fn snapshot_entries(path: &std::path::Path) -> BTreeMap<String, Value> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    doc["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["key"].as_str().unwrap().to_owned(), e["value"].clone()))
        .collect()
}

fn physical(doc: &Value, logical: &str) -> String {
    doc["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["logical"] == logical)
        .unwrap()["physical"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// verifies: BB-1, BB-2, BB-3, BB-3a, BB-5, BB-6, BB-7; spec: §11
///
/// IT-28, the board example: the map is seeded, the planner adds tasks,
/// the workers claim them by compare-and-swap so that each is done once,
/// the application finishes when the workers have, and writes a
/// snapshot; a run seeded from that snapshot starts where it ended.
#[test]
fn it_28_board_example_end_to_end() {
    let config = config_of("board");
    let mut run = start("board", &config, &[]);
    run.wait_running();
    run.wait_for("the planner", |r| {
        is_inst(r, "planner", 0) && msg(r) == "planner: tasks are on the board"
    });

    // The operator looks around: three workers waiting, nine open tasks.
    let doc = status(&run);
    assert_eq!(group_slots(&doc, "worker").len(), 3);
    let tasks = dump(&run, "board", "task/");
    assert_eq!(tasks.len(), 9, "{tasks:?}");
    assert!(tasks.values().all(|v| v == "open"));
    assert_eq!(
        text(&map(&run, "board", &["get", "problem"]).stdout),
        "sort the backlog\n"
    );
    let agents = dump(&run, "board", "agent/");
    assert_eq!(agents.len(), 3, "{agents:?}");
    // A snapshot on command, while it runs.
    run.ctl_ok(&["snapshot", "board"]);
    let early = snapshot_entries(&run.path("board.json"));
    assert_eq!(early.iter().filter(|(_, v)| *v == "open").count(), 9);
    // One more worker.
    let mark = run.mark();
    run.ctl_ok(&["scale", "worker", "4"]);
    run.wait_inst(mark, "worker", 3, "ready");
    assert!(run.exited().eq(&false), "nobody has worked yet");

    // The word: the workers go through the tasks and exit; with the last
    // one gone the application finishes by itself.
    assert_eq!(
        map(&run, "board", &["put", "go", "1"]).status.code(),
        Some(0)
    );
    assert_eq!(run.wait_exit(), Some(0));
    run.wait_msg("exit 0");

    // Every task was claimed exactly once.
    let claims = std::fs::read_to_string(run.path("claims.log")).unwrap();
    let mut by_task = BTreeMap::new();
    for line in claims.lines() {
        let (task, worker) = line.split_once(' ').unwrap();
        assert!(
            by_task.insert(task.to_owned(), worker.to_owned()).is_none(),
            "{task} was claimed twice:\n{claims}"
        );
    }
    let all: BTreeSet<String> = (1..=9).map(|n| format!("task/{n}")).collect();
    assert_eq!(by_task.keys().cloned().collect::<BTreeSet<_>>(), all);
    let workers: BTreeSet<&str> = by_task.values().map(String::as_str).collect();
    assert!(
        workers.iter().all(|w| ["w0", "w1", "w2", "w3"].contains(w)),
        "{workers:?}"
    );

    // The snapshot at shutdown is the finished board.
    let board = snapshot_entries(&run.path("board.json"));
    for (task, worker) in &by_task {
        let n = task.strip_prefix("task/").unwrap();
        assert_eq!(board[task], format!("done by {worker}"), "{task}");
        assert_eq!(
            board[&format!("result/{n}")],
            format!("{worker} solved {n}")
        );
    }
    assert_eq!(board["problem"], "sort the backlog");
    assert_eq!(board.keys().filter(|k| k.starts_with("agent/")).count(), 4);
    // The fan-out gave the auditor every event before it was stopped.
    let audit = std::fs::read_to_string(run.path("audit.log")).unwrap();
    for w in ["w0", "w1", "w2", "w3"] {
        assert!(
            audit.contains(w),
            "{w} missing from the audit log:\n{audit}"
        );
    }
    assert!(audit.contains("joined"), "{audit}");
    let records = run.records();
    assert!(
        records
            .iter()
            .all(|r| r["level"] != "error" && r["level"] != "critical"),
        "errors in the log: {:?}",
        records
            .iter()
            .filter(|r| r["level"] == "error" || r["level"] == "critical")
            .collect::<Vec<_>>()
    );

    // Resumed from the snapshot: nothing is open, so nothing is done
    // again, and the board ends as it began.
    let resume = run.path("board.json");
    let mut again = start(
        "board",
        &config,
        &[
            format!("resume={}", resume.display()),
            "workers=2".to_owned(),
        ],
    );
    assert_eq!(again.wait_exit(), Some(0), "{:#?}", again.records());
    assert!(!again.path("claims.log").exists(), "a task was done twice");
    let resumed = snapshot_entries(&again.path("board.json"));
    let work = |entries: &BTreeMap<String, Value>| -> BTreeMap<String, Value> {
        entries
            .iter()
            .filter(|(k, _)| !k.starts_with("agent/"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    assert_eq!(work(&resumed), work(&board));
}

/// The lines of the writer's output file.
fn quotes(run: &Run) -> Vec<String> {
    std::fs::read_to_string(run.path("quotes.out"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// How often each request is in the output, by its name (`q17`), and the
/// servers that answered.
fn tally(lines: &[String]) -> (BTreeMap<String, usize>, BTreeSet<String>) {
    let mut count = BTreeMap::new();
    let mut servers = BTreeSet::new();
    for line in lines {
        let (server, request) = line.split_once(':').unwrap();
        servers.insert(server.to_owned());
        *count.entry(request.to_owned()).or_insert(0) += 1;
    }
    (count, servers)
}

/// verifies: ST-1, ST-2, S-9, P-9, C-7, O-5, H-5, BB-8; spec: §6, §7.7, §9
///
/// The quotes example: requests flow from the reader through the
/// servers to the writer and none is lost; the operator looks at it,
/// scales it, restarts the servers one at a time and reloads a changed
/// config, and it keeps serving; it shuts down in order.
#[test]
fn quotes_example_end_to_end() {
    let config = config_of("quotes");
    let mut run = start("quotes", &config, &["requests=200".to_owned()]);
    run.wait_running();
    // Consumers first: the writer was ready before a server was started.
    let (writer_ready, _) = run.wait_inst(0, "writer", 0, "ready");
    let (server_started, _) = run.wait_inst(0, "server", 0, "started");
    let (reader_started, _) = run.wait_inst(0, "reader", 0, "started");
    assert!(writer_ready < server_started && server_started < reader_started);

    wait_until("200 answers", || quotes(&run).len() == 200);
    let (count, servers) = tally(&quotes(&run));
    assert_eq!(count.len(), 200);
    assert!(count.values().all(|n| *n == 1), "an answer twice");
    assert!((0..200).all(|i| count.contains_key(&format!("q{i}"))));
    assert!(servers.is_subset(&["s0".to_owned(), "s1".to_owned()].into()));

    // The operator's view.
    let doc = status(&run);
    assert_eq!(doc["app"]["state"], "running");
    let stages: Vec<&str> = doc["stages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(stages, ["store", "serve", "feed"]);
    assert_eq!(group_slots(&doc, "server").len(), 2);
    let registry = dump(&run, "registry", "server/");
    assert_eq!(registry.len(), 2, "{registry:?}");
    assert!(registry["server/0"].ends_with(":29100"), "{registry:?}");
    assert!(registry["server/1"].ends_with(":29101"), "{registry:?}");
    let described = json_of(&run.ctl_ok(&["describe"]));
    let graph = described["graph"].as_array().unwrap();
    for (object, from, to) in [
        ("requests_q", "reader", "server"),
        ("replies_q", "server", "writer"),
    ] {
        assert!(
            graph
                .iter()
                .any(|e| e["object"] == object && e["from"] == from && e["to"] == to),
            "no edge {from} -> {object} -> {to} in {graph:?}"
        );
    }
    // The job writes down who is serving.
    wait_until("the census", || {
        std::fs::read_to_string(run.path("census.txt")).is_ok_and(|t| t.contains("server/1"))
    });

    // Scale up: a third server, with the next port.
    let mark = run.mark();
    run.ctl_ok(&["scale", "server", "3"]);
    run.wait_inst(mark, "server", 2, "ready");
    wait_until("the third server in the registry", || {
        dump(&run, "registry", "server/")
            .get("server/2")
            .is_some_and(|v| v.ends_with(":29102"))
    });

    // A rolling restart: one at a time, the others keep serving.
    let before: Vec<u32> = (0..3).map(|i| run.pid_of(0, "server", i)).collect();
    let mark = run.mark();
    run.ctl_ok(&["restart", "server"]);
    for i in 0..3 {
        run.wait_inst(mark, "server", i, "ready");
    }
    assert!(before.iter().all(|p| !alive(*p)));
    wait_until("three servers in the registry again", || {
        dump(&run, "registry", "server/").len() == 3
    });
    let requests = Queue::open(&physical(&status(&run), "requests_q"), Mode::Write).unwrap();
    for i in 0..50 {
        requests.add(format!("x{i}").as_bytes()).unwrap();
    }
    wait_until("the answers to the new requests", || {
        quotes(&run).len() == 250
    });

    // A reload: the reader's definition changed, so it is started again
    // and asks everything once more; the servers are not touched.
    let servers_now: Vec<u32> = (0..3).map(|i| run.pid_of(mark, "server", i)).collect();
    let changed = config.replace(
        r#"args        = "--produce ${requests_q} ${requests} q --hang""#,
        r#"args        = "--produce ${requests_q} ${requests} r --hang""#,
    );
    assert_ne!(changed, config);
    crate::more::rewrite(&run, &changed);
    let out = run.ctl_ok(&["reload"]);
    assert!(out.contains("1 changed"), "{out}");
    wait_until("the answers after the reload", || quotes(&run).len() == 450);
    assert!(servers_now.iter().all(|p| alive(*p)));
    let (count, servers) = tally(&quotes(&run));
    assert_eq!(count.len(), 450);
    assert!(count.values().all(|n| *n == 1));
    assert!((0..200).all(|i| count.contains_key(&format!("r{i}"))));
    assert!((0..50).all(|i| count.contains_key(&format!("x{i}"))));
    // Whoever answered is one of the three servers. Which of them took
    // how many requests is up to the scheduler: on a loaded host one
    // server may take them all, so nothing is asserted about the spread.
    let known: BTreeSet<String> = (0..3).map(|i| format!("s{i}")).collect();
    assert!(
        !servers.is_empty() && servers.is_subset(&known),
        "{servers:?}"
    );
    let doc = status(&run);
    for q in ["requests_q", "replies_q"] {
        let object = doc["objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["logical"] == q)
            .unwrap();
        assert_eq!(object["count"], 0, "{q} is drained");
    }

    // Shutdown: the reverse of the start order.
    let mark = run.mark();
    drop(requests);
    run.shutdown(0);
    let records = run.records();
    let stopped = |stage: &str| {
        records
            .iter()
            .enumerate()
            .skip(mark)
            .find(|(_, r)| msg(r) == "stage-stopped" && r["fields"]["stage"] == stage)
            .map(|(i, _)| i)
            .unwrap_or_else(|| panic!("stage {stage} was not stopped"))
    };
    assert!(stopped("feed") < stopped("serve") && stopped("serve") < stopped("store"));
    // The servers took themselves off the registry before the snapshot.
    let registry = snapshot_entries(&run.path("registry.json"));
    assert!(registry.is_empty(), "{registry:?}");
    assert_eq!(quotes(&run).len(), 450);
    std::thread::sleep(Duration::from_millis(10));
}

/// verifies: NS-2c, NS-7a; spec: §4
///
/// The web quote example, as shipped. It is not run here, because its
/// programs need pyshr (`examples/webquote/test_webquote.py` runs them),
/// but its config is checked, and that the number of processes follows
/// the number of CPUs.
#[test]
fn webquote_example_follows_the_number_of_cpus() {
    let dir = example_dir("webquote");
    for (cores, validators, pricers) in [
        (1, 1, 1),
        (2, 1, 1),
        (4, 1, 2),
        (8, 1, 6),
        (16, 2, 13),
        (64, 8, 55),
    ] {
        let out = Command::new(pinout_bin())
            .args(["check", "--strict", "--show"])
            .arg(dir.join("app.toml"))
            .arg(format!("here={}", dir.display()))
            .arg(format!("cores={cores}"))
            .arg("python=/bin/sh")
            .env("WEBQUOTE_KEY", "not-for-anybody-to-see")
            .output()
            .unwrap();
        let shown = text(&out.stdout);
        assert_eq!(out.status.code(), Some(0), "{shown}{}", text(&out.stderr));
        for (group, n) in [("web", 1), ("validator", validators), ("pricer", pricers)] {
            let has = |i: usize| shown.contains(&format!("{group}#{i}"));
            assert!(has(n - 1) && !has(n), "{cores} CPUs, {group}: {shown}");
        }
        assert!(!shown.contains("not-for-anybody-to-see"), "{shown}");
    }
}
