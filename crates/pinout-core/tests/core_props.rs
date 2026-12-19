//! Property tests for the supervisor core (TESTING §6.1): the exit
//! decision table, backoff, the control-line grammar, and random event
//! sequences with every invariant checked after every event.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

mod common;

use std::collections::VecDeque;
use std::time::Duration;

use pinout_core::control::parse::{
    MAX_LINE, decode, encode_name, encode_value, parse, render, render_request,
};
use pinout_core::control::{Command, Qualifier, Request, Selector, Source};
use pinout_core::critical::below_min_ready;
use pinout_core::event::{CheckOutcome, Event, ExitStatus, LaunchFailure, Sig, Time};
use pinout_core::model::{LogLevel, RestartPolicy};
use pinout_core::plan::SupervisePlan;
use pinout_core::slot::restart::{
    AppPhase, ExitDecision, ExitFrom, ExitInput, FailureDecision, backoff_delay, count_failure,
    decide_exit,
};
use pinout_core::slot::{After, Intent};
use pinout_core::testing::{Harness, LaunchAnswer, StopAnswer};
use proptest::prelude::*;

// ------------------------------------------------- the exit decision (§7.6)

const PHASES: [AppPhase; 3] = [AppPhase::Starting, AppPhase::Running, AppPhase::Stopping];
const AFTERS: [After; 6] = [
    After::Stopped,
    After::Launch,
    After::Backoff,
    After::Shutdown,
    After::Expired,
    After::Delete,
];
const INTENTS: [Intent; 3] = [Intent::Run, Intent::StoppedByCommand, Intent::Removing];
const POLICIES: [RestartPolicy; 3] = [
    RestartPolicy::Always,
    RestartPolicy::OnFailure,
    RestartPolicy::Never,
];

fn all_inputs() -> Vec<ExitInput> {
    let mut froms = vec![ExitFrom::Start, ExitFrom::Ready];
    froms.extend(AFTERS.map(ExitFrom::Stopping));
    let mut out = Vec::new();
    for app in PHASES {
        for from in &froms {
            for intent in INTENTS {
                for policy in POLICIES {
                    for failure in [false, true] {
                        out.push(ExitInput {
                            app,
                            from: *from,
                            intent,
                            policy,
                            failure,
                        });
                    }
                }
            }
        }
    }
    out
}

/// The table of spec §7.6, written out row by row, first match wins.
fn table(i: &ExitInput) -> ExitDecision {
    use AppPhase::{Running, Starting, Stopping};
    use ExitDecision as D;
    use RestartPolicy::{Always, Never, OnFailure};
    match (i.from, i.app, i.intent, i.policy, i.failure) {
        // The exit pinout asked for.
        (ExitFrom::Stopping(After::Delete), ..) => D::Delete,
        (ExitFrom::Stopping(After::Stopped | After::Shutdown), ..) => D::Stopped,
        (ExitFrom::Stopping(After::Expired), Starting, ..) => D::AbortStartup,
        (ExitFrom::Stopping(_), Starting | Stopping, ..) => D::Stopped,
        (ExitFrom::Stopping(After::Launch), Running, ..) => D::Relaunch,
        (ExitFrom::Stopping(After::Backoff), Running, ..) => D::CountFailure,
        (ExitFrom::Stopping(After::Expired), Running, _, Never, _) => D::Failed,
        (ExitFrom::Stopping(After::Expired), Running, ..) => D::CountFailure,
        // An exit nobody asked for.
        (_, Starting, ..) => D::AbortStartup,
        (_, Stopping, ..) => D::Stopped,
        (_, Running, Intent::StoppedByCommand, ..) => D::Stopped,
        (_, Running, Intent::Removing, ..) => D::Delete,
        (_, Running, Intent::Run, Always, _) => D::CountFailure,
        (_, Running, Intent::Run, OnFailure, true) => D::CountFailure,
        (_, Running, Intent::Run, Never, true) => D::Failed,
        (_, Running, Intent::Run, OnFailure | Never, false) => D::Exited,
    }
}

/// verifies: S-2, S-2b, S-5, S-6, C-2b, C-3c, P-10c, BB-4; spec: §7.6
#[test]
fn the_exit_decision_matches_the_table_for_every_input() {
    let inputs = all_inputs();
    assert_eq!(inputs.len(), 3 * 8 * 3 * 3 * 2);
    for i in inputs {
        assert_eq!(decide_exit(i), table(&i), "{i:?}");
    }
}

