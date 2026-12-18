//! The mapping from `spec/lifecycle.qnt` to the core.
//!
//! | model action | core |
//! |---|---|
//! | `createObjects` | `Event::Start`, then `Event::ObjectsCreated(Ok)` |
//! | `stageReady`, `stopStage`, `stageStopped` | the internal action of the same name |
//! | `dispatch(s)`, `opDone(s)` | the internal action of the same name |
//! | `onExit` | `Event::Exited` for the picked `(slot, generation)` |
//! | `onReady` | `Event::Readiness` for the picked `(slot, generation, ok)` |
//! | `backoffFire(s)` | `Event::Timer(Backoff(s), epoch)` |
//! | `command(s, op)` | `Event::Command` of `<op> g<s> #0` |
//! | `shutdown` | `Event::Command(shutdown)` |
//! | `crash`, `die`, `check` | nothing: the OS and the checks act, pinout hasn't heard yet |
//!
//! The model's `launch` makes the process alive in the same step, so
//! every `Effect::Launch` is answered with `Event::Spawned` at once.
//! Model slot `s` is slot 0 of group `g<s>`. The model's generation of a
//! slot is the core's launch count.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pinout_core::control::Source;
use pinout_core::control::parse::parse;
use pinout_core::event::{CheckOutcome, Effect, Epoch, Event, ExitStatus, SlotRef, Time, TimerKey};
use pinout_core::host::FakeHost;
use pinout_core::model::App;
use pinout_core::{Core, Internal, conform, testing};

use crate::itf::{self, Trace, int, map, pick, set, tup};

/// A configuration of the model: the constants of one `lc_*` module in
/// `spec/lifecycle.qnt`. Keep in step with that file (and with the
/// guided modules `cargo xtask replay --regen` writes).
struct ModelCfg {
    name: &'static str,
    /// Stage of each slot.
    stage_of: &'static [usize],
    critical: &'static [usize],
    policy: &'static str,
    give_up: u32,
}

const CONFIGS: &[ModelCfg] = &[
    ModelCfg {
        name: "lc_one",
        stage_of: &[0],
        critical: &[],
        policy: "always",
        give_up: 2,
    },
    ModelCfg {
        name: "lc_stages",
        stage_of: &[0, 1],
        critical: &[],
        policy: "always",
        give_up: 2,
    },
    ModelCfg {
        name: "lc_critical",
        stage_of: &[0, 1],
        critical: &[0],
        policy: "always",
        give_up: 1,
    },
    ModelCfg {
        name: "lc_never",
        stage_of: &[0, 1],
        critical: &[1],
        policy: "never",
        give_up: 2,
    },
    ModelCfg {
        name: "lc_wide",
        stage_of: &[0, 1, 1],
        critical: &[],
        policy: "always",
        give_up: 2,
    },
];

/// Every action of the model. The fixed traces must exercise them all.
const ACTIONS: &[&str] = &[
    "init",
    "createObjects",
    "stageReady",
    "stopStage",
    "stageStopped",
    "onExit",
    "onReady",
    "backoffFire",
    "dispatch",
    "opDone",
    "check",
    "crash",
    "die",
    "command",
    "shutdown",
    "stutter",
];

fn config_for(trace: &str) -> &'static ModelCfg {
    CONFIGS
        .iter()
        .filter(|c| trace.starts_with(c.name))
        .max_by_key(|c| c.name.len())
        .unwrap_or_else(|| panic!("{trace}: no model configuration with this name"))
}

