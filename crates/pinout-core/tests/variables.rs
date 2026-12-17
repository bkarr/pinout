//! The rules of specification §4, one table or scenario per rule.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

mod common;

use common::{Session, cfg, check, check_with, host, messages, ok, ok_with, render};
use indexmap::IndexMap;
use pinout_core::Options;
use pinout_core::model::{DefSite, GroupId, InstanceEval, StageId, VarSource};
use pinout_core::plan::{LaunchOptions, late_plan, launch_plan, new_slot, pin_scope};
use pinout_core::vars::Level;
use pinout_core::vars::draws::Draws;
use pinout_core::vars::eval::{Evaluator, Mode};
use pinout_core::vars::scope::Scopes;
use pinout_core::vars::template::Template;
use pinout_core::vars::value::{Tagged, Value};

const TWO_STAGES: &str = r#"
[app]
id = "demo"

[vars]
x = "global"
y = "global-y"

[[stage]]
name = "one"
groups = ["a", "b"]
vars = { x = "stage" }

[[stage]]
name = "two"
groups = ["c"]

[process.a]
instances = 1
working_dir = "/srv"
exec = "/bin/true"
args = "${x} ${y}"
vars = { x = "group" }

[process.b]
instances = 1
working_dir = "/srv"
exec = "/bin/true"
args = "${x} ${y}"

[process.c]
instances = 1
working_dir = "/srv"
exec = "/bin/true"
args = "${x} ${y}"
"#;

fn args_of(r: &pinout_core::validate::Resolved, group: usize, slot: usize) -> String {
    r.groups[group].slots[slot]
        .argv
        .iter()
        .skip(1)
        .map(|w| w.text.clone())
        .collect::<Vec<_>>()
        .join(" ")
}

/// verifies: NS-1, NS-1b; spec: §4.1
#[test]
fn inner_scopes_shadow_outer_ones() {
    let (_, r) = ok(TWO_STAGES, &[], &host());
    assert_eq!(args_of(&r, 0, 0), "group global-y");
    assert_eq!(args_of(&r, 1, 0), "stage global-y");
    assert_eq!(args_of(&r, 2, 0), "global global-y");
}

/// verifies: NS-7b, NS-7c, NS-3, NS-3a; spec: §4.3
#[test]
fn levels_follow_kind_dependencies_and_per() {
    // (definition, expected level or the code of the error)
    let table: &[(&str, Result<Level, &str>)] = &[
        ("v = 1", Ok(Level::Global)),
        ("v = \"${lit}\"", Ok(Level::Global)),
        ("v = { shell = \"true\" }", Ok(Level::Global)),
        ("v = { expr = \"${lit} + 1\" }", Ok(Level::Global)),
        (
            "v = { map = \"${lit}\", pairs = { \"5\" = 1 }, default = 0 }",
            Ok(Level::Global),
        ),
        ("v = { file = \"/f\" }", Ok(Level::Global)),
        ("v = { counter = { start = 1 } }", Ok(Level::Instance)),
        ("v = { cycle = [1, 2] }", Ok(Level::Instance)),
        // per on a stateful variable may be less specific (NS-3a).
        (
            "v = { counter = { start = 1 }, per = \"group\" }",
            Ok(Level::Group),
        ),
        (
            "v = { counter = { start = 1 }, per = \"stage\" }",
            Ok(Level::Stage),
        ),
        (
            "v = { counter = { start = 1 }, per = \"global\" }",
            Ok(Level::Global),
        ),
        ("v = { cycle = [1, 2], per = \"group\" }", Ok(Level::Group)),
        // per on a stateless variable makes it more specific (NS-7c).
        (
            "v = { shell = \"true\", per = \"instance\" }",
            Ok(Level::Instance),
        ),
        (
            "v = { shell = \"true\", per = \"group\" }",
            Ok(Level::Group),
        ),
        ("v = { literal = 5, per = \"stage\" }", Ok(Level::Stage)),
        // The level of a dependency carries over (NS-7b).
        ("v = \"${ctr}\"", Ok(Level::Instance)),
        ("v = { expr = \"${ctr} % 2\" }", Ok(Level::Instance)),
        ("v = { shell = \"check ${ctr}\" }", Ok(Level::Instance)),
        (
            "v = { map = \"${ctr}\", pairs = { a = 1 }, default = 0 }",
            Ok(Level::Instance),
        ),
        ("v = \"${pinout.stage}\"", Ok(Level::Stage)),
        ("v = \"${pinout.group}\"", Ok(Level::Group)),
        ("v = \"${pinout.instance}\"", Ok(Level::Instance)),
        ("v = \"${pinout.instance_pid}\"", Ok(Level::InstanceSpawn)),
        (
            "v = \"${pinout.app_id} ${pinout.pid} ${pinout.host} ${pinout.env.HOME}\"",
            Ok(Level::Global),
        ),
        ("v = \"${grp}\"", Ok(Level::Group)),
        (
            "v = { counter = { start = \"${grp}\" }, per = \"group\" }",
            Ok(Level::Group),
        ),
        // per less specific than a dependency is an error (NS-7c).
        (
            "v = { expr = \"${ctr}\", per = \"group\" }",
            Err("vars::per"),
        ),
        (
            "v = { literal = \"${pinout.group}\", per = \"stage\" }",
            Err("vars::per"),
        ),
        (
            "v = { counter = { start = \"${ctr}\" }, per = \"group\" }",
            Err("vars::per"),
        ),
        (
            "v = { shell = \"x ${pinout.instance}\", per = \"global\" }",
            Err("vars::per"),
        ),
    ];
    for (def, expected) in table {
        let config = cfg(&[(
            "REST",
            &format!(
                "[vars]\nlit = \"5\"\nctr = {{ counter = {{ start = 1 }} }}\ngrp = {{ literal = 1, per = \"group\" }}\n{def}"
            ),
        )]);
        let mut h = host();
        h.files.insert("/f".to_owned(), "x".to_owned());
        let o = check(&config, &[], &h);
        match expected {
            Ok(level) => {
                let app = o
                    .app
                    .unwrap_or_else(|| panic!("{def}:\n{}", o.diags.render_plain(&o.sources)));
                assert_eq!(app.level(DefSite::Global, "v"), Some(*level), "{def}");
            }
            Err(code) => assert!(o.diags.has_code(code), "{def}:\n{}", render(&o)),
        }
    }
}

