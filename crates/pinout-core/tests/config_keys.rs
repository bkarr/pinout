//! The key tables of specification §3: every key is read, and defaults
//! are those the tables give.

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

use common::{cfg, check, host, ok, render};
use pinout_core::host::FakeHost;
use pinout_core::model::{
    ActionKind, Critical, InheritEnv, LogFormat, LogLevel, LogOutput, MapAccess, Num, ObjectSpec,
    Output, Ownership, RestartPolicy, StdinMode, StepAction, WhenFull,
};
use pinout_core::objects::{
    KINDS, ObjectKind, is_app_id, physical_name_problem, split_control_queue_name,
};
use pinout_core::plan::{CriticalPlan, StepPlanAction, split_words};
use pinout_core::units::{parse_duration, parse_size, print_duration, print_size};
use pinout_core::vars::eval::{Limit, Piece};

const BOARD: &str = include_str!("../../../examples/board.toml");

fn board_host() -> FakeHost {
    let mut h = host();
    h.files.insert(
        "/var/lib/board/api_key".to_owned(),
        "sk-test-123456\n".to_owned(),
    );
    h.objects
        .insert("feed_in".to_owned(), Some(ObjectKind::Queue));
    h.objects
        .insert("board_facts".to_owned(), Some(ObjectKind::Map));
    h
}

