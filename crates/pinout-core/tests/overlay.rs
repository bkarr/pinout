//! Overlays (spec §9 step 6, C-7f): the config as if the overlay were
//! edited into it, and what an overlay may not contain.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

mod common;

use common::{cfg, check_overlay, host, messages, render};
use pinout_core::validate::Outcome;

fn config() -> String {
    cfg(&[
        (
            "A",
            "args = \"--level ${level} --name ${who}\"\n\
             env = { KEEP = \"k\", CHANGE = \"old\" }\n\
             reads = [\"q1\", \"q2\"]\n\
             [process.a.vars]\n\
             who = { shell = \"echo config\" }\n\
             [process.a.ready]\n\
             tcp = \"8080\"\n\
             interval = \"1s\"",
        ),
        (
            "REST",
            "[vars]\nlevel = \"info\"\nother = 1\n\
             [objects]\nq1 = { kind = \"queue\" }\nq2 = { kind = \"queue\" }",
        ),
    ])
}

fn ok(overlay: &str, vars: &[&str]) -> Outcome {
    let o = check_overlay(&config(), overlay, vars, &host());
    assert!(!o.diags.has_errors(), "unexpected errors:\n{}", render(&o));
    o
}

fn slot0<'o>(o: &'o Outcome, group: &str) -> &'o pinout_core::plan::LaunchPlan {
    let r = o.resolved.as_ref().unwrap();
    &r.groups
        .iter()
        .find(|g| g.slots.first().is_some_and(|s| s.group_name == group))
        .unwrap_or_else(|| panic!("no slot of {group}"))
        .slots[0]
}

fn argv(o: &Outcome, group: &str) -> Vec<String> {
    slot0(o, group)
        .argv
        .iter()
        .map(|a| a.text.clone())
        .collect()
}

/// verifies: C-7f; spec: §9
#[test]
fn an_empty_overlay_changes_nothing() {
    let o = ok("", &[]);
    assert!(o.overlay_groups.is_empty());
    assert_eq!(argv(&o, "a")[..3], ["/bin/true", "--level", "info"]);
    assert_eq!(slot0(&o, "a").env_value("CHANGE"), Some("old"));
}

/// verifies: C-7f; spec: §9
#[test]
fn a_group_is_merged_key_by_key() {
    let o = ok(
        "format = 1\n\
         [process.a]\n\
         instances = 3\n\
         env = { CHANGE = \"new\", ADDED = \"a\" }\n\
         reads = [\"q2\"]\n\
         [process.a.ready]\n\
         interval = \"2s\"\n",
        &[],
    );
    assert_eq!(o.overlay_groups, ["a"]);
    let r = o.resolved.as_ref().unwrap();
    assert_eq!(r.groups[0].plan.instances, 3);
    // A table is merged: what the overlay leaves out is kept.
    let s = slot0(&o, "a");
    assert_eq!(s.env_value("KEEP"), Some("k"));
    assert_eq!(s.env_value("CHANGE"), Some("new"));
    assert_eq!(s.env_value("ADDED"), Some("a"));
    let app = o.app.as_ref().unwrap();
    let a = &app.groups[0];
    // An array is replaced.
    assert_eq!(a.reads.len(), 1);
    // A nested table is merged too: `tcp` stays, `interval` changes.
    let ready = a.ready.as_ref().expect("ready");
    assert!(ready.tcp.is_some());
    assert_eq!(
        ready.interval.spec,
        pinout_core::model::Num::Lit(std::time::Duration::from_secs(2))
    );
}

/// verifies: C-7f; spec: §9
#[test]
fn variables_are_replaced_whole_and_still_lose_to_the_command_line() {
    // A group's variable: `{ shell = … }` becomes a literal, not a mix.
    let o = ok(
        "[process.a.vars]\nwho = \"overlay\"\n[vars]\nlevel = \"debug\"\n",
        &[],
    );
    assert_eq!(argv(&o, "a")[2..], ["debug", "--name", "overlay"]);
    let app = o.app.as_ref().unwrap();
    assert!(app.globals.contains_key("other"), "other config vars stay");
    // `[vars]` of the overlay is layer 0: the command line wins.
    let o = ok("[vars]\nlevel = \"debug\"\n", &["level=warn"]);
    assert_eq!(argv(&o, "a")[2], "warn");
}

