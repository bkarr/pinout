//! Scenarios for the supervisor core, run in the harness: a virtual
//! clock, fake processes, and every invariant of `spec/lifecycle.qnt`
//! checked after every event (DESIGN §15.2).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use pinout_core::control::{Reply, Source};
use pinout_core::event::{
    ActionsOutcome, AppDisplay, CheckOutcome, Effect, Event, ExitStatus, HookPoint, JobOutcome,
    LaunchFailure, ObjectFailure, Sig, SlotId, Time, TimerKey,
};
use pinout_core::model::LogLevel;
use pinout_core::slot::SlotState;
use pinout_core::testing::{Harness, LaunchAnswer, StopAnswer};
use pinout_core::{expect, expect_none};

const S: Duration = Duration::from_secs(1);

/// db (1 instance) in stage `base`, web (2 instances) in stage `front`.
fn two_stages(app: &str, db: &str, web: &str) -> String {
    format!(
        r#"
[app]
id = "demo"
{app}
[[stage]]
name = "base"
groups = ["db"]
[[stage]]
name = "front"
groups = ["web"]
[process.db]
instances = 1
working_dir = "/srv"
exec = "/bin/db"
{db}
[process.web]
instances = 2
working_dir = "/srv"
exec = "/bin/web"
{web}
"#
    )
}

