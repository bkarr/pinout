//! Reload scenarios (spec §9), run in the harness: every invariant of
//! `spec/lifecycle.qnt` and `spec/reload.qnt` is checked after every
//! event.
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
use pinout_core::event::{AppDisplay, Effect, Event, ExitStatus, ObjectFailure, Sig};
use pinout_core::reload::diff::{GroupChange, ObjectChange, diff};
use pinout_core::status::RuntimeInput;
use pinout_core::testing::Harness;
use pinout_core::{expect, expect_none};

const S: Duration = Duration::from_secs(1);

/// A config from parts: `objects` and `groups` are TOML, `stages` lists
/// `name: group group`.
fn config(stages: &[&str], objects: &str, groups: &str) -> String {
    let mut out = String::from("[app]\nid = \"demo\"\n[app.supervise]\ngive_up_after = 0\n");
    for s in stages {
        let (name, members) = s.split_once(':').unwrap();
        let list: Vec<String> = members
            .split_whitespace()
            .map(|g| format!("\"{g}\""))
            .collect();
        out.push_str(&format!(
            "[[stage]]\nname = \"{name}\"\ngroups = [{}]\n",
            list.join(", ")
        ));
    }
    out.push_str(objects);
    out.push_str(groups);
    out
}

fn group(name: &str, n: u32, extra: &str) -> String {
    format!(
        "[process.{name}]\ninstances = {n}\nworking_dir = \"/srv\"\nexec = \"/bin/{name}\"\n{extra}\n"
    )
}

fn queue(name: &str) -> String {
    format!("[objects.{name}]\n")
}

fn running(config: &str) -> Harness {
    let mut h = Harness::new(config);
    h.start();
    h.expect_app(AppDisplay::Running);
    h.mark();
    h
}

fn argv(h: &Harness, group: &str, index: u32) -> Vec<String> {
    let st = h.core.reload_state();
    st.slots
        .iter()
        .find(|s| s.group == group && s.index == index)
        .unwrap_or_else(|| panic!("no slot {group} #{index}"))
        .argv
        .clone()
}

fn exists(h: &Harness, group: &str, index: u32) -> bool {
    h.core
        .reload_state()
        .slots
        .iter()
        .any(|s| s.group == group && s.index == index)
}

fn launches(h: &Harness, group: &str) -> usize {
    h.effects()
        .iter()
        .filter(|e| matches!(e, Effect::Launch { plan, .. } if plan.group_name == group))
        .count()
}

/// verifies: C-7, C-7a; spec: §9
#[test]
fn a_reload_of_an_unchanged_config_touches_nothing() {
    let cfg = config(
        &["main: a b"],
        &queue("q1"),
        &(group("a", 2, "reads = [\"q1\"]") + &group("b", 1, "")),
    );
    let mut h = running(&cfg);
    let before = h.core.reload_state();
    h.reload(&cfg);
    assert_eq!(
        h.last_done(),
        Some((true, "done: nothing changed".to_owned()))
    );
    expect_none!(h, Effect::Launch { .. });
    expect_none!(h, Effect::Stop { .. });
    expect_none!(h, Effect::AddObjects { .. });
    assert_eq!(h.core.reload_state(), before);
}

/// verifies: C-7a, P-9c; spec: §9
#[test]
fn a_changed_group_is_restarted_in_place_and_an_unchanged_one_is_left_alone() {
    let old = config(
        &["main: a b"],
        "",
        &(group("a", 2, "args = \"v0\"") + &group("b", 1, "")),
    );
    let new = old.replace("v0", "v1");
    let mut h = running(&old);
    let b_pid = h.pid("b", 0);
    h.reload(&new);
    let (ok, message) = h.last_done().unwrap();
    assert!(ok, "{message}");
    assert!(message.contains("1 changed"), "{message}");
    for i in 0..2 {
        h.expect_state("a", i, "ready");
        assert_eq!(argv(&h, "a", i), ["/bin/a", "v1"]);
    }
    // Restarted in place: same slots, one more launch each.
    assert_eq!(launches(&h, "a"), 4);
    assert_eq!(h.pid("b", 0), b_pid);
    assert_eq!(launches(&h, "b"), 1);
}

/// verifies: C-7a, S-9; spec: §9
#[test]
fn a_changed_count_alone_scales_without_restarting() {
    let old = config(&["main: a"], "", &group("a", 2, ""));
    let mut h = running(&old);
    let pids = [h.pid("a", 0), h.pid("a", 1)];
    h.reload(&old.replace("instances = 2", "instances = 4"));
    assert!(h.last_done().unwrap().1.contains("1 scaled"));
    assert_eq!([h.pid("a", 0), h.pid("a", 1)], pids);
    h.expect_state("a", 2, "ready");
    h.expect_state("a", 3, "ready");
    h.reload(&old.replace("instances = 2", "instances = 1"));
    assert!(h.last_done().unwrap().0);
    assert_eq!(h.pid("a", 0), pids[0]);
    assert!(!exists(&h, "a", 1) && !exists(&h, "a", 2) && !exists(&h, "a", 3));
}

