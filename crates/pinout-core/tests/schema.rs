//! The config schema (CFG-8): it accepts the example configs, rejects
//! unknown keys, and its source table agrees with the validator.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

mod common;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use common::{cfg, check, host, render};
use pinout_core::objects::KINDS;
use pinout_core::raw::{Node, NodeKind, parse_toml};
use pinout_core::schema::{
    Choice, Key, ROOT, TABLES, Table, Ty, VAR_KINDS, json_schema, reference_markdown, table,
    var_kind_keys,
};
use serde_json::{Map, Value, json};

const UNKNOWN_KEY: &str = "config::unknown_key";
const BOGUS: &str = "zz_bogus";

// ----- TOML to JSON and back -----

fn to_json(node: &Node) -> Value {
    match &node.kind {
        NodeKind::Str(s) | NodeKind::Datetime(s) => json!(s),
        NodeKind::Int(i) => json!(i),
        NodeKind::Float(f) => json!(f),
        NodeKind::Bool(b) => json!(b),
        NodeKind::Array(items) => Value::Array(items.iter().map(to_json).collect()),
        NodeKind::Table(entries) => Value::Object(
            entries
                .iter()
                .map(|e| (e.key.clone(), to_json(&e.node)))
                .collect(),
        ),
    }
}

fn toml_to_json(text: &str) -> Value {
    to_json(&parse_toml(text).expect("TOML"))
}

fn toml_key(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if bare {
        key.to_owned()
    } else {
        json!(key).to_string()
    }
}

fn toml_inline(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let items: Vec<String> = m
                .iter()
                .map(|(k, v)| format!("{} = {}", toml_key(k), toml_inline(v)))
                .collect();
            format!("{{ {} }}", items.join(", "))
        }
        Value::Array(a) => {
            let items: Vec<String> = a.iter().map(toml_inline).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Null => panic!("TOML has no null"),
        other => other.to_string(),
    }
}

/// A JSON object as a TOML document.
fn to_toml(doc: &Value) -> String {
    let mut out = String::new();
    for (k, v) in doc.as_object().expect("a table") {
        writeln!(out, "{} = {}", toml_key(k), toml_inline(v)).unwrap();
    }
    out
}

// ----- the schema as a validator -----

fn validator() -> jsonschema::Validator {
    jsonschema::validator_for(&json_schema()).expect("the schema is a valid schema")
}

fn schema_errors(v: &jsonschema::Validator, doc: &Value) -> Vec<String> {
    v.iter_errors(doc)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect()
}

// ----- walking the table -----

#[derive(Debug, Clone, Copy)]
enum Wrap {
    List,
    Map,
}

/// One step down from a table: through `key`, then through lists and
/// named tables, to a table.
#[derive(Debug, Clone)]
struct Down {
    table: &'static Table,
    key: &'static str,
    wraps: Vec<Wrap>,
}

/// One place a table can stand in a config.
#[derive(Debug, Clone)]
struct Site {
    path: Vec<Down>,
    table: &'static Table,
}

impl Site {
    fn name(&self) -> String {
        let mut s = String::new();
        for d in &self.path {
            s.push_str(d.key);
            for w in &d.wraps {
                s.push_str(match w {
                    Wrap::List => "[0]",
                    Wrap::Map => ".x",
                });
            }
            s.push('.');
        }
        format!("{s}<{}>", self.table.id)
    }

    /// A config in which this site's table is `leaf`, and every table on
    /// the way has its required keys.
    fn doc(&self, leaf: Map<String, Value>) -> Value {
        let mut v = Value::Object(leaf);
        for d in self.path.iter().rev() {
            for w in d.wraps.iter().rev() {
                v = match w {
                    Wrap::List => json!([v]),
                    Wrap::Map => json!({ "x": v }),
                };
            }
            let mut parent = required(d.table);
            parent.insert(d.key.to_owned(), v);
            v = Value::Object(parent);
        }
        v
    }
}

fn the_table(id: &str) -> &'static Table {
    table(id).unwrap_or_else(|| panic!("the schema refers to table `{id}`, which is not defined"))
}

