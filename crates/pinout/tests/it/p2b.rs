//! The P2 scenarios of the catalogue (TESTING §8.3) around objects and
//! the host: fan-out, maps, status channels, notifications, systemd,
//! logging outputs and `/dev/shm`.

use std::io::Write as _;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use pinout_core::docschema::Document;
use serde_json::Value;
use shr::{Mode, Queue, RecvBuf};

use crate::harness::{
    Run, alive, assert_document_valid, fill, free_port, header, http_get, is_inst, kill, msg,
    pinout_bin, unique_id, wait_file, wait_until,
};
use crate::more::{json_of, text};
use crate::p2::status;

/// A group of one instance that hangs until it is stopped.
const KEEP: &str = r#"
[[stage]]
name = "main"
groups = ["keep"]

[process.keep]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
"#;

/// The physical name of an object, from the status document.
fn physical(doc: &Value, logical: &str) -> String {
    doc["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["logical"] == logical)
        .unwrap_or_else(|| panic!("no object `{logical}` in {doc}"))["physical"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Takes up to `n` items from a queue, waiting up to `wait` for each.
fn take(queue: &Queue, n: usize, wait: Duration) -> Vec<String> {
    let mut buf = RecvBuf::new();
    let mut items = Vec::new();
    while items.len() < n {
        match queue.remove_timeout(&mut buf, wait).unwrap() {
            Some(item) => items.push(String::from_utf8_lossy(item.bytes()).into_owned()),
            None => break,
        }
    }
    items
}

fn put_all(queue: &Queue, range: std::ops::Range<usize>) {
    for i in range {
        assert!(
            queue
                .add_timeout(format!("m{i}").as_bytes(), Duration::from_secs(20))
                .unwrap(),
            "the source stayed full"
        );
    }
}

fn numbers(items: &[String]) -> Vec<usize> {
    items.iter().map(|i| i[1..].parse().unwrap()).collect()
}

/// `pinout map <target> <object> …` from outside the application.
fn map(run: &Run, object: &str, args: &[&str]) -> Output {
    Command::new(pinout_bin())
        .args(["map", &run.target(), object])
        .args(args)
        .env_remove("PINOUT_INSTANCE")
        .env_remove("PINOUT_GROUP")
        .output()
        .unwrap()
}

/// The same, as an instance of `group` of the application would run it.
fn map_as(run: &Run, group: &str, object: &str, args: &[&str]) -> Output {
    Command::new(pinout_bin())
        .args(["map", &run.target(), object])
        .args(args)
        .env("PINOUT_INSTANCE", format!("{}_{}", run.id, run.pid))
        .env("PINOUT_GROUP", group)
        .output()
        .unwrap()
}

fn code(out: &Output) -> i32 {
    out.status.code().unwrap()
}

/// The token a map command printed on standard error (`token N`).
fn token(out: &Output) -> String {
    text(&out.stderr)
        .lines()
        .find_map(|l| l.strip_prefix("token "))
        .unwrap_or_else(|| panic!("no token in {:?}", text(&out.stderr)))
        .to_owned()
}

/// verifies: BB-7; spec: §11.5
///
/// IT-27: a fan-out copies every item of its source to each output, in
/// order. A blocking output holds the fan-out back when it is full and
/// loses nothing; a lossy output that is full loses items, which are
/// counted and logged. A fan-out that dies is started again.
#[test]
fn it_27_fanout_blocking_and_lossy_outputs() {
    let body = format!(
        r#"
[objects.src]
max_depth = 512

[objects.strict]
max_depth = 64

[objects.lossy]
max_depth = 4

[fanout.spread]
from = "src"
to = ["strict", "lossy"]
blocking = ["strict"]
{KEEP}"#
    );
    let mut run = Run::start("it27", &body);
    run.wait_running();
    let doc = status(&run);
    let src = Queue::open(&physical(&doc, "src"), Mode::Write).unwrap();
    let strict = Queue::open(&physical(&doc, "strict"), Mode::Read).unwrap();
    let lossy = Queue::open(&physical(&doc, "lossy"), Mode::Read).unwrap();
    let (_, started) = run.wait_for("the fan-out to start", |r| {
        msg(r).starts_with("fan-out `spread` started")
    });

    // 200 items and nobody reading: the blocking output fills up and the
    // fan-out waits; the rest stays in the source.
    put_all(&src, 0..200);
    wait_until("the blocking output to fill", || strict.count() == 64);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(strict.count(), 64);
    assert!(
        src.count() >= 130,
        "the fan-out went on past a full blocking output: {} left",
        src.count()
    );
    assert!(lossy.count() <= 4);

    // Reading the blocking output lets it go on: every item, in order.
    let got = take(&strict, 200, Duration::from_secs(20));
    assert_eq!(numbers(&got), (0..200).collect::<Vec<_>>());
    // The lossy output has the first items it had room for, in order,
    // and the others are counted.
    let (_, record) = run.wait_for("the drop warning", |r| {
        msg(r).starts_with("fan-out `spread`: output `lossy` is full")
    });
    assert_eq!(record["level"], "warning");
    let kept = numbers(&take(&lossy, 4, Duration::from_millis(500)));
    assert_eq!(kept, [0, 1, 2, 3]);
    wait_until("every drop to be counted", || {
        run.records()
            .iter()
            .rev()
            .any(|r| msg(r).starts_with("fan-out `spread`: output `lossy` is full: 196 item(s)"))
    });

    // With room in both, both get everything, in the same order.
    put_all(&src, 200..203);
    assert_eq!(
        numbers(&take(&strict, 3, Duration::from_secs(20))),
        [200, 201, 202]
    );
    assert_eq!(
        numbers(&take(&lossy, 3, Duration::from_secs(20))),
        [200, 201, 202]
    );

    // The fan-out is supervised: killed, it comes back and goes on.
    let pid: u32 = msg(&started)
        .split("(pid ")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .unwrap()
        .parse()
        .unwrap();
    let mark = run.mark();
    kill(pid, "KILL");
    run.wait_after(mark, "the restart warning", |r| {
        msg(r).starts_with("fan-out `spread` ended unexpectedly")
    });
    put_all(&src, 300..305);
    run.wait_after(mark, "the fan-out to start again", |r| {
        msg(r).starts_with("fan-out `spread` started")
    });
    assert_eq!(
        numbers(&take(&strict, 5, Duration::from_secs(20))),
        [300, 301, 302, 303, 304]
    );
    assert!(!alive(pid));
    drop((src, strict, lossy));
    run.shutdown(0);
}

/// verifies: BB-3, BB-3a, BB-10; spec: §11.3
///
/// IT-29: inside an instance of the application `pinout map` applies the
/// group's map access; outside it, and with `--no-guard`, it does not.
#[test]
fn it_29_map_access_guard_inside_and_outside() {
    let pinout = pinout_bin().display().to_string();
    let body = format!(
        r#"
[objects.board]
kind = "map"
seed = {{ greeting = "hello" }}

[objects.side]
kind = "map"

[[stage]]
name = "main"
groups = ["writer", "reader", "stranger"]

[process.writer]
instances = 1
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--hang"
settle = "20ms"
reads = ["board"]
writes = ["board"]

[process.reader]
instances = 1
working_dir = "{{dir}}"
exec = "/bin/sh"
args = '''-c "{pinout} map {{id}} board get greeting; echo get=$?; {pinout} map {{id}} board put k v; echo put=$?; {pinout} map {{id}} board put k v --no-guard; echo unguarded=$?; exec sleep 600"'''
settle = "20ms"
reads = ["board"]

[process.stranger]
instances = 1
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--hang"
settle = "20ms"
"#
    );
    let mut run = Run::start("it29", &body);
    run.wait_running();

    // A real instance: its group reads the board and does not write it.
    for line in ["hello", "get=0", "put=5", "unguarded=0"] {
        run.wait_for(line, |r| is_inst(r, "reader", 0) && msg(r) == line);
    }
    let (_, denied) = run.wait_for("the refusal", |r| {
        is_inst(r, "reader", 0) && msg(r).contains("access denied")
    });
    assert!(
        msg(&denied).contains("access denied: group reader has r on board"),
        "{denied}"
    );

    // The same from the test, as each group.
    assert_eq!(
        code(&map_as(&run, "writer", "board", &["put", "a", "1"])),
        0
    );
    assert_eq!(code(&map_as(&run, "writer", "board", &["get", "a"])), 0);
    assert_eq!(code(&map_as(&run, "reader", "board", &["get", "a"])), 0);
    assert_eq!(code(&map_as(&run, "reader", "board", &["dump"])), 0);
    for op in [
        &["put", "a", "2"][..],
        &["add", "b", "2"],
        &["update", "a", "1", "2"],
        &["delete", "a"],
    ] {
        let out = map_as(&run, "reader", "board", op);
        assert_eq!(code(&out), 5, "{op:?}: {}", text(&out.stderr));
        assert!(text(&out.stderr).contains("access denied"), "{op:?}");
    }
    // No access at all: neither read nor write, on either map.
    for (object, op) in [
        ("board", &["get", "a"][..]),
        ("board", &["put", "a", "2"]),
        ("side", &["get", "a"]),
        ("side", &["put", "a", "2"]),
    ] {
        for group in ["stranger", "writer"] {
            if group == "writer" && object == "board" {
                continue;
            }
            let out = map_as(&run, group, object, op);
            assert_eq!(code(&out), 5, "{group} {object} {op:?}");
            assert!(
                text(&out.stderr).contains(&format!(
                    "access denied: group {group} has no access on {object}"
                )),
                "{}",
                text(&out.stderr)
            );
        }
    }
    // Nothing a refused command asked for happened.
    let got = map(&run, "board", &["get", "a"]);
    assert_eq!(text(&got.stdout), "1\n");
    assert_eq!(code(&map(&run, "board", &["get", "b"])), 5);

    // `--no-guard`, and callers outside the application: no guard.
    let out = map_as(&run, "stranger", "side", &["put", "a", "2", "--no-guard"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(code(&map(&run, "side", &["put", "b", "3"])), 0);
    // An instance of another application is outside too.
    let other = Command::new(pinout_bin())
        .args(["map", &run.target(), "side", "put", "c", "4"])
        .env("PINOUT_INSTANCE", "some_other_app_1")
        .env("PINOUT_GROUP", "stranger")
        .output()
        .unwrap();
    assert_eq!(code(&other), 0, "{}", text(&other.stderr));
    run.shutdown(0);
}

/// A `pinout mcp` session: one request per line in, one line out.
struct Mcp {
    child: std::process::Child,
    out: std::io::BufReader<std::process::ChildStdout>,
    next: u64,
    /// The instructions given at `initialize`.
    told: String,
}

impl Mcp {
    fn start(run: &Run, as_group: Option<&str>) -> Self {
        let mut cmd = Command::new(pinout_bin());
        cmd.args(["mcp", &run.target()])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .env_remove("PINOUT_INSTANCE")
            .env_remove("PINOUT_GROUP");
        if let Some(g) = as_group {
            cmd.env("PINOUT_INSTANCE", format!("{}_{}", run.id, run.pid))
                .env("PINOUT_GROUP", g);
        }
        let mut child = cmd.spawn().unwrap();
        let out = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut m = Self {
            child,
            out,
            next: 0,
            told: String::new(),
        };
        let r = m.request(
            "initialize",
            serde_json::json!({"protocolVersion": "2025-06-18", "capabilities": {},
                               "clientInfo": {"name": "it", "version": "0"}}),
        );
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18", "{r}");
        r["result"]["instructions"]
            .as_str()
            .unwrap()
            .clone_into(&mut m.told);
        m.send(&serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        m
    }

    fn send(&mut self, msg: &serde_json::Value) {
        use std::io::Write as _;
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        use std::io::BufRead as _;
        self.next += 1;
        let id = self.next;
        self.send(
            &serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        );
        let mut line = String::new();
        self.out.read_line(&mut line).unwrap();
        let r: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(r["id"], id, "{r}");
        r
    }

    /// The tools offered, by name, with the maps each takes.
    fn tools(&mut self) -> Vec<(String, serde_json::Value)> {
        let r = self.request("tools/list", serde_json::json!({}));
        r["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("{r}"))
            .iter()
            .map(|t| {
                (
                    t["name"].as_str().unwrap().to_owned(),
                    t["inputSchema"]["properties"]["map"]["enum"].clone(),
                )
            })
            .collect()
    }

    /// A tool call: (isError, structuredContent).
    fn call(&mut self, tool: &str, args: serde_json::Value) -> (bool, serde_json::Value) {
        let r = self.request(
            "tools/call",
            serde_json::json!({"name": tool, "arguments": args}),
        );
        let result = &r["result"];
        let text: serde_json::Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, result["structuredContent"], "{r}");
        (result["isError"].as_bool().unwrap(), text)
    }

    fn end(mut self) -> Option<i32> {
        drop(self.child.stdin.take());
        self.child.wait().unwrap().code()
    }
}

/// verifies: I-8; spec: §8.3, §11.7
///
/// A session that is told to end does so at once between calls, and
/// removes its reply queue first when it is in the middle of one.
#[test]
fn an_mcp_session_that_is_ended_leaves_no_reply_queue() {
    use std::os::unix::process::ExitStatusExt as _;
    let mut run = Run::start_with("mcpend", &format!("{}{KEEP}", header("")), &[]);
    run.wait_running();
    for in_a_call in [false, true] {
        let mut m = Mcp::start(&run, None);
        // One call, so that the signals have been held back before.
        assert!(!m.call("status", serde_json::json!({})).0);
        let mut queue = None;
        if in_a_call {
            run.signal("STOP");
            m.send(
                &serde_json::json!({"jsonrpc": "2.0", "id": 99, "method": "tools/call",
                "params": {"name": "status", "arguments": {}}}),
            );
            queue = Some(crate::more::reply_queue(&run, m.child.id()));
        }
        crate::harness::kill(m.child.id(), "TERM");
        assert_eq!(m.child.wait().unwrap().signal(), Some(15), "{in_a_call}");
        if let Some(q) = queue {
            assert!(crate::harness::shm_names(&q).is_empty(), "left {q}");
        }
    }
    run.signal("CONT");
    run.shutdown(0);
}

/// verifies: BB-9, I-8, BB-3a; spec: §11.7
///
/// `pinout mcp` serves the map tools over stdio. Outside the
/// application every map is offered and every write works, with the
/// tokens of compare-and-swap; inside an instance, a group is offered
/// only what its map access allows, and the rest is refused.
#[test]
fn mcp_map_tools_inside_and_outside_the_application() {
    let body = r#"
[objects.board]
kind = "map"
seed = { greeting = "hello", "task/1" = "open", "task/2" = "done" }

[objects.side]
kind = "map"

[[stage]]
name = "main"
groups = ["reader"]

[process.reader]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
reads = ["board"]
"#;
    let mut run = Run::start("mcp1", body);
    run.wait_running();
    use serde_json::json;

    // Outside: everything.
    let mut m = Mcp::start(&run, None);
    assert!(m.told.contains("map_update"), "{}", m.told);
    let tools = m.tools();
    let names: Vec<&str> = tools.iter().map(|(n, _)| n.as_str()).take(6).collect();
    assert_eq!(
        names,
        [
            "map_get",
            "map_scan",
            "map_add",
            "map_put",
            "map_update",
            "map_delete"
        ]
    );
    assert!(
        tools
            .iter()
            .take(6)
            .all(|(_, maps)| *maps == json!(["board", "side"]))
    );

    let (err, got) = m.call("map_get", json!({"map": "board", "key": "greeting"}));
    assert!(!err, "{got}");
    assert_eq!(got["value"], "hello");
    let token = got["token"].as_i64().unwrap();
    let (err, put) = m.call(
        "map_update",
        json!({"map": "board", "key": "greeting", "token": token, "value": "hi"}),
    );
    assert!(!err, "{put}");
    let (err, stale) = m.call(
        "map_update",
        json!({"map": "board", "key": "greeting", "token": token, "value": "again"}),
    );
    assert!(
        err && stale["error"].as_str().unwrap().contains("token mismatch"),
        "{stale}"
    );
    assert_eq!(stale["token"], put["token"]);
    let (err, exists) = m.call(
        "map_add",
        json!({"map": "board", "key": "greeting", "value": "x"}),
    );
    assert!(err && exists["token"] == put["token"], "{exists}");
    let (err, _) = m.call(
        "map_put",
        json!({"map": "side", "key": "v", "value": ["a", "b"]}),
    );
    assert!(!err);
    assert_eq!(
        m.call("map_get", json!({"map": "side", "key": "v"})).1["value"],
        json!(["a", "b"])
    );
    let (err, scan) = m.call("map_scan", json!({"map": "board", "prefix": "task/"}));
    assert!(!err);
    assert_eq!(
        scan,
        json!({"entries": [{"key": "task/1", "value": "open"}, {"key": "task/2", "value": "done"}],
               "truncated": false})
    );
    let (_, one) = m.call("map_scan", json!({"map": "board", "limit": 1}));
    assert_eq!(one["truncated"], true);
    assert_eq!(one["entries"].as_array().unwrap().len(), 1);
    let (err, _) = m.call("map_delete", json!({"map": "side", "key": "v"}));
    assert!(!err);
    let (err, gone) = m.call("map_get", json!({"map": "side", "key": "v"}));
    assert!(err && gone["error"] == "key not found: v", "{gone}");
    let (err, none) = m.call("map_get", json!({"map": "nope", "key": "k"}));
    assert!(err && none["error"] == "there is no map `nope`", "{none}");
    // What pinout map sees is what the tools wrote.
    assert_eq!(
        text(&map(&run, "board", &["get", "greeting"]).stdout),
        "hi\n"
    );
    assert_eq!(m.end(), Some(0));

    // Inside, as the reader: reads of the board only.
    let mut m = Mcp::start(&run, Some("reader"));
    assert!(
        m.told
            .contains("This session may only read maps, and only `board`.")
            && !m.told.contains("map_update"),
        "{}",
        m.told
    );
    let tools = m.tools();
    assert_eq!(
        tools,
        [
            ("map_get".to_owned(), json!(["board"])),
            ("map_scan".to_owned(), json!(["board"]))
        ]
    );
    assert!(
        !m.call("map_get", json!({"map": "board", "key": "greeting"}))
            .0
    );
    let (err, denied) = m.call("map_put", json!({"map": "board", "key": "k", "value": "v"}));
    assert!(err, "{denied}");
    assert_eq!(
        denied["error"],
        "access denied: group reader has r on board"
    );
    let (err, denied) = m.call("map_get", json!({"map": "side", "key": "k"}));
    assert!(err && denied["error"] == "access denied: group reader has no access on side");
    assert_eq!(m.end(), Some(0));

    // A target that is not running: exit 4 before serving.
    let out = Command::new(pinout_bin())
        .args(["mcp", "no_such_app"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4), "{}", text(&out.stderr));
    run.shutdown(0);
}

/// verifies: P-6d, ST-2; spec: §7.3
///
/// The built-in ready checks with the real binary: a TCP port, a file in
/// the working directory, and an output line, both one written while the
/// check waits and one written at once, before the check could start. A
/// settle time of a minute shows that the checks, not the settle time,
/// made the instances ready.
#[test]
fn built_in_ready_checks_make_instances_ready() {
    let port = crate::harness::free_port();
    let body = format!(
        r#"
[[stage]]
name = "main"
groups = ["web", "sock", "talker", "early"]

[process.web]
instances = 1
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--ready-after 300ms --ready-port {port} --hang"
settle = "60s"
[process.web.ready]
tcp = "{port}"
interval = "50ms"
timeout = "1s"

[process.sock]
instances = 2
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--ready-after 300ms --ready-file up.${{pinout.instance}} --hang"
settle = "60s"
[process.sock.ready]
file = "up.${{pinout.instance}}"
interval = "50ms"

[process.talker]
instances = 1
working_dir = "{{dir}}"
exec = "/bin/sh"
args = '''-c "echo starting; sleep 0.3; echo listening on 7000; exec sleep 600"'''
settle = "60s"
[process.talker.ready]
line = '^listening on \d+$'
timeout = "10s"

[process.early]
instances = 1
working_dir = "{{dir}}"
exec = "/bin/sh"
args = '''-c "echo up and running >&2; exec sleep 600"'''
settle = "60s"
[process.early.ready]
line = "up and running"
timeout = "10s"
"#
    );
    let mut run = Run::start("readyb", &body);
    let started = std::time::Instant::now();
    run.wait_running();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the checks, not the settle time, made them ready"
    );
    for (group, index) in [
        ("web", 0),
        ("sock", 0),
        ("sock", 1),
        ("talker", 0),
        ("early", 0),
    ] {
        run.wait_inst(0, group, index, "ready");
    }
    // The port and the file were not there at first.
    for group in ["web", "sock"] {
        assert!(
            run.find(|r| r["group"] == group && msg(r).starts_with("ready check not passed"))
                .is_some(),
            "{group}"
        );
    }
    for (group, line) in [("talker", "listening on 7000"), ("early", "up and running")] {
        assert!(
            run.find(|r| r["group"] == group
                && msg(r) == "ready check passed"
                && r["fields"]["line"] == line)
                .is_some(),
            "{group}"
        );
    }
    run.shutdown(0);
}

/// verifies: I-8, I-6, I-7, I-4, O-5, I-1; spec: §11.7
///
/// The application tools of `pinout mcp`: status, describe, object
/// metrics, a bounded output tail that removes its tap, and control.
/// Outside the application they are all offered; inside an instance a
/// group gets those its `control.allow` admits, its commands go through
/// its own queue, and with `approve` a command waits and says so.
#[test]
fn mcp_application_tools_follow_the_groups_control_access() {
    let body = r#"
[objects.jobs]
kind = "queue"

[objects.board]
kind = "map"

[[stage]]
name = "main"
groups = ["ticker"]

[process.ticker]
instances = 1
working_dir = "{dir}"
exec = "/bin/sh"
args = '''-c "n=0; while :; do n=$((n+1)); echo tick $n; sleep 0.1; done"'''
settle = "20ms"

[process.agent]
tool = true
working_dir = "{dir}"
exec = "/bin/true"
reads = ["board"]
control = { allow = ["status", "restart"] }

[process.careful]
tool = true
working_dir = "{dir}"
exec = "/bin/true"
control = { allow = ["restart", "tap-output", "untap-output"], approve = true }
"#;
    let mut run = Run::start("mcp2", body);
    run.wait_running();
    use serde_json::json;
    let names = |tools: &[(String, serde_json::Value)]| -> Vec<String> {
        tools.iter().map(|(n, _)| n.clone()).collect()
    };

    // Outside: every tool.
    let mut m = Mcp::start(&run, None);
    let all = names(&m.tools());
    for t in [
        "status",
        "describe",
        "object_metrics",
        "output_tail",
        "control",
    ] {
        assert!(all.iter().any(|n| n == t), "{t} in {all:?}");
    }
    assert!(m.told.contains("output_tail"), "{}", m.told);
    let (err, status) = m.call("status", json!({}));
    assert!(!err, "{status}");
    assert_eq!(status["app"]["state"], "running");
    let (err, described) = m.call("describe", json!({"history": true}));
    assert!(!err && described["graph"].is_array(), "{described}");
    let (err, metrics) = m.call("object_metrics", json!({"object": "jobs"}));
    assert!(!err, "{metrics}");
    assert_eq!(metrics["objects"].as_array().unwrap().len(), 1);
    assert_eq!(metrics["objects"][0]["logical"], "jobs");
    let (err, none) = m.call("object_metrics", json!({"object": "nope"}));
    assert!(
        err && none["error"] == "there is no object `nope`",
        "{none}"
    );

    let (err, tail) = m.call("output_tail", json!({"selector": "ticker", "seconds": 1}));
    assert!(!err, "{tail}");
    let lines = tail["lines"].as_array().unwrap();
    assert!(lines.len() >= 3, "{tail}");
    for l in lines {
        assert_eq!(l["group"], "ticker", "{l}");
        assert_eq!(l["stream"], "out", "{l}");
        assert!(l["line"].as_str().unwrap().starts_with("tick "), "{l}");
    }
    let (_, few) = m.call(
        "output_tail",
        json!({"selector": "ticker", "seconds": 5, "max_lines": 2}),
    );
    assert_eq!(few["lines"].as_array().unwrap().len(), 2, "{few}");
    assert_eq!(few["truncated"], true);
    // Both taps are gone again.
    assert!(m.call("status", json!({})).1.get("taps").is_none());

    let first = run.pid_of(0, "ticker", 0);
    let mark = run.mark();
    // The selector form the tool's description gives.
    let (err, done) = m.call("control", json!({"command": "restart ticker #0"}));
    assert!(!err && done["ok"] == true, "{done}");
    let (_, audit) = run.wait_after(mark, "the audit line", |r| {
        r["fields"]["audit"] == "true" && msg(r).contains("restart ticker")
    });
    assert!(msg(&audit).contains("mcp:"), "{audit}");
    assert_ne!(run.pid_of(mark, "ticker", 0), first);
    let (err, bad) = m.call("control", json!({"command": "frobnicate"}));
    assert!(
        err && bad["error"]
            .as_str()
            .unwrap()
            .starts_with("not a control command"),
        "{bad}"
    );
    assert_eq!(m.end(), Some(0));

    // Inside, as `agent`: what its allow-list admits, through its queue.
    let mut m = Mcp::start(&run, Some("agent"));
    assert_eq!(
        names(&m.tools()),
        ["map_get", "map_scan", "status", "object_metrics", "control"]
    );
    assert!(!m.call("status", json!({})).0);
    let (err, refused) = m.call("control", json!({"command": "stop ticker"}));
    assert!(err, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("may not send `stop`"),
        "{refused}"
    );
    let (err, refused) = m.call("describe", json!({}));
    assert!(
        err && refused["error"]
            .as_str()
            .unwrap()
            .contains("does not allow `describe`"),
        "{refused}"
    );
    let (err, done) = m.call("control", json!({"command": "restart ticker"}));
    assert!(!err, "{done}");
    assert_eq!(m.end(), Some(0));

    // Inside, as `careful`: its command waits for an operator; its output
    // tail does not, as taps are never held.
    let mut m = Mcp::start(&run, Some("careful"));
    assert_eq!(names(&m.tools()), ["output_tail", "control"]);
    let (err, tail) = m.call("output_tail", json!({"selector": "ticker", "seconds": 1}));
    assert!(
        !err && !tail["lines"].as_array().unwrap().is_empty(),
        "{tail}"
    );
    assert!(
        m.told.contains("wait for an operator's approval"),
        "{}",
        m.told
    );
    let (err, waiting) = m.call(
        "control",
        json!({"command": "restart ticker", "timeout_s": 2}),
    );
    assert!(err, "{waiting}");
    assert!(
        waiting["error"]
            .as_str()
            .unwrap()
            .contains("waiting for an operator's approval"),
        "{waiting}"
    );
    assert_eq!(m.end(), Some(0));
    let doc = crate::p2::status(&run);
    assert_eq!(doc["held"][0]["group"], "careful", "{doc}");
    run.ctl_ok(&["deny", &doc["held"][0]["id"].to_string()]);

    // A group without a control queue gets none of these tools.
    let mut m = Mcp::start(&run, Some("ticker"));
    assert!(m.tools().is_empty());
    assert_eq!(m.end(), Some(0));
    run.shutdown(0);
}

/// verifies: BB-3, CLI-1g, CLI-3; spec: §11.3, §14.1
///
/// `pinout map`: every operation, the tokens of the compare-and-swap,
/// and the exit codes.
#[test]
fn map_cli_operations_tokens_and_exit_codes() {
    let body = format!(
        r#"
[objects.board]
kind = "map"

[objects.work_q]
max_depth = 8
{KEEP}"#
    );
    let mut run = Run::start("mapcli", &body);
    run.wait_running();
    let board = |args: &[&str]| map(&run, "board", args);

    // add: only a new key.
    let added = board(&["add", "task/1", "open"]);
    assert_eq!(code(&added), 0, "{}", text(&added.stderr));
    let t1 = token(&added);
    let again = board(&["add", "task/1", "other"]);
    assert_eq!(code(&again), 5);
    assert_eq!(token(&again), t1, "the current token is printed");
    // get: the value on stdout, the token on stderr.
    let got = board(&["get", "task/1"]);
    assert_eq!((code(&got), text(&got.stdout).as_str()), (0, "open\n"));
    assert_eq!(token(&got), t1);
    assert_eq!(code(&board(&["get", "task/none"])), 5);

    // update: only with the current token.
    let claimed = board(&["update", "task/1", &t1, "claimed by a"]);
    assert_eq!(code(&claimed), 0, "{}", text(&claimed.stderr));
    let t2 = token(&claimed);
    assert_ne!(t1, t2);
    let late = board(&["update", "task/1", &t1, "claimed by b"]);
    assert_eq!(code(&late), 5);
    assert_eq!(token(&late), t2, "the loser learns the current token");
    assert_eq!(text(&board(&["get", "task/1"]).stdout), "claimed by a\n");
    assert_eq!(code(&board(&["update", "task/none", &t1, "x"])), 5);

    // put: whatever was there; several words make a vector.
    assert_eq!(code(&board(&["put", "roster", "planner", "critic"])), 0);
    assert_eq!(text(&board(&["get", "roster"]).stdout), "planner\ncritic\n");
    let doc = json_of(&text(&board(&["get", "roster", "--json"]).stdout));
    assert_eq!(doc["key"], "roster");
    assert_eq!(doc["value"], serde_json::json!(["planner", "critic"]));
    assert!(doc["token"].as_u64().is_some_and(|t| t > 0));
    // The value from standard input and from a file.
    let mut child = Command::new(pinout_bin())
        .args(["map", &run.target(), "board", "put", "note", "--stdin"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"two\nlines")
        .unwrap();
    assert_eq!(child.wait_with_output().unwrap().status.code(), Some(0));
    assert_eq!(text(&board(&["get", "note"]).stdout), "two\nlines\n");
    std::fs::write(run.path("value.txt"), "from a file").unwrap();
    let file = run.path("value.txt").display().to_string();
    assert_eq!(code(&board(&["put", "filed", "--file", &file])), 0);
    assert_eq!(text(&board(&["get", "filed"]).stdout), "from a file\n");
    let json_put = board(&["put", "j", "v", "--json"]);
    let doc = json_of(&text(&json_put.stdout));
    assert_eq!(doc["key"], "j");
    assert!(doc["token"].as_u64().is_some());

    // dump: every entry, or those under a prefix.
    assert_eq!(code(&board(&["delete", "note"])), 0);
    let all = text(&board(&["dump"]).stdout);
    assert_eq!(all.lines().count(), 4, "{all}");
    assert!(all.contains("task/1\tclaimed by a\n"), "{all}");
    assert!(all.contains("roster\tplanner\tcritic\n"), "{all}");
    assert_eq!(
        text(&board(&["dump", "task/"]).stdout),
        "task/1\tclaimed by a\n"
    );
    let dumped = json_of(&text(&board(&["dump", "--json"]).stdout));
    assert_eq!(dumped["entries"].as_array().unwrap().len(), 4, "{dumped}");

    // delete: with a token only while it is current; without, always.
    let stale = board(&["delete", "task/1", &t1]);
    assert_eq!(code(&stale), 5);
    assert_eq!(token(&stale), t2);
    assert_eq!(code(&board(&["delete", "task/1", &t2])), 0);
    assert_eq!(code(&board(&["get", "task/1"])), 5);
    assert_eq!(code(&board(&["delete", "task/1"])), 5);
    assert_eq!(code(&board(&["delete", "roster"])), 0);

    // Not found: the object, a queue instead of a map, the target.
    assert_eq!(code(&map(&run, "nothing", &["get", "k"])), 4);
    let queue = map(&run, "work_q", &["get", "k"]);
    assert_eq!(code(&queue), 4);
    assert!(text(&queue.stderr).contains("not a map"));
    // Usage.
    for args in [
        &["frobnicate"][..],
        &["get"],
        &["get", "a", "b"],
        &["put", "k"],
        &["update", "k", "not-a-token", "v"],
        &["update", "k"],
        &["put", "k", "v", "--stdin"],
    ] {
        let out = board(args);
        assert_eq!(code(&out), 64, "{args:?}: {}", text(&out.stderr));
    }
    run.shutdown(0);
}

/// The config of the seed and snapshot test.
fn seeded(seed_file: &str, extra: &str) -> String {
    format!(
        r#"
[objects.board]
kind = "map"
seed = {{ problem = "sort the logs", roster = ["planner", "critic"], "task/1" = "open" }}
seed_file = "{seed_file}"
snapshot = "{{dir}}/out/board.json"
{extra}
{KEEP}"#
    )
}

/// verifies: BB-1, BB-2; spec: §11.1, §11.2
///
/// A map is seeded from its inline table and its seed file before the
/// first stage; a snapshot is written at shutdown and on command; a map
/// seeded from a snapshot gives the same snapshot byte for byte.
#[test]
fn maps_are_seeded_and_snapshots_reseed_byte_for_byte() {
    let id = unique_id("seed");
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("seed.toml"),
        r#"
format = 1

[entries]
"task/2" = "open"
"task/1" = "from the file"
plan = ["read", "sort", "write"]
blob = { base64 = "AAEC/w==", type = "SH_OBJ_T" }
"#,
    )
    .unwrap();
    let config = format!("{}{}", header(""), seeded("{dir}/seed.toml", ""));
    let mut run = Run::start_in(id, dir, &config, &[]);
    run.wait_running();
    let (at, _) = run.wait_msg("map `board` seeded with 7 entries");
    assert!(
        at < run.find(|r| is_inst(r, "keep", 0)).unwrap(),
        "seeded before the first stage"
    );
    let board = |args: &[&str]| map(&run, "board", args);
    assert_eq!(text(&board(&["get", "problem"]).stdout), "sort the logs\n");
    assert_eq!(text(&board(&["get", "roster"]).stdout), "planner\ncritic\n");
    // The inline table is applied after the file, and wins.
    assert_eq!(text(&board(&["get", "task/1"]).stdout), "open\n");
    assert_eq!(text(&board(&["get", "task/2"]).stdout), "open\n");
    assert_eq!(text(&board(&["get", "plan"]).stdout), "read\nsort\nwrite\n");
    let blob = json_of(&text(&board(&["get", "blob", "--json"]).stdout));
    assert_eq!(blob["value"]["base64"], "AAEC/w==", "{blob}");

    // On command: to the configured path, or to the one given.
    assert_eq!(code(&board(&["put", "task/3", "added later"])), 0);
    let out = run.ctl_ok(&["snapshot", "board"]);
    assert!(out.contains("7 entries"), "{out}");
    let first = std::fs::read_to_string(run.path("out/board.json")).unwrap();
    let doc: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(doc["format"], 1);
    assert_eq!(doc["app"], run.id.as_str());
    assert_eq!(doc["object"], "board");
    assert!(doc["taken"].as_str().is_some_and(|t| t.ends_with('Z')));
    assert_eq!(doc["entries"].as_array().unwrap().len(), 7);
    let elsewhere = run.path("copies/again.json");
    run.ctl_ok(&["snapshot", "board", elsewhere.to_str().unwrap()]);
    let entries = |text: &str| text[text.find("\"entries\"").unwrap()..].to_owned();
    assert_eq!(
        entries(&std::fs::read_to_string(&elsewhere).unwrap()),
        entries(&first)
    );
    // Nothing half-written is left next to it.
    let names: Vec<String> = std::fs::read_dir(run.path("out"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["board.json"]);
    // Not a map, and not an object.
    let out = run.ctl(&["snapshot", "nothing"]);
    assert_eq!(out.status.code(), Some(5));

    // At shutdown: the state at that time.
    assert_eq!(code(&board(&["delete", "task/2"])), 0);
    std::fs::copy(run.path("out/board.json"), run.path("before.json")).unwrap();
    run.shutdown(0);
    let last = std::fs::read_to_string(run.path("out/board.json")).unwrap();
    assert_ne!(last, first);
    assert!(!last.contains("task/2") && last.contains("task/3"));

    // Reseeded from that snapshot, the map gives the same snapshot.
    let id = unique_id("reseed");
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("seed.json"), &last).unwrap();
    let config = format!(
        "{}{}",
        header(""),
        seeded("{dir}/seed.json", "").replace(
            r#"seed = { problem = "sort the logs", roster = ["planner", "critic"], "task/1" = "open" }"#,
            ""
        )
    );
    let mut again = Run::start_in(id, dir, &config, &[]);
    again.wait_running();
    again.wait_msg("map `board` seeded with 6 entries");
    again.shutdown(0);
    let reseeded = std::fs::read_to_string(again.path("out/board.json")).unwrap();
    let strip = |text: &str| -> Value {
        // The header names the application and the time; the entries are
        // the map.
        serde_json::from_str::<Value>(text).unwrap()["entries"].clone()
    };
    assert_eq!(strip(&reseeded), strip(&last));
    assert_eq!(entries(&reseeded), entries(&last), "byte for byte");
}

/// verifies: BB-1, CLI-3; spec: §11.1
///
/// A seed that cannot be applied fails the start: exit 2, with the map
/// and the reason, no instance started and nothing left behind.
#[test]
fn a_failed_seed_aborts_the_start_with_exit_2() {
    for (name, content, reason) in [
        ("missing", None, "seed"),
        ("broken", Some("this is = = not toml"), "seed"),
        (
            "badtype",
            Some("[entries]\nk = { base64 = \"AAEC\", type = \"SH_NO_SUCH_T\" }"),
            "SH_NO_SUCH_T",
        ),
    ] {
        let id = unique_id(name);
        let dir = tempfile::tempdir().unwrap();
        if let Some(text) = content {
            std::fs::write(dir.path().join("seed.toml"), text).unwrap();
        }
        let config = format!("{}{}", header(""), seeded("{dir}/seed.toml", ""));
        let mut run = Run::start_in(id, dir, &config, &[]);
        assert_eq!(run.wait_exit(), Some(2), "{name}");
        let records = run.records();
        let failed = records
            .iter()
            .find(|r| msg(r).contains("seeding failed"))
            .unwrap_or_else(|| panic!("{name}: no seeding error in {records:?}"));
        assert_eq!(failed["level"], "error");
        assert!(msg(failed).contains("map `board`"), "{failed}");
        assert!(msg(failed).contains(reason), "{name}: {failed}");
        assert!(
            records.iter().all(|r| msg(r) != "started"),
            "{name}: an instance was started"
        );
        assert!(!run.path("out/board.json").exists(), "{name}");
    }
}

/// verifies: BB-8, SO-1; spec: §7.5, §11.1
///
/// Map options are applied: a map with `when_full = "fail"` refuses
/// writes beyond `max_size`. `on_ready` and `on_stop` actions write and
/// remove map entries and add queue items as instances come and go.
#[test]
fn map_options_and_ready_stop_actions() {
    let body = r#"
[objects.registry]
kind = "map"

[objects.small]
kind = "map"
max_size = "64KiB"
when_full = "fail"

[objects.events_q]
max_depth = 64

[[stage]]
name = "main"
groups = ["w"]

[process.w]
instances = 2
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
writes = ["registry", "events_q"]

[[process.w.on_ready]]
map = "${registry}"
key = "agent/${pinout.instance}"
value = "pid ${pinout.instance_pid}"

[[process.w.on_ready]]
queue = "${events_q}"
fields = ["joined", "w${pinout.instance}"]

[[process.w.on_stop]]
map = "${registry}"
remove = "agent/${pinout.instance}"
"#;
    let mut run = Run::start("mapact", body);
    run.wait_running();
    let pids = [run.pid_of(0, "w", 0), run.pid_of(0, "w", 1)];
    let agent = |i: usize| map(&run, "registry", &["get", &format!("agent/{i}")]);
    for (i, pid) in pids.iter().enumerate() {
        assert_eq!(text(&agent(i).stdout), format!("pid {pid}\n"));
    }
    let doc = status(&run);
    let events = Queue::open(&physical(&doc, "events_q"), Mode::Read).unwrap();
    let mut joined = Vec::new();
    let mut buf = RecvBuf::new();
    for _ in 0..2 {
        let item = events
            .remove_timeout(&mut buf, Duration::from_secs(10))
            .unwrap()
            .expect("a joined event");
        let fields: Vec<String> = item
            .fields
            .iter()
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
            .collect();
        assert_eq!(fields[0], "joined");
        joined.push(fields[1].clone());
    }
    joined.sort();
    assert_eq!(joined, ["w0", "w1"]);

    // Stopped: its entry goes; started again: it is back, with the new pid.
    let mark = run.mark();
    run.ctl_ok(&["stop", "w", "#1"]);
    wait_until("the entry to be removed", || code(&agent(1)) == 5);
    assert_eq!(code(&agent(0)), 0);
    run.ctl_ok(&["start", "w", "#1"]);
    run.wait_inst(mark, "w", 1, "ready");
    let pid = run.pid_of(mark, "w", 1);
    assert_eq!(text(&agent(1).stdout), format!("pid {pid}\n"));

    // The map with a size limit refuses what does not fit, and says so.
    let chunk = "x".repeat(8 * 1024);
    let mut refused = None;
    for i in 0..64 {
        let out = map(&run, "small", &["put", &format!("k{i}"), &chunk]);
        if code(&out) != 0 {
            refused = Some((i, out));
            break;
        }
    }
    let (at, out) = refused.expect("a map of 64 KiB took 512 KiB");
    assert!(at >= 1, "nothing fitted");
    assert_eq!(code(&out), 2, "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("full"), "{}", text(&out.stderr));
    // What was written is still there.
    assert_eq!(code(&map(&run, "small", &["get", "k0"])), 0);
    drop(events);
    run.shutdown(0);
}

/// verifies: O-5, O-5b, O-4a, I-1, I-2, I-3, C-2h; spec: §12.4, §12.5
///
/// The same documents over every channel: `pinout status` and
/// `pinout describe` (text and JSON), the control command, and HTTP,
/// where the detail paths are served only on the detail address. Object
/// metrics and their history are in them. The degraded status of
/// `/health` is configurable.
#[test]
fn status_and_describe_over_every_channel() {
    let (port, detail_port) = (free_port(), free_port());
    let _ = detail_port;
    let app = format!(
        r#"
[app.health]
address = "127.0.0.1"
port = {port}
degraded_status = 200

[app.control]
sample_interval = "100ms"
"#
    );
    let body = r#"
[objects.work_q]
max_depth = 16

[objects.board]
kind = "map"
seed = { a = "1", b = "2" }

[[stage]]
name = "main"
groups = ["a", "b"]

[process.a]
instances = 2
restart = "never"
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
reads = ["work_q"]
writes = ["board"]

[process.b]
instances = 1
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
writes = ["work_q"]
"#;
    let config = format!("{}{app}{body}", header(""));
    let mut run = Run::start_with("chan", &config, &[]);
    run.wait_running();
    let doc = status(&run);
    let work = Queue::open(&physical(&doc, "work_q"), Mode::Write).unwrap();
    for i in 0..3 {
        work.add(format!("item {i}").as_bytes()).unwrap();
    }
    let object = |doc: &Value, logical: &str| -> Value {
        doc["objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["logical"] == logical)
            .unwrap()
            .clone()
    };
    let cli = |args: &[&str]| -> Output { Command::new(pinout_bin()).args(args).output().unwrap() };

    // The CLI, as JSON: the document the control command gives.
    let out = cli(&["status", &run.target(), "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let from_cli = json_of(&text(&out.stdout));
    assert_document_valid(Document::Status, &from_cli);
    assert_eq!(from_cli["v"], 1);
    assert_eq!(from_cli["app"]["id"], run.id.as_str());
    assert_eq!(from_cli["app"]["state"], "running");
    assert_eq!(from_cli["app"]["notifications_dropped"], 0);
    assert_eq!(object(&from_cli, "work_q")["count"], 3);
    assert_eq!(object(&from_cli, "work_q")["kind"], "queue");
    assert_eq!(object(&from_cli, "board")["count"], 2);
    let strip = |mut doc: Value| -> Value {
        // What moves between two requests.
        doc["app"]["uptime_s"] = Value::Null;
        for o in doc["objects"].as_array_mut().unwrap() {
            o["idle_ms"] = Value::Null;
            o["head_age_ms"] = Value::Null;
            o["history"] = Value::Null;
        }
        for stage in doc["stages"].as_array_mut().unwrap() {
            for group in stage["groups"].as_array_mut().unwrap() {
                for slot in group["slots"].as_array_mut().unwrap() {
                    slot["resources"] = Value::Null;
                    slot["uptime_s"] = Value::Null;
                }
            }
        }
        doc
    };
    assert_eq!(strip(from_cli.clone()), strip(status(&run)));

    // As text: the application, every instance and every object.
    let out = cli(&["status", &run.id]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let shown = text(&out.stdout);
    assert!(
        serde_json::from_str::<Value>(&shown).is_err(),
        "text, not JSON"
    );
    for part in [
        run.id.as_str(),
        "running",
        "main",
        "work_q",
        "board",
        "ready",
    ] {
        assert!(shown.contains(part), "`{part}` missing from:\n{shown}");
    }
    for pid in [
        run.pid_of(0, "a", 0),
        run.pid_of(0, "a", 1),
        run.pid_of(0, "b", 0),
    ] {
        assert!(
            shown.contains(&pid.to_string()),
            "pid {pid} missing:\n{shown}"
        );
    }

    // describe: definitions and the data-flow graph; history on request.
    let out = cli(&["describe", &run.target(), "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let described = json_of(&text(&out.stdout));
    assert_document_valid(Document::Describe, &described);
    let graph = described["graph"].as_array().expect("a graph");
    assert!(
        graph
            .iter()
            .any(|e| e["object"] == "work_q" && e["from"] == "b" && e["to"] == "a"),
        "{graph:?}"
    );
    assert!(object(&described, "work_q")["history"].is_null());
    std::thread::sleep(Duration::from_millis(450));
    let out = cli(&["describe", &run.target(), "--json", "--history"]);
    let with_history = json_of(&text(&out.stdout));
    assert_document_valid(Document::Describe, &with_history);
    let history = object(&with_history, "work_q")["history"]
        .as_array()
        .expect("a history")
        .clone();
    // The history starts with the application: on a slow machine its
    // first samples come before `b` has filled the queue.
    let filled = history
        .iter()
        .position(|s| s["count"] == 3)
        .unwrap_or(history.len());
    let (before, after) = history.split_at(filled);
    assert!(
        before.iter().all(|s| s["count"].as_u64() < Some(3)),
        "{history:?}"
    );
    assert!(after.len() >= 3, "{history:?}");
    assert!(after.iter().all(|s| s["count"] == 3), "{history:?}");
    assert!(
        history
            .windows(2)
            .all(|w| w[0]["at_ms"].as_u64() < w[1]["at_ms"].as_u64()),
        "oldest first: {history:?}"
    );
    let out = cli(&["describe", &run.target()]);
    assert_eq!(code(&out), 0);
    assert!(text(&out.stdout).contains("work_q"));

    // HTTP: the same documents.
    let (status_code, body) = http_get(port, "/status").unwrap();
    assert_eq!(status_code, 200);
    assert_document_valid(Document::Status, &json_of(&body));
    assert_eq!(strip(json_of(&body)), strip(status(&run)));
    let (status_code, body) = http_get(port, "/describe").unwrap();
    assert_eq!(status_code, 200);
    assert!(json_of(&body)["graph"].is_array());
    assert!(object(&json_of(&body), "work_q")["history"].is_null());
    let (_, body) = http_get(port, "/describe?history=1").unwrap();
    assert_document_valid(Document::Describe, &json_of(&body));
    assert!(object(&json_of(&body), "work_q")["history"].is_array());
    assert_eq!(http_get(port, "/nothing").map(|r| r.0), Some(404));

    // Degraded: the configured status.
    kill(run.pid_of(0, "a", 1), "KILL");
    run.wait_msg("application is degraded");
    wait_until("health to say degraded", || {
        http_get(port, "/health") == Some((200, "degraded\n".to_owned()))
    });
    let out = cli(&["status", &run.target(), "--json"]);
    let degraded = json_of(&text(&out.stdout));
    assert_document_valid(Document::Status, &degraded);
    assert_eq!(degraded["app"]["degraded"], true);

    // No such application.
    let out = cli(&["status", "no_such_app_anywhere"]);
    assert_eq!(code(&out), 4);
    drop(work);
    run.shutdown(0);
}

/// verifies: O-5b; spec: §12.4
///
/// `/health` is served on `address`; the detail paths answer only to a
/// connection that came in on `detail_address` (by default 127.0.0.1),
/// and nowhere when that is not an address of the host's own choosing.
#[test]
fn http_detail_paths_need_the_detail_address() {
    let port = free_port();
    let app = format!(
        r#"
[app.health]
address = "0.0.0.0"
port = {port}
"#
    );
    let config = format!("{}{app}{KEEP}", header(""));
    let mut run = Run::start_with("detail", &config, &[]);
    run.wait_running();
    wait_until("health", || {
        http_get(port, "/health") == Some((200, "running\n".to_owned()))
    });
    let (status_code, body) = http_get(port, "/status").unwrap();
    assert_eq!(status_code, 200, "{body}");
    assert_eq!(json_of(&body)["app"]["id"], run.id.as_str());
    // Over another local address the detail paths do not exist.
    let other = std::net::Ipv4Addr::new(127, 0, 0, 2);
    let get = |path: &str| -> Option<u16> {
        use std::io::Read as _;
        let mut s = std::net::TcpStream::connect((other, port)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .ok()?;
        let mut reply = String::new();
        s.read_to_string(&mut reply).ok()?;
        reply.split(' ').nth(1)?.parse().ok()
    };
    assert_eq!(get("/health"), Some(200));
    assert_eq!(get("/status"), Some(404));
    assert_eq!(get("/describe"), Some(404));
    run.shutdown(0);

    // A detail address of its own: a second listener, on its own.
    let port = free_port();
    let app = format!(
        r#"
[app.health]
address = "127.0.0.2"
port = {port}
detail_address = "127.0.0.1"
"#
    );
    let config = format!("{}{app}{KEEP}", header(""));
    let mut run = Run::start_with("detail2", &config, &[]);
    run.wait_running();
    wait_until("the detail listener", || {
        http_get(port, "/status").is_some()
    });
    assert_eq!(http_get(port, "/status").map(|r| r.0), Some(200));
    assert_eq!(http_get(port, "/describe").map(|r| r.0), Some(200));
    // The detail listener answers `/health` as well.
    assert_eq!(http_get(port, "/health").map(|r| r.0), Some(200));
    run.shutdown(0);
}

/// verifies: O-7, O-7a; spec: §12.7
///
/// Lifecycle events are written to the notification queue as vectors of
/// seven text fields; a full queue never holds pinout back: the events
/// are dropped, counted, logged and shown in the status.
#[test]
fn notifications_are_written_and_never_block() {
    let app = r#"notify = "notes_q""#;
    let body = r#"
[objects.notes_q]
max_depth = 8

[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 2
working_dir = "{dir}"
exec = "{testproc}"
args = "--hang"
settle = "20ms"
"#;
    let config = format!("{}{body}", header(app));
    let mut run = Run::start_with("notify", &config, &[]);
    run.wait_running();
    let doc = status(&run);
    let notes = Queue::open(&physical(&doc, "notes_q"), Mode::Read).unwrap();
    let mut buf = RecvBuf::new();
    let mut next = || -> Option<Vec<String>> {
        let item = notes
            .remove_timeout(&mut buf, Duration::from_millis(500))
            .unwrap()?;
        Some(
            item.fields
                .iter()
                .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
                .collect(),
        )
    };
    let mut seen = Vec::new();
    while let Some(fields) = next() {
        assert_eq!(fields.len(), 7, "{fields:?}");
        assert_eq!(fields[0], "1", "the format version comes first");
        seen.push(fields);
    }
    let pids = [run.pid_of(0, "a", 0), run.pid_of(0, "a", 1)];
    for (i, pid) in pids.iter().enumerate() {
        let ready = seen
            .iter()
            .find(|f| f[1] == "ready" && f[3] == "a" && f[4] == i.to_string())
            .unwrap_or_else(|| panic!("no ready event for a#{i} in {seen:?}"));
        assert_eq!(ready[2], "main");
        assert_eq!(ready[5], pid.to_string());
    }
    let names: Vec<&str> = seen.iter().map(|f| f[1].as_str()).collect();
    assert!(names.contains(&"started"), "{names:?}");
    assert!(names.contains(&"stage-started"), "{names:?}");
    assert!(
        seen.iter()
            .any(|f| f[1] == "app-state" && f[6] == "running"),
        "{seen:?}"
    );
    // In order: an instance is started before it is ready.
    let at = |name: &str, index: &str| {
        seen.iter()
            .position(|f| f[1] == name && f[4] == index)
            .unwrap()
    };
    assert!(at("started", "0") < at("ready", "0"));

    // Nobody reads: the queue fills, pinout goes on, the rest is counted.
    let mark = run.mark();
    for _ in 0..8 {
        run.ctl_ok(&["restart", "a"]);
    }
    let asked = Instant::now();
    let doc = status(&run);
    assert!(asked.elapsed() < Duration::from_secs(5));
    assert_eq!(notes.count(), 8, "the queue is full");
    let dropped = doc["app"]["notifications_dropped"].as_u64().unwrap();
    assert!(dropped > 0, "{doc}");
    let (_, warned) = run.wait_after(mark, "the drop warning", |r| {
        msg(r).contains("notification(s) dropped")
    });
    assert_eq!(warned["level"], "warning");
    // With room again, new events are written again.
    while next().is_some() {}
    let mark = run.mark();
    run.ctl_ok(&["restart", "a", "#0"]);
    run.wait_inst(mark, "a", 0, "ready");
    wait_until("a new notification", || notes.count() > 0);
    drop(notes);
    run.shutdown(0);
}

/// verifies: H-6, H-6a, C-7; spec: §13.4, §9
///
/// IT-30 (the jobs are in `jobs_fixed_rate_overlap_and_timeout`): a
/// watch on the config file reloads the application once the file has
/// been still for the settle time.
#[test]
fn it_30_a_watch_triggers_a_reload_after_the_settle_time() {
    let config = |mark: &str| {
        format!(
            r#"{header}
[[stage]]
name = "main"
groups = ["a", "b"]

[process.a]
instances = 1
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--hang"
settle = "20ms"

[process.b]
instances = 1
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--print-env --hang"
env = {{ MARK = "{mark}" }}
settle = "20ms"

[watch.config]
path = "{{dir}}/app.toml"
action = "reload"
settle = "300ms"
poll = "20ms"
"#,
            header = header("")
        )
    };
    // A machine that stalls for the settle time between the writes leaves
    // the file still for that long, and pinout is right to load what is
    // there. Nothing is learnt from that, so it is tried again.
    let mut attempts = 0;
    let (mut run, a, mark, written) = loop {
        let mut run = Run::start_with("it30", &config("one"), &[]);
        run.wait_running();
        let a = run.pid_of(0, "a", 0);
        let mark = run.mark();
        // Written in two steps, as an editor or a deploy would.
        let path = run.path("app.toml");
        let new = fill(&config("two"), &run.id, run.dir.path());
        let first = Instant::now();
        std::fs::write(&path, &new[..new.len() / 2]).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        // Taken before the write: the watch sees the change after it, and
        // its timer does not fire early, so the reload is at least the
        // settle time after this, however long this thread waits for the
        // CPU in between.
        let written = Instant::now();
        std::fs::write(&path, &new).unwrap();
        // No change was seen before `first`, so no reload came before the
        // file was whole.
        let took = first.elapsed();
        if took < Duration::from_millis(280) {
            break (run, a, mark, written);
        }
        attempts += 1;
        assert!(attempts < 10, "the writes took {took:?}, ten times over");
        run.shutdown(0);
    };
    let (at, _) = run.wait_after(mark, "the watch's reload", |r| {
        msg(r).starts_with("command from watch") && msg(r).ends_with("reload")
    });
    assert!(
        written.elapsed() >= Duration::from_millis(280),
        "reloaded {:?} after the last change",
        written.elapsed()
    );
    run.wait_after(at, "b's new environment", |r| {
        is_inst(r, "b", 0) && msg(r) == "MARK=two"
    });
    assert!(alive(a), "`a` did not change and was not restarted");
    // Once: the half-written file was never loaded.
    std::thread::sleep(Duration::from_millis(600));
    let reloads = run
        .records()
        .iter()
        .skip(mark)
        .filter(|r| msg(r).starts_with("command from watch"))
        .count();
    assert_eq!(reloads, 1);
    assert!(
        run.records()
            .iter()
            .skip(mark)
            .all(|r| !msg(r).contains("rejected")),
        "a half-written config was loaded"
    );
    run.shutdown(0);
}

/// Everything received on a datagram socket so far, as text.
fn drain(socket: &UnixDatagram, into: &mut Vec<String>) {
    let mut buf = vec![0_u8; 65536];
    while let Ok(n) = socket.recv(&mut buf) {
        into.push(String::from_utf8_lossy(&buf[..n]).into_owned());
    }
}

/// verifies: H-8, H-4; spec: §13.5, §13.1
///
/// IT-31 (daemon mode and the pid file are in
/// `daemon_mode_and_pid_file`): with `NOTIFY_SOCKET` set, pinout tells
/// systemd `READY=1` when the application runs, a `STATUS=` line as the
/// state changes, `WATCHDOG=1` at half the watchdog interval, and
/// `STOPPING=1` when it shuts down. The `at_ready` hook runs once the
/// application is running.
#[test]
fn it_31_systemd_notify_socket_and_watchdog() {
    let id = unique_id("it31");
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("notify.sock");
    let socket = UnixDatagram::bind(&socket_path).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let body = r#"
[app.hooks]
at_ready = ["echo up > {dir}/ready.mark"]

[[stage]]
name = "main"
groups = ["slow", "a"]

[process.a]
instances = 1
restart = "never"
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
    let config = format!("{}{body}", header(""));
    let mut run = Run::start_env(
        id,
        dir,
        &config,
        &[],
        &[
            ("NOTIFY_SOCKET", socket_path.to_str().unwrap()),
            ("WATCHDOG_USEC", "400000"),
        ],
    );
    let mut got = Vec::new();
    // Starting: no READY yet, and the hook has not run.
    run.wait_for("slow to start", |r| {
        is_inst(r, "slow", 0) && msg(r) == "started"
    });
    std::thread::sleep(Duration::from_millis(300));
    drain(&socket, &mut got);
    assert!(got.iter().all(|m| !m.contains("READY=1")), "{got:?}");
    assert!(!run.path("ready.mark").exists());
    let before_ready = got.iter().filter(|m| m.contains("WATCHDOG=1")).count();
    assert!(
        before_ready >= 1,
        "the watchdog is fed while starting: {got:?}"
    );

    std::fs::write(run.path("go"), "").unwrap();
    run.wait_running();
    wait_until("READY=1", || {
        drain(&socket, &mut got);
        got.iter().any(|m| m.lines().any(|l| l == "READY=1"))
    });
    wait_file(&run.path("ready.mark"));
    let ready_at = got
        .iter()
        .position(|m| m.lines().any(|l| l == "READY=1"))
        .unwrap();
    assert!(
        got[ready_at].lines().any(|l| l.starts_with("STATUS="))
            || got.iter().any(|m| m.starts_with("STATUS=")),
        "{got:?}"
    );
    assert_eq!(
        got.iter()
            .filter(|m| m.lines().any(|l| l == "READY=1"))
            .count(),
        1
    );

    // The watchdog: about every 200 ms, for as long as pinout runs.
    got.clear();
    std::thread::sleep(Duration::from_millis(1000));
    drain(&socket, &mut got);
    let fed = got.iter().filter(|m| m.contains("WATCHDOG=1")).count();
    assert!(
        (3..=8).contains(&fed),
        "{fed} watchdog messages in 1 s: {got:?}"
    );

    // Degraded shows in the status line.
    got.clear();
    kill(run.pid_of(0, "a", 0), "KILL");
    run.wait_msg("application is degraded");
    wait_until("a degraded STATUS", || {
        drain(&socket, &mut got);
        got.iter().any(|m| {
            m.lines()
                .any(|l| l.starts_with("STATUS=") && l.contains("degraded"))
        })
    });

    got.clear();
    run.shutdown(0);
    drain(&socket, &mut got);
    assert!(
        got.iter().any(|m| m.lines().any(|l| l == "STOPPING=1")),
        "{got:?}"
    );
}

/// verifies: H-8; spec: §13.5
///
/// Without `NOTIFY_SOCKET` nothing is sent, and a socket that is gone
/// does not disturb the application.
#[test]
fn a_missing_notify_socket_is_harmless() {
    let id = unique_id("nosock");
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("gone.sock");
    let config = format!("{}{KEEP}", header(""));
    let mut run = Run::start_env(
        id,
        dir,
        &config,
        &[],
        &[
            ("NOTIFY_SOCKET", gone.to_str().unwrap()),
            ("WATCHDOG_USEC", "100000"),
        ],
    );
    run.wait_running();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(status(&run)["app"]["state"], "running");
    run.shutdown(0);
}

/// The config of the logging-output scenario: a secret that the
/// application prints and pinout mentions.
fn logging_config(output: &str) -> String {
    format!(
        r#"format = 1

[app]
id = "{{id}}"

[app.logging]
level = "debug"
output = "{output}"
ident = "it32"
facility = "local3"

[app.supervise]
grace_min = "200ms"

[vars]
token = {{ shell = "echo s3cr3t-Value-32", secret = true }}

[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = 1
working_dir = "{{dir}}"
exec = "/bin/sh"
args = '''-c "echo my token is $TOKEN; echo oops $TOKEN >&2; exec sleep 600"'''
env = {{ TOKEN = "${{token}}" }}
settle = "20ms"
"#
    )
}

/// verifies: O-1, O-1b, O-1c, O-1d, P-11d, P-11e; spec: §12.1, §4.9
///
/// IT-32: the log goes to syslog and to journald in their formats, with
/// instance output at its levels; file output rotates; the secret is
/// redacted in every one of them.
#[test]
fn it_32_logging_outputs_and_redaction() {
    const SECRET: &str = "s3cr3t-Value-32";
    for output in ["syslog", "journald"] {
        let id = unique_id(output);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.sock");
        let socket = UnixDatagram::bind(&path).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let var = if output == "syslog" {
            "PINOUT_FAULT_SYSLOG_SOCKET"
        } else {
            "PINOUT_FAULT_JOURNALD_SOCKET"
        };
        let mut run = Run::start_env(
            id,
            dir,
            &logging_config(output),
            &[],
            &[(var, path.to_str().unwrap())],
        );
        let mut got = Vec::new();
        let has = |got: &[String], part: &str| got.iter().any(|m| m.contains(part));
        wait_until(&format!("{output}: the application to run"), || {
            drain(&socket, &mut got);
            has(&got, "application is running") && has(&got, "my token is") && has(&got, "oops")
        });
        let out = run.ctl(&["describe"]);
        assert_eq!(out.status.code(), Some(0));
        assert!(!text(&out.stdout).contains(SECRET));
        run.signal("TERM");
        let exit = run.wait_exit();
        drain(&socket, &mut got);
        assert_eq!(exit, Some(0), "{output}: {}", got.join("\n"));
        drain(&socket, &mut got);
        let all = got.join("\n");
        assert!(!all.contains(SECRET), "{output}: the secret is in the log");
        assert!(all.contains("my token is ***"), "{output}: {all}");
        assert!(all.contains("oops ***"), "{output}: {all}");
        assert!(
            run.other_output().join("\n").is_empty()
                || !run.other_output().join("\n").contains(SECRET)
        );
        let line = |part: &str| -> &String { got.iter().find(|m| m.contains(part)).unwrap() };
        if output == "syslog" {
            // local3 is facility 19: info is <158>, error <155>.
            assert!(
                line("my token is").starts_with("<158>"),
                "{}",
                line("my token is")
            );
            assert!(line("oops").starts_with("<155>"), "{}", line("oops"));
            assert!(line("application is running").contains("it32["), "{all}");
        } else {
            let record = line("my token is");
            assert!(record.contains("PRIORITY=6\n"), "{record}");
            assert!(record.contains("SYSLOG_IDENTIFIER=it32\n"), "{record}");
            assert!(line("oops").contains("PRIORITY=3\n"));
            assert!(record.contains("PINOUT_GROUP=a\n"), "{record}");
        }
    }

    // A file, rotated by size.
    let id = unique_id("logfile");
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("log")).unwrap();
    let config = logging_config("file")
        .replace(
            "ident = \"it32\"",
            "path = \"{dir}/log/pinout.log\"\nmax_size = \"4KiB\"\nkeep = 2",
        )
        .replace(
            "exec sleep 600",
            "i=0; while [ $i -lt 400 ]; do echo line $i with $TOKEN in it; i=$((i+1)); done; exec sleep 600",
        );
    let mut run = Run::start_env(id, dir, &config, &[], &[]);
    let log = run.path("log/pinout.log");
    wait_until("the last line", || {
        std::fs::read_to_string(&log).is_ok_and(|t| t.contains("line 399 with *** in it"))
    });
    wait_until("the application to run", || {
        let out = run.ctl(&["status"]);
        out.status.code() == Some(0) && json_of(&text(&out.stdout))["app"]["state"] == "running"
    });
    run.shutdown(0);
    let mut names: Vec<String> = std::fs::read_dir(run.path("log"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["pinout.log", "pinout.log.1", "pinout.log.2"]);
    for name in &names {
        let text = std::fs::read_to_string(run.path("log").join(name)).unwrap();
        assert!(!text.contains(SECRET), "{name} has the secret");
        if name != "pinout.log" {
            assert!(text.len() <= 4096 + 512, "{name} is {} bytes", text.len());
        }
    }
}

/// verifies: SO-7, SO-7a, CLI-3, NF-6a; spec: §5.6
///
/// IT-33: when the shared-memory directory cannot be written, the start
/// fails with a clear error before anything is created; when it is
/// nearly full, a warning says so and the application starts.
#[test]
fn it_33_shm_not_writable_or_nearly_full() {
    // Not writable: a directory that does not take files.
    let id = unique_id("it33");
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("not_a_directory");
    std::fs::write(&blocked, "").unwrap();
    let config = format!("{}{KEEP}", header(""));
    let mut run = Run::start_env(
        id,
        dir,
        &config,
        &[],
        &[("PINOUT_FAULT_SHM_DIR", blocked.to_str().unwrap())],
    );
    assert_eq!(run.wait_exit(), Some(2));
    let records = run.records();
    let said: Vec<&str> = records.iter().map(msg).collect();
    let error = records
        .iter()
        .find(|r| msg(r).contains("cannot create files in"))
        .unwrap_or_else(|| panic!("no clear error in {said:?}"));
    assert!(error["level"] == "error" || error["level"] == "critical");
    assert!(msg(error).contains("not_a_directory"), "{error}");
    assert!(
        msg(error).contains("shared objects cannot be created"),
        "{error}"
    );
    assert!(said.iter().all(|m| !m.starts_with("created ")), "{said:?}");
    assert!(said.iter().all(|m| *m != "started"), "{said:?}");

    // Nearly full: more free space asked for than there can be.
    let app = r#"shm_warn_free = "1024GiB""#;
    let config = format!("{}{KEEP}", header(app));
    let mut run = Run::start_with("it33w", &config, &[]);
    run.wait_running();
    let (_, warning) = run.wait_msg("below shm_warn_free");
    assert_eq!(warning["level"], "warning");
    assert!(msg(&warning).contains("/dev/shm"), "{warning}");
    run.shutdown(0);

    // Enough room: no warning.
    let config = format!("{}{KEEP}", header(r#"shm_warn_free = "1KiB""#));
    let mut run = Run::start_with("it33ok", &config, &[]);
    run.wait_running();
    assert!(run.find(|r| msg(r).contains("shm_warn_free")).is_none());
    run.shutdown(0);
}

/// verifies: NF-7b, CLI-1; spec: §15.2
///
/// A dead instance of the same application: `run` warns about what it
/// left behind, and `run --clean-stale` removes it before starting.
#[test]
fn run_warns_about_a_stale_instance_or_cleans_it() {
    let body = format!(
        r#"
[objects.work_q]
max_depth = 8
{KEEP}"#
    );
    let id = unique_id("stale");
    let dir = tempfile::tempdir().unwrap();
    let config = format!("{}{body}", header(""));
    let mut first = Run::start_in(id.clone(), dir, &config, &[]);
    first.wait_running();
    let old_pid = first.pid;
    let old_child = first.pid_of(0, "keep", 0);
    first.expect_leftovers = true;
    first.signal("KILL");
    assert_eq!(first.wait_exit(), None, "killed by a signal");
    let left = |pid: u32| Path::new(&format!("/dev/shm/work_q_{pid}")).exists();
    assert!(left(old_pid), "the dead instance left its queue");

    // Without the flag: a warning that names the instance and the remedy.
    let dir = tempfile::tempdir().unwrap();
    let mut second = Run::start_in(id.clone(), dir, &config, &[]);
    second.wait_running();
    let warned = second.other_output().join("\n");
    assert!(
        warned.contains(&format!(
            "a dead instance {id}:{old_pid} left objects behind"
        )),
        "{warned}"
    );
    assert!(warned.contains("--clean-stale"), "{warned}");
    assert!(left(old_pid), "only a warning");
    second.shutdown(0);
    assert!(left(old_pid));

    // With it: cleaned up first, then a normal start.
    let dir = tempfile::tempdir().unwrap();
    let mut third = Run::start_in(id, dir, &config, &["--clean-stale"]);
    third.wait_running();
    assert!(!left(old_pid), "the stale queue was removed");
    wait_until("the orphan to be gone", || !alive(old_child));
    assert!(left(third.pid));
    third.shutdown(0);
}

/// verifies: O-2, O-2a, O-2b, O-3; spec: §12.2, §12.3
///
/// Per-group output: the levels of stdout and stderr lines, a group's
/// own output file, and `output = "null"`.
#[test]
fn per_group_output_levels_and_routing() {
    let body = r#"
[[stage]]
name = "main"
groups = ["loud", "filed", "quiet"]

[process.loud]
instances = 1
working_dir = "{dir}"
exec = "/bin/sh"
args = '''-c "echo to stdout; echo to stderr >&2; exec sleep 600"'''
stdout_level = "debug"
stderr_level = "error"
settle = "20ms"

[process.filed]
instances = 2
working_dir = "{dir}"
exec = "/bin/sh"
args = '''-c "echo filed out ${pinout.instance}; echo filed err ${pinout.instance} >&2; exec sleep 600"'''
output = "{dir}/out/filed-${pinout.instance}.log"
settle = "20ms"

[process.quiet]
instances = 1
working_dir = "{dir}"
exec = "/bin/sh"
args = '''-c "echo never seen; exec sleep 600"'''
output = "null"
settle = "20ms"
"#;
    let id = unique_id("routing");
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("out")).unwrap();
    let config = format!("{}{body}", header(""));
    let mut run = Run::start_in(id, dir, &config, &[]);
    run.wait_running();
    let (_, out) = run.wait_for("loud's stdout", |r| {
        is_inst(r, "loud", 0) && msg(r) == "to stdout"
    });
    assert_eq!(out["level"], "debug");
    let (_, err) = run.wait_for("loud's stderr", |r| {
        is_inst(r, "loud", 0) && msg(r) == "to stderr"
    });
    assert_eq!(err["level"], "error");
    // A group's own file: its lines go there, and not to the log.
    for i in 0..2 {
        let file = run.path(&format!("out/filed-{i}.log"));
        wait_until("both lines in the file", || {
            std::fs::read_to_string(&file).is_ok_and(|t| {
                t.contains(&format!("filed out {i}")) && t.contains(&format!("filed err {i}"))
            })
        });
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(run.find(|r| msg(r).starts_with("filed out")).is_none());
    assert!(run.find(|r| msg(r) == "never seen").is_none());
    // Lifecycle messages about those groups are still in the log.
    assert!(
        run.find(|r| is_inst(r, "quiet", 0) && msg(r) == "ready")
            .is_some()
    );
    run.shutdown(0);
}
