//! The mapping from `spec/tap.qnt` to the core.
//!
//! pinout's part of the model is small: it sends messages, counts the
//! acknowledgements, and moves from phase to phase. Everything else in
//! the model is its environment: the writers, the tee, the consumer and
//! the queues. The replay keeps that environment as a
//! [`conform::tap::Env`], driven by the trace and by what the core really
//! sends, and checks after every step that
//!
//! - the core agrees with the model on pinout's variables: `phase`,
//!   `teeRunning`, `pending`, `desiredTarget`, `desiredHeld`;
//! - the environment agrees with the model on all the others (`orig`,
//!   `tapQ`, `copyQ`, `inHand`, `delivered`, `written`, `target`, `held`,
//!   `nextSeq`, `mailbox`), so the invariants are evaluated on the
//!   model's state: the writers' `target` and `held` come from the
//!   `set`, `hold`, `release` and handshake lines of the core, not from
//!   the trace;
//! - every invariant of the model, under its name in `conform::tap`,
//!   holds (`fifoPerWriter` excepted in `tap_nohold`, as in the model);
//! - `reachable` is the core's view of the writer's channel
//!   ([`Core::writer_reachable`]);
//! - `restarts` is the trace's own counter and is not compared.
//!
//! | model action | core and environment |
//! |---|---|
//! | `init` | the application starts; every writer says `hello` and gets its settings |
//! | `write(w)`, `teeTake`, `teeForward(keep)`, `consume` | the environment only |
//! | `handle(w)` | the writer applies its oldest message; `Event::ManagedLine(ack <id>)` |
//! | `restart(w)` | `Event::Exited`, the backoff timer, `Event::Spawned`, `hello`: the handshake carries the settings and the hold state the new process starts with |
//! | `loseChannel(w)` | `Event::ManagedClosed`; if a tap controls the writer, the core's restart of it is dispatched (`Effect::Stop`) |
//! | `relaunch(w)` | the writer is stopping by the core's restart; `Event::Exited`, and the launch that follows, as for `restart(w)` |
//! | `startTap` | `Event::Command(tap q)`, then `Event::TapStarted(Ok)` for its `Effect::StartTap` |
//! | `tapComplete`, `holdComplete`, `switchComplete`, `releaseComplete` | the tap step of the same name ([`TapStep`]) |
//! | `startUntap` | `Event::Command(untap q)`; `untap q unordered` where the model has `USE_HOLD = false` |
//! | `drainComplete`, `drainAfterSwitch` | `Event::TapDrained` for the `Effect::AwaitTapDrained` of the step before |
//! | `stutter` | `Event::TapStopped`: the tap is gone |
//!
//! Each writer of the model is a managed group of one instance, with one
//! setting that names the queue. The model's `restart` and `relaunch` are
//! one step each; here the exit, the backoff and the new launch happen
//! within it. The core's lifecycle actions (`Internal::Dispatch`,
//! `Internal::OpDone`) are not steps of this model: they run, for the
//! writer slots only, at the end of every step that can enable them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use pinout_core::conform::tap::{Env, Item, writer_name};
use pinout_core::control::Source;
use pinout_core::control::parse::parse;
use pinout_core::event::{CheckOutcome, Effect, Epoch, Event, ExitStatus, Time, TimerKey};
use pinout_core::host::FakeHost;
use pinout_core::managed::tap::TapStep;
use pinout_core::{Core, conform, testing};
use serde_json::Value;

use crate::itf::{self, Trace, int, pick, set};

/// A configuration of `spec/tap.qnt`. Keep in step with that file and
/// with `xtask/src/conformance.rs`.
struct ModelCfg {
    name: &'static str,
    writers: &'static [&'static str],
    n_items: u64,
    use_hold: bool,
    max_restarts: u32,
}

