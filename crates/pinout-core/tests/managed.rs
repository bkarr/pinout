//! Managed processes (spec §10), run in the harness: the handshake,
//! settings, self-reported readiness, the stop request, liveness, status
//! and metrics. Every invariant is checked after every event.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

use std::time::Duration;

use pinout_core::control::Reply;
use pinout_core::event::{AppDisplay, CheckOutcome, Effect, Event, ExitStatus, SlotRef};
use pinout_core::managed::proto::Out;
use pinout_core::plan::StepPlanAction;
use pinout_core::slot::SlotState;
use pinout_core::status::{DocKind, ResourcesDoc, RuntimeInput, SlotInput};
use pinout_core::testing::Harness;
use pinout_core::{expect, expect_none};

const S: Duration = Duration::from_secs(1);
const MS: Duration = Duration::from_millis(1);

/// One managed group `w` with `n` instances and two settings, and an
/// unmanaged group `u`.
fn config(n: u32, w: &str) -> String {
    format!(
        r#"
[app]
id = "demo"
[app.supervise]
give_up_after = 0
[objects]
q = {{}}
[[stage]]
name = "main"
groups = ["w", "u"]
[process.w]
instances = {n}
working_dir = "/srv"
exec = "/bin/w"
managed = true
settings = {{ output = "${{q}}", level = "info" }}
{w}
[process.u]
instances = 1
working_dir = "/srv"
exec = "/bin/u"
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

/// The lines sent to a slot so far, over all its launches.
fn sent(h: &Harness, group: &str, index: u32) -> Vec<String> {
    let id = h.slot(group, index).slot;
    h.effects()
        .iter()
        .filter_map(|e| match e {
            Effect::ManagedSend { slot, line } if slot.slot == id => Some(line.clone()),
            _ => None,
        })
        .collect()
}

/// The lines sent to one launch.
fn sent_to(h: &Harness, r: SlotRef) -> Vec<String> {
    h.effects()
        .iter()
        .filter_map(|e| match e {
            Effect::ManagedSend { slot, line } if *slot == r => Some(line.clone()),
            _ => None,
        })
        .collect()
}

fn line(h: &mut Harness, group: &str, index: u32, text: &str) {
    let slot = h.slot(group, index);
    h.event(Event::ManagedLine(slot, text.to_owned()));
}

/// The id of the last `set`, `hold`, `release` or `ping` sent to a slot.
fn last_id(h: &Harness, group: &str, index: u32) -> u64 {
    sent(h, group, index)
        .iter()
        .rev()
        .find_map(|l| match Out::parse(l) {
            Out::Set { id, .. } | Out::Hold(id) | Out::Release(id) | Out::Ping(id) => Some(id),
            _ => None,
        })
        .expect("a message with an id was sent")
}

fn settings(h: &Harness, group: &str, index: u32) -> Vec<(String, String)> {
    let doc = h.core.describe(h.now(), 1, false, &RuntimeInput::default());
    let json = doc.to_json();
    let slot = json["stages"][0]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["name"] == group)
        .unwrap()["slots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["index"] == index)
        .unwrap()
        .clone();
    slot["settings"]
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

fn q_name(h: &Harness) -> String {
    h.core.objects().objects[0].physical.text.clone()
}

// ---------------------------------------------------------------- handshake

/// verifies: MP-1, MP-2, MP-3; spec: §10.2, §10.3
#[test]
fn hello_is_answered_with_welcome_and_the_full_settings() {
    let mut h = Harness::new(&config(1, ""));
    h.respond.managed.hello = None;
    h.start();
    // The plan asks for the channel, and announces it in the environment.
    let Effect::Launch { plan, slot } =
        expect!(h, Effect::Launch { plan, .. } if plan.group_name == "w")
    else {
        unreachable!()
    };
    assert!(plan.settings.is_some());
    assert!(
        plan.env
            .iter()
            .any(|e| e.name == "PINOUT_FD" && e.value.text == "3")
    );
    // Nothing is sent, and readiness does not begin, before `hello`.
    assert_eq!(h.slot_state("w", 0), SlotState::Starting);
    assert!(sent_to(&h, slot).is_empty());
    expect_none!(h, Effect::AwaitReady { slot: s, .. } if *s == slot);
    line(&mut h, "w", 0, "hello 1 hold");
    assert_eq!(
        sent_to(&h, slot),
        [
            "welcome 1".to_owned(),
            format!("setting output {}", q_name(&h)),
            "setting level info".to_owned(),
            "settings-end".to_owned(),
        ]
    );
    let _ = expect!(h, Effect::AwaitReady { slot: s, .. } if *s == slot);
    h.expect_app(AppDisplay::Running);
    h.expect_state("w", 0, "ready");
}

/// verifies: MP-3; spec: §10.3
///
/// A setting may be written as a number or a boolean, as in MP-3's
/// example; it is sent as the text it reads as.
#[test]
fn numbers_and_booleans_are_settings_too() {
    let cfg = config(1, "").replace(
        r#"settings = { output = "${q}", level = "info" }"#,
        r#"settings = { batch = 50, rate = 0.5, big = 1e3, verbose = true, level = "info" }"#,
    );
    let mut h = Harness::new(&cfg);
    h.respond.managed.hello = None;
    h.start();
    let Effect::Launch { slot, .. } =
        expect!(h, Effect::Launch { plan, .. } if plan.group_name == "w")
    else {
        unreachable!()
    };
    line(&mut h, "w", 0, "hello 1");
    assert_eq!(
        sent_to(&h, slot),
        [
            "welcome 1",
            "setting batch 50",
            "setting rate 0.5",
            "setting big 1000",
            "setting verbose true",
            "setting level info",
            "settings-end",
        ]
    );
}

/// verifies: MP-3, CFG-2; spec: §10.3
///
/// A setting that is not a string, number or boolean is refused, and so
/// is a float that has no text to pass on.
#[test]
fn a_setting_of_another_type_is_refused() {
    let cfg = config(1, "").replace(
        r#"settings = { output = "${q}", level = "info" }"#,
        r#"settings = { list = [1, 2], odd = nan, nested = { a = "b" } }"#,
    );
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
    let text = outcome.diags.render_plain(&outcome.sources);
    assert!(
        text.contains("process.w.settings.list: expected a string, number or boolean, found array"),
        "{text}"
    );
    assert!(
        text.contains("process.w.settings.odd: NaN cannot be passed on as a value"),
        "{text}"
    );
    assert!(
        text.contains(
            "process.w.settings.nested: expected a string, number or boolean, found table"
        ),
        "{text}"
    );
}

/// verifies: MP-2; spec: §10.2
#[test]
fn a_newer_process_gets_version_1_and_unknown_capabilities_are_ignored() {
    let mut h = Harness::new(&config(1, ""));
    h.respond.managed.hello = Some("hello 7 hold telepathy stop".to_owned());
    h.start();
    assert_eq!(sent(&h, "w", 0)[0], "welcome 1");
    h.expect_state("w", 0, "ready");
}

/// verifies: MP-2; spec: §10.2
#[test]
fn an_unsupported_version_is_rejected_and_the_start_fails() {
    let mut h = running(&config(1, ""));
    h.respond.managed.hello = Some("hello 0".to_owned());
    h.respond.stop = Some((
        S,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.command("restart w #0");
    h.advance(S);
    let slot = h.slot("w", 0);
    h.advance(MS);
    let lines = sent_to(&h, slot);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("reject protocol version 0 is not supported"));
    assert!(h.logged("start failed: managed process rejected"));
    // The process is stopped first, then the failure is counted.
    let _ = expect!(h, Effect::Stop { slot: s, .. } if *s == slot);
    h.advance(S);
    h.expect_state("w", 0, "backoff");
}

/// verifies: MP-2; spec: §10.2
#[test]
fn no_hello_within_10_s_fails_the_start() {
    let mut h = running(&config(1, ""));
    h.respond.managed.hello = None;
    h.command("restart w #0");
    assert_eq!(h.slot_state("w", 0), SlotState::Starting);
    h.advance(9 * S);
    assert_eq!(h.slot_state("w", 0), SlotState::Starting);
    h.advance(S);
    assert!(h.logged("start failed: no `hello` within 10 s"));
    h.expect_state("w", 0, "backoff");
}

/// verifies: MP-2; spec: §10.2
#[test]
fn a_missing_hello_during_startup_aborts_it() {
    let mut h = Harness::new(&config(1, ""));
    h.respond.managed.hello = None;
    h.start();
    h.advance(11 * S);
    assert_eq!(h.exit_code(), Some(2));
}

/// verifies: MP-2; spec: §10.2
#[test]
fn unknown_and_malformed_messages_are_logged_once_and_never_fatal() {
    let mut h = running(&config(1, ""));
    for text in [
        "frobnicate 1 2",
        "",
        "ack",
        "ack x",
        "nack",
        "pong -1",
        "metric a",
        "metric a=b",
        "ready now",
        "hello 1",
        "\u{0}\u{1}",
        &"x".repeat(20_000),
    ] {
        line(&mut h, "w", 0, text);
    }
    h.expect_state("w", 0, "ready");
    let noted = h
        .logs()
        .iter()
        .filter(|r| r.message.contains("ignored"))
        .count();
    assert_eq!(noted, 1, "logged once per instance");
    // A line for a launch that is over is dropped.
    let old = h.slot("w", 0);
    h.crash("w", 0, ExitStatus::Code(1));
    h.event(Event::ManagedLine(old, "status late".to_owned()));
    h.event(Event::ManagedClosed(old));
}

/// verifies: MP-1; spec: §10.2
#[test]
fn end_of_file_without_an_exit_leaves_the_instance_unmanaged() {
    let mut h = running(&config(1, ""));
    let slot = h.slot("w", 0);
    h.event(Event::ManagedClosed(slot));
    assert!(h.logged("unmanaged until its next launch"));
    h.expect_state("w", 0, "ready");
    // Nothing is sent to it any more: a `set` is stored for the next launch.
    h.mark();
    h.command("@reply=r set w level=debug");
    expect_none!(h, Effect::ManagedSend { .. });
    assert_eq!(
        h.last_done(),
        Some((
            true,
            "set: 0 applied, 1 stored for the next launch".to_owned()
        ))
    );
    h.command("restart w");
    assert!(sent(&h, "w", 0).contains(&"setting level debug".to_owned()));
}

/// verifies: MP-1, MP-2; spec: §10.2
#[test]
fn end_of_file_before_hello_fails_the_start() {
    let mut h = running(&config(1, ""));
    h.respond.managed.hello = None;
    h.command("restart w #0");
    let slot = h.slot("w", 0);
    h.event(Event::ManagedClosed(slot));
    assert!(h.logged("the managed channel closed before `hello`"));
    h.expect_state("w", 0, "backoff");
}

// ----------------------------------------------------------------- settings

/// verifies: MP-4, CLI-1h, I-1; spec: §10.3
#[test]
fn set_changes_a_setting_and_reports_the_ack() {
    let mut h = running(&config(2, ""));
    h.respond.managed.ack = false;
    h.command("@reply=r set w level=debug");
    for i in 0..2 {
        let id = last_id(&h, "w", i);
        assert_eq!(
            sent(&h, "w", i).last().unwrap(),
            &format!("set {id} level debug")
        );
    }
    // The desired value changes at once; the reply waits for the acks.
    assert_eq!(settings(&h, "w", 0)[1], ("level".into(), "debug".into()));
    assert!(matches!(h.replies().last().unwrap().1, Reply::Accepted));
    let id = last_id(&h, "w", 0);
    line(&mut h, "w", 0, &format!("ack {id}"));
    assert!(matches!(h.replies().last().unwrap().1, Reply::Accepted));
    let id = last_id(&h, "w", 1);
    line(&mut h, "w", 1, &format!("ack {id}"));
    assert_eq!(h.last_done(), Some((true, "set: 2 applied".to_owned())));
}

/// verifies: MP-4, CLI-1h; spec: §10.3
#[test]
fn a_nack_reverts_the_setting_and_the_reply_says_so() {
    let mut h = running(&config(2, ""));
    h.respond.managed.ack = false;
    h.command("@reply=r set w level=loud output=elsewhere");
    let lines = sent(&h, "w", 0);
    let ids: Vec<u64> = lines
        .iter()
        .filter_map(|l| match Out::parse(l) {
            Out::Set { id, .. } => Some(id),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 2);
    line(&mut h, "w", 0, &format!("nack {} no such level", ids[0]));
    line(&mut h, "w", 0, &format!("ack {}", ids[1]));
    for l in sent(&h, "w", 1) {
        if let Out::Set { id, .. } = Out::parse(&l) {
            line(&mut h, "w", 1, &format!("ack {id}"));
        }
    }
    assert_eq!(
        h.last_done(),
        Some((
            false,
            "set: 3 applied, 1 reverted: w#0 `level`: no such level".to_owned()
        ))
    );
    assert_eq!(
        settings(&h, "w", 0),
        [
            ("output".to_owned(), "elsewhere".to_owned()),
            ("level".to_owned(), "info".to_owned())
        ]
    );
    assert_eq!(settings(&h, "w", 1)[1].1, "loud");
}

/// verifies: MP-4; spec: §10.3
#[test]
fn no_answer_within_10_s_reverts_the_setting() {
    let mut h = running(&config(1, ""));
    h.respond.managed.ack = false;
    h.command("@reply=r set w level=debug");
    h.advance(9 * S);
    assert_eq!(settings(&h, "w", 0)[1].1, "debug");
    h.advance(S);
    assert_eq!(settings(&h, "w", 0)[1].1, "info");
    assert_eq!(
        h.last_done(),
        Some((
            false,
            "set: 0 applied, 1 reverted: w#0 `level`: no answer within 10 s".to_owned()
        ))
    );
    // A late ack changes nothing.
    let id = last_id(&h, "w", 0);
    line(&mut h, "w", 0, &format!("ack {id}"));
    assert_eq!(settings(&h, "w", 0)[1].1, "info");
}

/// verifies: MP-4; spec: §10.3
#[test]
fn a_changed_setting_persists_across_restarts_of_the_instance() {
    let mut h = running(&config(2, ""));
    h.command("set w #0 level=debug");
    h.crash("w", 0, ExitStatus::Code(1));
    h.advance(5 * S);
    h.expect_state("w", 0, "ready");
    let slot = h.slot("w", 0);
    assert!(sent_to(&h, slot).contains(&"setting level debug".to_owned()));
    h.command("restart w");
    let slot = h.slot("w", 0);
    assert!(sent_to(&h, slot).contains(&"setting level debug".to_owned()));
    // The other instance was never changed.
    let other = h.slot("w", 1);
    assert!(sent_to(&h, other).contains(&"setting level info".to_owned()));
}

/// verifies: MP-4; spec: §10.3
#[test]
fn a_relaunch_completes_what_was_outstanding_and_delivers_the_desired_value() {
    let mut h = running(&config(1, ""));
    h.respond.managed.ack = false;
    h.command("@reply=r set w level=debug");
    // The process dies before it answers.
    h.crash("w", 0, ExitStatus::Code(1));
    assert_eq!(h.last_done(), Some((true, "set: 1 applied".to_owned())));
    h.advance(15 * S);
    h.expect_state("w", 0, "ready");
    assert_eq!(
        settings(&h, "w", 0)[1].1,
        "debug",
        "not reverted by the timer"
    );
    let slot = h.slot("w", 0);
    assert!(sent_to(&h, slot).contains(&"setting level debug".to_owned()));
}

/// verifies: MP-4; spec: §10.3
#[test]
fn a_reload_that_changes_the_group_resets_its_settings() {
    let cfg = config(1, "");
    let mut h = running(&cfg);
    h.command("set w level=debug");
    // A reload that leaves the group alone keeps the changed value.
    h.reload(&cfg.replace("exec = \"/bin/u\"", "exec = \"/bin/u2\""));
    assert_eq!(settings(&h, "w", 0)[1].1, "debug");
    h.reload(&cfg.replace("level = \"info\"", "level = \"warning\""));
    h.advance(5 * S);
    h.expect_state("w", 0, "ready");
    assert_eq!(settings(&h, "w", 0)[1].1, "warning");
    let slot = h.slot("w", 0);
    assert!(sent_to(&h, slot).contains(&"setting level warning".to_owned()));
}

/// verifies: MP-4; spec: §10.3, §8.5
#[test]
fn set_is_refused_for_what_cannot_be_set() {
    let mut h = running(&config(1, ""));
    for (line, reason) in [
        ("@reply=r set u level=debug", "group `u` is not managed"),
        (
            "@reply=r set w colour=red",
            "group `w` has no setting `colour`",
        ),
        ("@reply=r set nosuch level=debug", "no group `nosuch`"),
        ("@reply=r set w #7 level=debug", "matches no instance"),
        ("@reply=r set w level=a%0Ab", "line break"),
    ] {
        h.mark();
        h.command(line);
        let (ok, message) = h.last_done().unwrap();
        assert!(!ok && message.contains(reason), "{line}: {message}");
        expect_none!(h, Effect::ManagedSend { .. });
    }
    let long = "x".repeat(17_000);
    h.command(&format!("@reply=r set w level={}", &long[..4000]));
    assert!(h.last_done().unwrap().0, "a long value that fits is sent");
}

/// verifies: MP-4, P-11e; spec: §10.3
#[test]
fn a_secret_setting_is_sent_in_clear_and_shown_redacted() {
    let cfg = config(1, "").replace("level = \"info\"", "level = \"info\", token = \"${tok}\"")
        + "[vars]\ntok = { literal = \"s3cret\", secret = true }\n";
    let h = running(&cfg);
    assert!(sent(&h, "w", 0).contains(&"setting token s3cret".to_owned()));
    let shown = settings(&h, "w", 0);
    assert_eq!(shown[2], ("token".to_owned(), "***".to_owned()));
    assert!(!h.logs().iter().any(|r| r.message.contains("s3cret")));
}

// ---------------------------------------------------------------- readiness

/// verifies: MP-5; spec: §7.3, §10.4
#[test]
fn self_reported_readiness_waits_for_the_ready_message() {
    let mut h = Harness::new(&config(
        1,
        "[process.w.ready]\nnotify = true\nnotify_timeout = \"30s\"",
    ));
    h.respond.managed.ready = false;
    h.start();
    assert_eq!(h.slot_state("w", 0), SlotState::Starting);
    let w = h.slot("w", 0);
    expect_none!(h, Effect::AwaitReady { slot: s, .. } if *s == w);
    h.advance(20 * S);
    assert_eq!(h.slot_state("w", 0), SlotState::Starting);
    line(&mut h, "w", 0, "ready");
    // With no command, the runtime's part is over at once.
    let _ = expect!(h, Effect::AwaitReady { late, .. } if late.ready.as_ref().is_some_and(|r| r.notify && r.command.is_none()));
    h.expect_state("w", 0, "ready");
    h.expect_app(AppDisplay::Running);
}

/// verifies: MP-5; spec: §7.3
#[test]
fn readiness_can_combine_the_ready_message_with_a_ready_check() {
    let mut h = Harness::new(&config(
        1,
        "[process.w.ready]\ncommand = \"probe\"\nnotify = true",
    ));
    h.respond.managed.ready = false;
    h.respond.ready = Some((3 * S, CheckOutcome::Ok));
    h.start();
    h.advance(5 * S);
    assert_eq!(
        h.slot_state("w", 0),
        SlotState::Starting,
        "the check alone is not enough"
    );
    line(&mut h, "w", 0, "ready");
    let _ = expect!(h, Effect::AwaitReady { late, .. } if late.ready.as_ref().is_some_and(|r| r.command.is_some()));
    assert_eq!(
        h.slot_state("w", 0),
        SlotState::Starting,
        "the message alone is not enough"
    );
    h.advance(3 * S);
    h.expect_state("w", 0, "ready");
    // And a failing check fails the start, `ready` or not.
    h.respond.managed.ready = true;
    h.respond.ready = Some((S, CheckOutcome::Failed("no".into())));
    h.command("restart w");
    h.advance(S);
    assert!(h.logged("not ready: no"));
    assert_eq!(h.core.slot_view("w", 0).unwrap().failures, 1);
}

/// verifies: MP-5; spec: §7.3
#[test]
fn a_missing_ready_message_fails_the_start_at_the_timeout() {
    let mut h = running(&config(
        1,
        "[process.w.ready]\nnotify = true\nnotify_timeout = \"30s\"",
    ));
    h.respond.managed.ready = false;
    h.command("restart w");
    h.advance(29 * S);
    assert_eq!(h.slot_state("w", 0), SlotState::Starting);
    h.advance(S);
    assert!(h.logged("no `ready` within `ready.notify_timeout`"));
    h.expect_state("w", 0, "backoff");
}

/// verifies: MP-5; spec: §10.4
#[test]
fn ready_notify_needs_the_ready_capability() {
    let mut h = running(&config(1, "[process.w.ready]\nnotify = true"));
    h.respond.managed.hello = Some("hello 1 hold".to_owned());
    h.command("restart w");
    assert!(
        sent(&h, "w", 0)
            .last()
            .unwrap()
            .starts_with("reject `ready.notify` is set")
    );
    h.expect_state("w", 0, "backoff");
}

// ------------------------------------------------------------- stop request

fn stop_steps(h: &mut Harness) -> Vec<StepPlanAction> {
    let Effect::Stop { steps, .. } = expect!(h, Effect::Stop { .. }) else {
        unreachable!()
    };
    steps.iter().map(|s| s.action.clone()).collect()
}

const REQUEST_STOP: &str = "stop = [{ action = \"request\" }, { action = \"terminate\", wait = \"5s\" }, { action = \"kill\", wait = \"10s\" }]";

/// verifies: MP-7; spec: §7.5, §10.5
#[test]
fn the_request_step_is_run_for_a_process_that_declared_stop() {
    let mut h = running(&config(1, REQUEST_STOP));
    h.command("stop w");
    assert_eq!(
        stop_steps(&mut h),
        [
            StepPlanAction::Request,
            StepPlanAction::Terminate,
            StepPlanAction::Kill
        ]
    );
}

/// verifies: MP-7; spec: §10.5
#[test]
fn the_request_step_is_skipped_without_the_stop_capability() {
    let mut h = Harness::new(&config(1, REQUEST_STOP));
    h.respond.managed.hello = Some("hello 1 hold".to_owned());
    h.start();
    h.mark();
    h.command("stop w");
    let Effect::Stop { steps, grace, .. } = expect!(h, Effect::Stop { .. }) else {
        unreachable!()
    };
    let shape: Vec<_> = steps.iter().map(|s| (s.action.clone(), s.wait)).collect();
    assert_eq!(
        shape,
        [
            (StepPlanAction::Terminate, 5 * S),
            (StepPlanAction::Kill, 10 * S)
        ]
    );
    assert_eq!(grace, 20 * S);
    assert!(h.logged("stop step `request` skipped: the process did not declare the `stop`"));
    // Likewise once the channel has closed.
    let mut h = running(&config(1, REQUEST_STOP));
    let slot = h.slot("w", 0);
    h.event(Event::ManagedClosed(slot));
    h.command("stop w");
    assert_eq!(stop_steps(&mut h).len(), 2);
}

// ----------------------------------------------------------------- liveness

const LIVENESS: &str = "[process.w.liveness]\ninterval = \"10s\"\ntimeout = \"5s\"";

/// verifies: MP-8; spec: §10.4
#[test]
fn pings_are_sent_at_the_interval_and_answered() {
    let mut h = running(&config(1, LIVENESS));
    h.advance(35 * S);
    let pings = sent(&h, "w", 0)
        .iter()
        .filter(|l| matches!(Out::parse(l), Out::Ping(_)))
        .count();
    assert_eq!(pings, 3);
    assert_eq!(h.core.slot_view("w", 0).unwrap().launches, 1);
}

/// verifies: MP-8; spec: §10.4
#[test]
fn a_missing_pong_restarts_the_instance_as_if_by_restart() {
    let mut h = running(&config(1, LIVENESS));
    h.respond.managed.pong = false;
    h.advance(14 * S);
    assert_eq!(h.core.slot_view("w", 0).unwrap().launches, 1);
    h.mark();
    h.advance(S);
    assert!(h.logged("liveness: no `pong` within 5s: restarting"));
    let _ = expect!(h, Effect::Stop { .. });
    h.respond.managed.pong = true;
    h.advance(S);
    let v = h.core.slot_view("w", 0).unwrap();
    assert_eq!((v.launches, v.failures), (2, 0), "a restart, not a failure");
    h.expect_state("w", 0, "ready");
    // A pong with another id does not count.
    h.respond.managed.pong = false;
    h.advance(10 * S);
    line(&mut h, "w", 0, "pong 999999");
    h.advance(5 * S);
    assert_eq!(h.core.slot_view("w", 0).unwrap().launches, 3);
}

/// verifies: MP-8; spec: §10.4
#[test]
fn liveness_needs_the_ping_capability() {
    let mut h = running(&config(1, LIVENESS));
    h.respond.managed.hello = Some("hello 1 hold stop".to_owned());
    h.command("restart w");
    assert!(
        sent(&h, "w", 0)
            .last()
            .unwrap()
            .starts_with("reject `liveness` is configured")
    );
    h.expect_state("w", 0, "backoff");
}

// ------------------------------------------------------- status and metrics

fn slot_json(h: &Harness, kind: DocKind) -> serde_json::Value {
    let doc = h
        .core
        .document(h.now(), 1, kind, &RuntimeInput::default())
        .to_json();
    doc["stages"][0]["groups"][0]["slots"][0].clone()
}

/// verifies: MP-6; spec: §10.6
#[test]
fn the_latest_status_and_metrics_are_kept_and_shown() {
    let mut h = running(&config(1, ""));
    line(&mut h, "w", 0, "status warming up");
    line(&mut h, "w", 0, "metric queued=3 rate=0.5");
    line(&mut h, "w", 0, "status serving 2 clients");
    line(&mut h, "w", 0, "metric queued=7");
    for kind in [DocKind::Status, DocKind::Describe { history: false }] {
        let s = slot_json(&h, kind);
        assert_eq!(s["status"], "serving 2 clients");
        assert_eq!(s["metrics"]["queued"], 7.0);
        assert_eq!(s["metrics"]["rate"], 0.5);
    }
    // What pinout measures has a place of its own: a process may use the
    // same names.
    line(&mut h, "w", 0, "metric cpu_ms=777 rss_bytes=1");
    let input = RuntimeInput {
        slots: vec![SlotInput {
            group: "w".into(),
            index: 0,
            resources: ResourcesDoc {
                cpu_ms: Some(20),
                rss_bytes: Some(4096),
            },
            ..SlotInput::default()
        }],
        ..RuntimeInput::default()
    };
    let doc = h.core.status(h.now(), 1, &input).to_json();
    let s = &doc["stages"][0]["groups"][0]["slots"][0];
    assert_eq!(s["metrics"]["cpu_ms"], 777.0);
    assert_eq!(
        s["resources"],
        serde_json::json!({"cpu_ms": 20, "rss_bytes": 4096})
    );
    // They belong to the process: a new launch starts empty.
    h.command("restart w");
    let s = slot_json(&h, DocKind::Status);
    assert!(s["status"].is_null());
    assert!(s["metrics"].as_object().unwrap().is_empty());
}

/// verifies: MP-6; spec: §10.2
#[test]
fn messages_faster_than_50_a_second_are_dropped_and_counted() {
    let mut h = running(&config(1, ""));
    h.advance(S);
    for i in 0..80 {
        line(&mut h, "w", 0, &format!("metric n={i}"));
    }
    let s = slot_json(&h, DocKind::Status);
    assert_eq!(s["metrics"]["n"], 49.0, "the first 50 were taken");
    assert_eq!(s["messages_dropped"], 30);
    let warned = h
        .logs()
        .iter()
        .filter(|r| r.message.contains("dropping the excess"))
        .count();
    assert_eq!(warned, 1);
    // The limit is a rate: 100 ms later there is room for 5 more.
    h.advance(100 * MS);
    for i in 100..110 {
        line(&mut h, "w", 0, &format!("metric n={i}"));
    }
    let s = slot_json(&h, DocKind::Status);
    assert_eq!(s["metrics"]["n"], 104.0);
    assert_eq!(s["messages_dropped"], 35);
    // Answers to pinout's own messages are never dropped.
    h.respond.managed.ack = false;
    h.command("@reply=r set w level=debug");
    let id = last_id(&h, "w", 0);
    line(&mut h, "w", 0, &format!("ack {id}"));
    assert_eq!(h.last_done(), Some((true, "set: 1 applied".to_owned())));
}