/// One group `a` with `n` instances.
fn one_group(n: u32, app: &str, a: &str) -> String {
    format!(
        r#"
[app]
id = "demo"
{app}
[[stage]]
name = "main"
groups = ["a"]
[process.a]
instances = {n}
working_dir = "/srv"
exec = "/bin/a"
{a}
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

const CRASH: ExitStatus = ExitStatus::Code(1);

/// Answers the effects of one group by hand: the closure gets the group
/// name of the slot an effect is about.
fn respond_by_group(
    h: &mut Harness,
    f: impl Fn(&str, &Effect) -> Option<Vec<(Duration, Event)>> + 'static,
) {
    // Slots that exist already, and those launched later.
    let groups: Rc<RefCell<BTreeMap<SlotId, String>>> = Rc::default();
    for v in h.core.slots() {
        groups.borrow_mut().insert(v.slot.slot, v.group.clone());
    }
    h.respond_with(move |e| {
        let slot = match e {
            Effect::Launch { slot, plan } => {
                groups
                    .borrow_mut()
                    .insert(slot.slot, plan.group_name.clone());
                *slot
            }
            Effect::AwaitReady { slot, .. }
            | Effect::Stop { slot, .. }
            | Effect::Kill { slot, .. }
            | Effect::RunOnStop { slot, .. } => *slot,
            _ => return None,
        };
        let group = groups.borrow().get(&slot.slot).cloned()?;
        f(&group, e)
    });
}

fn launches(h: &Harness) -> usize {
    h.count(|e| matches!(e, Effect::Launch { .. }))
}

// ------------------------------------------------------------ stages (§6)

/// verifies: ST-2, ST-2a, SO-3, SO-4; spec: §6.2
#[test]
fn stages_start_in_order_each_after_the_one_before_is_ready() {
    let mut h = Harness::new(&two_stages("", "", ""));
    h.respond.ready = None;
    h.start();
    // Objects first, then only the first stage.
    let _ = expect!(h, Effect::CreateObjects(o) if o.control == "pinout_ctl_demo_4242");
    let _ = expect!(h, Effect::Launch { plan, .. } if plan.group_name == "db");
    expect_none!(h, Effect::Launch { .. });
    h.expect_state("db", 0, "starting");
    h.expect_state("web", 0, "idle");
    h.expect_app(AppDisplay::Starting);

    let db = h.slot("db", 0);
    h.event(Event::Readiness(db, CheckOutcome::Ok));
    // Both instances of the next stage start at once.
    let _ = expect!(h, Effect::Notify(n) if n.name == "stage-started" && n.stage.as_deref() == Some("base"));
    let _ = expect!(h, Effect::Launch { plan, .. } if plan.group_name == "web" && plan.index == 0);
    let _ = expect!(h, Effect::Launch { plan, .. } if plan.group_name == "web" && plan.index == 1);
    h.expect_app(AppDisplay::Starting);

    h.event(Event::Readiness(h.slot("web", 0), CheckOutcome::Ok));
    h.expect_app(AppDisplay::Starting);
    h.event(Event::Readiness(h.slot("web", 1), CheckOutcome::Ok));
    h.expect_app(AppDisplay::Running);
    let _ = expect!(h, Effect::AppState(AppDisplay::Running));
}

/// verifies: ST-3, SO-4, C-2, CLI-3; spec: §6.3
#[test]
fn shutdown_stops_stages_in_reverse_then_destroys_objects() {
    let mut h = running(&two_stages("", "", ""));
    h.respond.stop = None;
    h.command("shutdown");
    h.expect_app(AppDisplay::Stopping);
    // The upper stage first; the lower one is left alone.
    let _ = expect!(h, Effect::Stop { slot, .. } if *slot == h.slot("web", 0));
    let _ = expect!(h, Effect::Stop { slot, .. } if *slot == h.slot("web", 1));
    expect_none!(h, Effect::Stop { .. });
    h.expect_state("db", 0, "ready");

    h.crash("web", 0, ExitStatus::Code(0));
    expect_none!(h, Effect::Stop { .. });
    h.crash("web", 1, ExitStatus::Code(0));
    let _ = expect!(h, Effect::Stop { slot, .. } if *slot == h.slot("db", 0));
    expect_none!(h, Effect::DestroyObjects);

    h.crash("db", 0, ExitStatus::Code(0));
    let _ = expect!(h, Effect::DestroyObjects);
    let _ = expect!(h, Effect::Exit(0));
    assert_eq!(h.exit_code(), Some(0));
    assert_eq!(
        launches(&h),
        3,
        "nothing is launched once shutdown has begun"
    );
}

/// verifies: ST-3, C-3c; spec: §6.3
#[test]
fn a_lower_stage_exit_during_shutdown_is_not_restarted() {
    let mut h = running(&two_stages("", "", ""));
    h.respond.stop = None;
    h.command("shutdown");
    h.crash("db", 0, CRASH);
    h.expect_state("db", 0, "stopped");
    h.advance(100 * S);
    h.expect_state("db", 0, "stopped");
    expect_none!(h, Effect::Launch { .. });
}

/// verifies: ST-3, C-3c, S-4; spec: §6.3, §7.6
#[test]
fn a_backoff_that_ends_during_shutdown_starts_nothing() {
    let mut h = running(&two_stages("", "", ""));
    // db, in the lower stage, is waiting to be restarted when shutdown
    // begins, and the upper stage takes its time to stop.
    h.respond.stop = None;
    h.crash("db", 0, CRASH);
    h.expect_state("db", 0, "backoff");
    h.mark();
    h.command("shutdown");
    h.advance(100 * S);
    expect_none!(h, Effect::Launch { .. });
    assert_eq!(h.pid("db", 0), None);
}

/// verifies: S-6, CLI-3; spec: §6.3, §7.6
#[test]
fn a_failed_ready_check_during_startup_aborts_it() {
    let mut h = Harness::new(&two_stages("", "", ""));
    respond_by_group(&mut h, |group, e| match e {
        Effect::AwaitReady { slot, .. } if group == "web" => Some(vec![(
            S,
            Event::Readiness(*slot, CheckOutcome::Failed("no answer".into())),
        )]),
        _ => None,
    });
    h.start();
    h.advance(2 * S);
    // The stage in progress and the one below are stopped, in that order.
    let _ = expect!(h, Effect::Stop { slot, .. } if slot.slot == h.slot("web", 0).slot);
    let _ = expect!(h, Effect::Stop { slot, .. } if slot.slot == h.slot("db", 0).slot);
    let _ = expect!(h, Effect::DestroyObjects);
    assert_eq!(h.exit_code(), Some(2));
    assert_eq!(launches(&h), 3, "startup does not retry");
    assert!(!h.effects().iter().any(|e| matches!(
        e,
        Effect::SetTimer {
            key: TimerKey::Backoff(_),
            ..
        }
    )));
}

/// verifies: S-6, P-6a; spec: §7.3, §7.6
#[test]
fn an_exit_during_startup_aborts_it() {
    let mut h = Harness::new(&two_stages("", "", ""));
    h.respond.ready = Some((5 * S, CheckOutcome::Ok));
    h.start();
    h.crash("db", 0, CRASH);
    // P-6a: the pending ready check is cancelled at once.
    let _ = expect!(h, Effect::Cancel { .. });
    assert_eq!(h.exit_code(), Some(2));
    h.expect_state("web", 0, "stopped");
    assert_eq!(launches(&h), 1);
}

/// verifies: S-6, P-5; spec: §7.3
#[test]
fn a_failed_pre_check_during_startup_aborts_it() {
    let mut h = Harness::new(&one_group(1, "", ""));
    h.respond.launch = Some((
        S,
        LaunchAnswer::Fail(LaunchFailure::PreCheck("port in use".into())),
    ));
    h.start();
    h.advance(S);
    assert_eq!(h.exit_code(), Some(2));
    assert!(h.logged("pre-check failed: port in use"));
}

/// verifies: SO-4a, CLI-3; spec: §5.3, §15.1
#[test]
fn a_failed_object_creation_exits_with_3_if_the_name_existed() {
    for (exists, code) in [(true, 3), (false, 2)] {
        let mut h = Harness::new(&one_group(1, "", ""));
        h.respond.objects = Some((
            Duration::ZERO,
            Err(ObjectFailure {
                name: "q".into(),
                exists,
                message: "refused".into(),
            }),
        ));
        h.start();
        assert_eq!(h.exit_code(), Some(code));
        assert_eq!(launches(&h), 0, "no process is started");
        expect_none!(h, Effect::DestroyObjects);
    }
}

/// verifies: H-4, H-4a; spec: §13.2, §6.2
#[test]
fn hooks_run_at_start_at_ready_and_at_exit() {
    let cfg = one_group(
        1,
        "[app.hooks]\nat_start = [\"s\"]\nat_ready = [\"r\"]\nat_exit = [\"x\"]",
        "",
    );
    let mut h = Harness::new(&cfg);
    h.start();
    let _ = expect!(
        h,
        Effect::RunHooks {
            point: HookPoint::AtStart,
            ..
        }
    );
    let _ = expect!(h, Effect::CreateObjects(_));
    let _ = expect!(h, Effect::AppState(AppDisplay::Running));
    let _ = expect!(
        h,
        Effect::RunHooks {
            point: HookPoint::AtReady,
            ..
        }
    );
    h.command("shutdown");
    // at_exit runs after the last stage has stopped, while the objects exist.
    let _ = expect!(h, Effect::Stop { .. });
    let _ = expect!(
        h,
        Effect::RunHooks {
            point: HookPoint::AtExit,
            ..
        }
    );
    let _ = expect!(h, Effect::DestroyObjects);
    assert_eq!(h.exit_code(), Some(0));

    // A required at_start hook that fails: exit 2, and nothing is created.
    let mut h = Harness::new(&cfg);
    h.respond.hooks = Some((Duration::ZERO, true));
    h.start();
    assert_eq!(h.exit_code(), Some(2));
    expect_none!(h, Effect::CreateObjects(_));
}

// ------------------------------------------------- exits and restarts (§7.6)

/// verifies: S-1, S-2, S-4, P-5a; spec: §7.6
#[test]
fn a_crash_is_logged_and_restarted_with_doubling_backoff() {
    let cfg = one_group(
        1,
        "[app.supervise]\ngive_up_after = 0\nbackoff_max = \"10s\"",
        "[process.a.pre_check]\ncommand = \"true\"",
    );
    let mut h = running(&cfg);
    let mut delays = Vec::new();
    for _ in 0..6 {
        h.mark();
        let before = h.now();
        h.crash(
            "a",
            0,
            ExitStatus::Signal {
                signal: 11,
                core: true,
            },
        );
        h.expect_state("a", 0, "backoff");
        let t = expect!(
            h,
            Effect::SetTimer {
                key: TimerKey::Backoff(_),
                ..
            }
        );
        let Effect::SetTimer { at, .. } = t else {
            unreachable!()
        };
        let d = at.since(before);
        delays.push(d.as_secs());
        // Not a moment before the delay is over.
        h.advance(d - Duration::from_millis(1));
        h.expect_state("a", 0, "backoff");
        h.advance(Duration::from_millis(1));
        h.expect_state("a", 0, "ready");
        // P-5a: the pre-check runs before every launch.
        let _ = expect!(h, Effect::Launch { plan, .. } if plan.pre_check.is_some());
    }
    assert_eq!(delays, [1, 2, 4, 8, 10, 10]);
    assert!(h.logged("exited: signal 11 (SIGSEGV, core dumped)"));
}

/// verifies: S-4; spec: §7.6
#[test]
fn backoff_resets_after_the_instance_has_stayed_ready() {
    let cfg = one_group(1, "[app.supervise]\nbackoff_reset = \"30s\"", "");
    let mut h = running(&cfg);
    for expected in [1, 2] {
        h.mark();
        let t0 = h.now();
        h.crash("a", 0, CRASH);
        let Effect::SetTimer { at, .. } = expect!(
            h,
            Effect::SetTimer {
                key: TimerKey::Backoff(_),
                ..
            }
        ) else {
            unreachable!()
        };
        assert_eq!(at.since(t0).as_secs(), expected);
        h.advance(5 * S);
        h.expect_state("a", 0, "ready");
    }
    // Ready for backoff_reset: the history is cleared.
    h.advance(31 * S);
    assert_eq!(h.core.slot_view("a", 0).unwrap().failures, 0);
    h.mark();
    let t0 = h.now();
    h.crash("a", 0, CRASH);
    let Effect::SetTimer { at, .. } = expect!(
        h,
        Effect::SetTimer {
            key: TimerKey::Backoff(_),
            ..
        }
    ) else {
        unreachable!()
    };
    assert_eq!(at.since(t0).as_secs(), 1);
}

/// verifies: S-4a, S-5b; spec: §7.6, §6.1
#[test]
fn an_instance_gives_up_and_the_application_is_degraded() {
    let cfg = one_group(2, "[app.supervise]\ngive_up_after = 3", "");
    let mut h = running(&cfg);
    for _ in 0..2 {
        h.crash("a", 0, CRASH);
        h.expect_state("a", 0, "backoff");
        h.advance(10 * S);
        h.expect_state("a", 0, "ready");
    }
    h.expect_app(AppDisplay::Running);
    h.crash("a", 0, CRASH);
    h.expect_state("a", 0, "failed");
    h.expect_app(AppDisplay::Degraded);
    let _ = expect!(h, Effect::AppState(AppDisplay::Degraded));
    let _ = expect!(h, Effect::Notify(n) if n.name == "degraded");
    assert!(
        h.logs()
            .iter()
            .any(|r| r.level == LogLevel::Critical && r.message.contains("giving up"))
    );
    // It stays failed; the rest keeps running.
    h.advance(1000 * S);
    h.expect_state("a", 0, "failed");
    h.expect_state("a", 1, "ready");
    assert_eq!(h.exit_code(), None);
}

/// verifies: S-4a; spec: §7.6
#[test]
fn failures_outside_the_window_do_not_count_towards_giving_up() {
    let cfg = one_group(
        1,
        "[app.supervise]\ngive_up_after = 2\ngive_up_window = \"10s\"\nbackoff_reset = \"1h\"",
        "",
    );
    let mut h = running(&cfg);
    for _ in 0..5 {
        h.crash("a", 0, CRASH);
        h.expect_state("a", 0, "backoff");
        h.advance(11 * S);
        h.expect_state("a", 0, "ready");
    }
    // Two within the window: gives up.
    h.crash("a", 0, CRASH);
    h.advance(2 * S);
    h.crash("a", 0, CRASH);
    h.expect_state("a", 0, "failed");
}

/// verifies: S-4c, P-10c, P-6; spec: §7.6 step 5
#[test]
fn failed_starts_count_as_restarts_and_the_process_is_stopped_first() {
    let cfg = one_group(1, "[app.supervise]\ngive_up_after = 3", "");
    let mut h = running(&cfg);
    h.respond.ready = Some((S, CheckOutcome::Failed("timeout".into())));
    h.respond.stop = None;
    h.crash("a", 0, CRASH); // failure 1
    h.advance(S); // backoff over: launched
    h.expect_state("a", 0, "starting");
    h.mark();
    h.advance(S); // ready check fails: the process is still running
    h.expect_state("a", 0, "stopping");
    let _ = expect!(h, Effect::Stop { .. });
    // The failure is counted only once the exit has been seen.
    assert_eq!(h.core.slot_view("a", 0).unwrap().failures, 1);
    expect_none!(
        h,
        Effect::SetTimer {
            key: TimerKey::Backoff(_),
            ..
        }
    );
    h.advance(60 * S);
    expect_none!(h, Effect::Launch { .. });
    h.crash(
        "a",
        0,
        ExitStatus::Signal {
            signal: 15,
            core: false,
        },
    );
    h.expect_state("a", 0, "backoff"); // failure 2
    h.respond.stop = Some((Duration::ZERO, StopAnswer::Exit(CRASH)));
    h.advance(10 * S);
    h.expect_state("a", 0, "failed"); // failure 3: gives up rather than looping
}

/// verifies: S-4c, P-5; spec: §7.6
#[test]
fn a_failed_pre_check_at_run_time_backs_off() {
    let mut h = running(&one_group(1, "", ""));
    h.respond.launch = Some((
        Duration::ZERO,
        LaunchAnswer::Fail(LaunchFailure::PreCheck("busy".into())),
    ));
    h.crash("a", 0, CRASH);
    h.advance(S);
    h.expect_state("a", 0, "backoff");
    assert_eq!(h.core.slot_view("a", 0).unwrap().failures, 2);
    h.respond.launch = Some((Duration::ZERO, LaunchAnswer::Spawn));
    h.advance(2 * S);
    h.expect_state("a", 0, "ready");
}

/// verifies: S-2, S-2b; spec: §7.6
#[test]
fn on_failure_leaves_a_clean_exit_exited_and_restarts_a_failed_one() {
    let mut h = running(&one_group(2, "", "restart = \"on-failure\""));
    h.crash("a", 0, ExitStatus::Code(0));
    h.expect_state("a", 0, "exited");
    h.expect_app(AppDisplay::Running); // exited is not failed
    h.crash("a", 1, ExitStatus::Code(3));
    h.expect_state("a", 1, "backoff");
    h.advance(100 * S);
    h.expect_state("a", 0, "exited");
    h.expect_state("a", 1, "ready");
    let exit = h.core.slot_view("a", 0).unwrap().last_exit;
    assert_eq!(exit, Some(ExitStatus::Code(0)));
}

/// verifies: S-2, S-5; spec: §7.6
#[test]
fn never_leaves_a_clean_exit_exited_and_a_failed_one_failed() {
    let mut h = running(&one_group(2, "", "restart = \"never\""));
    h.crash("a", 0, ExitStatus::Code(0));
    h.expect_state("a", 0, "exited");
    h.crash(
        "a",
        1,
        ExitStatus::Signal {
            signal: 9,
            core: false,
        },
    );
    h.expect_state("a", 1, "failed");
    h.expect_app(AppDisplay::Degraded);
    h.advance(1000 * S);
    assert_eq!(launches(&h), 2);
}

/// verifies: S-5, CLI-3; spec: §7.6
#[test]
fn a_failed_instance_of_a_critical_group_shuts_the_application_down() {
    let cfg = two_stages("[app.supervise]\ngive_up_after = 1", "critical = true", "");
    let mut h = running(&cfg);
    h.crash("db", 0, CRASH);
    h.expect_state("db", 0, "stopped");
    // Orderly: the upper stage was stopped, then the objects destroyed.
    let _ = expect!(h, Effect::AppState(AppDisplay::Stopping));
    let _ = expect!(h, Effect::Stop { slot, .. } if slot.slot == h.slot("web", 0).slot);
    let _ = expect!(h, Effect::DestroyObjects);
    assert_eq!(h.exit_code(), Some(2));
}

/// verifies: S-5a; spec: §7.6
#[test]
fn min_ready_shuts_down_only_below_the_threshold() {
    let cfg = one_group(
        4,
        "[app.supervise]\ngive_up_after = 1",
        "critical = { min_ready = 2 }",
    );
    let mut h = running(&cfg);
    h.crash("a", 0, CRASH);
    h.expect_app(AppDisplay::Degraded); // 3 ready
    h.crash("a", 1, CRASH);
    h.expect_app(AppDisplay::Degraded); // 2 ready: still at the threshold
    assert_eq!(h.exit_code(), None);
    h.crash("a", 2, CRASH);
    assert_eq!(h.exit_code(), Some(2)); // 1 ready
}

/// verifies: S-5a, C-2b; spec: §7.6
#[test]
fn instances_stopped_by_command_do_not_count_against_min_ready() {
    let cfg = one_group(
        3,
        "[app.supervise]\ngive_up_after = 1",
        "critical = { min_ready = 2 }",
    );
    let mut h = running(&cfg);
    h.command("stop a #0");
    h.command("stop a #1");
    h.expect_app(AppDisplay::Running);
    assert_eq!(
        h.exit_code(),
        None,
        "stopping on purpose is never a failure"
    );
    // One failure, one ready short of two — but two are down on purpose.
    h.crash("a", 2, CRASH);
    h.expect_state("a", 2, "failed");
    assert_eq!(h.exit_code(), None);
    h.expect_app(AppDisplay::Degraded);
}

/// verifies: S-5b, S-4b; spec: §6.1
#[test]
fn the_application_recovers_when_no_instance_is_failed_any_more() {
    let cfg = one_group(2, "[app.supervise]\ngive_up_after = 1", "");
    let mut h = running(&cfg);
    h.crash("a", 0, CRASH);
    h.expect_app(AppDisplay::Degraded);
    h.mark();
    h.command("restart a #0");
    h.expect_state("a", 0, "ready");
    h.expect_app(AppDisplay::Running);
    let _ = expect!(h, Effect::Notify(n) if n.name == "recovered");
    assert_eq!(h.core.slot_view("a", 0).unwrap().failures, 0);
}

/// verifies: P-6a, S-4c; spec: §7.3
#[test]
fn an_exit_while_the_ready_check_runs_fails_the_start_at_once() {
    let mut h = running(&one_group(1, "", ""));
    h.respond.ready = Some((30 * S, CheckOutcome::Ok));
    h.crash("a", 0, CRASH);
    h.advance(S);
    h.expect_state("a", 0, "starting");
    h.mark();
    h.crash("a", 0, CRASH);
    let _ = expect!(h, Effect::Cancel { .. });
    h.expect_state("a", 0, "backoff");
    // The cancelled check's verdict never arrives; a stale one is ignored.
    h.advance(60 * S);
    assert!(matches!(h.state("a", 0), "starting" | "ready"));
}

/// verifies: P-7, P-7c, P-7d; spec: §7.3
#[test]
fn a_required_on_ready_action_that_fails_fails_the_start() {
    let cfg = format!(
        "{}\n[objects]\ntokens = {{}}\n",
        one_group(
            1,
            "",
            "[[process.a.on_ready]]\nqueue = \"${tokens}\"\nfields = [\"x\"]\nrequired = true"
        )
    );
    let mut h = Harness::new(&cfg);
    h.start();
    h.expect_app(AppDisplay::Running);
    let _ = expect!(h, Effect::AwaitReady { late, .. } if late.on_ready.len() == 1);

    // A failure that is not required is only logged (by the runtime).
    h.respond.on_ready = Some((
        S,
        ActionsOutcome {
            failed: 1,
            required_failed: false,
        },
    ));
    h.command("restart a");
    h.expect_state("a", 0, "starting"); // on-ready actions still running
    assert_eq!(h.slot_state("a", 0), SlotState::OnReady);
    h.advance(S);
    h.expect_state("a", 0, "ready");

    h.respond.on_ready = Some((
        S,
        ActionsOutcome {
            failed: 1,
            required_failed: true,
        },
    ));
    h.respond.stop = None;
    h.command("restart a");
    h.crash("a", 0, ExitStatus::Code(0)); // the stop of the restart
    h.mark();
    h.advance(S);
    h.expect_state("a", 0, "stopping");
    let _ = expect!(h, Effect::Stop { .. });
    h.crash("a", 0, ExitStatus::Code(0));
    h.expect_state("a", 0, "backoff");
}

/// verifies: P-7b; spec: §7.4, §7.6
#[test]
fn on_stop_actions_finish_before_any_restart() {
    let cfg = format!(
        "{}\n[objects]\ntokens = {{}}\n",
        one_group(
            1,
            "",
            "[[process.a.on_stop]]\nqueue = \"${tokens}\"\nfields = [\"gone\"]"
        )
    );
    let mut h = running(&cfg);
    h.respond.on_stop = None;
    h.crash("a", 0, CRASH);
    let _ = expect!(h, Effect::RunOnStop { actions, .. } if actions.len() == 1);
    // No decision yet: no backoff, no launch.
    expect_none!(
        h,
        Effect::SetTimer {
            key: TimerKey::Backoff(_),
            ..
        }
    );
    h.advance(100 * S);
    expect_none!(h, Effect::Launch { .. });
    h.event(Event::OnStopDone(h.slot("a", 0)));
    h.expect_state("a", 0, "backoff");
    h.advance(S);
    let _ = expect!(h, Effect::Launch { .. });
}

/// verifies: P-8, P-8b, P-10; spec: §7.5
#[test]
fn a_stop_carries_the_stop_sequence_and_the_grace_period() {
    use pinout_core::plan::StepPlanAction as A;
    // Default: terminate, then kill after 10 s; grace = 2 × 10 s.
    let mut h = running(&one_group(1, "", ""));
    h.command("stop a");
    let Effect::Stop {
        steps,
        grace,
        signal_group,
        ..
    } = expect!(h, Effect::Stop { .. })
    else {
        unreachable!()
    };
    assert_eq!(steps.len(), 2);
    assert_eq!(
        (&steps[0].action, steps[0].wait),
        (&A::Terminate, Duration::ZERO)
    );
    assert_eq!((&steps[1].action, steps[1].wait), (&A::Kill, 10 * S));
    assert_eq!(grace, 20 * S);
    assert!(signal_group);

    // A configured sequence; with short waits the grace is grace_min.
    let cfg = one_group(
        1,
        "",
        "stop = [{ action = \"shell\", command = \"quit ${pinout.instance_pid}\" }, { action = \"terminate\", wait = \"1s\" }]",
    );
    let mut h = running(&cfg);
    let pid = h.pid("a", 0).unwrap();
    h.command("stop a");
    let Effect::Stop { steps, grace, .. } = expect!(h, Effect::Stop { .. }) else {
        unreachable!()
    };
    assert!(
        matches!(&steps[0].action, A::Shell { command, .. } if command.text == format!("quit {pid}"))
    );
    assert_eq!(grace, 5 * S);
}

/// verifies: P-10b; spec: §7.5
#[test]
fn an_unkillable_process_does_not_block_shutdown() {
    let mut h = running(&two_stages("", "", ""));
    h.respond.stop = Some((30 * S, StopAnswer::Detach));
    h.command("shutdown");
    h.advance(30 * S);
    assert_eq!(h.slot_state("web", 0), SlotState::Detached);
    assert!(
        h.logs()
            .iter()
            .any(|r| r.level == LogLevel::Critical && r.message.contains("unkillable"))
    );
    h.advance(30 * S);
    assert_eq!(h.exit_code(), Some(0));
    // Its exit, whenever it comes, is still taken.
    h.crash(
        "web",
        0,
        ExitStatus::Signal {
            signal: 9,
            core: false,
        },
    );
    assert_eq!(h.slot_state("web", 0), SlotState::Stopped);
}

/// verifies: P-9c, S-2a, P-10c, NS-3; spec: §7.2, §4.4
#[test]
fn a_restart_keeps_pinned_variables_and_waits_for_the_exit() {
    let cfg = one_group(
        2,
        "",
        "args = \"--port ${port}\"\n[process.a.vars]\nport = { counter = { start = 29000 } }",
    );
    let mut h = Harness::new(&cfg);
    h.start();
    let port = |e: &Effect| match e {
        Effect::Launch { plan, .. } => plan.argv.last().unwrap().text.clone(),
        _ => unreachable!(),
    };
    let first = port(&expect!(h, Effect::Launch { plan, .. } if plan.index == 1));
    assert_eq!(first, "29001");

    h.respond.stop = None;
    h.mark();
    h.command("restart a #1");
    let _ = expect!(h, Effect::Stop { .. });
    // P-10c: not relaunched until the previous process has exited.
    h.advance(100 * S);
    expect_none!(h, Effect::Launch { .. });
    h.crash("a", 1, ExitStatus::Code(0));
    let again = port(&expect!(h, Effect::Launch { .. }));
    assert_eq!(again, "29001", "same port after a restart");

    // And after a crash and backoff.
    h.crash("a", 1, CRASH);
    h.advance(S);
    let again = port(&expect!(h, Effect::Launch { .. }));
    assert_eq!(again, "29001");
    h.expect_state("a", 1, "ready");
}

/// verifies: BB-4; spec: §11.4
#[test]
fn max_runtime_stops_the_instance_and_counts_as_a_failed_exit() {
    let mut h = running(&one_group(1, "", "max_runtime = \"30s\""));
    h.advance(29 * S);
    expect_none!(h, Effect::Stop { .. });
    h.advance(S);
    let _ = expect!(h, Effect::Stop { .. });
    assert!(h.logged("max_runtime expired after 30s"));
    h.expect_state("a", 0, "backoff");
    assert_eq!(h.core.slot_view("a", 0).unwrap().failures, 1);

    // `never` leaves it failed.
    let mut h = running(&one_group(
        1,
        "",
        "max_runtime = \"30s\"\nrestart = \"never\"",
    ));
    h.advance(30 * S);
    h.expect_state("a", 0, "failed");
}

/// verifies: BB-5; spec: §11.4
#[test]
fn the_finish_condition_shuts_down_when_the_listed_groups_have_exited() {
    for (second, code) in [(ExitStatus::Code(0), 0), (CRASH, 2)] {
        let cfg = two_stages(
            "finish = { groups = [\"web\"], when = \"all-exited\" }",
            "",
            "restart = \"never\"",
        );
        let mut h = running(&cfg);
        h.crash("web", 0, ExitStatus::Code(0));
        assert_eq!(h.exit_code(), None);
        h.crash("web", 1, second);
        assert_eq!(h.exit_code(), Some(code));
        let _ = expect!(h, Effect::Stop { slot, .. } if slot.slot == h.slot("db", 0).slot);
    }
}

// ------------------------------------------------------------ commands (§8)

/// verifies: C-2b, C-2c, S-5; spec: §8.5
#[test]
fn stop_keeps_an_instance_stopped_until_start() {
    let cfg = one_group(2, "[app.supervise]\ngive_up_after = 1", "critical = true");
    let mut h = running(&cfg);
    h.command("stop a #0");
    h.expect_state("a", 0, "stopped");
    // Not restarted by policy, and never a failure, even in a critical group.
    h.advance(1000 * S);
    h.expect_state("a", 0, "stopped");
    h.expect_app(AppDisplay::Running);
    assert_eq!(launches(&h), 2);
    h.command("start a #0");
    h.expect_state("a", 0, "ready");
    assert_eq!(launches(&h), 3);
    // `start` on a running instance does nothing.
    h.command("start a");
    assert_eq!(launches(&h), 3);
}

/// verifies: C-2b; spec: §8.6
#[test]
fn stop_cancels_a_pending_backoff() {
    let mut h = running(&one_group(1, "", ""));
    h.crash("a", 0, CRASH);
    h.expect_state("a", 0, "backoff");
    h.command("stop a");
    h.expect_state("a", 0, "stopped");
    h.advance(100 * S); // the cancelled timer fires anyway, and does nothing
    h.expect_state("a", 0, "stopped");
    assert_eq!(launches(&h), 1);
}

/// verifies: C-2e, S-4b; spec: §8.5
#[test]
fn restart_bypasses_backoff_and_clears_the_failed_state() {
    let cfg = one_group(
        1,
        "[app.supervise]\ngive_up_after = 2\nbackoff_initial = \"1m\"",
        "",
    );
    let mut h = running(&cfg);
    h.crash("a", 0, CRASH);
    h.expect_state("a", 0, "backoff");
    h.command("restart a");
    h.expect_state("a", 0, "ready"); // no waiting for the minute
    assert_eq!(h.core.slot_view("a", 0).unwrap().failures, 0);

    h.crash("a", 0, CRASH);
    h.advance(60 * S);
    h.expect_state("a", 0, "ready");
    h.crash("a", 0, CRASH);
    h.expect_state("a", 0, "failed");
    h.expect_app(AppDisplay::Degraded);
    h.command("restart a");
    h.expect_state("a", 0, "ready");
    h.expect_app(AppDisplay::Running);
    assert_eq!(h.core.slot_view("a", 0).unwrap().failures, 0);
}

/// verifies: C-3b, C-1c; spec: §8.6
#[test]
fn a_duplicate_request_is_merged_not_queued() {
    let mut h = running(&one_group(1, "", ""));
    h.respond.stop = None;
    h.command("@id=1 @reply=r1 restart a");
    h.command("@id=2 @reply=r2 restart a");
    h.command("@id=3 @reply=r3 restart a #0");
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 1);
    assert!(h.logged("`restart` merged with a request in progress"));
    // The merged requests are answered at once.
    let done: Vec<_> = h
        .replies()
        .into_iter()
        .filter(|(_, r)| matches!(r, Reply::Done { .. }))
        .collect();
    assert_eq!(done.len(), 2);
    assert!(matches!(&done[0].1, Reply::Done { ok: true, message } if message.contains("merged")));
    h.crash("a", 0, ExitStatus::Code(0));
    h.expect_state("a", 0, "ready");
    assert_eq!(launches(&h), 2, "one restart, not three");
    let (to, last) = h.replies().pop().unwrap();
    assert_eq!((to.queue.as_str(), to.id), ("r1", Some(1)));
    assert_eq!(
        last,
        Reply::Done {
            ok: true,
            message: "restart: 1 done".into()
        }
    );
}

/// verifies: C-3, NF-3; spec: §8.6
#[test]
fn a_long_stop_of_one_instance_does_not_delay_another() {
    let mut h = running(&two_stages("", "", ""));
    respond_by_group(&mut h, |group, e| match e {
        // db takes a minute to stop; web stops at once.
        Effect::Stop { slot, .. } if group == "db" => {
            Some(vec![(60 * S, Event::Exited(*slot, ExitStatus::Code(0)))])
        }
        _ => None,
    });
    h.command("stop db");
    h.command("restart web #0");
    h.expect_state("db", 0, "stopping");
    h.expect_state("web", 0, "ready");
    assert_eq!(launches(&h), 4);
    h.advance(60 * S);
    h.expect_state("db", 0, "stopped");
}

/// verifies: C-3a; spec: §8.6
#[test]
fn commands_on_one_instance_take_effect_in_order() {
    let mut h = running(&one_group(1, "", ""));
    h.respond.stop = Some((10 * S, StopAnswer::Exit(ExitStatus::Code(0))));
    h.command("stop a");
    h.command("start a");
    h.command("stop a");
    h.command("restart a");
    h.expect_state("a", 0, "stopping");
    h.advance(10 * S); // stopped, then started
    h.expect_state("a", 0, "stopping"); // the second stop
    assert_eq!(launches(&h), 2);
    h.advance(10 * S); // stopped, then restarted
    h.expect_state("a", 0, "ready");
    assert_eq!(launches(&h), 3);
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 2);
}