const CONFIGS: &[ModelCfg] = &[
    ModelCfg {
        name: "tap_hold",
        writers: &["a", "b"],
        n_items: 2,
        use_hold: true,
        max_restarts: 1,
    },
    ModelCfg {
        name: "tap_nohold",
        writers: &["a", "b"],
        n_items: 2,
        use_hold: false,
        max_restarts: 1,
    },
    ModelCfg {
        name: "tap_small",
        writers: &["a"],
        n_items: 2,
        use_hold: true,
        max_restarts: 0,
    },
    ModelCfg {
        name: "tap_restarts",
        writers: &["a"],
        n_items: 3,
        use_hold: true,
        max_restarts: 2,
    },
    ModelCfg {
        name: "tap_3w",
        writers: &["a", "b", "c"],
        n_items: 1,
        use_hold: true,
        max_restarts: 1,
    },
    ModelCfg {
        name: "tap_2w3i",
        writers: &["a", "b"],
        n_items: 3,
        use_hold: true,
        max_restarts: 2,
    },
];

/// Every action of the model. The fixed traces must exercise them all.
const ACTIONS: &[&str] = &[
    "init",
    "write",
    "handle",
    "restart",
    "loseChannel",
    "relaunch",
    "teeTake",
    "teeForward",
    "consume",
    "startTap",
    "tapComplete",
    "startUntap",
    "holdComplete",
    "drainComplete",
    "switchComplete",
    "releaseComplete",
    "drainAfterSwitch",
    "stutter",
];

/// The actions only one of the two untap procedures takes.
const HOLD_ONLY: &[&str] = &["holdComplete", "drainComplete", "releaseComplete"];
const NOHOLD_ONLY: &[&str] = &["drainAfterSwitch"];

/// The guided step takes `restart` through `fault`, `loseChannel`
/// through `lose` and `relaunch` through `recover`, which only pick the
/// writer.
fn action_name(a: &str) -> &str {
    match a {
        "fault" => "restart",
        "lose" => "loseChannel",
        "recover" => "relaunch",
        _ => a,
    }
}

fn config_for(trace: &str) -> &'static ModelCfg {
    CONFIGS
        .iter()
        .filter(|c| trace.starts_with(c.name))
        .max_by_key(|c| c.name.len())
        .unwrap_or_else(|| panic!("{trace}: no model configuration with this name"))
}

fn toml(cfg: &ModelCfg) -> String {
    let groups: Vec<String> = cfg.writers.iter().map(|w| format!("\"{w}\"")).collect();
    let mut out = format!(
        "[app]\nid = \"tap\"\n[app.supervise]\ngive_up_after = 0\n[objects]\nq = {{}}\n\
         [[stage]]\nname = \"s\"\ngroups = [{}]\n",
        groups.join(", ")
    );
    for w in cfg.writers {
        out.push_str(&format!(
            "[process.{w}]\ninstances = 1\nworking_dir = \"/\"\nexec = \"/bin/{w}\"\n\
             managed = true\nsettings = {{ output = \"${{q}}\" }}\nwrites = [\"q\"]\n"
        ));
    }
    out
}

fn items(v: &Value) -> Vec<Item> {
    v.as_array()
        .expect("a list")
        .iter()
        .map(|i| Item {
            w: writer_name(i["w"].as_str().unwrap(), 0),
            seq: u64::try_from(int(&i["seq"])).unwrap(),
        })
        .collect()
}

fn str_map(v: &Value) -> BTreeMap<String, &Value> {
    v["#map"]
        .as_array()
        .expect("a map")
        .iter()
        .map(|kv| (kv[0].as_str().unwrap().to_owned(), &kv[1]))
        .collect()
}

struct Replay {
    cfg: &'static ModelCfg,
    core: Core,
    host: FakeHost,
    env: Env,
    timers: BTreeMap<TimerKey, Epoch>,
    next_pid: u32,
    /// The tap the core made, once it has.
    tap: Option<u64>,
    /// `fifoPerWriter` failed at some step (only `tap_nohold` may).
    reordered: bool,
}

impl Replay {
    fn new(cfg: &'static ModelCfg) -> Self {
        let host = testing::host();
        let app = testing::app(&toml(cfg), &host);
        let mut env = Env::new("q");
        env.n_items = Some(cfg.n_items);
        for w in cfg.writers {
            env.add_writer(&writer_name(w, 0), vec!["output".to_owned()]);
            env.down(&writer_name(w, 0));
        }
        Self {
            cfg,
            core: Core::new(app, &host).expect("the model's config evaluates"),
            host,
            env,
            timers: BTreeMap::new(),
            next_pid: 100,
            tap: None,
            reordered: false,
        }
    }