/// verifies: NS-7b; spec: §4.3
#[test]
fn a_definition_is_at_least_as_specific_as_its_scope() {
    let (app, _) = ok(TWO_STAGES, &[], &host());
    assert_eq!(app.level(DefSite::Global, "x"), Some(Level::Global));
    assert_eq!(
        app.level(DefSite::Stage(StageId(0)), "x"),
        Some(Level::Stage)
    );
    assert_eq!(
        app.level(DefSite::Group(GroupId(0)), "x"),
        Some(Level::Group)
    );
}

const COUNTERS: &str = r#"
[app]
id = "demo"

[vars]
port_base = 29000
port = { counter = { start = "${port_base}" } }
admin_port = { expr = "${port_base} + 1000" }
shared = { counter = { start = 500, step = 10 }, per = "group" }
staged = { counter = { start = 7 }, per = "stage" }

[[stage]]
name = "one"
groups = ["a", "b"]

[[stage]]
name = "two"
groups = ["c"]

[process.a]
instances = 2
working_dir = "/srv"
exec = "/bin/true"
args = "${port} ${id} ${twice} ${shared} ${staged}"
[process.a.vars]
id = { counter = { start = 1 } }
twice = { expr = "${id} * 2" }

[process.b]
instances = 2
working_dir = "/srv"
exec = "/bin/true"
args = "${port} ${id} ${shared} ${staged}"
[process.b.vars]
id = { counter = { start = 100, step = -1 } }

[process.c]
instances = 1
working_dir = "/srv"
exec = "/bin/true"
args = "${port} ${shared} ${staged} ${admin_port}"
"#;

/// verifies: NS-3, NS-3a, NS-3b, NS-2d, NS-2; spec: §4.4
#[test]
fn counters_draw_once_per_scope_of_their_level() {
    let (_, r) = ok(COUNTERS, &[], &host());
    // `port` is global and per instance: one sequence across all groups.
    // `id` is per group definition: each group has its own sequence.
    // `twice` uses the same draw of `id` as `${id}` (NS-2d).
    // `shared` is per group, `staged` per stage.
    assert_eq!(args_of(&r, 0, 0), "29000 1 2 500 7");
    assert_eq!(args_of(&r, 0, 1), "29001 2 4 500 7");
    assert_eq!(args_of(&r, 1, 0), "29002 100 510 7");
    assert_eq!(args_of(&r, 1, 1), "29003 99 510 7");
    assert_eq!(args_of(&r, 2, 0), "29004 520 8 30000");
}

/// verifies: NS-7a, CFG-7b, NS-1a; spec: §4.2
#[test]
fn a_command_line_value_replaces_a_definition_and_dependents_follow() {
    let (app, r) = ok(COUNTERS, &["port_base=31000"], &host());
    assert_eq!(args_of(&r, 2, 0), "31004 520 8 32000");
    assert_eq!(app.globals["port_base"].source, VarSource::CliPair);
    // Whatever its kind was: a counter overridden is a plain value.
    let (app, r) = ok(COUNTERS, &["port=1"], &host());
    assert_eq!(app.level(DefSite::Global, "port"), Some(Level::Global));
    assert_eq!(args_of(&r, 0, 1), "1 2 4 500 7");
}