/// verifies: CFG-4, SO-1a, SO-2, SO-6, SO-6a, SO-6b, BB-1, BB-2, BB-4, BB-5, BB-7, BB-11, H-3, H-4, H-5, H-6, MP-1, MP-3, MP-8, I-5, I-6, O-7b, P-8, P-9, S-5a; spec: §3.2
#[test]
fn every_section_and_key_of_the_format_is_read() {
    let h = board_host();
    let o = check(BOARD, &["problem=triage the logs"], &h);
    assert_eq!(o.diags.all(), &[], "{}", render(&o));
    let app = o.app.unwrap();
    let r = o.resolved.unwrap();

    assert_eq!(r.app.id.text, "board_r1");
    assert_eq!(r.app.log_output, LogOutput::File);
    assert_eq!(r.app.log_format, LogFormat::Json);
    assert_eq!(
        r.app.log_path.as_ref().unwrap().text,
        "/var/lib/board/log/pinout.log"
    );
    assert_eq!(r.app.health_port, 4410);
    assert_eq!(r.app.limits.core, Some(Limit::Unlimited));
    assert_eq!(r.app.limits.stack, Some(Limit::Value(8 << 20)));
    assert_eq!(r.app.limits.nofile, Some(Limit::Value(4096)));
    assert_eq!(r.app.parallel, 8);
    assert_eq!(r.app.at_start.len(), 2);
    assert!(r.app.at_start[1].required);
    assert_eq!(r.app.at_start[1].timeout, Duration::from_secs(120));
    assert_eq!(r.app.at_start[0].timeout, Duration::from_secs(60));
    assert_eq!(r.app.lock.as_ref().unwrap().0.text, "/var/lib/board/lock");
    assert_eq!(r.app.jobs[0].interval, Some(Duration::from_secs(300)));
    assert_eq!(
        r.app.jobs[0].command.text,
        "pinout ctl board_r1:4242 snapshot board"
    );
    assert_eq!(
        r.app.watches[0].action,
        Some(pinout_core::plan::WatchAction::Restart("worker".to_owned()))
    );
    assert_eq!(app.on_event[0].events, ["failed", "degraded"]);
    assert_eq!(app.notify, Some(app.object_by_name("notes_q").unwrap().id));
    assert_eq!(app.finish.as_ref().unwrap().groups.len(), 2);

    // Objects, in config order (the creation order).
    let names: Vec<&str> = r.objects.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "board",
            "facts",
            "events_q",
            "ev_planner",
            "ev_workers",
            "notes_q",
            "upstream"
        ]
    );
    let board = &r.objects[0];
    assert_eq!(board.physical.text, "board_4242");
    assert_eq!(board.seed.len(), 3);
    assert_eq!(board.seed[0].0.text, "problem");
    assert_eq!(
        board.seed[0].1.value,
        pinout_core::vars::value::Value::Str("triage the logs".to_owned())
    );
    assert_eq!(
        board.snapshot.as_ref().unwrap().text,
        "/var/lib/board/runs/board_4242.json"
    );
    let facts = app.object_by_name("facts").unwrap();
    assert_eq!(
        (facts.ownership, facts.persist),
        (Ownership::Exported, true)
    );
    assert_eq!(r.objects[1].physical.text, "board_facts");
    match &r.objects[2].options {
        pinout_core::objects::ObjectOptions::Queue(q) => {
            assert_eq!(q.max_depth, 4096);
            assert!(q.discard);
            assert_eq!(q.target_delay, Some(Duration::from_millis(50)));
            assert_eq!(q.time_limit, Some(Duration::from_secs(5)));
            assert_eq!(q.level, Some(1000));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(r.objects[6].physical.text, "feed_in");
    assert_eq!(app.fanouts[0].to.len(), 2);
    assert_eq!(app.fanouts[0].blocking.len(), 1);

    // Groups.
    let planner = app.group_by_name("planner").unwrap();
    assert_eq!(planner.restart, RestartPolicy::OnFailure);
    assert_eq!(planner.critical, Critical::Yes);
    assert_eq!(
        planner.inherit_env,
        InheritEnv::List(vec!["LANG".to_owned(), "LC_*".to_owned()])
    );
    assert_eq!(planner.read_only.len(), 1);
    let worker = app.group_by_name("worker").unwrap();
    assert!(worker.managed);
    assert_eq!(worker.stdin, StdinMode::Null);
    assert_eq!(worker.death_signal.unwrap().number, 15);
    assert_eq!(worker.stderr_level, LogLevel::Warning);
    assert!(matches!(worker.output, Output::File(_)));
    assert_eq!(worker.stop.len(), 6);
    assert_eq!(worker.stop[0].action, StepAction::Request);
    assert!(matches!(
        worker.on_stop[0].kind,
        ActionKind::MapRemove { .. }
    ));
    assert!(worker.on_ready[1].required);
    assert!(worker.liveness.is_some());
    // [process.worker.supervise] overrides [app.supervise] key by key.
    let wr = &r.groups[worker.id.0 as usize];
    assert_eq!(wr.plan.supervise.backoff_initial, Duration::from_secs(2));
    assert_eq!(wr.plan.supervise.give_up_after, 3);
    assert_eq!(wr.plan.supervise.backoff_max, Duration::from_secs(60));
    assert_eq!(wr.plan.critical, CriticalPlan::MinReady(1));
    assert_eq!(wr.plan.batch, Some(1));
    assert_eq!(wr.plan.max_instances, Some(16));
    assert_eq!(
        wr.plan.liveness,
        Some((Duration::from_secs(10), Duration::from_secs(5)))
    );
    assert_eq!(wr.slots.len(), 3);
    let w1 = &wr.slots[1];
    assert_eq!(
        w1.display_command(),
        "nice -n 5 /usr/bin/worker --id 2 --board board_4242"
    );
    assert_eq!(w1.nice, Some(5));
    assert_eq!(w1.limits.core, Some(Limit::Value(0)));
    assert_eq!(w1.max_runtime, Some(Duration::from_secs(1800)));
    assert_eq!(w1.env_value("PINOUT_FD"), Some("3"));
    assert_eq!(w1.env_value("BOARD_HOME"), None); // inherit_env = "none"
    assert_eq!(w1.env_value("PATH"), Some("/usr/bin:/bin"));
    let settings = w1.settings.as_ref().unwrap();
    assert_eq!(
        settings[1],
        (
            "events".to_owned(),
            pinout_core::vars::value::Rendered::plain("ev_workers_4242")
        )
    );
    assert!(
        w1.env
            .iter()
            .find(|e| e.name == "API_KEY")
            .unwrap()
            .value
            .secret
    );
    assert_eq!(
        w1.output,
        pinout_core::plan::OutputPlan::File(pinout_core::vars::value::Rendered::plain(
            "/var/lib/board/log/agents/worker-2.log"
        ))
    );
    let late = &wr.late[1];
    assert!(late.ready.as_ref().unwrap().notify);
    assert!(
        matches!(&late.stop[1].action, StepPlanAction::Queue { queue, command }
        if queue.text == "events_q_4242" && command.text == "worker 2 leaving")
    );
    assert_eq!(late.stop[3].wait, Duration::from_secs(5));
    assert_eq!(late.restart.as_ref().unwrap().len(), 2);

    // The planner inherits only what it lists, plus [app.env] is filtered
    // the same way; it carries its read-only list (BB-11).
    let p0 = &r.groups[planner.id.0 as usize].slots[0];
    assert_eq!(p0.env_value("PATH"), None);
    assert_eq!(p0.env_value("PINOUT_READ_ONLY"), Some("facts"));
    assert_eq!(p0.env_value("MODEL"), Some("fast-1"));
    assert!(
        p0.display_command()
            .ends_with("--log /var/lib/board/log/core")
    );

    // shell = true wraps the command line (P-1a).
    let critic = app.group_by_name("critic").unwrap();
    assert!(critic.shell);
    assert_eq!(critic.output, Output::Null);
    let console = app.group_by_name("console").unwrap();
    assert!(console.tool && console.stage.is_none());
    let control = console.control.as_ref().unwrap();
    assert_eq!(control.allow, ["status", "describe", "snapshot"]);
    assert_eq!(control.maps[0].1, MapAccess::ReadWrite);
    assert_eq!(control.maps[1].1, MapAccess::Read);
}

/// verifies: P-1a; spec: §7.2
#[test]
fn shell_groups_run_through_the_shell() {
    let config = cfg(&[(
        "A",
        "shell = true\nprefix = \"env X=1\"\nargs = \"a 'b c' > /tmp/out\"",
    )]);
    let (_, r) = ok(&config, &[], &host());
    let argv: Vec<&str> = r.groups[0].slots[0]
        .argv
        .iter()
        .map(|w| w.text.as_str())
        .collect();
    assert_eq!(
        argv,
        ["/bin/sh", "-c", "exec env X=1 /bin/true a 'b c' > /tmp/out"]
    );
}

/// verifies: P-8b, P-6c, S-2, S-4, S-4a, P-10, P-11a, P-13, P-14, O-2a, O-3, SO-3b, ST-4, SO-7a, H-4b, H-5a; spec: §3.6
#[test]
fn defaults_are_those_of_the_tables() {
    let config = cfg(&[(
        "REST",
        "[objects.q]\n[objects.m]\nkind = \"map\"\n[app.hooks]\nat_exit = [\"true\"]\n[job.j]\ninterval = 5\nworking_dir = \"/\"\ncommand = \"true\"\n[process.a.pre_check]\ncommand = \"true\"\n[process.a.ready]\ncommand = \"true\"",
    )]);
    let (app, r) = ok(&config, &[], &host());
    let g = &app.groups[0];
    assert_eq!(g.restart, RestartPolicy::Always);
    assert_eq!(g.critical, Critical::No);
    assert_eq!(g.inherit_env, InheritEnv::All);
    assert_eq!(g.stdin, StdinMode::Pipe);
    assert!(g.signal_group);
    assert!(!g.shell && !g.managed && !g.tool && !g.allow_secret_args);
    assert_eq!(
        (g.stdout_level, g.stderr_level),
        (LogLevel::Info, LogLevel::Error)
    );
    assert_eq!(g.output, Output::Log);
    assert!(g.death_signal.is_none() && g.nice.is_none() && g.max_instances.is_none());
    // stop = [{action="terminate"},{action="kill",wait=10}]
    assert_eq!(g.stop.len(), 2);
    assert_eq!(g.stop[0].action, StepAction::Terminate);
    assert_eq!(g.stop[1].action, StepAction::Kill);
    assert_eq!(
        g.stop[1].wait.as_ref().unwrap().spec,
        Num::Lit(Duration::from_secs(10))
    );
    let slot = &r.groups[0].slots[0];
    assert_eq!(slot.settle, Duration::from_secs(1));
    let pre = slot.pre_check.as_ref().unwrap();
    assert_eq!((pre.expect_exit, pre.retries), (0, 0));
    assert_eq!(
        (pre.interval, pre.timeout),
        (Duration::from_secs(2), Duration::from_secs(30))
    );
    let ready = r.groups[0].late[0].ready.as_ref().unwrap();
    assert_eq!(
        (ready.expect_exit, ready.retries, ready.notify),
        (0, 20, false)
    );
    assert_eq!(
        (ready.interval, ready.timeout),
        (Duration::from_secs(5), Duration::from_secs(30))
    );
    assert_eq!(ready.notify_timeout, Duration::from_secs(60));
    let s = &r.groups[0].plan.supervise;
    assert_eq!(s.backoff_initial, Duration::from_secs(1));
    assert_eq!(s.backoff_max, Duration::from_secs(60));
    assert_eq!(s.backoff_reset, Duration::from_secs(300));
    assert_eq!(s.give_up_after, 5);
    assert_eq!(s.give_up_window, Duration::from_secs(300));
    assert_eq!(s.grace_min, Duration::from_secs(5));
    // [app] and its sub-tables.
    assert_eq!(r.app.shell.text, "/bin/sh");
    assert_eq!(r.app.shm_warn_free, 256 << 20);
    assert_eq!((r.app.control_depth, r.app.parallel), (1024, 64));
    assert_eq!(r.app.stage_stop_timeout, Duration::from_secs(600));
    assert_eq!(r.app.sample_interval, Duration::from_secs(10));
    assert_eq!(
        (r.app.log_level, r.app.log_output),
        (LogLevel::Info, LogOutput::Console)
    );
    assert_eq!((r.app.log_max_size, r.app.log_keep), (10 << 20, 3));
    assert_eq!(r.app.log_facility, "local0");
    assert_eq!(r.app.log_ident.text, "demo");
    assert_eq!(r.app.health_address.text, "0.0.0.0");
    assert_eq!(r.app.detail_address.text, "127.0.0.1");
    assert_eq!((r.app.health_port, r.app.degraded_status), (0, 503));
    assert_eq!(r.app.at_exit[0].timeout, Duration::from_secs(60));
    assert_eq!(r.app.jobs[0].timeout, Duration::from_secs(60));
    // Objects.
    let q = &app.objects[0];
    assert_eq!(
        (q.kind, q.ownership, q.persist),
        (ObjectKind::Queue, Ownership::Owned, false)
    );
    assert!(
        matches!(&q.spec, ObjectSpec::Queue(s) if s.max_depth.spec == Num::Lit(0) && !s.discard)
    );
    assert!(matches!(&app.objects[1].spec, ObjectSpec::Map(m)
        if m.max_size.spec == Num::Lit(0) && m.when_full == WhenFull::Evict));
    assert_eq!(r.objects[0].physical.text, "q_4242");
}

/// verifies: SO-6d, SO-1; spec: §3.4
#[test]
fn an_option_of_another_kind_is_an_error_for_every_kind_and_key() {
    for kind in KINDS.iter().filter(|k| k.available) {
        for other in KINDS.iter().filter(|k| k.kind != kind.kind) {
            for key in other.option_keys {
                let value = if *key == "seed" { "{}" } else { "\"1\"" };
                let config = cfg(&[(
                    "REST",
                    &format!("[objects.o]\nkind = \"{}\"\n{key} = {value}", kind.name),
                )]);
                let o = check(&config, &[], &host());
                assert!(
                    o.diags.has_code("objects::option"),
                    "{} with {key}:\n{}",
                    kind.name,
                    render(&o)
                );
            }
        }
    }
}

/// verifies: SO-6b, CLI-2; spec: §3.4
///
/// libshr sizes a map in pages: any other limit is found by validation,
/// whether written as a number or reached through a variable.
#[test]
fn a_map_size_that_is_not_whole_pages_is_a_validation_error() {
    for bad in ["max_size = 5000", "max_size = \"${limit}\"", "max_size = 1"] {
        let config = cfg(&[(
            "REST",
            &format!("[vars]\nlimit = 6000\n[objects.m]\nkind = \"map\"\n{bad}"),
        )]);
        let o = check(&config, &[], &host());
        let found = common::messages(&o, "objects::option");
        assert!(
            found.iter().any(|m| m.contains("multiple of 4096")),
            "{bad}:\n{}",
            render(&o)
        );
        assert!(o.diags.has_errors());
    }
    for good in ["max_size = 0", "max_size = 4096", "max_size = \"1MiB\"", ""] {
        let config = cfg(&[("REST", &format!("[objects.m]\nkind = \"map\"\n{good}"))]);
        ok(&config, &[], &host());
    }
}

/// verifies: BB-11, BB-3a; spec: §11.3, §11.8
///
/// A read-only map is named to the instances in `PINOUT_READ_ONLY` and,
/// for a managed group, in the setting `read_only`; the guard of
/// `pinout map` refuses to write it even where `writes` would allow it.
/// A list that contradicts itself is an error.
#[test]
fn read_only_maps_are_passed_on_and_never_written_by_the_guard() {
    use pinout_core::board::access::{GroupAccess, MapOp, check as guard};
    let maps = "[objects.m]\nkind = \"map\"\n[objects.n]\nkind = \"map\"";
    let a = "managed = true\nreads = [\"m\", \"n\"]\nread_only = [\"n\", \"m\"]\n\
             settings = { batch = 50 }";
    let (app, r) = ok(&cfg(&[("A", a), ("REST", maps)]), &[], &host());
    let slot = &r.groups[0].slots[0];
    assert_eq!(slot.env_value("PINOUT_READ_ONLY"), Some("n,m"));
    let settings: Vec<(&str, &str)> = slot
        .settings
        .as_ref()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.as_str(), v.text.as_str()))
        .collect();
    assert_eq!(settings, [("batch", "50"), ("read_only", "n,m")]);
    let access = GroupAccess::of(&app, "a").unwrap();
    assert_eq!(access.on("m"), (true, false));
    assert!(guard(&access, "m", MapOp::Get).is_ok());
    assert_eq!(
        guard(&access, "m", MapOp::Put).unwrap_err().to_string(),
        "access denied: group a has r on m"
    );

    // Unmanaged: the variable only.
    let (_, r) = ok(
        &cfg(&[
            ("A", "reads = [\"m\"]\nread_only = [\"m\"]"),
            ("REST", maps),
        ]),
        &[],
        &host(),
    );
    assert_eq!(
        r.groups[0].slots[0].env_value("PINOUT_READ_ONLY"),
        Some("m")
    );
    assert_eq!(r.groups[0].slots[0].settings, None);

    for (a, says) in [
        (
            "reads = [\"m\"]\nwrites = [\"m\"]\nread_only = [\"m\"]",
            "read_only: `m` is also in `writes`",
        ),
        (
            "reads = [\"m\"]\nread_only = [\"m\"]\ncontrol = { maps = { m = \"rw\" } }",
            "read_only: `m` is `rw` in `control.maps`",
        ),
        (
            "managed = true\nreads = [\"m\"]\nread_only = [\"m\"]\nsettings = { read_only = \"x\" }",
            "settings: `read_only` is set by pinout from `read_only`",
        ),
        (
            "read_only = [\"m\"]",
            "read_only: `m` must also be listed in `reads`",
        ),
    ] {
        let o = check(&cfg(&[("A", a), ("REST", maps)]), &[], &host());
        let errs: Vec<&str> = o
            .diags
            .all()
            .iter()
            .filter(|d| d.code == "group::option")
            .map(|d| d.message.as_str())
            .collect();
        assert!(
            errs.len() == 1 && errs[0].starts_with(says),
            "{a}:\n{}",
            render(&o)
        );
    }
}