    /// What the runtime and the processes do about the core's effects.
    /// With `settle`, the core runs its own actions too (startup only:
    /// from the first tap on they are the model's steps).
    fn effects(&mut self, fx: Vec<Effect>, settle: bool) {
        for e in fx {
            let more: Vec<Event> = match e {
                Effect::CreateObjects(_) => vec![Event::ObjectsCreated(Ok(()))],
                Effect::Launch { slot, .. } => {
                    self.next_pid += 1;
                    vec![
                        Event::Spawned(slot, self.next_pid),
                        Event::ManagedLine(slot, "hello 1 hold".to_owned()),
                    ]
                }
                Effect::AwaitReady { slot, .. } => vec![Event::Readiness(slot, CheckOutcome::Ok)],
                Effect::SetTimer { key, epoch, .. } => {
                    self.timers.insert(key, epoch);
                    Vec::new()
                }
                Effect::ManagedSend { slot, line } => {
                    let v = self
                        .core
                        .slots()
                        .into_iter()
                        .find(|v| v.slot == slot)
                        .expect("a line for a slot that exists");
                    assert!(
                        self.env.on_line(&writer_name(&v.group, v.index), &line),
                        "the core sent `{line}`, which the model has no message for"
                    );
                    Vec::new()
                }
                Effect::StartTap { tap, tap_queue, .. } => {
                    self.tap = Some(tap);
                    self.env.tap_started(&tap_queue.physical);
                    vec![Event::TapStarted {
                        tap,
                        result: Ok(()),
                    }]
                }
                Effect::StopTap { .. } => {
                    self.env.tap_stopped();
                    Vec::new()
                }
                _ => Vec::new(),
            };
            for ev in more {
                self.send(ev, settle);
            }
        }
    }

    fn send(&mut self, ev: Event, settle: bool) {
        let fx = if settle {
            self.core.handle(Time::ZERO, ev, &self.host)
        } else {
            self.core.step_event(Time::ZERO, ev, &self.host)
        };
        self.effects(fx, settle);
    }

    fn event(&mut self, ev: Event) {
        self.send(ev, false);
    }

    fn command(&mut self, line: &str) {
        self.event(Event::Command(parse(line.as_bytes(), &Source::Queue)));
    }

    fn tap_step(&mut self, step: TapStep) {
        let fx = self
            .core
            .step_tap(Time::ZERO, "q", step, &self.host)
            .unwrap_or_else(|| {
                panic!("the model takes `{step:?}`, but it is not enabled in the core")
            });
        self.effects(fx, false);
    }

    /// The core's lifecycle actions for the writer slots, until none is
    /// enabled: an operation the core queued (its restart of a writer out
    /// of reach) is carried out.
    fn lifecycle(&mut self) {
        loop {
            let mut ran = false;
            for w in self.cfg.writers {
                let Some(slot) = self.core.slot_view(w, 0).map(|v| v.slot.slot) else {
                    continue;
                };
                for action in [
                    pinout_core::app::Internal::Dispatch(slot),
                    pinout_core::app::Internal::OpDone(slot),
                ] {
                    if let Some(fx) = self.core.step_internal(Time::ZERO, action, &self.host) {
                        ran = true;
                        self.effects(fx, false);
                    }
                }
            }
            if !ran {
                break;
            }
        }
    }

    /// The writer's process exits, and is launched again: by the backoff
    /// timer after a crash, or by the restart the core is carrying out.
    fn exit_and_relaunch(&mut self, name: &str) {
        let group = name.split('#').next().unwrap().to_owned();
        let slot = self.core.slot_view(&group, 0).unwrap().slot;
        self.env.down(name);
        self.event(Event::Exited(slot, ExitStatus::Code(1)));
        self.lifecycle();
        let key = TimerKey::Backoff(slot.slot);
        if let Some(epoch) = self.timers.remove(&key) {
            self.event(Event::Timer(key, epoch));
            self.lifecycle();
        }
        assert!(
            self.env.writers[name].alive,
            "the writer was launched again and given its settings"
        );
    }

