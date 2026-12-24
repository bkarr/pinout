//! The mapping from `spec/reload.qnt` to the core.
//!
//! | model action | core |
//! |---|---|
//! | `init` | `Event::Start`, then `Event::ObjectsCreated(Ok)` |
//! | `startupDone` | the internal action `stageReady` (the test configurations have one stage) |
//! | `ready(sl)` | `Event::Readiness(Ok)` for the slot's current launch |
//! | `onExit` | `Event::Exited` for the picked `(group, index, generation)` |
//! | `backoffFire(sl)` | `Event::Timer(Backoff(slot), epoch)` |
//! | `stopCmd(sl)`, `startCmd(sl)` | `Event::Command` of `stop`/`start <group> #<index>`, then the scheduler's `dispatch` |
//! | `reloadCmd` | `Event::Command(reload)`; `Effect::LoadConfig` is answered with the next configuration and `Effect::AddObjects` with success, at once |
//! | `shutdown` | `Event::Command(shutdown)`, then the internal action `stopStage` |
//! | `finishShutdown` | the internal action `stageStopped` |
//! | `reloadRemove` … `destroyDone` | the reload step of the same name ([`ReloadStep`]) |
//! | `rollStep(g)` | `ReloadStep::Roll` with the model's batch |
//! | `crash`, `die` | nothing: the OS acts, pinout hasn't heard yet |
//!
//! The model's commands act in one step; the core queues them per slot,
//! so after every step the scheduler's `dispatch` and `opDone` are run
//! until none is enabled. The model's `launch` makes the process alive in
//! the same step, so every `Effect::Launch` is answered with
//! `Event::Spawned` at once.
//!
//! Compared after every step: `app`, `objs`, `instGroups`, `inst` (uses
//! and count), `cfgIx`, `phase`, `pending`, `st`, `inRoll`, `cmds`, the
//! three ghost variables, and `alive ∪ exits`. Not compared exactly:
//!
//! - `alive` and `exits` separately: the core hears of a death only at
//!   `onExit`, so its table of processes is their union. The `uses` of a
//!   process are compared while the model still has it in `alive`.
//! - `faults`: the model counts a crash when it happens, the core when it
//!   hears of it, and not at all if it was stopping the slot by then; the
//!   core's count must not exceed the model's.
//! - `after`, `ver` and `gen` of a slot that does not exist: the core
//!   keeps nothing about a deleted slot. `after` is compared while the
//!   slot is stopping, which is when the model reads it.
//! - `ver`: the model's number is in the test configuration as the
//!   group's argument (`v<ver>`), and a slot's `ver` is compared with the
//!   command line it was last launched with. `inst.ver` is compared
//!   through the slots: a slot is stale in the model exactly when it is
//!   in the core.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use pinout_core::control::Source;
use pinout_core::control::parse::parse;
use pinout_core::event::{CheckOutcome, Effect, Epoch, Event, ExitStatus, SlotRef, Time, TimerKey};
use pinout_core::host::FakeHost;
use pinout_core::reload::machine::ReloadStep;
use pinout_core::{Core, Input, Internal, Options, OverlayInput, conform, testing};
use serde_json::Value;

use crate::itf::{self, Trace, int, pick, set, tup};

/// A group definition of the model.
#[derive(Clone, Copy)]
struct Def {
    name: &'static str,
    ver: i64,
    uses: &'static [&'static str],
    count: u32,
}

struct Cfg {
    objs: &'static [&'static str],
    groups: &'static [Def],
}

/// A configuration of the model: the constants of one `rl_*` module in
/// `spec/reload.qnt`. Keep in step with that file (and with the guided
/// modules `cargo xtask replay --regen` writes).
struct ModelCfg {
    name: &'static str,
    groups: &'static [&'static str],
    cfgs: &'static [Cfg],
    batch: u32,
    min_ready: u32,
    /// With an overlay, `CFGS[0]` is the config file and every odd
    /// configuration is it with this overlay applied (`reload
    /// overlay=…`); every even one is it with the overlay removed
    /// (`reload no-overlay`).
    overlay: Option<&'static str>,
}

