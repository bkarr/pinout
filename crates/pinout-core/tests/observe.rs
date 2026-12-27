//! Status and describe documents, notifications, event hooks, watches,
//! and the `loglevel` and `snapshot` commands (spec §12.5, §12.7, §13.4).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

mod common;

use std::time::Duration;

use common::assert_document_valid;
use pinout_core::docschema::Document;

use pinout_core::control::Reply;
use pinout_core::event::{AppDisplay, CheckOutcome, Effect, Event, ExitStatus, Sig};
use pinout_core::model::LogLevel;
use pinout_core::status::{
    DocKind, ObjectInput, ObjectSample, ResourcesDoc, RuntimeInput, SlotInput,
};
use pinout_core::testing::{Harness, StopAnswer};
use pinout_core::{expect, expect_none};

const S: Duration = Duration::from_secs(1);

const APP: &str = r#"
[app]
id = "demo"
notify = "notes"
[app.supervise]
give_up_after = 2
[vars]
token = { literal = "hunter2-very-secret", secret = true }
base_port = 29000
[objects.query_q]
max_depth = 64
[objects.output_q]
[objects.notes]
discard = true
max_depth = 100
[objects.board]
kind = "map"
max_size = "1MiB"
when_full = "fail"
[[stage]]
name = "base"
groups = ["reader"]
[[stage]]
name = "workers"
groups = ["handler"]
[process.reader]
instances = 1
working_dir = "/srv"
exec = "/bin/reader"
args = "--out ${query_q}"
writes = ["query_q"]
[process.handler]
instances = 2
working_dir = "/srv/handler"
exec = "/bin/handler"
args = "--port ${port} --board ${board}"
reads = ["query_q"]
writes = ["output_q"]
critical = { min_ready = 1 }
[process.handler.vars]
port = { counter = { start = "${base_port}" } }
[process.handler.env]
API_TOKEN = "${token}"
MODE = "fast"
[process.probe]
tool = true
instances = 1
working_dir = "/srv"
exec = "/bin/probe"
reads = ["output_q"]
"#;

fn running(config: &str) -> Harness {
    let mut h = Harness::new(config);
    h.start();
    h.expect_app(AppDisplay::Running);
    h.mark();
    h
}

fn input() -> RuntimeInput {
    let sample = |at_ms, count| ObjectSample {
        at_ms,
        count: Some(count),
        idle_ms: Some(3),
        head_age_ms: None,
        size_bytes: None,
    };
    RuntimeInput {
        notifications_dropped: 2,
        objects: vec![ObjectInput {
            logical: "output_q".into(),
            latest: sample(2000, 12),
            history: vec![sample(1000, 7), sample(2000, 12)],
        }],
        slots: vec![SlotInput {
            group: "handler".into(),
            index: 1,
            status: Some("warming up".into()),
            resources: ResourcesDoc {
                rss_bytes: Some(52_428_800),
                ..ResourcesDoc::default()
            },
            settings: None,
        }],
        fanout_drops: Vec::new(),
        output_tap_drops: Vec::new(),
    }
}

/// A running application with some history: handler #0 crashed once.
fn lived_in() -> Harness {
    let mut h = running(APP);
    h.advance(600 * S);
    h.crash(
        "handler",
        0,
        ExitStatus::Signal {
            signal: 11,
            core: true,
        },
    );
    h.advance(10 * S);
    h
}

fn pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).unwrap()
}

/// verifies: O-5, X-4, I-3; spec: §12.5
#[test]
fn the_status_document() {
    let h = lived_in();
    let doc = h.core.status(h.now(), 48121, &input());
    assert_document_valid(Document::Status, &doc.to_json());
    insta::assert_snapshot!("status_json", pretty(&doc.to_json()));
    insta::assert_snapshot!("status_text", doc.to_text());
}