/// verifies: CFG-6, CFG-7, CFG-7a, CFG-7b, CFG-3a, NS-1a; spec: §4.2
#[test]
fn the_global_scope_is_merged_in_precedence_order() {
    let config = cfg(&[
        (
            "APP",
            "variable_files = [\"/etc/${region}.toml\", \"/etc/${second}.json\"]",
        ),
        ("N", "\"${count}\""),
        (
            "A",
            "args = \"${a} ${b} ${c} ${d} ${list} ${tbl.k} ${list.length}\"",
        ),
        (
            "REST",
            "[vars]\na = \"config\"\nb = \"config\"\nc = \"config\"\nd = \"config\"\ncount = 1",
        ),
    ]);
    let mut h = host();
    // The first file names the second; both paths use earlier values.
    h.files.insert(
        "/etc/eu.toml".to_owned(),
        "b = \"file1\"\nc = \"file1\"\nd = \"file1\"\nsecond = \"more\"\nlist = [1, 2, 3]\n"
            .to_owned(),
    );
    h.files.insert(
        "/etc/more.json".to_owned(),
        r#"{"c": "file2", "tbl": {"k": true}}"#.to_owned(),
    );
    h.files.insert(
        "/cli.toml".to_owned(),
        "d = \"clifile\"\ncount = \"1\"\n".to_owned(),
    );
    let (app, r) = ok(&config, &["region=eu", "/cli.toml", "count=2"], &h);
    // config < variable files (in order) < command line (in order).
    assert_eq!(args_of(&r, 0, 0), "config file1 file2 clifile 1 2 3 true 3");
    // A command-line pair is a string, converted where a number is needed.
    assert_eq!(r.groups[0].plan.instances, 2);
    assert_eq!(app.globals["a"].source, VarSource::Config);
    assert_eq!(app.globals["b"].source, VarSource::VariableFile);
    assert_eq!(app.globals["d"].source, VarSource::CliFile);
    assert_eq!(app.globals["count"].source, VarSource::CliPair);

    // Later on the command line wins, whatever the form.
    let (_, r) = ok(&config, &["region=eu", "count=2", "/cli.toml"], &h);
    assert_eq!(r.groups[0].plan.instances, 1);
}

/// verifies: CFG-5a, NS-6, CFG-7c; spec: §4.2
#[test]
fn clashes_are_errors_whichever_layer_they_come_from() {
    let config = cfg(&[("REST", "[objects.q]")]);
    let mut h = host();
    h.files.insert("/v.toml".to_owned(), "q = 1\n".to_owned());
    for vars in [&["q=1"][..], &["/v.toml"][..]] {
        assert!(
            check(&config, vars, &h).diags.has_code("names::clash"),
            "{vars:?}"
        );
    }
    assert!(
        check(&config, &["pinout=1"], &h)
            .diags
            .has_code("names::reserved")
    );
    assert!(
        check(&config, &["/missing.toml"], &h)
            .diags
            .has_code("cli::bad_var")
    );
    assert!(check(&config, &["=x"], &h).diags.has_code("cli::bad_var"));
}

/// verifies: P-9c, NS-3, NS-3b, S-9, NS-7d; spec: §4.4
#[test]
fn pins_survive_restarts_and_counters_never_reuse_a_value() {
    let mut s = Session::new(COUNTERS, &[], host());
    let a = GroupId(0);
    let port = |plan: &pinout_core::plan::LaunchPlan| plan.argv[1].text.clone();
    let (s0, s1) = s.with(|c| {
        let global = c.ev.scopes().global();
        pin_scope(c, global);
        (
            new_slot(c, a, 0, IndexMap::new()).unwrap(),
            new_slot(c, a, 1, IndexMap::new()).unwrap(),
        )
    });
    let first = s.with(|c| launch_plan(c, s0, LaunchOptions::default()).unwrap());
    assert_eq!(port(&first), "29000");
    // A restart renders the plan again from the same scope: same values.
    for _ in 0..3 {
        let again = s.with(|c| launch_plan(c, s0, LaunchOptions::default()).unwrap());
        assert_eq!(again, first);
    }
    assert_eq!(
        port(&s.with(|c| launch_plan(c, s1, LaunchOptions::default()).unwrap())),
        "29001"
    );
    // Scaling down deletes the slot; its values are not handed out again.
    s.scopes.remove_instance(s1);
    let s2 = s.with(|c| new_slot(c, a, 2, IndexMap::new()).unwrap());
    let third = s.with(|c| launch_plan(c, s2, LaunchOptions::default()).unwrap());
    assert_eq!(port(&third), "29002");
    assert_eq!(third.argv[2].text, "3");
    assert_eq!(third.env_value("PINOUT_INDEX"), Some("2"));
}

/// verifies: CFG-10; spec: §4.6
#[test]
fn a_dry_run_consumes_no_draws() {
    let s = Session::new(COUNTERS, &[], host());
    // Validation rendered five slots; the real counters are untouched.
    assert_eq!(
        s.draws.peek_counter(&(DefSite::Global, "port".to_owned())),
        None
    );
    let draws = Draws::new();
    let key = (DefSite::Global, "n".to_owned());
    assert_eq!(draws.counter(&key, 5, 2).unwrap(), 5);
    let snap = draws.snapshot();
    assert_eq!(snap.counter(&key, 5, 2).unwrap(), 7);
    assert_eq!(snap.counter(&key, 5, 2).unwrap(), 9);
    assert_eq!(draws.counter(&key, 5, 2).unwrap(), 7);
}