/// verifies: ST-3, C-3c, C-2b, S-6; spec: §6.3, §7.6
#[test]
fn the_exit_decision_never_leads_to_a_launch_outside_running() {
    for i in all_inputs() {
        let d = decide_exit(i);
        let relaunches = matches!(d, ExitDecision::Relaunch | ExitDecision::CountFailure);
        if i.app != AppPhase::Running {
            assert!(!relaunches, "{i:?} -> {d:?}");
        }
        if i.intent == Intent::StoppedByCommand
            && matches!(i.from, ExitFrom::Start | ExitFrom::Ready)
        {
            assert!(!relaunches, "{i:?} -> {d:?}");
        }
        if d == ExitDecision::AbortStartup {
            assert_eq!(i.app, AppPhase::Starting);
        }
        // An exit while Starting either aborts startup or was asked for.
        if i.app == AppPhase::Starting && d != ExitDecision::AbortStartup {
            assert!(matches!(d, ExitDecision::Stopped | ExitDecision::Delete));
            assert!(matches!(i.from, ExitFrom::Stopping(_)));
        }
        if i.app == AppPhase::Starting && matches!(i.from, ExitFrom::Start | ExitFrom::Ready) {
            assert_eq!(d, ExitDecision::AbortStartup);
        }
    }
}

fn supervise(give_up_after: u32) -> SupervisePlan {
    SupervisePlan {
        backoff_initial: Duration::from_secs(1),
        backoff_max: Duration::from_secs(60),
        backoff_reset: Duration::from_secs(300),
        give_up_after,
        give_up_window: Duration::from_secs(600),
        grace_min: Duration::from_secs(5),
    }
}

/// verifies: S-4, S-4a; spec: §7.6
#[test]
fn the_default_backoff_sequence() {
    let sup = supervise(10);
    let mut h = VecDeque::new();
    let mut got = Vec::new();
    for _ in 0..10 {
        got.push(count_failure(&mut h, Time::ZERO, &sup));
    }
    let secs = |s| FailureDecision::Backoff(Duration::from_secs(s));
    assert_eq!(
        got,
        [
            secs(1),
            secs(2),
            secs(4),
            secs(8),
            secs(16),
            secs(32),
            secs(60),
            secs(60),
            secs(60),
            FailureDecision::GiveUp
        ]
    );
}

proptest! {
    /// verifies: S-4; spec: §7.6
    #[test]
    fn backoff_never_shrinks_and_never_exceeds_the_cap(
        k in 1u32..200, initial_ms in 1u64..100_000, max_ms in 1u64..10_000_000,
    ) {
        let initial = Duration::from_millis(initial_ms);
        let max = Duration::from_millis(max_ms);
        let d = backoff_delay(k, initial, max);
        prop_assert!(d <= max);
        prop_assert!(d >= backoff_delay(k - 1, initial, max).min(d));
        prop_assert!(backoff_delay(k + 1, initial, max) >= d);
        if k == 1 {
            prop_assert_eq!(d, initial.min(max));
        }
    }

    /// verifies: S-4a; spec: §7.6
    #[test]
    fn giving_up_needs_enough_failures_inside_the_window(
        gaps in prop::collection::vec(0u64..400, 1..40), give_up in 0u32..6,
    ) {
        let sup = supervise(give_up);
        let mut history = VecDeque::new();
        let mut now = Time::ZERO;
        let mut times: Vec<Time> = Vec::new();
        for gap in gaps {
            now = now.plus(Duration::from_secs(gap));
            times.push(now);
            let d = count_failure(&mut history, now, &sup);
            let inside = times
                .iter()
                .filter(|t| now.since(**t) <= sup.give_up_window)
                .count();
            let expect = give_up > 0 && inside >= give_up as usize;
            prop_assert_eq!(d == FailureDecision::GiveUp, expect, "{} inside", inside);
            if expect {
                break;
            }
        }
    }

    /// verifies: S-5a; spec: §7.6
    #[test]
    fn min_ready_trips_only_with_a_failure_and_too_few_ready(
        ready in 0u32..20, on_purpose in 0u32..20, failed in 0u32..20, min in 0u32..20,
    ) {
        let below = below_min_ready(ready, on_purpose, failed, min);
        if failed == 0 || ready + on_purpose >= min {
            prop_assert!(!below);
        } else {
            prop_assert!(below);
        }
    }
}

// --------------------------------------------------- the control line (§8.2)

fn name() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_]{0,7}"
}

/// Any name a config could use, and some it couldn't.
fn odd_name() -> impl Strategy<Value = String> {
    prop_oneof![name(), "[a-zA-Z_][ -~]{0,6}", "[a-z]\\PC{0,4}"]
}

fn value() -> impl Strategy<Value = String> {
    prop_oneof!["[ -~]{0,12}", "\\PC{0,8}", "[%@#= \t]{0,6}"]
}

fn selector() -> impl Strategy<Value = Selector> {
    let qualifier = prop_oneof![
        any::<u32>().prop_map(Qualifier::Pid),
        any::<u32>().prop_map(Qualifier::Index),
        (odd_name(), value()).prop_map(|(name, value)| Qualifier::Var { name, value }),
    ];
    prop_oneof![
        Just(Selector::All),
        (odd_name(), prop::option::of(qualifier))
            .prop_map(|(name, qualifier)| Selector::Group { name, qualifier }),
    ]
}

