//! Property tests for the line grammar of the managed channel
//! (spec §10.1, §10.2): both directions parse and render without loss,
//! nothing panics, and the limits hold.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

use pinout_core::managed::proto::{Caps, In, MAX_LINE, Out, VERSION, is_field, is_text, negotiate};
use proptest::prelude::*;

fn field() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_.:/${}-]{1,12}"
}

/// Free text as a message carries it: anything on one line. A value
/// starts where the separating space ends, so it does not begin with one.
fn text() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        "[!-~][ -~]{0,40}",
        "\\PC{0,20}".prop_filter("one line, no leading space", |s| {
            is_text(s) && !s.starts_with(' ')
        }),
    ]
}

fn caps() -> impl Strategy<Value = Caps> {
    (any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()).prop_map(
        |(ready, hold, ping, stop)| Caps {
            ready,
            hold,
            ping,
            stop,
        },
    )
}

fn incoming() -> impl Strategy<Value = In> {
    prop_oneof![
        (any::<u32>(), caps()).prop_map(|(version, caps)| In::Hello { version, caps }),
        Just(In::Ready),
        any::<u64>().prop_map(In::Ack),
        (any::<u64>(), text()).prop_map(|(id, reason)| In::Nack { id, reason }),
        any::<u64>().prop_map(In::Pong),
        text().prop_map(In::Status),
        prop::collection::vec((field(), -1.0e12f64..1.0e12), 1..5).prop_map(In::Metric),
    ]
}

fn outgoing() -> impl Strategy<Value = Out> {
    prop_oneof![
        any::<u32>().prop_map(Out::Welcome),
        text().prop_map(Out::Reject),
        (field(), text()).prop_map(|(name, value)| Out::Setting { name, value }),
        Just(Out::SettingsEnd),
        (any::<u64>(), field(), text()).prop_map(|(id, name, value)| Out::Set { id, name, value }),
        any::<u64>().prop_map(Out::Hold),
        any::<u64>().prop_map(Out::Release),
        any::<u64>().prop_map(Out::Ping),
        Just(Out::Stop),
    ]
}

/// Lines made of the grammar's pieces: far likelier to reach the deep
/// branches than random text.
fn pieces() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            Just("hello"),
            Just("welcome"),
            Just("reject"),
            Just("setting"),
            Just("settings-end"),
            Just("ready"),
            Just("set"),
            Just("ack"),
            Just("nack"),
            Just("hold"),
            Just("release"),
            Just("ping"),
            Just("pong"),
            Just("stop"),
            Just("status"),
            Just("metric"),
            Just("idle"),
            Just("1"),
            Just("0"),
            Just("7"),
            Just("-1"),
            Just("+1"),
            Just("18446744073709551616"),
            Just("a=1"),
            Just("a=x"),
            Just("=1"),
            Just("a="),
            Just("a=NaN"),
            Just("a=inf"),
            Just("a=1e999"),
            Just("x"),
            Just(""),
            Just("\t"),
            Just("ready hold ping stop"),
            Just("é"),
        ],
        0..7,
    )
    .prop_map(|p| p.join(" "))
}