const fn def(name: &'static str, ver: i64, uses: &'static [&'static str], count: u32) -> Def {
    Def {
        name,
        ver,
        uses,
        count,
    }
}

const C0: Cfg = Cfg {
    objs: &["q1", "q2"],
    groups: &[def("a", 0, &["q1", "q2"], 2), def("b", 0, &["q2"], 1)],
};
const C1: Cfg = Cfg {
    objs: &["q1", "q3"],
    groups: &[def("a", 1, &["q1", "q3"], 2), def("c", 0, &["q3"], 1)],
};
const C2: Cfg = Cfg {
    objs: &["q1", "q3"],
    groups: &[def("a", 1, &["q1", "q3"], 1), def("c", 0, &["q3"], 2)],
};

const ROLL: &[Cfg] = &[
    Cfg {
        objs: &["q1"],
        groups: &[def("a", 0, &["q1"], 3)],
    },
    Cfg {
        objs: &["q1"],
        groups: &[def("a", 1, &["q1"], 3)],
    },
];

/// `rl_overlay`: the overlay gives `a` a new version that also uses q2,
/// and adds `d`, a tool group on q2. Its configurations, as the model
/// has them: CFGS[0] alone, then with the overlay, without, with.
const OVL_BASE: Cfg = Cfg {
    objs: &["q1"],
    groups: &[def("a", 0, &["q1"], 2)],
};
const OVL_APPLIED: Cfg = Cfg {
    objs: &["q1", "q2"],
    groups: &[def("a", 1, &["q1", "q2"], 2), def("d", 0, &["q2"], 1)],
};
const OVERLAY: &str = r#"[objects.q2]
[process.a]
args = "v1"
reads = ["q1", "q2"]
[process.d]
tool = true
instances = 1
working_dir = "/"
exec = "/bin/x"
args = "v0"
restart = "always"
reads = ["q2"]
[process.d.restart_seq]
batch = 1
"#;
const OVERLAY_PATH: &str = "/model/overlay.toml";

const CONFIGS: &[ModelCfg] = &[
    ModelCfg {
        name: "rl_change",
        groups: &["a", "b", "c"],
        cfgs: &[C0, C1],
        batch: 2,
        min_ready: 1,
        overlay: None,
    },
    ModelCfg {
        name: "rl_two",
        groups: &["a", "b", "c"],
        cfgs: &[C0, C1, C2],
        batch: 2,
        min_ready: 1,
        overlay: None,
    },
    ModelCfg {
        name: "rl_roll",
        groups: &["a"],
        cfgs: ROLL,
        batch: 1,
        min_ready: 2,
        overlay: None,
    },
    // Not a module of `spec/reload.qnt`: `rl_roll` with MAX_CMDS = 2,
    // without which `startCmd` is never enabled (see xtask).
    ModelCfg {
        name: "rl_cmds",
        groups: &["a"],
        cfgs: ROLL,
        batch: 1,
        min_ready: 2,
        overlay: None,
    },
    ModelCfg {
        name: "rl_full",
        groups: &["a", "b", "c"],
        cfgs: &[C0, C1, C2],
        batch: 2,
        min_ready: 1,
        overlay: None,
    },
    ModelCfg {
        name: "rl_overlay",
        groups: &["a", "d"],
        cfgs: &[OVL_BASE, OVL_APPLIED, OVL_BASE, OVL_APPLIED],
        batch: 1,
        min_ready: 1,
        overlay: Some(OVERLAY),
    },
];

/// Every action of the model. The fixed traces must exercise them all.
const ACTIONS: &[&str] = &[
    "init",
    "startupDone",
    "ready",
    "crash",
    "die",
    "onExit",
    "backoffFire",
    "stopCmd",
    "startCmd",
    "reloadCmd",
    "shutdown",
    "finishShutdown",
    "reloadRemove",
    "removeDone",
    "rollStep",
    "rollDone",
    "reloadScale",
    "reloadAdd",
    "destroyObj",
    "destroyDone",
    "stutter",
];

/// The guided step takes `destroyObj` through `destroyKnown`, which adds
/// a guard and nothing else.
fn action_name(a: &str) -> String {
    if a == "destroyKnown" {
        "destroyObj".to_owned()
    } else {
        a.to_owned()
    }
}

fn config_for(trace: &str) -> &'static ModelCfg {
    CONFIGS
        .iter()
        .filter(|c| trace.starts_with(c.name))
        .max_by_key(|c| c.name.len())
        .unwrap_or_else(|| panic!("{trace}: no model configuration with this name"))
}

/// The config file of `CFGS[ix]`; with an overlay, always that of
/// `CFGS[0]`.
fn toml(cfg: &ModelCfg, ix: usize) -> String {
    let c = &cfg.cfgs[if cfg.overlay.is_some() { 0 } else { ix }];
    let names: Vec<String> = c.groups.iter().map(|g| format!("\"{}\"", g.name)).collect();
    let mut out = format!(
        "[app]\nid = \"{}\"\n[app.supervise]\ngive_up_after = 0\n[[stage]]\nname = \"s0\"\ngroups = [{}]\n",
        cfg.name.replace('_', "-"),
        names.join(", ")
    );
    for o in c.objs {
        out.push_str(&format!("[objects.{o}]\n"));
    }
    for g in c.groups {
        let uses: Vec<String> = g.uses.iter().map(|o| format!("\"{o}\"")).collect();
        out.push_str(&format!(
            "[process.{}]\ninstances = {}\nworking_dir = \"/\"\nexec = \"/bin/x\"\nargs = \"v{}\"\n\
             restart = \"always\"\nreads = [{}]\ncritical = {{ min_ready = {} }}\n\
             [process.{}.restart_seq]\nbatch = {}\n",
            g.name,
            g.count,
            g.ver,
            uses.join(", "),
            cfg.min_ready,
            g.name,
            cfg.batch
        ));
    }
    out
}

type SlotKey = (String, u32);
type ProcKey = (String, u32, u64);

fn slot_of(v: &Value) -> SlotKey {
    let t = tup(v);
    (
        t[0].as_str().unwrap().to_owned(),
        u32::try_from(int(&t[1])).unwrap(),
    )
}

/// A map keyed by slot, `(group, index)`.
fn slot_map(v: &Value) -> BTreeMap<SlotKey, &Value> {
    v["#map"]
        .as_array()
        .expect("a map")
        .iter()
        .map(|kv| (slot_of(&kv[0]), &kv[1]))
        .collect()
}

fn strings(v: &Value) -> BTreeSet<String> {
    set(v)
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}

