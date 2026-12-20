//! Property tests (TESTING §6.1): templates, expressions, units, draws,
//! levels, and "never panics" for the whole of validation.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

mod common;

use std::collections::HashSet;
use std::time::Duration;

use common::{Session, cfg, check, host};
use indexmap::IndexMap;
use pinout_core::model::{DefSite, GroupId};
use pinout_core::plan::{LaunchOptions, launch_plan, new_slot};
use pinout_core::units::{parse_duration, parse_size, print_duration, print_size};
use pinout_core::vars::draws::Draws;
use pinout_core::vars::eval::{Evaluator, Mode};
use pinout_core::vars::expr::{ArithError, Expr, Func, Op};
use pinout_core::vars::scope::Scopes;
use pinout_core::vars::template::{RefPath, Template};
use proptest::prelude::*;

// ----- templates -----

/// Template text built from the pieces of the grammar, valid or not.
fn template_text() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        "[a-z /.:=-]{0,6}",
        Just("$".to_owned()),
        Just("$$".to_owned()),
        Just("${".to_owned()),
        Just("}".to_owned()),
        Just("${a}".to_owned()),
        Just("${b.k}".to_owned()),
        Just("${l[1]}".to_owned()),
        Just("${l.length}".to_owned()),
        Just("${pinout.env.X|d f}".to_owned()),
        Just("${s}".to_owned()),
        Just("|".to_owned()),
        Just("[".to_owned()),
    ];
    prop::collection::vec(piece, 0..8).prop_map(|v| v.concat())
}

proptest! {
    /// verifies: CFG-3, NF-8; spec: §4.6
    #[test]
    fn template_parse_never_panics(text in ".{0,64}") {
        let _ = Template::parse(&text);
    }

    /// verifies: CFG-3; spec: §4.6
    #[test]
    fn template_print_parse_round_trip(text in template_text()) {
        if let Ok(t) = Template::parse(&text) {
            let printed = t.to_string();
            let again = Template::parse(&printed).unwrap();
            prop_assert_eq!(&again, &t);
            prop_assert_eq!(again.to_string(), printed);
        }
    }

    /// verifies: CFG-3; spec: §4.6
    #[test]
    fn a_template_of_literals_renders_to_itself(text in "[a-zA-Z0-9 $/.:{}|=-]{0,40}") {
        prop_assume!(!text.contains("${"));
        let t = Template::parse(&text).unwrap();
        // `$$` gives `$`; every other `$` passes through.
        let mut expected = String::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            expected.push(c);
            if c == '$' && chars.peek() == Some(&'$') {
                chars.next();
            }
        }
        prop_assert_eq!(t.as_literal(), Some(expected.as_str()));
    }

    /// verifies: CFG-3, NS-4, P-11d; spec: §4.6
    #[test]
    fn rendering_is_deterministic_and_secret_iff_an_input_is(text in template_text()) {
        let Ok(t) = Template::parse(&text) else { return Ok(()) };
        let config = cfg(&[(
            "REST",
            "[vars]\na = \"A\"\nb = { k = 1 }\nl = [1, 2]\ns = { literal = \"hidden\", secret = true }",
        )]);
        let o = check(&config, &[], &host());
        let app = o.app.unwrap();
        let h = host();
        let render = || {
            let mut scopes = Scopes::new(&app);
            let draws = Draws::new();
            let mut ev = Evaluator::new(&app, &mut scopes, &draws, &h, Mode::Real);
            let at = ev.scopes().global();
            ev.render(&t, at)
        };
        let first = render();
        prop_assert_eq!(&first, &render());
        if let Ok(r) = first {
            let uses_secret = t.refs().any(|r| r.path.root == "s" || r.path.is_env());
            prop_assert_eq!(r.secret, uses_secret);
            prop_assert!(!r.unknown);
        }
    }
}

// ----- expressions -----

