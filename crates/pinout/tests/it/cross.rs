//! The current pinout against the previous release (TESTING §14, X-2):
//! an application run by one of them and handled with the command line
//! of the other, in both directions, and the current testproc as a
//! managed process of the previous release.
//!
//! `cargo xtask cross` fetches the release named in
//! `tests/compat/previous-release` and runs these tests with
//! `PINOUT_PREVIOUS` set to the unpacked archive; they are `#[ignore]`d
//! otherwise.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use serde_json::Value;

use crate::harness::{Run, is_inst, msg, pinout_bin, wait_until};
use crate::m6::{CopyReader, MANAGED, SeqResult, TAP_APP, dropped_copies, flow, tap_reply};
use crate::more::{json_of, text};

/// What a version breaks on purpose: the previous release it breaks with,
/// and the name of a test here or a line of [`breaks`] that is expected to
/// fail with it. Each needs an entry in CHANGELOG.md. An entry no longer
/// applies once `tests/compat/previous-release` names a later release, and
/// can go then. From 1.0, none may be added within a major version (X-2).
const DELIBERATE: &[(&str, &str)] = &[(
    "0.4.3",
    "config/definitions/action_map_remove/properties/required: gone",
)];

struct Previous {
    dir: PathBuf,
    bin: PathBuf,
    version: String,
}

fn previous() -> &'static Previous {
    static CELL: OnceLock<Previous> = OnceLock::new();
    CELL.get_or_init(|| {
        let dir = PathBuf::from(
            std::env::var_os("PINOUT_PREVIOUS")
                .expect("PINOUT_PREVIOUS is not set: run `cargo xtask cross`"),
        );
        let bin = dir.join("pinout");
        let out = Command::new(&bin).arg("--version").output().unwrap();
        let said = text(&out.stdout);
        eprintln!("the previous release: {}", said.trim());
        let version = said.split_whitespace().nth(1).unwrap().to_owned();
        Previous { dir, bin, version }
    })
}

fn deliberate(what: &str) -> bool {
    let version = &previous().version;
    let found = DELIBERATE.iter().any(|(v, w)| v == version && *w == what);
    if found {
        eprintln!("{what}: broken with {version} on purpose");
    }
    found
}

/// True if the test `what` has nothing to run against, or is expected to
/// fail; says which.
fn skipped(what: &str) -> bool {
    if std::env::var_os("PINOUT_PREVIOUS").is_none() {
        eprintln!("{what}: skipped: PINOUT_PREVIOUS is not set; run `cargo xtask cross`");
        return true;
    }
    deliberate(what)
}

fn cli(bin: &Path, args: &[&str]) -> Output {
    Command::new(bin)
        .args(args)
        .env_remove("PINOUT_INSTANCE")
        .env_remove("PINOUT_GROUP")
        .output()
        .unwrap()
}

#[track_caller]
fn ok(bin: &Path, args: &[&str]) -> String {
    let out = cli(bin, args);
    assert!(
        out.status.success(),
        "{} {args:?}: {}{}",
        bin.display(),
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stdout)
}

/// The app of the scenarios: a managed instance, plain ones and a map.
fn app() -> String {
    let managed = MANAGED
        .replace("q = {}", "q = {}\nboard = { kind = \"map\" }")
        .replace("groups = [\"m\"]", "groups = [\"m\", \"w\"]")
        .replace("{margs}", "--status alive")
        .replace("{extra}", "");
    format!(
        r#"{managed}
[process.w]
instances = 2
working_dir = "{{dir}}"
exec = "{{testproc}}"
args = "--hang"
settle = "20ms"
"#
    )
}

/// The state `list` shows for the run.
fn listed(bin: &Path, run: &Run) -> Option<String> {
    ok(bin, &["list"]).lines().find_map(|l| {
        let mut words = l.split_whitespace();
        (words.next() == Some(run.id.as_str()) && words.next() == Some(&run.pid.to_string()))
            .then(|| words.next().unwrap_or_default().to_owned())
    })
}

/// How many instances of `group` the status document says are ready.
fn ready(doc: &Value, group: &str) -> usize {
    crate::more::slots(doc)
        .iter()
        .filter(|(g, s)| g == group && s["state"] == "ready")
        .count()
}