/// A map keyed by group name.
fn group_map(v: &Value) -> BTreeMap<String, &Value> {
    v["#map"]
        .as_array()
        .expect("a map")
        .iter()
        .map(|kv| (kv[0].as_str().unwrap().to_owned(), &kv[1]))
        .collect()
}

/// The model's state, read once.
struct Model<'a> {
    app: &'a str,
    phase: &'a str,
    objs: BTreeSet<String>,
    inst_groups: BTreeSet<String>,
    inst: BTreeMap<String, &'a Value>,
    st: BTreeMap<SlotKey, &'a Value>,
    after: BTreeMap<SlotKey, &'a Value>,
    ver: BTreeMap<SlotKey, &'a Value>,
    generation: BTreeMap<SlotKey, i64>,
    in_roll: BTreeSet<SlotKey>,
    /// `(group, index, gen)` → uses.
    alive: BTreeMap<ProcKey, BTreeSet<String>>,
    exits: BTreeSet<ProcKey>,
    cfg_ix: usize,
}

impl<'a> Model<'a> {
    fn read(v: &'a Value) -> Self {
        Self {
            app: v["app"].as_str().unwrap(),
            phase: v["phase"].as_str().unwrap(),
            objs: strings(&v["objs"]),
            inst_groups: strings(&v["instGroups"]),
            inst: group_map(&v["inst"]),
            st: slot_map(&v["st"]),
            after: slot_map(&v["after"]),
            ver: slot_map(&v["ver"]),
            generation: slot_map(&v["gen"])
                .into_iter()
                .map(|(k, g)| (k, int(g)))
                .collect(),
            in_roll: set(&v["inRoll"]).iter().map(slot_of).collect(),
            alive: set(&v["alive"])
                .iter()
                .map(|p| {
                    (
                        (
                            p["g"].as_str().unwrap().to_owned(),
                            u32::try_from(int(&p["i"])).unwrap(),
                            u64::try_from(int(&p["gen"])).unwrap(),
                        ),
                        strings(&p["uses"]),
                    )
                })
                .collect(),
            exits: set(&v["exits"])
                .iter()
                .map(|m| {
                    let t = tup(m);
                    (
                        t[0].as_str().unwrap().to_owned(),
                        u32::try_from(int(&t[1])).unwrap(),
                        u64::try_from(int(&t[2])).unwrap(),
                    )
                })
                .collect(),
            cfg_ix: usize::try_from(int(&v["cfgIx"])).unwrap(),
        }
    }

    fn st(&self, g: &str, i: u32) -> &str {
        self.st[&(g.to_owned(), i)].as_str().unwrap()
    }

    fn slots_of(&self, g: &str) -> Vec<u32> {
        self.st
            .keys()
            .filter(|(name, _)| name == g)
            .map(|(_, i)| *i)
            .collect()
    }

    fn inst_ver(&self, g: &str) -> i64 {
        int(&self.inst[g]["ver"])
    }

    fn inst_uses(&self, g: &str) -> BTreeSet<String> {
        strings(&self.inst[g]["uses"])
    }

    /// `stale(v, g)`.
    fn stale(&self, g: &str) -> Vec<u32> {
        self.slots_of(g)
            .into_iter()
            .filter(|i| {
                matches!(self.st(g, *i), "starting" | "ready")
                    && int(self.ver[&(g.to_owned(), *i)]) != self.inst_ver(g)
            })
            .collect()
    }

    /// `activeRoll(v, g)`.
    fn active_roll(&self, g: &str) -> usize {
        self.in_roll
            .iter()
            .filter(|(name, i)| name == g && matches!(self.st(g, *i), "stopping" | "starting"))
            .count()
    }

    /// `destroyable(v)`.
    fn destroyable(&self, cfg: &ModelCfg) -> BTreeSet<String> {
        let wanted: BTreeSet<&str> = cfg.cfgs[self.cfg_ix].objs.iter().copied().collect();
        self.objs
            .iter()
            .filter(|o| !wanted.contains(o.as_str()))
            .filter(|o| !self.alive.values().any(|u| u.contains(*o)))
            .filter(|o| {
                !self
                    .inst_groups
                    .iter()
                    .any(|g| self.inst_uses(g).contains(*o))
            })
            .cloned()
            .collect()
    }
}

/// The model has a fixed set of slots per group, `0 .. MAXC`; the core
/// never hands a slot index out twice within a group (spec §4.8,
/// `pinout.instance`). Where a group is removed and added again (an
/// overlay removed and applied again), the model's slot `g#i` is the
/// core's `g#(i + base)` in the group's second life, and its generations
/// count again from the model's generation at that point.
/// One life of a group: its index base, and the model's generation of
/// each slot when it began.
type Life = (u32, BTreeMap<u32, i64>);

#[derive(Default)]
struct Renumber {
    /// Per group, its lives in order: the index base, and the model's
    /// generation of each slot when the life began.
    lives: BTreeMap<String, Vec<Life>>,
}

impl Renumber {
    fn life(&self, g: &str) -> Option<&Life> {
        self.lives.get(g).and_then(|l| l.last())
    }

    fn index(&self, g: &str, i: u32) -> u32 {
        i + self.life(g).map_or(0, |l| l.0)
    }