/// The copies a fan-out dropped are in both documents, and are left out
/// while there are none.
///
/// verifies: BB-7, O-5; spec: §11.5, §12.5
#[test]
fn fan_out_drops_are_shown_in_status() {
    use pinout_core::status::FanoutDrops;
    let h = lived_in();
    let none = h.core.status(h.now(), 48121, &input());
    assert!(none.to_json().get("fanout_drops").is_none());
    assert!(!none.to_text().contains("fan-out"));

    let drops = |fanout: &str, output: &str, dropped| FanoutDrops {
        fanout: fanout.into(),
        output: output.into(),
        dropped,
    };
    let with = RuntimeInput {
        fanout_drops: vec![drops("events", "slow_q", 7), drops("events", "fast_q", 0)],
        ..input()
    };
    for (kind, doc) in [
        (Document::Status, h.core.status(h.now(), 48121, &with)),
        (
            Document::Describe,
            h.core.describe(h.now(), 48121, false, &with),
        ),
    ] {
        assert_document_valid(kind, &doc.to_json());
        assert_eq!(
            doc.to_json()["fanout_drops"],
            serde_json::json!([{ "fanout": "events", "output": "slow_q", "dropped": 7 }])
        );
        assert!(
            doc.to_text()
                .contains("fan-out events: 7 copies for slow_q dropped"),
            "{}",
            doc.to_text()
        );
    }
}

/// verifies: I-3; spec: §12.3, §12.5
///
/// A map's entry count and its size are in both documents; a queue has
/// no size.
#[test]
fn a_map_is_shown_with_its_entry_count_and_size() {
    let h = running(BOARD);
    let input = RuntimeInput {
        objects: vec![ObjectInput {
            logical: "board".into(),
            latest: ObjectSample {
                at_ms: 1000,
                count: Some(5),
                idle_ms: None,
                head_age_ms: None,
                size_bytes: Some(8192),
            },
            history: Vec::new(),
        }],
        ..RuntimeInput::default()
    };
    for (kind, doc) in [
        (Document::Status, h.core.status(h.now(), 1, &input)),
        (
            Document::Describe,
            h.core.describe(h.now(), 1, false, &input),
        ),
    ] {
        let json = doc.to_json();
        assert_document_valid(kind, &json);
        let objects = json["objects"].as_array().unwrap();
        let board = objects.iter().find(|o| o["logical"] == "board").unwrap();
        assert_eq!(
            (&board["count"], &board["size_bytes"]),
            (&5.into(), &8192.into())
        );
        for other in objects.iter().filter(|o| o["kind"] == "queue") {
            assert!(other.get("size_bytes").is_none(), "{other}");
        }
        assert!(
            doc.to_text().contains(" count=5 size_bytes=8192"),
            "{}",
            doc.to_text()
        );
    }
}

/// verifies: I-1, I-2, O-5, P-11e, X-4; spec: §12.5
#[test]
fn the_describe_document() {
    let h = lived_in();
    let doc = h.core.describe(h.now(), 48121, true, &input());
    assert_document_valid(Document::Describe, &doc.to_json());
    insta::assert_snapshot!("describe_json", pretty(&doc.to_json()));
    insta::assert_snapshot!("describe_text", doc.to_text());
}

/// verifies: P-11e; spec: §12.5, §4.9
#[test]
fn secrets_never_appear_in_either_document() {
    let h = lived_in();
    for doc in [
        h.core.status(h.now(), 1, &input()),
        h.core.describe(h.now(), 1, true, &input()),
    ] {
        let (json, text) = (doc.to_json().to_string(), doc.to_text());
        assert!(!json.contains("hunter2") && !text.contains("hunter2"));
    }
    let describe = h.core.describe(h.now(), 1, false, &input()).to_json();
    let env = &describe["stages"][1]["groups"][0]["slots"][0]["env"];
    assert_eq!(env["API_TOKEN"], "***");
    assert_eq!(env["MODE"], "fast");
}

/// verifies: I-2; spec: §12.5
#[test]
fn the_graph_has_declared_edges_and_inferred_ones() {
    let h = running(APP);
    let doc = h.core.describe(h.now(), 1, false, &RuntimeInput::default());
    assert_document_valid(Document::Describe, &doc.to_json());
    let edges: Vec<String> = doc
        .graph
        .unwrap()
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect();
    assert_eq!(
        edges,
        [
            // Declared on both sides.
            r#"{"from":"reader","object":"query_q","to":"handler","declared":true}"#,
            r#"{"from":"handler","object":"output_q","to":"probe","declared":true}"#,
            // handler's arguments name the board, with no direction given.
            r#"{"object":"board","declared":false,"group":"handler"}"#,
        ]
    );
    assert!(
        h.core
            .status(h.now(), 1, &RuntimeInput::default())
            .graph
            .is_none()
    );
}