/// verifies: C-3c, C-1c; spec: §8.6, §6.3
#[test]
fn shutdown_drops_pending_commands_and_a_restart_does_not_relaunch() {
    let mut h = running(&one_group(1, "", ""));
    h.respond.stop = None;
    h.command("@reply=r restart a"); // in its stop phase
    h.command("@reply=q stop a"); // pending
    h.command("shutdown");
    assert!(h.logged("`stop` dropped: shutdown"));
    let dropped = h
        .replies()
        .into_iter()
        .filter(|(_, r)| matches!(r, Reply::Done { ok: false, message } if message.contains("dropped: shutdown")))
        .count();
    assert_eq!(dropped, 2);
    h.crash("a", 0, ExitStatus::Code(0));
    h.expect_state("a", 0, "stopped");
    assert_eq!(launches(&h), 1, "the restart did not relaunch");
    assert_eq!(h.exit_code(), Some(0));
    // Later commands are rejected.
    h.command("@reply=z start a");
    assert!(matches!(
        h.replies().pop().unwrap().1,
        Reply::Done { ok: false, .. }
    ));
}

/// verifies: C-3c; spec: §6.2 step 7
#[test]
fn commands_are_rejected_while_starting_except_shutdown() {
    let mut h = Harness::new(&one_group(1, "", ""));
    h.respond.ready = None;
    h.start();
    h.command("@reply=r stop a");
    assert!(matches!(
        h.replies().pop().unwrap().1,
        Reply::Done { ok: false, message } if message.contains("still starting")
    ));
    h.expect_state("a", 0, "starting");
    h.command("shutdown");
    // A requested shutdown is not a failure, even this early.
    assert_eq!(h.exit_code(), Some(0));
    assert_eq!(launches(&h), 1);
}

