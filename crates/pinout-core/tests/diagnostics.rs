//! One negative config per diagnostic code (TESTING §4.5), and the form
//! diagnostics are printed in.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

mod common;

use common::{cfg, check, check_overlay, check_with, host, render};
use pinout_core::Options;
use pinout_core::diag::{CODES, Severity};
use pinout_core::host::FakeHost;
use pinout_core::objects::ObjectKind;
use pinout_core::validate::Outcome;

struct Fixture {
    code: &'static str,
    config: String,
    vars: &'static [&'static str],
    host: FakeHost,
    run_shell: bool,
    overlay: Option<&'static str>,
}

fn fx(code: &'static str, parts: &[(&str, &str)]) -> Fixture {
    Fixture {
        code,
        config: cfg(parts),
        vars: &[],
        host: host(),
        run_shell: false,
        overlay: None,
    }
}

const GROUP_B: &str = "[process.b]\ninstances = 0\nworking_dir = \"/srv\"\nexec = \"/bin/true\"\n";

#[allow(clippy::too_many_lines)]
fn fixtures() -> Vec<Fixture> {
    let mut v = vec![
        Fixture {
            config: "[app\n".to_owned(),
            ..fx("toml::syntax", &[])
        },
        Fixture {
            overlay: Some("[app]\nid = \"other\"\n"),
            ..fx("overlay::table", &[])
        },
        fx("config::unknown_key", &[("APP", "bogus = 1")]),
        fx("config::type", &[("A", "shell = \"yes\"")]),
        fx(
            "config::missing_key",
            &[("REST", "[process.b]\ninstances = 1\nexec = \"/bin/true\"")],
        ),
        fx("config::value", &[("A", "restart = \"sometimes\"")]),
        fx("config::format", &[("TOP", "format = 2")]),
        fx("template::syntax", &[("A", "args = \"${oops\"")]),
        fx(
            "template::default",
            &[("A", "args = \"${x|fallback}\""), ("REST", "[vars]\nx = 1")],
        ),
        fx(
            "expr::syntax",
            &[("REST", "[vars]\nx = { expr = \"1 +\" }")],
        ),
        fx("units::duration", &[("A", "settle = \"5 parsecs\"")]),
        fx("units::size", &[("APP", "shm_warn_free = \"12 furlongs\"")]),
        fx("names::invalid", &[("REST", "[vars]\n\"bad-name\" = 1")]),
        fx(
            "names::duplicate",
            &[(
                "REST",
                &format!("[[stage]]\nname = \"main\"\ngroups = [\"b\"]\n{GROUP_B}"),
            )],
        ),
        fx("names::clash", &[("REST", "[vars]\nq = 1\n[objects.q]")]),
        fx("names::reserved", &[("REST", "[vars]\npinout = 1")]),
        Fixture {
            config: "[app]\nid = \"demo\"\n".to_owned(),
            ..fx("stage::none", &[])
        },
        fx(
            "stage::unknown_group",
            &[("REST", "[[stage]]\nname = \"s2\"\ngroups = [\"nope\"]")],
        ),
        fx(
            "stage::group_twice",
            &[("REST", "[[stage]]\nname = \"s2\"\ngroups = [\"a\"]")],
        ),
        fx("stage::group_unstaged", &[("REST", GROUP_B)]),
        fx("stage::tool_in_stage", &[("A", "tool = true")]),
        Fixture {
            vars: &["nonsense"],
            ..fx("cli::bad_var", &[])
        },
        fx(
            "varfile::missing",
            &[("APP", "variable_files = [\"/nope.toml\"]")],
        ),
        fx(
            "varfile::syntax",
            &[("APP", "variable_files = [\"/bad.toml\"]")],
        ),
        fx(
            "varfile::path",
            &[
                ("APP", "variable_files = [\"/etc/${where}.toml\"]"),
                ("REST", "[vars]\nwhere = \"x\""),
            ],
        ),
        fx(
            "vars::kind",
            &[("REST", "[vars]\nx = { shell = \"a\", expr = \"1\" }")],
        ),
        fx("vars::undefined", &[("A", "args = \"${missing}\"")]),
        fx(
            "vars::cycle",
            &[("REST", "[vars]\nx = \"${y}\"\ny = \"${x}\"")],
        ),
        fx(
            "vars::per",
            &[(
                "REST",
                "[vars]\nc = { counter = { start = 1 } }\nx = { expr = \"${c} + 1\", per = \"global\" }",
            )],
        ),
        fx(
            "vars::level",
            &[
                ("APP", "title = \"${c}\""),
                ("REST", "[vars]\nc = { counter = { start = 1 } }"),
            ],
        ),
        fx(
            "vars::builtin",
            &[("A", "args = \"${pinout.instance_pid}\"")],
        ),
        fx(
            "vars::eval",
            &[
                ("A", "args = \"${t}\""),
                ("REST", "[vars]\nt = { literal = { a = 1 } }"),
            ],
        ),
        Fixture {
            run_shell: true,
            ..fx(
                "vars::shell",
                &[
                    ("A", "args = \"${x}\""),
                    ("REST", "[vars]\nx = { shell = \"false\" }"),
                ],
            )
        },
        fx(
            "vars::env",
            &[("A", "env = { X = \"${pinout.env.NOPE}\" }")],
        ),
        fx(
            "value::not_number",
            &[("A", "nice = \"${n}\""), ("REST", "[vars]\nn = \"abc\"")],
        ),
        fx("value::range", &[("A", "nice = 99")]),
        fx("app::id", &[("ID", "Bad Id")]),
        fx("app::notify", &[("APP", "notify = \"nope\"")]),
        Fixture {
            host: FakeHost::new(),
            ..fx("path::working_dir", &[])
        },
        fx("path::exec", &[]),
        Fixture {
            host: {
                let mut h = FakeHost::new();
                h.dirs.insert("/srv".into());
                h.executables.insert("/bin/true".into());
                h
            },
            ..fx(
                "path::lock_dir",
                &[("REST", "[app.lock]\ndir = \"/no/such/dir\"")],
            )
        },
        fx("command::words", &[("A", "args = \"'unterminated\"")]),
        fx(
            "objects::kind",
            &[("REST", "[objects.q]\nkind = \"stack\"")],
        ),
        fx("objects::option", &[("REST", "[objects.q]\nmax_size = 1")]),
        fx(
            "objects::name",
            &[("REST", "[objects.q]\nname = \"pinout_x\"")],
        ),
        fx(
            "objects::exists",
            &[("REST", "[objects.q]\nownership = \"exported\"")],
        ),
        fx(
            "objects::missing",
            &[(
                "REST",
                "[objects.q]\nownership = \"imported\"\nname = \"ext_q\"",
            )],
        ),
        fx(
            "objects::wrong_kind",
            &[(
                "REST",
                "[objects.q]\nownership = \"imported\"\nname = \"ext_q\"",
            )],
        ),
        fx("objects::unknown", &[("A", "reads = [\"nope\"]")]),
        fx(
            "objects::use_kind",
            &[(
                "REST",
                "[objects.m]\nkind = \"map\"\n[fanout.f]\nfrom = \"m\"\nto = []",
            )],
        ),
        fx("managed::required", &[("REST", "[process.a.liveness]")]),
        fx(
            "group::option",
            &[(
                "REST",
                "[[process.a.on_ready]]\nmap = \"x\"\nremove = \"k\"",
            )],
        ),
        fx(
            "control::command",
            &[("A", "control = { allow = [\"dance\"] }")],
        ),
        fx(
            "seed::entry",
            &[(
                "REST",
                "[objects.m]\nkind = \"map\"\nseed = { k = { base64 = \"AA==\" } }",
            )],
        ),
        fx("finish::group", &[("APP", "finish = { groups = [\"a\"] }")]),
        fx(
            "fanout::wiring",
            &[(
                "REST",
                "[objects.q]\n[fanout.f]\nfrom = \"q\"\nto = [\"q\"]",
            )],
        ),
        fx(
            "watch::action",
            &[("REST", "[watch.w]\npath = \"/x\"\naction = \"explode\"")],
        ),
        fx(
            "secret::args",
            &[("A", "args = \"--password ${pinout.env.PW}\"")],
        ),
        fx("shm::space", &[]),
        fx(
            "map::eviction",
            &[
                ("A", "reads = [\"m\"]"),
                ("REST", "[objects.m]\nkind = \"map\"\nmax_size = \"1MiB\""),
            ],
        ),
        fx(
            "group::on_stop_required",
            &[(
                "REST",
                "[objects.q]\n[[process.a.on_stop]]\nqueue = \"${q}\"\nfields = [\"bye\"]\nrequired = true",
            )],
        ),
        fx(
            "job::schedule",
            &[(
                "REST",
                "[job.nightly]\nschedule = \"02:00 daily\"\nworking_dir = \"/srv\"\ncommand = \"true\"",
            )],
        ),
        fx(
            "group::option",
            &[
                (
                    "A",
                    "reads = [\"m\"]\nwrites = [\"m\"]\nread_only = [\"m\"]",
                ),
                ("REST", "[objects.m]\nkind = \"map\""),
            ],
        ),
        fx(
            "fanout::writer",
            &[
                ("A", "writes = [\"o\"]"),
                (
                    "REST",
                    "[objects.q]\n[objects.o]\n[fanout.f]\nfrom = \"q\"\nto = [\"o\"]",
                ),
            ],
        ),
    ];
    for f in &mut v {
        match f.code {
            "varfile::syntax" => {
                f.host
                    .files
                    .insert("/bad.toml".to_owned(), "= =\n".to_owned());
            }
            "path::exec" => {
                f.host.everything_exists = false;
                f.host.dirs.insert("/srv".to_owned());
            }
            "objects::exists" => {
                f.host
                    .objects
                    .insert("q".to_owned(), Some(ObjectKind::Queue));
            }
            "objects::wrong_kind" => {
                f.host
                    .objects
                    .insert("ext_q".to_owned(), Some(ObjectKind::Map));
            }
            "secret::args" => {
                f.host.env.insert("PW".to_owned(), "sesame-open".to_owned());
            }
            "shm::space" => f.host.shm_free = Some(4096),
            _ => {}
        }
    }
    v
}