fn child_tables(ty: &Ty, wraps: &[Wrap], out: &mut Vec<(Vec<Wrap>, &'static Table)>) {
    match ty {
        Ty::Table(id) => out.push((wraps.to_vec(), the_table(id))),
        Ty::Union(ids) => out.extend(ids.iter().map(|id| (wraps.to_vec(), the_table(id)))),
        Ty::Var => out.extend(VAR_KINDS.iter().map(|id| (wraps.to_vec(), the_table(id)))),
        Ty::List(item) => child_tables(item, &[wraps, &[Wrap::List]].concat(), out),
        Ty::Map(value, _) => child_tables(value, &[wraps, &[Wrap::Map]].concat(), out),
        Ty::AnyOf(types) => types.iter().for_each(|t| child_tables(t, wraps, out)),
        _ => {}
    }
}

fn walk(t: &'static Table, path: &mut Vec<Down>, out: &mut Vec<Site>) {
    out.push(Site {
        path: path.clone(),
        table: t,
    });
    for k in t.keys {
        let mut children = Vec::new();
        child_tables(&k.ty, &[], &mut children);
        for (wraps, child) in children {
            path.push(Down {
                table: t,
                key: k.name,
                wraps,
            });
            walk(child, path, out);
            path.pop();
        }
    }
}

/// Every place a table of the schema can stand.
fn sites() -> Vec<Site> {
    let mut out = Vec::new();
    walk(the_table(ROOT), &mut Vec::new(), &mut out);
    out
}

/// A value of the type.
fn sample(ty: &Ty) -> Value {
    match ty {
        Ty::Str => json!("x"),
        Ty::Int(lo, hi) => json!(1.clamp(*lo, *hi)),
        Ty::Dur => json!("1s"),
        Ty::Size | Ty::Limit => json!("1MiB"),
        Ty::Bool => json!(true),
        // A number: the case a plain template type would refuse.
        Ty::Scalar => json!(50),
        Ty::Enum(values) => json!(values[0]),
        Ty::Choice(c) => json!(c.values()[0]),
        Ty::Format | Ty::Any | Ty::Var => json!(1),
        Ty::List(item) => json!([sample(item)]),
        Ty::Map(value, _) => json!({ "x": sample(value) }),
        Ty::Table(id) => Value::Object(required(the_table(id))),
        Ty::Union(ids) => Value::Object(required(the_table(ids[0]))),
        Ty::AnyOf(types) => sample(&types[0]),
    }
}

/// A value for the key. An expression must parse, or the validator stops
/// reading its table.
fn sample_key(k: &Key) -> Value {
    if k.name == "expr" {
        json!("1 + 1")
    } else {
        sample(&k.ty)
    }
}

/// The table with only its required keys. A group gets `instances`,
/// which only a tool group may leave out (I-5).
fn required(t: &Table) -> Map<String, Value> {
    t.keys
        .iter()
        .filter(|k| k.required || (t.id == "process" && k.name == "instances"))
        .map(|k| (k.name.to_owned(), sample_key(k)))
        .collect()
}

fn diags_of(doc: &Value) -> (Vec<String>, String) {
    let o = check(&to_toml(doc), &[], &host());
    let codes = o
        .diags
        .all()
        .iter()
        .map(|d| format!("{} {}", d.code, d.message))
        .collect();
    (codes, render(&o))
}

// ----- tests -----

fn example_configs(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            example_configs(&path, out);
        } else if path.extension().is_some_and(|e| e == "toml") {
            out.push(path);
        }
    }
}

/// verifies: CFG-8, CLI-1f; spec: §3
#[test]
fn the_schema_accepts_every_example_config() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut files = Vec::new();
    example_configs(&dir, &mut files);
    files.sort();
    let v = validator();
    let mut configs = 0;
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let doc = toml_to_json(&text);
        // Variable files and the like are not configs.
        if !doc.get("app").is_some_and(Value::is_object) {
            continue;
        }
        configs += 1;
        let errors = schema_errors(&v, &doc);
        assert!(
            errors.is_empty(),
            "{}:\n{}",
            file.display(),
            errors.join("\n")
        );
    }
    assert!(configs >= 2, "found {configs} example configs");
}

/// verifies: CFG-8, CFG-2; spec: §3.1
#[test]
fn the_schema_rejects_unknown_keys() {
    let v = validator();
    assert!(v.is_valid(&toml_to_json(&cfg(&[]))));
    for (marker, what) in [("TOP", "top level"), ("APP", "[app]"), ("A", "[process.a]")] {
        let doc = toml_to_json(&cfg(&[(marker, "no_such_key = 1")]));
        assert!(!v.is_valid(&doc), "unknown key accepted at {what}");
    }
    // The validator and the schema agree on each of them.
    for marker in ["TOP", "APP", "A"] {
        let o = check(&cfg(&[(marker, "no_such_key = 1")]), &[], &host());
        assert!(o.diags.has_code(UNKNOWN_KEY), "{}", render(&o));
    }
}