fn toml(cfg: &ModelCfg) -> String {
    let nstages = cfg.stage_of.iter().max().unwrap() + 1;
    let mut out = format!(
        "[app]\nid = \"{}\"\n[app.supervise]\ngive_up_after = {}\ngive_up_window = \"1h\"\n",
        cfg.name.replace('_', "-"),
        cfg.give_up
    );
    for stage in 0..nstages {
        let groups: Vec<String> = (0..cfg.stage_of.len())
            .filter(|s| cfg.stage_of[*s] == stage)
            .map(|s| format!("\"g{s}\""))
            .collect();
        out.push_str(&format!(
            "[[stage]]\nname = \"s{stage}\"\ngroups = [{}]\n",
            groups.join(", ")
        ));
    }
    for s in 0..cfg.stage_of.len() {
        out.push_str(&format!(
            "[process.g{s}]\ninstances = 1\nworking_dir = \"/\"\nexec = \"/bin/x\"\nrestart = \"{}\"\ncritical = {}\n",
            cfg.policy,
            cfg.critical.contains(&s)
        ));
    }
    out
}

struct Replay {
    core: Core,
    host: FakeHost,
    nslots: usize,
    /// (model slot, model generation) → the core's name for that launch.
    refs: BTreeMap<(usize, u64), SlotRef>,
    timers: BTreeMap<TimerKey, Epoch>,
    next_pid: u32,
}

impl Replay {
    fn new(cfg: &ModelCfg, app: &Arc<App>) -> Self {
        let host = testing::host();
        Self {
            core: Core::new(Arc::clone(app), &host).expect("the model's config evaluates"),
            host,
            nslots: cfg.stage_of.len(),
            refs: BTreeMap::new(),
            timers: BTreeMap::new(),
            next_pid: 100,
        }
    }

    fn slot(&self, s: usize) -> SlotRef {
        self.core
            .slot_view(&format!("g{s}"), 0)
            .unwrap_or_else(|| panic!("slot g{s} does not exist"))
            .slot
    }

    fn effects(&mut self, fx: Vec<Effect>) {
        for e in fx {
            match e {
                Effect::Launch { slot, .. } => {
                    self.next_pid += 1;
                    let more = self.core.step_event(
                        Time::ZERO,
                        Event::Spawned(slot, self.next_pid),
                        &self.host,
                    );
                    self.effects(more);
                }
                Effect::SetTimer { key, epoch, .. } => {
                    self.timers.insert(key, epoch);
                }
                _ => {}
            }
        }
        for s in 0..self.nslots {
            if let Some(v) = self.core.slot_view(&format!("g{s}"), 0) {
                if v.launches > 0 {
                    self.refs.entry((s, v.launches)).or_insert(v.slot);
                }
            }
        }
    }

    fn event(&mut self, ev: Event) {
        let fx = self.core.step_event(Time::ZERO, ev, &self.host);
        self.effects(fx);
    }

    fn internal(&mut self, action: Internal, what: &str) {
        let fx = self
            .core
            .step_internal(Time::ZERO, action, &self.host)
            .unwrap_or_else(|| {
                panic!("the model takes `{what}`, but it is not enabled in the core")
            });
        self.effects(fx);
    }

    fn command(&mut self, line: &str) {
        self.event(Event::Command(parse(line.as_bytes(), &Source::Queue)));
    }

    fn launch_ref(&self, slot: usize, generation: u64) -> SlotRef {
        *self.refs.get(&(slot, generation)).unwrap_or_else(|| {
            panic!("the core never launched generation {generation} of slot {slot}")
        })
    }

