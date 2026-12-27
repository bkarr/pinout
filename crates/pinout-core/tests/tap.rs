//! Taps (spec §10.7, §12.6), tool groups (I-5) and group control queues
//! (I-6), run in the harness. From the first `tap` on, the harness keeps
//! the environment of `spec/tap.qnt` (writers, tee, consumer, queues),
//! lets traffic flow before every event, and checks every invariant of
//! the model after it.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

use std::time::Duration;

use pinout_core::control::{Reply, Source};
use pinout_core::event::{AppDisplay, Effect, Event, ExitStatus};
use pinout_core::managed::proto::Out;
use pinout_core::status::RuntimeInput;
use pinout_core::testing::Harness;
use pinout_core::{expect, expect_none};

const S: Duration = Duration::from_secs(1);

/// Writers `w` (managed, 2 instances) and a consumer `c` of queue `q`;
/// a map `m`; an unmanaged group `u`; a tool group `agent`.
fn config(w: &str, rest: &str) -> String {
    format!(
        r#"
[app]
id = "demo"
[app.supervise]
give_up_after = 0
[objects]
q = {{}}
q2 = {{}}
m = {{ kind = "map" }}
[[stage]]
name = "main"
groups = ["w", "c", "u"]
[process.w]
instances = 2
working_dir = "/srv"
exec = "/bin/w"
managed = true
settings = {{ output = "${{q}}", level = "info" }}
writes = ["q"]
{w}
[process.c]
instances = 1
working_dir = "/srv"
exec = "/bin/c"
args = "${{q}}"
reads = ["q"]
[process.u]
instances = 1
working_dir = "/srv"
exec = "/bin/u"
args = "${{q2}}"
writes = ["q2"]
[process.agent]
tool = true
working_dir = "/srv"
exec = "/bin/agent"
control = {{ allow = ["status", "tap", "untap", "tap-output", "untap-output"] }}
{rest}
"#
    )
}

fn running(config: &str) -> Harness {
    let mut h = Harness::new(config);
    h.start();
    h.expect_app(AppDisplay::Running);
    h.mark();
    h
}

fn tapped(config: &str) -> Harness {
    let mut h = running(config);
    h.command("@reply=r tap q");
    assert_eq!(phase(&h), Some("tapped"));
    h.mark();
    h
}

fn phase(h: &Harness) -> Option<&'static str> {
    h.core.abstract_tap("q").map(|t| t.phase)
}

/// The phase of the first tap as the status document shows it.
fn shown(h: &Harness) -> String {
    let doc = h
        .core
        .status(h.now(), 1, &RuntimeInput::default())
        .to_json();
    doc["taps"][0]["phase"].as_str().unwrap().to_owned()
}

fn physical(h: &Harness, name: &str) -> String {
    h.core
        .objects()
        .objects
        .iter()
        .find(|o| o.name == name)
        .unwrap()
        .physical
        .text
        .clone()
}

/// The lines sent to a slot since the last `mark`.
fn sent(h: &Harness, group: &str, index: u32) -> Vec<String> {
    let id = h.slot(group, index).slot;
    h.unseen()
        .iter()
        .filter_map(|e| match e {
            Effect::ManagedSend { slot, line } if slot.slot == id => Some(line.clone()),
            _ => None,
        })
        .collect()
}

/// The kinds of the lines sent to a slot since the last `mark`.
fn kinds(h: &Harness, group: &str, index: u32) -> Vec<String> {
    sent(h, group, index)
        .iter()
        .map(|l| l.split(' ').next().unwrap().to_owned())
        .collect()
}

fn last_id(h: &Harness, group: &str, index: u32) -> u64 {
    let id = h.slot(group, index).slot;
    h.effects()
        .iter()
        .rev()
        .find_map(|e| match e {
            Effect::ManagedSend { slot, line } if slot.slot == id => match Out::parse(line) {
                Out::Set { id, .. } | Out::Hold(id) | Out::Release(id) => Some(id),
                _ => None,
            },
            _ => None,
        })
        .expect("a message with an id was sent")
}

fn line(h: &mut Harness, group: &str, index: u32, text: &str) {
    let slot = h.slot(group, index);
    h.event(Event::ManagedLine(slot, text.to_owned()));
}

fn ack_last(h: &mut Harness, group: &str, index: u32) {
    let id = last_id(h, group, index);
    line(h, group, index, &format!("ack {id}"));
}

fn refused(h: &mut Harness, command: &str, reason: &str) {
    h.mark();
    h.command(&format!("@reply=r {command}"));
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok && message.contains(reason), "{command}: {message}");
    expect_none!(h, Effect::StartTap { .. });
    expect_none!(h, Effect::ManagedSend { .. });
    assert!(
        h.logs()
            .iter()
            .any(|r| r.audit && r.message.contains("rejected") && r.message.contains(reason)),
        "{command}: the rejection is in the audit log"
    );
}

fn document(h: &Harness) -> (String, serde_json::Value) {
    h.replies()
        .into_iter()
        .rev()
        .find_map(|(_, r)| match r {
            Reply::Document { message, data } => Some((message, data)),
            _ => None,
        })
        .expect("a document reply")
}

// --------------------------------------------------------------- queue taps

