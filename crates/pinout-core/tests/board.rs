//! The pure board helpers (spec §11.1 to §11.4): seed conversion, the
//! snapshot format, the access guard and the finish condition.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

use pinout_core::board::access::{Denied, GroupAccess, MapOp, applies, check};
use pinout_core::board::finish::{SlotEnd, finished};
use pinout_core::board::seed::{
    self, SeedError, SeedValue, base64_decode, base64_encode, compact_json, convert,
};
use pinout_core::board::snapshot::{self, Snapshot, stored_item, stored_vector};
use pinout_core::testing;
use proptest::prelude::*;
use serde_json::json;

fn utf8(s: &str) -> SeedValue {
    SeedValue::Utf8(s.to_owned())
}

/// verifies: BB-1; spec: §11.1
#[test]
fn entry_values_are_converted_by_the_table() {
    // string
    assert_eq!(convert(&json!("plain")).unwrap(), utf8("plain"));
    // array of strings
    assert_eq!(
        convert(&json!(["planner", "critic"])).unwrap(),
        SeedValue::Vector(vec!["planner".into(), "critic".into()])
    );
    // the base64 form, exactly these keys
    assert_eq!(
        convert(&json!({"base64": "AAEC/w==", "type": "SH_INT64_T"})).unwrap(),
        SeedValue::Raw {
            type_name: "SH_INT64_T".into(),
            bytes: vec![0, 1, 2, 255],
        }
    );
    // number, boolean
    assert_eq!(convert(&json!(20)).unwrap(), utf8("20"));
    assert_eq!(convert(&json!(-1.5)).unwrap(), utf8("-1.5"));
    assert_eq!(convert(&json!(true)).unwrap(), utf8("true"));
    // any other table: compact JSON, keys sorted
    assert_eq!(
        convert(&json!({"status": "open", "goal": "triage logs", "budget": 20})).unwrap(),
        utf8(r#"{"budget":20,"goal":"triage logs","status":"open"}"#)
    );
    assert_eq!(
        convert(&json!({"base64": "AA==", "type": "T", "extra": 1})).unwrap(),
        utf8(r#"{"base64":"AA==","extra":1,"type":"T"}"#)
    );
    // an array not entirely of strings
    assert_eq!(convert(&json!(["a", 1])).unwrap(), utf8(r#"["a",1]"#));
    assert_eq!(
        convert(&json!({"z": {"b": 1, "a": [true, null]}})).unwrap(),
        utf8(r#"{"z":{"a":[true,null],"b":1}}"#)
    );
    assert!(matches!(
        convert(&json!({"base64": "not base64!", "type": "T"})),
        Err(SeedError::Base64(_))
    ));
}

/// verifies: BB-1; spec: §11.1
#[test]
fn a_toml_seed_file_may_use_either_shape() {
    let listed = seed::parse_file(
        "seed.toml",
        r#"
format = 1
[[entries]]
key = "problem"
value = "find the bug"
[[entries]]
key = "roster"
value = ["planner", "critic"]
[[entries]]
key = { base64 = "a2V5", type = "SH_UTF8_T" }
value = { status = "open", when = 2026-01-02T03:04:05Z }
"#,
    )
    .unwrap();
    assert_eq!(
        listed,
        [
            (utf8("problem"), utf8("find the bug")),
            (
                utf8("roster"),
                SeedValue::Vector(vec!["planner".into(), "critic".into()])
            ),
            (
                SeedValue::Raw {
                    type_name: "SH_UTF8_T".into(),
                    bytes: b"key".to_vec(),
                },
                utf8(r#"{"status":"open","when":"2026-01-02T03:04:05Z"}"#)
            ),
        ]
    );
    // A plain table, for hand-written files; in file order.
    let plain = seed::parse_file(
        "seed.toml",
        "[entries]\nzeta = 1\nalpha = \"two\"\n\"task/1\" = { goal = \"x\", budget = 20 }\n",
    )
    .unwrap();
    assert_eq!(
        plain,
        [
            (utf8("zeta"), utf8("1")),
            (utf8("alpha"), utf8("two")),
            (utf8("task/1"), utf8(r#"{"budget":20,"goal":"x"}"#)),
        ]
    );
}

/// verifies: BB-1, X-3; spec: §11.1
#[test]
fn a_seed_file_that_is_not_one_is_refused_with_the_reason() {
    let err = |name: &str, text: &str| seed::parse_file(name, text).unwrap_err();
    assert!(matches!(err("seed.yaml", ""), SeedError::Syntax(_)));
    assert!(matches!(err("seed.json", "{"), SeedError::Syntax(_)));
    assert!(matches!(err("seed.toml", "a = "), SeedError::Syntax(_)));
    assert!(matches!(err("seed.json", "[]"), SeedError::Shape(_)));
    assert!(matches!(err("seed.json", "{}"), SeedError::Shape(_)));
    // The plain table is for TOML only.
    assert!(matches!(
        err("seed.json", r#"{"entries": {"a": "b"}}"#),
        SeedError::Shape(_)
    ));
    assert!(matches!(
        err("seed.json", r#"{"entries": [{"key": "a"}]}"#),
        SeedError::Shape(_)
    ));
    assert!(matches!(
        err(
            "seed.json",
            r#"{"entries": [{"key": ["a"], "value": "b"}]}"#
        ),
        SeedError::Shape(_)
    ));
    // A newer format is refused, not guessed at.
    let e = err("seed.json", r#"{"format": 2, "entries": []}"#);
    assert_eq!(e, SeedError::Format(2));
    assert_eq!(
        e.to_string(),
        "format 2 is newer than this pinout supports (1)"
    );
    assert!(
        seed::parse_file("seed.json", r#"{"format": 1, "entries": []}"#)
            .unwrap()
            .is_empty()
    );
}

/// verifies: BB-2; spec: §11.2
#[test]
fn a_snapshot_is_one_line_of_json_and_a_seed_file() {
    let snap = Snapshot {
        app: "demo".into(),
        object: "board".into(),
        taken: "2026-12-17T10:00:00Z".into(),
        entries: vec![
            (utf8("problem"), utf8("{\"already\": \"json\"}")),
            (
                utf8("roster"),
                stored_vector(&[("SH_UTF8_T", b"planner"), ("SH_UTF8_T", b"critic")]).unwrap(),
            ),
            (utf8("count"), stored_item("SH_INT64_T", &[7, 0, 0, 0])),
            (stored_item("SH_UTF8_T", &[0xff, 0xfe]), utf8("20")),
        ],
    };
    let text = snapshot::write(&snap);
    assert_eq!(
        text,
        concat!(
            r#"{"format":1,"app":"demo","object":"board","taken":"2026-12-17T10:00:00Z","entries":["#,
            r#"{"key":"problem","value":"{\"already\": \"json\"}"},"#,
            r#"{"key":"roster","value":["planner","critic"]},"#,
            r#"{"key":"count","value":{"base64":"BwAAAA==","type":"SH_INT64_T"}},"#,
            r#"{"key":{"base64":"//4=","type":"SH_UTF8_T"},"value":"20"}]}"#
        )
    );
    // Values come back exactly as stored: a string that looks like JSON
    // or a number stays that string.
    assert_eq!(snapshot::read(&text).unwrap(), snap);
    assert_eq!(seed::parse_file("s.json", &text).unwrap(), snap.entries);
    // A vector with a field that is not UTF-8 text has no place in it.
    assert_eq!(
        stored_vector(&[("SH_UTF8_T", b"a"), ("SH_INT64_T", b"b")]),
        None
    );
    assert!(snapshot::read(r#"{"format":1,"entries":[]}"#).is_err());
}

fn access() -> GroupAccess {
    let host = testing::host();
    let app = testing::app(
        r#"
[app]
id = "demo"
[objects.plan]
kind = "map"
[objects.notes]
kind = "map"
[objects.audit]
kind = "map"
[objects.secret]
kind = "map"
[[stage]]
name = "main"
groups = ["agent"]
[process.agent]
instances = 1
working_dir = "/"
exec = "/bin/agent"
reads = ["plan"]
writes = ["notes"]
[process.agent.control]
maps = { audit = "rw" }
"#,
        &host,
    );
    GroupAccess::of(&app, "agent").unwrap()
}

/// verifies: BB-3a; spec: §11.3
#[test]
fn the_guard_allows_what_the_group_declares_and_names_what_it_has() {
    let a = access();
    assert_eq!(a.on("plan"), (true, false));
    assert_eq!(a.on("notes"), (false, true));
    assert_eq!(a.on("audit"), (true, true));
    assert_eq!(a.on("secret"), (false, false));
    for op in [MapOp::Get, MapOp::Dump] {
        assert!(check(&a, "plan", op).is_ok());
        assert!(check(&a, "audit", op).is_ok());
    }
    for op in [MapOp::Add, MapOp::Put, MapOp::Update, MapOp::Delete] {
        assert!(check(&a, "notes", op).is_ok());
        assert!(check(&a, "audit", op).is_ok());
        assert_eq!(
            check(&a, "plan", op).unwrap_err().to_string(),
            "access denied: group agent has r on plan"
        );
    }
    assert_eq!(
        check(&a, "notes", MapOp::Get).unwrap_err().to_string(),
        "access denied: group agent has w on notes"
    );
    assert_eq!(
        check(&a, "secret", MapOp::Get),
        Err(Denied {
            group: "agent".into(),
            map: "secret".into(),
            has: "no access",
        })
    );
}

/// verifies: BB-3a, BB-10; spec: §11.3
#[test]
fn the_guard_applies_only_inside_the_target_application() {
    assert!(applies(Some("demo_41"), "demo_41", false));
    // An operator's shell, another application, or --no-guard.
    assert!(!applies(None, "demo_41", false));
    assert!(!applies(Some("other_7"), "demo_41", false));
    assert!(!applies(Some("demo_41"), "demo_41", true));
}

/// verifies: BB-5; spec: §11.4
#[test]
fn the_finish_condition_needs_every_slot_over_and_one_launched() {
    use SlotEnd::{Active, Exited, Failed, StoppedByCommand};
    assert_eq!(finished([(Exited, true), (Exited, true)]), Some(0));
    assert_eq!(finished([(Exited, true), (Failed, true)]), Some(2));
    assert_eq!(
        finished([(Exited, true), (StoppedByCommand, true)]),
        Some(0)
    );
    assert_eq!(finished([(Exited, true), (Active, true)]), None);
    // Nothing was ever launched: not finished, just not started.
    assert_eq!(finished([(StoppedByCommand, false)]), None);
    assert_eq!(finished([]), None);
}

fn seed_value() -> impl Strategy<Value = SeedValue> {
    prop_oneof![
        ".*".prop_map(SeedValue::Utf8),
        prop::collection::vec(".*", 0..4).prop_map(SeedValue::Vector),
        ("[A-Z_0-9]{1,12}", prop::collection::vec(any::<u8>(), 0..40))
            .prop_map(|(type_name, bytes)| SeedValue::Raw { type_name, bytes }),
    ]
}

fn seed_key() -> impl Strategy<Value = SeedValue> {
    seed_value().prop_filter("a key is not a vector", |v| {
        !matches!(v, SeedValue::Vector(_))
    })
}

fn json_value() -> impl Strategy<Value = serde_json::Value> {
    let leaf = prop_oneof![
        Just(serde_json::Value::Null),
        any::<bool>().prop_map(serde_json::Value::from),
        any::<i64>().prop_map(serde_json::Value::from),
        ".*".prop_map(serde_json::Value::from),
    ];
    leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(serde_json::Value::from),
            prop::collection::btree_map(".*", inner, 0..4)
                .prop_map(|m| serde_json::Value::Object(m.into_iter().collect())),
        ]
    })
}

proptest! {
    /// verifies: BB-2; spec: §11.2
    #[test]
    fn base64_round_trips(bytes in prop::collection::vec(any::<u8>(), 0..200)) {
        let text = base64_encode(&bytes);
        prop_assert_eq!(text.len() % 4, 0);
        prop_assert_eq!(base64_decode(&text), Some(bytes));
    }

    /// verifies: BB-2; spec: §11.2
    #[test]
    fn base64_decode_never_panics_and_accepts_only_canonical_text(text in "[A-Za-z0-9+/= ]{0,24}") {
        if let Some(bytes) = base64_decode(&text) {
            prop_assert_eq!(base64_encode(&bytes), text);
        }
    }

    /// A snapshot read back and written again is the same text, byte for
    /// byte, and holds the same entries.
    ///
    /// verifies: BB-2; spec: §11.2
    #[test]
    fn snapshots_round_trip_byte_for_byte(
        app in "[a-z][a-z0-9_]{0,8}",
        object in "[a-z][a-z0-9_]{0,8}",
        entries in prop::collection::vec((seed_key(), seed_value()), 0..8),
    ) {
        let snap = Snapshot { app, object, taken: "2026-12-17T10:00:00Z".into(), entries };
        let text = snapshot::write(&snap);
        prop_assert!(!text.contains('\n'));
        let back = snapshot::read(&text).unwrap();
        prop_assert_eq!(&back, &snap);
        prop_assert_eq!(snapshot::write(&back), text.clone());
        // And it seeds a map with exactly these entries.
        prop_assert_eq!(seed::parse_file("snap.json", &text).unwrap(), snap.entries);
    }

    /// Seeding is total on JSON, and what is stored as compact JSON
    /// parses back to the value it came from.
    ///
    /// verifies: BB-1; spec: §11.1
    #[test]
    fn seed_conversion_is_total_and_compact_json_is_faithful(v in json_value()) {
        let compact = compact_json(&v);
        prop_assert_eq!(&serde_json::from_str::<serde_json::Value>(&compact).unwrap(), &v);
        prop_assert!(!compact.contains('\n'));
        match convert(&v) {
            Ok(SeedValue::Utf8(s)) => match &v {
                serde_json::Value::String(text) => prop_assert_eq!(&s, text),
                serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
                    prop_assert_eq!(s, v.to_string());
                }
                _ => prop_assert_eq!(s, compact),
            },
            Ok(SeedValue::Vector(fields)) => {
                let arr = v.as_array().unwrap();
                prop_assert_eq!(fields.len(), arr.len());
                prop_assert!(arr.iter().all(serde_json::Value::is_string));
            }
            Ok(SeedValue::Raw { .. }) | Err(SeedError::Base64(_)) => {
                let o = v.as_object().unwrap();
                prop_assert!(o.len() == 2 && o.contains_key("base64") && o.contains_key("type"));
            }
            Err(e) => prop_assert!(false, "{e}"),
        }
    }
}