/// verifies: C-7a, C-7d, C-7e; spec: §9
#[test]
fn objects_are_created_before_their_users_start_and_destroyed_after_they_stopped() {
    let old = config(
        &["main: a b"],
        &(queue("q1") + &queue("q2")),
        &(group("a", 1, "reads = [\"q1\"]") + &group("b", 1, "reads = [\"q2\"]")),
    );
    let new = config(
        &["main: a c"],
        &(queue("q1") + &queue("q3")),
        &(group("a", 1, "reads = [\"q1\"]") + &group("c", 1, "reads = [\"q3\"]")),
    );
    let mut h = running(&old);
    h.reload(&new);
    let (ok, message) = h.last_done().unwrap();
    assert!(ok, "{message}");
    assert!(
        message.contains("1 new") && message.contains("1 removed"),
        "{message}"
    );
    // q3 is created before c is launched; b is stopped before q2 goes.
    let fx = h.effects();
    let at = |what: &str, pred: &dyn Fn(&Effect) -> bool| {
        fx.iter()
            .position(pred)
            .unwrap_or_else(|| panic!("no effect: {what}"))
    };
    let add = at("AddObjects", &|e| {
        matches!(e, Effect::AddObjects { objects, .. }
            if objects.objects.iter().map(|o| o.name.as_str()).eq(["q3"]))
    });
    let launch_c = at(
        "Launch c",
        &|e| matches!(e, Effect::Launch { plan, .. } if plan.group_name == "c"),
    );
    let stop_b = at("Stop b", &|e| matches!(e, Effect::Stop { .. }));
    let remove = at("RemoveObjects", &|e| {
        matches!(e, Effect::RemoveObjects(set)
            if set.objects.iter().map(|o| o.name.as_str()).eq(["q2"]))
    });
    assert!(add < launch_c, "q3 must exist before c starts");
    assert!(stop_b < remove, "b must be stopped before q2 is destroyed");
    assert!(!exists(&h, "b", 0));
    h.expect_state("c", 0, "ready");
    let st = h.core.reload_state();
    assert_eq!(
        st.objs.iter().map(String::as_str).collect::<Vec<_>>(),
        ["q1", "q3"]
    );
    // a was not touched.
    assert_eq!(launches(&h, "a"), 1);
}

/// verifies: C-7d; spec: §9
#[test]
fn a_removed_object_waits_for_the_last_process_that_uses_it() {
    let old = config(
        &["main: a"],
        &(queue("q1") + &queue("q2")),
        &group("a", 1, "reads = [\"q1\", \"q2\"]\nargs = \"v0\""),
    );
    let new = config(
        &["main: a"],
        &queue("q1"),
        &group("a", 1, "reads = [\"q1\"]\nargs = \"v1\""),
    );
    let mut h = running(&old);
    // The old process takes its time to stop.
    h.respond.stop = Some((
        5 * S,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.reload(&new);
    h.advance(2 * S);
    expect_none!(h, Effect::RemoveObjects(_));
    assert_eq!(h.core.reload_state().phase, "roll");
    h.advance(4 * S);
    let _ = expect!(h, Effect::RemoveObjects(_));
    assert!(h.last_done().unwrap().0);
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "v1"]);
}

/// verifies: C-7d; spec: §9
#[test]
fn a_changed_object_is_rejected_with_an_explanation_and_nothing_changes() {
    let old = config(
        &["main: a"],
        "[objects.q1]\nmax_depth = 10\n",
        &group("a", 1, "reads = [\"q1\"]\nargs = \"v0\""),
    );
    let new = old
        .replace("max_depth = 10", "max_depth = 20")
        .replace("v0", "v1");
    let mut h = running(&old);
    let before = h.core.reload_state();
    h.reload(&new);
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok);
    assert!(
        message.contains("object `q1` changed") && message.contains("cannot be changed in place"),
        "{message}"
    );
    assert_eq!(h.core.reload_state(), before);
    expect_none!(h, Effect::Stop { .. });
}

/// verifies: BB-7, C-7, C-7b; spec: §9, §11.5
///
/// Fan-outs are started once, with the application. A reload whose
/// config adds, removes or re-wires one is rejected with the reason and
/// changes nothing, instead of leaving the old fan-outs running under a
/// config that no longer describes them. `reload <group>` leaves
/// everything but its group alone, fan-outs included.
#[test]
fn a_reload_that_changes_the_fanouts_is_rejected_with_an_explanation() {
    let objects = "[objects.src]\n[objects.o1]\n[objects.o2]\n[objects.o3]\n";
    let fan = "[fanout.events]\nfrom = \"src\"\nto = [\"o1\", \"o2\"]\n";
    let old = config(
        &["main: a"],
        objects,
        &(group("a", 1, "args = \"v0\"") + fan),
    );
    let mut h = running(&old);
    let before = h.core.reload_state();
    for (change, what) in [
        (
            old.replace("to = [\"o1\", \"o2\"]", "to = [\"o1\", \"o3\"]"),
            "`events` changed",
        ),
        (
            old.replace(
                "to = [\"o1\", \"o2\"]",
                "to = [\"o1\", \"o2\"]\nblocking = [\"o1\"]",
            ),
            "`events` changed",
        ),
        (old.replace(fan, ""), "`events` removed"),
        (
            old.clone() + "[objects.s2]\n[fanout.more]\nfrom = \"s2\"\nto = [\"o3\"]\n",
            "`more` added",
        ),
    ] {
        // The group changes too: nothing of the reload is applied.
        h.reload(&change.replace("v0", "v1"));
        let (ok, message) = h.last_done().unwrap();
        assert!(!ok, "{what}: {message}");
        assert!(
            message.contains("rejected, nothing changed")
                && message.contains(&format!("the fan-outs changed ({what})"))
                && message.contains("restart the application"),
            "{what}: {message}"
        );
        assert_eq!(h.core.reload_state(), before, "{what}");
        assert_eq!(argv(&h, "a", 0), ["/bin/a", "v0"]);
    }
    expect_none!(h, Effect::Stop { .. });

    // An unchanged fan-out does not stand in the way of a reload.
    h.reload(&old.replace("v0", "v1"));
    assert!(h.last_done().unwrap().0);
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "v1"]);

    // `reload <group>` applies the group and nothing else.
    h.config = old.replace(fan, "").replace("v0", "v2");
    h.command("@reply=r reload a");
    assert!(h.last_done().unwrap().0, "{:?}", h.last_done());
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "v2"]);
    // The full reload of the same file is still refused.
    h.command("@reply=r reload");
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok && message.contains("`events` removed"), "{message}");
}