/// verifies: MP-9, CLI-1h, SO-5; spec: §10.7
#[test]
fn tap_creates_the_queues_and_the_tee_and_repoints_every_writer() {
    let mut h = running(&config("", ""));
    h.respond.managed.ack = false;
    h.command("@reply=r tap q");
    let Effect::StartTap {
        tap,
        tap_queue,
        copy_queue,
        to,
    } = expect!(h, Effect::StartTap { .. })
    else {
        unreachable!()
    };
    assert_eq!(to, physical(&h, "q"));
    assert!(tap_queue.physical.starts_with("pinout_rt_demo_"));
    assert_ne!(tap_queue.physical, copy_queue.physical);
    assert!(!tap_queue.discard, "the data path blocks rather than loses");
    assert!(copy_queue.discard, "a slow observer loses copies only");
    assert_eq!(phase(&h), Some("tapping"));
    // Every writer is told the new value of the setting that names q.
    for i in 0..2 {
        let id = last_id(&h, "w", i);
        assert_eq!(
            sent(&h, "w", i),
            [format!("set {id} output {}", tap_queue.physical)]
        );
    }
    // The consumer and the other groups hear nothing.
    assert_eq!(
        h.unseen()
            .iter()
            .filter(|e| matches!(e, Effect::ManagedSend { .. }))
            .count(),
        2
    );
    ack_last(&mut h, "w", 0);
    assert_eq!(phase(&h), Some("tapping"), "waits for every writer");
    assert_eq!(shown(&h), "starting");
    ack_last(&mut h, "w", 1);
    assert_eq!(phase(&h), Some("tapped"));
    let (message, data) = document(&h);
    assert!(message.contains(&copy_queue.physical));
    assert_eq!(data["id"], tap);
    assert_eq!(data["unordered"], false);
    // The tap and the changed setting are visible (I-1).
    let doc = h
        .core
        .describe(h.now(), 1, false, &RuntimeInput::default())
        .to_json();
    assert_eq!(doc["taps"][0]["of"], "q");
    assert_eq!(doc["taps"][0]["phase"], "active");
    // The reply names things as the document does.
    for member in ["id", "kind", "of", "queue", "tap_queue"] {
        assert_eq!(data[member], doc["taps"][0][member], "{member}");
    }
    assert_eq!(doc["taps"][0]["queue"], copy_queue.physical.as_str());
    let w0 = &doc["stages"][0]["groups"][0]["slots"][0];
    assert_eq!(w0["settings"]["output"], tap_queue.physical.as_str());
    h.event(Event::TeeDrops { tap, dropped: 7 });
    let doc = h
        .core
        .status(h.now(), 1, &RuntimeInput::default())
        .to_json();
    assert_eq!(doc["taps"][0]["dropped"], 7);
}

/// verifies: MP-9b; spec: §10.7
#[test]
fn untap_holds_drains_switches_releases_and_removes_the_tee() {
    let mut h = tapped(&config("", ""));
    let q = physical(&h, "q");
    h.respond.managed.ack = false;
    h.respond.tap = None;
    h.command("@reply=r untap q");
    // 1. hold every writer.
    assert_eq!(phase(&h), Some("holding"));
    assert_eq!(kinds(&h, "w", 0), ["hold"]);
    assert_eq!(kinds(&h, "w", 1), ["hold"]);
    ack_last(&mut h, "w", 0);
    expect_none!(h, Effect::AwaitTapDrained { .. });
    ack_last(&mut h, "w", 1);
    // 2. wait for the tee to have forwarded everything.
    assert_eq!(phase(&h), Some("draining"));
    let Effect::AwaitTapDrained { tap } = expect!(h, Effect::AwaitTapDrained { .. }) else {
        unreachable!()
    };
    h.mark();
    h.event(Event::TapDrained { tap });
    // 3. back to the original queue.
    assert_eq!(phase(&h), Some("switching"));
    for i in 0..2 {
        let id = last_id(&h, "w", i);
        assert_eq!(sent(&h, "w", i), [format!("set {id} output {q}")]);
        ack_last(&mut h, "w", i);
    }
    // 4. release.
    assert_eq!(phase(&h), Some("releasing"));
    h.mark();
    ack_last(&mut h, "w", 0);
    expect_none!(h, Effect::StopTap { .. });
    ack_last(&mut h, "w", 1);
    // 5. the tee and its queues go.
    let _ = expect!(h, Effect::StopTap { tap: t } if *t == tap);
    assert_eq!(phase(&h), Some("done"));
    assert!(h.last_done().is_none_or(|(_, m)| !m.contains("untap")));
    h.event(Event::TapStopped { tap });
    assert_eq!(phase(&h), None);
    assert_eq!(h.last_done(), Some((true, "untap of `q`: done".to_owned())));
    // The queue can be tapped again.
    h.respond.managed.ack = true;
    h.respond.tap = Some(Duration::ZERO);
    h.command("@reply=r tap q");
    assert_eq!(phase(&h), Some("tapped"));
}