/// verifies: O-5, I-1, C-2h; spec: §8.3, §12.5
#[test]
fn status_and_describe_commands_ask_the_runtime_and_reply_with_the_document() {
    let mut h = running(APP);
    h.respond.status = Some((S, input()));
    h.command("@id=4 @reply=r status");
    let fx = expect!(h, Effect::GatherStatus { .. });
    assert!(matches!(
        fx,
        Effect::GatherStatus {
            kind: DocKind::Status,
            ..
        }
    ));
    assert!(matches!(h.replies().last().unwrap().1, Reply::Accepted));
    h.advance(2 * S);
    let (to, reply) = h.replies().pop().unwrap();
    let Reply::Document { message, data } = &reply else {
        panic!("{reply:?}");
    };
    assert!(reply.is_final());
    assert!(message.starts_with("demo (pid "));
    assert_eq!(data["v"], 1);
    assert_eq!(data["app"]["notifications_dropped"], 2);
    assert!(data.get("graph").is_none());
    assert_document_valid(Document::Status, data);
    let line: serde_json::Value = serde_json::from_str(&reply.to_json(&to)).unwrap();
    assert_eq!(line["phase"], "done");
    assert_eq!(line["ok"], true);
    assert_eq!(line["data"]["app"]["id"], "demo");

    h.command("@id=5 @reply=r describe history");
    let fx = expect!(h, Effect::GatherStatus { .. });
    assert!(matches!(
        fx,
        Effect::GatherStatus {
            kind: DocKind::Describe { history: true },
            ..
        }
    ));
    h.advance(2 * S);
    let Reply::Document { data, .. } = h.replies().pop().unwrap().1 else {
        panic!("no document");
    };
    assert!(data["graph"].is_array());
    assert_document_valid(Document::Describe, &data);
    assert_eq!(data["objects"][1]["history"].as_array().unwrap().len(), 2);

    // Without anyone to answer, nothing is gathered.
    h.mark();
    h.command("status");
    expect_none!(h, Effect::GatherStatus { .. });
}

/// verifies: O-5; spec: §12.5
#[test]
fn status_is_answered_in_every_state() {
    let mut h = Harness::new(APP);
    h.respond.ready = Some((5 * S, CheckOutcome::Ok));
    h.start();
    h.command("@reply=r status");
    let Reply::Document { data, .. } = h.replies().pop().unwrap().1 else {
        panic!("no document");
    };
    assert_document_valid(Document::Status, &data);
    assert_eq!(data["app"]["state"], "starting");
    assert_eq!(data["stages"][0]["state"], "starting");
    assert_eq!(data["stages"][1]["state"], "pending");
    assert_eq!(
        data["stages"][0]["groups"][0]["slots"][0]["state"],
        "starting"
    );
    h.advance(20 * S);
    h.respond.stop = Some((5 * S, StopAnswer::Exit(ExitStatus::Code(0))));
    h.command("shutdown");
    h.advance(S);
    h.command("@reply=r status");
    let Reply::Document { data, .. } = h.replies().pop().unwrap().1 else {
        panic!("no document");
    };
    assert_document_valid(Document::Status, &data);
    assert_eq!(data["app"]["state"], "stopping");
}

// ------------------------------------------------------------ notifications

fn notes(h: &Harness, name: &str) -> Vec<[String; 7]> {
    h.effects()
        .iter()
        .filter_map(|e| match e {
            Effect::Notify(n) if n.name == name => Some(n.fields()),
            _ => None,
        })
        .collect()
}

fn row(fields: [&str; 7]) -> [String; 7] {
    fields.map(str::to_owned)
}

const ONE: &str = r#"
[app]
id = "demo"
[app.supervise]
give_up_after = 2
[[stage]]
name = "main"
groups = ["a"]
[process.a]
instances = 1
working_dir = "/srv"
exec = "/bin/a"
"#;

/// verifies: O-7, X-4; spec: §12.7
#[test]
fn started_is_notified_with_the_pid() {
    let h = running(ONE);
    assert_eq!(
        notes(&h, "started"),
        [row(["1", "started", "main", "a", "0", "1001", ""])]
    );
}