/// verifies: P-7b, P-7c, P-7d; spec: §3.6, §7.4
///
/// Only an on_ready action can be required: a failed on-stop action never
/// fails the stop, so the key is refused there, whatever its value.
#[test]
fn only_an_on_ready_action_can_be_required() {
    let action = |table: &str, required: &str| {
        cfg(&[(
            "REST",
            &format!(
                "[objects.q]\n[[process.a.{table}]]\nqueue = \"${{q}}\"\nfields = [\"x\"]\n{required}"
            ),
        )])
    };
    for refused in ["required = true", "required = false"] {
        let o = check(&action("on_stop", refused), &[], &host());
        let found = common::messages(&o, "group::option");
        assert_eq!(found.len(), 1, "{}", render(&o));
        assert!(
            found[0].contains("`required` is only allowed in on_ready"),
            "{}",
            found[0]
        );
    }
    for quiet in [action("on_stop", ""), action("on_ready", "required = true")] {
        let o = check(&quiet, &[], &host());
        assert_eq!(o.diags.all(), &[], "{}", render(&o));
    }
}

/// verifies: O-3; spec: §3.6
///
/// A group's `output` is one of three words or a path, and a path has a
/// `/`: a misspelt word is an error, not a file of that name. What
/// counts is the rendered text.
#[test]
fn an_output_that_is_no_word_and_no_path_is_refused() {
    let with = |output: &str| {
        cfg(&[
            ("REST", "[vars]\ndir = \"/tmp\"\nword = \"nul\""),
            ("A", &format!("output = \"{output}\"")),
        ])
    };
    for output in [
        "nul",
        "Log",
        "web.log",
        "",
        "${word}",
        "${pinout.group}.log",
    ] {
        let o = check(&with(output), &[], &host());
        let found = common::messages(&o, "group::option");
        assert_eq!(found.len(), 1, "{output:?}: {}", render(&o));
        assert!(
            found[0].contains("is not `log`, `null` or `inherit`"),
            "{}",
            found[0]
        );
    }
    for output in ["log", "null", "inherit", "./web.log", "${dir}/web.log"] {
        let o = check(&with(output), &[], &host());
        assert!(!o.diags.has_errors(), "{output:?}: {}", render(&o));
    }
}