/// verifies: MP-9, MP-9b; spec: §10.7
#[test]
fn traffic_flows_in_order_through_a_whole_tap_and_untap() {
    let mut h = running(&config("", ""));
    h.respond.managed.delay = Duration::from_millis(30);
    h.respond.tap = Some(Duration::from_millis(70));
    h.command("tap q");
    for _ in 0..50 {
        h.advance(Duration::from_millis(10));
    }
    assert_eq!(phase(&h), Some("tapped"));
    h.command("untap q");
    for _ in 0..80 {
        h.advance(Duration::from_millis(10));
    }
    assert_eq!(phase(&h), None);
    let env = h.tap_env.as_ref().unwrap();
    assert!(!env.reorder_allowed);
    assert!(env.delivered.len() >= 10, "traffic flowed");
    assert!(!env.copy_q.is_empty(), "and was copied");
    assert!(env.tap_empty());
}

/// verifies: MP-9a; spec: §10.7
#[test]
fn tap_is_refused_when_the_writers_cannot_be_repointed() {
    let mut h = running(&config("", ""));
    refused(&mut h, "tap nosuch", "no object `nosuch`");
    refused(&mut h, "tap m", "`m` is a map, not a queue");
    // q2 is written by the unmanaged group `u`.
    refused(&mut h, "tap q2", "writer group `u` is not managed");
    refused(&mut h, "untap q", "`q` is not tapped");
    h.command("tap q");
    refused(&mut h, "tap q", "`q` is already tapped");
    // A setting a tap controls cannot be changed under it.
    refused(
        &mut h,
        "set w output=elsewhere",
        "switched by the tap on `q`",
    );
    h.mark();
    h.command("@reply=r set w level=debug");
    assert_eq!(h.last_done(), Some((true, "set: 2 applied".to_owned())));
}

/// verifies: MP-9a, I-2; spec: §10.7
#[test]
fn tap_is_refused_without_declared_writers_or_a_setting_that_names_the_queue() {
    let cfg = config("", "").replace("writes = [\"q\"]", "");
    let mut h = running(&cfg);
    refused(&mut h, "tap q", "no group declares `q` in `writes`");
    let cfg = config("", "").replace("output = \"${q}\", ", "");
    let mut h = running(&cfg);
    refused(
        &mut h,
        "tap q",
        "writer group `w` has no setting that refers to `q`",
    );
}

/// verifies: MP-9a; spec: §10.7
#[test]
fn a_setting_that_names_the_queue_through_a_variable_counts() {
    let cfg = config("", "[vars]\ndest = \"${q}\"\n")
        .replace("output = \"${q}\"", "output = \"to:${dest}\"");
    let mut h = running(&cfg);
    h.command("@reply=r tap q");
    assert_eq!(phase(&h), Some("tapped"));
    let t = h.core.abstract_tap("q").unwrap();
    // The setting becomes the tap queue's name, as spec §10.7 step 4 has it.
    assert!(
        h.effects().iter().any(|e| matches!(e, Effect::ManagedSend { line, .. } if line.ends_with(&format!(" output {}", t.tap_queue))))
    );
}

/// verifies: MP-9a, MP-9c; spec: §10.7
#[test]
fn a_writer_without_hold_needs_unordered() {
    let mut h = Harness::new(&config("", ""));
    h.respond.managed.hello = Some("hello 1 ready".to_owned());
    h.start();
    refused(&mut h, "tap q", "does not support `hold`");
    h.mark();
    h.command("@reply=r tap q unordered");
    assert_eq!(phase(&h), Some("tapped"));
    assert_eq!(document(&h).1["unordered"], true);
    // Its untap never holds, asked for or not.
    h.mark();
    h.command("@reply=r untap q");
    assert_eq!(kinds(&h, "w", 0), ["set"]);
    assert_eq!(h.last_done(), Some((true, "untap of `q`: done".to_owned())));
}

/// verifies: MP-9c; spec: §10.7
#[test]
fn an_unordered_untap_switches_first_and_drains_after() {
    let mut h = tapped(&config("", ""));
    let q = physical(&h, "q");
    h.respond.tap = None;
    h.command("@reply=r untap q unordered");
    for i in 0..2 {
        let lines = sent(&h, "w", i);
        assert_eq!(lines.len(), 1, "no hold, no release: {lines:?}");
        assert!(lines[0].ends_with(&format!("output {q}")));
    }
    assert_eq!(phase(&h), Some("draining_after"));
    let Effect::AwaitTapDrained { tap } = expect!(h, Effect::AwaitTapDrained { .. }) else {
        unreachable!()
    };
    h.event(Event::TapDrained { tap });
    let _ = expect!(h, Effect::StopTap { .. });
    h.event(Event::TapStopped { tap });
    assert_eq!(h.last_done(), Some((true, "untap of `q`: done".to_owned())));
    assert!(h.tap_env.as_ref().unwrap().reorder_allowed);
}

/// verifies: MP-9, MP-4; spec: §10.3, §10.7
#[test]
fn a_writer_restarted_while_tapped_is_launched_pointing_at_the_tap_queue() {
    let mut h = tapped(&config("", ""));
    let t = h.core.abstract_tap("q").unwrap();
    h.crash("w", 0, ExitStatus::Code(1));
    h.advance(5 * S);
    h.expect_state("w", 0, "ready");
    assert!(sent(&h, "w", 0).contains(&format!("setting output {}", t.tap_queue)));
    // And after the untap, at the original again.
    h.command("untap q");
    h.mark();
    h.command("restart w #1");
    assert!(sent(&h, "w", 1).contains(&format!("setting output {}", physical(&h, "q"))));
}