/// verifies: O-7; spec: §12.7
#[test]
fn ready_is_notified() {
    let h = running(ONE);
    assert_eq!(
        notes(&h, "ready"),
        [row(["1", "ready", "main", "a", "0", "1001", ""])]
    );
}

/// verifies: O-7; spec: §12.7
#[test]
fn exited_is_notified_for_every_exit_with_the_status() {
    let mut h = running(ONE);
    h.crash("a", 0, ExitStatus::Code(3));
    assert_eq!(
        notes(&h, "exited"),
        [row([
            "1",
            "exited",
            "main",
            "a",
            "0",
            "1001",
            "exit status 3"
        ])]
    );
    // Also for an exit that pinout asked for.
    h.advance(10 * S);
    h.command("stop a");
    assert_eq!(notes(&h, "exited").len(), 2);
    assert_eq!(notes(&h, "exited")[1][5], "1002");
}

/// verifies: O-7, S-4; spec: §12.7
#[test]
fn backoff_is_notified() {
    let mut h = running(ONE);
    h.crash("a", 0, ExitStatus::Code(3));
    assert_eq!(
        notes(&h, "backoff"),
        [row([
            "1",
            "backoff",
            "main",
            "a",
            "0",
            "1001",
            "exit status 3"
        ])]
    );
}

/// verifies: O-7, S-4a; spec: §12.7
#[test]
fn failed_is_notified_when_an_instance_is_given_up_on() {
    let mut h = running(ONE);
    h.crash("a", 0, ExitStatus::Code(3));
    h.advance(10 * S);
    h.crash("a", 0, ExitStatus::Code(4));
    assert_eq!(
        notes(&h, "failed"),
        [row([
            "1",
            "failed",
            "main",
            "a",
            "0",
            "1002",
            "exit status 4"
        ])]
    );
}

/// verifies: O-7; spec: §12.7
#[test]
fn stopped_is_notified() {
    let mut h = running(ONE);
    h.command("stop a");
    assert_eq!(
        notes(&h, "stopped"),
        [row(["1", "stopped", "main", "a", "0", "1001", ""])]
    );
}

/// verifies: O-7, ST-2; spec: §12.7
#[test]
fn stage_started_is_notified_per_stage() {
    let h = running(APP);
    assert_eq!(
        notes(&h, "stage-started"),
        [
            row(["1", "stage-started", "base", "", "", "", ""]),
            row(["1", "stage-started", "workers", "", "", "", ""]),
        ]
    );
}

/// verifies: O-7, ST-3; spec: §12.7
#[test]
fn stage_stopped_is_notified_in_reverse_order() {
    let mut h = running(APP);
    h.command("shutdown");
    h.advance(S);
    let stages: Vec<String> = notes(&h, "stage-stopped")
        .into_iter()
        .map(|f| f[2].clone())
        .collect();
    assert_eq!(stages, ["workers", "base"]);
}

/// The states before the objects exist and after they are destroyed have
/// no queue to be written to, and are not notified.
///
/// verifies: O-7; spec: §12.7
#[test]
fn app_state_is_notified_with_the_state_as_detail() {
    let mut h = running(ONE);
    h.command("shutdown");
    h.advance(S);
    let states: Vec<String> = notes(&h, "app-state")
        .into_iter()
        .map(|f| {
            assert_eq!(f[..6], row(["1", "app-state", "", "", "", "", ""])[..6]);
            f[6].clone()
        })
        .collect();
    assert_eq!(states, ["running", "stopping"]);
}

const TWO: &str = r#"
[app]
id = "demo"
[app.supervise]
give_up_after = 1
[[stage]]
name = "main"
groups = ["a"]
[process.a]
instances = 2
working_dir = "/srv"
exec = "/bin/a"
"#;

/// verifies: O-7, S-5b; spec: §12.7
#[test]
fn degraded_is_notified() {
    let mut h = running(TWO);
    h.crash("a", 0, ExitStatus::Code(1));
    assert_eq!(
        notes(&h, "degraded"),
        [row(["1", "degraded", "", "", "", "", ""])]
    );
    assert!(notes(&h, "recovered").is_empty());
}

