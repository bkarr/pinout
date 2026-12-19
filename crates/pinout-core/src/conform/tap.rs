//! Conformance with `spec/tap.qnt` (DESIGN §15.3): the model's
//! invariants under the model's names, the projection of the core's tap
//! state onto the model's variables, and the model's *environment*.
//!
//! The model has two kinds of variable:
//!
//! | pinout's (compared with the core) | the environment's (simulated by [`Env`]) |
//! |---|---|
//! | `phase`, `teeRunning`, `pending`, `desiredTarget`, `desiredHeld` | `orig`, `tapQ`, `copyQ`, `inHand`, `delivered`, `written`, `target`, `held`, `nextSeq`, `mailbox`, `restarts` |
//!
//! The core holds no queue and no writer, so most invariants speak about
//! things it cannot see. [`Env`] is the model's environment as data: the
//! writers (which apply the messages pinout really sent, in order), the
//! tee, the consumer, and the queues as ideal FIFOs. Every invariant is a
//! function of the core and an environment. The test harness keeps an
//! environment for the first queue tap of a run, lets a little traffic
//! flow before every event, and checks all of them after it; the
//! conformance tests drive one by a model trace.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::app::{AppState, Core};
use crate::managed::proto::Out;
use crate::managed::tap::{TapPhase, TapStep};
use crate::managed::{MsgKind, Owner};

/// An item a writer wrote: the model's `Item`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Item {
    /// The writer.
    pub w: String,
    /// Its sequence number.
    pub seq: u64,
}

/// A message from pinout that a writer has not applied yet: the model's
/// `Msg`, with the id the acknowledgement must carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    /// The message id.
    pub id: u64,
    /// `set`, `hold` or `release`.
    pub kind: &'static str,
    /// For `set`: `tap` or `orig`. Otherwise empty.
    pub dest: &'static str,
}

/// A writer process of the model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Writer {
    /// `target` is the tap queue.
    pub target_tap: bool,
    /// `held`.
    pub held: bool,
    /// `nextSeq`.
    pub next_seq: u64,
    /// `mailbox`.
    pub mailbox: VecDeque<Msg>,
    /// False between an exit and the end of the next handshake. The model
    /// restarts a writer in one step, so there it is always true.
    pub alive: bool,
    /// The settings that name the tapped queue.
    pub settings: Vec<String>,
    /// The model's `not(reachable)`: the process runs on, but its channel
    /// to pinout has closed. Cleared by its next launch.
    pub unreachable: bool,
    /// The target and hold state a handshake in progress has given so far.
    launching: Option<(bool, bool)>,
}

/// The environment of `spec/tap.qnt`.
#[derive(Debug, Clone, Default)]
pub struct Env {
    /// Logical name of the tapped queue.
    pub object: String,
    /// Physical name of the tap queue, once there is a tap.
    pub tap_queue: String,
    /// `orig`.
    pub orig: Vec<Item>,
    /// `tapQ`.
    pub tap_q: Vec<Item>,
    /// `copyQ`.
    pub copy_q: Vec<Item>,
    /// `inHand`.
    pub in_hand: Option<Item>,
    /// `delivered`.
    pub delivered: Vec<Item>,
    /// `written`.
    pub written: BTreeSet<Item>,
    /// The writers, by name.
    pub writers: BTreeMap<String, Writer>,
    /// The tee process runs.
    pub tee: bool,
    /// A tap was started.
    pub tapped: bool,
    /// `N_ITEMS`; `None` for writers that never run out.
    pub n_items: Option<u64>,
    /// An unordered tap or untap was asked for, so `fifoPerWriter` is not
    /// promised (MP-9c).
    pub reorder_allowed: bool,
}

/// The name of a writer slot in an [`Env`].
#[must_use]
pub fn writer_name(group: &str, index: u32) -> String {
    format!("{group}#{index}")
}

impl Env {
    /// An environment for a tap of `object`, with no writers yet.
    #[must_use]
    pub fn new(object: &str) -> Self {
        Self {
            object: object.to_owned(),
            ..Self::default()
        }
    }