/// verifies: P-16; spec: §4.1
#[test]
fn start_overrides_win_in_their_instance_only() {
    let config = cfg(&[
        ("A", "args = \"${hub} ${url} ${fixed}\""),
        (
            "REST",
            "[vars]\nhub = { cycle = [\"mq1\", \"mq2\"] }\nurl = \"amqp://${hub}\"\nfixed = { literal = \"${base}\" }\nbase = \"b\"",
        ),
    ]);
    let mut s = Session::new(&config, &[], host());
    let a = GroupId(0);
    let over = IndexMap::from([(
        "hub".to_owned(),
        Tagged::plain(Value::Str("mq9".to_owned())),
    )]);
    let (plain, special, after) = s.with(|c| {
        let p = new_slot(c, a, 0, IndexMap::new()).unwrap();
        let o = new_slot(c, a, 1, over).unwrap();
        let n = new_slot(c, a, 2, IndexMap::new()).unwrap();
        let plan = |c: &mut _, s| {
            launch_plan(c, s, LaunchOptions::default())
                .unwrap()
                .display_command()
        };
        (plan(c, p), plan(c, o), plan(c, n))
    });
    assert_eq!(plain, "/bin/true mq1 amqp://mq1 b");
    // The override hides the cycle, and what depends on it follows.
    assert_eq!(special, "/bin/true mq9 amqp://mq9 b");
    // The overridden slot drew nothing from the cycle.
    assert_eq!(after, "/bin/true mq2 amqp://mq2 b");
}

/// verifies: NS-2, NS-2a, NS-7b, NS-7d, CLI-2, CLI-2a; spec: §4.4
#[test]
fn shell_variables_run_once_per_scope_of_their_level() {
    let config = cfg(&[
        ("N", "3"),
        ("A", "args = \"${nodes} ${free} ${names} ${names.length}\""),
        (
            "REST",
            "[vars]\nport = { counter = { start = 1 } }\nnodes = { shell = \"count-nodes\", type = \"integer\" }\nfree = { shell = \"check_port ${port}\" }\nnames = { shell = \"list\", type = \"lines\" }",
        ),
    ]);
    let mut h = host();
    h.shell_ok("count-nodes", " 4 \n");
    h.shell_ok("list", "a\nb\n");
    for p in 1..=3 {
        h.shell_ok(&format!("check_port {p}"), &format!("free{p}\n"));
    }
    // Without --run-shell nothing runs, and the values are unknown.
    let (app, r) = ok(&config, &[], &h);
    assert!(h.shell_log.borrow().is_empty());
    assert!(!r.groups[0].slots[0].complete);
    assert_eq!(app.level(DefSite::Global, "free"), Some(Level::Instance));
    assert_eq!(app.groups[0].instance_eval, InstanceEval::Task);

    // With it, each command runs once per scope of its level.
    let (_, r) = ok_with(
        &config,
        &[],
        &h,
        Options {
            run_shell: true,
            check_owned: false,
        },
    );
    assert_eq!(args_of(&r, 0, 0), "4 free1 a b 2");
    assert_eq!(args_of(&r, 0, 2), "4 free3 a b 2");
    let log = h.shell_log.borrow().clone();
    assert_eq!(log.iter().filter(|c| *c == "count-nodes").count(), 1);
    assert_eq!(
        log.iter().filter(|c| c.starts_with("check_port")).count(),
        3
    );

    // Failure, a non-zero status and unparseable output are errors (NS-2a).
    let mut bad = h.clone();
    bad.shell.insert(
        "count-nodes".to_owned(),
        Ok(pinout_core::host::ShellOutput {
            status: Some(3),
            stdout: String::new(),
        }),
    );
    let o = check_with(
        &config,
        &[],
        &bad,
        Options {
            run_shell: true,
            check_owned: false,
        },
    );
    assert_eq!(
        messages(&o, "vars::shell"),
        ["shell command `count-nodes` failed: exit status 3"]
    );
    bad.shell_ok("count-nodes", "many\n");
    let o = check_with(
        &config,
        &[],
        &bad,
        Options {
            run_shell: true,
            check_owned: false,
        },
    );
    assert_eq!(
        messages(&o, "vars::shell"),
        ["shell command `count-nodes` failed: output is not an integer"]
    );
    bad.shell.insert(
        "count-nodes".to_owned(),
        Err("timed out after 30s".to_owned()),
    );
    let o = check_with(
        &config,
        &[],
        &bad,
        Options {
            run_shell: true,
            check_owned: false,
        },
    );
    assert!(o.diags.has_code("vars::shell"));
    // One failing variable is reported once, not once per use.
    assert_eq!(o.diags.error_count(), 1, "{}", render(&o));
}