fn run(f: &Fixture) -> Outcome {
    if let Some(overlay) = f.overlay {
        return check_overlay(&f.config, overlay, f.vars, &f.host);
    }
    check_with(
        &f.config,
        f.vars,
        &f.host,
        Options {
            run_shell: f.run_shell,
            check_owned: false,
        },
    )
}

/// verifies: CFG-1, CLI-2d; spec: §14.3
#[test]
fn the_base_config_is_valid() {
    let o = check(&cfg(&[]), &[], &host());
    assert_eq!(o.diags.all(), &[], "{}", render(&o));
    assert!(o.app.is_some());
}

/// verifies: CFG-2, CFG-2a, CFG-5, CFG-5a, CFG-7c, CFG-10, NS-6, NS-6a, NS-7, NS-7c, SO-2, SO-2b, SO-6d, ST-1, P-2, P-11f, BB-8, CLI-2; spec: §14.3
#[test]
fn every_code_is_tested() {
    let fixtures = fixtures();
    for info in CODES {
        let matching: Vec<&Fixture> = fixtures.iter().filter(|f| f.code == info.code).collect();
        assert!(!matching.is_empty(), "no fixture triggers {}", info.code);
        for f in matching {
            let o = run(f);
            assert!(
                o.diags.has_code(info.code),
                "fixture for {} produced:\n{}\nfrom config:\n{}",
                info.code,
                render(&o),
                f.config
            );
            let d = o.diags.all().iter().find(|d| d.code == info.code).unwrap();
            assert_eq!(d.severity, info.severity);
            // An error leaves no application; a warning alone does.
            assert_eq!(o.app.is_none(), o.diags.has_errors());
        }
    }
    for f in &fixtures {
        assert!(
            CODES.iter().any(|c| c.code == f.code),
            "fixture for unknown code {}",
            f.code
        );
    }
}