/// `instances` is required of every group but a tool group, in the
/// schema as in the validator.
///
/// verifies: I-5, CFG-8; spec: §3.6
#[test]
fn instances_is_optional_only_for_a_tool_group() {
    let v = validator();
    let group = |keys: &str| {
        format!(
            "format = 1\n[app]\nid = \"a\"\n[[stage]]\nname = \"s\"\ngroups = [\"a\"]\n\
             [process.a]\ninstances = 1\nworking_dir = \"/\"\nexec = \"/bin/true\"\n\
             [process.t]\nworking_dir = \"/\"\nexec = \"/bin/true\"\n{keys}"
        )
    };
    for (keys, ok) in [
        ("tool = true\n", true),
        ("tool = true\ninstances = 2\n", true),
        ("tool = false\n", false),
        ("", false),
    ] {
        let text = group(keys);
        assert_eq!(v.is_valid(&toml_to_json(&text)), ok, "schema on {keys:?}");
        let o = check(&text, &[], &host());
        let missing = render(&o).contains("instances");
        assert_eq!(!missing, ok, "validator on {keys:?}:\n{}", render(&o));
    }
}

/// verifies: CFG-8, CFG-3a, CFG-3b; spec: §3.1
#[test]
fn numbers_may_be_templates_and_types_are_checked() {
    let v = validator();
    let with = |a: &str| toml_to_json(&cfg(&[("A", a)]));
    assert!(v.is_valid(&toml_to_json(&cfg(&[("N", "\"${n}\"")]))));
    assert!(v.is_valid(&with("settle = 2\nmax_runtime = \"${t}\"\nnice = \"${n}\"")));
    assert!(v.is_valid(&with("limits = { core = \"unlimited\", nofile = 4096 }")));
    assert!(v.is_valid(&with("critical = { min_ready = 1 }")));
    assert!(v.is_valid(&with("inherit_env = [\"PATH\"]")));
    assert!(v.is_valid(&with("vars = { port = { counter = { start = 8000 } } }")));
    assert!(v.is_valid(&with(
        "vars = { t = { a = 1, b = [1, 2] }, s = \"x\", f = 1.5 }"
    )));
    assert!(!v.is_valid(&toml_to_json(&cfg(&[("N", "true")]))));
    assert!(!v.is_valid(&with("settle = 1.5")));
    assert!(!v.is_valid(&with("nice = 20")));
    assert!(!v.is_valid(&with("restart = \"sometimes\"")));
    assert!(!v.is_valid(&with(
        "stop = [{ action = \"terminate\", command = \"x\" }]"
    )));
    assert!(!v.is_valid(&with("vars = { port = { counter = {}, cycle = [1] } }")));
    assert!(!v.is_valid(&with("vars = { port = { shell = \"x\", pairs = {} } }")));
    assert!(!v.is_valid(&toml_to_json(&cfg(&[(
        "REST",
        "[objects.q]\nkind = \"queue\"\nmax_size = 1"
    )]))));
    assert!(!v.is_valid(&toml_to_json(&cfg(&[("TOP", "format = 2")]))));
    assert!(!v.is_valid(&json!({ "stage": [] })), "[app] is required");
}

/// Anti-drift, table to validator: every key of the table, written at
/// every place its table can stand, is a key the validator reads there
/// with that type.
///
/// verifies: CFG-8, CFG-2; spec: §3
#[test]
fn the_validator_knows_every_key_of_the_table() {
    let v = validator();
    let mut checked = 0;
    for site in sites() {
        for k in site.table.keys {
            let mut leaf = required(site.table);
            leaf.insert(k.name.to_owned(), sample_key(k));
            let doc = site.doc(leaf);
            let at = format!("`{}` at {}", k.name, site.name());
            let errors = schema_errors(&v, &doc);
            assert!(
                errors.is_empty(),
                "{at}: the schema rejects its own sample:\n{}",
                errors.join("\n")
            );
            let (codes, text) = diags_of(&doc);
            assert!(
                !codes
                    .iter()
                    .any(|c| c.starts_with(UNKNOWN_KEY) || c.starts_with("config::type")),
                "{at}: the validator does not read the key as the table has it:\n{}\n{text}",
                to_toml(&doc),
            );
            checked += 1;
        }
    }
    assert!(checked > 200, "only {checked} keys checked");
}