    fn tap_id(&self) -> u64 {
        self.tap.expect("a tap exists")
    }

    fn step(&mut self, st: &itf::State) {
        let w = || writer_name(pick(&st.picks, "w").expect("pick w").as_str().unwrap(), 0);
        match action_name(&st.action) {
            "init" => {
                self.send(Event::Start, true);
                assert_eq!(
                    self.core.display(),
                    pinout_core::event::AppDisplay::Running,
                    "the application starts"
                );
            }
            "write" => assert!(self.env.write(&w()), "`write` is enabled"),
            "teeTake" => assert!(self.env.tee_take(), "`teeTake` is enabled"),
            "teeForward" => {
                let keep = pick(&st.picks, "keep").expect("pick keep") == &Value::Bool(true);
                assert!(self.env.tee_forward(keep), "`teeForward` is enabled");
            }
            "consume" => assert!(self.env.consume(), "`consume` is enabled"),
            "handle" => {
                let name = w();
                let group = name.split('#').next().unwrap().to_owned();
                let slot = self.core.slot_view(&group, 0).unwrap().slot;
                let ack = self.env.handle(&name).expect("`handle` is enabled");
                self.event(Event::ManagedLine(slot, ack));
            }
            "restart" => self.exit_and_relaunch(&w()),
            "loseChannel" => {
                let name = w();
                let group = name.split('#').next().unwrap().to_owned();
                let slot = self.core.slot_view(&group, 0).unwrap().slot;
                self.env.lose_channel(&name);
                self.event(Event::ManagedClosed(slot));
                self.lifecycle();
            }
            "relaunch" => {
                let name = w();
                let group = name.split('#').next().unwrap().to_owned();
                let state = self.core.slot_view(&group, 0).unwrap().state;
                assert_eq!(
                    state,
                    pinout_core::slot::SlotState::Stopping,
                    "the model relaunches {name}, so the core must be restarting it"
                );
                self.exit_and_relaunch(&name);
            }
            "startTap" => {
                self.command("tap q");
                self.lifecycle();
            }
            "startUntap" => {
                if self.cfg.use_hold {
                    self.command("untap q");
                } else {
                    self.command("untap q unordered");
                }
            }
            "tapComplete" => self.tap_step(TapStep::TapComplete),
            "holdComplete" => self.tap_step(TapStep::HoldComplete),
            "switchComplete" => self.tap_step(TapStep::SwitchComplete),
            "releaseComplete" => self.tap_step(TapStep::ReleaseComplete),
            "drainComplete" | "drainAfterSwitch" => {
                assert!(self.env.tap_empty(), "the model drains an empty tap queue");
                self.event(Event::TapDrained { tap: self.tap_id() });
            }
            "stutter" => {
                self.event(Event::TapStopped { tap: self.tap_id() });
                assert!(self.core.abstract_tap("q").is_none(), "the tap is gone");
            }
            other => panic!("unknown model action `{other}`"),
        }
    }

