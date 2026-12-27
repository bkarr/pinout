//! `pinout check` and the exit codes, through the real binary.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code: a failed assumption should fail the test"
)]

use std::path::Path;
use std::process::{Command, Output};

const GOOD: &str = r#"
format = 1

[app]
id = "demo_${region}"

[vars]
region = "dev"
greeting = { shell = "echo hello", type = "string" }
count = 2

[objects]
work_q = { max_depth = 16 }

[[stage]]
name = "main"
groups = ["sleeper"]

[process.sleeper]
instances   = "${count}"
working_dir = "/"
exec        = "/bin/sleep"
args        = "60 ${greeting} ${work_q}"
env         = { TOKEN = "${pinout.env.DEMO_TOKEN|none}" }
inherit_env = "none"
"#;

fn pinout(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pinout"))
        .args(args)
        .current_dir(dir)
        .env("DEMO_TOKEN", "tok-4f9a8c2e")
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn dir_with(config: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.toml"), config).unwrap();
    dir
}

/// verifies: CLI-1a, CLI-2, CLI-2a, CLI-2d, CLI-3; spec: §14.3
#[test]
fn check_accepts_a_valid_config_and_runs_nothing() {
    let dir = dir_with(GOOD);
    let out = pinout(dir.path(), &["check", "app.toml"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stderr),
        "app.toml: ok: 0 error(s), 0 warning(s)\n"
    );
    assert!(out.stdout.is_empty());
}

/// verifies: CFG-2, CFG-2a, CLI-2, CLI-3; spec: §15.1
#[test]
fn check_reports_every_error_and_exits_1() {
    let broken = GOOD
        .replace(
            "exec        = \"/bin/sleep\"",
            "exec        = \"/bin/no-such-program\"",
        )
        .replace("max_depth = 16", "max_depth = -1, bogus = true")
        .replace("60 ${greeting}", "60 ${greetign}");
    let dir = dir_with(&broken);
    let out = pinout(dir.path(), &["check", "app.toml"]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    for expected in [
        "app.toml:13:24: objects.work_q.max_depth: -1 is out of range (0 to 4294967295)",
        "app.toml:13:28: objects.work_q.bogus: unknown key `bogus`",
        "app.toml:22:15: process.sleeper.exec: `/bin/no-such-program` does not exist",
        "app.toml:23:15: process.sleeper.args: undefined variable `greetign`",
        "app.toml: failed: 4 error(s), 0 warning(s)",
    ] {
        assert!(err.contains(expected), "missing {expected:?} in:\n{err}");
    }
}

/// verifies: C-7f, CLI-2; spec: §9, §14.3
#[test]
fn check_validates_the_config_with_an_overlay() {
    let dir = dir_with(GOOD);
    std::fs::write(
        dir.path().join("debug.toml"),
        "[process.sleeper]\nargs = \"61\"\n[vars]\ncount = 1\n",
    )
    .unwrap();
    let out = pinout(
        dir.path(),
        &["check", "app.toml", "--overlay", "debug.toml", "--show"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let shown = text(&out.stdout);
    assert!(shown.contains("61"), "{shown}");
    assert!(!shown.contains("hello"), "{shown}");

    // What an overlay may not contain, at its place in the overlay; an
    // error of a value it gives, too.
    std::fs::write(
        dir.path().join("debug.toml"),
        "[process.sleeper]\ninstances = -1\n\n[app]\nid = \"x\"\n",
    )
    .unwrap();
    let out = pinout(
        dir.path(),
        &["check", "app.toml", "--overlay", "debug.toml"],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    for expected in [
        "debug.toml:4:2: app: an overlay cannot change `[app]`",
        "debug.toml:2:13: process.sleeper.instances: -1 is out of range",
        "app.toml: failed: 3 error(s), 0 warning(s)",
    ] {
        assert!(err.contains(expected), "missing {expected:?} in:\n{err}");
    }

    let out = pinout(dir.path(), &["check", "app.toml", "--overlay", "nope.toml"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).starts_with("nope.toml: cannot read overlay:"));
}

/// verifies: CLI-2d, P-11f, BB-8; spec: §14.3
#[test]
fn warnings_fail_only_with_strict() {
    let warned = GOOD.replace("60 ${greeting}", "60 ${pinout.env.DEMO_TOKEN}");
    let dir = dir_with(&warned);
    let out = pinout(dir.path(), &["check", "app.toml"]);
    assert_eq!(out.status.code(), Some(0));
    let err = text(&out.stderr);
    assert!(
        err.contains("warning: process.sleeper.args: a secret is substituted"),
        "{err}"
    );
    assert!(err.contains("ok: 0 error(s), 1 warning(s)"), "{err}");
    let out = pinout(dir.path(), &["check", "app.toml", "--strict"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("failed: 0 error(s), 1 warning(s)"));
    // The secret's value is never printed (P-11e).
    assert!(!text(&out.stderr).contains("tok-4f9a8c2e"));
}

/// verifies: SO-6b, CLI-2; spec: §3.4, §14.3
///
/// A map size libshr would refuse at creation is found by `check`, with
/// its place in the file, and `run` starts nothing.
#[test]
fn check_reports_a_map_size_that_is_not_whole_pages() {
    let bad = GOOD.replace(
        "[objects]\n",
        "[objects]\nboard = { kind = \"map\", max_size = 5000 }\n",
    );
    assert_ne!(bad, GOOD);
    let dir = dir_with(&bad);
    for command in ["check", "run"] {
        let out = pinout(dir.path(), &[command, "app.toml"]);
        assert_eq!(out.status.code(), Some(1), "{command}");
        let err = text(&out.stderr);
        assert!(
            err.contains("app.toml:")
                && err.contains("objects.board")
                && err.contains("must be 0 (no limit) or a multiple of 4096 bytes"),
            "{command}: {err}"
        );
    }
    let good = bad.replace("max_size = 5000", "max_size = 8192");
    let dir = dir_with(&good);
    let out = pinout(dir.path(), &["check", "app.toml"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
}

/// verifies: CLI-2c, CLI-2a, P-11e, CFG-6, CFG-7a, CFG-7b, NS-5; spec: §14.3
#[test]
fn show_prints_the_resolved_application_with_secrets_redacted() {
    let dir = dir_with(GOOD);
    std::fs::write(
        dir.path().join("vars.toml"),
        "region = \"eu1\"\ncount = 5\n",
    )
    .unwrap();
    let out = pinout(
        dir.path(),
        &[
            "check",
            "app.toml",
            "vars.toml",
            "count=1",
            "--show",
            "--run-shell",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let shown = text(&out.stdout);
    assert!(shown.starts_with("application demo_eu1\n"), "{shown}");
    assert!(shown.contains("  group sleeper (1 instances)"), "{shown}");
    assert!(shown.contains("      cwd:     /\n"), "{shown}");
    assert!(shown.contains("        TOKEN=***\n"), "{shown}");
    assert!(shown.contains("        PINOUT_APP=demo_eu1\n"), "{shown}");
    assert!(!shown.contains("tok-4f9a8c2e"), "{shown}");
    // The object's physical name carries the pid of the checking process.
    let line = shown.lines().find(|l| l.contains("command:")).unwrap();
    assert!(line.contains("/bin/sleep 60 hello work_q_"), "{line}");
    assert!(
        shown.contains("work_q           queue    owned    work_q_"),
        "{shown}"
    );

    // Without --run-shell the shell-dependent value is unknown, not run.
    let out = pinout(dir.path(), &["check", "app.toml", "--show"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        text(&out.stdout).contains("/bin/sleep 60 <unknown> work_q_"),
        "{}",
        text(&out.stdout)
    );
    assert!(text(&out.stdout).contains("  group sleeper (2 instances)"));
}

/// verifies: NS-2a, CLI-2a; spec: §4.4
#[test]
fn run_shell_reports_a_failing_shell_variable() {
    let dir = dir_with(&GOOD.replace("echo hello", "exit 3"));
    assert_eq!(
        pinout(dir.path(), &["check", "app.toml"]).status.code(),
        Some(0)
    );
    let out = pinout(dir.path(), &["check", "app.toml", "--run-shell"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("vars.greeting: shell command `exit 3` failed: exit status 3"),
        "{}",
        text(&out.stderr)
    );
    let dir = dir_with(&GOOD.replace(
        "shell = \"echo hello\"",
        "shell = \"sleep 5\", timeout = \"100ms\"",
    ));
    let out = pinout(dir.path(), &["check", "app.toml", "--run-shell"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("timed out after 100ms"),
        "{}",
        text(&out.stderr)
    );
}

/// verifies: CFG-7c, CLI-3; spec: §4.2
#[test]
fn a_bad_variable_argument_or_config_file_is_a_config_error() {
    let dir = dir_with(GOOD);
    let out = pinout(dir.path(), &["check", "app.toml", "missing.toml"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr)
            .contains("`missing.toml` is neither name=value nor an existing variable file")
    );
    let out = pinout(dir.path(), &["check", "nope.toml"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).starts_with("nope.toml: cannot read config:"));
}

/// verifies: CLI-3; spec: §15.1
#[test]
fn usage_errors_exit_64() {
    let dir = dir_with(GOOD);
    for args in [
        &["check"][..],
        &["frobnicate"],
        &["check", "app.toml", "--no-such-flag"],
        &[],
    ] {
        let out = pinout(dir.path(), args);
        assert_eq!(
            out.status.code(),
            Some(64),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
    for args in [&["--help"][..], &["check", "--help"], &["--version"]] {
        assert_eq!(pinout(dir.path(), args).status.code(), Some(0), "{args:?}");
    }
}

/// verifies: CLI-1, CLI-1b, CLI-1e, CLI-1f; spec: §14.1
///
/// Every subcommand of the synopsis parses its arguments and fails for
/// its own reasons.
#[test]
fn every_subcommand_of_the_synopsis_is_declared() {
    let dir = dir_with(GOOD);
    #[cfg(feature = "p2")]
    {
        // No such application: exit 4, from each of them.
        let cases: &[&[&str]] = &[
            &["status", "no_such_app_anywhere", "--json"],
            &["describe", "no_such_app_anywhere", "--json", "--history"],
            &[
                "map",
                "no_such_app_anywhere",
                "board",
                "get",
                "key",
                "--json",
            ],
            &[
                "map",
                "no_such_app_anywhere",
                "board",
                "put",
                "key",
                "--no-guard",
                "--stdin",
            ],
            &["mcp", "no_such_app_anywhere"],
        ];
        for args in cases {
            let out = pinout(dir.path(), args);
            assert_eq!(
                out.status.code(),
                Some(4),
                "{args:?}: {}",
                text(&out.stderr)
            );
            assert!(
                text(&out.stderr).starts_with(&format!("pinout {}: ", args[0])),
                "{args:?}: {}",
                text(&out.stderr)
            );
        }
        let out = pinout(dir.path(), &["map", "demo", "board", "frobnicate"]);
        assert_eq!(out.status.code(), Some(64), "{}", text(&out.stderr));
        // The tee: its queues do not exist.
        let out = pinout(
            dir.path(),
            &[
                "tee",
                "--from",
                "pinout_no_such_a",
                "--to",
                "pinout_no_such_b",
                "--copy",
                "pinout_no_such_c",
                "--drain",
                "5s",
            ],
        );
        assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
        let out = pinout(dir.path(), &["tee", "--from", "pinout_no_such_a"]);
        assert_eq!(out.status.code(), Some(64), "{}", text(&out.stderr));
    }
    #[cfg(not(feature = "p2"))]
    {
        // A build without the P2 features says so (DESIGN §2).
        let cases: &[&[&str]] = &[
            &["status", "demo"],
            &["describe", "demo"],
            &["schema"],
            &["map", "demo", "board", "get", "key"],
        ];
        for args in cases {
            let out = pinout(dir.path(), args);
            assert_eq!(out.status.code(), Some(64), "{args:?}");
            assert!(
                text(&out.stderr).contains("without the P2 features"),
                "{args:?}"
            );
        }
    }
    // Built: their arguments parse, and they fail for their own reasons.
    let run = pinout(
        dir.path(),
        &[
            "run",
            "missing.toml",
            "region=eu1",
            "--daemon",
            "--clean-stale",
        ],
    );
    assert_eq!(run.status.code(), Some(1), "{}", text(&run.stderr));
    assert!(text(&run.stderr).contains("cannot read config"));
    let ctl = pinout(
        dir.path(),
        &[
            "ctl",
            "no_such_app_anywhere",
            "restart",
            "sleeper",
            "--no-wait",
            "--timeout",
            "30s",
        ],
    );
    assert_eq!(ctl.status.code(), Some(4), "{}", text(&ctl.stderr));
    let ctl = pinout(dir.path(), &["ctl", "demo", "frobnicate"]);
    assert_eq!(ctl.status.code(), Some(64), "{}", text(&ctl.stderr));
    let help = text(&pinout(dir.path(), &["--help"]).stdout);
    for name in [
        "run", "check", "ctl", "list", "clean", "status", "describe", "schema", "map", "mcp",
    ] {
        assert!(
            help.contains(&format!("\n  {name} ")),
            "{name} missing from help:\n{help}"
        );
    }
}

/// verifies: CFG-8, CLI-1f, O-5, X-4; spec: §14.1, §12.5
///
/// `pinout schema` prints a JSON Schema of the config format, and
/// `pinout schema status|describe|list` those of the documents.
#[cfg(feature = "p2")]
#[test]
fn schema_prints_a_json_schema() {
    let dir = dir_with(GOOD);
    let out = pinout(dir.path(), &["schema"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let schema: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        schema["$schema"]
            .as_str()
            .is_some_and(|s| s.contains("json-schema.org"))
    );
    assert_eq!(schema["type"], "object");
    for table in [
        "app", "objects", "stage", "process", "job", "watch", "fanout", "vars",
    ] {
        assert!(
            schema["properties"].get(table).is_some(),
            "`{table}` missing from the schema"
        );
    }
    assert_eq!(schema, json_of(&pinout(dir.path(), &["schema", "config"])));
    let list = json_of(&pinout(dir.path(), &["schema", "list"]));
    assert_eq!(list["title"], "pinout list document");
    assert_eq!(list["required"], serde_json::json!(["v", "instances"]));
    // The schemas of the documents (spec §12.5): open to later members.
    for (kind, title, extra) in [
        ("status", "pinout status document", None),
        ("describe", "pinout describe document", Some("graph")),
    ] {
        let out = pinout(dir.path(), &["schema", kind]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        let schema = json_of(&out);
        assert_eq!(schema["title"], title);
        assert!(schema.get("additionalProperties").is_none(), "{kind}");
        for member in ["v", "app", "stages", "tools", "objects"]
            .into_iter()
            .chain(extra)
        {
            assert!(
                schema["required"]
                    .as_array()
                    .unwrap()
                    .contains(&member.into()),
                "{kind}: `{member}` not required"
            );
        }
    }
    let out = pinout(dir.path(), &["schema", "board"]);
    assert_eq!(out.status.code(), Some(64), "{}", text(&out.stderr));
}

#[cfg(feature = "p2")]
fn json_of(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).unwrap()
}

/// verifies: CLI-2b; spec: §14.3
///
/// `check --preflight` runs every startup instance's pre-check and
/// reports each result; the exit code stays validation's.
#[test]
fn check_preflight_runs_the_pre_checks_and_reports() {
    let dir = dir_with(
        r#"
[app]
id = "demo"

[[stage]]
name = "main"
groups = ["good", "bad", "plain"]

[process.good]
instances = 2
working_dir = "."
exec = "/bin/sleep"
args = "1"
pre_check = { command = "test -d . && touch checked.${pinout.instance}" }

[process.bad]
instances = 1
working_dir = "."
exec = "/bin/sleep"
args = "1"
pre_check = { command = "exit 3", timeout = "5s" }

[process.plain]
instances = 1
working_dir = "."
exec = "/bin/sleep"
args = "1"
"#,
    );
    let out = pinout(dir.path(), &["check", "app.toml", "--preflight"]);
    let said = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(
        said.contains("preflight: good#0: pre-check passed"),
        "{said}"
    );
    assert!(
        said.contains("preflight: good#1: pre-check passed"),
        "{said}"
    );
    assert!(
        said.contains("preflight: bad#0: pre-check FAILED"),
        "{said}"
    );
    assert!(!said.contains("plain#0"), "{said}");
    assert!(
        said.contains("preflight: 2 passed, 1 failed, 0 not run"),
        "{said}"
    );
    assert!(dir.path().join("checked.0").exists() && dir.path().join("checked.1").exists());
    // Without the flag nothing is run.
    std::fs::remove_file(dir.path().join("checked.0")).unwrap();
    let out = pinout(dir.path(), &["check", "app.toml"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(!dir.path().join("checked.0").exists());
    assert!(!text(&out.stderr).contains("preflight"));
}

/// verifies: X-3; spec: §3.1
///
/// A config in a newer format than this build reads is refused.
#[test]
fn a_newer_config_format_is_refused() {
    let dir = dir_with(&GOOD.replace("format = 1", "format = 2"));
    let out = pinout(dir.path(), &["check", "app.toml"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("format 2 is not supported (this version reads format 1)"),
        "{}",
        text(&out.stderr)
    );
}

/// verifies: NF-1; spec: §1.1
///
/// The platforms pinout is built for: Linux on x86_64 and aarch64, with
/// a kernel that has pidfds (5.3 or later).
#[test]
fn the_platform_is_a_supported_one() {
    const { assert!(cfg!(target_os = "linux")) };
    const { assert!(cfg!(any(target_arch = "x86_64", target_arch = "aarch64"))) };
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let mut parts = release
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse::<u32>().ok());
    let version = (parts.next().unwrap(), parts.next().unwrap());
    assert!(version >= (5, 3), "kernel {release}");
}

/// verifies: NF-2a; spec: §1.4, §14.1
///
/// `--version` names pinout's version and the libshr version the binary
/// was built against: the one the repository pins.
#[test]
fn version_prints_pinout_and_the_libshr_it_was_built_against() {
    let dir = tempfile::tempdir().unwrap();
    let out = pinout(dir.path(), &["--version"]);
    assert_eq!(out.status.code(), Some(0));
    let pin =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../libshr.rev"))
            .unwrap();
    let pinned = pin.lines().next().unwrap().trim_start_matches('v');
    assert_eq!(
        text(&out.stdout),
        format!("pinout {} (libshr {pinned})\n", env!("CARGO_PKG_VERSION"))
    );
    // A subcommand says the same.
    let sub = pinout(dir.path(), &["check", "--version"]);
    assert!(
        text(&sub.stdout).ends_with(&format!("(libshr {pinned})\n")),
        "{}",
        text(&sub.stdout)
    );
}

/// verifies: NF-2a; spec: §1.4
///
/// libshr is linked statically, at the version the repository pins: the
/// binary has no dynamic dependency on it.
#[test]
fn libshr_is_linked_statically_at_a_pinned_version() {
    let binary = std::fs::read(env!("CARGO_BIN_EXE_pinout")).unwrap();
    let needle = b"libshr.so";
    assert!(
        !binary.windows(needle.len()).any(|w| w == needle),
        "the binary names libshr.so: it is linked dynamically"
    );
    // Its functions are in the binary itself.
    let symbol = b"shr_q_create";
    assert!(binary.windows(symbol.len()).any(|w| w == symbol));
    let pin =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../libshr.rev"))
            .unwrap();
    let mut lines = pin.lines();
    assert!(lines.next().is_some_and(|v| v.starts_with('v')), "{pin}");
    assert!(
        lines
            .next()
            .is_some_and(|rev| rev.len() >= 7 && rev.chars().all(|c| c.is_ascii_hexdigit())),
        "{pin}"
    );
}

/// verifies: NF-1a; spec: §1.1
///
/// The sources compile for the static target, `x86_64-unknown-linux-musl`
/// (no glibc-only item is used). This is the part of the static build
/// that needs no musl C toolchain; linking a binary also needs libshr
/// built for musl, which the release build provides. Skipped where the
/// Rust target is not installed.
#[test]
#[ignore = "compiles the workspace for another target"]
fn the_sources_compile_for_the_static_musl_target() {
    const TARGET: &str = "x86_64-unknown-linux-musl";
    if !cfg!(target_arch = "x86_64") {
        return;
    }
    let installed = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    if !installed.lines().any(|l| l.trim() == TARGET) {
        eprintln!("skipped: the Rust target {TARGET} is not installed");
        return;
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = Command::new(cargo)
        .args(["check", "--quiet", "-p", "pinout", "--target", TARGET])
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
