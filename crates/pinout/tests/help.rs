//! Snapshots of every `--help` text (NF-9, TESTING §8.4). The help is
//! part of the interface: a change to it shows up here, for review.
//!
//! The subcommands are read from `pinout --help`, so a new one gets a
//! snapshot without being listed here; `tee` is hidden from that list
//! and is added by name.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed assumption should fail the test"
)]

use std::process::Command;

fn help(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_pinout"))
        .args(args)
        .arg("--help")
        .env_remove("COLUMNS")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {:?}", out.status);
    String::from_utf8(out.stdout).unwrap()
}

/// The subcommands `pinout --help` lists, `help` left out.
fn subcommands(top: &str) -> Vec<String> {
    top.lines()
        .skip_while(|l| *l != "Commands:")
        .skip(1)
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_whitespace().next())
        .filter(|name| *name != "help")
        .map(str::to_owned)
        .collect()
}

/// verifies: NF-9; spec: §14.1
#[test]
fn every_help_text_is_as_reviewed() {
    let top = help(&[]);
    insta::assert_snapshot!("pinout", top);
    let mut names = subcommands(&top);
    assert!(names.len() >= 10, "{names:?}\n{top}");
    names.push("tee".to_owned());
    for name in names {
        insta::assert_snapshot!(format!("pinout_{name}"), help(&[&name]));
    }
}