/// verifies: CFG-2; spec: §3.1
#[test]
fn every_diagnostic_names_file_position_and_key_path() {
    for f in fixtures() {
        let o = run(&f);
        for d in o.diags.all() {
            let line = pinout_core::diag::render_plain(d, &o.sources);
            let file = o.sources.get(d.file).expect("file");
            assert!(line.starts_with(&file.name), "{line}");
            if let Some(span) = d.span {
                assert!(
                    span.start <= span.end && span.end <= file.text.len(),
                    "{line}"
                );
            }
            // Only whole-file problems may lack a key path.
            let whole_file = ["toml::syntax", "cli::bad_var", "varfile::syntax"];
            assert!(!d.path.is_empty() || whole_file.contains(&d.code), "{line}");
            assert!(d.span.is_some(), "no position: {line}");
        }
    }
}

/// verifies: CFG-2, P-11f, BB-8; spec: §14.3
#[test]
fn diagnostics_snapshot() {
    let mut out = String::new();
    for f in fixtures() {
        out.push_str(&format!("## {}\n{}", f.code, render(&run(&f))));
    }
    insta::assert_snapshot!(out);
}

/// verifies: CFG-2; spec: §3.1
#[test]
fn the_plain_form_is_file_line_column_path_message() {
    let config = cfg(&[("A", "nice = true")]);
    let o = check(&config, &[], &host());
    let line = config.lines().position(|l| l == "nice = true").unwrap() + 1;
    assert_eq!(
        render(&o),
        format!("app.toml:{line}:8: process.a.nice: expected integer, found boolean\n")
    );
}