fn expr_tree() -> impl Strategy<Value = Expr> {
    let leaf = prop_oneof![
        (0i64..=i64::MAX).prop_map(Expr::Int),
        (0i64..10).prop_map(Expr::Int),
        prop_oneof![Just("a"), Just("b"), Just("c")].prop_map(|n| Expr::Ref(RefPath::name(n))),
    ];
    leaf.prop_recursive(5, 48, 2, |inner| {
        prop_oneof![
            inner.clone().prop_map(|e| Expr::Neg(Box::new(e))),
            (
                prop_oneof![
                    Just(Op::Add),
                    Just(Op::Sub),
                    Just(Op::Mul),
                    Just(Op::Div),
                    Just(Op::Rem)
                ],
                inner.clone(),
                inner.clone()
            )
                .prop_map(|(op, a, b)| Expr::Bin(op, Box::new(a), Box::new(b))),
            (
                prop_oneof![Just(Func::Min), Just(Func::Max)],
                inner.clone(),
                inner
            )
                .prop_map(|(f, a, b)| Expr::Call(f, Box::new(a), Box::new(b))),
        ]
    })
}

/// The reference: the same arithmetic on `i128`, with every intermediate
/// result required to fit in `i64`.
fn reference(e: &Expr, vars: &[i64; 3]) -> Result<i64, ArithError> {
    let fit = |v: i128| i64::try_from(v).map_err(|_| ArithError::Overflow);
    Ok(match e {
        Expr::Int(i) => *i,
        Expr::Ref(p) => vars[usize::from(p.root.as_bytes()[0] - b'a')],
        Expr::Neg(e) => fit(-i128::from(reference(e, vars)?))?,
        Expr::Bin(op, a, b) => {
            let (x, y) = (
                i128::from(reference(a, vars)?),
                i128::from(reference(b, vars)?),
            );
            match op {
                Op::Add => fit(x + y)?,
                Op::Sub => fit(x - y)?,
                Op::Mul => fit(x * y)?,
                Op::Div | Op::Rem if y == 0 => return Err(ArithError::DivisionByZero),
                Op::Div => fit(x / y)?,
                // i64::MIN % -1 overflows in two's complement, like the division.
                Op::Rem => fit(x / y).map(|_| ())?.pipe(|()| fit(x % y))?,
            }
        }
        Expr::Call(f, a, b) => {
            let (x, y) = (reference(a, vars)?, reference(b, vars)?);
            match f {
                Func::Min => x.min(y),
                Func::Max => x.max(y),
            }
        }
    })
}

trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl Pipe for () {}

fn interesting() -> impl Strategy<Value = i64> {
    prop_oneof![
        any::<i64>(),
        -3i64..=3,
        Just(i64::MIN),
        Just(i64::MAX),
        Just(i64::MIN + 1),
    ]
}

proptest! {
    /// verifies: NS-2b, NS-2c; spec: §4.7
    #[test]
    fn expr_parse_never_panics(text in "[0-9a-z${}()+*/%, .-]{0,48}") {
        let _ = Expr::parse(&text);
    }

    /// verifies: NS-2b, NS-2c; spec: §4.7
    #[test]
    fn expr_print_parse_round_trip(e in expr_tree()) {
        prop_assert_eq!(Expr::parse(&e.to_string()).unwrap(), e);
    }

    /// verifies: NS-2b, NS-2c; spec: §4.7
    #[test]
    fn expr_evaluation_agrees_with_the_reference(
        e in expr_tree(),
        vars in [interesting(), interesting(), interesting()],
    ) {
        let got = e.eval::<ArithError>(&mut |p| Ok(vars[usize::from(p.root.as_bytes()[0] - b'a')]));
        prop_assert_eq!(got, reference(&e, &vars), "{}", e);
    }
}

// ----- units -----