/// verifies: O-7, S-5b; spec: §12.7
#[test]
fn recovered_is_notified() {
    let mut h = running(TWO);
    h.crash("a", 0, ExitStatus::Code(1));
    h.command("restart a #0");
    assert_eq!(
        notes(&h, "recovered"),
        [row(["1", "recovered", "", "", "", "", ""])]
    );
}

/// verifies: O-7; spec: §12.7
#[test]
fn every_notification_is_a_known_event() {
    let mut h = running(&TWO.replace("give_up_after = 1", "give_up_after = 2"));
    h.crash("a", 0, ExitStatus::Code(1));
    h.advance(10 * S);
    h.crash("a", 0, ExitStatus::Code(1));
    h.command("restart a #0");
    h.command("stop a #1");
    h.command("shutdown");
    h.advance(S);
    let mut seen = std::collections::BTreeSet::new();
    for e in h.effects() {
        if let Effect::Notify(n) = e {
            assert!(pinout_core::model::EVENTS.contains(&n.name), "{}", n.name);
            assert_eq!(n.fields()[0], "1");
            seen.insert(n.name);
        }
    }
    assert_eq!(seen.len(), pinout_core::model::EVENTS.len(), "{seen:?}");
}

// --------------------------------------------------------------- event hooks

fn hooked(hooks: &str) -> String {
    format!("{ONE}\n{hooks}")
}

/// verifies: O-7b; spec: §12.7
#[test]
fn an_event_hook_runs_for_the_events_it_lists_with_the_event_variables() {
    let mut h = Harness::new(&hooked(
        "[[app.on_event]]\nevents = [\"exited\", \"stage-started\"]\n\
         command = \"alert ${event.name} ${event.stage} ${event.group} ${event.index} ${event.pid} '${event.detail}' ${event.coalesced}\"\n\
         timeout = \"7s\"",
    ));
    h.start();
    let fx = expect!(h, Effect::RunEventHook { .. });
    let Effect::RunEventHook {
        hook,
        command,
        timeout,
    } = fx
    else {
        unreachable!()
    };
    assert_eq!(hook, 0);
    assert_eq!(command.text, "alert stage-started main    '' 0");
    assert_eq!(timeout, 7 * S);
    h.advance(S);
    h.crash("a", 0, ExitStatus::Code(9));
    let Effect::RunEventHook { command, .. } = expect!(h, Effect::RunEventHook { .. }) else {
        unreachable!()
    };
    assert_eq!(command.text, "alert exited main a 0 1001 'exit status 9' 0");
    // Events it does not list do not run it.
    assert_eq!(h.count(|e| matches!(e, Effect::RunEventHook { .. })), 2);
}

