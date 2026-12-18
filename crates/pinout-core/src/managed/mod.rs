//! Managed processes (spec §10, DESIGN §10): the per-slot state machine
//! of the managed channel, settings, readiness, liveness, status and
//! metrics. Queue taps and output taps are in [`tap`]; the line grammar
//! is in [`proto`].
//!
//! # The runtime's part
//!
//! The runtime owns the socket and nothing else. For a launch whose plan
//! has `settings`, it gives the child a stream socket as fd 3 and forwards
//! every line it reads as [`Event::ManagedLine`](crate::Event), and
//! end-of-file as [`Event::ManagedClosed`](crate::Event). It writes the
//! lines of [`Effect::ManagedSend`]. Everything else is decided here.
//!
//! # A launch
//!
//! ```text
//! Spawned ──► await hello (10 s) ──hello──► welcome, setting…, [hold 0], settings-end
//!                  │                              │
//!                  └─ timeout, or EOF: the        ├─ `ready.notify`: await `ready` (notify_timeout)
//!                     start fails                 └─ then Effect::AwaitReady (the ready check, the
//!                                                    on-ready actions), as for any instance
//! ```
//!
//! # Settings (spec §10.3)
//!
//! A slot's *desired* settings are its plan's rendered values, with the
//! values changed by `set` on top, and the tap queue's name on top of
//! those for a setting a tap has switched ([`tap`]). A `set`, `hold` or
//! `release` changes the desired value at once and is *outstanding* until
//! the process answers `ack` or `nack`, or 10 s pass. A relaunch sends
//! the desired values and completes what was outstanding to the process
//! before: `spec/tap.qnt` shows that anything else breaks taps.

pub mod proto;
pub mod tap;

use std::collections::BTreeMap;
use std::time::Duration;

use indexmap::IndexMap;

use self::proto::{Caps, In, Out, VERSION, negotiate};
use self::tap::{OutTap, Tap};
use crate::app::{AppState, Core, Cx};
use crate::control::sched::{done, send};
use crate::control::{Reply, ReplyTo, Selector};
use crate::event::{Effect, Epoch, SlotId, SlotRef, Time, TimerKey};
use crate::model::LogLevel;
use crate::plan::{StepPlan, StepPlanAction};
use crate::slot::{Slot, SlotState, Task};

/// Time a managed process has to send `hello` (spec §10.2).
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Time a live process has to answer `set`, `hold` or `release` (spec
/// §10.3).
pub const ACK_TIMEOUT: Duration = Duration::from_secs(10);
/// `status`, `metric` and unknown messages accepted per second and
/// instance; the rest is dropped and counted (MP-6).
pub const RATE_PER_SECOND: u64 = 50;
/// Most metric names kept per instance.
pub const MAX_METRICS: usize = 64;

/// One token, in the bucket's unit.
const TOKEN: u64 = 1000;
/// A full bucket: one second's worth.
const BUCKET: u64 = RATE_PER_SECOND.saturating_mul(TOKEN);

/// The channel of the current launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) enum Channel {
    /// No managed channel: the group is not managed, or there is no
    /// process.
    #[default]
    None,
    /// The process runs; `hello` has not come yet.
    AwaitHello,
    /// The handshake is done.
    Open,
    /// End-of-file, or the process was rejected: unmanaged until the next
    /// launch.
    Closed,
}

/// A slot's managed state (DESIGN §10.2). `overrides` persists across
/// launches (MP-4); the rest belongs to the current launch.
#[derive(Debug, Clone, Default)]
pub(crate) struct ManagedRt {
    /// Settings changed by `set`, by name.
    pub(crate) overrides: IndexMap<String, String>,
    /// The values the process last acknowledged or was launched with.
    /// Only the mutant `relaunch_acked_settings` reads them.
    pub(crate) acked: IndexMap<String, String>,
    pub(crate) acked_held: bool,
    pub(crate) channel: Channel,
    /// `hello` was accepted in this launch.
    pub(crate) handshaken: bool,
    pub(crate) caps: Caps,
    /// `ready` has come in this launch.
    pub(crate) notified: bool,
    pub(crate) hello_epoch: u64,
    pub(crate) ready_epoch: u64,
    pub(crate) ping_epoch: u64,
    pub(crate) pong_epoch: u64,
    /// The `ping` not yet answered.
    pub(crate) pong_id: Option<u64>,
    pub(crate) status: Option<String>,
    pub(crate) metrics: BTreeMap<String, f64>,
    /// Messages dropped by the rate limit in this launch.
    pub(crate) dropped: u64,
    tokens: u64,
    refilled: Time,
    noted_unknown: bool,
    noted_dropped: bool,
}

