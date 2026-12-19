//! The compatibility corpus of release 1.0 (TESTING §14, X-1 to X-4):
//! `tests/compat/1.0/` holds configs, control lines, a managed
//! transcript, notification messages and status and describe documents
//! as release 1.0 reads and writes them. This build must accept every
//! input, and must still produce what the stored outputs show: additions
//! are allowed, removals and changes are not.
//!
//! The stored outputs were written by this test, run once with
//! `PINOUT_COMPAT_BLESS=1`. A released corpus is never blessed again: a
//! later release gets a directory of its own.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use pinout_core::control::Source;
use pinout_core::control::parse::{parse, render};
use pinout_core::docschema::{Document, json_schema};
use pinout_core::event::{AppDisplay, Effect, Event, ExitStatus, NOTIFICATION_VERSION, Sig};
use pinout_core::host::FakeHost;
use pinout_core::managed::proto::{In, Out};
use pinout_core::model::EVENTS;
use pinout_core::objects::ObjectKind;
use pinout_core::status::{ObjectInput, ObjectSample, RuntimeInput, SlotInput};
use pinout_core::testing::Harness;
use serde_json::Value;

const S: Duration = Duration::from_secs(1);

fn corpus(file: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/compat/1.0")
        .join(file)
}

fn read(file: &str) -> String {
    let path = corpus(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn blessing() -> bool {
    std::env::var_os("PINOUT_COMPAT_BLESS").is_some()
}

/// The lines of a corpus file that are not comments or blank.
fn lines(file: &str) -> Vec<String> {
    read(file)
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

// ------------------------------------------------------------------ configs

fn host_for(config: &str) -> FakeHost {
    let mut h = common::host();
    match config {
        "demo.toml" => {
            h.files.insert(
                "/etc/demo/eu1.toml".to_owned(),
                read("configs/demo-eu1-vars.toml"),
            );
            h.env
                .insert("DEMO_MQ_PW".to_owned(), "hunter2-secret".to_owned());
        }
        "board.toml" => {
            h.files.insert(
                "/var/lib/board/api_key".to_owned(),
                "sk-test-123456\n".to_owned(),
            );
            h.objects
                .insert("feed_in".to_owned(), Some(ObjectKind::Queue));
            h.objects
                .insert("board_facts".to_owned(), Some(ObjectKind::Map));
        }
        _ => {}
    }
    h
}

/// verifies: X-1, X-2, X-3, CFG-1; spec: §3
///
/// Every config of the corpus validates without an error, and resolves
/// to the application id it had in 1.0.
#[test]
fn the_configs_of_1_0_are_accepted() {
    let cases: [(&str, &[&str], &str); 4] = [
        ("demo.toml", &["region=eu1"], "demo_eu1"),
        ("board.toml", &["problem=triage the logs"], "board_r1"),
        ("quotes.toml", &[], "quotes"),
        ("surface.toml", &[], "compat"),
    ];
    for (file, vars, id) in cases {
        let text = read(&format!("configs/{file}"));
        let o = common::check(&text, vars, &host_for(file));
        assert!(!o.diags.has_errors(), "{file}:\n{}", common::render(&o));
        assert_eq!(o.resolved.expect("resolved").app.id.text, id, "{file}");
    }
}

/// verifies: X-3; spec: §3.2
///
/// The format guard: the corpus declares format 1; the same config with
/// a newer format is refused with a message that says so, not misread.
#[test]
fn a_config_of_a_newer_format_is_refused() {
    let text = read("configs/surface.toml");
    assert!(text.contains("\nformat = 1\n"));
    let newer = text.replace("\nformat = 1\n", "\nformat = 2\n");
    let o = common::check(&newer, &[], &common::host());
    assert!(o.diags.has_errors());
    assert!(o.app.is_none());
    let said = common::render(&o);
    assert!(
        said.contains("format 2 is not supported (this version reads format 1)"),
        "{said}"
    );
}

// ------------------------------------------------------------ control lines

/// verifies: X-1, X-2, C-1a, C-1b; spec: §8.2, §8.5
///
/// Every control line of 1.0 parses, and the canonical ones are written
/// back exactly as they were.
#[test]
fn the_control_lines_of_1_0_are_accepted() {
    let canonical = lines("control/canonical.txt");
    // Every command of the reference (spec §8.5) is in the corpus.
    for verb in [
        "shutdown",
        "abort",
        "stop",
        "start",
        "restart",
        "scale",
        "reload",
        "status",
        "describe",
        "loglevel",
        "set",
        "tap",
        "untap",
        "tap-output",
        "untap-output",
        "snapshot",
    ] {
        assert!(
            canonical.iter().any(|l| l.split(' ').next() == Some(verb)),
            "no `{verb}` line in the corpus"
        );
    }
    for line in &canonical {
        let req = parse(line.as_bytes(), &Source::Queue);
        let command = req
            .command
            .unwrap_or_else(|e| panic!("`{line}` is refused: {e:?}"));
        assert_eq!(&render(&command), line);
    }
    for line in lines("control/accepted.txt") {
        let req = parse(line.as_bytes(), &Source::Queue);
        assert!(
            req.command.is_ok(),
            "`{line}` is refused: {:?}",
            req.command
        );
    }
    // The envelope is read as 1.0 wrote it (spec §14.4).
    let req = parse(
        b"@id=1 @reply=pinout_reply_compat_4242_1 @from=cli:4242 restart server",
        &Source::Queue,
    );
    assert_eq!(req.id, Some(1));
    assert_eq!(req.reply.as_deref(), Some("pinout_reply_compat_4242_1"));
    assert_eq!(req.source, Source::Cli(4242));
}

// --------------------------------------------------------- managed protocol

/// verifies: X-1, X-2, MP-1, MP-2; spec: §10.2
///
/// Every message of protocol version 1, in each direction, parses and is
/// written back unchanged; a verb of a later version is an unknown
/// message, never an error.
#[test]
fn the_managed_messages_of_version_1_are_understood() {
    let all = lines("managed/messages.txt");
    let mut seen: BTreeMap<String, u32> = BTreeMap::new();
    for line in &all {
        let (dir, text) = line.split_at(2);
        let verb = text.split(' ').next().unwrap().to_owned();
        match dir {
            "< " => {
                let msg = In::parse(text);
                assert!(
                    !matches!(msg, In::Unknown(_) | In::Malformed { .. }),
                    "`{text}`: {msg:?}"
                );
                assert_eq!(msg.render(), text);
            }
            "> " => {
                let msg = Out::parse(text);
                assert!(
                    !matches!(msg, Out::Unknown(_) | Out::Malformed { .. }),
                    "`{text}`: {msg:?}"
                );
                assert_eq!(msg.render(), text);
            }
            "? " => {
                assert!(matches!(In::parse(text), In::Unknown(_)), "`{text}`");
                assert!(matches!(Out::parse(text), Out::Unknown(_)), "`{text}`");
                continue;
            }
            other => panic!("bad direction {other:?} in `{line}`"),
        }
        *seen.entry(format!("{dir}{verb}")).or_default() += 1;
    }
    // The whole table of spec §10.2.
    for message in [
        "< hello",
        "< ready",
        "< ack",
        "< nack",
        "< pong",
        "< status",
        "< metric",
        "> welcome",
        "> reject",
        "> setting",
        "> settings-end",
        "> set",
        "> hold",
        "> release",
        "> ping",
        "> stop",
    ] {
        assert!(seen.contains_key(message), "no `{message}` in the corpus");
    }
    // Capabilities of a later version are ignored, not refused.
    let In::Hello { version, caps } = In::parse("hello 1 ready hold ping stop compress-zstd")
    else {
        panic!("not a hello");
    };
    assert_eq!(version, 1);
    assert!(caps.ready && caps.hold && caps.ping && caps.stop);
}

/// The corpus application, running, with one worker.
fn compat_app() -> Harness {
    let mut h = Harness::new(&read("configs/surface.toml"));
    h.start();
    h.expect_app(AppDisplay::Running);
    h
}

/// The lines pinout has sent to worker #0 so far.
fn sent(h: &Harness) -> Vec<String> {
    let id = h.slot("worker", 0).slot;
    h.effects()
        .iter()
        .filter_map(|e| match e {
            Effect::ManagedSend { slot, line } if slot.slot == id => Some(line.clone()),
            _ => None,
        })
        .collect()
}

/// verifies: X-1, X-2, MP-2, MP-3, MP-4, MP-5, MP-6, MP-8, MP-9; spec: §10.2, §10.3, §10.7
///
/// A session of a version 1 process, replayed: the process says what it
/// said in 1.0 (`<`), unknown capabilities and messages included, the
/// operator does what was done (`!`), time passes (`+`), and pinout
/// answers with exactly the lines it answered with then (`>`).
#[test]
fn a_version_1_session_gets_the_answers_of_1_0() {
    let script = read("managed/session-v1.txt");
    let mut h = compat_app();
    // One worker, played by the transcript from its next launch on.
    h.command("scale worker 1");
    h.respond.managed.hello = None;
    h.respond.managed.ready = false;
    h.respond.managed.ack = false;
    h.respond.managed.pong = false;
    let mut taken = sent(&h).len();
    let mut blessed = String::new();
    let mut last_id = 0u64;
    let mut expected: Vec<String> = Vec::new();
    let mut actual: Vec<String> = Vec::new();
    for line in script.lines() {
        if line.trim().is_empty() || line.starts_with('#') {
            blessed.push_str(line);
            blessed.push('\n');
            continue;
        }
        let (kind, text) = line.split_at(2);
        if kind == "> " {
            expected.push(text.to_owned());
            continue;
        }
        let text = text.replace('$', &last_id.to_string());
        match kind {
            "< " => {
                let slot = h.slot("worker", 0);
                h.event(Event::ManagedLine(slot, text.clone()));
            }
            "! " => h.command(&text),
            "+ " => {
                let d = pinout_core::units::parse_duration(&text).expect("a duration");
                h.advance(d);
            }
            other => panic!("bad line kind {other:?} in `{line}`"),
        }
        blessed.push_str(kind);
        blessed.push_str(&text);
        blessed.push('\n');
        let all = sent(&h);
        for answer in &all[taken..] {
            if let Out::Set { id, .. } | Out::Hold(id) | Out::Release(id) | Out::Ping(id) =
                Out::parse(answer)
            {
                last_id = id;
            }
            blessed.push_str("> ");
            blessed.push_str(answer);
            blessed.push('\n');
            actual.push(answer.clone());
        }
        taken = all.len();
    }
    if blessing() {
        std::fs::write(corpus("managed/session-v1.txt"), blessed).unwrap();
        return;
    }
    assert!(!expected.is_empty(), "the transcript has no answers");
    assert_eq!(actual, expected);
    assert_eq!(blessed, script, "the answers come at other points now");
    // The session ends with the process ready and its tap removed.
    h.expect_state("worker", 0, "ready");
}

// ------------------------------------------------------------ notifications

/// The run behind the stored notifications and documents: the corpus
/// application starts, lives for ten minutes, and worker #0 crashes once.
fn lived_in() -> Harness {
    let mut h = compat_app();
    h.advance(600 * S);
    h.crash(
        "worker",
        0,
        ExitStatus::Signal {
            signal: 11,
            core: true,
        },
    );
    h.advance(10 * S);
    h
}

fn notifications(h: &Harness) -> Vec<Vec<String>> {
    h.effects()
        .iter()
        .filter_map(|e| match e {
            Effect::Notify(n) => Some(n.fields().to_vec()),
            _ => None,
        })
        .collect()
}

/// verifies: X-1, X-2, X-4, O-7; spec: §12.7
///
/// The notification messages of a run in 1.0 are still written, field
/// for field and in the same order; a later version may add messages
/// between them.
#[test]
fn the_notifications_of_1_0_are_still_published() {
    let mut h = lived_in();
    h.signal(Sig::Term);
    h.advance(60 * S);
    assert_eq!(h.exit_code(), Some(0));
    let now = notifications(&h);
    if blessing() {
        let text = now
            .iter()
            .map(|m| serde_json::to_string(m).unwrap())
            .collect::<Vec<_>>()
            .join(",\n  ");
        std::fs::write(
            corpus("notifications/messages.json"),
            format!("[\n  {text}\n]\n"),
        )
        .unwrap();
        return;
    }
    let stored: Vec<Vec<String>> =
        serde_json::from_str(&read("notifications/messages.json")).unwrap();
    assert!(stored.len() > 10);
    for m in stored.iter().chain(&now) {
        // `["1", event, stage, group, index, pid, detail]`
        assert_eq!(m.len(), 7, "{m:?}");
        assert_eq!(m[0], NOTIFICATION_VERSION);
        assert_eq!(m[0], "1");
        assert!(EVENTS.contains(&m[1].as_str()), "{m:?}");
    }
    // Every event name of 1.0 still exists.
    for name in [
        "started",
        "ready",
        "exited",
        "backoff",
        "failed",
        "stopped",
        "stage-started",
        "stage-stopped",
        "app-state",
        "degraded",
        "recovered",
    ] {
        assert!(EVENTS.contains(&name), "event `{name}` is gone");
    }
    // The stored messages are a subsequence of today's.
    let mut rest = now.iter();
    for m in &stored {
        assert!(
            rest.any(|n| n == m),
            "{m:?} is no longer published (or not in this order); now:\n{now:#?}"
        );
    }
}

// ---------------------------------------------------------------- documents

fn runtime_input() -> RuntimeInput {
    let sample = |at_ms, count| ObjectSample {
        at_ms,
        count: Some(count),
        idle_ms: Some(3),
        head_age_ms: Some(40),
        size_bytes: None,
    };
    RuntimeInput {
        notifications_dropped: 2,
        objects: vec![
            ObjectInput {
                logical: "out_q".into(),
                latest: sample(2000, 12),
                history: vec![sample(1000, 7), sample(2000, 12)],
            },
            ObjectInput {
                logical: "board".into(),
                latest: sample(2000, 5),
                history: vec![sample(1000, 5), sample(2000, 5)],
            },
        ],
        slots: vec![SlotInput {
            group: "worker".into(),
            index: 1,
            metrics: BTreeMap::from([
                ("rss_kb".to_owned(), serde_json::json!(51200)),
                ("cpu_ms".to_owned(), serde_json::json!(1250)),
            ]),
            ..SlotInput::default()
        }],
        ..RuntimeInput::default()
    }
}

/// The shapes of an array's elements, merged into one value.
fn merged(items: &[Value]) -> Value {
    let mut out = Value::Null;
    for item in items {
        merge(&mut out, item);
    }
    out
}

fn merge(into: &mut Value, from: &Value) {
    match (into, from) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                merge(a.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (Value::Array(a), Value::Array(b)) => a.extend(b.iter().cloned()),
        (into @ Value::Null, from) => *into = from.clone(),
        _ => {}
    }
}

const fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// What `stored` has that `now` lacks: keys that are gone and values
/// whose type changed. Keys only `now` has are additions, and fine. The
/// elements of an array are compared by shape, not by position.
fn removals(stored: &Value, now: &Value, path: &str, out: &mut Vec<String>) {
    match (stored, now) {
        (Value::Null, _) | (_, Value::Null) => {}
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in a {
                match b.get(k) {
                    Some(n) => removals(v, n, &format!("{path}.{k}"), out),
                    None => out.push(format!("{path}.{k}: removed")),
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            if b.is_empty() && !a.is_empty() {
                out.push(format!("{path}[]: empty now"));
                return;
            }
            removals(&merged(a), &merged(b), &format!("{path}[]"), out);
        }
        (a, b) if kind(a) != kind(b) => {
            out.push(format!("{path}: was a {}, is a {}", kind(a), kind(b)));
        }
        _ => {}
    }
}

/// verifies: X-1, X-2, X-4, O-5, I-1; spec: §12.5
///
/// The status and describe documents of the same run still have every
/// key the documents of 1.0 had, with values of the same type, and the
/// same version number; and they are valid against today's check of
/// themselves, so a consumer written for 1.0 reads them. Today's
/// documents are valid against the strict form of today's schema, and
/// the stored ones against the published form.
#[test]
fn the_documents_still_have_everything_they_had_in_1_0() {
    let mut h = lived_in();
    // A queue tap and a changed setting, so that their parts are there.
    h.command("set worker #1 level=debug");
    h.command("tap out_q");
    let input = runtime_input();
    let docs = [
        (
            "documents/status.json",
            Document::Status,
            h.core.status(h.now(), 4242, &input).to_json(),
        ),
        (
            "documents/describe.json",
            Document::Describe,
            h.core.describe(h.now(), 4242, true, &input).to_json(),
        ),
    ];
    for (file, kind, now) in docs {
        common::assert_document_valid(kind, &now);
        if blessing() {
            let text = serde_json::to_string_pretty(&now).unwrap();
            std::fs::write(corpus(file), format!("{text}\n")).unwrap();
            continue;
        }
        let stored: Value = serde_json::from_str(&read(file)).unwrap();
        // The schema published today still accepts what 1.0 wrote.
        let published = jsonschema::validator_for(&json_schema(kind, false)).unwrap();
        let errors: Vec<String> = published
            .iter_errors(&stored)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{file}: {errors:#?}");
        assert_eq!(stored["v"], 1, "{file}");
        assert_eq!(now["v"], stored["v"], "{file}: X-4");
        assert_eq!(now["app"]["id"], "compat");
        let mut gone = Vec::new();
        removals(&stored, &now, "$", &mut gone);
        assert!(gone.is_empty(), "{file}: {gone:#?}");
        // A secret never reaches a document (P-11e).
        assert!(!read(file).contains("hunter2"), "{file}");
    }
}

/// verifies: X-2; spec: §12.5
///
/// The comparison itself: additions pass; a removed key, a changed type
/// and an emptied list are each reported.
#[test]
fn the_document_comparison_reports_removals_only() {
    let stored = serde_json::json!({
        "version": 1,
        "app": {"id": "a", "uptime_s": 3},
        "slots": [{"index": 0, "pid": 7}, {"index": 1, "pid": null, "why": "x"}],
        "taps": [{"id": 1}],
    });
    let mut same = Vec::new();
    removals(&stored, &stored, "$", &mut same);
    assert!(same.is_empty(), "{same:?}");

    let added = serde_json::json!({
        "version": 1,
        "extra": true,
        "app": {"id": "a", "uptime_s": 4, "more": []},
        "slots": [{"index": 0, "pid": 9, "why": null, "new": 1}],
        "taps": [{"id": 2, "dropped": 0}],
    });
    let mut none = Vec::new();
    removals(&stored, &added, "$", &mut none);
    assert!(none.is_empty(), "{none:?}");

    let broken = serde_json::json!({
        "version": "1",
        "app": {"id": "a"},
        "slots": [{"index": 0}],
        "taps": [],
    });
    let mut gone = Vec::new();
    removals(&stored, &broken, "$", &mut gone);
    assert_eq!(
        gone,
        [
            "$.version: was a number, is a string",
            "$.app.uptime_s: removed",
            "$.slots[].pid: removed",
            "$.slots[].why: removed",
            "$.taps[]: empty now",
        ]
    );
}
