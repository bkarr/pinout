//! The published JSON Schemas of the status and describe documents
//! (spec §12.5): what they accept and refuse. That every document the
//! core writes is valid against them is checked where the documents are
//! made: `observe.rs`, `compat.rs` and `core_props.rs`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code: a failed assumption should fail the test"
)]

use std::path::PathBuf;

use pinout_core::docschema::{Document, json_schema, slot_states};
use pinout_core::managed::tap::SHOWN_PHASES;
use serde_json::{Value, json};

const BOTH: [Document; 2] = [Document::Status, Document::Describe];

fn stored(doc: Document) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/compat/1.0/documents")
        .join(format!("{}.json", doc.name()));
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

fn valid(doc: Document, strict: bool, json: &Value) -> bool {
    jsonschema::validator_for(&json_schema(doc, strict))
        .unwrap()
        .is_valid(json)
}

/// verifies: O-5, X-4; spec: §12.5
#[test]
fn both_forms_are_valid_json_schemas() {
    let meta = jsonschema::draft7::meta::validator();
    for doc in BOTH {
        for strict in [false, true] {
            let schema = json_schema(doc, strict);
            assert!(meta.is_valid(&schema), "{} strict={strict}", doc.name());
            assert_eq!(schema["$schema"], "http://json-schema.org/draft-07/schema#");
        }
    }
}

/// A later release of format version 1 may add members (X-4): the
/// published schema accepts them anywhere, and the strict one, which the
/// tests use, refuses them anywhere.
///
/// verifies: X-1, X-4; spec: §12.5
#[test]
fn only_the_strict_form_refuses_members_it_does_not_list() {
    for doc in BOTH {
        let base = stored(doc);
        assert!(valid(doc, true, &base), "{}", doc.name());
        let places: [&[&str]; 5] = [
            &[],
            &["app"],
            &["stages", "0"],
            &["stages", "0", "groups", "0", "slots", "0"],
            &["objects", "0"],
        ];
        for at in places {
            let mut changed = base.clone();
            let mut target = &mut changed;
            for step in at {
                target = match step.parse::<usize>() {
                    Ok(i) => &mut target[i],
                    Err(_) => &mut target[*step],
                };
            }
            target["added_later"] = json!(1);
            assert!(valid(doc, false, &changed), "{} {at:?}", doc.name());
            assert!(!valid(doc, true, &changed), "{} {at:?}", doc.name());
        }
    }
}

/// Both forms refuse a document that lacks a member, has one of the
/// wrong type or with a value not listed, or has another version.
///
/// verifies: O-5, X-4; spec: §12.5
#[test]
fn a_missing_member_a_wrong_type_or_value_or_version_is_refused() {
    for doc in BOTH {
        let base = stored(doc);
        let mut cases: Vec<(&str, Value)> = Vec::new();
        let mut c = base.clone();
        c.as_object_mut().unwrap().remove("app");
        cases.push(("no app", c));
        let mut c = base.clone();
        c["v"] = json!(2);
        cases.push(("version 2", c));
        let mut c = base.clone();
        c["app"]["pid"] = json!("48121");
        cases.push(("pid as a string", c));
        let mut c = base.clone();
        c["app"]["state"] = json!("asleep");
        cases.push(("unknown app state", c));
        let mut c = base.clone();
        c["stages"][0]["groups"][0]["slots"][0]["state"] = json!("zombie");
        cases.push(("unknown slot state", c));
        let mut c = base.clone();
        c["stages"][0]["groups"][0]["slots"][0]
            .as_object_mut()
            .unwrap()
            .remove("restarts");
        cases.push(("slot without restarts", c));
        for (what, c) in cases {
            for strict in [false, true] {
                assert!(
                    !valid(doc, strict, &c),
                    "{} strict={strict}: {what}",
                    doc.name()
                );
            }
        }
    }
}

/// Object kinds and tap phases may grow in a later release of the same
/// version (REQUIREMENTS §4.1), so the published schema does not refuse a
/// new one. Neither may be anything but a string.
///
/// verifies: X-2, X-4; spec: §12.5
#[test]
fn a_later_kind_or_phase_is_refused_by_the_strict_form_only() {
    for doc in BOTH {
        for at in [["objects", "kind"], ["taps", "phase"]] {
            let mut c = stored(doc);
            assert!(c[at[0]][0][at[1]].is_string(), "{} {at:?}", doc.name());
            c[at[0]][0][at[1]] = json!("added_later");
            assert!(valid(doc, false, &c), "{} {at:?}", doc.name());
            assert!(!valid(doc, true, &c), "{} {at:?}", doc.name());
            c[at[0]][0][at[1]] = json!(1);
            assert!(!valid(doc, false, &c), "{} {at:?}", doc.name());
        }
    }
}

/// The describe document has members the status document has not; the
/// status schema does not require them, and the describe schema does.
///
/// verifies: I-1, I-2; spec: §12.5
#[test]
fn describe_requires_what_it_adds() {
    let status = stored(Document::Status);
    let describe = stored(Document::Describe);
    assert!(valid(Document::Status, false, &status));
    assert!(!valid(Document::Describe, false, &status), "no graph");
    // The strict status schema knows nothing of what describe adds.
    assert!(!valid(Document::Status, true, &describe));
    let mut no_argv = describe.clone();
    no_argv["stages"][0]["groups"][0]["slots"][0]
        .as_object_mut()
        .unwrap()
        .remove("argv");
    assert!(!valid(Document::Describe, false, &no_argv));
}

/// The value lists are those of the specification.
///
/// verifies: O-5, MP-9; spec: §7.1, §12.5
#[test]
fn the_listed_values_are_the_specification_s() {
    assert_eq!(
        slot_states(),
        [
            "idle", "starting", "ready", "stopping", "backoff", "exited", "failed", "stopped"
        ]
    );
    assert_eq!(SHOWN_PHASES, ["starting", "active", "ending"]);
}