impl ManagedRt {
    /// True while a timer of the start path is armed: the slot waits for
    /// `hello` or `ready`.
    pub(crate) const fn waiting(&self) -> bool {
        self.hello_epoch != 0 || self.ready_epoch != 0
    }

    fn take_token(&mut self, now: Time) -> bool {
        let ms = u64::try_from(now.since(self.refilled).as_millis()).unwrap_or(u64::MAX);
        // 50 tokens a second is 50 thousandths of a token a millisecond.
        let gained = ms.saturating_mul(RATE_PER_SECOND);
        self.tokens = self.tokens.saturating_add(gained).min(BUCKET);
        self.refilled = now;
        if self.tokens >= TOKEN {
            self.tokens = self.tokens.saturating_sub(TOKEN);
            true
        } else {
            false
        }
    }
}

/// What an outstanding message was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MsgKind {
    Set { name: String, value: String },
    Hold,
    Release,
}

impl MsgKind {
    const fn verb(&self) -> &'static str {
        match self {
            Self::Set { .. } => "set",
            Self::Hold => "hold",
            Self::Release => "release",
        }
    }
}

/// Who waits for the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owner {
    /// A `set` command, by its run.
    Set(u64),
    /// A tap, by its id.
    Tap(u64),
}

/// A `set`, `hold` or `release` awaiting its `ack` (spec §10.3).
#[derive(Debug, Clone)]
pub(crate) struct Outstanding {
    pub(crate) slot: SlotId,
    pub(crate) kind: MsgKind,
    /// For a `set` command: the override the setting had before.
    revert: Option<(String, Option<String>)>,
    pub(crate) owner: Owner,
    epoch: u64,
}

/// A `set` command being carried out.
#[derive(Debug, Clone)]
struct SetRun {
    reply: Option<ReplyTo>,
    remaining: u32,
    applied: u32,
    stored: u32,
    failed: Vec<String>,
}

/// The managed state that is not per slot.
#[derive(Debug, Clone, Default)]
pub(crate) struct ManagedState {
    next_msg: u64,
    pub(crate) outstanding: BTreeMap<u64, Outstanding>,
    next_run: u64,
    runs: BTreeMap<u64, SetRun>,
    pub(crate) taps: BTreeMap<u64, Tap>,
    pub(crate) next_tap: u64,
    pub(crate) next_rt: u64,
    pub(crate) out_taps: BTreeMap<u64, OutTap>,
    /// `DestroyObjects` waits for the last `TapStopped`.
    pub(crate) destroy_wait: bool,
}

fn plan_setting<'a>(s: &'a Slot, name: &str) -> Option<&'a crate::vars::value::Rendered> {
    s.plan
        .as_ref()?
        .settings
        .as_ref()?
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v)
}

/// A reason as it can go on a line: no line breaks, not too long.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .take(512)
        .collect()
}

impl Core {
    /// True if the slot's current plan asks for a managed channel.
    pub(crate) fn slot_managed(&self, id: SlotId) -> bool {
        self.slots
            .get(&id)
            .and_then(|s| s.plan.as_ref())
            .is_some_and(|p| p.settings.is_some())
    }

    /// True if messages can be sent to the slot's process now.
    pub(crate) fn managed_open(&self, id: SlotId) -> bool {
        self.slots
            .get(&id)
            .is_some_and(|s| s.pid.is_some() && s.managed.channel == Channel::Open)
    }

    /// The desired value of one setting of a slot: the tap queue if a tap
    /// has switched it, else the value of the last `set`, else the plan's.
    pub(crate) fn managed_value(&self, id: SlotId, name: &str) -> Option<String> {
        let s = self.slots.get(&id)?;
        let plan = plan_setting(s, name)?;
        if let Some(t) = self.tap_overlay(s.group, name) {
            return Some(t.to_owned());
        }
        Some(
            s.managed
                .overrides
                .get(name)
                .cloned()
                .unwrap_or_else(|| plan.text.clone()),
        )
    }

    /// The desired settings of a slot, in the order of the configuration.
    /// With `acked`, the values the process last acknowledged instead
    /// (the mutant of `spec/README.md`).
    fn managed_settings(&self, id: SlotId, acked: bool) -> Vec<(String, String)> {
        let Some(s) = self.slots.get(&id) else {
            return Vec::new();
        };
        let Some(list) = s.plan.as_ref().and_then(|p| p.settings.as_ref()) else {
            return Vec::new();
        };
        list.iter()
            .map(|(name, plan)| {
                let value = if acked {
                    s.managed.acked.get(name).cloned()
                } else {
                    self.managed_value(id, name)
                };
                (name.clone(), value.unwrap_or_else(|| plan.text.clone()))
            })
            .collect()
    }