/// Anti-drift, closedness: where the schema is closed the validator
/// reports an unknown key (which also shows the validator got as far as
/// that table in the configs of the test above), and where the schema
/// has free keys the validator does not.
///
/// verifies: CFG-8, CFG-2; spec: §3.1
#[test]
fn the_schema_is_closed_exactly_where_the_validator_is() {
    let v = validator();
    for site in sites() {
        let mut leaf = required(site.table);
        leaf.insert(BOGUS.to_owned(), json!(1));
        let doc = site.doc(leaf);
        let at = site.name();
        assert!(!v.is_valid(&doc), "{at}: the schema accepts an unknown key");
        let (codes, text) = diags_of(&doc);
        assert!(
            codes
                .iter()
                .any(|c| c.starts_with(UNKNOWN_KEY) && c.contains(BOGUS)),
            "{at}: the validator accepts an unknown key:\n{}\n{text}",
            to_toml(&doc),
        );

        for k in site.table.keys {
            let Ty::Map(value, _) = &k.ty else { continue };
            let mut leaf = required(site.table);
            leaf.insert(k.name.to_owned(), json!({ BOGUS: sample(value) }));
            let doc = site.doc(leaf);
            let at = format!("`{}` at {at}", k.name);
            let errors = schema_errors(&v, &doc);
            assert!(
                errors.is_empty(),
                "{at}: free keys rejected:\n{}",
                errors.join("\n")
            );
            let (codes, text) = diags_of(&doc);
            assert!(
                !codes.iter().any(|c| c.starts_with(UNKNOWN_KEY)),
                "{at}: the validator reports a free key as unknown:\n{text}",
            );
        }
    }
}

/// The key literals of the reader's calls (`t.get("…")`, `t.dur_or("…", …)`
/// and so on) in a source file of the validator.
fn keys_read(source: &str) -> BTreeSet<String> {
    const METHODS: &[&str] = &[
        "get",
        "req",
        "text",
        "req_text",
        "text_or",
        "bool_or",
        "int_or",
        "int",
        "dur_or",
        "dur",
        "size_or",
        "choice_or",
        "strings",
        "table",
        "has",
    ];
    let mut out = BTreeSet::new();
    let mut patterns: Vec<String> = METHODS.iter().map(|m| format!(".{m}(\"")).collect();
    // The closure that reads a hook list.
    patterns.push(" list(\"".to_owned());
    for p in patterns {
        for (i, _) in source.match_indices(&p) {
            let rest = &source[i + p.len()..];
            let end = rest.find('"').expect("closing quote");
            out.insert(rest[..end].to_owned());
        }
    }
    out
}

/// Anti-drift, validator to table: every key the validator's source reads
/// is a key of the table, and the lists the validator keeps of its own
/// (object kinds and their options) are the table's.
///
/// verifies: CFG-8, NF-9, SO-1b; spec: §3
#[test]
fn the_table_has_every_key_the_validator_reads() {
    let known: BTreeSet<&str> = TABLES
        .iter()
        .flat_map(|t| t.keys.iter().map(|k| k.name))
        .collect();
    let mut read = keys_read(include_str!("../src/validate/read.rs"));
    read.extend(keys_read(include_str!("../src/validate/vars.rs")));
    assert!(read.len() > 100, "the scan found only {} keys", read.len());
    // `base64` is a key of a raw seed value; seed tables are free-form.
    let missing: Vec<&String> = read
        .iter()
        .filter(|k| !known.contains(k.as_str()) && *k != "base64")
        .collect();
    assert!(
        missing.is_empty(),
        "keys the validator reads that the schema table lacks: {missing:?}"
    );

    // Object kinds: one table per available kind, with that kind's options.
    let common: BTreeSet<&str> = ["kind", "ownership", "name", "persist"].into();
    for kind in KINDS.iter().filter(|k| k.available) {
        let t = the_table(&format!("object_{}", kind.name));
        let options: BTreeSet<&str> = t
            .keys
            .iter()
            .map(|k| k.name)
            .filter(|k| !common.contains(k))
            .collect();
        assert_eq!(
            options,
            kind.option_keys.iter().copied().collect(),
            "{}",
            t.id
        );
        let kind_key = t.keys.iter().find(|k| k.name == "kind").unwrap();
        let Ty::Enum(values) = kind_key.ty else {
            panic!("`kind` is an enum");
        };
        assert_eq!(values, [kind.name]);
    }
    let Some(Key {
        ty: Ty::Map(Ty::Union(kinds), _),
        ..
    }) = the_table(ROOT).keys.iter().find(|k| k.name == "objects")
    else {
        panic!("`objects` is a union of kinds");
    };
    assert_eq!(kinds.len(), KINDS.iter().filter(|k| k.available).count());

    // Shared lists come from the validator's own constants.
    assert_eq!(Choice::Command.values(), pinout_core::model::COMMANDS);
    assert_eq!(Choice::Event.values(), pinout_core::model::EVENTS);
    assert_eq!(var_kind_keys().len(), VAR_KINDS.len());
}