/// verifies: C-2a, CLI-3; spec: §8.5
#[test]
fn abort_is_an_orderly_shutdown_with_exit_code_2() {
    let mut h = running(&two_stages("", "", ""));
    h.command("abort the token service is gone");
    assert!(
        h.logs()
            .iter()
            .any(|r| r.level == LogLevel::Critical
                && r.message.contains("the token service is gone"))
    );
    let _ = expect!(h, Effect::Stop { slot, .. } if slot.slot == h.slot("web", 0).slot);
    let _ = expect!(h, Effect::Stop { slot, .. } if slot.slot == h.slot("db", 0).slot);
    assert_eq!(h.exit_code(), Some(2));
}

/// verifies: C-1b, C-1c; spec: §8.4
#[test]
fn selectors_pick_by_group_index_pid_and_pinned_value() {
    let cfg = two_stages(
        "",
        "",
        "args = \"${port}\"\n[process.web.vars]\nport = { counter = { start = 8000 } }",
    );
    let mut h = running(&cfg);
    let pid = h.pid("web", 0).unwrap();
    h.command(&format!("stop web {pid}"));
    h.expect_state("web", 0, "stopped");
    h.expect_state("web", 1, "ready");
    h.command("stop web port=8001");
    h.expect_state("web", 1, "stopped");
    h.command("start web #0");
    h.expect_state("web", 0, "ready");
    h.command("stop *");
    h.expect_state("db", 0, "stopped");
    h.expect_state("web", 0, "stopped");

    // A selector that matches nothing is logged, ignored, and answered.
    for line in [
        "stop web port=9",
        "stop nosuch",
        "stop web #7",
        &format!("stop web {pid}"),
    ] {
        h.mark();
        h.command(&format!("@id=4 @reply=rq {line}"));
        let Effect::Reply { to, reply } = expect!(h, Effect::Reply { .. }) else {
            unreachable!()
        };
        assert_eq!(to.id, Some(4));
        assert!(matches!(reply, Reply::Done { ok: false, .. }), "{line}");
        assert!(h.logged("command ignored"));
    }
}