proptest! {
    /// verifies: CFG-3b; spec: §3.1
    #[test]
    fn durations_round_trip_and_keep_their_order(a in 0u64..=u64::from(u32::MAX), b in 0u64..=u64::from(u32::MAX)) {
        let (da, db) = (Duration::from_millis(a), Duration::from_millis(b));
        prop_assert_eq!(parse_duration(&print_duration(da)).unwrap(), da);
        prop_assert_eq!(
            parse_duration(&print_duration(da)).unwrap().cmp(&parse_duration(&print_duration(db)).unwrap()),
            a.cmp(&b)
        );
    }

    /// verifies: CFG-3b; spec: §3.1
    #[test]
    fn sizes_round_trip(n in any::<u64>(), shift in 0u32..40) {
        for v in [n, n >> shift << shift.min(30)] {
            prop_assert_eq!(parse_size(&print_size(v)).unwrap(), v);
        }
    }

    /// verifies: CFG-3b; spec: §3.1
    #[test]
    fn unit_parsers_never_panic(text in ".{0,24}") {
        let _ = parse_duration(&text);
        let _ = parse_size(&text);
    }
}

// ----- variables -----

#[derive(Debug, Clone)]
enum SlotOp {
    Create(u8),
    Delete(u8, usize),
    Restart(u8, usize),
}

fn slot_ops() -> impl Strategy<Value = Vec<SlotOp>> {
    prop::collection::vec(
        prop_oneof![
            3 => (0u8..2).prop_map(SlotOp::Create),
            1 => (0u8..2, any::<usize>()).prop_map(|(g, i)| SlotOp::Delete(g, i)),
            2 => (0u8..2, any::<usize>()).prop_map(|(g, i)| SlotOp::Restart(g, i)),
        ],
        1..40,
    )
}