    /// Adds a live writer that writes to the original queue.
    pub fn add_writer(&mut self, name: &str, settings: Vec<String>) {
        self.writers
            .entry(name.to_owned())
            .or_insert_with(|| Writer {
                alive: true,
                settings,
                ..Writer::default()
            });
    }

    /// `Effect::StartTap` was carried out: T exists and the tee runs.
    pub fn tap_started(&mut self, tap_queue: &str) {
        tap_queue.clone_into(&mut self.tap_queue);
        self.tee = true;
        self.tapped = true;
    }

    /// `Effect::StopTap` was carried out.
    pub fn tap_stopped(&mut self) {
        self.tee = false;
    }

    /// The model's `tapEmpty`.
    #[must_use]
    pub fn tap_empty(&self) -> bool {
        self.tap_q.is_empty() && self.in_hand.is_none()
    }

    /// A line pinout sent to a writer arrives. A handshake (`welcome` …
    /// `settings-end`) starts the writer with the settings it carries; a
    /// `set` of a watched setting, a `hold` and a `release` go into the
    /// mailbox. True if the line was one of these.
    pub fn on_line(&mut self, writer: &str, line: &str) -> bool {
        let tap_queue = self.tap_queue.clone();
        let Some(w) = self.writers.get_mut(writer) else {
            return false;
        };
        let to_tap = |value: &str| !tap_queue.is_empty() && value == tap_queue;
        match Out::parse(line) {
            Out::Welcome(_) => {
                w.mailbox.clear();
                w.launching = Some((false, false));
                true
            }
            Out::Setting { name, value } => {
                if let Some(l) = w.launching.as_mut() {
                    if w.settings.contains(&name) {
                        l.0 = to_tap(&value);
                    }
                }
                true
            }
            Out::SettingsEnd => {
                if let Some((target, held)) = w.launching.take() {
                    w.target_tap = target;
                    w.held = held;
                    w.alive = true;
                    w.unreachable = false;
                }
                true
            }
            Out::Hold(id) => {
                if let Some(l) = w.launching.as_mut() {
                    l.1 = true;
                } else {
                    w.mailbox.push_back(Msg {
                        id,
                        kind: "hold",
                        dest: "",
                    });
                }
                true
            }
            Out::Release(id) => {
                w.mailbox.push_back(Msg {
                    id,
                    kind: "release",
                    dest: "",
                });
                true
            }
            Out::Set { id, name, value } if w.settings.contains(&name) => {
                w.mailbox.push_back(Msg {
                    id,
                    kind: "set",
                    dest: if to_tap(&value) { "tap" } else { "orig" },
                });
                true
            }
            _ => false,
        }
    }

    /// The id of the message the writer would handle next.
    #[must_use]
    pub fn next_message(&self, writer: &str) -> Option<u64> {
        self.writers.get(writer)?.mailbox.front().map(|m| m.id)
    }

    /// The model's `handle(w)`: apply the oldest message. Returns the
    /// `ack` line to send to pinout.
    pub fn handle(&mut self, writer: &str) -> Option<String> {
        let w = self.writers.get_mut(writer)?;
        let m = w.mailbox.pop_front()?;
        match m.kind {
            "set" => w.target_tap = m.dest == "tap",
            "hold" => w.held = true,
            _ => w.held = false,
        }
        Some(format!("ack {}", m.id))
    }

    /// The writer answers message `id` out of turn, or refuses it: it
    /// leaves the mailbox, applied or not.
    pub fn answer(&mut self, writer: &str, id: u64, apply: bool) {
        let Some(w) = self.writers.get_mut(writer) else {
            return;
        };
        let Some(at) = w.mailbox.iter().position(|m| m.id == id) else {
            return;
        };
        let Some(m) = w.mailbox.remove(at) else {
            return;
        };
        if apply {
            match m.kind {
                "set" => w.target_tap = m.dest == "tap",
                "hold" => w.held = true,
                _ => w.held = false,
            }
        }
    }