/// verifies: P-11b, P-11c, P-11d, P-11e, P-11f; spec: §4.9
#[test]
fn taint_follows_every_derivation() {
    let config = cfg(&[
        (
            "A",
            "args = \"${plain} ${n}\"\nenv = { A = \"${pw}\", B = \"${derived}\", C = \"${sum}\", D = \"${looked}\", E = \"${marked}\", F = \"${file}\", G = \"${plain}\", H = \"${pinout.env.MISSING|dflt}\", I = \"${picked}\" }",
        ),
        (
            "REST",
            "[vars]\npw = \"${pinout.env.PW}\"\nderived = \"user:${pw}@host\"\nn = { literal = \"${pinout.env.NUM}\" }\nsum = { expr = \"${n} + 1\" }\nlooked = { map = \"k\", pairs = { k = \"${pw}\" } }\nmarked = { literal = \"token\", secret = true }\nfile = { file = \"/run/creds/db\" }\nplain = \"hello\"\npicked = { cycle = [\"${pw}\"], per = \"global\" }",
        ),
    ]);
    let mut h = host();
    h.env.insert("PW".to_owned(), "sesame-open".to_owned());
    h.env.insert("NUM".to_owned(), "41".to_owned());
    h.files
        .insert("/run/creds/db".to_owned(), "  filepw\n".to_owned());
    let o = check(&config, &[], &h);
    assert_eq!(o.diags.error_count(), 0, "{}", render(&o));
    // `n` is secret and on the command line: one warning (P-11f).
    assert_eq!(o.diags.warning_count(), 1);
    let r = o.resolved.unwrap();
    let plan = &r.groups[0].slots[0];
    let env = |name: &str| {
        plan.env
            .iter()
            .find(|e| e.name == name)
            .unwrap()
            .value
            .clone()
    };
    for (name, text) in [
        ("A", "sesame-open"),
        ("B", "user:sesame-open@host"),
        ("C", "42"),
        ("D", "sesame-open"),
        ("E", "token"),
        ("F", "filepw"),
        ("H", "dflt"),
        ("I", "sesame-open"),
    ] {
        let v = env(name);
        assert_eq!(v.text, text, "{name}");
        assert!(v.secret, "{name} should be secret");
        assert_eq!(v.display(), "***");
    }
    assert!(!env("G").secret);
    // Only the word that holds the secret is redacted.
    assert_eq!(plan.display_command(), "/bin/true hello ***");
    assert!(plan.secret_args);
    // The second line of defence knows the values of at least 4 bytes.
    assert_eq!(r.secrets.scrub("x sesame-open filepw 41"), "x *** *** 41");
}

/// verifies: NS-6, NS-6a; spec: §4.8
#[test]
fn builtins_are_available_only_at_their_level() {
    // (built-in, legal at app level, legal at launch, legal after spawn)
    let table = [
        ("pinout.app_id", true, true, true),
        ("pinout.pid", true, true, true),
        ("pinout.host", true, true, true),
        ("pinout.control_q", true, true, true),
        ("pinout.env.HOME", true, true, true),
        ("pinout.stage", false, true, true),
        ("pinout.group", false, true, true),
        ("pinout.instance", false, true, true),
        ("pinout.instance_pid", false, false, true),
        ("pinout.nonsense", false, false, false),
        ("pinout", false, false, false),
        ("pinout.env", false, false, false),
        ("pinout.pid.x", false, false, false),
    ];
    for (name, app_ok, launch_ok, late_ok) in table {
        let r = format!("${{{name}}}");
        let app_level = [
            cfg(&[("APP", &format!("title = \"{r}\""))]),
            cfg(&[(
                "REST",
                &format!("[job.j]\ninterval = 1\nworking_dir = \"/\"\ncommand = \"{r}\""),
            )]),
            cfg(&[(
                "REST",
                &format!("[watch.w]\npath = \"{r}\"\naction = \"shutdown\""),
            )]),
        ];
        let launch = [
            cfg(&[("A", &format!("args = \"{r}\""))]),
            cfg(&[("A", &format!("env = {{ X = \"{r}\" }}"))]),
            cfg(&[("REST", &format!("[process.a.pre_check]\ncommand = \"{r}\""))]),
        ];
        let late = [
            cfg(&[("REST", &format!("[process.a.ready]\ncommand = \"{r}\""))]),
            cfg(&[(
                "A",
                &format!("stop = [{{ action = \"shell\", command = \"{r}\" }}]"),
            )]),
            cfg(&[(
                "REST",
                &format!(
                    "[objects.q]\n[[process.a.on_ready]]\nqueue = \"${{q}}\"\nfields = [\"{r}\"]"
                ),
            )]),
            cfg(&[(
                "REST",
                &format!(
                    "[process.a.restart_seq]\nsteps = [{{ action = \"shell\", command = \"{r}\" }}]"
                ),
            )]),
        ];
        for (configs, legal) in [
            (&app_level[..], app_ok),
            (&launch[..], launch_ok),
            (&late[..], late_ok),
        ] {
            for config in configs {
                let o = check(config, &[], &host());
                assert_eq!(
                    !o.diags.has_code("vars::builtin"),
                    legal,
                    "{name} in:\n{config}\n{}",
                    render(&o)
                );
                if legal {
                    assert!(!o.diags.has_errors(), "{name}:\n{}", render(&o));
                }
            }
        }
    }
    // A group-level field may not use an instance value.
    let o = check(&cfg(&[("N", "\"${pinout.instance}\"")]), &[], &host());
    assert!(o.diags.has_code("vars::builtin"), "{}", render(&o));
    // A tool group is in no stage.
    let tool = "[app]\nid = \"t\"\n[[stage]]\nname = \"s\"\ngroups = [\"a\"]\n[process.a]\ninstances = 0\nworking_dir = \"/\"\nexec = \"/x\"\n[process.t]\ntool = true\ninstances = 0\nworking_dir = \"/\"\nexec = \"/x\"\nargs = \"${pinout.stage}\"\n";
    assert!(check(tool, &[], &host()).diags.has_code("vars::builtin"));
}