/// Everything an operator does to an application that `runner` runs, done
/// with `client`.
fn operate(name: &str, runner: &Path, client: &Path) {
    let mut run = Run::start_bins(runner, client, name, &app());
    run.wait_running();
    let target = run.target();
    assert_eq!(listed(client, &run).as_deref(), Some("alive"));

    let status = || json_of(&run.ctl_ok(&["status"]));
    let doc = status();
    assert_eq!((ready(&doc, "m"), ready(&doc, "w")), (1, 2), "{doc:#}");
    let describe = json_of(&run.ctl_ok(&["describe"]));
    if runner == pinout_bin() {
        // Who reads the documents with the previous schemas still can.
        for (kind, doc) in [("status", &doc), ("describe", &describe)] {
            let schema: Value = serde_json::from_str(&previous_schema(kind)).unwrap();
            let errors: Vec<String> = jsonschema::validator_for(&schema)
                .unwrap()
                .iter_errors(doc)
                .map(|e| format!("{}: {e}", e.instance_path()))
                .collect();
            assert!(errors.is_empty(), "{kind}: {errors:#?}\n{doc:#}");
        }
    }
    // The client renders the runner's documents as text, too.
    for command in ["status", "describe"] {
        let shown = ok(client, &[command, &target]);
        assert!(shown.contains(&run.id), "{command}: {shown}");
    }

    // Groups.
    run.ctl_ok(&["scale", "w", "3"]);
    wait_until("three of w", || ready(&status(), "w") == 3);
    let mark = run.mark();
    run.ctl_ok(&["restart", "w", "#1"]);
    run.wait_inst(mark, "w", 1, "ready");
    run.ctl_ok(&["stop", "w"]);
    wait_until("none of w", || ready(&status(), "w") == 0);
    run.ctl_ok(&["start", "w"]);
    wait_until("w again", || ready(&status(), "w") > 0);

    // A setting of a managed instance.
    run.ctl_ok(&["set", "m", "greeting=hi"]);
    wait_until("the new setting", || {
        std::fs::read_to_string(run.path("settings"))
            .unwrap_or_default()
            .lines()
            .any(|l| l == "greeting=hi")
    });

    // The map.
    ok(client, &["map", &target, "board", "put", "k", "v1"]);
    ok(client, &["map", &target, "board", "put", "l", "v2"]);
    let got = ok(client, &["map", &target, "board", "get", "k"]);
    assert_eq!(got.trim(), "v1");
    let dump = ok(client, &["map", &target, "board", "dump"]);
    assert!(dump.contains("v1") && dump.contains("v2"), "{dump}");

    // A reload that changes one group.
    let config = run.path("app.toml");
    let changed = std::fs::read_to_string(&config)
        .unwrap()
        .replace("args = \"--hang\"", "args = \"--flood-lines 1 --hang\"");
    std::fs::write(&config, changed).unwrap();
    run.ctl_ok(&["reload"]);
    let describe = run.ctl_ok(&["describe"]);
    assert!(describe.contains("--flood-lines"), "{describe}");

    // An error of the application reaches the client.
    let refused = run.ctl(&["restart", "nobody"]);
    assert!(!refused.status.success(), "{refused:?}");

    // `clean` leaves a running application alone.
    let clean = cli(client, &["clean", &target]);
    assert_eq!(clean.status.code(), Some(2), "{clean:?}");
    assert!(text(&clean.stderr).contains("is running"), "{clean:?}");
    assert!(ready(&status(), "m") == 1);

    run.ctl_ok(&["shutdown"]);
    assert_eq!(run.wait_exit(), Some(0));
}

/// `runner` is killed; `client` cleans up what it left.
fn clean_after(name: &str, runner: &Path, client: &Path) {
    let mut run = Run::start_bins(runner, client, name, &app());
    run.wait_running();
    run.expect_leftovers = true;
    run.signal("KILL");
    run.wait_exit();
    let (names, _) = run.leftovers();
    assert!(names.len() >= 4, "{names:?}");
    assert_eq!(listed(client, &run).as_deref(), Some("dead"));
    ok(client, &["clean", &run.target()]);
    let (names, pids) = run.leftovers();
    assert!(names.is_empty() && pids.is_empty(), "{names:?} {pids:?}");
}

