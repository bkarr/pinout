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
/// `check`, `list` and `clean` are built; see their own tests.
#[test]
fn every_subcommand_of_the_synopsis_is_declared() {
    let dir = dir_with(GOOD);
    let cases: &[&[&str]] = &[
        &["run", "app.toml", "region=eu1", "--daemon", "--clean-stale"],
        &[
            "ctl",
            "demo",
            "restart",
            "sleeper",
            "--no-wait",
            "--timeout",
            "30s",
        ],
        &["status", "demo", "--json"],
        &["describe", "demo", "--json", "--history"],
        &["schema"],
        &["map", "demo", "board", "get", "key", "--json"],
        &[
            "tee", "--from", "a", "--to", "b", "--to", "c", "--copy", "d",
        ],
        &["mcp", "demo"],
    ];
    for args in cases {
        let out = pinout(dir.path(), args);
        // Parsed, but not built yet.
        assert_eq!(out.status.code(), Some(64), "{args:?}");
        assert_eq!(
            text(&out.stderr),
            format!("pinout {}: not implemented yet\n", args[0])
        );
    }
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
