//! Shared helpers for the integration tests.
#![allow(dead_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

use std::sync::Arc;

use pinout_core::host::FakeHost;
use pinout_core::model::App;
use pinout_core::plan::Collector;
use pinout_core::validate::{Outcome, Resolved};
use pinout_core::vars::draws::Draws;
use pinout_core::vars::eval::{Evaluator, Mode};
use pinout_core::vars::scope::Scopes;
use pinout_core::{Input, Options, validate};

/// A minimal valid config with places to add to.
pub const BASE: &str = r##"#TOP#
[app]
id = "#ID#"
#APP#

[[stage]]
name = "main"
groups = ["a"]

[process.a]
instances = #N#
working_dir = "/srv"
exec = "/bin/true"
#A#

#REST#
"##;

/// `BASE` with the given markers filled in (`TOP`, `ID`, `APP`, `N`, `A`,
/// `REST`); the others are emptied or defaulted.
pub fn cfg(parts: &[(&str, &str)]) -> String {
    let mut s = BASE.to_owned();
    for (marker, text) in parts {
        s = s.replace(&format!("#{marker}#"), text);
    }
    s.replace("#ID#", "demo")
        .replace("#N#", "1")
        .replace("#TOP#", "")
        .replace("#APP#", "")
        .replace("#A#", "")
        .replace("#REST#", "")
}

/// A host on which every directory and executable exists.
pub fn host() -> FakeHost {
    let mut h = FakeHost::new();
    h.everything_exists = true;
    h
}

pub fn check_with(config: &str, vars: &[&str], host: &FakeHost, options: Options) -> Outcome {
    let vars: Vec<String> = vars.iter().map(|s| (*s).to_owned()).collect();
    validate(
        &Input {
            config_name: "app.toml",
            config_text: config,
            cli_vars: &vars,
            options,
            overlay: None,
        },
        host,
    )
}

/// Validates a config with an overlay (`overlay.toml`).
pub fn check_overlay(config: &str, overlay: &str, vars: &[&str], host: &FakeHost) -> Outcome {
    let vars: Vec<String> = vars.iter().map(|s| (*s).to_owned()).collect();
    validate(
        &Input {
            config_name: "app.toml",
            config_text: config,
            cli_vars: &vars,
            options: Options::default(),
            overlay: Some(pinout_core::OverlayInput {
                name: "overlay.toml",
                text: overlay,
            }),
        },
        host,
    )
}

pub fn check(config: &str, vars: &[&str], host: &FakeHost) -> Outcome {
    check_with(config, vars, host, Options::default())
}

pub fn render(o: &Outcome) -> String {
    o.diags.render_plain(&o.sources)
}

/// Validates and expects no errors.
pub fn ok_with(
    config: &str,
    vars: &[&str],
    host: &FakeHost,
    options: Options,
) -> (Arc<App>, Resolved) {
    let o = check_with(config, vars, host, options);
    assert!(!o.diags.has_errors(), "unexpected errors:\n{}", render(&o));
    (o.app.expect("app"), o.resolved.expect("resolved"))
}

pub fn ok(config: &str, vars: &[&str], host: &FakeHost) -> (Arc<App>, Resolved) {
    ok_with(config, vars, host, Options::default())
}

/// The messages of every diagnostic with this code.
pub fn messages(o: &Outcome, code: &str) -> Vec<String> {
    o.diags
        .all()
        .iter()
        .filter(|d| d.code == code)
        .map(|d| d.message.clone())
        .collect()
}

/// A real (not dry-run) evaluation session over a validated app.
pub struct Session {
    pub app: Arc<App>,
    pub scopes: Scopes,
    pub draws: Draws,
    pub host: FakeHost,
}

impl Session {
    pub fn new(config: &str, vars: &[&str], host: FakeHost) -> Self {
        let (app, _) = ok_with(
            config,
            vars,
            &host,
            Options {
                run_shell: true,
                check_owned: false,
            },
        );
        host.shell_log.borrow_mut().clear();
        let scopes = Scopes::new(&app);
        Self {
            app,
            scopes,
            draws: Draws::new(),
            host,
        }
    }

    /// Runs `f` with a collector in real mode; panics on any field error.
    pub fn with<T>(&mut self, f: impl FnOnce(&mut Collector<'_, '_>) -> T) -> T {
        let mut ev = Evaluator::new(
            &self.app,
            &mut self.scopes,
            &self.draws,
            &self.host,
            Mode::Real,
        );
        let mut c = Collector::new(&mut ev);
        let out = f(&mut c);
        let errors = c.finish(()).err().unwrap_or_default();
        assert!(errors.is_empty(), "field errors: {errors:?}");
        out
    }
}

/// The strict schema of each document, compiled once.
fn strict(doc: pinout_core::docschema::Document) -> &'static jsonschema::Validator {
    use pinout_core::docschema::{Document, json_schema};
    static STATUS: std::sync::LazyLock<jsonschema::Validator> = std::sync::LazyLock::new(|| {
        jsonschema::validator_for(&json_schema(Document::Status, true)).unwrap()
    });
    static DESCRIBE: std::sync::LazyLock<jsonschema::Validator> = std::sync::LazyLock::new(|| {
        jsonschema::validator_for(&json_schema(Document::Describe, true)).unwrap()
    });
    match doc {
        Document::Status => &STATUS,
        Document::Describe => &DESCRIBE,
    }
}

/// Where a status or describe document departs from the strict form of
/// its published schema (spec §12.5): an empty list if it does not.
pub fn document_errors(
    doc: pinout_core::docschema::Document,
    json: &serde_json::Value,
) -> Vec<String> {
    strict(doc)
        .iter_errors(json)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect()
}

/// Panics unless the document is valid against the strict form of its
/// schema: every member it has is one the schema lists.
pub fn assert_document_valid(doc: pinout_core::docschema::Document, json: &serde_json::Value) {
    let errors = document_errors(doc, json);
    assert!(
        errors.is_empty(),
        "the {} document departs from its schema (docschema.rs):\n  {}\n{json:#}",
        doc.name(),
        errors.join("\n  ")
    );
}