/// verifies: C-1b; spec: §8.4
///
/// `group#index` is one word, as the log prints it, so a shell does not
/// take it for a comment. It means what `group #index` means, wherever a
/// selector stands; where only a group can stand it is refused.
#[test]
fn one_word_names_an_instance() {
    let parse = |line: &str| pinout_core::control::parse::parse(line.as_bytes(), &Source::Queue);
    for (one, two) in [
        ("stop web#1", "stop web #1"),
        ("start web#0", "start web #0"),
        ("restart web#12", "restart web #12"),
        ("tap-output web#0", "tap-output web #0"),
        ("set web#1 level=debug a=b", "set web #1 level=debug a=b"),
    ] {
        let (a, b) = (parse(one).command.unwrap(), parse(two).command.unwrap());
        assert_eq!(a, b, "{one}");
        // What pinout writes is the form every release reads.
        assert_eq!(pinout_core::control::parse::render(&a), two);
    }
    for (line, why) in [
        ("stop web#", "index \"\" is not a number"),
        ("stop web#x", "index \"x\" is not a number"),
        ("stop web#1#2", "index \"1#2\" is not a number"),
        ("stop #1", "not a group name"),
        ("stop web#1 #2", "takes no further qualifier"),
        ("stop web#1 port=8001", "takes no further qualifier"),
        ("start web#1 2", "not a group name"),
        ("scale web#1 2", "not a group name"),
        ("reload web#1", "not a group name"),
        ("loglevel debug web#1", "not a group name"),
        ("tap q#1", "not an object name"),
        ("set web#1", "usage: set"),
    ] {
        let e = parse(line).command.unwrap_err();
        assert!(e.0.contains(why), "{line}: {}", e.0);
    }

    let mut h = running(&two_stages("", "", ""));
    h.command("stop web#1");
    h.expect_state("web", 0, "ready");
    h.expect_state("web", 1, "stopped");
}

/// verifies: C-1, C-1a, C-1c; spec: §8.2, §8.3
#[test]
fn commands_are_logged_with_their_source_and_answered() {
    let mut h = running(&one_group(1, "", ""));
    h.command("@id=17 @reply=pinout_reply_demo_9_1 @from=cli:9 restart a");
    assert!(h.logs().iter().any(|r| r.audit
        && r.message
            == "command from cli:9: @id=17 @reply=pinout_reply_demo_9_1 @from=cli:9 restart a"));
    let replies = h.replies();
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies[0].1.to_json(&replies[0].0),
        r#"{"v":1,"id":17,"phase":"accepted"}"#
    );
    assert_eq!(
        replies[1].1.to_json(&replies[1].0),
        r#"{"v":1,"id":17,"phase":"done","ok":true,"message":"restart: 1 done"}"#
    );

    // Malformed, unknown and not-yet-supported commands: logged with the
    // reason, answered if a reply was asked for, and otherwise ignored.
    for (line, reason) in [
        ("@reply=r frobnicate a", "unknown command"),
        ("@reply=r stop", "missing selector"),
        ("@reply=r approve 1", "no command 1 is held for approval"),
    ] {
        h.command(line);
        let (_, reply) = h.replies().pop().unwrap();
        assert!(
            matches!(&reply, Reply::Done { ok: false, message } if message.contains(reason)),
            "{line}: {reply:?}"
        );
        assert!(
            h.logs()
                .iter()
                .any(|r| r.audit && r.message.contains("rejected"))
        );
    }
    h.expect_state("a", 0, "ready");
}

/// verifies: I-6; spec: §8.1
#[test]
fn a_group_control_queue_accepts_only_what_it_allows() {
    let cfg = one_group(1, "", "control = { allow = [\"restart\"] }");
    let mut h = running(&cfg);
    assert_eq!(h.core.objects().group_controls.len(), 1);
    let from_group = |line: &str| {
        Event::Command(pinout_core::control::parse::parse(
            line.as_bytes(),
            &Source::Group("a".into()),
        ))
    };
    h.event(from_group("@from=cli:1 shutdown"));
    h.expect_app(AppDisplay::Running);
    assert!(h.logged("group `a` may not send `shutdown`"));
    h.event(from_group("restart a"));
    assert_eq!(launches(&h), 2);
}