    /// A process of the model, `(g, i, gen)`, by the life it was
    /// launched in.
    fn proc(&self, (g, i, generation): &ProcKey) -> ProcKey {
        let life = self.lives.get(g).and_then(|lives| {
            lives
                .iter()
                .rev()
                .find(|(_, gens)| *generation as i64 > gens.get(i).copied().unwrap_or(0))
        });
        match life {
            Some((base, gens)) => (
                g.clone(),
                i + base,
                generation - u64::try_from(gens.get(i).copied().unwrap_or(0)).unwrap(),
            ),
            None => (g.clone(), *i, *generation),
        }
    }

    fn slot(&self, (g, i): &SlotKey) -> SlotKey {
        (g.clone(), self.index(g, *i))
    }

    fn generation(&self, (g, i): &SlotKey, generation: i64) -> i64 {
        let base = self
            .life(g)
            .and_then(|(_, gens)| gens.get(i).copied())
            .unwrap_or(0);
        (generation - base).max(0)
    }

    fn model<'a>(&self, m: Model<'a>) -> Model<'a> {
        let rekey = |map: BTreeMap<SlotKey, &'a Value>| {
            map.into_iter().map(|(k, v)| (self.slot(&k), v)).collect()
        };
        Model {
            st: rekey(m.st),
            after: rekey(m.after),
            ver: rekey(m.ver),
            generation: m
                .generation
                .iter()
                .map(|(k, g)| (self.slot(k), self.generation(k, *g)))
                .collect(),
            in_roll: m.in_roll.iter().map(|k| self.slot(k)).collect(),
            alive: m
                .alive
                .into_iter()
                .map(|(k, u)| (self.proc(&k), u))
                .collect(),
            exits: m.exits.iter().map(|k| self.proc(k)).collect(),
            ..m
        }
    }
}

struct Replay {
    cfg: &'static ModelCfg,
    core: Core,
    host: FakeHost,
    /// (group, index, model generation) → the core's name for that launch.
    refs: BTreeMap<ProcKey, SlotRef>,
    timers: BTreeMap<TimerKey, Epoch>,
    next_pid: u32,
    /// `reloadCmd`s so far: the n-th asks for `CFGS[n]`.
    reloads: usize,
    renumber: Renumber,
    /// Groups ever installed.
    seen: BTreeSet<String>,
    /// The model's `instGroups` and `gen` after the last step.
    installed: BTreeSet<String>,
    generations: BTreeMap<SlotKey, i64>,
    /// Exits of slots of the stage while the tool groups stopped.
    early_exits: u64,
}

impl Replay {
    fn new(cfg: &'static ModelCfg) -> Self {
        let host = testing::host();
        let app = testing::app(&toml(cfg, 0), &host);
        Self {
            cfg,
            core: Core::new(app, &host).expect("the model's config evaluates"),
            host,
            refs: BTreeMap::new(),
            timers: BTreeMap::new(),
            next_pid: 100,
            reloads: 0,
            renumber: Renumber::default(),
            seen: cfg.cfgs[0]
                .groups
                .iter()
                .map(|g| g.name.to_owned())
                .collect(),
            installed: cfg.cfgs[0]
                .groups
                .iter()
                .map(|g| g.name.to_owned())
                .collect(),
            generations: BTreeMap::new(),
            early_exits: 0,
        }
    }