/// verifies: C-7f, CFG-5a; spec: §3.1, §8.5
///
/// `reload no-overlay` removes the overlay, so it could never mean a
/// group of that name.
#[test]
fn a_group_cannot_be_called_no_overlay() {
    let config = |name: &str| {
        cfg(&[(
            "REST",
            &format!("[process.{name}]\ntool = true\nworking_dir = \"/tmp\"\nexec = \"/bin/true\""),
        )])
    };
    let o = check(&config("no-overlay"), &[], &host());
    let found = common::messages(&o, "names::invalid");
    assert_eq!(found.len(), 1, "{}", render(&o));
    let o = check(&config("no-overlays"), &[], &host());
    assert!(!o.diags.has_errors(), "{}", render(&o));
}

/// verifies: CFG-3b; spec: §3.1
#[test]
fn units() {
    for (text, ms) in [
        ("0", 0),
        ("5", 5000),
        ("500ms", 500),
        ("5s", 5000),
        ("2m", 120_000),
        ("1h", 3_600_000),
        (" 10 s ", 10_000),
    ] {
        assert_eq!(
            parse_duration(text).unwrap(),
            Duration::from_millis(ms),
            "{text}"
        );
    }
    for bad in [
        "",
        "s",
        "5x",
        "-5s",
        "1.5s",
        "5 seconds",
        "99999999999999999999s",
        "18446744073709551615h",
    ] {
        assert!(parse_duration(bad).is_err(), "{bad:?}");
    }
    for (text, n) in [
        ("0", 0u64),
        ("4096", 4096),
        ("4KiB", 4096),
        ("64MiB", 64 << 20),
        ("1GiB", 1 << 30),
    ] {
        assert_eq!(parse_size(text).unwrap(), n, "{text}");
    }
    for bad in [
        "",
        "MiB",
        "1MB",
        "1kib",
        "-1",
        "1.5GiB",
        "18446744073709551615GiB",
    ] {
        assert!(parse_size(bad).is_err(), "{bad:?}");
    }
    assert_eq!(print_duration(Duration::from_millis(1500)), "1500ms");
    assert_eq!(print_duration(Duration::from_secs(7200)), "2h");
    assert_eq!(print_size(3 << 20), "3MiB");
    // In the config: an integer is seconds (or bytes); negatives are refused.
    let o = check(&cfg(&[("A", "settle = -1")]), &[], &host());
    assert!(o.diags.has_code("units::duration"));
    let o = check(&cfg(&[("APP", "shm_warn_free = -1")]), &[], &host());
    assert!(o.diags.has_code("units::size"));
}