/// verifies: MP-9b; spec: §10.3, §10.7
#[test]
fn a_writer_that_dies_mid_untap_does_not_stall_it_and_comes_back_held() {
    let mut h = tapped(&config("", ""));
    let t = h.core.abstract_tap("q").unwrap();
    h.respond.managed.ack = false;
    h.respond.tap = None;
    h.command("@reply=r untap q");
    ack_last(&mut h, "w", 1);
    assert_eq!(phase(&h), Some("holding"));
    // w #0 dies with the hold unanswered: the message is complete, since
    // its next launch gets the desired state.
    h.mark();
    h.crash("w", 0, ExitStatus::Code(1));
    assert_eq!(phase(&h), Some("draining"));
    h.advance(5 * S);
    h.expect_state("w", 0, "ready");
    let lines = sent(&h, "w", 0);
    assert!(lines.contains(&format!("setting output {}", t.tap_queue)));
    assert!(lines.contains(&"hold 0".to_owned()), "{lines:?}");
    // The rest of the untap, with a writer that dies in every step.
    h.event(Event::TapDrained { tap: t.id });
    assert_eq!(phase(&h), Some("switching"));
    h.crash("w", 1, ExitStatus::Code(1));
    ack_last(&mut h, "w", 0);
    assert_eq!(phase(&h), Some("releasing"));
    h.mark();
    h.advance(5 * S);
    let lines = sent(&h, "w", 1);
    assert!(lines.contains(&format!("setting output {}", physical(&h, "q"))));
    assert!(!lines.contains(&"hold 0".to_owned()), "released: {lines:?}");
    ack_last(&mut h, "w", 0);
    assert_eq!(phase(&h), Some("done"));
    h.event(Event::TapStopped { tap: t.id });
    assert_eq!(h.last_done(), Some((true, "untap of `q`: done".to_owned())));
    let env = h.tap_env.as_ref().unwrap();
    assert!(env.writers.values().all(|w| !w.held && !w.target_tap));
}

/// verifies: MP-9; spec: §10.7
#[test]
fn an_instance_added_while_tapped_starts_at_the_tap_queue() {
    let mut h = tapped(&config("max_instances = 4", ""));
    let t = h.core.abstract_tap("q").unwrap();
    h.command("scale w 3");
    h.expect_state("w", 2, "ready");
    assert!(sent(&h, "w", 2).contains(&format!("setting output {}", t.tap_queue)));
    h.command("@reply=r untap q");
    assert_eq!(h.last_done(), Some((true, "untap of `q`: done".to_owned())));
    assert!(
        h.tap_env
            .as_ref()
            .unwrap()
            .writers
            .values()
            .all(|w| !w.held && !w.target_tap)
    );
}

/// verifies: MP-9a; spec: §10.7 step 4
#[test]
fn a_writer_that_refuses_the_tap_fails_it_and_the_others_are_reverted() {
    let mut h = running(&config("", ""));
    let q = physical(&h, "q");
    h.respond.managed.ack = false;
    h.command("@reply=r tap q");
    ack_last(&mut h, "w", 0);
    h.mark();
    let id = last_id(&h, "w", 1);
    line(&mut h, "w", 1, &format!("nack {id} cannot reopen"));
    // The writer that switched is switched back; the one that refused
    // never left.
    assert!(sent(&h, "w", 0)[0].ends_with(&format!("output {q}")));
    assert!(sent(&h, "w", 1).is_empty());
    ack_last(&mut h, "w", 0);
    // The tee forwards what reached the tap queue, then goes.
    h.advance(S);
    assert_eq!(phase(&h), None);
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok);
    assert_eq!(
        message,
        "tap of `q` failed and was reverted: w#1 refused `set`: cannot reopen"
    );
    let env = h.tap_env.as_ref().unwrap();
    assert!(env.writers.values().all(|w| !w.target_tap) && env.tap_empty());
}

/// verifies: MP-9a; spec: §10.3, §10.7
#[test]
fn a_writer_that_does_not_answer_the_tap_fails_it_after_10_s() {
    let mut h = running(&config("", ""));
    h.respond.managed.ack = false;
    h.command("@reply=r tap q");
    ack_last(&mut h, "w", 0);
    h.advance(9 * S);
    assert_eq!(phase(&h), Some("tapping"));
    h.respond.managed.ack = true;
    h.advance(2 * S);
    assert_eq!(phase(&h), None);
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok && message.contains("w#1 refused `set`: no answer within 10 s"));
}