/// verifies: I-7, I-6, C-1c; spec: §8.1, §8.5, §8.8
///
/// With `approve = true`, what a group's queue may send is held until an
/// operator approves or denies it; `status` and output taps are answered
/// at once. The
/// requester hears nothing until then, and the group cannot decide on its
/// own commands.
#[test]
fn a_group_command_is_held_until_approved_or_denied() {
    use pinout_core::status::RuntimeInput;
    let cfg = one_group(
        1,
        "",
        "control = { allow = [\"restart\", \"status\", \"approve\", \"tap-output\", \
         \"untap-output\"], approve = true }",
    );
    let mut h = running(&cfg);
    let from_group = |line: &str| {
        Event::Command(pinout_core::control::parse::parse(
            line.as_bytes(),
            &Source::Group("a".into()),
        ))
    };
    let replies_to = |h: &Harness, q: &str| -> Vec<String> {
        h.replies()
            .iter()
            .filter(|(to, _)| to.queue == q)
            .map(|(to, r)| r.to_json(to))
            .collect()
    };

    // Looking is not held.
    h.event(from_group("@reply=gs status"));
    assert!(!replies_to(&h, "gs").is_empty());
    h.event(from_group("@reply=gt tap-output a"));
    assert!(!replies_to(&h, "gt").is_empty());
    h.event(from_group("@reply=gu untap-output 99"));
    assert!(!replies_to(&h, "gu").is_empty());

    h.event(from_group("@id=5 @reply=ga restart a"));
    h.event(from_group("@reply=gb restart a#0"));
    assert_eq!(launches(&h), 1);
    assert!(replies_to(&h, "ga").is_empty(), "no reply while held");
    assert!(h.logs().iter().any(|r| r.audit
        && r.message
            == "command 1 from group:a held for approval: restart a \
                (`pinout ctl demo approve 1` or `deny 1`)"));
    h.advance(Duration::from_secs(30));
    let doc = h.core.status(h.now(), 1, &RuntimeInput::default());
    let held: Vec<(u64, String, u64)> = doc
        .held
        .iter()
        .map(|d| (d.id, d.command.clone(), d.age_s))
        .collect();
    assert_eq!(
        held,
        [
            (1, "restart a".to_owned(), 30),
            (2, "restart a#0".to_owned(), 30)
        ]
    );
    assert!(
        doc.to_text()
            .contains("held 1 from group a for 30s: restart a\n")
    );

    // The group cannot approve its own command.
    h.event(from_group("@reply=gc approve 1"));
    assert!(replies_to(&h, "gc")[0].contains("may not decide on its own commands"));

    // Approved: it runs, and its requester gets its replies.
    h.command("@reply=op approve 1");
    assert_eq!(
        replies_to(&h, "op"),
        [
            r#"{"v":1,"phase":"accepted"}"#,
            r#"{"v":1,"phase":"done","ok":true,"message":"approved 1: restart a"}"#
        ]
    );
    assert_eq!(launches(&h), 2);
    let ga = replies_to(&h, "ga");
    assert_eq!(ga.len(), 2, "{ga:?}");
    assert_eq!(ga[0], r#"{"v":1,"id":5,"phase":"accepted"}"#);
    assert!(ga[1].contains(r#""ok":true"#), "{ga:?}");
    assert!(h.logged("command 1 from group:a approved by queue: restart a"));

    // Denied: it never runs, and its requester is told.
    h.command("@from=cli:7 @reply=op2 deny 2");
    assert!(replies_to(&h, "op2")[1].contains("denied 2: restart a#0"));
    assert_eq!(
        replies_to(&h, "gb"),
        [r#"{"v":1,"phase":"done","ok":false,"message":"denied by cli:7"}"#]
    );
    assert_eq!(launches(&h), 2);
    h.command("@reply=op3 approve 2");
    assert!(replies_to(&h, "op3")[0].contains("no command 2 is held"));
    let doc = h.core.status(h.now(), 1, &RuntimeInput::default());
    assert!(doc.held.is_empty());
    assert!(doc.to_json().get("held").is_none());

    // A command still held at shutdown is answered.
    h.event(from_group("@reply=gd restart a"));
    h.signal(Sig::Term);
    assert_eq!(
        replies_to(&h, "gd"),
        [
            r#"{"v":1,"phase":"done","ok":false,"message":"not approved before the application shut down"}"#
        ]
    );
    assert!(h.logged("1 command(s) held for approval dropped at shutdown"));
}

/// verifies: I-7; spec: §8.8
///
/// An approved command is checked against the group's `allow` as it is
/// then: a reload may have taken the permission away.
#[test]
fn an_approved_command_is_checked_against_the_allow_list_of_the_day() {
    let cfg = |allow: &str| {
        one_group(
            1,
            "",
            &format!("control = {{ allow = [{allow}], approve = true }}"),
        )
    };
    let mut h = running(&cfg("\"restart\""));
    h.event(Event::Command(pinout_core::control::parse::parse(
        b"@reply=g restart a",
        &Source::Group("a".into()),
    )));
    h.reload(&cfg("\"status\""));
    let before = launches(&h);
    h.command("@reply=op approve 1");
    let all = h.replies();
    let text = |q: &str| -> Vec<String> {
        all.iter()
            .filter(|(to, _)| to.queue == q)
            .map(|(to, r)| r.to_json(to))
            .collect()
    };
    assert!(
        text("op")[1].contains(r#""ok":false"#)
            && text("op")[1].contains("1 not run: group `a` may no longer send `restart`"),
        "{:?}",
        text("op")
    );
    assert!(text("g")[0].contains("may no longer send `restart`"));
    assert_eq!(launches(&h), before);
}

/// verifies: I-7; spec: §8.8
#[test]
fn at_most_sixty_four_commands_are_held() {
    let cfg = one_group(1, "", "control = { allow = [\"restart\"], approve = true }");
    let mut h = running(&cfg);
    for _ in 0..pinout_core::control::held::MAX_HELD {
        h.event(Event::Command(pinout_core::control::parse::parse(
            b"restart a",
            &Source::Group("a".into()),
        )));
    }
    h.event(Event::Command(pinout_core::control::parse::parse(
        b"@reply=g restart a",
        &Source::Group("a".into()),
    )));
    let (_, last) = h.replies().pop().unwrap();
    assert!(
        matches!(&last, Reply::Done { ok: false, message } if message.starts_with("64 commands are already held")),
        "{last:?}"
    );
    // Deciding on one makes room again.
    h.command("deny 1");
    h.event(Event::Command(pinout_core::control::parse::parse(
        b"restart a",
        &Source::Group("a".into()),
    )));
    assert!(h.logged("command 65 from group:a held for approval"));
}

// ------------------------------------------------------------ signals (§8.7)

/// verifies: C-6, C-6c, CLI-3; spec: §8.8
#[test]
fn a_signal_shuts_down_or_aborts_startup() {
    let mut h = running(&two_stages("", "", ""));
    h.signal(Sig::Term);
    assert_eq!(h.exit_code(), Some(0));

    let mut h = Harness::new(&two_stages("", "", ""));
    h.respond.ready = None;
    h.start();
    h.signal(Sig::Int);
    // Only the stage started so far is stopped.
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 1);
    assert_eq!(h.exit_code(), Some(2));

    // Before the objects exist: they are created and destroyed, nothing runs.
    let mut h = Harness::new(&two_stages("", "", ""));
    h.respond.objects = None;
    h.start();
    h.signal(Sig::Term);
    h.event(Event::ObjectsCreated(Ok(())));
    let _ = expect!(h, Effect::DestroyObjects);
    assert_eq!(h.exit_code(), Some(2));
    assert_eq!(launches(&h), 0);
}

/// verifies: C-6a, CLI-3; spec: §6.3
#[test]
fn a_second_signal_escalates() {
    let cfg = two_stages("[app.hooks]\nat_exit = [\"x\"]", "", "");
    let mut h = running(&cfg);
    h.respond.stop = None;
    h.signal(Sig::Term);
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 2);
    h.mark();
    h.signal(Sig::Int);
    // SIGKILL for every remaining instance, of every stage.
    assert_eq!(
        h.unseen()
            .iter()
            .filter(|e| matches!(e, Effect::Kill { .. }))
            .count(),
        3
    );
    // at_exit is skipped; objects are destroyed; exit 2.
    expect_none!(h, Effect::RunHooks { .. });
    let _ = expect!(h, Effect::DestroyObjects);
    assert_eq!(h.exit_code(), Some(2));
}

/// verifies: C-6a, P-10b; spec: §6.3
#[test]
fn escalation_does_not_wait_for_ever() {
    let mut h = running(&one_group(2, "", ""));
    h.respond.stop = None;
    h.respond.kill = None;
    h.signal(Sig::Term);
    h.signal(Sig::Term);
    assert_eq!(h.exit_code(), None);
    h.advance(5 * S);
    assert_eq!(h.exit_code(), Some(2));
}

/// verifies: C-6b; spec: §8.8
#[test]
fn sighup_reloads_once_running_and_is_ignored_before() {
    let config = one_group(1, "", "");
    let mut h = Harness::new(&config);
    h.signal(Sig::Hup);
    assert!(h.logged("SIGHUP ignored"));
    expect_none!(h, Effect::LoadConfig { .. });
    h.start();
    h.signal(Sig::Hup);
    let _ = expect!(h, Effect::LoadConfig { .. });
    assert!(h.logged("nothing changed"));
    h.expect_app(AppDisplay::Running);
    h.expect_state("a", 0, "ready");
}

/// verifies: ST-3; spec: §6.3
#[test]
fn a_stage_that_will_not_stop_is_killed_at_the_ceiling() {
    let cfg = two_stages("[app.control]\nstage_stop_timeout = \"2m\"", "", "");
    let mut h = running(&cfg);
    h.respond.stop = None;
    h.command("shutdown");
    h.advance(119 * S);
    expect_none!(h, Effect::Kill { .. });
    h.expect_state("db", 0, "ready");
    h.respond.stop = Some((Duration::ZERO, StopAnswer::Exit(ExitStatus::Code(0))));
    h.advance(S);
    // The rest of that stage is killed, and shutdown carries on.
    assert_eq!(h.count(|e| matches!(e, Effect::Kill { .. })), 2);
    assert_eq!(h.exit_code(), Some(0));
}

/// verifies: NF-6, NF-6a; spec: §15.2
#[test]
fn a_panicked_task_becomes_an_orderly_abort() {
    let mut h = running(&two_stages("", "", ""));
    h.event(Event::TaskPanicked("output:web#1".into()));
    let _ = expect!(h, Effect::Stop { .. });
    let _ = expect!(h, Effect::DestroyObjects);
    assert_eq!(h.exit_code(), Some(2));
}

// ----------------------------------------------- generations and timers (§8.6)

/// verifies: C-3, P-10c; spec: §8.6, §1.3
#[test]
fn news_of_an_earlier_generation_is_ignored() {
    let mut h = running(&one_group(1, "", ""));
    let old = h.slot("a", 0);
    h.respond.ready = None;
    h.respond.stop = None;
    h.command("restart a");
    h.event(Event::Exited(old, ExitStatus::Code(0)));
    let new = h.slot("a", 0);
    assert_ne!(old, new);
    h.expect_state("a", 0, "starting");
    // A check that passed for the process since replaced.
    h.event(Event::Readiness(old, CheckOutcome::Ok));
    h.expect_state("a", 0, "starting");
    h.event(Event::OnReady(old, ActionsOutcome::default()));
    h.event(Event::OnStopDone(old));
    h.event(Event::StopDetached(old));
    h.event(Event::LaunchFailed(old, LaunchFailure::Cancelled));
    h.expect_state("a", 0, "starting");
    h.event(Event::Readiness(new, CheckOutcome::Ok));
    h.expect_state("a", 0, "ready");
    // A cancelled timer that fires anyway.
    h.event(Event::Timer(
        TimerKey::Backoff(new.slot),
        pinout_core::event::Epoch(1),
    ));
    h.event(Event::Timer(
        TimerKey::StageStop,
        pinout_core::event::Epoch(99),
    ));
    h.expect_state("a", 0, "ready");
    assert_eq!(launches(&h), 2);
}

/// verifies: P-5, C-2b; spec: §7.3, DESIGN §7.3
#[test]
fn a_stop_during_the_pre_check_cancels_the_launch() {
    let mut h = running(&one_group(1, "", ""));
    h.respond.launch = Some((10 * S, LaunchAnswer::Spawn));
    h.crash("a", 0, CRASH);
    h.advance(S);
    assert_eq!(h.slot_state("a", 0), SlotState::Launching);
    h.mark();
    h.command("stop a");
    let _ = expect!(h, Effect::Cancel { .. });
    // The launch task answers `Cancelled`; no process was made.
    h.advance(10 * S);
    h.expect_state("a", 0, "stopped");
    expect_none!(h, Effect::Stop { .. });

    // If the cancel comes too late, the process that was spawned is stopped.
    h.respond.launch = None; // answered by hand
    h.command("start a");
    assert_eq!(h.slot_state("a", 0), SlotState::Launching);
    let slot = h.slot("a", 0);
    // A stop queues behind the start in progress (C-3a); a shutdown
    // does not wait.
    h.mark();
    h.command("shutdown");
    let _ = expect!(h, Effect::Cancel { .. });
    assert_eq!(h.exit_code(), None, "the launch task has not answered yet");
    h.event(Event::Spawned(slot, 778));
    let _ = expect!(h, Effect::Stop { pid: 778, .. });
    h.expect_state("a", 0, "stopped");
    assert_eq!(h.exit_code(), Some(0));
}

// ------------------------------------------------------- scaling (§7.7, P2)

/// verifies: ST-4; spec: §6.2 step 8
#[test]
fn starts_and_stops_respect_the_parallelism_limit() {
    let cfg = one_group(5, "[app.control]\nparallel = 2", "");
    let mut h = Harness::new(&cfg);
    h.respond.ready = None;
    h.start();
    assert_eq!(launches(&h), 2);
    h.event(Event::Readiness(h.slot("a", 0), CheckOutcome::Ok));
    assert_eq!(launches(&h), 3);
    for i in 1..5 {
        h.event(Event::Readiness(h.slot("a", i), CheckOutcome::Ok));
    }
    h.expect_app(AppDisplay::Running);
    assert_eq!(launches(&h), 5);

    h.respond.stop = None;
    h.command("shutdown");
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 2);
    h.crash("a", 0, ExitStatus::Code(0));
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 3);
    h.respond.stop = Some((Duration::ZERO, StopAnswer::Exit(ExitStatus::Code(0))));
    for i in 1..5 {
        if h.pid("a", i).is_some() {
            h.crash("a", i, ExitStatus::Code(0));
        }
    }
    assert_eq!(h.exit_code(), Some(0));
}

/// verifies: S-9, C-2f, NS-3b; spec: §7.7
#[test]
fn scale_adds_new_slots_and_removes_the_highest_ones() {
    let cfg = one_group(
        2,
        "",
        "args = \"${port}\"\n[process.a.vars]\nport = { counter = { start = 100 } }",
    );
    let mut h = running(&cfg);
    let ports = |h: &Harness| -> Vec<String> {
        h.effects()
            .iter()
            .filter_map(|e| match e {
                Effect::Launch { plan, .. } => Some(plan.argv.last().unwrap().text.clone()),
                _ => None,
            })
            .collect()
    };
    h.command("@reply=r scale a 4");
    assert_eq!(h.core.slots().len(), 4);
    h.expect_state("a", 3, "ready");
    assert_eq!(ports(&h), ["100", "101", "102", "103"]);
    assert!(matches!(
        h.replies().pop().unwrap().1,
        Reply::Done { ok: true, .. }
    ));

    h.mark();
    h.command("scale a 1");
    // Highest-numbered first, with their stop sequence; then deleted.
    assert_eq!(
        h.unseen()
            .iter()
            .filter(|e| matches!(e, Effect::Stop { .. }))
            .count(),
        3
    );
    assert_eq!(h.core.slots().len(), 1);
    h.expect_state("a", 0, "ready");

    // Counters draw new values; indices are not reused.
    h.command("scale a 2");
    assert_eq!(ports(&h).last().unwrap(), "104");
    assert!(h.core.slot_view("a", 4).is_some());
    assert!(h.core.slot_view("a", 1).is_none());
}

/// verifies: S-9a, BB-6, C-2d, P-16, P-16a; spec: §11.4, §8.5
#[test]
fn start_with_a_count_makes_new_instances_with_overrides_up_to_the_limit() {
    let cfg = one_group(
        1,
        "",
        "max_instances = 3\nargs = \"${hub} ${n}\"\n[process.a.vars]\nhub = \"mq1\"\nn = { counter = { start = 1 } }",
    );
    let mut h = running(&cfg);
    h.command("start a 2 hub=mq3");
    assert_eq!(h.core.slots().len(), 3);
    let args: Vec<String> = h
        .effects()
        .iter()
        .filter_map(|e| match e {
            Effect::Launch { plan, .. } => Some(plan.display_command()),
            _ => None,
        })
        .collect();
    assert_eq!(args, ["/bin/a mq1 1", "/bin/a mq3 2", "/bin/a mq3 3"]);
    // The override matches as a selector value.
    h.command("stop a hub=mq3");
    h.expect_state("a", 0, "ready");
    h.expect_state("a", 2, "stopped");

    // Beyond the limit: rejected as a whole, with the limit and the count.
    for line in ["@reply=r start a 1", "@reply=r scale a 4"] {
        h.command(line);
        let (_, reply) = h.replies().pop().unwrap();
        assert!(
            matches!(&reply, Reply::Done { ok: false, message }
                if message.contains("max_instances is 3") && message.contains("current count is 3")),
            "{reply:?}"
        );
    }
    assert_eq!(h.core.slots().len(), 3);

    // Built-ins and object names can't be overridden.
    h.command("scale a 1");
    h.command("@reply=r start a 1 pinout.pid=1");
    assert!(matches!(
        h.replies().pop().unwrap().1,
        Reply::Done { ok: false, .. }
    ));
    assert_eq!(h.core.slots().len(), 1);
}

/// verifies: P-9, P-9a, C-2e; spec: §7.7
#[test]
fn a_group_restarts_in_batches_with_the_restart_sequence() {
    let cfg = one_group(
        5,
        "",
        "[process.a.restart_seq]\nbatch = 2\nsteps = [{ action = \"signal\", signal = \"SIGUSR1\" }]",
    );
    let mut h = running(&cfg);
    h.respond.ready = Some((10 * S, CheckOutcome::Ok));
    h.command("@reply=r restart a");
    let stops = |h: &Harness| h.count(|e| matches!(e, Effect::Stop { .. }));
    assert_eq!(stops(&h), 2);
    let Effect::Stop { steps, .. } = expect!(h, Effect::Stop { .. }) else {
        unreachable!()
    };
    assert!(matches!(
        steps[..],
        [pinout_core::plan::StepPlan {
            action: pinout_core::plan::StepPlanAction::Signal(s),
            ..
        }] if s.name == "SIGUSR1"
    ));
    h.expect_state("a", 0, "starting");
    h.expect_state("a", 2, "ready");
    h.advance(9 * S);
    assert_eq!(stops(&h), 2);
    h.advance(S); // the first batch is ready: the next begins
    assert_eq!(stops(&h), 4);
    assert!(
        !h.replies()
            .iter()
            .any(|(_, r)| matches!(r, Reply::Done { .. }))
    );
    h.advance(10 * S);
    assert_eq!(stops(&h), 5);
    h.advance(10 * S);
    assert_eq!(launches(&h), 10);
    assert!(matches!(
        h.replies().pop().unwrap().1,
        Reply::Done { ok: true, message } if message == "restart: 5 done"
    ));
    // A single instance restarts with the restart sequence too; a plain
    // stop uses the stop sequence.
    h.respond.ready = Some((Duration::ZERO, CheckOutcome::Ok));
    h.mark();
    h.command("stop a #0");
    let _ = expect!(h, Effect::Stop { steps, .. } if steps.len() == 2);
}

/// verifies: P-9a; spec: §7.7
#[test]
fn a_batch_waits_for_a_slot_in_backoff() {
    let cfg = one_group(2, "", "[process.a.restart_seq]\nbatch = 1");
    let mut h = running(&cfg);
    let stops = |h: &Harness| h.count(|e| matches!(e, Effect::Stop { .. }));
    h.respond.launch = Some((
        Duration::ZERO,
        LaunchAnswer::Fail(LaunchFailure::Spawn("no".into())),
    ));
    h.command("restart a");
    h.advance(S / 2);
    h.expect_state("a", 0, "backoff");
    assert_eq!(stops(&h), 1);
    h.expect_state("a", 1, "ready");
    // It comes up at the next try, and only then is the other one stopped.
    h.respond.launch = Some((Duration::ZERO, LaunchAnswer::Spawn));
    h.advance(10 * S);
    assert_eq!(stops(&h), 2);
    h.expect_state("a", 0, "ready");
    h.expect_state("a", 1, "ready");
}

/// verifies: S-5a, P-9a; spec: §7.7
#[test]
fn rolling_batches_are_capped_by_min_ready() {
    let cfg = one_group(
        4,
        "",
        "critical = { min_ready = 3 }\n[process.a.restart_seq]\nbatch = 3",
    );
    let mut h = running(&cfg);
    h.respond.ready = Some((10 * S, CheckOutcome::Ok));
    h.command("restart a");
    // 4 ready, 3 needed: one at a time.
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 1);
    h.advance(10 * S);
    assert_eq!(h.count(|e| matches!(e, Effect::Stop { .. })), 2);
    h.advance(100 * S);
    assert_eq!(launches(&h), 8);
    assert_eq!(h.exit_code(), None);
}