    /// The settings in force as `describe` shows them (I-1): `None` if
    /// the slot is not managed; secret values as `***` (P-11e).
    pub(crate) fn managed_settings_shown(&self, id: SlotId) -> Option<Vec<(String, String)>> {
        let s = self.slots.get(&id)?;
        let list = s.plan.as_ref()?.settings.as_ref()?;
        Some(
            list.iter()
                .map(|(name, plan)| {
                    let value = if plan.secret {
                        plan.display().to_owned()
                    } else {
                        self.managed_value(id, name)
                            .unwrap_or_else(|| plan.text.clone())
                    };
                    (name.clone(), value)
                })
                .collect(),
        )
    }

    // ------------------------------------------------------------- the launch

    /// A process was spawned for the slot: its channel, if it has one,
    /// waits for `hello`.
    pub(crate) fn managed_spawned(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let managed = self.slot_managed(id);
        let epoch = self.epoch();
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        let m = &mut s.managed;
        m.handshaken = false;
        m.caps = Caps::default();
        m.notified = false;
        m.ready_epoch = 0;
        m.ping_epoch = 0;
        m.pong_epoch = 0;
        m.pong_id = None;
        m.status = None;
        m.metrics.clear();
        m.dropped = 0;
        m.tokens = BUCKET;
        m.refilled = cx.now;
        m.noted_unknown = false;
        m.noted_dropped = false;
        if !managed {
            m.channel = Channel::None;
            m.hello_epoch = 0;
            return;
        }
        m.channel = Channel::AwaitHello;
        m.hello_epoch = epoch;
        cx.fx.push(Effect::SetTimer {
            key: TimerKey::ManagedHello(id),
            epoch: Epoch(epoch),
            at: cx.now.plus(HELLO_TIMEOUT),
        });
    }

    /// True if the slot's readiness phase may begin: it is not managed,
    /// or its handshake is done and, with `ready.notify`, `ready` has
    /// come (MP-5). Arms the `ready` timer on the way.
    pub(crate) fn managed_gate(&mut self, id: SlotId, cx: &mut Cx<'_>) -> bool {
        let epoch = self.epoch();
        let Some(s) = self.slots.get_mut(&id) else {
            return true;
        };
        if s.managed.channel == Channel::None {
            return true;
        }
        if !s.managed.handshaken {
            return false;
        }
        let Some(timeout) = s
            .late
            .as_ref()
            .and_then(|l| l.ready.as_ref())
            .filter(|r| r.notify)
            .map(|r| r.notify_timeout)
        else {
            return true;
        };
        if s.managed.notified {
            return true;
        }
        if s.managed.ready_epoch == 0 {
            s.managed.ready_epoch = epoch;
            cx.fx.push(Effect::SetTimer {
                key: TimerKey::ManagedReady(id),
                epoch: Epoch(epoch),
                at: s.spawned_at.unwrap_or(cx.now).plus(timeout),
            });
        }
        false
    }

    /// The gate may have opened: begin the readiness phase if the slot
    /// was waiting for it.
    fn managed_resume(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let waiting = self.slots.get(&id).is_some_and(|s| {
            s.state == SlotState::Starting
                && s.task == Task::None
                && s.late.is_some()
                && s.pid.is_some()
        });
        if waiting {
            self.emit_await_ready(id, cx);
        }
    }

    /// A managed start failed: like a failed ready check, the process is
    /// stopped first and the failure counted afterwards (spec §7.6).
    fn managed_fail_start(&mut self, id: SlotId, why: &str, cx: &mut Cx<'_>) {
        if self.slots.get(&id).map(|s| s.state) != Some(SlotState::Starting) {
            return;
        }
        let label = self.label(id);
        cx.log(LogLevel::Error, format!("start failed: {why}"), label);
        self.fail_start(id, cx);
        self.drive_stop(id, cx);
    }

    fn managed_send_line(&self, id: SlotId, line: String, cx: &mut Cx<'_>) {
        if let Some(s) = self.slots.get(&id) {
            cx.fx.push(Effect::ManagedSend {
                slot: s.slot_ref(),
                line,
            });
        }
    }