    /// The model's `loseChannel(w)`: the writer's channel closes and the
    /// process runs on, writing where it was last told to. Its unread
    /// messages are lost.
    pub fn lose_channel(&mut self, writer: &str) {
        if let Some(w) = self.writers.get_mut(writer) {
            w.unreachable = true;
            w.mailbox.clear();
        }
    }

    /// The writer's process is gone: its unread messages are lost.
    pub fn down(&mut self, writer: &str) {
        if let Some(w) = self.writers.get_mut(writer) {
            w.alive = false;
            w.mailbox.clear();
            w.launching = None;
        }
    }

    /// True if the model's `write(w)` is enabled.
    #[must_use]
    pub fn can_write(&self, writer: &str) -> bool {
        self.writers
            .get(writer)
            .is_some_and(|w| w.alive && !w.held && self.n_items.is_none_or(|n| w.next_seq < n))
    }

    /// The model's `write(w)`.
    pub fn write(&mut self, writer: &str) -> bool {
        if !self.can_write(writer) {
            return false;
        }
        let Some(w) = self.writers.get_mut(writer) else {
            return false;
        };
        let item = Item {
            w: writer.to_owned(),
            seq: w.next_seq,
        };
        w.next_seq = w.next_seq.saturating_add(1);
        self.written.insert(item.clone());
        if w.target_tap {
            self.tap_q.push(item);
        } else {
            self.orig.push(item);
        }
        true
    }

    /// The model's `teeTake`.
    pub fn tee_take(&mut self) -> bool {
        if !self.tee || self.in_hand.is_some() || self.tap_q.is_empty() {
            return false;
        }
        self.in_hand = Some(self.tap_q.remove(0));
        true
    }

    /// The model's `teeForward(keep)`.
    pub fn tee_forward(&mut self, keep: bool) -> bool {
        if !self.tee {
            return false;
        }
        let Some(item) = self.in_hand.take() else {
            return false;
        };
        if keep {
            self.copy_q.push(item.clone());
        }
        self.orig.push(item);
        true
    }

    /// The model's `consume`.
    pub fn consume(&mut self) -> bool {
        if self.orig.is_empty() {
            return false;
        }
        let item = self.orig.remove(0);
        self.delivered.push(item);
        true
    }

    /// Lets the tee forward everything that is in T.
    pub fn drain(&mut self) {
        while self.tee_forward(true) || self.tee_take() {}
    }

    /// A little traffic: every writer that can writes one item, the tee
    /// forwards the item in hand and takes the next, the consumer takes
    /// one item.
    pub fn tick(&mut self) {
        let names: Vec<String> = self.writers.keys().cloned().collect();
        for w in &names {
            self.write(w);
        }
        self.tee_forward(true);
        self.tee_take();
        self.consume();
    }
}

/// The core's tap state projected onto the variables of `spec/tap.qnt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbstractTap {
    /// The tap id.
    pub id: u64,
    /// `phase`.
    pub phase: &'static str,
    /// `teeRunning`: the tee has been started and not yet stopped.
    pub tee_running: bool,
    /// `desiredTarget` of every writer: `orig` or `tap`.
    pub desired_target: &'static str,
    /// `desiredHeld` of every writer.
    pub desired_held: bool,
    /// `pending`: messages outstanding, by writer name; writers with
    /// none are left out.
    pub pending: BTreeMap<String, usize>,
    /// The tap messages outstanding, in the order sent: writer name, id,
    /// kind, and the destination of a `set`.
    pub outstanding: Vec<(String, u64, &'static str, &'static str)>,
    /// A writer refused a step of the untap (not in the model).
    pub suspended: bool,
    /// Shutdown has ended the protocol (not in the model).
    pub ending: bool,
    /// Per-writer order is not promised: `unordered` was asked for, or a
    /// failed tap is being reverted (MP-9c; not in the model).
    pub reorder: bool,
    /// Physical name of the tap queue.
    pub tap_queue: String,
    /// Physical name of the copy queue.
    pub copy_queue: String,
    /// Physical name of the tapped queue.
    pub orig: String,
}