/// verifies: MP-9b; spec: §10.7
#[test]
fn a_refused_untap_step_suspends_the_untap_until_it_is_asked_again() {
    let mut h = tapped(&config("", ""));
    h.respond.managed.ack = false;
    h.command("@reply=r untap q");
    ack_last(&mut h, "w", 0);
    let id = last_id(&h, "w", 1);
    line(&mut h, "w", 1, &format!("nack {id} busy"));
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok && message.starts_with("untap of `q` suspended: w#1 refused `hold`: busy"));
    // Nothing was undone: the data path stays whole, the tee runs on.
    assert_eq!(phase(&h), Some("holding"));
    assert_eq!(shown(&h), "ending");
    assert!(h.core.abstract_tap("q").unwrap().suspended);
    h.advance(60 * S);
    assert_eq!(phase(&h), Some("holding"));
    refused(&mut h, "tap q", "already tapped");
    // Asked again, only the writer that refused is asked again.
    h.respond.managed.ack = true;
    h.mark();
    h.command("@reply=r untap q");
    assert_eq!(h.last_done(), Some((true, "untap of `q`: done".to_owned())));
    assert_eq!(phase(&h), None);
}

/// verifies: MP-9b; spec: §10.7
#[test]
fn a_suspended_untap_goes_on_when_the_writer_restarts() {
    let mut h = tapped(&config("", ""));
    h.respond.managed.ack = false;
    h.command("@reply=r untap q");
    ack_last(&mut h, "w", 0);
    h.advance(11 * S); // w #1 never answers
    assert!(h.core.abstract_tap("q").unwrap().suspended);
    h.respond.managed.ack = true;
    h.command("restart w #1");
    assert_eq!(phase(&h), None);
    assert!(h.logged("tap 1 on `q` removed"));
}

/// verifies: MP-9b; spec: §10.7
#[test]
fn a_second_untap_or_one_during_the_setup_is_refused() {
    let mut h = running(&config("", ""));
    h.respond.tap = None;
    h.command("tap q");
    refused(&mut h, "untap q", "still being set up");
    let Effect::StartTap { tap, .. } = h
        .effects()
        .iter()
        .find(|e| matches!(e, Effect::StartTap { .. }))
        .cloned()
        .unwrap()
    else {
        unreachable!()
    };
    h.event(Event::TapStarted {
        tap,
        result: Ok(()),
    });
    h.command("untap q");
    assert_eq!(phase(&h), Some("draining"));
    refused(&mut h, "untap q", "already in progress");
}

/// verifies: MP-9; spec: §10.7
#[test]
fn a_tap_whose_queues_or_tee_cannot_be_made_fails() {
    let mut h = running(&config("", ""));
    h.respond.tap = None;
    h.command("@reply=r tap q");
    let Effect::StartTap { tap, .. } = expect!(h, Effect::StartTap { .. }) else {
        unreachable!()
    };
    h.event(Event::TapStarted {
        tap,
        result: Err("no space left".to_owned()),
    });
    assert_eq!(
        h.last_done(),
        Some((false, "tap of `q` failed: no space left".to_owned()))
    );
    expect_none!(h, Effect::ManagedSend { .. });
    assert_eq!(phase(&h), None);
    assert!(h.tap_env.is_none() || h.core.abstract_tap("q").is_none());
}

/// verifies: MP-9; spec: §10.7
#[test]
fn a_tapped_writer_that_loses_its_channel_is_restarted() {
    let mut h = tapped(&config("", ""));
    let t = h.core.abstract_tap("q").unwrap();
    let slot = h.slot("w", 0);
    h.event(Event::ManagedClosed(slot));
    assert!(h.logged("a tap controls this instance: restarting it"));
    h.expect_state("w", 0, "ready");
    assert_ne!(h.slot("w", 0), slot);
    assert!(sent(&h, "w", 0).contains(&format!("setting output {}", t.tap_queue)));
}