    fn managed_reject(&mut self, id: SlotId, why: &str, cx: &mut Cx<'_>) {
        let reason = one_line(why);
        self.managed_send_line(id, Out::Reject(reason).render(), cx);
        if let Some(s) = self.slots.get_mut(&id) {
            s.managed.channel = Channel::Closed;
            s.managed.hello_epoch = 0;
        }
        self.managed_fail_start(id, &format!("managed process rejected: {why}"), cx);
    }

    /// `hello`: choose the version, check the capabilities the
    /// configuration needs, and send the full settings (MP-2, MP-3).
    fn managed_hello(&mut self, id: SlotId, version: u32, caps: Caps, cx: &mut Cx<'_>) {
        let Some(s) = self.slots.get(&id) else { return };
        if s.state != SlotState::Starting {
            // It is being stopped already; nothing to negotiate.
            return;
        }
        let group = s.group;
        let Some(chosen) = negotiate(version) else {
            let why = format!(
                "protocol version {version} is not supported (this pinout speaks version {VERSION})"
            );
            return self.managed_reject(id, &why, cx);
        };
        let liveness = self
            .group_rt(group)
            .is_some_and(|g| g.plan.liveness.is_some());
        if liveness && !caps.ping {
            return self.managed_reject(
                id,
                "`liveness` is configured, but the process did not declare the `ping` capability",
                cx,
            );
        }
        let notify = self
            .def_of(id)
            .and_then(|g| g.ready.as_ref())
            .is_some_and(|r| r.notify);
        if notify && !caps.ready {
            return self.managed_reject(
                id,
                "`ready.notify` is set, but the process did not declare the `ready` capability",
                cx,
            );
        }
        if !caps.hold {
            if let Some(object) = self.tap_needs_hold(group) {
                // MP-9a: an ordered tap has no writer that cannot be
                // held. This one would write to the tap queue through the
                // untap's drain and break the order the tap promises.
                let why = format!(
                    "an ordered tap of `{object}` is in place, but the process did not declare the `hold` capability; `untap {object}` first, or tap it `unordered`"
                );
                return self.managed_reject(id, &why, cx);
            }
        }
        let mutant = cfg!(mutant = "relaunch_acked_settings");
        let settings = self.managed_settings(id, mutant);
        let held = if mutant {
            s.managed.acked_held
        } else {
            self.tap_holds(group)
        };
        let mut lines = vec![Out::Welcome(chosen).render()];
        for (name, value) in &settings {
            let out = Out::Setting {
                name: name.clone(),
                value: value.clone(),
            };
            match out.line() {
                Ok(l) => lines.push(l),
                Err(why) => {
                    let why = format!("setting `{name}` cannot be sent: {why}");
                    return self.managed_reject(id, &why, cx);
                }
            }
        }
        if held {
            // Before `settings-end`, so that the process writes nothing
            // first (spec §10.3). It needs no answer.
            lines.push(Out::Hold(0).render());
        }
        lines.push(Out::SettingsEnd.render());
        for line in lines {
            self.managed_send_line(id, line, cx);
        }
        if let Some(s) = self.slots.get_mut(&id) {
            let m = &mut s.managed;
            m.channel = Channel::Open;
            m.handshaken = true;
            m.caps = caps;
            m.hello_epoch = 0;
            if !mutant {
                m.acked = settings.into_iter().collect();
                m.acked_held = held;
            }
        }
        self.managed_arm_ping(id, cx);
        self.managed_resume(id, cx);
    }

    /// The current launch of the slot is over, or the slot is going: its
    /// channel is gone, and every message outstanding to it is complete,
    /// because the next launch delivers the desired values (spec §10.3).
    pub(crate) fn managed_gen_ended(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        if let Some(s) = self.slots.get_mut(&id) {
            let m = &mut s.managed;
            m.channel = Channel::None;
            m.handshaken = false;
            m.notified = false;
            m.hello_epoch = 0;
            m.ready_epoch = 0;
            m.ping_epoch = 0;
            m.pong_epoch = 0;
            m.pong_id = None;
        }
        if cfg!(mutant = "dead_messages_outstanding") {
            return;
        }
        let msgs: Vec<u64> = self
            .mg
            .outstanding
            .iter()
            .filter(|(_, o)| o.slot == id)
            .map(|(m, _)| *m)
            .collect();
        for msg in msgs {
            if let Some(o) = self.mg.outstanding.remove(&msg) {
                self.managed_done(&o, Ok(()), cx);
            }
        }
        self.tap_writer_gone(id);
    }

    // ------------------------------------------------------------ the channel