impl Core {
    /// The model's `reachable(w)` for the writer of instance `index` of
    /// `group`: false while its process runs with a closed channel.
    #[must_use]
    pub fn writer_reachable(&self, group: &str, index: u32) -> bool {
        let Some(v) = self.slot_view(group, index) else {
            return true;
        };
        self.slots
            .get(&v.slot.slot)
            .is_none_or(|s| s.pid.is_none() || s.managed.channel != crate::managed::Channel::Closed)
    }

    /// The projection of the tap on `object` onto the model's variables.
    #[must_use]
    pub fn abstract_tap(&self, object: &str) -> Option<AbstractTap> {
        let t = self.mg.taps.values().find(|t| t.object == object)?;
        let mut pending: BTreeMap<String, usize> = BTreeMap::new();
        let mut outstanding = Vec::new();
        for (id, o) in &self.mg.outstanding {
            if o.owner != Owner::Tap(t.id) {
                continue;
            }
            let name = self.label(o.slot).map_or_else(
                || format!("slot {}", o.slot.0),
                |l| writer_name(&l.group, l.index),
            );
            let n = pending.entry(name.clone()).or_default();
            *n = n.saturating_add(1);
            let (kind, dest) = match &o.kind {
                MsgKind::Set { value, .. } if *value == t.tap_q => ("set", "tap"),
                MsgKind::Set { .. } => ("set", "orig"),
                MsgKind::Hold => ("hold", ""),
                MsgKind::Release => ("release", ""),
            };
            outstanding.push((name, *id, kind, dest));
        }
        Some(AbstractTap {
            id: t.id,
            phase: t.phase.model_name(),
            tee_running: !matches!(t.phase, TapPhase::Creating | TapPhase::Stopping),
            desired_target: if t.target_tap { "tap" } else { "orig" },
            desired_held: t.held,
            pending,
            outstanding,
            suspended: !t.refused.is_empty(),
            ending: t.ending,
            reorder: t.reorder,
            tap_queue: t.tap_q.clone(),
            copy_queue: t.copy_q.clone(),
            orig: t.orig.clone(),
        })
    }
}

fn to_set(l: &[Item]) -> BTreeSet<&Item> {
    l.iter().collect()
}

/// The model's `perWriterOrdered`.
#[must_use]
pub fn per_writer_ordered(l: &[Item]) -> bool {
    let mut last: BTreeMap<&str, u64> = BTreeMap::new();
    for item in l {
        if let Some(prev) = last.insert(item.w.as_str(), item.seq) {
            if prev >= item.seq {
                return false;
            }
        }
    }
    true
}

/// The phase as the model has it: a tap that is gone is `done`, one that
/// never was is `idle`.
fn phase(core: &Core, env: &Env) -> &'static str {
    match core.abstract_tap(&env.object) {
        Some(t) => t.phase,
        None if env.tapped => "done",
        None => "idle",
    }
}

/// No item reaches the consumer twice.
#[must_use]
pub fn noDuplicates(_: &Core, env: &Env) -> bool {
    env.delivered.len() == to_set(&env.delivered).len()
}

/// MP-9: each writer's items reach the original consumers in the order
/// written.
#[must_use]
pub fn fifoPerWriter(_: &Core, env: &Env) -> bool {
    per_writer_ordered(&env.delivered) && per_writer_ordered(&env.orig)
}

/// The observer sees each writer's items in order too.
#[must_use]
pub fn copyOrdered(_: &Core, env: &Env) -> bool {
    per_writer_ordered(&env.copy_q)
}

/// Every item written is in exactly one place: delivered, the original
/// queue, the tap queue, or the tee's hand.
#[must_use]
pub fn conservation(_: &Core, env: &Env) -> bool {
    let places = || {
        env.delivered
            .iter()
            .chain(&env.orig)
            .chain(&env.tap_q)
            .chain(env.in_hand.as_ref())
    };
    let all: BTreeSet<&Item> = places().collect();
    all.len() == env.written.len()
        && all.iter().all(|i| env.written.contains(*i))
        && places().count() == env.written.len()
}