fn no_var(s: &Selector) -> bool {
    !matches!(
        s,
        Selector::Group {
            qualifier: Some(Qualifier::Var { .. }),
            ..
        }
    )
}

fn pairs() -> impl Strategy<Value = Vec<(String, String)>> {
    prop::collection::vec((odd_name(), value()), 0..3)
}

fn command() -> impl Strategy<Value = Command> {
    let level = prop::sample::select(vec![
        LogLevel::Debug,
        LogLevel::Info,
        LogLevel::Warning,
        LogLevel::Error,
        LogLevel::Critical,
    ]);
    prop_oneof![
        Just(Command::Shutdown),
        Just(Command::Status),
        prop::option::of(value().prop_filter("a reason is not empty", |v| !v.is_empty()))
            .prop_map(Command::Abort),
        selector().prop_map(Command::Stop),
        // `start g <digits>` means "start <count> new instances".
        selector()
            .prop_filter("start has no pid form", |s| !matches!(
                s,
                Selector::Group {
                    qualifier: Some(Qualifier::Pid(_)),
                    ..
                }
            ))
            .prop_map(Command::Start),
        selector().prop_map(Command::Restart),
        selector().prop_map(Command::TapOutput),
        (odd_name(), any::<u32>(), pairs()).prop_map(|(group, count, overrides)| {
            Command::StartNew {
                group,
                count,
                overrides,
            }
        }),
        (odd_name(), any::<u32>()).prop_map(|(group, n)| Command::Scale { group, n }),
        prop::option::of(odd_name()).prop_map(Command::Reload),
        any::<bool>().prop_map(|history| Command::Describe { history }),
        (level, prop::option::of(odd_name()))
            .prop_map(|(level, group)| Command::LogLevel { level, group }),
        // `set g a=b c=d`: a `name=value` after the group is a pair.
        (
            selector().prop_filter("set has no name=value qualifier", no_var),
            pairs()
        )
            .prop_filter("set needs a pair", |(_, p)| !p.is_empty())
            .prop_map(|(selector, pairs)| Command::Set { selector, pairs }),
        (odd_name(), any::<bool>())
            .prop_map(|(object, unordered)| Command::Tap { object, unordered }),
        (odd_name(), any::<bool>())
            .prop_map(|(object, unordered)| Command::Untap { object, unordered }),
        any::<u64>().prop_map(Command::UntapOutput),
        any::<u64>().prop_map(Command::Approve),
        any::<u64>().prop_map(Command::Deny),
        (
            odd_name(),
            prop::option::of(value().prop_filter("a path is not empty", |v| !v.is_empty()))
        )
            .prop_map(|(object, path)| Command::Snapshot { object, path }),
    ]
}

fn source() -> impl Strategy<Value = Source> {
    prop_oneof![
        Just(Source::Queue),
        any::<u32>().prop_map(Source::Cli),
        value()
            .prop_filter("not empty, and not the cli form", |v| {
                !v.is_empty()
                    && v.strip_prefix("cli:")
                        .is_none_or(|rest| rest.parse::<u32>().is_err())
            })
            .prop_map(Source::Other),
    ]
}