proptest! {
    /// verifies: MP-2; spec: §10.1, §10.2
    #[test]
    fn every_message_from_a_process_survives_render_and_parse(m in incoming()) {
        let line = m.render();
        prop_assert!(!line.contains('\n'));
        prop_assert_eq!(In::parse(&line), m);
    }

    /// verifies: MP-2, MP-3; spec: §10.1, §10.2
    #[test]
    fn every_message_to_a_process_survives_render_and_parse(m in outgoing()) {
        let line = m.line().unwrap();
        prop_assert_eq!(&line, &m.render());
        prop_assert!(line.len() <= MAX_LINE);
        prop_assert_eq!(Out::parse(&line), m);
    }

    /// verifies: MP-2, NF-6; spec: §10.2
    #[test]
    fn any_line_parses_without_panicking_and_what_it_means_is_stable(
        line in prop_oneof![pieces(), "\\PC{0,60}", any::<String>()],
    ) {
        let i = In::parse(&line);
        if !matches!(i, In::Unknown(_) | In::Malformed { .. }) {
            prop_assert_eq!(In::parse(&i.render()), i);
        }
        let o = Out::parse(&line);
        if !matches!(o, Out::Unknown(_) | Out::Malformed { .. }) {
            prop_assert_eq!(Out::parse(&o.render()), o.clone());
            // What parses can be sent again, unless it holds a line break.
            if is_text(&line) {
                prop_assert_eq!(Out::parse(&o.line().unwrap()), o);
            }
        }
    }

    /// verifies: MP-2; spec: §10.2
    #[test]
    fn an_unknown_verb_is_unknown_in_both_directions(verb in "[a-z]{1,10}", rest in text()) {
        let known_in = ["hello", "ready", "ack", "nack", "pong", "status", "metric"];
        let known_out = [
            "welcome", "reject", "setting", "settings-end", "set", "hold", "release", "ping",
            "stop",
        ];
        let line = format!("{verb} {rest}");
        if !known_in.contains(&verb.as_str()) {
            prop_assert_eq!(In::parse(&line), In::Unknown(verb.clone()));
        }
        if !known_out.contains(&verb.as_str()) {
            prop_assert_eq!(Out::parse(&line), Out::Unknown(verb));
        }
    }

    /// verifies: MP-2; spec: §10.1
    #[test]
    fn a_line_over_the_limit_is_malformed_and_is_never_sent(
        extra in 1usize..2000, name in field(), id in any::<u64>(),
    ) {
        let long = "x".repeat(MAX_LINE + extra);
        prop_assert!(
            matches!(In::parse(&format!("status {long}")), In::Malformed { .. }),
            "too long to read"
        );
        let out = Out::parse(&format!("reject {long}"));
        prop_assert!(matches!(out, Out::Malformed { .. }), "too long to read");
        let set = Out::Set { id, name: name.clone(), value: long.clone() };
        prop_assert!(set.line().is_err(), "too long to send");
        let setting = Out::Setting { name, value: long.clone() };
        prop_assert!(setting.line().is_err(), "too long to send");
        prop_assert!(Out::Reject(long).line().is_err());
    }

    /// verifies: MP-3; spec: §10.1
    #[test]
    fn a_message_that_would_break_the_framing_is_never_sent(
        name in "\\PC{0,8}", value in "\\PC{0,8}[\r\n]\\PC{0,8}", id in any::<u64>(),
    ) {
        let set = Out::Set { id, name: name.clone(), value: value.clone() };
        prop_assert!(set.line().is_err(), "a line break in a value");
        prop_assert!(Out::Reject(value).line().is_err());
        let sent = Out::Setting { name: name.clone(), value: "v".to_owned() }.line();
        prop_assert_eq!(sent.is_ok(), is_field(&name));
    }

    /// verifies: MP-2; spec: §10.2
    #[test]
    fn the_version_is_the_lower_of_the_two_or_none(theirs in any::<u32>()) {
        match negotiate(theirs) {
            None => prop_assert_eq!(theirs, 0),
            Some(v) => {
                prop_assert!(v >= 1 && v <= VERSION && v <= theirs);
                prop_assert!(v == VERSION || v == theirs);
            }
        }
    }

    /// verifies: MP-2; spec: §10.2
    #[test]
    fn capabilities_come_in_any_order_and_unknown_ones_are_ignored(
        c in caps(), junk in prop::collection::vec("[a-z]{1,6}", 0..4), seed in any::<u64>(),
    ) {
        let known = ["ready", "hold", "ping", "stop"];
        let mut words: Vec<String> = known
            .iter()
            .zip([c.ready, c.hold, c.ping, c.stop])
            .filter(|(_, on)| *on)
            .map(|(w, _)| (*w).to_owned())
            .collect();
        words.extend(junk.into_iter().filter(|j| !known.contains(&j.as_str())));
        // A cheap shuffle.
        let n = words.len().max(1);
        words.rotate_left(usize::try_from(seed % n as u64).unwrap());
        let line = format!("hello 1 {}", words.join(" "));
        prop_assert_eq!(In::parse(line.trim_end()), In::Hello { version: 1, caps: c });
    }
}