/// verifies: C-7; spec: §9
#[test]
fn a_config_with_errors_changes_nothing_and_the_errors_go_to_the_sender() {
    let old = config(&["main: a"], "", &group("a", 1, ""));
    let mut h = running(&old);
    let before = h.core.reload_state();
    h.reload(&old.replace(
        "exec = \"/bin/a\"",
        "exec = \"/bin/a\"\nrestart = \"sometimes\"",
    ));
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok);
    assert!(message.contains("nothing changed"), "{message}");
    assert!(message.contains("test.toml:"), "{message}");
    assert!(message.contains("restart"), "{message}");
    assert!(h.logged("reload: test.toml:"));
    assert_eq!(h.core.reload_state(), before);
    h.expect_state("a", 0, "ready");
}

/// verifies: C-7b; spec: §9
#[test]
fn reload_of_one_group_applies_only_that_group() {
    let old = config(
        &["main: a b"],
        "",
        &(group("a", 1, "args = \"a0\"") + &group("b", 1, "args = \"b0\"")),
    );
    let new = old.replace("a0", "a1").replace("b0", "b1");
    let mut h = running(&old);
    h.config.clone_from(&new);
    h.command("@reply=r reload b");
    assert!(h.last_done().unwrap().0);
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "a0"]);
    assert_eq!(argv(&h, "b", 0), ["/bin/b", "b1"]);
    assert_eq!(launches(&h, "a"), 1);
    // A full reload then applies the rest.
    h.command("@reply=r reload");
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "a1"]);
    assert_eq!(launches(&h, "b"), 2);

    h.command("@reply=r reload nosuch");
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok && message.contains("no group `nosuch`"), "{message}");
}

/// verifies: C-7b, C-7d; spec: §9
#[test]
fn reload_of_one_group_is_rejected_if_it_needs_an_object_that_does_not_exist() {
    let old = config(&["main: a"], "", &group("a", 1, ""));
    let new = config(
        &["main: a"],
        &queue("q9"),
        &group("a", 1, "reads = [\"q9\"]"),
    );
    let mut h = running(&old);
    h.config.clone_from(&new);
    h.command("@reply=r reload a");
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok && message.contains("uses object `q9`"), "{message}");
    expect_none!(h, Effect::Stop { .. });
}

/// verifies: C-7c; spec: §9
#[test]
fn a_changed_variable_changes_every_group_that_uses_it_and_no_other() {
    let vars = |v: &str| format!("[vars]\nlevel = \"{v}\"\nother = \"x\"\n");
    let groups = group("a", 1, "args = \"${level}\"")
        + &group("b", 1, "args = \"${other}\"")
        + &group("c", 1, "[process.c.env]\nLEVEL = \"${level}\"");
    let old = vars("one") + &config(&["main: a b c"], "", &groups);
    let new = vars("two") + &config(&["main: a b c"], "", &groups);
    let mut h = running(&old);
    let d = diff(&h.core.image(), &h.load_image(&new));
    assert!(matches!(d.group("a"), Some(GroupChange::Changed { .. })));
    assert_eq!(d.group("b"), Some(GroupChange::Untouched));
    assert!(matches!(d.group("c"), Some(GroupChange::Changed { .. })));
    h.reload(&new);
    assert!(h.last_done().unwrap().1.contains("2 changed"));
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "two"]);
    assert_eq!(launches(&h, "b"), 1);
    assert_eq!(launches(&h, "c"), 2);
}

/// verifies: C-7c, NS-2a; spec: §9
#[test]
fn surviving_instances_keep_their_pinned_values_and_counters_continue() {
    let cfg = |n: u32, v: &str| {
        config(
            &["main: a"],
            "",
            &group(
                "a",
                n,
                &format!(
                    "args = \"{v} ${{port}}\"\n[process.a.vars]\nport = {{ counter = {{ start = 9000 }} }}"
                ),
            ),
        )
    };
    let mut h = running(&cfg(2, "v0"));
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "v0", "9000"]);
    assert_eq!(argv(&h, "a", 1), ["/bin/a", "v0", "9001"]);
    // Changed and scaled: the two survivors keep their ports, the new
    // instance draws the next one.
    h.reload(&cfg(3, "v1"));
    assert!(h.last_done().unwrap().0);
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "v1", "9000"]);
    assert_eq!(argv(&h, "a", 1), ["/bin/a", "v1", "9001"]);
    assert_eq!(argv(&h, "a", 2), ["/bin/a", "v1", "9002"]);
}