proptest! {
    /// verifies: C-1, C-1a, C-1b, C-2; spec: §8.2, §8.4, §8.5
    #[test]
    fn every_command_round_trips_through_its_control_line(c in command()) {
        let line = render(&c);
        prop_assume!(line.len() <= MAX_LINE);
        let req = parse(line.as_bytes(), &Source::Queue);
        prop_assert_eq!(req.command, Ok(c), "line: {:?}", line);
        prop_assert!(!line.contains('\n') && !line.contains('\0'));
    }

    /// verifies: C-1, C-1c; spec: §8.2
    #[test]
    fn the_envelope_round_trips(
        c in command(), id in prop::option::of(any::<u64>()),
        reply in prop::option::of(name()), source in source(),
    ) {
        let req = Request { id, reply, source, text: String::new(), command: Ok(c) };
        let line = render_request(&req).unwrap();
        prop_assume!(line.len() <= MAX_LINE);
        let back = parse(line.as_bytes(), &Source::Queue);
        prop_assert_eq!(back.id, req.id);
        prop_assert_eq!(&back.reply, &req.reply);
        prop_assert_eq!(&back.source, &req.source);
        prop_assert_eq!(&back.command, &req.command);
        prop_assert_eq!(&back.text, &line);
    }

    /// verifies: C-1a; spec: §8.2
    #[test]
    fn percent_encoding_round_trips(text in "\\PC{0,24}|[\\x00-\\x7f]{0,24}") {
        let v = encode_value(&text);
        prop_assert!(!v.bytes().any(|b| b <= b' ' || b == 0x7f));
        prop_assert_eq!(decode(&v).unwrap(), text.clone());
        let n = encode_name(&text);
        prop_assert!(!n.bytes().any(|b| b <= b' ' || matches!(b, b'=' | b'#' | b'@' | b'*')));
        prop_assert_eq!(decode(&n).unwrap(), text);
    }

    /// verifies: C-1, C-1c, NF-6; spec: §8.2
    #[test]
    fn any_bytes_parse_without_panicking(
        bytes in prop::collection::vec(any::<u8>(), 0..300), from_group in any::<bool>(),
    ) {
        let reader = if from_group { Source::Group("g".into()) } else { Source::Queue };
        let req = parse(&bytes, &reader);
        if std::str::from_utf8(&bytes).is_err() {
            prop_assert!(req.command.is_err());
        }
        // A reader on a group queue is never overridden by `@from`.
        if from_group {
            prop_assert_eq!(&req.source, &reader);
        }
        // Whatever parses renders to a line that parses to the same.
        if let Ok(c) = &req.command {
            let again = parse(render(c).as_bytes(), &Source::Queue);
            prop_assert_eq!(again.command.as_ref(), Ok(c));
        }
    }

    /// verifies: C-1, C-1c; spec: §8.2
    #[test]
    fn lines_made_of_grammar_pieces_parse_without_panicking(
        pieces in prop::collection::vec(prop_oneof![
            Just("stop"), Just("start"), Just("restart"), Just("scale"), Just("set"),
            Just("abort"), Just("loglevel"), Just("tap"), Just("snapshot"), Just("describe"),
            Just("@id=7"), Just("@reply=q"), Just("@from=cli:1"), Just("@x=1"), Just("*"),
            Just("g"), Just("#1"), Just("#"), Just("12"), Just("a=b"), Just("=b"), Just("a="),
            Just("%"), Just("%zz"), Just("%20"), Just("%ff"), Just("history"), Just("unordered"),
            Just("debug"), Just(" "), Just("\t"), Just("99999999999999999999999"),
        ], 0..8),
    ) {
        let line = pieces.join(" ");
        let req = parse(line.as_bytes(), &Source::Queue);
        if let Ok(c) = &req.command {
            let again = parse(render(c).as_bytes(), &Source::Queue);
            prop_assert_eq!(again.command.as_ref(), Ok(c), "line {:?}", line);
        }
    }
}

/// verifies: C-1, C-1c; spec: §8.2
#[test]
fn an_item_over_the_size_limit_is_rejected() {
    let mut line = b"abort ".to_vec();
    line.resize(MAX_LINE, b'x');
    assert!(parse(&line, &Source::Queue).command.is_ok());
    line.push(b'x');
    let req = parse(&line, &Source::Queue);
    assert!(req.command.unwrap_err().0.contains("4096"));
    assert!(parse(b"stop \xff", &Source::Queue).command.is_err());
    assert!(parse(b"", &Source::Queue).command.is_err());
    assert!(parse(b"   ", &Source::Queue).command.is_err());
}

// ------------------------------------------------ random event sequences

const CONFIGS: &[&str] = &[
    // Two stages, restart always, a critical group with min_ready.
    r#"
[app]
id = "p1"
[app.supervise]
give_up_after = 3
[[stage]]
name = "s0"
groups = ["a"]
[[stage]]
name = "s1"
groups = ["b", "c"]
[process.a]
instances = 1
working_dir = "/"
exec = "/bin/a"
[process.b]
instances = 3
working_dir = "/"
exec = "/bin/b"
critical = { min_ready = 1 }
max_instances = 5
[process.b.restart_seq]
batch = 2
[process.c]
instances = 1
working_dir = "/"
exec = "/bin/c"
restart = "on-failure"
"#,
    // One stage, a small parallelism limit, on-stop actions, max_runtime.
    r#"
[app]
id = "p2"
[app.control]
parallel = 2
stage_stop_timeout = "30s"
[app.supervise]
give_up_after = 2
give_up_window = "30s"
[objects]
q = {}
[[stage]]
name = "s0"
groups = ["a", "b"]
[process.a]
instances = 4
working_dir = "/"
exec = "/bin/a"
max_runtime = "40s"
[[process.a.on_stop]]
queue = "${q}"
fields = ["bye"]
[[process.a.on_ready]]
queue = "${q}"
fields = ["hi"]
[process.b]
instances = 2
working_dir = "/"
exec = "/bin/b"
restart = "never"
critical = true
[process.t]
tool = true
instances = 1
working_dir = "/"
exec = "/bin/t"
"#,
    // Three stages, a finish condition, a job.
    r#"
[app]
id = "p3"
finish = { groups = ["c"], when = "all-exited" }
[[stage]]
name = "s0"
groups = ["a"]
[[stage]]
name = "s1"
groups = ["b"]
[[stage]]
name = "s2"
groups = ["c"]
[process.a]
instances = 2
working_dir = "/"
exec = "/bin/a"
[process.b]
instances = 2
working_dir = "/"
exec = "/bin/b"
restart = "on-failure"
[process.c]
instances = 2
working_dir = "/"
exec = "/bin/c"
restart = "never"
[job.j]
interval = "7s"
working_dir = "/"
command = "j"
"#,
    // Managed writers of a queue that gets tapped, a managed group with
    // liveness and self-reported readiness, a tool with a control queue.
    r#"
[app]
id = "p4"
[app.supervise]
give_up_after = 4
[objects]
q = {}
[[stage]]
name = "s0"
groups = ["a", "b"]
[[stage]]
name = "s1"
groups = ["c"]
[process.a]
instances = 2
working_dir = "/"
exec = "/bin/a"
managed = true
settings = { out = "${q}", level = "info" }
writes = ["q"]
max_instances = 4
stop = [{ action = "request" }, { action = "terminate", wait = "2s" }, { action = "kill", wait = "5s" }]
[process.b]
instances = 1
working_dir = "/"
exec = "/bin/b"
managed = true
settings = { out = "${q}" }
writes = ["q"]
[process.b.ready]
notify = true
notify_timeout = "20s"
[process.b.liveness]
interval = "15s"
timeout = "5s"
[process.c]
instances = 1
working_dir = "/"
exec = "/bin/c"
reads = ["q"]
[process.t]
tool = true
working_dir = "/"
exec = "/bin/t"
control = { allow = ["status", "tap", "untap", "tap-output"] }
"#,
];