/// Items never sit in the tap queue with no tee to forward them.
#[must_use]
pub fn noStranded(core: &Core, env: &Env) -> bool {
    env.tap_empty()
        || core
            .abstract_tap(&env.object)
            .is_some_and(|t| t.tee_running)
}

/// After untap: tap queue gone, every writer back on the original, none
/// held.
#[must_use]
pub fn cleanAfterUntap(core: &Core, env: &Env) -> bool {
    if phase(core, env) != "done" {
        return true;
    }
    let desired = core
        .abstract_tap(&env.object)
        .is_none_or(|t| t.desired_target == "orig" && !t.desired_held);
    env.tap_empty()
        && desired
        && env
            .writers
            .values()
            .all(|w| !w.alive || (!w.target_tap && !w.held))
}

/// Copies are only of items that went through the tee.
#[must_use]
pub fn copyFromTee(_: &Core, env: &Env) -> bool {
    let through: BTreeSet<&Item> = env.delivered.iter().chain(&env.orig).collect();
    env.copy_q.iter().all(|i| through.contains(i))
}

/// The model's `finished`.
#[must_use]
pub fn finished(core: &Core, env: &Env) -> bool {
    phase(core, env) == "done"
        && env
            .writers
            .values()
            .all(|w| env.n_items.is_some_and(|n| w.next_seq >= n))
        && env.orig.is_empty()
        && env.tap_empty()
}

/// Some action other than a restart is enabled, or the run is finished:
/// no stall, e.g. pinout waiting for ever for an acknowledgement. A
/// writer between two launches counts as progress (its handshake is on
/// the way), so does a writer out of reach (pinout relaunches it), and so
/// does an untap a writer has refused (it waits for the
/// operator by design).
#[must_use]
pub fn canProgress(core: &Core, env: &Env) -> bool {
    let tap = core.abstract_tap(&env.object);
    let enabled = |step| core.tap_step_enabled(&env.object, step);
    let pinout = match phase(core, env) {
        "idle" | "tapped" => true,
        "tapping" => enabled(TapStep::TapComplete),
        "holding" => enabled(TapStep::HoldComplete),
        "switching" => enabled(TapStep::SwitchComplete),
        "releasing" => enabled(TapStep::ReleaseComplete) && env.tap_empty(),
        "draining" | "draining_after" => env.tap_empty(),
        _ => false,
    };
    finished(core, env)
        || pinout
        || tap.is_some_and(|t| t.suspended)
        || env.writers.keys().any(|w| env.can_write(w))
        || env
            .writers
            .values()
            .any(|w| !w.alive || w.unreachable || !w.mailbox.is_empty())
        || (env.tee && (env.in_hand.is_some() || !env.tap_q.is_empty()))
        || !env.orig.is_empty()
}

/// A tap invariant by name.
pub type Invariant = (&'static str, fn(&Core, &Env) -> bool);

/// The invariants of `spec/tap.qnt` (its `safety`), by name.
pub const INVARIANTS: &[Invariant] = &[
    ("noDuplicates", noDuplicates),
    ("fifoPerWriter", fifoPerWriter),
    ("copyOrdered", copyOrdered),
    ("conservation", conservation),
    ("noStranded", noStranded),
    ("cleanAfterUntap", cleanAfterUntap),
    ("copyFromTee", copyFromTee),
    ("canProgress", canProgress),
];

/// The names of the tap invariants that do not hold. The model has no
/// shutdown, so outside `Running` nothing is checked; and after an
/// unordered untap `fifoPerWriter` is not promised (MP-9c).
#[must_use]
pub fn violations(core: &Core, env: &Env) -> Vec<&'static str> {
    if core.state != AppState::Running {
        return Vec::new();
    }
    INVARIANTS
        .iter()
        .filter(|(name, _)| !(env.reorder_allowed && *name == "fifoPerWriter"))
        .filter(|(_, f)| !f(core, env))
        .map(|(n, _)| *n)
        .collect()
}