/// verifies: SO-2, SO-2a, SO-3a, CFG-4a; spec: §5.1
#[test]
fn naming() {
    use pinout_core::objects::{
        control_queue_name, group_control_queue_name, reply_queue_name, runtime_object_name,
        split_reply_queue_name,
    };
    assert_eq!(
        control_queue_name("demo_eu1", 4242),
        "pinout_ctl_demo_eu1_4242"
    );
    assert_eq!(
        group_control_queue_name("demo", 7, "agent"),
        "pinout_gctl_demo_7_agent"
    );
    assert_eq!(runtime_object_name("demo", 7, 3), "pinout_rt_demo_7_3");
    assert_eq!(reply_queue_name("demo", 99, 1), "pinout_reply_demo_99_1");
    assert_eq!(
        split_reply_queue_name(&reply_queue_name("demo_eu_1", 99, 12)),
        Some(("demo_eu_1", 99))
    );
    for bad in [
        "pinout_reply_",
        "pinout_reply_99_1",
        "pinout_reply__99_1",
        "pinout_reply_demo_x_1",
        "pinout_reply_demo_99_",
        "pinout_ctl_demo_99_1",
    ] {
        assert_eq!(split_reply_queue_name(bad), None, "{bad}");
    }
    // An id may contain `_`: the pid is matched at the end.
    assert_eq!(
        split_control_queue_name("pinout_ctl_demo_eu_1_4242"),
        Some(("demo_eu_1", 4242))
    );
    assert_eq!(
        split_control_queue_name("pinout_ctl_a-b_1"),
        Some(("a-b", 1))
    );
    for bad in [
        "pinout_ctl_",
        "pinout_ctl_x",
        "pinout_ctl__1",
        "pinout_ctl_x_",
        "pinout_ctl_x_1a",
        "other_x_1",
        "pinout_gctl_x_1_g",
    ] {
        assert_eq!(split_control_queue_name(bad), None, "{bad}");
    }
    for ok in ["q", "out_q_4242", "a-b.c"] {
        assert_eq!(physical_name_problem(ok), None, "{ok}");
    }
    for bad in ["", "a/b", "a b", ".hidden", "pinout_x", "pinout_ctl_app_1"] {
        assert!(physical_name_problem(bad).is_some(), "{bad}");
    }
    assert!(is_app_id("demo_eu-1"));
    for bad in ["", "Demo", "a b", "a.b", "é"] {
        assert!(!is_app_id(bad), "{bad}");
    }
    // Two objects may not share a physical name.
    let o = check(
        &cfg(&[(
            "REST",
            "[objects.a1]\nname = \"same\"\n[objects.a2]\nname = \"same\"",
        )]),
        &[],
        &host(),
    );
    assert!(o.diags.has_code("objects::name"), "{}", render(&o));
}