#[derive(Debug, Clone)]
enum Step {
    Command(String),
    Crash {
        group: usize,
        index: u32,
        clean: bool,
    },
    Advance(u64),
    Signal(Sig),
    ReadyFails(bool),
    ReadyDelay(u64),
    LaunchFails(u8),
    LaunchDelay(u64),
    StopDelay(u64),
    StopDetaches(bool),
    OnReadyFails(bool),
    Panic,
    /// Change the config file (each bit of the mask is one change to
    /// the original) and reload everything, or one group.
    Reload(u8, Option<&'static str>),
    LoadDelay(u64),
    /// A line on a managed channel, sent by nobody in particular.
    ManagedLine {
        group: usize,
        index: u32,
        text: String,
    },
    ManagedClosed {
        group: usize,
        index: u32,
    },
    /// How managed processes behave from now on: bit 0 no `ack`, bit 1
    /// no `pong`, bit 2 no `ready`, bits 3 and 4 choose the `hello`.
    ManagedAnswers(u8, u64),
    /// How long the runtime takes over a tee or an output tap.
    TapDelay(u64),
    /// An answer about a tap the runtime was not asked for, or gives twice.
    TapEvent(u8, u64),
    /// A command on the tool group's own control queue.
    FromTool(String),
}

/// A variant of a config: bit 0 changes group `a`, bit 1 gives `b` one
/// more instance, bit 2 adds a group `n` with an object of its own, bit 3
/// makes the file invalid.
fn variant(base: &str, mask: u8) -> String {
    let mut s = base.to_owned();
    if mask & 1 != 0 {
        s = s.replacen(
            "exec = \"/bin/a\"",
            "exec = \"/bin/a\"\nargs = \"changed\"",
            1,
        );
    }
    if mask & 2 != 0 {
        for n in 1..4 {
            let from = format!("[process.b]\ninstances = {n}\n");
            if s.contains(&from) {
                s = s.replacen(&from, &format!("[process.b]\ninstances = {}\n", n + 1), 1);
                break;
            }
        }
    }
    if mask & 4 != 0 {
        s = s.replacen("groups = [\"a\"", "groups = [\"n\", \"a\"", 1);
        s.push_str(
            "[objects.nq]\n[process.n]\ninstances = 2\nworking_dir = \"/\"\nexec = \"/bin/n\"\nreads = [\"nq\"]\n",
        );
    }
    if mask & 8 != 0 {
        s.push_str("[process.n2]\nexec = 7\n");
    }
    s
}

fn step() -> impl Strategy<Value = Step> {
    let group = prop::sample::select(vec!["a", "b", "c", "t", "*", "nosuch"]);
    let verb = prop::sample::select(vec!["stop", "start", "restart"]);
    let line = prop_oneof![
        6 => (verb.clone(), group.clone()).prop_map(|(v, g)| format!("{v} {g}")),
        6 => (verb, group.clone(), 0u32..6).prop_map(|(v, g, i)| format!("{v} {g} #{i}")),
        2 => (group.clone(), 0u32..7).prop_map(|(g, n)| format!("scale {g} {n}")),
        2 => (group, 1u32..3).prop_map(|(g, n)| format!("@reply=r start {g} {n}")),
        1 => Just("reload".to_owned()),
        4 => (prop::sample::select(vec!["tap", "untap"]), prop::sample::select(vec!["q", "q", "nq", "x"]), any::<bool>())
            .prop_map(|(v, o, u)| format!("@reply=r {v} {o}{}", if u { " unordered" } else { "" })),
        3 => (prop::sample::select(vec!["a", "a #0", "b", "c", "*"]), prop::sample::select(vec!["level=debug", "out=elsewhere", "level=a out=b", "nosuch=1"]))
            .prop_map(|(g, p)| format!("@reply=r set {g} {p}")),
        1 => prop::sample::select(vec!["a", "*", "c #0"]).prop_map(|g| format!("@reply=r tap-output {g}")),
        1 => (0u64..6).prop_map(|n| format!("@reply=r untap-output {n}")),
        1 => Just("@id=1 @reply=r status".to_owned()),
        1 => Just("shutdown".to_owned()),
        1 => Just("abort why".to_owned()),
    ];
    prop_oneof![
        8 => line.prop_map(Step::Command),
        8 => (0usize..4, 0u32..6, any::<bool>())
            .prop_map(|(group, index, clean)| Step::Crash { group, index, clean }),
        8 => prop_oneof![0u64..3, 0u64..50_000, 0u64..700_000].prop_map(Step::Advance),
        1 => prop::sample::select(vec![Sig::Term, Sig::Int, Sig::Hup]).prop_map(Step::Signal),
        2 => any::<bool>().prop_map(Step::ReadyFails),
        2 => (0u64..20_000).prop_map(Step::ReadyDelay),
        2 => (0u8..4).prop_map(Step::LaunchFails),
        2 => (0u64..5_000).prop_map(Step::LaunchDelay),
        2 => (0u64..30_000).prop_map(Step::StopDelay),
        1 => any::<bool>().prop_map(Step::StopDetaches),
        1 => any::<bool>().prop_map(Step::OnReadyFails),
        1 => Just(Step::Panic),
        6 => (0u8..16, prop::sample::select(vec![None, None, None, Some("a"), Some("b"), Some("n")]))
            .prop_map(|(mask, group)| Step::Reload(mask, group)),
        1 => (0u64..20_000).prop_map(Step::LoadDelay),
        6 => (0usize..4, 0u32..4, managed_text())
            .prop_map(|(group, index, text)| Step::ManagedLine { group, index, text }),
        1 => (0usize..4, 0u32..4).prop_map(|(group, index)| Step::ManagedClosed { group, index }),
        3 => (0u8..32, prop_oneof![Just(0u64), 0u64..3_000, 0u64..15_000])
            .prop_map(|(mask, delay)| Step::ManagedAnswers(mask, delay)),
        1 => (0u64..5_000).prop_map(Step::TapDelay),
        2 => (0u8..6, 0u64..5).prop_map(|(kind, id)| Step::TapEvent(kind, id)),
        1 => prop::sample::select(vec!["tap q", "untap q", "stop a", "shutdown", "status", "tap-output a"])
            .prop_map(|l| Step::FromTool(format!("@reply=r {l}"))),
    ]
}

/// What a managed process might say, sensible or not.
fn managed_text() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => (prop::sample::select(vec!["ack", "nack", "pong"]), 0u64..40)
            .prop_map(|(v, n)| format!("{v} {n}")),
        1 => (0u64..40).prop_map(|n| format!("nack {n} no")),
        1 => prop::sample::select(vec![
            "ready", "hello 1 ready hold ping stop", "hello 1", "hello 0", "hello 9 hold",
            "status busy", "metric n=1 m=2.5", "metric n=", "frobnicate", "", "ack", "stop",
            "settings-end", "hold 1",
        ]).prop_map(str::to_owned),
        1 => "\\PC{0,20}",
    ]
}