    /// Where the core, or the environment the core drives, differs from
    /// the model's state.
    fn diff(&self, v: &Value) -> Vec<String> {
        let mut out = Vec::new();
        let mut check = |what: &str, ours: String, model: String| {
            if ours != model {
                out.push(format!("{what}: core {ours}, model {model}"));
            }
        };
        // pinout's variables.
        let tap = self.core.abstract_tap("q");
        let gone = self.tap.is_some() && tap.is_none();
        let phase = match &tap {
            Some(t) => t.phase,
            None if gone => "done",
            None => "idle",
        };
        check(
            "phase",
            phase.to_owned(),
            v["phase"].as_str().unwrap().to_owned(),
        );
        check(
            "teeRunning",
            tap.as_ref().is_some_and(|t| t.tee_running).to_string(),
            v["teeRunning"].as_bool().unwrap().to_string(),
        );
        let desired_target = tap.as_ref().map_or("orig", |t| t.desired_target);
        let desired_held = tap.as_ref().is_some_and(|t| t.desired_held);
        let m_pending = str_map(&v["pending"]);
        let m_target = str_map(&v["desiredTarget"]);
        let m_held = str_map(&v["desiredHeld"]);
        for w in self.cfg.writers {
            let name = writer_name(w, 0);
            let pending = tap
                .as_ref()
                .and_then(|t| t.pending.get(&name).copied())
                .unwrap_or(0);
            check(
                &format!("pending({w})"),
                pending.to_string(),
                int(m_pending[*w]).to_string(),
            );
            check(
                &format!("desiredTarget({w})"),
                desired_target.to_owned(),
                m_target[*w].as_str().unwrap().to_owned(),
            );
            check(
                &format!("desiredHeld({w})"),
                desired_held.to_string(),
                m_held[*w].as_bool().unwrap().to_string(),
            );
        }
        // The environment: what the core's messages made of the writers,
        // and the queues.
        let e = &self.env;
        let m_wtarget = str_map(&v["target"]);
        let m_wheld = str_map(&v["held"]);
        let m_seq = str_map(&v["nextSeq"]);
        let m_mail = str_map(&v["mailbox"]);
        for w in self.cfg.writers {
            let ours = &e.writers[&writer_name(w, 0)];
            check(
                &format!("target({w})"),
                (if ours.target_tap { "tap" } else { "orig" }).to_owned(),
                m_wtarget[*w].as_str().unwrap().to_owned(),
            );
            check(
                &format!("held({w})"),
                ours.held.to_string(),
                m_wheld[*w].as_bool().unwrap().to_string(),
            );
            check(
                &format!("nextSeq({w})"),
                ours.next_seq.to_string(),
                int(m_seq[*w]).to_string(),
            );
            let mail: Vec<String> = ours
                .mailbox
                .iter()
                .map(|m| format!("{}:{}", m.kind, m.dest))
                .collect();
            let model: Vec<String> = m_mail[*w]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| {
                    format!(
                        "{}:{}",
                        m["kind"].as_str().unwrap(),
                        m["dest"].as_str().unwrap()
                    )
                })
                .collect();
            check(&format!("mailbox({w})"), mail.join(","), model.join(","));
            check(
                &format!("alive({w})"),
                ours.alive.to_string(),
                "true".to_owned(),
            );
            check(
                &format!("reachable({w})"),
                self.core.writer_reachable(w, 0).to_string(),
                str_map(&v["reachable"])[*w].as_bool().unwrap().to_string(),
            );
            check(
                &format!("unreachable in the environment ({w})"),
                ours.unreachable.to_string(),
                (!str_map(&v["reachable"])[*w].as_bool().unwrap()).to_string(),
            );
        }
        for (what, ours, model) in [
            ("orig", &e.orig, &v["orig"]),
            ("tapQ", &e.tap_q, &v["tapQ"]),
            ("copyQ", &e.copy_q, &v["copyQ"]),
            ("delivered", &e.delivered, &v["delivered"]),
        ] {
            check(what, format!("{ours:?}"), format!("{:?}", items(model)));
        }
        check(
            "inHand",
            format!("{:?}", e.in_hand.iter().collect::<Vec<_>>()),
            format!("{:?}", items(&v["inHand"]).iter().collect::<Vec<_>>()),
        );
        check(
            "written",
            e.written.len().to_string(),
            set(&v["written"]).len().to_string(),
        );
        out
    }
}

/// Replays one trace. `Ok(true)` if `fifoPerWriter` failed at some step
/// of a `tap_nohold` trace, as the model says it can.
fn replay(trace: &Trace) -> Result<bool, String> {
    let cfg = config_for(&trace.name);
    let mut r = Replay::new(cfg);
    for (i, st) in trace.states.iter().enumerate() {
        r.step(st);
        let diff = r.diff(&st.v);
        if !diff.is_empty() {
            return Err(format!(
                "{}: step {i} (`{}`): the core's state differs from the model's:\n  {}",
                trace.name,
                st.action,
                diff.join("\n  ")
            ));
        }
        let bad = conform::violations(&r.core);
        if !bad.is_empty() {
            return Err(format!(
                "{}: step {i} (`{}`): invariant(s) {bad:?} violated",
                trace.name, st.action
            ));
        }
        let mut bad: Vec<&str> = conform::tap::INVARIANTS
            .iter()
            .filter(|(_, holds)| !holds(&r.core, &r.env))
            .map(|(name, _)| *name)
            .collect();
        if !cfg.use_hold && bad.contains(&"fifoPerWriter") {
            // The model's own verdict on this configuration.
            r.reordered = true;
            bad.retain(|n| *n != "fifoPerWriter");
        }
        if !bad.is_empty() {
            return Err(format!(
                "{}: step {i} (`{}`): tap invariant(s) {bad:?} violated",
                trace.name, st.action
            ));
        }
    }
    Ok(r.reordered)
}