/// verifies: O-7b; spec: §12.7
#[test]
fn a_busy_hook_counts_events_and_hands_the_count_to_its_next_run() {
    let mut h = Harness::new(&hooked(
        "[[app.on_event]]\nevents = [\"exited\", \"started\"]\ncommand = \"h ${event.name} ${event.coalesced}\"",
    ));
    h.respond.event_hook = Some(100 * S);
    h.start();
    h.advance(S);
    // The run for the first `started` is still going.
    h.crash("a", 0, ExitStatus::Code(1));
    h.advance(10 * S);
    assert_eq!(h.count(|e| matches!(e, Effect::RunEventHook { .. })), 1);
    h.advance(100 * S);
    // Coalesced so far: exited, started (the relaunch).
    h.crash("a", 0, ExitStatus::Code(0));
    let runs: Vec<String> = h
        .effects()
        .iter()
        .filter_map(|e| match e {
            Effect::RunEventHook { command, .. } => Some(command.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(runs, ["h started 0", "h exited 2"]);
}

/// verifies: O-7b; spec: §12.7
#[test]
fn hooks_are_independent_and_default_to_thirty_seconds() {
    let mut h = Harness::new(&hooked(
        "[[app.on_event]]\nevents = [\"ready\"]\ncommand = \"one\"\n\
         [[app.on_event]]\nevents = [\"ready\", \"stopped\"]\ncommand = \"two\"",
    ));
    h.respond.event_hook = None;
    h.start();
    h.command("stop a");
    let runs: Vec<(u32, String, Duration)> = h
        .effects()
        .iter()
        .filter_map(|e| match e {
            Effect::RunEventHook {
                hook,
                command,
                timeout,
            } => Some((*hook, command.text.clone(), *timeout)),
            _ => None,
        })
        .collect();
    // Hook 1 is still busy with `ready` when `stopped` comes.
    assert_eq!(
        runs,
        [(0, "one".to_owned(), 30 * S), (1, "two".to_owned(), 30 * S)]
    );
}

// ------------------------------------------------------------------- watches

fn watched(action: &str) -> String {
    format!(
        "{TWO}\n[watch.deploy]\npath = \"/opt/active\"\naction = \"{action}\"\nsettle = \"5s\"\npoll = \"2s\""
    )
}

/// verifies: H-6, H-6a; spec: §13.4
#[test]
fn a_watch_acts_once_the_path_has_been_quiet_for_the_settle_time() {
    let mut h = running(&watched("restart a"));
    assert!(h.effects().iter().any(
        |e| matches!(e, Effect::StartWatches(w) if w.len() == 1 && w[0].settle == 5 * S && w[0].poll == 2 * S)
    ));
    h.mark();
    // A deploy writes for a while: each change starts the wait again.
    for _ in 0..4 {
        h.event(Event::WatchChanged(0));
        h.advance(2 * S);
    }
    expect_none!(h, Effect::Stop { .. });
    assert!(!h.logged("command from watch:deploy"));
    h.advance(2 * S);
    expect_none!(h, Effect::Stop { .. });
    h.advance(S);
    // 5 s after the last change: one action for the whole burst.
    assert!(h.logged("command from watch:deploy: restart a"));
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 2);
    h.advance(30 * S);
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 2);
    // The next change is a new burst.
    h.event(Event::WatchChanged(0));
    h.advance(6 * S);
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 4);
}

/// verifies: H-6; spec: §13.4
#[test]
fn a_watch_can_reload_or_shut_down() {
    let mut h = running(&watched("reload a"));
    h.event(Event::WatchChanged(0));
    h.advance(6 * S);
    let _ = expect!(h, Effect::LoadConfig { .. });

    let mut h = running(&watched("shutdown"));
    h.event(Event::WatchChanged(0));
    h.advance(4 * S);
    assert_eq!(h.exit_code(), None);
    h.advance(2 * S);
    assert_eq!(h.exit_code(), Some(0));
}

/// verifies: H-6, H-6a; spec: §13.4
#[test]
fn a_watch_is_ignored_outside_running_and_for_unknown_indices() {
    let mut h = Harness::new(&watched("restart a"));
    h.respond.ready = Some((10 * S, CheckOutcome::Ok));
    h.start();
    h.event(Event::WatchChanged(0));
    h.event(Event::WatchChanged(7));
    h.advance(30 * S);
    h.expect_app(AppDisplay::Running);
    assert!(!h.logged("command from watch:deploy"));
    // Armed, then shutdown begins: the action is dropped.
    h.event(Event::WatchChanged(0));
    h.advance(S);
    h.signal(Sig::Term);
    h.advance(30 * S);
    assert!(!h.logged("command from watch:deploy"));
    assert_eq!(h.exit_code(), Some(0));
}

/// verifies: H-6a; spec: §13.4
///
/// When the settle time is over the path is looked at once more. A change
/// found then starts the wait again, and an answer that comes after a
/// newer change does nothing.
#[test]
fn a_change_since_the_last_poll_puts_the_watch_off() {
    let mut h = running(&watched("restart a"));
    let mut looks = 0;
    h.respond_with(move |e| {
        let Effect::CheckWatch { watch, epoch } = e else {
            return None;
        };
        looks += 1;
        let (watch, epoch) = (*watch, *epoch);
        Some(match looks {
            1 => vec![(S / 10, Event::WatchChanged(watch))],
            // Changed again while the answer was on its way.
            2 => vec![
                (S / 10, Event::WatchChanged(watch)),
                (S / 5, Event::WatchQuiet { watch, epoch }),
            ],
            _ => vec![(S / 10, Event::WatchQuiet { watch, epoch })],
        })
    });
    h.event(Event::WatchChanged(0));
    // Looks at 5 s, 10.1 s and 15.2 s; the action after the third.
    h.advance(15 * S);
    assert!(!h.logged("command from watch:deploy"));
    h.advance(S);
    assert!(h.logged("command from watch:deploy: restart a"));
    assert_eq!(h.count(|e| matches!(e, Effect::CheckWatch { .. })), 3);
    h.advance(30 * S);
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 2);
}