/// verifies: NS-6, NS-5, SO-2, SO-2a; spec: §4.8
#[test]
fn builtin_values() {
    let config = r#"
[app]
id = "demo_${region}"
[vars]
region = "eu1"
[objects]
out_q = {}
shared = { ownership = "exported" }
named = { name = "demo_out_${region}" }
[[stage]]
name = "workers"
groups = ["server"]
[process.server]
instances = 2
working_dir = "/srv"
exec = "/bin/true"
args = "${pinout.app_id} ${pinout.pid} ${pinout.host} ${pinout.control_q} ${pinout.stage} ${pinout.group} ${pinout.instance} ${out_q} ${shared} ${named}"
stop = [{ action = "shell", command = "kill ${pinout.instance_pid}" }]
[process.tool]
tool = true
instances = 1
working_dir = "/srv"
exec = "/bin/true"
args = "${pinout.control_q} ${pinout.group}"
control = { allow = ["status"] }
"#;
    let mut s = Session::new(config, &[], host());
    let (plan, tool, scope) = s.with(|c| {
        let _ = new_slot(c, GroupId(0), 0, IndexMap::new()).unwrap();
        let s1 = new_slot(c, GroupId(0), 1, IndexMap::new()).unwrap();
        let t = new_slot(c, GroupId(1), 0, IndexMap::new()).unwrap();
        (
            launch_plan(c, s1, LaunchOptions::default()).unwrap(),
            launch_plan(c, t, LaunchOptions::default()).unwrap(),
            s1,
        )
    });
    assert_eq!(
        plan.display_command(),
        "/bin/true demo_eu1 4242 testhost pinout_ctl_demo_eu1_4242 workers server 1 out_q_4242 shared demo_out_eu1"
    );
    // A group with its own control queue sees that one (I-6).
    assert_eq!(
        tool.display_command(),
        "/bin/true pinout_gctl_demo_eu1_4242_tool tool"
    );
    assert_eq!(plan.env_value("PINOUT_INSTANCE"), Some("demo_eu1_4242"));
    assert_eq!(plan.env_value("PINOUT_APP"), Some("demo_eu1"));
    assert_eq!(plan.env_value("PINOUT_GROUP"), Some("server"));
    assert_eq!(plan.env_value("PINOUT_INDEX"), Some("1"));
    assert_eq!(plan.env_value("PINOUT_FD"), None);

    // The pid exists only after spawn, and each launch has its own.
    let stop_command = |s: &mut Session| {
        s.with(|c| match &late_plan(c, scope).unwrap().stop[0].action {
            pinout_core::plan::StepPlanAction::Shell { command, .. } => command.text.clone(),
            other => panic!("{other:?}"),
        })
    };
    {
        let mut ev = Evaluator::new(&s.app, &mut s.scopes, &s.draws, &s.host, Mode::Real);
        let t = Template::parse("${pinout.instance_pid}").unwrap();
        assert!(ev.render(&t, scope).is_err());
    }
    s.scopes.bind_pid(scope, Some(777));
    assert_eq!(stop_command(&mut s), "kill 777");
    s.scopes.bind_pid(scope, Some(888));
    assert_eq!(stop_command(&mut s), "kill 888");
}

/// verifies: NS-2, NS-2a; spec: §4.3
#[test]
fn cycle_map_and_file_kinds() {
    let config = cfg(&[
        ("N", "3"),
        (
            "A",
            "args = \"${hub} ${alt} ${port_of} ${fallback} ${cred}\"",
        ),
        (
            "REST",
            "[vars]\nhubs = [\"h1\", \"h2\"]\nhub = { cycle = \"${hubs}\" }\nalt = { cycle = [10, 20, 30] }\nports = { h1 = 1, h2 = 2 }\nport_of = { map = \"${hub}\", pairs = \"${ports}\" }\nfallback = { map = \"${alt}\", pairs = { \"10\" = \"ten\" }, default = \"other\" }\ncred = { file = \"/c\" }",
        ),
    ]);
    let mut h = host();
    h.files.insert("/c".to_owned(), "abc\n".to_owned());
    let (_, r) = ok(&config, &[], &h);
    assert_eq!(args_of(&r, 0, 0), "h1 10 1 ten abc");
    assert_eq!(args_of(&r, 0, 1), "h2 20 2 other abc");
    assert_eq!(args_of(&r, 0, 2), "h1 30 1 other abc");

    // A missing key without a default, and an unreadable file, are errors.
    let bad = cfg(&[
        ("A", "args = \"${m} ${f}\""),
        (
            "REST",
            "[vars]\nm = { map = \"x\", pairs = { a = 1 } }\nf = { file = \"/nope\" }",
        ),
    ]);
    let o = check(&bad, &[], &host());
    assert_eq!(
        messages(&o, "vars::eval"),
        [
            "map has no entry for key `x` and no default",
            "cannot read file `/nope`: no such file"
        ]
    );
}