/// verifies: MP-9, SO-5, P-9; spec: §10.7, §8.6
#[test]
fn shutdown_ends_a_tap_after_the_stages_have_stopped() {
    let mut h = tapped(&config("", ""));
    h.command("shutdown");
    assert_eq!(h.exit_code(), Some(0));
    let order: Vec<&'static str> = h
        .unseen()
        .iter()
        .filter_map(|e| match e {
            Effect::Stop { .. } => Some("stop"),
            Effect::StopTap { .. } => Some("stop-tap"),
            Effect::DestroyObjects => Some("destroy"),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        ["stop", "stop", "stop", "stop", "stop-tap", "destroy"]
    );
    // No writer is re-pointed on the way down.
    expect_none!(h, Effect::ManagedSend { line, .. } if line.starts_with("set ") || line.starts_with("hold "));
}

/// verifies: MP-9b, C-3c; spec: §10.7, §8.6
#[test]
fn shutdown_during_an_untap_answers_the_command_and_waits_for_the_tee() {
    let mut h = tapped(&config("", ""));
    h.respond.managed.ack = false;
    h.respond.tap = None;
    h.command("@reply=r untap q");
    assert_eq!(phase(&h), Some("holding"));
    h.command("shutdown");
    assert_eq!(
        h.last_done(),
        Some((false, "untap: dropped: shutdown".to_owned()))
    );
    // The objects are destroyed only once the tee has stopped.
    let Effect::StopTap { tap } = expect!(h, Effect::StopTap { .. }) else {
        unreachable!()
    };
    expect_none!(h, Effect::DestroyObjects);
    assert_eq!(h.exit_code(), None);
    h.advance(15 * S); // late acknowledgement timers change nothing
    h.event(Event::TapDrained { tap });
    expect_none!(h, Effect::DestroyObjects);
    h.event(Event::TapStopped { tap });
    let _ = expect!(h, Effect::DestroyObjects);
    assert_eq!(h.exit_code(), Some(0));
}

/// verifies: MP-9, C-3c; spec: §10.7, §8.6
#[test]
fn shutdown_while_a_tap_is_being_set_up_ends_it() {
    let mut h = running(&config("", ""));
    h.respond.tap = None;
    h.command("@reply=r tap q");
    let Effect::StartTap { tap, .. } = expect!(h, Effect::StartTap { .. }) else {
        unreachable!()
    };
    h.command("shutdown");
    assert_eq!(
        h.last_done(),
        Some((false, "tap: dropped: shutdown".to_owned()))
    );
    expect_none!(h, Effect::DestroyObjects);
    // The runtime answers the start it was asked for; the tap is then
    // taken down without ever being used.
    h.event(Event::TapStarted {
        tap,
        result: Ok(()),
    });
    expect_none!(h, Effect::ManagedSend { line, .. } if line.starts_with("set "));
    let _ = expect!(h, Effect::StopTap { .. });
    h.event(Event::TapStopped { tap });
    let _ = expect!(h, Effect::DestroyObjects);
    assert_eq!(h.exit_code(), Some(0));
}

/// A runtime that never reports the tee gone cannot hold the shutdown
/// up: after `TAP_STOP_TIMEOUT` the tap is given up and the objects go.
///
/// verifies: MP-9, SO-5, NF-6; spec: §10.7, §6.3
#[test]
fn shutdown_does_not_wait_for_ever_for_a_tap_to_stop() {
    use pinout_core::managed::tap::TAP_STOP_TIMEOUT;
    let mut h = tapped(&config("", ""));
    h.respond.tap = None;
    h.command("shutdown");
    let Effect::StopTap { tap } = expect!(h, Effect::StopTap { .. }) else {
        unreachable!()
    };
    h.advance(TAP_STOP_TIMEOUT - S);
    expect_none!(h, Effect::DestroyObjects);
    assert_eq!(h.exit_code(), None);
    h.advance(S);
    let _ = expect!(h, Effect::DestroyObjects);
    assert!(h.logged("were not reported gone within 20s; giving the tap up"));
    assert_eq!(h.exit_code(), Some(0));
    // The late answer changes nothing.
    h.mark();
    h.event(Event::TapStopped { tap });
    expect_none!(h, Effect::DestroyObjects);
}

/// The same bound holds for a tap whose start is never answered.
///
/// verifies: MP-9, SO-5, NF-6; spec: §10.7, §6.3
#[test]
fn shutdown_does_not_wait_for_ever_for_a_tap_to_start() {
    use pinout_core::managed::tap::TAP_STOP_TIMEOUT;
    let mut h = running(&config("", ""));
    h.respond.tap = None;
    h.command("@reply=r tap q");
    let Effect::StartTap { tap, .. } = expect!(h, Effect::StartTap { .. }) else {
        unreachable!()
    };
    h.command("shutdown");
    expect_none!(h, Effect::DestroyObjects);
    h.advance(TAP_STOP_TIMEOUT);
    let _ = expect!(h, Effect::DestroyObjects);
    assert_eq!(h.exit_code(), Some(0));
    h.mark();
    h.event(Event::TapStarted {
        tap,
        result: Ok(()),
    });
    expect_none!(h, Effect::StopTap { .. });
}

/// An `untap` whose last step the runtime never answers is answered as
/// failed, and the queue can be tapped again.
///
/// verifies: MP-9, CLI-1h; spec: §10.7
#[test]
fn an_untap_does_not_wait_for_ever_for_the_tee_to_stop() {
    use pinout_core::managed::tap::TAP_STOP_TIMEOUT;
    let mut h = tapped(&config("", ""));
    h.respond.tap = None;
    h.command("@reply=r untap q");
    let Effect::AwaitTapDrained { tap } = expect!(h, Effect::AwaitTapDrained { .. }) else {
        unreachable!()
    };
    h.event(Event::TapDrained { tap });
    let _ = expect!(h, Effect::StopTap { .. });
    assert_eq!(phase(&h), Some("done"));
    h.advance(TAP_STOP_TIMEOUT - S);
    assert_eq!(phase(&h), Some("done"));
    h.advance(S);
    let (ok, message) = h.last_done().unwrap();
    assert!(
        !ok && message.contains("the tee was not reported stopped"),
        "{message}"
    );
    assert_eq!(phase(&h), None);
    h.respond.tap = Some(Duration::ZERO);
    h.command("@reply=r tap q");
    assert_eq!(phase(&h), Some("tapped"));
}

/// A writer that comes up under an ordered tap without `hold` could not
/// be held for the untap's drain: it is rejected at `hello` until the
/// tap is gone. An unordered tap takes it.
///
/// verifies: MP-9a, MP-9, MP-9c; spec: §10.7
#[test]
fn a_writer_without_hold_cannot_join_an_ordered_tap() {
    let mut h = tapped(&config("", ""));
    h.respond.managed.hello = Some("hello 1 ready".to_owned());
    h.crash("w", 0, ExitStatus::Code(1));
    h.advance(5 * S);
    let rejected = sent(&h, "w", 0);
    assert!(
        rejected.iter().any(|l| l.starts_with("reject ")
            && l.contains("an ordered tap of `q` is in place")
            && l.contains("`hold`")),
        "{rejected:?}"
    );
    assert!(!rejected.iter().any(|l| l.starts_with("welcome")));
    assert_ne!(h.state("w", 0), "ready");
    // The untap does not wait for it, and afterwards it is welcome.
    h.command("@reply=r untap q");
    assert_eq!(h.last_done(), Some((true, "untap of `q`: done".to_owned())));
    h.mark();
    h.advance(10 * S);
    h.expect_state("w", 0, "ready");
    assert!(sent(&h, "w", 0).contains(&format!("setting output {}", physical(&h, "q"))));

    // Under an unordered tap it is accepted, pointing at the tap queue.
    h.command("@reply=r tap q unordered");
    let t = h.core.abstract_tap("q").unwrap();
    h.mark();
    h.crash("w", 1, ExitStatus::Code(1));
    h.advance(5 * S);
    h.expect_state("w", 1, "ready");
    assert!(sent(&h, "w", 1).contains(&format!("setting output {}", t.tap_queue)));
}

/// verifies: MP-9; spec: §9, §10.7
#[test]
fn a_reload_that_restarts_the_writers_keeps_them_on_the_tap_queue() {
    let cfg = config("", "");
    let mut h = tapped(&cfg);
    let t = h.core.abstract_tap("q").unwrap();
    h.reload(&cfg.replace("level = \"info\"", "level = \"debug\""));
    h.advance(5 * S);
    h.expect_state("w", 0, "ready");
    let lines = sent(&h, "w", 0);
    assert!(lines.contains(&"setting level debug".to_owned()));
    assert!(lines.contains(&format!("setting output {}", t.tap_queue)));
    h.command("@reply=r untap q");
    assert_eq!(h.last_done(), Some((true, "untap of `q`: done".to_owned())));
}

// -------------------------------------------------------------- output taps

/// verifies: I-4, O-5; spec: §12.6, §12.5
///
/// The lines an output tap dropped, as the runtime counts them, are in
/// the status document beside the other drop counts.
#[test]
fn the_status_document_shows_what_an_output_tap_dropped() {
    use pinout_core::status::OutputTapDrops;
    let mut h = running(&config("", ""));
    h.command("@reply=r tap-output w");
    let Effect::StartOutputTap { tap, .. } = expect!(h, Effect::StartOutputTap { .. }) else {
        unreachable!()
    };
    let input = RuntimeInput {
        output_tap_drops: vec![
            OutputTapDrops { tap, dropped: 41 },
            OutputTapDrops {
                tap: tap + 100,
                dropped: 9,
            },
        ],
        ..RuntimeInput::default()
    };
    let doc = h.core.status(h.now(), 1, &input);
    let json = doc.to_json();
    assert_eq!(json["taps"].as_array().unwrap().len(), 1, "{json}");
    assert_eq!(json["taps"][0]["kind"], "output");
    assert_eq!(json["taps"][0]["dropped"], 41);
    let text = doc.to_text();
    assert!(
        text.contains(&format!("tap {tap} (output of w): active, on "))
            && text.contains(", 41 dropped"),
        "{text}"
    );
}

/// verifies: I-4, CLI-1h; spec: §12.6
#[test]
fn tap_output_copies_the_lines_of_the_selected_instances_to_a_queue() {
    let mut h = running(&config("", ""));
    h.command("@reply=r tap-output w");
    let Effect::StartOutputTap { tap, queue, slots } = expect!(h, Effect::StartOutputTap { .. })
    else {
        unreachable!()
    };
    assert!(queue.discard, "a slow reader loses lines, never blocks");
    assert!(queue.physical.starts_with("pinout_rt_demo_"));
    let who: Vec<(String, u32)> = slots.iter().map(|s| (s.group.clone(), s.index)).collect();
    assert_eq!(who, [("w".to_owned(), 0), ("w".to_owned(), 1)]);
    let (message, data) = document(&h);
    assert!(message.contains(&queue.physical));
    assert_eq!(data["id"], tap);
    assert_eq!(data["queue"], queue.physical.as_str());
    let doc = h
        .core
        .status(h.now(), 1, &RuntimeInput::default())
        .to_json();
    assert_eq!(doc["taps"][0]["kind"], "output");
    assert_eq!(doc["taps"][0]["phase"], "active");
    assert!(doc["taps"][0].get("dropped").is_none(), "not known: {doc}");
    let (_, data) = document(&h);
    for member in ["id", "kind", "of", "queue"] {
        assert_eq!(data[member], doc["taps"][0][member], "{member}");
    }
    // A second one, of one instance, is independent.
    h.command("@reply=r tap-output u #0");
    let Effect::StartOutputTap { tap: second, .. } = expect!(h, Effect::StartOutputTap { .. })
    else {
        unreachable!()
    };
    assert_ne!(second, tap);
    let doc = h
        .core
        .status(h.now(), 1, &RuntimeInput::default())
        .to_json();
    assert_eq!(doc["taps"][1]["of"], "u#0");
    h.command(&format!("@reply=r untap-output {tap}"));
    let _ = expect!(h, Effect::StopOutputTap { tap: t } if *t == tap);
    assert_eq!(
        h.last_done(),
        Some((true, format!("output tap {tap} removed")))
    );
    refused(&mut h, &format!("untap-output {tap}"), "no output tap");
    refused(&mut h, "tap-output nosuch", "no group `nosuch`");
    // Shutdown removes what is left, before the objects.
    h.mark();
    h.command("shutdown");
    let _ = expect!(h, Effect::StopOutputTap { tap: t } if *t == second);
    let _ = expect!(h, Effect::DestroyObjects);
}

/// verifies: I-4; spec: §12.6
#[test]
fn an_output_tap_that_cannot_be_made_fails() {
    let mut h = running(&config("", ""));
    h.respond.tap = None;
    h.command("@reply=r tap-output *");
    let Effect::StartOutputTap { tap, slots, .. } = expect!(h, Effect::StartOutputTap { .. })
    else {
        unreachable!()
    };
    assert_eq!(slots.len(), 4, "`*` leaves the tool group out");
    h.event(Event::OutputTapStarted {
        tap,
        result: Err("no space left".to_owned()),
    });
    assert_eq!(
        h.last_done(),
        Some((false, "output tap failed: no space left".to_owned()))
    );
    refused(&mut h, &format!("untap-output {tap}"), "no output tap");
}

// ------------------------------------------------ tool groups, group queues

/// verifies: I-5; spec: §3.6, §6.3
#[test]
fn a_tool_group_has_no_instances_by_default_and_is_started_on_demand() {
    let mut h = running(&config("", ""));
    assert!(h.core.slot_view("agent", 0).is_none());
    h.command("@reply=r scale agent 1");
    h.expect_state("agent", 0, "ready");
    // Restart policy `never` by default: an exit is final, and a failed
    // tool does not make the application degraded.
    h.crash("agent", 0, ExitStatus::Code(0));
    h.advance(60 * S);
    h.expect_state("agent", 0, "exited");
    h.command("start agent");
    h.expect_state("agent", 0, "ready");
    h.crash("agent", 0, ExitStatus::Code(1));
    h.advance(60 * S);
    h.expect_state("agent", 0, "failed");
    h.expect_app(AppDisplay::Running);
    assert!(!h.logged("application is degraded"));
}

/// verifies: I-5; spec: §3.6
#[test]
fn a_tool_group_cannot_be_critical() {
    let cfg = config("", "").replace("tool = true", "tool = true\ncritical = true");
    let host = pinout_core::testing::host();
    let outcome = pinout_core::validate::validate(
        &pinout_core::validate::Input {
            config_name: "test.toml",
            config_text: &cfg,
            cli_vars: &[],
            options: pinout_core::validate::Options::default(),
            overlay: None,
        },
        &host,
    );
    assert!(outcome.diags.has_errors());
    assert!(
        outcome
            .diags
            .render_plain(&outcome.sources)
            .contains("a tool group cannot be critical")
    );
}

fn from_group(h: &mut Harness, group: &str, line: &str) {
    let req = pinout_core::control::parse::parse(line.as_bytes(), &Source::Group(group.to_owned()));
    h.event(Event::Command(req));
}

/// verifies: I-6, C-2d; spec: §8.1, §8.5
#[test]
fn a_group_control_queue_accepts_only_the_allowed_commands() {
    let mut h = running(&config("", ""));
    // The queue exists and the group can find it.
    let queues = &h.core.objects().group_controls;
    assert_eq!(queues.len(), 1);
    assert_eq!(queues[0].0, "agent");
    from_group(&mut h, "agent", "@reply=r tap q");
    assert_eq!(phase(&h), Some("tapped"));

    assert!(
        h.logs()
            .iter()
            .any(|r| r.audit && r.message == "command from group:agent: @reply=r tap q")
    );
    from_group(&mut h, "agent", "@reply=r tap-output w");
    let _ = expect!(h, Effect::StartOutputTap { .. });
    for (line, verb) in [
        ("@reply=r stop w", "stop"),
        ("@reply=r shutdown", "shutdown"),
        ("@reply=r set w level=debug", "set"),
        ("@reply=r reload", "reload"),
    ] {
        h.mark();
        from_group(&mut h, "agent", line);
        assert_eq!(
            h.last_done(),
            Some((false, format!("group `agent` may not send `{verb}`")))
        );
        assert!(h.logs().iter().any(|r| r.audit
            && r.message.contains("rejected")
            && r.message.contains(&format!("may not send `{verb}`"))));
        expect_none!(h, Effect::Stop { .. });
        expect_none!(h, Effect::ManagedSend { .. });
    }
    h.expect_app(AppDisplay::Running);
    // A group without `control` may send nothing.
    from_group(&mut h, "u", "@reply=r status");
    assert_eq!(
        h.last_done(),
        Some((false, "group `u` may not send `status`".to_owned()))
    );
}

/// verifies: I-7; spec: §8.5, §8.8
#[test]
fn approve_and_deny_of_an_unknown_id_are_refused() {
    let mut h = running(&config("", ""));
    for verb in ["approve", "deny"] {
        h.command(&format!("@reply=r {verb} 1"));
        let (ok, message) = h.last_done().unwrap();
        assert!(
            !ok && message == "no command 1 is held for approval",
            "{message}"
        );
    }
}