/// verifies: NF-9; spec: §3
#[test]
fn the_reference_lists_every_table_and_key() {
    let md = reference_markdown();
    for t in TABLES {
        let start = md
            .find(&format!("\n## {}\n", t.title))
            .unwrap_or_else(|| panic!("no section for {}", t.id));
        let section = &md[start + 1..];
        let section = &section[..section[1..].find("\n## ").map_or(section.len(), |i| i + 1)];
        for k in t.keys {
            assert!(
                section.contains(&format!("\n| `{}` | ", k.name)),
                "{}: no row for `{}`",
                t.id,
                k.name
            );
            assert!(
                !k.about.is_empty(),
                "{}.{} has no description",
                t.id,
                k.name
            );
        }
    }
    // Table ids are unique, and every reference resolves.
    let ids: BTreeSet<&str> = TABLES.iter().map(|t| t.id).collect();
    assert_eq!(ids.len(), TABLES.len());
    let reached: BTreeSet<&str> = sites().iter().map(|s| s.table.id).collect();
    assert_eq!(reached, ids, "tables that no key refers to");
}

// ----- the reference's examples, and the committed reference -----

/// The config each example is merged into. An example with `format = 1`
/// is a whole config and is checked as it is.
const EXAMPLE_BASE: &str = r#"
[app]
id = "demo"

[[stage]]
name = "main"
groups = ["web"]

[process.web]
instances = 2
working_dir = "/srv/quotes"
exec = "/srv/quotes/bin/web"
"#;

/// Merges `from` into `into`: tables key by key, arrays of tables
/// appended, anything else replaced.
fn merge(into: &mut toml_edit::Item, from: &toml_edit::Item) {
    if let (Some(a), Some(b)) = (into.as_array_of_tables_mut(), from.as_array_of_tables()) {
        for t in b {
            a.push(t.clone());
        }
        return;
    }
    if let (Some(a), Some(b)) = (into.as_table_like_mut(), from.as_table_like()) {
        for (k, v) in b.iter() {
            match a.get_mut(k) {
                Some(slot) => merge(slot, v),
                None => {
                    a.insert(k, v.clone());
                }
            }
        }
        return;
    }
    *into = from.clone();
}

fn example_config(t: &Table) -> String {
    if t.example.starts_with("format = 1") {
        return t.example.to_owned();
    }
    let mut base: toml_edit::DocumentMut = EXAMPLE_BASE.parse().unwrap();
    let ex: toml_edit::DocumentMut = t
        .example
        .parse()
        .unwrap_or_else(|e| panic!("{}: the example is not TOML: {e}", t.id));
    for (k, v) in ex.iter() {
        match base.get_mut(k) {
            Some(slot) => merge(slot, v),
            None => {
                base.insert(k, v.clone());
            }
        }
    }
    base.to_string()
}

/// verifies: NF-9; spec: §3
#[test]
fn every_example_in_the_reference_validates_without_warnings() {
    let mut bad = String::new();
    for t in TABLES {
        assert!(!t.example.trim().is_empty(), "{}: no example", t.id);
        let config = example_config(t);
        let mut h = host();
        h.files
            .insert("/run/secrets/db_password".into(), "hunter2\n".into());
        let o = check(&config, &[], &h);
        // A section that says its key is not implemented may show it.
        let later = t.about.contains("Not implemented in this version");
        let count = o
            .diags
            .all()
            .iter()
            .filter(|d| !(later && d.code == "config::not_implemented"))
            .count();
        if count > 0 {
            let _ = writeln!(bad, "--- {} ---\n{config}\n{}", t.id, render(&o));
        }
    }
    assert!(bad.is_empty(), "examples with diagnostics:\n{bad}");
}

/// verifies: NF-9; spec: §3
///
/// docs/CONFIG.md is the reference as the key table renders it.
#[test]
fn the_committed_reference_is_current() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/CONFIG.md");
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        committed == reference_markdown(),
        "docs/CONFIG.md is out of date: run `cargo xtask gen-reference > docs/CONFIG.md`"
    );
}

/// verifies: NF-9; spec: §3
#[test]
fn the_reference_s_contents_list_every_section() {
    let md = reference_markdown();
    let headings: Vec<&str> = md
        .lines()
        .filter_map(|l| l.strip_prefix("## "))
        .filter(|h| *h != "Contents")
        .collect();
    let contents: Vec<&str> = md
        .lines()
        .filter_map(|l| l.strip_prefix("- ["))
        .filter_map(|l| l.split_once("](#").map(|(title, _)| title))
        .collect();
    assert_eq!(headings, contents);
}