// ---------------------------------------------------------------- jobs (§13.3)

/// verifies: H-5, H-5a, H-5b; spec: §13.3
#[test]
fn jobs_run_at_a_fixed_rate_and_skip_an_overlapping_run() {
    let cfg = format!(
        "{}\n[job.push]\ninterval = \"60s\"\nworking_dir = \"/\"\ncommand = \"push\"\n",
        one_group(1, "", "")
    );
    let mut h = Harness::new(&cfg);
    h.respond.job = Some((90 * S, JobOutcome::Exited(ExitStatus::Code(1))));
    h.start();
    let runs = |h: &Harness| h.count(|e| matches!(e, Effect::RunJob { .. }));
    h.advance(59 * S);
    assert_eq!(runs(&h), 0, "the first run is one interval after Running");
    h.advance(S);
    assert_eq!(runs(&h), 1);
    h.advance(60 * S); // 120 s: the first run is still going
    assert_eq!(runs(&h), 1);
    assert!(h.logged("previous run still going; skipped"));
    h.advance(60 * S); // 180 s: it ended at 150 s, with a warning
    assert_eq!(runs(&h), 2);
    assert!(
        h.logs().iter().any(
            |r| r.level == LogLevel::Warning && r.message.contains("job `push`: exit status 1")
        )
    );
    h.command("shutdown");
    let _ = expect!(h, Effect::StopJobs);
    h.advance(600 * S);
    assert_eq!(runs(&h), 2, "jobs stop when shutdown begins");
}