/// verifies: SO-2, SO-2b, CLI-2; spec: §5.2
#[test]
fn object_existence_by_ownership() {
    use pinout_core::Options;
    let config = cfg(&[(
        "REST",
        "[objects.own]\nname = \"own_fixed\"\n[objects.exp]\nownership = \"exported\"\n[objects.keep]\nownership = \"exported\"\npersist = true\n[objects.imp]\nownership = \"imported\"\nname = \"ext\"",
    )]);
    let run = |objects: &[(&str, Option<ObjectKind>)], check_owned: bool| {
        let mut h = host();
        for (n, k) in objects {
            h.objects.insert((*n).to_owned(), *k);
        }
        let o = common::check_with(
            &config,
            &[],
            &h,
            Options {
                run_shell: false,
                check_owned,
            },
        );
        let mut codes: Vec<&str> = o.diags.all().iter().map(|d| d.code).collect();
        codes.sort_unstable();
        codes
    };
    let q = Some(ObjectKind::Queue);
    assert_eq!(run(&[("ext", q)], false), [""; 0]);
    assert_eq!(run(&[], false), ["objects::missing"]);
    assert_eq!(
        run(&[("ext", Some(ObjectKind::Map))], false),
        ["objects::wrong_kind"]
    );
    assert_eq!(run(&[("ext", None)], false), ["objects::wrong_kind"]);
    assert_eq!(run(&[("ext", q), ("exp", q)], false), ["objects::exists"]);
    // A persistent export may exist, if it is of the declared kind.
    assert_eq!(run(&[("ext", q), ("keep", q)], false), [""; 0]);
    assert_eq!(
        run(&[("ext", q), ("keep", Some(ObjectKind::Map))], false),
        ["objects::wrong_kind"]
    );
    // `check` does not look at owned objects; `run` does.
    assert_eq!(run(&[("ext", q), ("own_fixed", q)], false), [""; 0]);
    assert_eq!(
        run(&[("ext", q), ("own_fixed", q)], true),
        ["objects::exists"]
    );
}