    fn slot(&self, g: &str, i: u32) -> SlotRef {
        let i = self.renumber.index(g, i);
        self.core
            .slot_view(g, i)
            .unwrap_or_else(|| panic!("slot {g} #{i} does not exist"))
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
                Effect::LoadConfig { reload, job } => {
                    // What the runtime does: read the file again (it now
                    // holds the model's next configuration), validate,
                    // evaluate.
                    let next = usize::try_from(self.core.reload_state().cfg_ix).unwrap() + 1;
                    let text = toml(self.cfg, next);
                    // With an overlay, what the command asked for: the
                    // file it names, or none.
                    let overlay = job.overlay().map(|path| {
                        assert_eq!(path, OVERLAY_PATH);
                        OverlayInput {
                            name: OVERLAY_PATH,
                            text: self.cfg.overlay.expect("an overlay configuration"),
                        }
                    });
                    let result = job.load(
                        &Input {
                            config_name: "model.toml",
                            config_text: &text,
                            cli_vars: &[],
                            options: Options::default(),
                            overlay,
                        },
                        &self.host,
                    );
                    assert!(result.is_ok(), "the model's config loads: {result:?}");
                    let more = self.core.step_event(
                        Time::ZERO,
                        Event::ConfigLoaded { reload, result },
                        &self.host,
                    );
                    self.effects(more);
                }
                Effect::AddObjects { reload, .. } => {
                    let more = self.core.step_event(
                        Time::ZERO,
                        Event::ObjectsAdded {
                            reload,
                            result: Ok(()),
                        },
                        &self.host,
                    );
                    self.effects(more);
                }
                _ => {}
            }
        }
        for s in self.core.reload_state().slots {
            if let Some(v) = self.core.slot_view(&s.group, s.index) {
                if v.launches > 0 {
                    self.refs
                        .entry((s.group.clone(), s.index, v.launches))
                        .or_insert(v.slot);
                }
            }
        }
    }

    /// A group the model installs again begins a new life (see
    /// [`Renumber`]): its slots start at the core's first new index.
    fn new_lives(&mut self, m: &Model<'_>) {
        for g in &m.inst_groups {
            if self.installed.contains(g) || self.seen.insert(g.clone()) {
                continue;
            }
            let base = self
                .core
                .reload_state()
                .slots
                .iter()
                .filter(|s| s.group == *g)
                .map(|s| s.index)
                .min()
                .expect("the core has the slots of a group added again");
            // The model installs a group in the step that launches its
            // slots: the life begins with the generations before it.
            let gens = self
                .generations
                .iter()
                .filter(|((h, _), _)| h == g)
                .map(|((_, i), n)| (*i, *n))
                .collect();
            self.renumber
                .lives
                .entry(g.clone())
                .or_default()
                .push((base, gens));
        }
        self.installed.clone_from(&m.inst_groups);
        self.generations.clone_from(&m.generation);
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

    fn reload_step(&mut self, step: &ReloadStep) {
        let fx = self
            .core
            .step_reload(Time::ZERO, step, &self.host)
            .unwrap_or_else(|| {
                panic!("the model takes `{step:?}`, but it is not enabled in the core")
            });
        self.effects(fx);
    }

    fn command(&mut self, line: &str) {
        self.event(Event::Command(parse(line.as_bytes(), &Source::Queue)));
    }

    /// The scheduler's own actions, until none is enabled.
    /// A group the overlay adds: a tool group, outside the stage.
    fn is_tool(&self, g: &str) -> bool {
        self.cfg.overlay.is_some() && !self.cfg.cfgs[0].groups.iter().any(|d| d.name == g)
    }

    /// During shutdown, once the tool groups have exited, the core stops
    /// the stage: the step the model took with the others. The last
    /// `stageStopped` is the model's `finishShutdown`.
    fn stop_the_stage(&mut self) {
        let a = self.core.reload_state();
        let stage_live = a
            .slots
            .iter()
            .any(|s| !self.is_tool(&s.group) && !matches!(s.st, "stopped" | "absent"));
        if a.app == "stopping" && stage_live && self.core.internal_enabled(Internal::StageStopped) {
            self.internal(Internal::StageStopped, "the tool groups stopped");
            if self.core.internal_enabled(Internal::StopStage) {
                self.internal(Internal::StopStage, "stop the stage");
            }
        }
    }

    fn drain(&mut self) {
        loop {
            let mut acted = false;
            let slots: Vec<(String, u32)> = self
                .core
                .reload_state()
                .slots
                .into_iter()
                .map(|s| (s.group, s.index))
                .collect();
            for (g, i) in slots {
                {
                    let Some(v) = self.core.slot_view(&g, i) else {
                        continue;
                    };
                    for action in [
                        Internal::Dispatch(v.slot.slot),
                        Internal::OpDone(v.slot.slot),
                    ] {
                        if let Some(fx) = self.core.step_internal(Time::ZERO, action, &self.host) {
                            self.effects(fx);
                            acted = true;
                        }
                    }
                }
            }
            if !acted {
                break;
            }
        }
    }

    fn step(&mut self, st: &itf::State) {
        let sl = || slot_of(pick(&st.picks, "sl").expect("pick sl"));
        match st.action.as_str() {
            "stutter" | "crash" | "die" => {}
            "init" => {
                self.event(Event::Start);
                self.event(Event::ObjectsCreated(Ok(())));
            }
            "startupDone" => self.internal(Internal::StageReady, "startupDone"),
            "ready" => {
                let (g, i) = sl();
                let r = self.slot(&g, i);
                self.event(Event::Readiness(r, CheckOutcome::Ok));
            }
            "onExit" => {
                let m = tup(pick(&st.picks, "m").expect("pick m"));
                let key = self.renumber.proc(&(
                    m[0].as_str().unwrap().to_owned(),
                    u32::try_from(int(&m[1])).unwrap(),
                    u64::try_from(int(&m[2])).unwrap(),
                ));
                let r = *self
                    .refs
                    .get(&key)
                    .unwrap_or_else(|| panic!("the core never launched {key:?}"));
                let a = self.core.reload_state();
                if a.app == "stopping"
                    && !self.is_tool(&key.0)
                    && a.slots
                        .iter()
                        .find(|s| s.group == key.0 && s.index == key.1)
                        .is_some_and(|s| matches!(s.st, "starting" | "ready"))
                {
                    self.early_exits += 1;
                }
                self.event(Event::Exited(r, ExitStatus::Code(1)));
            }
            "backoffFire" => {
                let (g, i) = sl();
                let key = TimerKey::Backoff(self.slot(&g, i).slot);
                let epoch = *self
                    .timers
                    .get(&key)
                    .expect("the core set a backoff timer for the slot");
                self.event(Event::Timer(key, epoch));
            }
            "stopCmd" => {
                let (g, i) = sl();
                let i = self.renumber.index(&g, i);
                self.command(&format!("stop {g} #{i}"));
            }
            "startCmd" => {
                let (g, i) = sl();
                let i = self.renumber.index(&g, i);
                self.command(&format!("start {g} #{i}"));
            }
            "reloadCmd" => {
                self.reloads += 1;
                match self.cfg.overlay {
                    None => self.command("reload"),
                    Some(_) if self.reloads % 2 == 1 => {
                        self.command(&format!("reload overlay={OVERLAY_PATH}"));
                    }
                    Some(_) => self.command("reload no-overlay"),
                }
            }
            "shutdown" => {
                self.command("shutdown");
                // The model stops every slot in the same step; the core
                // stops its one stage.
                if self.core.internal_enabled(Internal::StopStage) {
                    self.internal(Internal::StopStage, "shutdown");
                }
            }
            "finishShutdown" => {
                // With tool groups, the core may still have the stage to
                // stop: every slot of it exited while the tools stopped.
                self.internal(Internal::StageStopped, "finishShutdown");
                for _ in 0..4 {
                    if self.core.internal_enabled(Internal::StopStage) {
                        self.internal(Internal::StopStage, "finishShutdown");
                    } else if self.core.internal_enabled(Internal::StageStopped) {
                        self.internal(Internal::StageStopped, "finishShutdown");
                    } else {
                        break;
                    }
                }
            }
            "reloadRemove" => self.reload_step(&ReloadStep::Remove),
            "removeDone" => self.reload_step(&ReloadStep::RemoveDone),
            "rollStep" => {
                let group = pick(&st.picks, "g")
                    .expect("pick g")
                    .as_str()
                    .unwrap()
                    .to_owned();
                let batch = set(pick(&st.picks, "batch").expect("pick batch"))
                    .iter()
                    .map(|s| self.renumber.index(&group, slot_of(s).1))
                    .collect();
                self.reload_step(&ReloadStep::Roll {
                    group,
                    batch: Some(batch),
                });
            }
            "rollDone" => self.reload_step(&ReloadStep::RollDone),
            "reloadScale" => self.reload_step(&ReloadStep::Scale),
            "reloadAdd" => self.reload_step(&ReloadStep::Add),
            "destroyObj" | "destroyKnown" => {
                let o = pick(&st.picks, "o").expect("pick o").as_str().unwrap();
                self.reload_step(&ReloadStep::DestroyObj(o.to_owned()));
            }
            "destroyDone" => self.reload_step(&ReloadStep::DestroyDone),
            other => panic!("unknown model action `{other}`"),
        }
        self.drain();
        if self.cfg.overlay.is_some() {
            self.stop_the_stage();
            self.drain();
        }
    }

    /// The model's guards of the reload steps, evaluated on the model's
    /// state, against the core's: the core must be ready to take a step
    /// exactly when the model is, or `Core::handle` (which runs the steps
    /// until none is enabled) would act early or stall.
    fn guards(&self, m: &Model<'_>) -> Vec<String> {
        let mut out = Vec::new();
        let mut cmp = |what: String, model: bool, core: bool| {
            if model != core {
                out.push(format!("guard {what}: model {model}, core {core}"));
            }
        };
        let on = |step: ReloadStep| self.core.reload_enabled(&step);
        cmp(
            "reloadRemove".into(),
            m.phase == "remove",
            on(ReloadStep::Remove),
        );
        cmp(
            "reloadScale".into(),
            m.phase == "scale",
            on(ReloadStep::Scale),
        );
        cmp("reloadAdd".into(), m.phase == "add", on(ReloadStep::Add));
        cmp(
            "removeDone".into(),
            m.phase == "removing"
                && m.st
                    .iter()
                    .all(|((g, _), s)| m.inst_groups.contains(g) || *s == "absent"),
            on(ReloadStep::RemoveDone),
        );
        for g in self.cfg.groups {
            cmp(
                format!("rollStep({g})"),
                m.phase == "roll"
                    && m.inst_groups.contains(*g)
                    && m.active_roll(g) == 0
                    && m.stale(g).iter().any(|i| m.st(g, *i) == "ready"),
                on(ReloadStep::Roll {
                    group: (*g).to_owned(),
                    batch: None,
                }),
            );
        }
        cmp(
            "rollDone".into(),
            m.phase == "roll"
                && m.inst_groups
                    .iter()
                    .all(|g| m.stale(g).is_empty() && m.active_roll(g) == 0),
            on(ReloadStep::RollDone),
        );
        let wanted: BTreeSet<String> = self.cfg.cfgs[m.cfg_ix]
            .objs
            .iter()
            .map(|o| (*o).to_owned())
            .collect();
        cmp(
            "destroyDone".into(),
            m.phase == "destroy"
                && m.objs == wanted
                && m.st.iter().all(|(k, s)| {
                    *s != "starting" && !(*s == "stopping" && *m.after[k] == "launch")
                }),
            on(ReloadStep::DestroyDone),
        );
        // `destroyObj`: the core waits for an exit to be reported, so it
        // agrees with the model once none is outstanding, and never
        // destroys what the model would keep.
        let model: BTreeSet<String> = if m.phase == "destroy" {
            m.destroyable(self.cfg)
        } else {
            BTreeSet::new()
        };
        for o in &m.objs {
            let core = on(ReloadStep::DestroyObj(o.clone()));
            if m.exits.is_empty() {
                cmp(format!("destroyObj({o})"), model.contains(o), core);
            } else if core && !model.contains(o) {
                cmp(format!("destroyObj({o})"), false, core);
            }
        }
        out
    }

    /// The differences between the model's state and the core's.
    fn diff(&self, v: &Value, m: &Model<'_>) -> Vec<String> {
        let a = self.core.reload_state();
        let mut out = Vec::new();
        let mut cmp = |what: String, model: String, core: String| {
            if model != core {
                out.push(format!("{what}: model {model}, core {core}"));
            }
        };
        cmp("app".into(), m.app.into(), a.app.into());
        cmp("phase".into(), m.phase.into(), a.phase.into());
        cmp(
            "objs".into(),
            format!("{:?}", m.objs),
            format!("{:?}", a.objs),
        );
        cmp("cfgIx".into(), m.cfg_ix.to_string(), a.cfg_ix.to_string());
        cmp(
            "pending".into(),
            v["pending"].to_string(),
            a.pending.to_string(),
        );
        cmp(
            "cmds".into(),
            int(&v["cmds"]).to_string(),
            a.cmds.to_string(),
        );
        for (name, core) in [
            ("launchWhileStopping", a.launch_while_stopping),
            ("deletedKept", a.deleted_kept),
            ("unexpectedExit", a.unexpected_exit),
        ] {
            cmp(name.into(), v[name].to_string(), core.to_string());
        }
        let faults = u64::try_from(int(&v["faults"])).unwrap();
        // A slot of the stage that exits while the tool groups stop is a
        // fault to the core, which has not asked it to stop yet, and not
        // to the model, which has (see `stop_the_stage`).
        if a.faults.saturating_sub(self.early_exits) > faults {
            cmp(
                "faults (at most)".into(),
                faults.to_string(),
                a.faults.to_string(),
            );
        }
        let installed: BTreeSet<String> = a
            .groups
            .iter()
            .filter(|g| g.installed)
            .map(|g| g.name.clone())
            .collect();
        cmp(
            "instGroups".into(),
            format!("{:?}", m.inst_groups),
            format!("{installed:?}"),
        );
        for g in a.groups.iter().filter(|g| g.installed) {
            if !m.inst_groups.contains(&g.name) {
                continue;
            }
            cmp(
                format!("inst[{}].uses", g.name),
                format!("{:?}", m.inst_uses(&g.name)),
                format!("{:?}", g.uses),
            );
            cmp(
                format!("inst[{}].count", g.name),
                int(&m.inst[&g.name]["count"]).to_string(),
                g.count.to_string(),
            );
        }
        // The model stops every slot at once; the core stops the tool
        // groups first and the stage once they have exited (spec §6.3).
        // Until then a slot of the stage is still starting or ready, or
        // still in backoff (whose timer no longer fires: the app is not
        // running), where the model has it stopping or stopped.
        let tools_first = a.app == "stopping"
            && a.slots
                .iter()
                .any(|s| self.is_tool(&s.group) && !matches!(s.st, "stopped" | "absent"));
        for (key, st) in &m.st {
            let (g, i) = key;
            let slot = a.slots.iter().find(|s| s.group == *g && s.index == *i);
            let what = format!("{g}#{i}");
            let waits = tools_first
                && !self.is_tool(g)
                && slot.is_some_and(|s| {
                    matches!(
                        (st.as_str().unwrap(), s.st),
                        ("stopping", "starting" | "ready") | ("stopped", "backoff")
                    )
                });
            if waits {
                continue;
            }
            cmp(
                format!("st[{what}]"),
                st.as_str().unwrap().into(),
                slot.map_or("absent", |s| s.st).into(),
            );
            cmp(
                format!("inRoll[{what}]"),
                m.in_roll.contains(key).to_string(),
                slot.is_some_and(|s| s.in_roll).to_string(),
            );
            let Some(slot) = slot else { continue };
            cmp(
                format!("gen[{what}]"),
                m.generation[key].to_string(),
                slot.generation.to_string(),
            );
            if *st == "stopping" {
                cmp(
                    format!("after[{what}]"),
                    m.after[key].as_str().unwrap().into(),
                    slot.after.into(),
                );
            }
            let ver = int(m.ver[key]);
            if slot.generation > 0 {
                cmp(
                    format!("ver[{what}]"),
                    format!("v{ver}"),
                    slot.argv.get(1).cloned().unwrap_or_default(),
                );
            }
            if let Some(group) = a.groups.iter().find(|x| x.name == *g && x.installed) {
                if m.inst_groups.contains(g) && slot.generation > 0 {
                    cmp(
                        format!("ver[{what}] is the installed one"),
                        (ver == m.inst_ver(g)).to_string(),
                        (slot.def_ver == group.def_ver).to_string(),
                    );
                }
            }
        }
        // The model's `alive ∪ exits` is the core's table of processes
        // spawned and not yet reported as exited.
        let model_live: BTreeSet<ProcKey> = m
            .alive
            .keys()
            .cloned()
            .chain(m.exits.iter().cloned())
            .collect();
        let core_live: BTreeSet<ProcKey> = a
            .live
            .iter()
            .map(|p| (p.group.clone(), p.index, p.generation))
            .collect();
        cmp(
            "alive ∪ exits".into(),
            format!("{model_live:?}"),
            format!("{core_live:?}"),
        );
        for p in &a.live {
            if let Some(uses) = m.alive.get(&(p.group.clone(), p.index, p.generation)) {
                cmp(
                    format!("uses of {}#{} gen {}", p.group, p.index, p.generation),
                    format!("{uses:?}"),
                    format!("{:?}", p.uses),
                );
            }
        }
        out
    }
}