/// A harness for one scheduled job, its wall clock starting at `start`
/// (a civil time in Paris time) and its zone Paris's.
fn scheduled(schedule: &str, start: jiff::civil::DateTime) -> Harness {
    let cfg = format!(
        "{}\n[job.nightly]\nschedule = \"{schedule}\"\nworking_dir = \"/\"\ncommand = \"compact\"\n",
        one_group(1, "", "")
    );
    let mut h = Harness::new(&cfg);
    let tz = jiff::tz::TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
    h.host.wall_origin = tz
        .to_ambiguous_timestamp(start)
        .earlier()
        .unwrap()
        .as_second();
    h.host.time_zone = Some(tz);
    h.start();
    h
}

/// Steps a minute at a time for `minutes`, and returns the local times of
/// the runs, as `YYYY-MM-DD HH:MM+hh`.
fn runs_over(h: &mut Harness, minutes: u32) -> Vec<String> {
    use pinout_core::host::Host as _;
    let mut seen = Vec::new();
    let mut runs = h.count(|e| matches!(e, Effect::RunJob { .. }));
    for _ in 0..minutes {
        h.advance(60 * S);
        let now = h.count(|e| matches!(e, Effect::RunJob { .. }));
        if now > runs {
            let wall = h.host.wall_clock(h.now());
            let z = wall.to_zoned_datetime(h.host.time_zone());
            seen.push(z.strftime("%Y-%m-%d %H:%M%:z").to_string());
            runs = now;
        }
    }
    seen
}

/// verifies: H-5c; spec: §13.3
///
/// A daily schedule in local time, across both changes of summer time: a
/// skipped time runs at the change, a repeated one once.
#[test]
fn a_scheduled_job_runs_on_local_time_through_summer_time() {
    use jiff::civil::date;
    let mut h = scheduled("30 2 * * *", date(2027, 3, 27).at(12, 0, 0, 0));
    assert!(h.logged("job `nightly`: next run at 2027-03-28 03:00 +02:00"));
    assert_eq!(
        runs_over(&mut h, 3 * 24 * 60),
        [
            "2027-03-28 03:00+02:00",
            "2027-03-29 02:30+02:00",
            "2027-03-30 02:30+02:00",
        ]
    );

    let mut h = scheduled("30 2 * * *", date(2027, 10, 30).at(12, 0, 0, 0));
    assert_eq!(
        runs_over(&mut h, 3 * 24 * 60),
        [
            "2027-10-31 02:30+02:00",
            "2027-11-01 02:30+01:00",
            "2027-11-02 02:30+01:00",
        ]
    );
    h.command("shutdown");
    let _ = expect!(h, Effect::StopJobs);
    assert!(
        runs_over(&mut h, 2 * 24 * 60).is_empty(),
        "jobs stop when shutdown begins"
    );
}

/// verifies: H-5c; spec: §13.3
///
/// The wall clock jumps forward three hours: the runs it skipped are one
/// run, within a minute, and the schedule goes on from the new time.
#[test]
fn a_clock_jump_gives_one_run_not_one_per_missed_time() {
    use jiff::civil::date;
    let mut h = scheduled("0 * * * *", date(2027, 5, 3).at(10, 15, 0, 0));
    assert_eq!(runs_over(&mut h, 60), ["2027-05-03 11:00+02:00"]);
    h.host.wall_origin += 3 * 3600;
    assert_eq!(
        runs_over(&mut h, 60),
        ["2027-05-03 14:16+02:00", "2027-05-03 15:00+02:00"]
    );
}

/// verifies: I-5; spec: §6.3
#[test]
fn tool_groups_start_after_the_stages_and_stop_first() {
    let cfg = format!(
        "{}\n[process.agent]\ntool = true\ninstances = 1\nworking_dir = \"/\"\nexec = \"/bin/agent\"\n",
        one_group(1, "", "")
    );
    let mut h = Harness::new(&cfg);
    h.start();
    let _ = expect!(h, Effect::Launch { plan, .. } if plan.group_name == "a");
    let _ = expect!(h, Effect::AppState(AppDisplay::Running));
    let _ = expect!(h, Effect::Launch { plan, .. } if plan.group_name == "agent" && plan.stage.is_none());
    h.expect_state("agent", 0, "ready");
    // `*` leaves tool groups out.
    h.command("stop *");
    h.expect_state("agent", 0, "ready");
    h.command("start *");
    h.mark();
    h.command("shutdown");
    let _ = expect!(h, Effect::Stop { slot, .. } if slot.slot == h.slot("agent", 0).slot);
    let _ = expect!(h, Effect::Stop { slot, .. } if slot.slot == h.slot("a", 0).slot);
    assert_eq!(h.exit_code(), Some(0));
}

/// verifies: NS-3, NS-7d; spec: §4.4, DESIGN §5.4
#[test]
fn an_instance_shell_variable_is_evaluated_off_the_supervisor() {
    let cfg = one_group(
        1,
        "",
        "args = \"${token}\"\n[process.a.vars]\ntoken = { shell = \"mint\", per = \"instance\" }",
    );
    let mut host = pinout_core::testing::host();
    host.shell_ok("mint", "t-1\n");
    let app = pinout_core::testing::app(&cfg, &host);
    let mut h = Harness::with_app(app, host);
    h.respond.eval = None;
    h.start();
    assert_eq!(h.slot_state("a", 0), SlotState::Evaluating);
    let Effect::EvalInstance { slot, job } = expect!(h, Effect::EvalInstance { .. }) else {
        unreachable!()
    };
    expect_none!(h, Effect::Launch { .. });
    // The runtime runs the job on a task, against its own host.
    let done = job.run(&h.host);
    h.event(Event::SlotEvaluated(slot, Box::new(done)));
    let _ = expect!(h, Effect::Launch { plan, .. } if plan.argv[1].text == "t-1");
    // The parts that need the pid go the same way.
    let Effect::EvalInstance { slot, job } = expect!(h, Effect::EvalInstance { .. }) else {
        unreachable!()
    };
    let done = job.run(&h.host);
    h.event(Event::SlotEvaluated(slot, Box::new(done)));
    h.expect_state("a", 0, "ready");
    // The pinned value survives a restart: the command runs once.
    h.respond.eval = Some(Duration::ZERO);
    h.command("restart a");
    h.expect_state("a", 0, "ready");
    let runs = h
        .host
        .shell_log
        .borrow()
        .iter()
        .filter(|c| *c == "mint")
        .count();
    assert_eq!(runs, 1);
}

/// verifies: SO-3, SO-3a; spec: §5.3, §5.5
#[test]
fn the_object_set_and_the_proc_lines_follow_the_processes() {
    let cfg = format!(
        "{}\n[objects]\nq1 = {{}}\nq2 = {{}}\n",
        one_group(2, "", "")
    );
    let mut h = running(&cfg);
    let set = h.core.objects().clone();
    assert_eq!(set.control, "pinout_ctl_demo_4242");
    let names: Vec<&str> = set.objects.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, ["q1", "q2"]);
    let pid = h.pid("a", 1).unwrap();
    assert_eq!(h.core.procs().len(), 2);
    assert!(h.core.procs().contains(&("a".to_owned(), 1, pid)));
    h.mark();
    h.crash("a", 1, CRASH);
    let _ = expect!(
        h,
        Effect::Manifest(pinout_core::event::ManifestChange::ProcRemoved { index: 1, .. })
    );
    assert_eq!(h.core.procs().len(), 1);
    h.advance(S);
    let _ = expect!(
        h,
        Effect::Manifest(pinout_core::event::ManifestChange::ProcAdded { index: 1, .. })
    );
    let _ = Time::ZERO;
}

/// verifies: BB-4, S-6, P-10b; spec: §11.4, §6.3
#[test]
fn max_runtime_expiring_during_startup_aborts_it() {
    // Two at a time, 25 s each: the first two expire while the last two
    // are still starting.
    let cfg = one_group(4, "[app.control]\nparallel = 2", "max_runtime = \"30s\"");
    for detach in [false, true] {
        let mut h = Harness::new(&cfg);
        h.respond.ready = Some((25 * S, CheckOutcome::Ok));
        if detach {
            h.respond.stop = Some((Duration::ZERO, StopAnswer::Detach));
        }
        h.start();
        h.advance(29 * S);
        h.expect_app(AppDisplay::Starting);
        // The stops wait their turn behind the two starts in progress.
        h.advance(30 * S);
        // Even an instance that can't be stopped doesn't stall startup.
        assert_eq!(h.exit_code(), Some(2), "detach: {detach}");
        assert!(h.logged("aborting startup"));
    }
}