/// verifies: P-1; spec: §7.2
#[test]
fn words_are_split_by_shell_quoting_rules() {
    let split = |s: &str| {
        split_words(&[Piece {
            text: s.to_owned(),
            secret: false,
        }])
        .map(|w| w.into_iter().map(|r| r.text).collect::<Vec<_>>())
    };
    let table: &[(&str, &[&str])] = &[
        ("", &[]),
        ("   ", &[]),
        ("a b  c", &["a", "b", "c"]),
        ("'a b' c", &["a b", "c"]),
        ("\"a b\" c", &["a b", "c"]),
        ("a\\ b", &["a b"]),
        ("''", &[""]),
        ("a'b'\"c\"d", &["abcd"]),
        ("\"a \\\"q\\\" \\\\ \\n\"", &["a \"q\" \\ \\n"]),
        ("'it'\\''s'", &["it's"]),
        ("--opt='x y'", &["--opt=x y"]),
        ("$HOME *.txt", &["$HOME", "*.txt"]),
        ("a\tb\nc", &["a", "b", "c"]),
    ];
    for (input, expected) in table {
        assert_eq!(split(input).unwrap(), *expected, "{input:?}");
    }
    assert!(split("'open").is_err());
    assert!(split("\"open").is_err());
    assert!(split("end\\").is_err());
    // A word is secret if any part of it is.
    let words = split_words(&[
        Piece {
            text: "--user=bob --pw=".to_owned(),
            secret: false,
        },
        Piece {
            text: "s3 cr3t".to_owned(),
            secret: true,
        },
        Piece {
            text: "x tail".to_owned(),
            secret: false,
        },
    ])
    .unwrap();
    let flags: Vec<(&str, bool)> = words.iter().map(|w| (w.text.as_str(), w.secret)).collect();
    assert_eq!(
        flags,
        [
            ("--user=bob", false),
            ("--pw=s3", true),
            ("cr3tx", true),
            ("tail", false)
        ]
    );
}

/// verifies: P-2, P-11a; spec: §7.2
#[test]
fn executables_are_resolved_like_a_launch_would() {
    let mut h = FakeHost::new();
    h.env
        .insert("PATH".to_owned(), "/opt/bin:/usr/bin".to_owned());
    h.dirs.insert("/srv/app".to_owned());
    h.dirs.insert("/home/test".to_owned());
    h.executables.insert("/srv/app/bin/run".to_owned());
    h.executables.insert("/usr/bin/tool".to_owned());
    h.files.insert("/srv/app/data".to_owned(), String::new());
    let exe = |wd: &str, exec: &str, extra: &str| {
        let config = format!(
            "[app]\nid = \"d\"\n[[stage]]\nname = \"s\"\ngroups = [\"a\"]\n[process.a]\ninstances = 1\nworking_dir = \"{wd}\"\nexec = \"{exec}\"\n{extra}\n"
        );
        let o = check(&config, &[], &h);
        match o
            .resolved
            .as_ref()
            .and_then(|r| r.groups[0].slots[0].exe.clone())
        {
            Some(e) if !o.diags.has_errors() => Ok(e),
            _ => Err(common::messages(&o, "path::exec").join("|")
                + &common::messages(&o, "path::working_dir").join("|")),
        }
    };
    assert_eq!(
        exe("/srv/app", "./bin/run", ""),
        Ok("/srv/app/bin/run".to_owned())
    );
    assert_eq!(
        exe("/srv/app", "bin/run", ""),
        Ok("/srv/app/bin/run".to_owned())
    );
    assert_eq!(
        exe("/srv/app", "/usr/bin/tool", ""),
        Ok("/usr/bin/tool".to_owned())
    );
    assert_eq!(exe("/srv/app", "tool", ""), Ok("/usr/bin/tool".to_owned()));
    assert_eq!(exe("~", "tool", ""), Ok("/usr/bin/tool".to_owned()));
    // The prefix's first word is what is executed; `exec` must exist too.
    assert_eq!(
        exe("/srv/app", "./bin/run", "prefix = \"tool -x\""),
        Ok("/usr/bin/tool".to_owned())
    );
    assert_eq!(
        exe("/srv/app", "./nope", "prefix = \"tool -x\""),
        Err("`/srv/app/nope` does not exist".to_owned())
    );
    assert_eq!(
        exe("/srv/app", "./data", ""),
        Err("`/srv/app/data` is not executable".to_owned())
    );
    assert_eq!(
        exe("/srv/app", "missing", ""),
        Err("`missing` is not on PATH".to_owned())
    );
    assert_eq!(
        exe("/nowhere", "tool", ""),
        Err("working directory `/nowhere` does not exist".to_owned())
    );
    // PATH is the child's: a group that sets it is searched there.
    assert_eq!(
        exe("/srv/app", "run", "env = { PATH = \"/srv/app/bin\" }"),
        Ok("/srv/app/bin/run".to_owned())
    );
    assert_eq!(
        exe("/srv/app", "tool", "inherit_env = []"),
        Err("`tool` is not on PATH".to_owned())
    );
}