/// verifies: NS-7; spec: §4.3
#[test]
fn variables_are_evaluated_in_dependency_order_and_cycles_are_named() {
    let (_, r) = ok(
        &cfg(&[
            ("A", "args = \"${c}\""),
            ("REST", "[vars]\nc = \"${b}!\"\nb = \"${a}?\"\na = 1"),
        ]),
        &[],
        &host(),
    );
    assert_eq!(args_of(&r, 0, 0), "1?!");
    let o = check(
        &cfg(&[(
            "REST",
            "[vars]\na = \"${b}\"\nb = { expr = \"${c} + 1\" }\nc = \"${a}\"\nd = 1",
        )]),
        &[],
        &host(),
    );
    assert_eq!(
        messages(&o, "vars::cycle"),
        ["dependency cycle: a -> b -> c -> a"]
    );
    // The id may use variables, and a variable may use the id, but not both.
    let o = check(
        "[app]\nid = \"x${v}\"\n[vars]\nv = \"${pinout.app_id}\"\n[[stage]]\nname = \"s\"\ngroups = []\n",
        &[],
        &host(),
    );
    assert!(o.diags.has_code("vars::cycle"), "{}", render(&o));
}

/// verifies: CFG-3, NS-4, NS-4a, NS-4b, NS-4c, NS-4d; spec: §4.6
#[test]
fn template_rendering_rules() {
    let config = cfg(&[(
        "REST",
        "[vars]\ns = \"text\"\ni = 42\nf = 1.5\nb = true\nlist = [\"h1\", \"h2\", \"h3\"]\nnested = [[1, 2], [3]]\nempty = []\ntbl = { key = \"v\", length = 9, inner = { deep = [7, 8] } }",
    )]);
    let (app, _) = ok(&config, &[], &host());
    let h = host();
    let mut scopes = Scopes::new(&app);
    let draws = Draws::new();
    let mut ev = Evaluator::new(&app, &mut scopes, &draws, &h, Mode::Real);
    let at = ev.scopes().global();
    let table: &[(&str, Result<&str, &str>)] = &[
        ("plain", Ok("plain")),
        ("", Ok("")),
        ("$$", Ok("$")),
        ("$$$$", Ok("$$")),
        ("cost: $5", Ok("cost: $5")),
        ("$HOME/$1 $", Ok("$HOME/$1 $")),
        ("$${s}", Ok("${s}")),
        ("${s}", Ok("text")),
        ("<${s}|${i}|${f}|${b}>", Ok("<text|42|1.5|true>")),
        ("${list}", Ok("h1 h2 h3")),
        ("${nested}", Ok("1 2 3")),
        ("${empty}", Ok("")),
        ("${list.length}", Ok("3")),
        ("${empty.length}", Ok("0")),
        ("${list[0]}-${list[2]}", Ok("h1-h3")),
        ("${nested[0][1]}", Ok("2")),
        ("${tbl.key}", Ok("v")),
        // `.length` as the last segment is the key count, even if a key
        // has that name.
        ("${tbl.length}", Ok("3")),
        ("${tbl.inner.deep}", Ok("7 8")),
        ("${tbl.inner.deep.length}", Ok("2")),
        ("${tbl.inner.deep[1]}", Ok("8")),
        ("${tbl.inner.length}", Ok("1")),
        ("${tbl}", Err("a table cannot be substituted into a string")),
        (
            "${tbl.inner}",
            Err("a table cannot be substituted into a string"),
        ),
        ("${tbl.nope}", Err("`tbl.nope`: no key `nope`")),
        (
            "${list[3]}",
            Err("`list[3]`: index 3 is out of range (length 3)"),
        ),
        ("${s.x}", Err("`s.x`: a string has no keys")),
        ("${s.length}", Err("`s.length`: a string has no keys")),
        ("${i[0]}", Err("`i[0]`: a integer has no elements")),
        ("${nope}", Err("undefined variable `nope`")),
    ];
    for (text, expected) in table {
        let t = Template::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        let got = ev.render(&t, at).map(|r| r.text).map_err(|e| e.to_string());
        let want = expected.map(str::to_owned).map_err(str::to_owned);
        assert_eq!(got, want, "{text}");
    }
    for (text, message) in [
        ("${", "expected a name"),
        ("${}", "expected a name"),
        ("${a", "`${` without a closing `}`"),
        ("${a.}", "expected a name"),
        ("${a[}", "expected an index"),
        ("${a[1}", "expected `]`"),
        ("${a b}", "expected `}`, `.`, `[` or `|` in reference"),
        ("${1a}", "expected a name"),
        ("${a|b", "`${` without a closing `}`"),
        ("${a[99999999999999999999999]}", "index too large"),
    ] {
        assert_eq!(
            Template::parse(text).unwrap_err().message,
            message,
            "{text}"
        );
    }
}