/// verifies: CFG-2a; spec: §14.3
#[test]
fn independent_errors_are_all_reported() {
    let config = cfg(&[
        ("APP", "bogus = 1\ntitle = \"${nope}\""),
        ("A", "nice = 99\nargs = \"${missing}\"\nsettle = \"soon\""),
        (
            "REST",
            "[objects.q]\nmax_size = 1\n[vars]\nx = { expr = \"(1\" }\n[job.j]\ninterval = \"1s\"",
        ),
    ]);
    let o = check(&config, &["nonsense"], &host());
    let codes: Vec<&str> = o.diags.all().iter().map(|d| d.code).collect();
    for expected in [
        "config::unknown_key",
        "vars::undefined",
        "value::range",
        "units::duration",
        "objects::option",
        "expr::syntax",
        "config::missing_key",
        "cli::bad_var",
    ] {
        assert!(
            codes.contains(&expected),
            "missing {expected} in:\n{}",
            render(&o)
        );
    }
    assert!(o.diags.error_count() >= 9, "{}", render(&o));
}

/// verifies: CLI-2d, P-11f; spec: §14.3
#[test]
fn warnings_are_not_errors() {
    let mut h = host();
    h.env.insert("PW".to_owned(), "sesame-open".to_owned());
    let o = check(&cfg(&[("A", "args = \"${pinout.env.PW}\"")]), &[], &h);
    assert_eq!(o.diags.error_count(), 0);
    assert_eq!(o.diags.warning_count(), 1);
    assert!(o.app.is_some());
    assert!(
        o.diags
            .all()
            .iter()
            .all(|d| d.severity == Severity::Warning)
    );
    assert!(render(&o).contains("warning: process.a.args"));
    // The secret itself is never printed (P-11e).
    assert!(!render(&o).contains("sesame-open"));
    let silenced = cfg(&[("A", "args = \"${pinout.env.PW}\"\nallow_secret_args = true")]);
    assert_eq!(check(&silenced, &[], &h).diags.all(), &[]);
}