/// verifies: P-6d; spec: §3.5, §7.3
///
/// The built-in ready checks: each is rendered per instance like
/// `command`, a check has exactly one of the four, and what can be judged
/// before the start is: the address, the pattern, and whether pinout reads
/// the output a `line` check needs.
#[test]
fn built_in_ready_checks_are_read_rendered_and_checked() {
    let ready = |keys: &str, more: &str| {
        cfg(&[
            ("A", more),
            (
                "REST",
                &format!("[vars]\nport = 8000\n[process.a.ready]\n{keys}"),
            ),
        ])
    };
    let (_, r) = ok(
        &ready("line = 'listening on .*:${port}$'\ntimeout = \"5s\"", ""),
        &[],
        &host(),
    );
    let plan = r.groups[0].late[0].ready.as_ref().unwrap();
    assert_eq!(plan.line.as_ref().unwrap().text, "listening on .*:8000$");
    assert!(plan.command.is_none() && plan.tcp.is_none() && plan.file.is_none());
    assert!(r.groups[0].slots[0].ready_line);
    let (_, r) = ok(&ready("tcp = \"${port}\"", ""), &[], &host());
    assert_eq!(
        r.groups[0].late[0]
            .ready
            .as_ref()
            .unwrap()
            .tcp
            .as_ref()
            .unwrap()
            .text,
        "8000"
    );
    assert!(!r.groups[0].slots[0].ready_line);
    ok(&ready("file = \"run/a.sock\"", ""), &[], &host());
    ok(&ready("tcp = \"[::1]:${port}\"", ""), &[], &host());

    for (keys, more, code, says) in [
        (
            "tcp = \"${port}\"\nfile = \"x\"",
            "",
            "group::option",
            "a ready check has one of `command`, `tcp`, `file` and `line`; this one has `tcp`, `file`",
        ),
        (
            "retries = 3",
            "",
            "config::missing_key",
            "a ready check needs one of",
        ),
        (
            "tcp = \"localhost\"",
            "",
            "group::option",
            "ready.tcp: `localhost` is not `port` or `host:port`",
        ),
        (
            "tcp = \"::1:80\"",
            "",
            "group::option",
            "ready.tcp: `::1:80`: write an IPv6 address in brackets",
        ),
        (
            "tcp = \"${port}0\"",
            "",
            "group::option",
            "ready.tcp: `80000` is not a port number",
        ),
        (
            "line = 'listening (on'",
            "",
            "group::option",
            "ready.line: not a regular expression",
        ),
        (
            "line = 'up'",
            "output = \"null\"",
            "group::option",
            "ready.line: pinout reads no output of this group",
        ),
    ] {
        let o = check(&ready(keys, more), &[], &host());
        let errs: Vec<&str> = o
            .diags
            .all()
            .iter()
            .filter(|d| d.code == code)
            .map(|d| d.message.as_str())
            .collect();
        assert!(
            errs.len() == 1 && errs[0].starts_with(says),
            "{keys}:\n{}",
            render(&o)
        );
    }

    // A bad pattern is reported once, however many instances there are.
    let o = check(
        &cfg(&[
            ("N", "50"),
            ("REST", "[process.a.ready]\nline = 'x${pinout.instance}('"),
        ]),
        &[],
        &host(),
    );
    assert_eq!(
        o.diags
            .all()
            .iter()
            .filter(|d| d.code == "group::option")
            .count(),
        1,
        "{}",
        render(&o)
    );
}