    /// One line from a managed process.
    pub(crate) fn on_managed_line(&mut self, r: SlotRef, line: &str, cx: &mut Cx<'_>) {
        let id = r.slot;
        let label = self.label(id);
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        if s.generation != r.generation || s.pid.is_none() {
            return;
        }
        let m = &mut s.managed;
        if !matches!(m.channel, Channel::AwaitHello | Channel::Open) {
            return;
        }
        let msg = In::parse(line);
        let limited = matches!(
            msg,
            In::Status(_) | In::Metric(_) | In::Unknown(_) | In::Malformed { .. }
        );
        if limited && !m.take_token(cx.now) {
            // MP-6: dropped and counted.
            m.dropped = m.dropped.saturating_add(1);
            if !m.noted_dropped {
                m.noted_dropped = true;
                cx.log(
                    LogLevel::Warning,
                    format!(
                        "managed messages arrive faster than {RATE_PER_SECOND} a second: dropping the excess"
                    ),
                    label,
                );
            }
            return;
        }
        let ignore = |m: &mut ManagedRt, what: String, cx: &mut Cx<'_>| {
            // Logged once per instance (spec §10.2).
            if !m.noted_unknown {
                m.noted_unknown = true;
                cx.log(LogLevel::Warning, what, label.clone());
            }
        };
        if m.channel == Channel::AwaitHello {
            match msg {
                In::Hello { version, caps } => self.managed_hello(id, version, caps, cx),
                other => ignore(
                    m,
                    format!(
                        "managed message `{}` before `hello` ignored",
                        one_line(&other.render())
                            .split(' ')
                            .next()
                            .unwrap_or_default()
                    ),
                    cx,
                ),
            }
            return;
        }
        match msg {
            In::Hello { .. } => ignore(m, "a second `hello` ignored".to_owned(), cx),
            In::Ready => {
                if !m.notified {
                    m.notified = true;
                    m.ready_epoch = 0;
                    self.managed_resume(id, cx);
                }
            }
            In::Ack(n) => self.managed_answer(id, n, Ok(()), cx),
            In::Nack { id: n, reason } => self.managed_answer(id, n, Err(reason), cx),
            In::Pong(n) => {
                if m.pong_id == Some(n) {
                    m.pong_id = None;
                    m.pong_epoch = 0;
                }
            }
            In::Status(text) => m.status = Some(text),
            In::Metric(pairs) => {
                for (name, value) in pairs {
                    if m.metrics.len() < MAX_METRICS || m.metrics.contains_key(&name) {
                        m.metrics.insert(name, value);
                    }
                }
            }
            In::Unknown(verb) => ignore(
                m,
                format!("unknown managed message `{}` ignored", one_line(&verb)),
                cx,
            ),
            In::Malformed { verb, why } => ignore(
                m,
                format!(
                    "malformed managed message `{}` ignored: {why}",
                    one_line(&verb)
                ),
                cx,
            ),
        }
    }

    /// The channel reached end-of-file (spec §10.2).
    pub(crate) fn on_managed_closed(&mut self, r: SlotRef, cx: &mut Cx<'_>) {
        let id = r.slot;
        let notify = self
            .def_of(id)
            .and_then(|g| g.ready.as_ref())
            .is_some_and(|x| x.notify);
        let label = self.label(id);
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        if s.generation != r.generation || s.pid.is_none() {
            return;
        }
        let m = &mut s.managed;
        if !matches!(m.channel, Channel::AwaitHello | Channel::Open) {
            return;
        }
        m.channel = Channel::Closed;
        m.hello_epoch = 0;
        m.ping_epoch = 0;
        m.pong_epoch = 0;
        m.pong_id = None;
        if s.state == SlotState::Stopping {
            // A process on its way out closes its channel first.
            return;
        }
        let (handshaken, notified, starting) =
            (m.handshaken, m.notified, s.state == SlotState::Starting);
        cx.log(
            LogLevel::Warning,
            "the managed channel closed while the process runs: unmanaged until its next launch"
                .to_owned(),
            label,
        );
        if starting && !handshaken {
            self.managed_fail_start(id, "the managed channel closed before `hello`", cx);
        } else if starting && notify && !notified {
            self.managed_fail_start(id, "the managed channel closed before `ready`", cx);
        } else if self.state == AppState::Running
            && self
                .slots
                .get(&id)
                .is_some_and(|s| self.tap_on_group(s.group))
        {
            // A tapped writer that can no longer be re-pointed would be
            // left writing to the tap queue for ever: a new launch gets
            // the desired values (spec §10.7).
            cx.log(
                LogLevel::Warning,
                "a tap controls this instance: restarting it to get its channel back".to_owned(),
                self.label(id),
            );
            self.restart_by_core(id, cx);
        }
    }

    /// The timers of the managed channel.
    pub(crate) fn on_managed_timer(&mut self, key: TimerKey, epoch: Epoch, cx: &mut Cx<'_>) {
        match key {
            TimerKey::ManagedHello(id) => {
                let due = self.slots.get_mut(&id).is_some_and(|s| {
                    let due = s.managed.hello_epoch == epoch.0
                        && s.managed.channel == Channel::AwaitHello;
                    if due {
                        s.managed.hello_epoch = 0;
                        s.managed.channel = Channel::Closed;
                    }
                    due
                });
                if due {
                    self.managed_fail_start(
                        id,
                        &format!("no `hello` within {} s", HELLO_TIMEOUT.as_secs()),
                        cx,
                    );
                }
            }
            TimerKey::ManagedReady(id) => {
                let due = self.slots.get_mut(&id).is_some_and(|s| {
                    let due = s.managed.ready_epoch == epoch.0 && !s.managed.notified;
                    if due {
                        s.managed.ready_epoch = 0;
                    }
                    due
                });
                if due {
                    self.managed_fail_start(id, "no `ready` within `ready.notify_timeout`", cx);
                }
            }
            TimerKey::ManagedAck(msg) => {
                let slot = self
                    .mg
                    .outstanding
                    .get(&msg)
                    .filter(|o| o.epoch == epoch.0)
                    .map(|o| o.slot);
                if let Some(slot) = slot {
                    let why = format!("no answer within {} s", ACK_TIMEOUT.as_secs());
                    self.managed_answer(slot, msg, Err(why), cx);
                }
            }
            TimerKey::ManagedPing(id) => self.on_ping_timer(id, epoch, cx),
            TimerKey::ManagedPong(id) => self.on_pong_timer(id, epoch, cx),
            _ => {}
        }
    }

    // ------------------------------------------------- outstanding messages

    /// Sends a `set`, `hold` or `release` to the slot's process and marks
    /// it outstanding. False if the slot has no open channel: then the
    /// desired value alone is what its next handshake delivers.
    pub(crate) fn managed_post(
        &mut self,
        id: SlotId,
        kind: MsgKind,
        revert: Option<(String, Option<String>)>,
        owner: Owner,
        cx: &mut Cx<'_>,
    ) -> bool {
        if !self.managed_open(id) {
            return false;
        }
        self.mg.next_msg = self.mg.next_msg.saturating_add(1);
        let msg = self.mg.next_msg;
        let out = match &kind {
            MsgKind::Set { name, value } => Out::Set {
                id: msg,
                name: name.clone(),
                value: value.clone(),
            },
            MsgKind::Hold => Out::Hold(msg),
            MsgKind::Release => Out::Release(msg),
        };
        let Ok(line) = out.line() else {
            return false;
        };
        let epoch = self.epoch();
        self.mg.outstanding.insert(
            msg,
            Outstanding {
                slot: id,
                kind,
                revert,
                owner,
                epoch,
            },
        );
        cx.fx.push(Effect::SetTimer {
            key: TimerKey::ManagedAck(msg),
            epoch: Epoch(epoch),
            at: cx.now.plus(ACK_TIMEOUT),
        });
        self.managed_send_line(id, line, cx);
        true
    }

    /// `ack`, `nack`, or the 10 s are over.
    fn managed_answer(
        &mut self,
        id: SlotId,
        msg: u64,
        result: Result<(), String>,
        cx: &mut Cx<'_>,
    ) {
        if self.mg.outstanding.get(&msg).map(|o| o.slot) != Some(id) {
            return;
        }
        let Some(o) = self.mg.outstanding.remove(&msg) else {
            return;
        };
        if let Some(s) = self.slots.get_mut(&id) {
            match (&result, &o.kind) {
                (Ok(()), MsgKind::Set { name, value }) => {
                    s.managed.acked.insert(name.clone(), value.clone());
                }
                (Ok(()), MsgKind::Hold) => s.managed.acked_held = true,
                (Ok(()), MsgKind::Release) => s.managed.acked_held = false,
                (Err(_), _) => {
                    // Spec §10.3: the desired value goes back. What a tap
                    // sent is the tap's to decide.
                    match &o.revert {
                        Some((name, Some(prev))) => {
                            s.managed.overrides.insert(name.clone(), prev.clone());
                        }
                        Some((name, None)) => {
                            s.managed.overrides.shift_remove(name);
                        }
                        None => {}
                    }
                }
            }
        }
        self.managed_done(&o, result, cx);
    }

    fn managed_done(&mut self, o: &Outstanding, result: Result<(), String>, cx: &mut Cx<'_>) {
        match o.owner {
            Owner::Set(run) => self.set_done(run, o, result, cx),
            Owner::Tap(tap) => self.tap_message_done(tap, o.slot, &o.kind, result, cx),
        }
    }

    // -------------------------------------------------------------- `set`

    /// `set <selector> name=value…` (MP-4).
    pub(crate) fn set_command(
        &mut self,
        selector: &Selector,
        pairs: &[(String, String)],
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) -> Result<(), String> {
        let ids = self.select(selector)?;
        for id in &ids {
            let Some(s) = self.slots.get(id) else {
                continue;
            };
            let Some(g) = self.group_rt(s.group) else {
                continue;
            };
            let Some(def) = g.def().filter(|d| d.managed) else {
                return Err(format!("group `{}` is not managed", g.name));
            };
            for (name, value) in pairs {
                if !def.settings.contains_key(name) {
                    return Err(format!("group `{}` has no setting `{name}`", g.name));
                }
                if let Some(object) = self.tap_controls(s.group, name) {
                    return Err(format!(
                        "setting `{name}` of group `{}` is switched by the tap on `{object}`; untap it first",
                        g.name
                    ));
                }
                let probe = Out::Set {
                    id: u64::MAX,
                    name: name.clone(),
                    value: value.clone(),
                };
                probe
                    .line()
                    .map_err(|why| format!("setting `{name}`: {why}"))?;
            }
        }
        self.mg.next_run = self.mg.next_run.saturating_add(1);
        let run = self.mg.next_run;
        let mut r = SetRun {
            reply: to.cloned(),
            remaining: 0,
            applied: 0,
            stored: 0,
            failed: Vec::new(),
        };
        send(to, Reply::Accepted, cx);
        for id in ids {
            for (name, value) in pairs {
                let Some(s) = self.slots.get_mut(&id) else {
                    continue;
                };
                // The desired value changes at once (spec §10.3).
                let prev = s.managed.overrides.insert(name.clone(), value.clone());
                let sent = self.managed_post(
                    id,
                    MsgKind::Set {
                        name: name.clone(),
                        value: value.clone(),
                    },
                    Some((name.clone(), prev)),
                    Owner::Set(run),
                    cx,
                );
                if sent {
                    r.remaining = r.remaining.saturating_add(1);
                } else {
                    r.stored = r.stored.saturating_add(1);
                }
            }
        }
        self.mg.runs.insert(run, r);
        self.set_progress(run, cx);
        Ok(())
    }

    fn set_done(&mut self, run: u64, o: &Outstanding, result: Result<(), String>, cx: &mut Cx<'_>) {
        let who = self.label(o.slot).map_or_else(
            || format!("slot {}", o.slot.0),
            |l| format!("{} #{}", l.group, l.index),
        );
        let label = self.label(o.slot);
        let Some(r) = self.mg.runs.get_mut(&run) else {
            return;
        };
        r.remaining = r.remaining.saturating_sub(1);
        match result {
            Ok(()) => r.applied = r.applied.saturating_add(1),
            Err(reason) => {
                let name = match &o.kind {
                    MsgKind::Set { name, .. } => name.as_str(),
                    _ => "",
                };
                let text = format!("{who} `{name}`: {}", one_line(&reason));
                cx.log(
                    LogLevel::Warning,
                    format!("setting reverted: {text}"),
                    label,
                );
                r.failed.push(text);
            }
        }
        self.set_progress(run, cx);
    }

    fn set_progress(&mut self, run: u64, cx: &mut Cx<'_>) {
        if self.mg.runs.get(&run).is_none_or(|r| r.remaining > 0) {
            return;
        }
        let Some(r) = self.mg.runs.remove(&run) else {
            return;
        };
        let mut message = format!("set: {} applied", r.applied);
        if r.stored > 0 {
            message.push_str(&format!(", {} stored for the next launch", r.stored));
        }
        if !r.failed.is_empty() {
            message.push_str(&format!(
                ", {} reverted: {}",
                r.failed.len(),
                r.failed.join("; ")
            ));
        }
        done(r.reply.as_ref(), r.failed.is_empty(), message, cx);
    }

    /// Shutdown: commands in progress are answered and dropped (C-3c).
    pub(crate) fn managed_shutdown(&mut self, cx: &mut Cx<'_>) {
        for (_, r) in std::mem::take(&mut self.mg.runs) {
            done(r.reply.as_ref(), false, "set: dropped: shutdown", cx);
        }
        self.mg
            .outstanding
            .retain(|_, o| !matches!(o.owner, Owner::Set(_)));
        self.tap_shutdown(cx);
    }

    // ------------------------------------------------------------- liveness

    fn liveness(&self, id: SlotId) -> Option<(Duration, Duration)> {
        self.slots
            .get(&id)
            .and_then(|s| self.group_rt(s.group))
            .and_then(|g| g.plan.liveness)
    }

    fn managed_arm_ping(&mut self, id: SlotId, cx: &mut Cx<'_>) {
        let Some((interval, _)) = self.liveness(id) else {
            return;
        };
        let epoch = self.epoch();
        if let Some(s) = self.slots.get_mut(&id) {
            s.managed.ping_epoch = epoch;
            cx.fx.push(Effect::SetTimer {
                key: TimerKey::ManagedPing(id),
                epoch: Epoch(epoch),
                at: cx.now.plus(interval),
            });
        }
    }

    /// MP-8: `ping` every `interval` while the instance is ready.
    fn on_ping_timer(&mut self, id: SlotId, epoch: Epoch, cx: &mut Cx<'_>) {
        let Some((_, timeout)) = self.liveness(id) else {
            return;
        };
        let due = self
            .slots
            .get(&id)
            .is_some_and(|s| s.managed.ping_epoch == epoch.0)
            && self.managed_open(id);
        if !due {
            return;
        }
        self.managed_arm_ping(id, cx);
        let ready = self
            .slots
            .get(&id)
            .is_some_and(|s| s.state == SlotState::Ready && s.managed.pong_id.is_none());
        if !ready {
            return;
        }
        self.mg.next_msg = self.mg.next_msg.saturating_add(1);
        let msg = self.mg.next_msg;
        let pong_epoch = self.epoch();
        if let Some(s) = self.slots.get_mut(&id) {
            s.managed.pong_id = Some(msg);
            s.managed.pong_epoch = pong_epoch;
        }
        self.managed_send_line(id, Out::Ping(msg).render(), cx);
        cx.fx.push(Effect::SetTimer {
            key: TimerKey::ManagedPong(id),
            epoch: Epoch(pong_epoch),
            at: cx.now.plus(timeout),
        });
    }

    /// MP-8: no `pong` in time counts as a hang, and the slot is
    /// restarted as if by `restart`.
    fn on_pong_timer(&mut self, id: SlotId, epoch: Epoch, cx: &mut Cx<'_>) {
        let Some((_, timeout)) = self.liveness(id) else {
            return;
        };
        let label = self.label(id);
        let Some(s) = self.slots.get_mut(&id) else {
            return;
        };
        if s.managed.pong_epoch != epoch.0 || s.managed.pong_id.is_none() {
            return;
        }
        s.managed.pong_id = None;
        s.managed.pong_epoch = 0;
        if s.state != SlotState::Ready || self.state != AppState::Running {
            return;
        }
        cx.log(
            LogLevel::Warning,
            format!(
                "liveness: no `pong` within {}: restarting",
                crate::units::print_duration(timeout)
            ),
            label,
        );
        self.restart_by_core(id, cx);
    }

    // ------------------------------------------------------- the stop request

    /// The steps of a stop as the runtime may run them: a `request` step
    /// stays only if the process declared the `stop` capability and its
    /// channel is open (MP-7). A step left out still has its wait: it is
    /// added to the wait of the step after it.
    pub(crate) fn managed_stop_steps(
        &self,
        id: SlotId,
        steps: &[StepPlan],
        cx: &mut Cx<'_>,
    ) -> Option<Vec<StepPlan>> {
        if !steps.iter().any(|s| s.action == StepPlanAction::Request) {
            return None;
        }
        let s = self.slots.get(&id)?;
        if s.managed.channel == Channel::Open && s.managed.caps.stop {
            return None;
        }
        let why = if s.managed.channel == Channel::Open {
            "the process did not declare the `stop` capability"
        } else {
            "the instance has no open managed channel"
        };
        cx.log(
            LogLevel::Info,
            format!("stop step `request` skipped: {why}"),
            self.label(id),
        );
        let mut out: Vec<StepPlan> = Vec::with_capacity(steps.len());
        let mut carried = Duration::ZERO;
        for step in steps {
            if step.action == StepPlanAction::Request {
                carried = carried.saturating_add(step.wait);
            } else {
                let mut step = step.clone();
                step.wait = step.wait.saturating_add(carried);
                carried = Duration::ZERO;
                out.push(step);
            }
        }
        Some(out)
    }
}