    fn step(&mut self, st: &itf::State) {
        let slot = || usize::try_from(int(pick(&st.picks, "s").expect("pick s"))).unwrap();
        match st.action.as_str() {
            "init" | "stutter" | "crash" | "die" | "check" => {}
            "createObjects" => {
                self.event(Event::Start);
                self.event(Event::ObjectsCreated(Ok(())));
            }
            "stageReady" => self.internal(Internal::StageReady, "stageReady"),
            "stopStage" => self.internal(Internal::StopStage, "stopStage"),
            "stageStopped" => self.internal(Internal::StageStopped, "stageStopped"),
            "onExit" => {
                let m = tup(pick(&st.picks, "m").expect("pick m"));
                let r = self.launch_ref(
                    usize::try_from(int(&m[0])).unwrap(),
                    u64::try_from(int(&m[1])).unwrap(),
                );
                self.event(Event::Exited(r, ExitStatus::Code(1)));
            }
            "onReady" => {
                let m = tup(pick(&st.picks, "m").expect("pick m"));
                let r = self.launch_ref(
                    usize::try_from(int(&m[0])).unwrap(),
                    u64::try_from(int(&m[1])).unwrap(),
                );
                let outcome = if m[2].as_bool().unwrap() {
                    CheckOutcome::Ok
                } else {
                    CheckOutcome::Failed("model".to_owned())
                };
                self.event(Event::Readiness(r, outcome));
            }
            "backoffFire" => {
                let key = TimerKey::Backoff(self.slot(slot()).slot);
                let epoch = *self
                    .timers
                    .get(&key)
                    .expect("the core set a backoff timer for the slot");
                self.event(Event::Timer(key, epoch));
            }
            "dispatch" => {
                let id = self.slot(slot()).slot;
                self.internal(Internal::Dispatch(id), "dispatch");
            }
            "opDone" => {
                let id = self.slot(slot()).slot;
                self.internal(Internal::OpDone(id), "opDone");
            }
            "command" => {
                let op = pick(&st.picks, "op").expect("pick op").as_str().unwrap();
                self.command(&format!("{op} g{} #0", slot()));
            }
            "shutdown" => self.command("shutdown"),
            other => panic!("unknown model action `{other}`"),
        }
    }

    /// The model's guards of the actions the core takes by itself,
    /// evaluated on the model's state, against the core's: the core must
    /// be ready to act exactly when the model is, or `Core::handle` (which
    /// runs these actions until none is enabled) would act early or stall.
    fn guards(&self, cfg: &ModelCfg, v: &serde_json::Value) -> Vec<String> {
        let st = map(&v["st"]);
        let after = map(&v["after"]);
        let cur = map(&v["cur"]);
        let fifo = map(&v["fifo"]);
        let app = v["app"].as_str().unwrap();
        let stage = usize::try_from(int(&v["stage"])).unwrap();
        let state = |s: usize| st[&i64::try_from(s).unwrap()].as_str().unwrap();
        let in_stage: Vec<usize> = (0..self.nslots)
            .filter(|s| cfg.stage_of[*s] == stage)
            .collect();
        let mut out = Vec::new();
        let mut cmp = |what: String, model: bool, core: bool| {
            if model != core {
                out.push(format!("guard {what}: model {model}, core {core}"));
            }
        };
        cmp(
            "stageReady".into(),
            app == "starting" && in_stage.iter().all(|s| state(*s) == "ready"),
            self.core.internal_enabled(Internal::StageReady),
        );
        cmp(
            "stopStage".into(),
            app == "stopping"
                && in_stage.iter().any(|s| {
                    let k = i64::try_from(*s).unwrap();
                    !(state(*s) == "stopped"
                        || (state(*s) == "stopping" && after[&k] == "shutdown"))
                }),
            self.core.internal_enabled(Internal::StopStage),
        );
        cmp(
            "stageStopped".into(),
            app == "stopping" && in_stage.iter().all(|s| state(*s) == "stopped"),
            self.core.internal_enabled(Internal::StageStopped),
        );
        if app == "init" {
            return out; // the core has no slots yet
        }
        for s in 0..self.nslots {
            let k = i64::try_from(s).unwrap();
            let id = self.slot(s).slot;
            let c = cur[&k].as_str().unwrap();
            cmp(
                format!("dispatch({s})"),
                app == "running" && c == "none" && !fifo[&k].as_array().unwrap().is_empty(),
                self.core.internal_enabled(Internal::Dispatch(id)),
            );
            cmp(
                format!("opDone({s})"),
                (c == "stop" && state(s) == "stopped")
                    || ((c == "start" || c == "restart")
                        && matches!(state(s), "ready" | "backoff" | "failed")),
                self.core.internal_enabled(Internal::OpDone(id)),
            );
            // `backoffFire`: the core fires only a timer it has armed.
            if state(s) == "backoff" && app == "running" {
                cmp(
                    format!("backoffFire({s})"),
                    true,
                    self.core.backoff_epoch(id).is_some_and(|e| e.0 != 0),
                );
            }
        }
        out
    }

