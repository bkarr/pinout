//! The example of specification §3.8, validated against an in-memory host.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

mod common;

use pinout_core::Options;
use pinout_core::host::FakeHost;

const DEMO: &str = include_str!("../../../examples/demo.toml");
const DEMO_VARS: &str = include_str!("../../../examples/demo-eu1-vars.toml");

fn demo_host() -> FakeHost {
    let mut h = FakeHost::new();
    h.files
        .insert("/etc/demo/eu1.toml".to_owned(), DEMO_VARS.to_owned());
    h.env
        .insert("DEMO_MQ_PW".to_owned(), "hunter2-secret".to_owned());
    for d in ["perf_log", "server", "handler", "reader", "token_monitor"] {
        h.dirs.insert(format!("/opt/demo/eu1/{d}"));
        h.executables.insert(format!("/opt/demo/eu1/{d}/{d}"));
    }
    h.dirs.insert("/opt/agent".to_owned());
    h.executables.insert("/opt/agent/analyze".to_owned());
    h.dirs.insert("/opt/demo/bin".to_owned());
    h.executables.insert("/usr/bin/numactl".to_owned());
    h.shell_ok("numactl --hardware | awk '/available/ {print $2}'", "2\n");
    h
}

/// verifies: CFG-1, CFG-4, CFG-4a, CFG-6, CFG-7, CFG-10, CLI-1a, CLI-2, CLI-2a, ST-1, P-1, P-1b, P-2, NF-8; spec: §3.8
#[test]
fn the_specification_example_validates() {
    let host = demo_host();
    let o = common::check(DEMO, &["region=eu1"], &host);
    assert_eq!(o.diags.all(), &[], "{}", common::render(&o));
    let app = o.app.expect("app");
    assert_eq!(app.stages.len(), 3);
    assert_eq!(app.groups.len(), 6);
    // No shell command runs without --run-shell (CLI-2).
    assert!(host.shell_log.borrow().is_empty());
    let r = o.resolved.expect("resolved");
    assert_eq!(r.app.id.text, "demo_eu1");
    let server = &r.groups[app.group_by_name("server").unwrap().id.0 as usize];
    assert_eq!(server.plan.instances, 32);
    // `nodes` comes from a shell variable, so the prefix is unknown here.
    assert!(!server.slots[0].complete);
}

/// verifies: CLI-2a, NS-2, NS-2c, NS-3, NS-3b, NS-5, NS-6, P-11, P-11a, P-11b, P-11d, S-5a, P-9b, SO-6d; spec: §3.8
#[test]
fn the_example_resolves_as_the_specification_describes() {
    let host = demo_host();
    let (app, r) = common::ok_with(
        DEMO,
        &["region=eu1"],
        &host,
        Options {
            run_shell: true,
            check_owned: false,
        },
    );
    let group = |name: &str| &r.groups[app.group_by_name(name).unwrap().id.0 as usize];
    let server = group("server");
    assert_eq!(server.plan.instances, 32);
    assert_eq!(server.plan.batch, Some(4)); // max(1, 32 / 8)
    assert_eq!(
        server.plan.critical,
        pinout_core::plan::CriticalPlan::MinReady(16)
    );
    let s0 = &server.slots[0];
    assert_eq!(
        s0.display_command(),
        "numactl --preferred=1 --cpunodebind=1 ./server --id server1 --port 29000"
    );
    assert_eq!(s0.exe.as_deref(), Some("/usr/bin/numactl"));
    let s5 = &server.slots[5];
    assert_eq!(
        s5.display_command(),
        "numactl --preferred=0 --cpunodebind=0 ./server --id server6 --port 29005"
    );
    // Object names are variables holding physical names (NS-5).
    let perf = &group("perf_log").slots[0];
    assert_eq!(perf.display_command(), "./perf_log eu1 output_q_4242");
    // The cycle hands out hubs round-robin.
    let reader = group("reader");
    assert_eq!(
        reader.slots[0].display_command(),
        "./reader mq1 query_q_4242"
    );
    assert_eq!(
        reader.slots[1].display_command(),
        "./reader mq2 query_q_4242"
    );
    // The secret reaches the reader's environment and nothing else, and is
    // marked so that every output shows it as `***`.
    let pw = reader.slots[0]
        .env
        .iter()
        .find(|e| e.name == "MQ_PASSWORD")
        .unwrap();
    assert!(pw.value.secret);
    assert_eq!(pw.value.text, "hunter2-secret");
    assert_eq!(pw.value.display(), "***");
    assert!(reader.slots[0].env.iter().all(|e| e.name != "DEMO_MQ_PW"));
    assert!(r.secrets.scrub("x hunter2-secret y").contains("***"));
    // Control queue and the on-ready message.
    let mon = &group("token_monitor").slots[0];
    assert_eq!(
        mon.display_command(),
        "./token_monitor 300 token_q_4242 pinout_ctl_demo_eu1_4242"
    );
    let late = &server.late[0];
    match &late.on_ready[0].kind {
        pinout_core::plan::ActionPlanKind::QueuePut { queue, fields } => {
            assert_eq!(queue.text, "token_q_4242");
            assert_eq!(fields[0].text, "29000");
            assert_eq!(fields[1].text, "server1");
        }
        other => panic!("unexpected action {other:?}"),
    }
    // The tool group has its own control queue (I-6).
    assert!(app.group_by_name("agent").unwrap().control.is_some());
    assert_eq!(r.objects.len(), 5);
}