fn apply(h: &mut Harness, base: &str, step: &Step) {
    let ms = Duration::from_millis;
    match step {
        Step::Command(line) => h.command(line),
        Step::Crash {
            group,
            index,
            clean,
        } => {
            let group = ["a", "b", "c", "t"][*group];
            if h.can_crash(group, *index) {
                let status = if *clean {
                    ExitStatus::Code(0)
                } else {
                    ExitStatus::Signal {
                        signal: 11,
                        core: false,
                    }
                };
                h.crash(group, *index, status);
            }
        }
        Step::Advance(d) => h.advance(ms(*d)),
        Step::Signal(s) => h.signal(*s),
        Step::ReadyFails(fails) => {
            let d = h.respond.ready.as_ref().map_or(Duration::ZERO, |r| r.0);
            let outcome = if *fails {
                CheckOutcome::Failed("no".into())
            } else {
                CheckOutcome::Ok
            };
            h.respond.ready = Some((d, outcome));
        }
        Step::ReadyDelay(d) => {
            if let Some(r) = h.respond.ready.as_mut() {
                r.0 = ms(*d);
            }
        }
        Step::LaunchFails(kind) => {
            let d = h.respond.launch.as_ref().map_or(Duration::ZERO, |r| r.0);
            let answer = match kind {
                0 => LaunchAnswer::Fail(LaunchFailure::PreCheck("no".into())),
                1 => LaunchAnswer::Fail(LaunchFailure::Spawn("no".into())),
                _ => LaunchAnswer::Spawn,
            };
            h.respond.launch = Some((d, answer));
        }
        Step::LaunchDelay(d) => {
            if let Some(r) = h.respond.launch.as_mut() {
                r.0 = ms(*d);
            }
        }
        Step::StopDelay(d) => {
            if let Some(r) = h.respond.stop.as_mut() {
                r.0 = ms(*d);
            }
        }
        Step::StopDetaches(yes) => {
            let d = h.respond.stop.as_ref().map_or(Duration::ZERO, |r| r.0);
            let answer = if *yes {
                StopAnswer::Detach
            } else {
                StopAnswer::Exit(ExitStatus::Code(0))
            };
            h.respond.stop = Some((d, answer));
        }
        Step::OnReadyFails(yes) => {
            if let Some(r) = h.respond.on_ready.as_mut() {
                r.1.failed = u32::from(*yes);
                r.1.required_failed = *yes;
            }
        }
        Step::Panic => h.event(Event::TaskPanicked("task".into())),
        Step::Reload(mask, group) => {
            h.config = variant(base, *mask);
            match group {
                Some(g) => h.command(&format!("@reply=r reload {g}")),
                None => h.command("@reply=r reload"),
            }
        }
        Step::LoadDelay(d) => h.respond.load = Some(ms(*d)),
        Step::ManagedLine { group, index, text } => {
            let group = ["a", "b", "c", "t"][*group];
            if h.core.slot_view(group, *index).is_some() {
                let slot = h.slot(group, *index);
                h.event(Event::ManagedLine(slot, text.clone()));
            }
        }
        Step::ManagedClosed { group, index } => {
            let group = ["a", "b", "c", "t"][*group];
            if h.core.slot_view(group, *index).is_some() {
                let slot = h.slot(group, *index);
                h.event(Event::ManagedClosed(slot));
            }
        }
        Step::ManagedAnswers(mask, delay) => {
            let m = &mut h.respond.managed;
            m.ack = mask & 1 == 0;
            m.pong = mask & 2 == 0;
            m.ready = mask & 4 == 0;
            m.hello = match mask >> 3 {
                0 | 1 => Some("hello 1 ready hold ping stop".to_owned()),
                2 => Some("hello 1 ready ping".to_owned()),
                _ => None,
            };
            m.delay = ms(*delay);
        }
        Step::TapDelay(d) => h.respond.tap = Some(ms(*d)),
        Step::TapEvent(kind, id) => {
            let tap = *id;
            h.event(match kind {
                0 => Event::TapStarted {
                    tap,
                    result: Ok(()),
                },
                1 => Event::TapStarted {
                    tap,
                    result: Err("no".to_owned()),
                },
                2 => Event::TapDrained { tap },
                3 => Event::TapStopped { tap },
                4 => Event::TeeDrops { tap, dropped: 3 },
                _ => Event::OutputTapStarted {
                    tap,
                    result: Err("no".to_owned()),
                },
            });
        }
        Step::FromTool(line) => {
            let req = parse(line.as_bytes(), &Source::Group("t".to_owned()));
            h.event(Event::Command(req));
        }
    }
}

