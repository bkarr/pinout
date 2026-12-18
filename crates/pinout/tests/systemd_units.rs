//! The example systemd units of `examples/systemd/` (H-8a, spec §13.6):
//! they carry the directives pinout's notification protocol needs, and
//! the command lines in them are ones this binary accepts.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

/// A unit file: section, then key, then every value given for the key.
type Unit = BTreeMap<String, BTreeMap<String, Vec<String>>>;

fn unit(name: &str) -> Unit {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/systemd")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut unit = Unit::new();
    let mut section = String::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name.to_owned();
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("{}:{}: not `key=value`", path.display(), n + 1));
        assert!(!section.is_empty(), "{name}: `{key}` outside a section");
        unit.entry(section.clone())
            .or_default()
            .entry(key.trim().to_owned())
            .or_default()
            .push(value.trim().to_owned());
    }
    unit
}

fn one<'a>(unit: &'a Unit, section: &str, key: &str) -> &'a str {
    let values = unit
        .get(section)
        .and_then(|s| s.get(key))
        .unwrap_or_else(|| panic!("no {key}= in [{section}]"));
    assert_eq!(values.len(), 1, "{key}= is given {} times", values.len());
    &values[0]
}

fn seconds(text: &str) -> u64 {
    text.trim_end_matches('s').parse().unwrap()
}

/// The options of a subcommand, from its `--help`.
fn options_of(subcommand: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_pinout"))
        .args([subcommand, "--help"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

/// What both units must say for pinout to work under systemd as spec
/// §13.6 describes.
fn check_service(unit: &Unit) {
    // READY=1, STATUS=, STOPPING=1 and WATCHDOG=1 come from pinout itself,
    // the main process of the unit.
    assert_eq!(one(unit, "Service", "Type"), "notify");
    assert_eq!(one(unit, "Service", "NotifyAccess"), "main");
    // The watchdog is petted at half the interval from the supervisor loop.
    assert!(seconds(one(unit, "Service", "WatchdogSec")) >= 2);
    // SIGTERM goes to pinout alone, which stops the instances in order
    // (C-6); systemd kills only what is left after the timeout.
    assert_eq!(one(unit, "Service", "KillMode"), "mixed");
    assert_eq!(one(unit, "Service", "KillSignal"), "SIGTERM");
    assert!(seconds(one(unit, "Service", "TimeoutStopSec")) >= 30);
    // SIGHUP is `reload` (spec §8.7).
    assert_eq!(
        one(unit, "Service", "ExecReload"),
        "/bin/kill -HUP $MAINPID"
    );
    // Exit codes 1 (config error) and 3 (conflict) do not get better by
    // trying again (spec §15.1).
    assert_eq!(one(unit, "Service", "Restart"), "on-failure");
    let no_restart: Vec<&str> = one(unit, "Service", "RestartPreventExitStatus")
        .split(' ')
        .collect();
    assert_eq!(no_restart, ["1", "3"]);
    assert_eq!(one(unit, "Install", "WantedBy"), "multi-user.target");
    assert!(!one(unit, "Unit", "Description").is_empty());

    // The command lines are ones this pinout understands: `run` in the
    // foreground (systemd is the daemonizer), `check` before it.
    for (key, subcommand) in [("ExecStart", "run"), ("ExecStartPre", "check")] {
        let line = one(unit, "Service", key);
        let mut words = line.split(' ');
        let exe = words.next().unwrap();
        assert!(exe.starts_with('/') && exe.ends_with("/pinout"), "{line}");
        assert_eq!(words.next(), Some(subcommand), "{line}");
        let config = words.next().unwrap();
        assert!(
            config.starts_with("/etc/pinout/") && config.ends_with(".toml"),
            "{line}"
        );
        let help = options_of(subcommand);
        for option in words.filter(|w| w.starts_with("--")) {
            assert_ne!(option, "--daemon", "a notify unit stays in the foreground");
            assert!(
                help.contains(&format!("  {option} ")) || help.contains(&format!(" {option}\n")),
                "`pinout {subcommand}` has no {option}:\n{help}"
            );
        }
    }
    assert!(one(unit, "Service", "ExecStart").contains("--clean-stale"));
}

/// verifies: H-8, H-8a; spec: §13.6
#[test]
fn the_example_unit_has_the_documented_directives() {
    let unit = unit("app.service");
    check_service(&unit);
    assert!(!one(&unit, "Service", "ExecStart").contains('%'));
}

/// verifies: H-8a; spec: §13.6
///
/// The template unit runs one instance of the application per unit
/// instance, and hands the instance name to the config as a variable.
#[test]
fn the_template_unit_passes_the_instance_name_to_the_config() {
    let unit = unit("app@.service");
    check_service(&unit);
    for key in ["ExecStart", "ExecStartPre"] {
        let line = one(&unit, "Service", key);
        assert!(line.split(' ').any(|w| w == "region=%i"), "{key}: {line}");
    }
    assert!(one(&unit, "Unit", "Description").contains("%i"));
}