/// verifies: NS-2b, NS-2c, NS-2d; spec: §4.7
#[test]
fn expression_rules() {
    use pinout_core::vars::expr::Expr;
    let table: &[(&str, Result<i64, &str>)] = &[
        ("1 + 2 * 3", Ok(7)),
        ("(1 + 2) * 3", Ok(9)),
        ("10 - 4 - 3", Ok(3)),
        ("2 * 3 % 4", Ok(2)),
        ("100 / 7 / 2", Ok(7)),
        ("-7 / 2", Ok(-3)),
        ("7 / -2", Ok(-3)),
        ("-7 % 2", Ok(-1)),
        ("7 % -2", Ok(1)),
        ("--5", Ok(5)),
        ("-(2 + 3)", Ok(-5)),
        ("2 - -3", Ok(5)),
        ("min(3, 4)", Ok(3)),
        ("max(1, 32 / 8)", Ok(4)),
        ("max(min(1, 2), -3) * 2", Ok(2)),
        ("  42  ", Ok(42)),
        ("${n} % ${m}", Ok(1)),
        ("${text} + 1", Ok(8)),
        ("9223372036854775807", Ok(i64::MAX)),
        ("9223372036854775807 + 1", Err("arithmetic overflow")),
        ("-9223372036854775807 - 2", Err("arithmetic overflow")),
        (
            "(-9223372036854775807 - 1) / -1",
            Err("arithmetic overflow"),
        ),
        (
            "(-9223372036854775807 - 1) % -1",
            Err("arithmetic overflow"),
        ),
        ("-(-9223372036854775807 - 1)", Err("arithmetic overflow")),
        ("4611686018427387904 * 2", Err("arithmetic overflow")),
        ("1 / 0", Err("division by zero")),
        ("1 % (2 - 2)", Err("division by zero")),
        ("${word} + 1", Err("`word`: \"abc\" is not an integer")),
        ("${lst}", Err("`lst`: a list is not an integer")),
    ];
    for (text, expected) in table {
        let e = Expr::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        let config = cfg(&[
            ("A", "args = \"${v}\""),
            (
                "REST",
                &format!(
                    "[vars]\nn = 7\nm = 3\ntext = \" 7 \"\nword = \"abc\"\nlst = [1]\nv = {{ expr = \"{text}\" }}"
                ),
            ),
        ]);
        let o = check(&config, &[], &host());
        match expected {
            Ok(n) => {
                assert_eq!(o.diags.all(), &[], "{text}");
                assert_eq!(args_of(&o.resolved.unwrap(), 0, 0), n.to_string(), "{text}");
            }
            Err(m) => assert_eq!(messages(&o, "vars::eval"), [*m], "{text}"),
        }
        assert_eq!(Expr::parse(&e.to_string()).unwrap(), e, "{text}");
    }
    for bad in [
        "",
        "1 +",
        "(1",
        "1)",
        "min(1)",
        "max(1, 2, 3)",
        "foo(1, 2)",
        "1 2",
        "$x",
        "${a|d}",
        "9223372036854775808",
        "1 ++ 2",
        "a",
    ] {
        assert!(Expr::parse(bad).is_err(), "{bad:?} should not parse");
    }
}

/// verifies: CFG-3a, CFG-3b, SO-6, SO-6d, P-1b; spec: §3.1
#[test]
fn numbers_durations_and_sizes_accept_templates() {
    let config = cfg(&[
        ("N", "\"${n}\""),
        (
            "A",
            "settle = \"${wait}\"\nnice = \"${nice}\"\nmax_runtime = \"${secs}\"",
        ),
        (
            "REST",
            "[vars]\nn = 0\nwait = \"250ms\"\nnice = \"-5\"\nsecs = 90\ndepth = 16\nsize = \"2MiB\"\n[objects.q]\nmax_depth = \"${depth}\"\n[objects.m]\nkind = \"map\"\nmax_size = \"${size}\"\nwhen_full = \"fail\"",
        ),
    ]);
    let (_, r) = ok(&config, &[], &host());
    assert_eq!(r.groups[0].plan.instances, 0);
    assert!(r.groups[0].slots.is_empty());
    use pinout_core::objects::{MapOptions, ObjectOptions, QueueOptions};
    assert_eq!(
        r.objects[0].options,
        ObjectOptions::Queue(QueueOptions {
            max_depth: 16,
            ..QueueOptions::default()
        })
    );
    assert_eq!(
        r.objects[1].options,
        ObjectOptions::Map(MapOptions {
            max_size: 2 << 20,
            when_full: pinout_core::model::WhenFull::Fail
        })
    );
    let mut s = Session::new(&config, &[], host());
    let plan = s.with(|c| {
        let scope = new_slot(c, GroupId(0), 0, IndexMap::new()).unwrap();
        launch_plan(c, scope, LaunchOptions::default()).unwrap()
    });
    assert_eq!(plan.settle, std::time::Duration::from_millis(250));
    assert_eq!(plan.nice, Some(-5));
    assert_eq!(plan.max_runtime, Some(std::time::Duration::from_secs(90)));

    for (var, code) in [
        ("n=-1", "value::range"),
        ("n=many", "value::not_number"),
        ("wait=soon", "units::duration"),
        ("size=big", "units::size"),
        ("depth=-1", "value::range"),
        ("nice=20", "value::range"),
    ] {
        let o = check(&config, &[var], &host());
        assert!(o.diags.has_code(code), "{var}:\n{}", render(&o));
    }
}