/// verifies: C-7e; spec: §9
#[test]
fn new_groups_start_in_stage_order_and_later_shutdowns_use_the_new_order() {
    let old = config(&["base: a"], "", &group("a", 1, ""));
    let new = config(
        &["first: n1", "base: a", "last: n2"],
        "",
        &(group("a", 1, "") + &group("n1", 1, "") + &group("n2", 1, "")),
    );
    let mut h = running(&old);
    // n1 takes a while to become ready; n2 must wait for it.
    h.respond.ready = Some((3 * S, pinout_core::event::CheckOutcome::Ok));
    h.reload(&new);
    h.advance(S);
    let _ = expect!(h, Effect::Launch { plan, .. } if plan.group_name == "n1");
    expect_none!(h, Effect::Launch { plan, .. } if plan.group_name == "n2");
    assert_eq!(h.last_done(), None);
    h.advance(3 * S);
    let _ = expect!(h, Effect::Launch { plan, .. } if plan.group_name == "n2");
    h.advance(3 * S);
    assert!(h.last_done().unwrap().0);
    assert_eq!(launches(&h, "a"), 1);

    // Shutdown stops last, base, first.
    h.mark();
    h.command("shutdown");
    h.advance(S);
    let stops: Vec<String> = h
        .unseen()
        .iter()
        .filter_map(|e| match e {
            Effect::Notify(n) if n.name == "stage-stopped" => n.stage.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(stops, ["last", "base", "first"]);
    assert_eq!(h.exit_code(), Some(0));
}

/// verifies: C-7g; spec: §9
#[test]
fn requests_during_a_reload_are_queued_and_merged_into_one() {
    let cfg = |v: &str| config(&["main: a"], "", &group("a", 1, &format!("args = \"{v}\"")));
    let mut h = running(&cfg("v0"));
    h.respond.stop = Some((
        5 * S,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.config = cfg("v1");
    h.command("@id=1 @reply=r1 reload");
    h.advance(S);
    // Two more while the first is in progress: one reload does for both.
    h.config = cfg("v2");
    h.command("@id=2 @reply=r2 reload");
    h.config = cfg("v3");
    h.command("@id=3 @reply=r3 reload");
    assert!(h.logged("reload queued"));
    assert!(h.logged("reload merged"));
    assert!(h.core.reload_state().pending);
    h.advance(20 * S);
    assert_eq!(
        h.count(|e| matches!(e, Effect::LoadConfig { .. })),
        2,
        "one reload for the first request, one for the two queued"
    );
    let done: Vec<u64> = h
        .replies()
        .iter()
        .filter(|(_, r)| matches!(r, Reply::Done { ok: true, .. }))
        .filter_map(|(to, _)| to.id)
        .collect();
    assert_eq!(done, [1, 2, 3]);
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "v3"]);
    assert_eq!(launches(&h, "a"), 3);
}

/// verifies: C-7g; spec: §9
#[test]
fn a_reload_is_complete_only_when_what_it_started_is_up() {
    let old = config(&["main: a"], "", &group("a", 1, ""));
    let new = config(
        &["main: a b"],
        "",
        &(group("a", 1, "") + &group("b", 1, "")),
    );
    let mut h = running(&old);
    h.respond.ready = Some((10 * S, pinout_core::event::CheckOutcome::Ok));
    h.reload(&new);
    h.advance(5 * S);
    h.expect_state("b", 0, "starting");
    assert_eq!(h.last_done(), None);
    assert_eq!(h.core.reload_state().phase, "destroy");
    h.advance(6 * S);
    h.expect_state("b", 0, "ready");
    assert!(h.last_done().unwrap().0);

    // A slot that backs off counts as settled, and the reply says so.
    let newer = config(
        &["main: a b c"],
        "",
        &(group("a", 1, "") + &group("b", 1, "") + &group("c", 1, "")),
    );
    h.respond.ready = Some((S, pinout_core::event::CheckOutcome::Failed("no".into())));
    h.reload(&newer);
    h.advance(3 * S);
    let (ok, message) = h.last_done().unwrap();
    assert!(
        ok && message.contains("1 instance(s) backing off"),
        "{message}"
    );
}

/// verifies: C-7h, S-5a, P-9a; spec: §9, §7.7
#[test]
fn a_rolling_reload_keeps_min_ready_instances_up() {
    let cfg = |v: &str| {
        config(
            &["main: a"],
            "",
            &group(
                "a",
                4,
                &format!(
                    "args = \"{v}\"\ncritical = {{ min_ready = 3 }}\n[process.a.restart_seq]\nbatch = 4"
                ),
            ),
        )
    };
    let mut h = running(&cfg("v0"));
    h.respond.stop = Some((
        S,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.respond.ready = Some((S, pinout_core::event::CheckOutcome::Ok));
    h.config = cfg("v1");
    h.command("@reply=r reload");
    let mut least = 4;
    for _ in 0..40 {
        h.advance(S / 4);
        let ready = (0..4).filter(|i| h.state("a", *i) == "ready").count();
        least = least.min(ready);
    }
    assert_eq!(least, 3, "batch 4 is capped to one slot at a time");
    assert!(h.last_done().unwrap().0);
    for i in 0..4 {
        assert_eq!(argv(&h, "a", i), ["/bin/a", "v1"]);
    }
    h.expect_app(AppDisplay::Running);
}

/// verifies: C-7g, P-9a; spec: §9, §7.7
#[test]
fn a_reload_during_a_rolling_restart_waits_for_its_batches() {
    let cfg = |v: &str| {
        config(
            &["main: a"],
            "",
            &group(
                "a",
                3,
                &format!("args = \"{v}\"\n[process.a.restart_seq]\nbatch = 1"),
            ),
        )
    };
    let mut h = running(&cfg("v0"));
    h.respond.stop = Some((
        S,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.command("@reply=r1 restart a");
    h.advance(S / 2);
    h.config = cfg("v1");
    h.command("@reply=r2 reload");
    // Never more than one slot down, whoever restarts it.
    for _ in 0..60 {
        h.advance(S / 4);
        let down = (0..3).filter(|i| h.state("a", *i) != "ready").count();
        assert!(down <= 1, "{down} slots down at once");
    }
    let done = h
        .replies()
        .iter()
        .filter(|(_, r)| matches!(r, Reply::Done { ok: true, .. }))
        .count();
    assert_eq!(done, 2);
    for i in 0..3 {
        h.expect_state("a", i, "ready");
        assert_eq!(argv(&h, "a", i), ["/bin/a", "v1"]);
    }
}

/// verifies: C-7g, P-9a, S-9; spec: §9, §7.7
///
/// Found by the random events of `core_props` in CI: a slot that is scaled
/// away before its batch comes up was waited for forever, by the restart
/// and by every reload after it.
#[test]
fn slots_scaled_away_during_a_rolling_restart_hold_up_nothing() {
    let cfg = |v: &str| {
        config(
            &["main: a"],
            "",
            &group(
                "a",
                4,
                &format!("args = \"{v}\"\n[process.a.restart_seq]\nbatch = 1"),
            ),
        )
    };
    let mut h = running(&cfg("v0"));
    h.respond.stop = Some((
        S,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.respond.ready = Some((4 * S, pinout_core::event::CheckOutcome::Ok));
    h.command("@reply=r1 restart a");
    h.advance(S / 2);
    h.command("scale a 2");
    h.advance(30 * S);
    let (ok, message) = h.last_done().expect("the restart is answered");
    assert!(!ok && message == "restart: 2 done, 2 failed", "{message}");
    assert_eq!(h.core.slots().len(), 2);

    h.config = cfg("v1").replacen("instances = 4", "instances = 2", 1);
    h.command("@reply=r2 reload");
    h.advance(30 * S);
    let (ok, message) = h.last_done().expect("the reload is answered");
    assert!(ok, "{message}");
    for i in 0..2 {
        h.expect_state("a", i, "ready");
        assert_eq!(argv(&h, "a", i), ["/bin/a", "v1"]);
    }
}

/// verifies: C-7, P-9a, S-9; spec: §9, §7.7
#[test]
fn a_rolling_restart_does_not_bring_back_what_a_reload_removes() {
    let cfg = |n: u32| {
        config(
            &["main: a"],
            "",
            &group("a", n, "[process.a.restart_seq]\nbatch = 1"),
        )
    };
    let mut h = running(&cfg(3));
    h.respond.stop = Some((
        3 * S,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.command("@reply=r1 restart a");
    h.advance(2 * S);
    // The reload stops slots 1 and 2 at once; the next batch is slot 1,
    // while it is still stopping.
    h.config = cfg(1);
    h.command("@reply=r2 reload");
    h.advance(60 * S);
    assert_eq!(h.core.slots().len(), 1);
    h.expect_state("a", 0, "ready");
    let done = h
        .replies()
        .iter()
        .filter(|(_, r)| matches!(r, Reply::Done { .. }))
        .count();
    assert_eq!(done, 2);
}

/// verifies: C-7h, P-9a, S-9; spec: §9, §7.7
///
/// Found by the random events of `core_props`: the batch was right when it
/// began, and the check of its size must not object when the group shrinks
/// meanwhile (the harness runs the checks after every event).
#[test]
fn a_group_can_be_scaled_down_while_a_reload_restarts_a_batch() {
    let cfg = |v: &str| {
        config(
            &["main: a"],
            "",
            &group(
                "a",
                5,
                &format!(
                    "args = \"{v}\"\ncritical = {{ min_ready = 1 }}\n[process.a.restart_seq]\nbatch = 2"
                ),
            ),
        )
    };
    let mut h = running(&cfg("v0"));
    h.respond.ready = Some((4 * S, pinout_core::event::CheckOutcome::Ok));
    h.config = cfg("v1");
    h.command("@reply=r reload");
    assert_eq!((h.state("a", 0), h.state("a", 1)), ("starting", "starting"));
    h.command("scale a 2");
    h.advance(60 * S);
    assert!(h.last_done().unwrap().0);
    h.expect_app(AppDisplay::Running);
}

/// verifies: C-7, C-3, S-9; spec: §9, §8.6
#[test]
fn commands_leave_alone_what_a_reload_is_removing() {
    let cfg = |n: u32| config(&["main: a"], "", &group("a", n, ""));
    for (command, message) in [
        ("restart a", "restart: 1 done, 2 failed"),
        ("restart a #1", "restart: 0 done, 1 failed"),
        ("start a #1", "start: 0 done, 1 failed"),
        ("stop a #1", "stop: 0 done, 1 failed"),
    ] {
        let mut h = running(&cfg(3));
        h.respond.stop = Some((
            3 * S,
            pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
        ));
        h.config = cfg(1);
        h.command("reload");
        h.advance(S);
        h.expect_state("a", 1, "stopping");
        h.command(&format!("@reply=r {command}"));
        h.advance(60 * S);
        assert_eq!(h.core.slots().len(), 1, "{command}");
        h.expect_state("a", 0, "ready");
        let (ok, told) = h.last_done().expect("an answer");
        assert!(!ok && told == message, "{command}: {told}");
        assert!(h.logged("the instance is being removed"), "{command}");
    }
}

/// verifies: C-7, C-3c; spec: §9
#[test]
fn shutdown_abandons_a_reload_and_drops_a_queued_one() {
    let cfg = |v: &str| config(&["main: a"], "", &group("a", 2, &format!("args = \"{v}\"")));
    let mut h = running(&cfg("v0"));
    h.respond.stop = Some((
        5 * S,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.config = cfg("v1");
    h.command("@id=1 @reply=r1 reload");
    h.command("@id=2 @reply=r2 reload");
    h.advance(S);
    h.signal(Sig::Term);
    let dropped = h
        .replies()
        .iter()
        .filter(|(_, r)| matches!(r, Reply::Done { ok: false, message } if message.contains("abandoned: shutdown")))
        .count();
    assert_eq!(dropped, 2);
    h.mark();
    h.advance(30 * S);
    expect_none!(h, Effect::Launch { .. });
    expect_none!(h, Effect::LoadConfig { .. });
    assert_eq!(h.exit_code(), Some(0));

    // And a reload asked for during shutdown is refused.
    let mut h = running(&cfg("v0"));
    h.respond.stop = None;
    h.command("shutdown");
    h.command("@reply=r reload");
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok && message.contains("shutting down"), "{message}");
    h.signal(Sig::Hup);
    expect_none!(h, Effect::LoadConfig { .. });
}

/// verifies: C-7d, SO-2; spec: §9
#[test]
fn a_failed_object_creation_fails_the_reload_and_changes_nothing() {
    let old = config(&["main: a"], "", &group("a", 1, "args = \"v0\""));
    let new = config(
        &["main: a"],
        &queue("q1"),
        &group("a", 1, "args = \"v1\"\nreads = [\"q1\"]"),
    );
    let mut h = running(&old);
    let before = h.core.reload_state();
    h.respond.add_objects = Some((
        S,
        Err(ObjectFailure {
            name: "q1".into(),
            message: "no space".into(),
            exists: false,
        }),
    ));
    h.reload(&new);
    h.advance(2 * S);
    let (ok, message) = h.last_done().unwrap();
    assert!(
        !ok && message.contains("creating object `q1`: no space"),
        "{message}"
    );
    assert_eq!(h.core.reload_state(), before);
}

/// verifies: C-7, P-9c; spec: §9
#[test]
fn a_crash_during_a_reload_relaunches_with_the_new_definition_once() {
    let cfg = |v: &str| {
        config(
            &["main: a"],
            "",
            &group(
                "a",
                2,
                &format!("args = \"{v}\"\n[process.a.restart_seq]\nbatch = 1"),
            ),
        )
    };
    let mut h = running(&cfg("v0"));
    h.respond.stop = Some((
        2 * S,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.config = cfg("v1");
    h.command("@reply=r reload");
    // Slot 0 is being restarted; slot 1 crashes on its own.
    h.crash("a", 1, ExitStatus::Code(1));
    h.advance(60 * S);
    assert!(h.last_done().unwrap().0);
    assert_eq!(argv(&h, "a", 1), ["/bin/a", "v1"]);
    // Slot 1: first launch, and one relaunch after the crash; it is not
    // rolled again.
    let n = h
        .effects()
        .iter()
        .filter(|e| matches!(e, Effect::Launch { plan, .. } if plan.index == 1))
        .count();
    assert_eq!(n, 2);
}

/// verifies: C-7d, I-6; spec: §9
#[test]
fn a_stale_answer_from_an_earlier_reload_is_ignored() {
    let old = config(&["main: a"], "", &group("a", 1, "args = \"v0\""));
    let mut h = running(&old);
    let job = match h.core.clone_load_job() {
        Some(j) => j,
        None => panic!("no load job"),
    };
    let stale = h.load(&job);
    h.event(Event::ConfigLoaded {
        reload: 99,
        result: stale,
    });
    expect_none!(h, Effect::Stop { .. });
    assert_eq!(h.core.reload_state().cfg_ix, 0);
}

/// verifies: C-7a; spec: §9
#[test]
fn the_diff_classifies_every_kind_of_change() {
    let old = config(
        &["one: keep grow", "two: change gone"],
        &(queue("q1") + &queue("q2")),
        &(group("keep", 1, "")
            + &group("grow", 1, "")
            + &group("change", 2, "args = \"v0\"")
            + &group("gone", 1, "")),
    );
    let new = config(
        &["one: keep grow", "two: change", "three: fresh"],
        &(queue("q1") + &queue("q3")),
        &(group("keep", 1, "")
            + &group("grow", 3, "")
            + &group("change", 1, "args = \"v1\"")
            + &group("fresh", 1, "")),
    );
    let h = running(&old);
    let d = diff(&h.core.image(), &h.load_image(&new));
    assert_eq!(d.group("keep"), Some(GroupChange::Untouched));
    assert_eq!(
        d.group("grow"),
        Some(GroupChange::Scaled { from: 1, to: 3 })
    );
    assert_eq!(
        d.group("change"),
        Some(GroupChange::Changed { from: 2, to: 1 })
    );
    assert_eq!(d.group("gone"), Some(GroupChange::Removed));
    assert_eq!(d.group("fresh"), Some(GroupChange::New));
    assert_eq!(
        d.objects,
        [
            ("q1".to_owned(), ObjectChange::Untouched),
            ("q3".to_owned(), ObjectChange::New),
            ("q2".to_owned(), ObjectChange::Removed),
        ]
    );
    assert_eq!(d.stages.added, ["three"]);
    assert!(d.rejection().is_none());
    assert!(!d.is_empty());
    assert!(diff(&h.core.image(), &h.core.image()).is_empty());
}

/// verifies: C-7d; spec: §9
#[test]
fn a_removed_object_waits_for_a_process_the_operator_is_still_stopping() {
    let old = config(
        &["main: a"],
        &(queue("q1") + &queue("q2")),
        &group("a", 2, "reads = [\"q1\", \"q2\"]\nargs = \"v0\""),
    );
    let new = config(
        &["main: a"],
        &queue("q1"),
        &group("a", 2, "reads = [\"q1\"]\nargs = \"v1\""),
    );
    let mut h = running(&old);
    // Slot 0 takes ten seconds to stop; everything after it is quick.
    h.respond.stop = Some((
        10 * S,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.command("stop a #0");
    h.respond.stop = Some((
        S / 10,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.reload(&new);
    h.advance(5 * S);
    // Every definition has moved on, and slot 1 runs the new one, but
    // the old process of slot 0 still has q2 open.
    assert_eq!(argv(&h, "a", 1), ["/bin/a", "v1"]);
    assert_eq!(h.core.reload_state().phase, "destroy");
    expect_none!(h, Effect::RemoveObjects(_));
    h.advance(6 * S);
    let _ = expect!(h, Effect::RemoveObjects(_));
    assert!(h.last_done().unwrap().0);
    h.expect_state("a", 0, "stopped");
}

mod props {
    use pinout_core::reload::diff::diff;
    use pinout_core::reload::fingerprint::group_image;
    use pinout_core::testing;
    use pinout_core::{Core, Input, Options, validate};
    use proptest::prelude::*;

    /// A config drawn from a few independent choices.
    fn generated(n: &[u32], args: &[String], objects: usize, stages: bool, var: &str) -> String {
        let names = ["a", "b", "c"];
        let mut out = format!("[app]\nid = \"gen\"\n[vars]\nshared = \"{var}\"\n");
        for o in 0..objects {
            out.push_str(&format!("[objects.q{o}]\n"));
        }
        if stages {
            out.push_str("[[stage]]\nname = \"s0\"\ngroups = [\"a\"]\n[[stage]]\nname = \"s1\"\ngroups = [\"b\", \"c\"]\n");
        } else {
            out.push_str("[[stage]]\nname = \"s0\"\ngroups = [\"a\", \"b\", \"c\"]\n");
        }
        for (i, name) in names.iter().enumerate() {
            let reads: Vec<String> = (0..objects)
                .filter(|o| (o + i) % 2 == 0)
                .map(|o| format!("\"q{o}\""))
                .collect();
            out.push_str(&format!(
                "[process.{name}]\ninstances = {}\nworking_dir = \"/\"\nexec = \"/bin/{name}\"\nargs = \"{} ${{shared}}\"\nreads = [{}]\n",
                n[i],
                args[i],
                reads.join(", ")
            ));
        }
        out
    }

    proptest! {
        /// A configuration compared with itself has nothing to do, and
        /// the fingerprint depends on the text alone: two loads of the
        /// same file agree.
        ///
        /// verifies: C-7a; spec: §9
        #[test]
        fn the_diff_of_a_config_with_itself_is_empty(
            n in prop::collection::vec(0u32..4, 3),
            args in prop::collection::vec("[a-z]{0,6}", 3),
            objects in 0usize..4,
            stages in any::<bool>(),
            var in "[a-z]{0,5}",
        ) {
            let text = generated(&n, &args, objects, stages, &var);
            let host = testing::host();
            let load = || Core::new(testing::app(&text, &host), &host).unwrap().image();
            let (one, two) = (load(), load());
            let d = diff(&one, &two);
            prop_assert!(d.is_empty(), "{d:?}");
            prop_assert!(d.rejection().is_none());
            prop_assert_eq!(d.summary(), "nothing changed");
            prop_assert_eq!(d.groups.len(), 3);
        }

        /// Changing one group's arguments changes that group's
        /// fingerprint and no other; changing only a count changes none.
        ///
        /// verifies: C-7a, C-7c; spec: §9
        #[test]
        fn a_fingerprint_follows_its_own_group_only(
            n in prop::collection::vec(1u32..4, 3),
            args in prop::collection::vec("[a-z]{0,6}", 3),
            which in 0usize..3,
            objects in 0usize..3,
        ) {
            let host = testing::host();
            let prints = |text: &str| {
                let out = validate(
                    &Input { config_name: "g.toml", config_text: text, cli_vars: &[], options: Options::default(), overlay: None, },
                    &host,
                );
                let app = out.app.unwrap();
                app.groups
                    .iter()
                    .map(|g| group_image(&app, g.id).unwrap().fingerprint)
                    .collect::<Vec<_>>()
            };
            let base = prints(&generated(&n, &args, objects, true, "v"));
            let mut changed = args.clone();
            changed[which].push('x');
            let after = prints(&generated(&n, &changed, objects, true, "v"));
            for i in 0..3 {
                prop_assert_eq!(base[i] == after[i], i != which);
            }
            let mut counts = n.clone();
            counts[which] += 1;
            prop_assert_eq!(&prints(&generated(&counts, &args, objects, true, "v")), &base);
            // The shared variable is used by every group (C-7c).
            let shared = prints(&generated(&n, &args, objects, true, "w"));
            prop_assert!(base.iter().zip(&shared).all(|(a, b)| a != b));
        }
    }
}

// ---------------------------------------------------------------- overlays

const OVERLAY: &str = "/srv/debug.toml";

fn overlaid() -> (String, Harness) {
    let cfg = config(
        &["main: a b"],
        &queue("q1"),
        &(group("a", 1, "args = \"v0\"") + &group("b", 1, "")),
    );
    let mut h = running(&cfg);
    h.overlays.insert(
        OVERLAY.to_owned(),
        "[process.a]\nargs = \"debug\"\n[process.t]\ntool = true\nexec = \"/bin/t\"\n\
         working_dir = \"/srv\"\n"
            .to_owned(),
    );
    (cfg, h)
}

fn overlay_doc(h: &Harness) -> Option<serde_json::Value> {
    let doc = h
        .core
        .status(h.now(), 1, &RuntimeInput::default())
        .to_json();
    doc["app"].get("overlay").cloned()
}

/// verifies: C-7f; spec: §9 step 6, §12.5
#[test]
fn an_overlay_is_applied_shown_and_removed_like_any_reload() {
    let (_, mut h) = overlaid();
    h.command("@reply=r reload overlay=/srv/debug.toml");
    h.advance(S);
    assert_eq!(
        h.last_done().map(|d| d.0),
        Some(true),
        "{:?}",
        h.last_done()
    );
    // Only the group the overlay changes is restarted; the new tool group
    // is there, with no instance.
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "debug"]);
    assert_eq!(launches(&h, "b"), 1);
    assert!(h.logged("overlay /srv/debug.toml applied: a, t"));
    assert!(
        h.logs()
            .iter()
            .any(|r| r.audit && r.message.starts_with("overlay /srv/debug.toml applied"))
    );
    let doc = overlay_doc(&h).expect("the status document shows the overlay");
    assert_eq!(doc["path"], OVERLAY);
    assert_eq!(doc["groups"], serde_json::json!(["a", "t"]));
    h.advance(119 * S);
    let text = h
        .core
        .status(h.now(), 1, &RuntimeInput::default())
        .to_text();
    assert!(
        text.contains("\noverlay /srv/debug.toml since 2m0s: a, t\n"),
        "{text}"
    );

    h.command("@reply=r reload no-overlay");
    h.advance(S);
    assert_eq!(
        h.last_done().map(|d| d.0),
        Some(true),
        "{:?}",
        h.last_done()
    );
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "v0"]);
    assert!(h.logged("overlay /srv/debug.toml removed: a, t"));
    assert_eq!(overlay_doc(&h), None);
}

/// verifies: C-7f; spec: §9 step 6
#[test]
fn a_plain_reload_keeps_the_overlay_reads_it_again_and_says_so() {
    let (_, mut h) = overlaid();
    h.command("@reply=r reload overlay=/srv/debug.toml");
    h.advance(S);
    h.overlays.insert(
        OVERLAY.to_owned(),
        "[process.a]\nargs = \"debug2\"\n".to_owned(),
    );
    h.mark();
    h.command("@reply=r reload");
    h.advance(S);
    assert!(h.logged("overlay /srv/debug.toml is still applied"));
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "debug2"]);
    let doc = overlay_doc(&h).unwrap();
    assert_eq!(doc["groups"], serde_json::json!(["a"]));
    // `reload <group>` keeps it too, and reloads the group with it.
    h.overlays.insert(
        OVERLAY.to_owned(),
        "[process.a]\nargs = \"debug3\"\n".to_owned(),
    );
    h.command("@reply=r reload a");
    h.advance(S);
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "debug3"]);
    assert!(overlay_doc(&h).is_some());
}

/// verifies: C-7, C-7f; spec: §9 step 6
#[test]
fn a_failed_overlay_reload_changes_nothing() {
    let (_, mut h) = overlaid();
    // A file that is not there, and an overlay with an error.
    h.command("@reply=r reload overlay=/srv/missing.toml");
    h.advance(S);
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok);
    assert!(
        message.contains("/srv/missing.toml: cannot read overlay"),
        "{message}"
    );
    assert_eq!(overlay_doc(&h), None);
    h.overlays.insert(
        "/srv/bad.toml".to_owned(),
        "[app]\nid = \"other\"\n".to_owned(),
    );
    h.command("@reply=r reload overlay=/srv/bad.toml");
    h.advance(S);
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok);
    assert!(
        message.contains("an overlay cannot change `[app]`"),
        "{message}"
    );
    assert_eq!(overlay_doc(&h), None);
    // An applied overlay stays applied when the next one fails.
    h.command("@reply=r reload overlay=/srv/debug.toml");
    h.advance(S);
    h.command("@reply=r reload overlay=/srv/bad.toml");
    h.advance(S);
    assert_eq!(h.last_done().map(|d| d.0), Some(false));
    assert_eq!(overlay_doc(&h).unwrap()["path"], OVERLAY);
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "debug"]);
}

/// verifies: C-7f, C-7g; spec: §9 step 6
#[test]
fn queued_reloads_merge_their_overlay_choices() {
    let (_, mut h) = overlaid();
    h.respond.stop = Some((
        5 * S,
        pinout_core::testing::StopAnswer::Exit(ExitStatus::Code(0)),
    ));
    h.overlays.insert(
        "/srv/other.toml".to_owned(),
        "[process.b]\nargs = \"other\"\n".to_owned(),
    );
    // The first applies; while it runs, an apply, a plain reload and a
    // remove are queued: the remove, the last explicit one, wins.
    h.command("@id=1 @reply=r1 reload overlay=/srv/debug.toml");
    h.advance(S);
    h.command("@id=2 @reply=r2 reload overlay=/srv/other.toml");
    h.command("@id=3 @reply=r3 reload no-overlay");
    h.command("@id=4 @reply=r4 reload");
    h.advance(30 * S);
    assert_eq!(
        h.count(|e| matches!(e, Effect::LoadConfig { .. })),
        2,
        "one reload for the first request, one for the three queued"
    );
    assert_eq!(overlay_doc(&h), None);
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "v0"]);
    // A plain reload queued after an apply does not undo it.
    h.command("@id=5 @reply=r5 reload overlay=/srv/debug.toml");
    h.advance(S);
    h.command("@id=6 @reply=r6 reload overlay=/srv/other.toml");
    h.command("@id=7 @reply=r7 reload");
    h.advance(30 * S);
    assert_eq!(overlay_doc(&h).unwrap()["path"], "/srv/other.toml");
    assert_eq!(argv(&h, "a", 0), ["/bin/a", "v0"]);
    assert_eq!(argv(&h, "b", 0), ["/bin/b", "other"]);
    assert!(h.logged("overlay /srv/other.toml applied, in place of /srv/debug.toml: b"));
}

/// verifies: C-7f; spec: §9 step 6, §8.5
#[test]
fn an_overlay_cannot_be_combined_with_a_group() {
    let (_, mut h) = overlaid();
    h.command("@reply=r reload a overlay=/srv/debug.toml");
    let (ok, message) = h.last_done().unwrap();
    assert!(!ok);
    assert!(
        message.contains("cannot be combined with a group"),
        "{message}"
    );
    expect_none!(h, Effect::LoadConfig { .. });
}