/// 512 runs by default; `PINOUT_CORE_CASES` raises it for a soak.
fn cases() -> u32 {
    std::env::var("PINOUT_CORE_CASES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(512)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(), ..ProptestConfig::default() })]

    /// Whatever happens, every invariant of the model holds after every
    /// event (the harness checks them), nothing panics, and a shutdown
    /// always completes.
    ///
    /// With managed groups, the same goes for whatever a managed process
    /// says or fails to say, and for every invariant of `spec/tap.qnt`
    /// from the first tap on.
    ///
    /// verifies: ST-3, SO-4, P-10c, S-4a, S-5, S-6, C-2b, C-3, C-3a, C-3b, C-3c, C-7, C-7d, C-7g, C-7h, NF-6, MP-2, MP-4, MP-5, MP-8, MP-9, MP-9b, MP-9c, I-4, I-6; spec: §6, §7.6, §8.6, §9, §10
    #[test]
    fn random_events_keep_every_invariant_and_shutdown_completes(
        config in 0usize..CONFIGS.len(),
        early in prop::collection::vec(step(), 0..4),
        steps in prop::collection::vec(step(), 0..60),
    ) {
        let mut h = Harness::new(CONFIGS[config]);
        // Some runs take their first knocks before startup has finished.
        h.respond.ready = Some((Duration::from_secs(2), CheckOutcome::Ok));
        h.start();
        for s in &early {
            apply(&mut h, CONFIGS[config], s);
        }
        h.advance(Duration::from_secs(5));
        for s in &steps {
            apply(&mut h, CONFIGS[config], s);
        }
        documents_match_their_schemas(&h)?;
        // Liveness: from here, with a cooperative world, a shutdown ends.
        h.respond = pinout_core::testing::Responders::default();
        h.command("shutdown");
        h.advance(Duration::from_millis(1500));
        documents_match_their_schemas(&h)?;
        h.advance(Duration::from_secs(4000));
        prop_assert!(
            h.exit_code().is_some(),
            "shutdown did not complete: {:#?}",
            h.core.abstract_state()
        );
        prop_assert_eq!(h.core.display(), pinout_core::event::AppDisplay::Exited);
        // Every process that was spawned has been seen to exit, or was
        // reported unkillable.
        for v in h.core.slots() {
            prop_assert!(
                v.state.is_down() || v.state == pinout_core::slot::SlotState::Detached,
                "{:?}", v
            );
        }
        // One exit, and nothing launched after shutdown began.
        let fx = h.effects();
        prop_assert_eq!(fx.iter().filter(|e| matches!(e, pinout_core::Effect::Exit(_))).count(), 1);
        let stopping = fx.iter().position(|e| matches!(
            e, pinout_core::Effect::AppState(pinout_core::event::AppDisplay::Stopping)
        ));
        if let Some(at) = stopping {
            let late = fx[at..]
                .iter()
                .any(|e| matches!(e, pinout_core::Effect::Launch { .. }));
            prop_assert!(!late, "a launch after shutdown began");
        }
    }
}

/// The status and describe documents, wherever the run is, are valid
/// against the strict form of their schemas (spec §12.5): every state,
/// phase and member they show is one the schemas list.
fn documents_match_their_schemas(h: &Harness) -> Result<(), TestCaseError> {
    use pinout_core::docschema::Document;
    use pinout_core::status::RuntimeInput;
    let input = RuntimeInput::default();
    for (kind, doc) in [
        (Document::Status, h.core.status(h.now(), 1, &input)),
        (
            Document::Describe,
            h.core.describe(h.now(), 1, true, &input),
        ),
    ] {
        let errors = common::document_errors(kind, &doc.to_json());
        prop_assert!(errors.is_empty(), "{} document: {errors:#?}", kind.name());
    }
    Ok(())
}

/// verifies: MP-9, MP-9a; spec: §10.7
///
/// Found by the property above in CI: a writer's channel closes while its
/// queue is tapped (the process lives on, unmanaged), then the queue is
/// untapped. The writer cannot be told to go back, and must not be left
/// writing to a tap queue nobody reads.
#[test]
fn untap_after_a_writer_s_channel_closed_strands_nothing() {
    let config = CONFIGS[3];
    let mut h = Harness::new(config);
    h.respond.ready = Some((Duration::from_secs(2), CheckOutcome::Ok));
    h.start();
    apply(&mut h, config, &Step::StopDelay(2));
    h.advance(Duration::from_secs(5));
    for s in [
        Step::FromTool("@reply=r tap q".to_owned()),
        Step::ManagedClosed { group: 0, index: 0 },
        Step::Command("@reply=r untap q".to_owned()),
    ] {
        apply(&mut h, config, &s);
    }
    h.respond = pinout_core::testing::Responders::default();
    h.command("shutdown");
    h.advance(Duration::from_secs(4000));
    assert!(h.exit_code().is_some());
}

/// verifies: MP-9; spec: §10.7
///
/// A writer's channel closed before the tap: no tap controlled it then,
/// so it was left running unmanaged. A tap cannot complete while such a
/// writer runs (it could not be pointed anywhere), so the tap restarts
/// it, and completes.
#[test]
fn tap_after_a_writer_s_channel_closed_restarts_it_and_completes() {
    let config = CONFIGS[3];
    let mut h = Harness::new(config);
    h.respond.ready = Some((Duration::from_secs(2), CheckOutcome::Ok));
    h.start();
    h.advance(Duration::from_secs(5));
    apply(&mut h, config, &Step::ManagedClosed { group: 0, index: 0 });
    h.advance(Duration::from_secs(5));
    apply(&mut h, config, &Step::FromTool("@reply=r tap q".to_owned()));
    h.advance(Duration::from_secs(30));
    let phase = h.core.abstract_tap("q").map(|t| t.phase);
    assert_eq!(phase, Some("tapped"), "{:#?}", h.core.abstract_state());
}

/// verifies: MP-9, MP-9a; spec: §10.7
///
/// Found by the property above: during a tap, a writer's process survives
/// SIGKILL and is left detached, then the queue is untapped. Such a
/// process never runs its own code again (the kill is pending), so it
/// writes nothing more, and the untap need not wait for it. The test
/// environment once let it go on writing.
#[test]
fn untap_with_a_detached_writer_ends_clean() {
    let config = CONFIGS[3];
    let mut h = Harness::new(config);
    h.respond.ready = Some((Duration::from_secs(2), CheckOutcome::Ok));
    h.start();
    h.advance(Duration::from_secs(5));
    for s in [
        Step::Reload(1, None),
        Step::FromTool("@reply=r tap q".to_owned()),
        Step::StopDetaches(true),
        Step::Command("@reply=r start a 1".to_owned()),
        Step::Advance(2000),
        Step::Command("@reply=r untap q".to_owned()),
    ] {
        apply(&mut h, config, &s);
    }
    h.respond = pinout_core::testing::Responders::default();
    h.command("shutdown");
    h.advance(Duration::from_secs(4000));
    assert!(h.exit_code().is_some());
}