// ------------------------------------------------------- loglevel, snapshot

/// verifies: O-1f; spec: §12.1
#[test]
fn loglevel_changes_the_level_of_pinout_or_of_one_group() {
    let mut h = running(TWO);
    h.command("@reply=r loglevel debug");
    let fx = expect!(h, Effect::SetLogLevel { .. });
    assert!(matches!(
        fx,
        Effect::SetLogLevel {
            level: LogLevel::Debug,
            group: None
        }
    ));
    assert_eq!(
        h.last_done(),
        Some((true, "log level of pinout is now debug".to_owned()))
    );
    h.command("@reply=r loglevel error a");
    let fx = expect!(h, Effect::SetLogLevel { .. });
    assert!(matches!(
        fx,
        Effect::SetLogLevel { level: LogLevel::Error, group: Some(g) } if g == "a"
    ));
    h.command("@reply=r loglevel error nosuch");
    expect_none!(h, Effect::SetLogLevel { .. });
    assert_eq!(h.last_done(), Some((false, "no group `nosuch`".to_owned())));
    h.command("@reply=r loglevel loud");
    assert!(!h.last_done().unwrap().0);
}

const BOARD: &str = r#"
[app]
id = "demo"
[objects.board]
kind = "map"
snapshot = "/var/run/board.json"
[objects.plain]
kind = "map"
[objects.q]
[[stage]]
name = "main"
groups = ["a"]
[process.a]
instances = 1
working_dir = "/srv"
exec = "/bin/a"
"#;

/// verifies: BB-2; spec: §11.2
#[test]
fn snapshot_asks_the_runtime_to_write_the_map_and_reports_the_result() {
    let mut h = running(BOARD);
    h.respond.snapshot = Some((S, Ok(17)));
    h.command("@reply=r snapshot board");
    let Effect::Snapshot {
        app,
        object,
        physical,
        path,
        ..
    } = expect!(h, Effect::Snapshot { .. })
    else {
        unreachable!()
    };
    assert_eq!(
        (app.as_str(), object.as_str(), path.as_str()),
        ("demo", "board", "/var/run/board.json")
    );
    assert!(physical.contains("board"));
    assert!(matches!(h.replies().last().unwrap().1, Reply::Accepted));
    h.advance(2 * S);
    assert_eq!(
        h.last_done(),
        Some((
            true,
            "snapshot of `board`: 17 entries written to /var/run/board.json".to_owned()
        ))
    );

    // A path on the command line wins, and is all a map without one has.
    h.command("@reply=r snapshot plain /tmp/p.json");
    let Effect::Snapshot { path, .. } = expect!(h, Effect::Snapshot { .. }) else {
        unreachable!()
    };
    assert_eq!(path, "/tmp/p.json");
    h.advance(2 * S);

    h.respond.snapshot = Some((S, Err("disk full".into())));
    h.command("@reply=r snapshot board /tmp/b.json");
    h.advance(2 * S);
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok && message.ends_with("failed: disk full"), "{message}");
    assert!(h.logged("failed: disk full"));
}

/// verifies: BB-2; spec: §11.2
#[test]
fn snapshot_is_refused_for_what_cannot_be_snapshotted() {
    let mut h = running(BOARD);
    for (line, why) in [
        ("snapshot nosuch", "no object `nosuch`"),
        ("snapshot q", "only a map can be snapshotted"),
        ("snapshot plain", "has no `snapshot` path"),
    ] {
        h.command(&format!("@reply=r {line}"));
        let (ok, message) = h.last_done().unwrap();
        assert!(!ok && message.contains(why), "{line}: {message}");
    }
    expect_none!(h, Effect::Snapshot { .. });
    // An answer nobody asked for is ignored.
    h.event(Event::SnapshotDone {
        request: 99,
        result: Ok(1),
    });
}