    /// The differences between the model's state and the core's.
    fn diff(&self, v: &serde_json::Value) -> Vec<String> {
        let a = self.core.abstract_state();
        let mut out = Vec::new();
        let mut cmp = |what: String, model: String, core: String| {
            if model != core {
                out.push(format!("{what}: model {model}, core {core}"));
            }
        };
        cmp(
            "app".into(),
            v["app"].as_str().unwrap().into(),
            a.app.into(),
        );
        cmp(
            "stage".into(),
            int(&v["stage"]).to_string(),
            a.stage.to_string(),
        );
        cmp(
            "objects".into(),
            v["objects"].to_string(),
            a.objects.to_string(),
        );
        for (name, core) in [
            ("launchAgainstIntent", a.launch_against_intent),
            ("launchWhileStopping", a.launch_while_stopping),
            ("unexpectedExit", a.unexpected_exit),
        ] {
            cmp(name.into(), v[name].to_string(), core.to_string());
        }
        let ever: BTreeSet<i64> = set(&v["everReady"]).iter().map(int).collect();
        let mut live: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
        for p in set(&v["alive"]).iter().chain(set(&v["exits"])) {
            let p = tup(p);
            live.entry(int(&p[0])).or_default().insert(int(&p[1]));
        }
        let (st, generation, after, fails, cur, fifo, intent) = (
            map(&v["st"]),
            map(&v["gen"]),
            map(&v["after"]),
            map(&v["fails"]),
            map(&v["cur"]),
            map(&v["fifo"]),
            map(&v["intent"]),
        );
        for s in 0..self.nslots {
            let k = i64::try_from(s).unwrap();
            let group = format!("g{s}");
            let slot = a.slots.iter().find(|x| x.group == group);
            // Before the objects exist, the core has no slots yet.
            let text = |f: &dyn Fn(&conform::AbstractSlot) -> String, default: &str| {
                slot.map_or_else(|| default.to_owned(), f)
            };
            cmp(
                format!("st[{s}]"),
                st[&k].as_str().unwrap().into(),
                text(&|x| x.st.into(), "idle"),
            );
            cmp(
                format!("gen[{s}]"),
                int(generation[&k]).to_string(),
                text(&|x| x.generation.to_string(), "0"),
            );
            cmp(
                format!("after[{s}]"),
                after[&k].as_str().unwrap().into(),
                text(&|x| x.after.into(), "stopped"),
            );
            cmp(
                format!("fails[{s}]"),
                int(fails[&k]).to_string(),
                text(&|x| x.fails.to_string(), "0"),
            );
            cmp(
                format!("cur[{s}]"),
                cur[&k].as_str().unwrap().into(),
                text(&|x| x.cur.into(), "none"),
            );
            let model_fifo: Vec<&str> = fifo[&k]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_str().unwrap())
                .collect();
            cmp(
                format!("fifo[{s}]"),
                format!("{model_fifo:?}"),
                text(&|x| format!("{:?}", x.fifo), "[]"),
            );
            cmp(
                format!("intent[{s}]"),
                intent[&k].as_str().unwrap().into(),
                text(&|x| x.intent.into(), "run"),
            );
            cmp(
                format!("everReady[{s}]"),
                ever.contains(&k).to_string(),
                text(&|x| x.ever_ready.to_string(), "false"),
            );
            // The model's `alive ∪ exits` is the core's table of
            // processes spawned and not yet reported as exited.
            let model_live: Vec<i64> = live.get(&k).into_iter().flatten().copied().collect();
            cmp(
                format!("alive ∪ exits [{s}]"),
                format!("{model_live:?}"),
                text(&|x| format!("{:?}", x.live), "[]"),
            );
        }
        out
    }
}