/// The actions taken, and the names of the traces that reordered.
fn replay_all(traces: &[Trace]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut seen = BTreeSet::new();
    let mut reordered = BTreeSet::new();
    let mut failures = Vec::new();
    for t in traces {
        seen.extend(t.states.iter().map(|s| action_name(&s.action).to_owned()));
        match std::panic::catch_unwind(|| replay(t)) {
            Ok(Ok(true)) => {
                reordered.insert(t.name.clone());
            }
            Ok(Ok(false)) => {}
            Ok(Err(e)) => failures.push(e),
            Err(_) => failures.push(format!("{}: the replay panicked", t.name)),
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} traces diverge; the first:\n{}",
        failures.len(),
        traces.len(),
        failures[0]
    );
    (seen, reordered)
}

/// A small deterministic generator, so a failing walk can be run again.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from((self.0 >> 33) % n as u64).unwrap()
    }
}

/// One random run of the model's environment against the core, without
/// a trace: at every step one enabled action of `spec/tap.qnt` is taken,
/// where pinout's own actions are enabled when the *core* says so. Ends
/// when the run is finished or nothing but a restart is enabled. Returns
/// the invariants that failed, each with the step it first failed at.
fn walk(cfg: &'static ModelCfg, seed: u64) -> BTreeMap<&'static str, String> {
    let mut rng = Rng(seed);
    let mut r = Replay::new(cfg);
    let mut failed = BTreeMap::new();
    let mut restarts = 0;
    let mut taken: Vec<String> = Vec::new();
    let state = |action: &str, picks: Value| itf::State {
        v: Value::Null,
        action: action.to_owned(),
        picks,
    };
    let some = |v: Value| serde_json::json!({ "tag": "Some", "value": v });
    r.step(&state("init", Value::Null));
    for _ in 0..400 {
        let phase = match r.core.abstract_tap("q") {
            Some(t) => t.phase,
            None if r.tap.is_some() => "done",
            None => "idle",
        };
        let mut enabled: Vec<itf::State> = Vec::new();
        for w in cfg.writers {
            let name = writer_name(w, 0);
            let pick = serde_json::json!({ "w": some(Value::from(*w)) });
            if r.env.can_write(&name) {
                enabled.push(state("write", pick.clone()));
            }
            if r.env.next_message(&name).is_some() {
                // Twice as likely: an answer is what pinout waits for.
                enabled.push(state("handle", pick.clone()));
                enabled.push(state("handle", pick));
            }
        }
        if r.env.tee && r.env.in_hand.is_none() && !r.env.tap_q.is_empty() {
            enabled.push(state("teeTake", Value::Null));
        }
        if r.env.tee && r.env.in_hand.is_some() {
            let keep = rng.below(3) != 0;
            enabled.push(state(
                "teeForward",
                serde_json::json!({ "keep": some(Value::Bool(keep)) }),
            ));
        }
        if !r.env.orig.is_empty() {
            enabled.push(state("consume", Value::Null));
        }
        match phase {
            "idle" => enabled.push(state("startTap", Value::Null)),
            "tapped" => enabled.push(state("startUntap", Value::Null)),
            "draining" if r.env.tap_empty() => enabled.push(state("drainComplete", Value::Null)),
            "draining_after" if r.env.tap_empty() => {
                enabled.push(state("drainAfterSwitch", Value::Null));
            }
            _ => {}
        }
        for (step, name) in [
            (TapStep::TapComplete, "tapComplete"),
            (TapStep::HoldComplete, "holdComplete"),
            (TapStep::SwitchComplete, "switchComplete"),
            (TapStep::ReleaseComplete, "releaseComplete"),
        ] {
            if r.core.tap_step_enabled("q", step) {
                enabled.push(state(name, Value::Null));
            }
        }
        // pinout relaunches a writer out of reach while a tap controls it.
        for w in cfg.writers {
            if !r.core.writer_reachable(w, 0) && phase != "idle" && phase != "done" {
                let pick = serde_json::json!({ "w": some(Value::from(*w)) });
                enabled.push(state("relaunch", pick));
            }
        }
        // A restart or a lost channel now and then, wherever the run is.
        let st = if restarts < cfg.max_restarts && rng.below(12) == 0 {
            restarts += 1;
            let w = cfg.writers[rng.below(cfg.writers.len())];
            let action = if r.core.writer_reachable(w, 0) && rng.below(2) == 0 {
                "loseChannel"
            } else {
                "restart"
            };
            state(action, serde_json::json!({ "w": some(Value::from(w)) }))
        } else if enabled.is_empty() {
            break;
        } else {
            enabled.swap_remove(rng.below(enabled.len()))
        };
        r.step(&st);
        taken.push(st.action.clone());
        for (name, holds) in conform::tap::INVARIANTS {
            let promised = cfg.use_hold || *name != "fifoPerWriter";
            if promised && !holds(&r.core, &r.env) {
                failed.entry(*name).or_insert_with(|| {
                    format!(
                        "{} seed {seed}, after {} steps: {}",
                        cfg.name,
                        taken.len(),
                        taken.join(" ")
                    )
                });
            }
        }
        let bad = conform::violations(&r.core);
        assert!(bad.is_empty(), "invariant(s) {bad:?} violated");
    }
    if !conform::tap::finished(&r.core, &r.env) {
        failed
            .entry("finished")
            .or_insert_with(|| format!("{} seed {seed}: {}", cfg.name, taken.join(" ")));
    }
    failed
}

/// Random runs of the model's environment against the core keep every
/// invariant of `spec/tap.qnt` and end finished: tap, untap, every item
/// delivered once and (with hold) in order, whatever the interleaving
/// and wherever a writer restarts.
///
/// verifies: MP-9, MP-9b, MP-9c, MP-4; spec: §10.3, §10.7
#[test]
fn random_walks_keep_every_invariant_and_finish() {
    let walks: u64 = std::env::var("PINOUT_TAP_WALKS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(200);
    let mut failed: BTreeMap<&'static str, String> = BTreeMap::new();
    for cfg in CONFIGS {
        for seed in 0..walks {
            for (name, at) in walk(cfg, seed) {
                failed.entry(name).or_insert(at);
            }
        }
    }
    assert!(
        failed.is_empty(),
        "violated in some walk: {:?}\n{}",
        failed.keys().collect::<Vec<_>>(),
        failed
            .iter()
            .map(|(name, at)| format!("  {name}: {at}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

fn fixed_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/conformance/traces/tap")
}

/// verifies: MP-9, MP-9a, MP-9b, MP-9c, MP-4; spec: §10.3, §10.7
#[test]
fn fixed_traces_replay_step_for_step() {
    let traces = itf::load_dir(&fixed_dir());
    assert!(
        !traces.is_empty(),
        "no fixed traces in {}",
        fixed_dir().display()
    );
    let (seen, reordered) = replay_all(&traces);
    for a in ACTIONS {
        assert!(
            seen.contains(*a),
            "no fixed trace takes the model action `{a}`"
        );
    }
    for c in CONFIGS {
        let of_c: Vec<&Trace> = traces
            .iter()
            .filter(|t| config_for(&t.name).name == c.name)
            .collect();
        assert!(!of_c.is_empty(), "no fixed trace of {}", c.name);
        // Every configuration runs the whole protocol, to the end.
        let done = of_c
            .iter()
            .any(|t| t.states.iter().any(|s| s.action == "stutter"));
        assert!(done, "no fixed trace of {} reaches the end", c.name);
    }
    // MP-9c: without hold, a writer's items can be reordered, and the
    // fixed traces show it.
    assert!(
        reordered.iter().any(|t| t.starts_with("tap_nohold")),
        "no fixed trace of tap_nohold violates fifoPerWriter"
    );
}

/// Replays every trace in `$PINOUT_TAP_ITF_DIR` (fresh seeds; nightly).
#[test]
#[ignore = "needs PINOUT_TAP_ITF_DIR; run by `cargo xtask replay --fresh <n>`"]
fn fresh_traces_replay_step_for_step() {
    let Some(dir) = crate::trace_dir("PINOUT_TAP_ITF_DIR") else {
        return;
    };
    let traces = itf::load_dir(Path::new(&dir));
    assert!(!traces.is_empty(), "no traces in {dir}");
    replay_all(&traces);
    eprintln!("replayed {} tap traces", traces.len());
}

/// Rebuilds the fixed trace set from the raw traces in
/// `$PINOUT_TAP_ITF_DIR`: for each model configuration, distinct traces,
/// the longest and an even spread of the rest, cut after their first
/// stutter step; plus, for every action the configuration can take, a
/// trace that takes it, a trace that reaches the end, and for
/// `tap_nohold` one that reorders.
#[test]
#[ignore = "needs PINOUT_TAP_ITF_DIR; run by `cargo xtask replay --regen`"]
fn regenerate_fixed_traces() {
    let Some(dir) = crate::trace_dir("PINOUT_TAP_ITF_DIR") else {
        return;
    };
    let keep: usize = std::env::var("PINOUT_ITF_KEEP")
        .ok()
        .and_then(|k| k.parse().ok())
        .unwrap_or(24);
    let out = fixed_dir();
    std::fs::create_dir_all(&out).unwrap();
    for old in std::fs::read_dir(&out).unwrap().flatten() {
        if old.path().to_string_lossy().ends_with(".itf.json") {
            std::fs::remove_file(old.path()).unwrap();
        }
    }
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(".itf.json"))
        .collect();
    paths.sort();
    for cfg in CONFIGS {
        // Distinct by action sequence.
        let mut distinct: BTreeMap<String, (usize, BTreeSet<String>, String)> = BTreeMap::new();
        for p in &paths {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if config_for(&name).name != cfg.name {
                continue;
            }
            let text = itf::compact(&std::fs::read_to_string(p).unwrap());
            let t = itf::parse(&name, &text);
            let mut key = String::new();
            for s in &t.states {
                key.push_str(&format!("{}{};", s.action, s.picks));
            }
            let actions = t
                .states
                .iter()
                .map(|s| action_name(&s.action).to_owned())
                .collect();
            distinct.insert(key, (t.states.len(), actions, text));
        }
        let mut all: Vec<(usize, BTreeSet<String>, String)> = distinct.into_values().collect();
        all.sort();
        assert!(!all.is_empty(), "no raw traces of {}", cfg.name);
        let n = keep.min(all.len());
        let mut picked: BTreeSet<usize> = (all.len() - n / 2..all.len()).collect();
        let mut i = 0usize;
        while picked.len() < n {
            picked.insert(i * all.len() / n);
            i += 1;
            if i > 4 * all.len() {
                break;
            }
        }
        // Every action this configuration takes in any raw trace; the
        // shortest trace that takes it, to keep the set small.
        for a in ACTIONS {
            let skip = if cfg.use_hold { NOHOLD_ONLY } else { HOLD_ONLY };
            if skip.contains(a) || picked.iter().any(|k| all[*k].1.contains(*a)) {
                continue;
            }
            // `tap_small` allows no restart.
            if let Some(k) = all.iter().position(|t| t.1.contains(*a)) {
                picked.insert(k);
            }
        }
        if !cfg.use_hold {
            // One that shows the reordering the model promises.
            let shows = |text: &str| {
                let t = itf::parse(&format!("{}-x", cfg.name), text);
                matches!(std::panic::catch_unwind(|| replay(&t)), Ok(Ok(true)))
            };
            if !picked.iter().any(|k| shows(&all[*k].2)) {
                let k = all
                    .iter()
                    .position(|t| shows(&t.2))
                    .expect("a raw trace of tap_nohold that reorders");
                picked.insert(k);
            }
        }
        for (k, idx) in picked.into_iter().enumerate() {
            let file = out.join(format!("{}-{k:02}.itf.json", cfg.name));
            std::fs::write(file, &all[idx].2).unwrap();
        }
    }
}