/// Replays one trace. Returns the first divergence, if any.
fn replay(trace: &Trace) -> Result<(), String> {
    let cfg = config_for(&trace.name);
    let mut r = Replay::new(cfg);
    for (i, st) in trace.states.iter().enumerate() {
        r.step(st);
        let raw = Model::read(&st.v);
        r.new_lives(&raw);
        let m = r.renumber.model(raw);
        let mut diff = r.diff(&st.v, &m);
        if diff.is_empty() {
            diff = r.guards(&m);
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
    let mut seen = BTreeSet::new();
    let mut failures = Vec::new();
    for t in traces {
        seen.extend(t.states.iter().map(|s| action_name(&s.action)));
        match std::panic::catch_unwind(|| replay(t)) {
            Ok(Ok(())) => {}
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
    seen
}

/// True if the trace takes `backoffFire` for a slot that the
/// configuration in force no longer has: its group is not installed, or
/// its index is beyond the group's count. The model then makes the slot
/// absent instead of launching it. `spec/README.md` calls this
/// unreachable; it is not: between `reloadCmd` and `reloadRemove` (or
/// `reloadScale`), a slot of a group the new configuration drops (or
/// shrinks) can be in backoff, and its timer can fire.
fn backoff_of_a_leaving_slot(t: &Trace) -> bool {
    t.states.windows(2).any(|w| {
        let (before, after) = (&w[0], &w[1]);
        if after.action != "backoffFire" {
            return false;
        }
        let Some(sl) = pick(&after.picks, "sl") else {
            return false;
        };
        let key = slot_of(sl);
        let m = Model::read(&before.v);
        let stays =
            m.inst_groups.contains(&key.0) && i64::from(key.1) < int(&m.inst[&key.0]["count"]);
        !stays && m.st(&key.0, key.1) == "backoff"
    })
}

/// True if the trace reaches the `destroy` phase while a process is
/// still alive that uses an object no definition wants any more: an
/// operator's `stop` during the reload left a process of the old
/// definition stopping, which the rolling restart does not wait for.
/// Only the live process keeps the object from being destroyed (C-7d),
/// and the replay's guard for `destroyObj` checks that the core agrees.
fn doomed_object_of_a_live_process(t: &Trace) -> bool {
    let cfg = config_for(&t.name);
    t.states.iter().any(|st| {
        let m = Model::read(&st.v);
        if m.phase != "destroy" {
            return false;
        }
        let wanted: BTreeSet<&str> = cfg.cfgs[m.cfg_ix].objs.iter().copied().collect();
        m.objs.iter().any(|o| {
            !wanted.contains(o.as_str())
                && !m.inst_groups.iter().any(|g| m.inst_uses(g).contains(o))
                && m.alive.values().any(|uses| uses.contains(o))
        })
    })
}

fn fixed_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/conformance/traces/reload")
}

/// verifies: C-7, C-7a, C-7d, C-7g, C-7h, P-9a, P-9c, S-5a, S-9; spec: §9, §7.7
#[test]
fn fixed_traces_replay_step_for_step() {
    let mut traces = itf::load_dir(&fixed_dir());
    assert!(
        !traces.is_empty(),
        "no fixed traces in {}",
        fixed_dir().display()
    );
    // Traces kept for a scenario of their own; `--regen` leaves them be.
    let pinned = itf::load_dir(&fixed_dir().join("pinned"));
    assert!(
        pinned.iter().any(backoff_of_a_leaving_slot),
        "no pinned trace fires the backoff of a slot that has left the configuration"
    );
    assert!(
        pinned.iter().any(doomed_object_of_a_live_process),
        "no pinned trace reaches `destroy` with a live process on an object to destroy"
    );
    traces.extend(pinned);
    let seen = replay_all(&traces);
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

/// Replays every trace in `$PINOUT_RELOAD_ITF_DIR` (fresh seeds; nightly).
#[test]
#[ignore = "needs PINOUT_RELOAD_ITF_DIR; run by `cargo xtask replay --fresh <n>`"]
fn fresh_traces_replay_step_for_step() {
    let Some(dir) = crate::trace_dir("PINOUT_RELOAD_ITF_DIR") else {
        return;
    };
    let n = itf::for_batches(Path::new(&dir), 50, |traces| {
        replay_all(traces);
    });
    assert!(n > 0, "no traces in {dir}");
    eprintln!("replayed {n} reload traces");
}

/// Rebuilds the fixed trace set from the raw traces in
/// `$PINOUT_RELOAD_ITF_DIR`: for each model configuration, distinct
/// traces, the longest and an even spread of the rest, cut after their
/// first stutter step; plus, for every action of the model, a trace that
/// takes it.
#[test]
#[ignore = "needs PINOUT_RELOAD_ITF_DIR; run by `cargo xtask replay --regen`"]
fn regenerate_fixed_traces() {
    let Some(dir) = crate::trace_dir("PINOUT_RELOAD_ITF_DIR") else {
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
            let actions = t.states.iter().map(|s| action_name(&s.action)).collect();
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
        // Every action this configuration takes in any raw trace.
        for a in ACTIONS {
            if picked.iter().any(|k| all[*k].1.contains(*a)) {
                continue;
            }
            if let Some(k) = all.iter().rposition(|t| t.1.contains(*a)) {
                picked.insert(k);
            }
        }
        for (k, idx) in picked.into_iter().enumerate() {
            let file = out.join(format!("{}-{k:02}.itf.json", cfg.name));
            std::fs::write(file, &all[idx].2).unwrap();
        }
    }
}