/// Replays one trace. Returns the first divergence, if any.
fn replay(trace: &Trace, apps: &mut BTreeMap<&'static str, Arc<App>>) -> Result<(), String> {
    let cfg = config_for(&trace.name);
    let app = apps
        .entry(cfg.name)
        .or_insert_with(|| testing::app(&toml(cfg), &testing::host()));
    let mut r = Replay::new(cfg, app);
    for (i, st) in trace.states.iter().enumerate() {
        r.step(st);
        let mut diff = r.diff(&st.v);
        if diff.is_empty() {
            diff = r.guards(cfg, &st.v);
        }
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
    }
    Ok(())
}

fn replay_all(traces: &[Trace]) -> BTreeSet<String> {
    let mut apps = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut failures = Vec::new();
    for t in traces {
        seen.extend(t.states.iter().map(|s| s.action.clone()));
        if let Err(e) = replay(t, &mut apps) {
            failures.push(e);
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} traces diverge; the first:\n{}",
        failures.len(),
        traces.len(),
        failures[0]
    );
    seen
}

fn fixed_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/conformance/traces")
}

/// verifies: ST-2, ST-3, SO-4, P-6a, P-9c, P-10c, S-2, S-4, S-4a, S-4b, S-5, S-6, C-2b, C-3, C-3a, C-3b, C-3c; spec: §6, §7.6, §8.6
#[test]
fn fixed_traces_replay_step_for_step() {
    let traces = itf::load_dir(&fixed_dir());
    assert!(
        !traces.is_empty(),
        "no fixed traces in {}",
        fixed_dir().display()
    );
    let seen = replay_all(&traces);
    // Coverage of the mapping (TESTING §5.2): a seed set can't quietly
    // stop exercising part of the model.
    for a in ACTIONS {
        assert!(
            seen.contains(*a),
            "no fixed trace takes the model action `{a}`"
        );
    }
    for c in CONFIGS {
        assert!(
            traces.iter().any(|t| config_for(&t.name).name == c.name),
            "no fixed trace of {}",
            c.name
        );
    }
}

/// Replays every trace in `$PINOUT_ITF_DIR` (fresh seeds; nightly).
#[test]
#[ignore = "needs PINOUT_ITF_DIR; run by `cargo xtask replay --fresh <n>`"]
fn fresh_traces_replay_step_for_step() {
    let Some(dir) = crate::trace_dir("PINOUT_ITF_DIR") else {
        return;
    };
    let traces = itf::load_dir(Path::new(&dir));
    assert!(!traces.is_empty(), "no traces in {dir}");
    replay_all(&traces);
    eprintln!("replayed {} traces", traces.len());
}

/// Rebuilds the fixed trace set from the raw traces in `$PINOUT_ITF_DIR`:
/// for each model configuration, distinct traces spread over the range of
/// lengths, cut after their first stutter step.
#[test]
#[ignore = "needs PINOUT_ITF_DIR; run by `cargo xtask replay --regen`"]
fn regenerate_fixed_traces() {
    let Some(dir) = crate::trace_dir("PINOUT_ITF_DIR") else {
        return;
    };
    let keep: usize = std::env::var("PINOUT_ITF_KEEP")
        .ok()
        .and_then(|k| k.parse().ok())
        .unwrap_or(24);
    let out = fixed_dir();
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
        // Distinct by action sequence and final state.
        let mut distinct: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for p in &paths {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if config_for(&name).name != cfg.name {
                continue;
            }
            let text = itf::compact(&std::fs::read_to_string(p).unwrap());
            let t = itf::parse(&name, &text);
            let key: String = t
                .states
                .iter()
                .map(|s| format!("{}{};", s.action, s.picks))
                .collect();
            distinct.insert(key, (t.states.len(), text));
        }
        let mut all: Vec<(usize, String)> = distinct.into_values().collect();
        all.sort();
        assert!(!all.is_empty(), "no raw traces of {}", cfg.name);
        // The longest half of the picks, and an even spread of the rest.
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
        for (k, idx) in picked.into_iter().enumerate() {
            let file = out.join(format!("{}-{k:02}.itf.json", cfg.name));
            std::fs::write(file, &all[idx].1).unwrap();
        }
    }
}