/// verifies: C-7f; spec: §9
#[test]
fn an_overlay_adds_tool_groups_and_objects() {
    let o = ok(
        "[objects]\ntrace_q = { kind = \"queue\" }\n\
         [process.tracer]\n\
         tool = true\n\
         working_dir = \"/srv\"\n\
         exec = \"/bin/true\"\n\
         reads = [\"trace_q\"]\n",
        &[],
    );
    assert_eq!(o.overlay_groups, ["tracer"]);
    let app = o.app.as_ref().unwrap();
    assert!(app.groups.iter().any(|g| g.name == "tracer" && g.tool));
    assert!(app.objects.iter().any(|o| o.name == "trace_q"));
}

/// verifies: C-7f; spec: §9
#[test]
fn what_an_overlay_may_not_contain_is_an_error_in_the_overlay() {
    for (overlay, path, says) in [
        ("[app]\nid = \"x\"\n", "app", "cannot change `[app]`"),
        (
            "[[stage]]\nname = \"s\"\ngroups = [\"a\"]\n",
            "stage",
            "cannot change stages",
        ),
        (
            "[fanout.f]\nfrom = \"q1\"\n",
            "fanout",
            "cannot change fan-outs",
        ),
        (
            "[job.j]\nexec = \"/bin/true\"\n",
            "job",
            "cannot change jobs",
        ),
        (
            "[watch.w]\npath = \"/x\"\n",
            "watch",
            "cannot change watches",
        ),
        (
            "[objects]\nq1 = { kind = \"queue\" }\n",
            "objects.q1",
            "object `q1` is in the config",
        ),
        (
            "[process.a]\ntool = true\n",
            "process.a.tool",
            "cannot change `tool` of group `a`",
        ),
        (
            "[process.b]\nworking_dir = \"/srv\"\nexec = \"/bin/true\"\n",
            "process.b",
            "only a tool group",
        ),
        ("process = 1\n", "process", "expected a table"),
    ] {
        let o = check_overlay(&config(), overlay, &[], &host());
        let d = o
            .diags
            .all()
            .iter()
            .find(|d| d.code == "overlay::table")
            .unwrap_or_else(|| panic!("{overlay}: {}", render(&o)));
        assert_eq!(&*d.path, path, "{overlay}");
        assert!(d.message.contains(says), "{overlay}: {}", d.message);
        assert_eq!(o.sources.get(d.file).unwrap().name, "overlay.toml");
        assert!(o.app.is_none());
    }
}

/// verifies: C-7f; spec: §9
#[test]
fn errors_are_reported_where_the_key_was_written() {
    // A wrong value from the overlay is reported in the overlay, at its line.
    let o = check_overlay(
        &config(),
        "\n[process.a]\ninstances = \"many\"\n",
        &[],
        &host(),
    );
    let text = render(&o);
    assert!(
        text.contains("overlay.toml:3:13: process.a.instances"),
        "{text}"
    );
    // An unknown key in a merged table, too; the config's keys stay in the
    // config.
    let o = check_overlay(&config(), "[process.a.ready]\nbogus = 1\n", &[], &host());
    assert_eq!(
        messages(&o, "config::unknown_key").len(),
        1,
        "{}",
        render(&o)
    );
    assert!(render(&o).contains("overlay.toml:2:1: process.a.ready.bogus"));
    // A syntax error of the overlay.
    let o = check_overlay(&config(), "[process.a\n", &[], &host());
    assert!(render(&o).starts_with("overlay.toml:1:"), "{}", render(&o));
    assert!(o.diags.has_code("toml::syntax"));
}