const TWO_GROUPS: &str = r#"
[app]
id = "demo"
[vars]
port = { counter = { start = 1000, step = 3 } }
[[stage]]
name = "s"
groups = ["a", "b"]
[process.a]
instances = 0
working_dir = "/"
exec = "/x"
args = "${port} ${id}"
vars = { id = { counter = { start = 1 } } }
[process.b]
instances = 0
working_dir = "/"
exec = "/x"
args = "${port} ${id}"
vars = { id = { counter = { start = -5, step = -2 } } }
"#;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases(64)))]

    /// verifies: NS-3b, P-9c, S-9, CFG-10; spec: §4.4
    #[test]
    fn counters_never_repeat_and_pins_survive_restarts(ops in slot_ops()) {
        let mut s = Session::new(TWO_GROUPS, &[], host());
        // Validation ran a dry run first: it must have consumed nothing.
        prop_assert_eq!(s.draws.peek_counter(&(DefSite::Global, "port".to_owned())), None);
        let mut live: [Vec<(pinout_core::vars::scope::ScopeId, Vec<String>)>; 2] = [vec![], vec![]];
        let mut next_index = [0u32; 2];
        let mut ports = HashSet::new();
        let mut ids = [HashSet::new(), HashSet::new()];
        let argv = |plan: pinout_core::plan::LaunchPlan| -> Vec<String> {
            plan.argv.into_iter().map(|w| w.text).collect()
        };
        for op in ops {
            match op {
                SlotOp::Create(g) => {
                    let gi = usize::from(g);
                    let index = next_index[gi];
                    next_index[gi] += 1;
                    let (scope, words) = s.with(|c| {
                        let scope = new_slot(c, GroupId(u32::from(g)), index, IndexMap::new()).unwrap();
                        (scope, argv(launch_plan(c, scope, LaunchOptions::default()).unwrap()))
                    });
                    prop_assert!(ports.insert(words[1].clone()), "port {} handed out twice", words[1]);
                    prop_assert!(ids[gi].insert(words[2].clone()), "id {} handed out twice", words[2]);
                    live[gi].push((scope, words));
                }
                SlotOp::Delete(g, i) => {
                    let slots = &mut live[usize::from(g)];
                    if !slots.is_empty() {
                        let (scope, _) = slots.remove(i % slots.len());
                        s.scopes.remove_instance(scope);
                    }
                }
                SlotOp::Restart(g, i) => {
                    let slots = &live[usize::from(g)];
                    if !slots.is_empty() {
                        let (scope, words) = slots[i % slots.len()].clone();
                        let again = s.with(|c| argv(launch_plan(c, scope, LaunchOptions::default()).unwrap()));
                        prop_assert_eq!(again, words);
                    }
                }
            }
        }
    }

    /// verifies: NS-7b, NS-7c; spec: §4.3
    #[test]
    fn a_level_is_at_least_that_of_every_dependency(
        defs in prop::collection::vec((0u8..5, any::<prop::sample::Index>(), any::<prop::sample::Index>(), 0u8..5), 1..10)
    ) {
        let mut text = String::from("[vars]\n");
        let mut deps: Vec<Vec<usize>> = Vec::new();
        for (i, (kind, d1, d2, per)) in defs.iter().enumerate() {
            let mut mine = Vec::new();
            let mut dep = |ix: &prop::sample::Index| {
                if i == 0 { "1".to_owned() } else {
                    let d = ix.index(i);
                    mine.push(d);
                    format!("${{v{d}}}")
                }
            };
            let body = match kind {
                0 => "7".to_owned(),
                1 => format!("{{ expr = \"{} + {}\"", dep(d1), dep(d2)),
                2 => format!("{{ counter = {{ start = \"{}\" }}", dep(d1)),
                3 => format!("{{ literal = \"{}\"", dep(d1)),
                _ => format!("{{ shell = \"echo {}\"", dep(d1)),
            };
            let per = match (kind, per) {
                (0, _) | (_, 0) => "",
                (_, 1) => ", per = \"instance\"",
                (_, 2) => ", per = \"group\"",
                (_, 3) => ", per = \"stage\"",
                _ => ", per = \"global\"",
            };
            let close = if *kind == 0 { "" } else { " }" };
            text.push_str(&format!("v{i} = {body}{per}{close}\n"));
            deps.push(mine);
        }
        let o = check(&cfg(&[("REST", &text)]), &[], &host());
        // `per` below a dependency is the only way this can fail.
        prop_assert!(o.diags.all().iter().all(|d| d.code == "vars::per"), "{}", common::render(&o));
        if let Some(app) = o.app {
            for (i, mine) in deps.iter().enumerate() {
                let level = app.level(DefSite::Global, &format!("v{i}")).unwrap();
                for d in mine {
                    let dep_level = app.level(DefSite::Global, &format!("v{d}")).unwrap();
                    prop_assert!(level >= dep_level);
                }
            }
        }
    }
}

// ----- validation as a whole -----

/// `n` cases, or `PROPTEST_CASES` when it is set (the nightly run), as
/// for the blocks that take proptest's default.
fn cases(n: u32) -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(n)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases(128)))]

    /// verifies: CFG-2, NF-8b; spec: §14.3
    #[test]
    fn validation_never_panics_and_spans_stay_inside_their_file(
        cut_a in any::<prop::sample::Index>(),
        cut_b in any::<prop::sample::Index>(),
        insert in "[a-z\"\\[\\]{}=$. \n0-9|]{0,12}",
    ) {
        let board = include_str!("../../../examples/board.toml");
        let (a, b) = (cut_a.index(board.len()), cut_b.index(board.len()));
        let (a, b) = (a.min(b), a.max(b).min(a.min(b) + 40));
        let mut text = String::new();
        text.push_str(board.get(..a).unwrap_or_default());
        text.push_str(&insert);
        text.push_str(board.get(b..).unwrap_or_default());
        let o = check(&text, &["run=x", "junk"], &host());
        for d in o.diags.all() {
            let file = o.sources.get(d.file).unwrap();
            if let Some(s) = d.span {
                prop_assert!(s.start <= s.end && s.end <= file.text.len(), "{d:?}");
            }
        }
    }
}