fn previous_schema(kind: &str) -> String {
    let path = previous().dir.join(format!("schemas/{kind}.schema.json"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// verifies: X-2; spec: §8.2, §12.5, §14.2
#[test]
#[ignore = "needs the previous release: cargo xtask cross"]
fn the_current_cli_operates_an_application_of_the_previous_release() {
    if !skipped("the_current_cli_operates_an_application_of_the_previous_release") {
        operate("xnewcli", &previous().bin, pinout_bin());
    }
}

/// verifies: X-2; spec: §8.2, §12.5, §14.2
#[test]
#[ignore = "needs the previous release: cargo xtask cross"]
fn the_previous_cli_operates_an_application_of_the_current_pinout() {
    if !skipped("the_previous_cli_operates_an_application_of_the_current_pinout") {
        operate("xoldcli", pinout_bin(), &previous().bin);
    }
}

/// verifies: X-2, CLI-1d; spec: §5.5, §15.3
#[test]
#[ignore = "needs the previous release: cargo xtask cross"]
fn the_current_pinout_cleans_up_after_the_previous_release() {
    if !skipped("the_current_pinout_cleans_up_after_the_previous_release") {
        clean_after("xnewclean", &previous().bin, pinout_bin());
    }
}

/// verifies: X-2, CLI-1d; spec: §5.5, §15.3
#[test]
#[ignore = "needs the previous release: cargo xtask cross"]
fn the_previous_release_cleans_up_after_the_current_pinout() {
    if !skipped("the_previous_release_cleans_up_after_the_current_pinout") {
        clean_after("xoldclean", pinout_bin(), &previous().bin);
    }
}

/// verifies: X-2, MP-1, MP-9; spec: §10.1, §10.7
///
/// The current testproc is a managed writer of the previous release,
/// which taps and untaps its queue, and restarts it, under load.
#[test]
#[ignore = "needs the previous release: cargo xtask cross"]
fn current_managed_processes_work_under_the_previous_release() {
    if skipped("current_managed_processes_work_under_the_previous_release") {
        return;
    }
    let bin = &previous().bin;
    let body = TAP_APP.replace("{wargs}", "");
    let mut run = Run::start_bins(bin, bin, "xtap", &body);
    run.wait_running();
    flow(&run, "orig.result", 300);
    let (_, copy) = tap_reply(&run.ctl_ok(&["tap", "q"]));
    let reader = CopyReader::start(&copy, &run.path("copy.result"));
    flow(&run, "orig.result", 500);
    wait_until("copies", || reader.items() > 300);
    let mark = run.mark();
    run.ctl_ok(&["restart", "w", "#1"]);
    run.wait_inst(mark, "w", 1, "ready");
    let mark = run.mark();
    run.ctl_ok(&["untap", "q"]);
    let dropped = dropped_copies(&run, mark);
    flow(&run, "orig.result", 300);
    reader.finish().assert_copy(dropped, true);
    run.shutdown(0);
    let orig = SeqResult::read(&run.path("orig.result"));
    assert!(orig.is_final, "{orig:?}");
    orig.assert_ordered("the tapped queue");
}

/// verifies: X-2, MP-1; spec: §10.1, §10.2
///
/// A process written for a later version of the managed protocol's
/// extensions: the previous release ignores what it does not know.
#[test]
#[ignore = "needs the previous release: cargo xtask cross"]
fn the_previous_release_ignores_what_a_newer_process_says() {
    if skipped("the_previous_release_ignores_what_a_newer_process_says") {
        return;
    }
    let body = MANAGED
        .replace(
            "{margs}",
            "--cap telepathy --send-raw frobnicate-1 --status alive",
        )
        .replace("{extra}", "");
    let bin = &previous().bin;
    let mut run = Run::start_bins(bin, bin, "xmanaged", &body);
    run.wait_running();
    run.wait_for("the unknown message", |r| {
        is_inst(r, "m", 0) && msg(r).contains("unknown managed message `frobnicate-1` ignored")
    });
    wait_until("the status after it", || {
        let doc = json_of(&run.ctl_ok(&["status"]));
        crate::more::slots(&doc)[0].1["status"] == "alive"
    });
    run.shutdown(0);
}

/// Who writes a document, and so which changes to its schema break a user.
#[derive(Clone, Copy, PartialEq)]
enum Written {
    /// By users (the config): what was accepted stays accepted.
    ByUsers,
    /// By pinout (status, describe): what was there stays there.
    ByPinout,
}

fn words(v: Option<&Value>) -> BTreeSet<String> {
    match v {
        Some(Value::Array(a)) => a.iter().map(|w| w.to_string()).collect(),
        Some(w) => BTreeSet::from([w.to_string()]),
        None => BTreeSet::new(),
    }
}

/// What the schema `new` takes from the users of `old`, one line each,
/// starting with the place in the schema.
fn breaks(old: &Value, new: &Value, written: Written, at: &str, out: &mut Vec<String>) {
    let (Some(o), Some(n)) = (old.as_object(), new.as_object()) else {
        return;
    };
    for key in ["properties", "definitions"] {
        for (name, old_part) in o.get(key).and_then(Value::as_object).into_iter().flatten() {
            let at = format!("{at}/{key}/{name}");
            match n.get(key).and_then(|p| p.get(name)) {
                Some(new_part) => breaks(old_part, new_part, written, &at, out),
                None => out.push(format!("{at}: gone")),
            }
        }
    }
    for key in ["items", "additionalProperties"] {
        if let (Some(a), Some(b)) = (o.get(key), n.get(key)) {
            breaks(a, b, written, &format!("{at}/{key}"), out);
        }
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        let list = |m: &serde_json::Map<String, Value>| {
            m.get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        for (i, (a, b)) in list(o).iter().zip(&list(n)).enumerate() {
            breaks(a, b, written, &format!("{at}/{key}/{i}"), out);
        }
    }
    let (was, is) = (words(o.get("required")), words(n.get("required")));
    let changed = match written {
        Written::ByUsers => is.difference(&was).cloned().collect::<Vec<_>>(),
        Written::ByPinout => was.difference(&is).cloned().collect(),
    };
    for name in changed {
        out.push(match written {
            Written::ByUsers => format!("{at}: {name} is now required"),
            Written::ByPinout => format!("{at}: {name} is no longer always there"),
        });
    }
    for key in ["type", "enum"] {
        let (was, is) = (words(o.get(key)), words(n.get(key)));
        if is.is_empty() || was.is_empty() {
            continue;
        }
        let lost: Vec<String> = match (written, key) {
            (Written::ByUsers, _) => was.difference(&is).cloned().collect(),
            (Written::ByPinout, "type") => is.difference(&was).cloned().collect(),
            // A new state or reason may appear in a document.
            (Written::ByPinout, _) => Vec::new(),
        };
        for word in lost {
            out.push(match written {
                Written::ByUsers => format!("{at}: {key} {word} is no longer accepted"),
                Written::ByPinout => format!("{at}: {key} may now be {word}"),
            });
        }
    }
}

/// verifies: X-1, X-2; spec: §12.5
///
/// No key of the config, the status or the describe document that the
/// previous release had is gone or means less.
#[test]
#[ignore = "needs the previous release: cargo xtask cross"]
fn the_schemas_take_nothing_away() {
    if skipped("the_schemas_take_nothing_away") {
        return;
    }
    for (kind, written) in [
        ("config", Written::ByUsers),
        ("status", Written::ByPinout),
        ("describe", Written::ByPinout),
    ] {
        let old: Value = serde_json::from_str(&previous_schema(kind)).unwrap();
        let new = json_of(&ok(pinout_bin(), &["schema", kind]));
        let mut found = Vec::new();
        breaks(&old, &new, written, kind, &mut found);
        found.retain(|line| !deliberate(line));
        assert!(found.is_empty(), "{found:#?}");
    }
}

/// verifies: X-2
#[test]
fn a_schema_that_takes_something_away_is_noticed() {
    let old = serde_json::json!({
        "type": "object", "required": ["a"],
        "properties": { "a": { "type": "string", "enum": ["x", "y"] }, "b": {} },
    });
    let check = |new: Value, written| {
        let mut out = Vec::new();
        breaks(&old, &new, written, "", &mut out);
        out
    };
    let mut more = old.clone();
    more["properties"]["c"] = serde_json::json!({});
    assert!(check(more.clone(), Written::ByUsers).is_empty());
    assert!(check(more, Written::ByPinout).is_empty());

    let new = serde_json::json!({
        "type": "object", "required": ["c"],
        "properties": { "a": { "type": ["string", "null"], "enum": ["x", "z"] }, "c": {} },
    });
    assert_eq!(
        check(new.clone(), Written::ByUsers),
        [
            "/properties/a: enum \"y\" is no longer accepted",
            "/properties/b: gone",
            ": \"c\" is now required",
        ]
    );
    assert_eq!(
        check(new, Written::ByPinout),
        [
            "/properties/a: type may now be \"null\"",
            "/properties/b: gone",
            ": \"a\" is no longer always there",
        ]
    );
}
