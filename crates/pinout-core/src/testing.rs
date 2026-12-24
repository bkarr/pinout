//! A harness for testing the core without processes (DESIGN §15.2): a
//! virtual clock, fake pids, and an automatic answer to every effect, so
//! a scenario scripts only the events it is about.
//!
//! ```ignore
//! let mut h = Harness::new(CONFIG);
//! h.start();
//! h.command("restart server");
//! expect!(h, Effect::Stop { .. });
//! h.advance(Duration::from_secs(1));
//! h.expect_state("server", 0, "ready");
//! ```
//!
//! After every event the harness checks every invariant of
//! [`crate::conform`], so every scenario is also an invariant test.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::missing_panics_doc,
    reason = "test support: a failed expectation must fail the test"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::app::Core;
use crate::conform;
use crate::control::{Reply, ReplyTo, Source};
use crate::event::{
    ActionsOutcome, AppDisplay, CheckOutcome, Effect, Event, ExitStatus, HookPoint, JobOutcome,
    LaunchFailure, LogRecord, ObjectFailure, Sig, SlotRef, Time,
};
use crate::host::FakeHost;
use crate::model::App;
use crate::reload::{LoadFailure, LoadJob, Loaded};
use crate::slot::SlotState;
use crate::status::RuntimeInput;
use crate::{Input, Options, validate};

/// How the harness answers a [`Effect::Launch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchAnswer {
    /// The process is spawned, with the next fake pid.
    Spawn,
    /// No process.
    Fail(LaunchFailure),
}

/// How the harness answers a [`Effect::Stop`] or [`Effect::Kill`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopAnswer {
    /// The process exits with this status.
    Exit(ExitStatus),
    /// The process survives SIGKILL (P-10b).
    Detach,
}

/// The automatic answers, one per effect. `None` means the scenario
/// answers by hand. The duration is the virtual time the answer takes.
#[derive(Debug, Clone)]
pub struct Responders {
    /// [`Effect::RunHooks`]: the value is `required_failed`.
    pub hooks: Option<(Duration, bool)>,
    /// [`Effect::CreateObjects`].
    pub objects: Option<(Duration, Result<(), ObjectFailure>)>,
    /// [`Effect::DestroyObjects`]: the value is the number of failures.
    pub destroy: Option<(Duration, u32)>,
    /// [`Effect::EvalInstance`]: run the job against the harness's host.
    pub eval: Option<Duration>,
    /// [`Effect::Launch`].
    pub launch: Option<(Duration, LaunchAnswer)>,
    /// [`Effect::AwaitReady`], first answer.
    pub ready: Option<(Duration, CheckOutcome)>,
    /// [`Effect::AwaitReady`], second answer.
    pub on_ready: Option<(Duration, ActionsOutcome)>,
    /// [`Effect::Stop`].
    pub stop: Option<(Duration, StopAnswer)>,
    /// [`Effect::Kill`].
    pub kill: Option<(Duration, StopAnswer)>,
    /// [`Effect::RunOnStop`].
    pub on_stop: Option<Duration>,
    /// [`Effect::RunJob`].
    pub job: Option<(Duration, JobOutcome)>,
    /// [`Effect::LoadConfig`]: validate [`Harness::config`] and run the job.
    pub load: Option<Duration>,
    /// [`Effect::AddObjects`].
    pub add_objects: Option<(Duration, Result<(), ObjectFailure>)>,
    /// [`Effect::GatherStatus`].
    pub status: Option<(Duration, RuntimeInput)>,
    /// [`Effect::Snapshot`].
    pub snapshot: Option<(Duration, Result<u64, String>)>,
    /// [`Effect::RunEventHook`].
    pub event_hook: Option<Duration>,
    /// The managed channel: what a managed process says.
    pub managed: ManagedAnswers,
    /// [`Effect::StartTap`], [`Effect::AwaitTapDrained`],
    /// [`Effect::StopTap`] and [`Effect::StartOutputTap`]: answered with
    /// success after this time.
    pub tap: Option<Duration>,
}

/// How the harness plays a managed process (spec §10.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedAnswers {
    /// The time each answer takes.
    pub delay: Duration,
    /// The first line, sent once the process is spawned. `None`: silence.
    pub hello: Option<String>,
    /// Send `ready` after `settings-end`.
    pub ready: bool,
    /// Answer `set`, `hold` and `release` with `ack`.
    pub ack: bool,
    /// Answer `ping` with `pong`.
    pub pong: bool,
}

impl Default for ManagedAnswers {
    /// A process with every capability that answers everything at once.
    fn default() -> Self {
        Self {
            delay: Duration::ZERO,
            hello: Some("hello 1 ready hold ping stop".to_owned()),
            ready: true,
            ack: true,
            pong: true,
        }
    }
}

impl Default for Responders {
    /// Everything succeeds at once.
    fn default() -> Self {
        let now = Duration::ZERO;
        Self {
            hooks: Some((now, false)),
            objects: Some((now, Ok(()))),
            destroy: Some((now, 0)),
            eval: Some(now),
            launch: Some((now, LaunchAnswer::Spawn)),
            ready: Some((now, CheckOutcome::Ok)),
            on_ready: Some((now, ActionsOutcome::default())),
            stop: Some((
                now,
                StopAnswer::Exit(ExitStatus::Signal {
                    signal: 15,
                    core: false,
                }),
            )),
            kill: Some((
                now,
                StopAnswer::Exit(ExitStatus::Signal {
                    signal: 9,
                    core: false,
                }),
            )),
            on_stop: Some(now),
            job: Some((now, JobOutcome::Exited(ExitStatus::Code(0)))),
            load: Some(now),
            add_objects: Some((now, Ok(()))),
            status: Some((now, RuntimeInput::default())),
            snapshot: Some((now, Ok(0))),
            event_hook: Some(now),
            managed: ManagedAnswers::default(),
            tap: Some(now),
        }
    }
}

/// A custom answer: the events to send for an effect, each after a
/// delay; or `None` to fall back to [`Responders`].
pub type Custom = Box<dyn FnMut(&Effect) -> Option<Vec<(Duration, Event)>>>;

/// Validates a config against a host on which every directory and
/// executable exists. Panics with the diagnostics if it has errors.
#[must_use]
pub fn app(config: &str, host: &FakeHost) -> Arc<App> {
    let outcome = validate(
        &Input {
            config_name: "test.toml",
            config_text: config,
            cli_vars: &[],
            options: Options::default(),
            overlay: None,
        },
        host,
    );
    assert!(
        !outcome.diags.has_errors(),
        "the config has errors:\n{}",
        outcome.diags.render_plain(&outcome.sources)
    );
    outcome
        .app
        .expect("a config without errors gives an application")
}

/// A host on which every directory and executable exists.
#[must_use]
pub fn host() -> FakeHost {
    let mut h = FakeHost::new();
    h.everything_exists = true;
    h
}

/// Drives a [`Core`] with a virtual clock.
pub struct Harness {
    /// The core under test.
    pub core: Core,
    /// The host the core renders against.
    pub host: FakeHost,
    /// The automatic answers.
    pub respond: Responders,
    /// The text of the config file: what the next reload loads.
    pub config: String,
    /// Overlay files by path: what a reload that reads one loads.
    pub overlays: BTreeMap<String, String>,
    custom: Option<Custom>,
    now: Time,
    seq: u64,
    queue: BTreeMap<(Time, u64), Event>,
    effects: Vec<Effect>,
    cursor: usize,
    next_pid: u32,
    exit: Option<u8>,
    /// Check the invariants after every event (on by default).
    pub check_invariants: bool,
    /// The simulated environment of the first queue tap of the run
    /// (`spec/tap.qnt`): writers, tee, consumer and queues. It exists
    /// from that tap's [`Effect::StartTap`] on; the tap invariants are
    /// checked against it after every event.
    pub tap_env: Option<conform::tap::Env>,
    /// Let a little traffic flow through the tap environment before
    /// every event (on by default).
    pub tap_traffic: bool,
}

impl std::fmt::Debug for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Harness")
            .field("now", &self.now)
            .field("core", &self.core)
            .finish_non_exhaustive()
    }
}

impl Harness {
    /// A harness around a config. Nothing has happened yet: call
    /// [`Harness::start`].
    #[must_use]
    pub fn new(config: &str) -> Self {
        let host = host();
        let app = app(config, &host);
        let mut h = Self::with_app(app, host);
        config.clone_into(&mut h.config);
        h
    }

    /// Replaces the config file and sends `reload`, as the CLI would.
    pub fn reload(&mut self, config: &str) {
        config.clone_into(&mut self.config);
        self.command("@reply=r reload");
    }

    /// The outcome of the last finished command: `ok` and the message.
    #[must_use]
    pub fn last_done(&self) -> Option<(bool, String)> {
        self.replies().into_iter().rev().find_map(|(_, r)| match r {
            Reply::Done { ok, message } => Some((ok, message)),
            Reply::Document { message, .. } => Some((true, message)),
            _ => None,
        })
    }

    /// The image of a config text, loaded as a reload would load it.
    #[must_use]
    pub fn load_image(&self, config: &str) -> crate::reload::diff::ConfigImage {
        let host = host();
        Core::new(app(config, &host), &host)
            .unwrap_or_else(|e| panic!("{:?}", e.iter().map(|x| &x.message).collect::<Vec<_>>()))
            .image()
    }

    /// What a runtime does on [`Effect::LoadConfig`].
    pub fn load(&self, job: &LoadJob) -> Result<Box<Loaded>, LoadFailure> {
        let overlay = match job.overlay() {
            Some(path) => match self.overlays.get(path) {
                Some(text) => Some(crate::OverlayInput { name: path, text }),
                None => {
                    return Err(LoadFailure::new(format!(
                        "{path}: cannot read overlay: no such file"
                    )));
                }
            },
            None => None,
        };
        job.clone().load(
            &Input {
                config_name: "test.toml",
                config_text: &self.config,
                cli_vars: &[],
                options: Options::default(),
                overlay,
            },
            &self.host,
        )
    }

    /// A harness around a validated application and a host.
    #[must_use]
    pub fn with_app(app: Arc<App>, host: FakeHost) -> Self {
        let core = Core::new(app, &host).unwrap_or_else(|e| {
            panic!(
                "the application cannot be evaluated: {:?}",
                e.iter().map(|x| &x.message).collect::<Vec<_>>()
            )
        });
        Self {
            core,
            host,
            respond: Responders::default(),
            config: String::new(),
            overlays: BTreeMap::new(),
            custom: None,
            now: Time::ZERO,
            seq: 0,
            queue: BTreeMap::new(),
            effects: Vec::new(),
            cursor: 0,
            next_pid: 1000,
            exit: None,
            check_invariants: true,
            tap_env: None,
            tap_traffic: true,
        }
    }

    /// Sets a custom responder, asked before [`Responders`].
    pub fn respond_with(
        &mut self,
        f: impl FnMut(&Effect) -> Option<Vec<(Duration, Event)>> + 'static,
    ) {
        self.custom = Some(Box::new(f));
    }

    /// The virtual time.
    #[must_use]
    pub const fn now(&self) -> Time {
        self.now
    }

    /// Sends [`Event::Start`] and lets the answers play out.
    pub fn start(&mut self) {
        self.event(Event::Start);
    }

    /// Sends one event now, then delivers every answer that is due.
    pub fn event(&mut self, event: Event) {
        self.deliver(event);
        self.run_due(self.now);
    }

    /// Sends a control line, as if read from the main control queue.
    pub fn command(&mut self, line: &str) {
        let req = crate::control::parse::parse(line.as_bytes(), &Source::Queue);
        self.event(Event::Command(req));
    }

    /// Sends a signal.
    pub fn signal(&mut self, sig: Sig) {
        self.event(Event::Signal(sig));
    }

    /// The current process of a slot exits by itself.
    pub fn crash(&mut self, group: &str, index: u32, status: ExitStatus) {
        let slot = self.slot(group, index);
        self.event(Event::Exited(slot, status));
    }

    /// True if the slot has a process whose exit is not already on its
    /// way: one that can still exit by itself.
    #[must_use]
    pub fn can_crash(&self, group: &str, index: u32) -> bool {
        self.core.slot_view(group, index).is_some_and(|v| {
            v.pid.is_some()
                && !self
                    .queue
                    .values()
                    .any(|e| matches!(e, Event::Exited(s, _) if *s == v.slot))
        })
    }

    /// Lets virtual time pass, delivering timers and delayed answers in
    /// order.
    pub fn advance(&mut self, d: Duration) {
        let target = self.now.plus(d);
        self.run_due(target);
        self.now = target;
    }

    /// Schedules an event after a delay.
    pub fn schedule(&mut self, after: Duration, event: Event) {
        self.seq += 1;
        self.queue.insert((self.now.plus(after), self.seq), event);
    }

    fn run_due(&mut self, until: Time) {
        while let Some((&(at, seq), _)) = self.queue.iter().next() {
            if at > until {
                break;
            }
            let event = self.queue.remove(&(at, seq)).expect("the entry just seen");
            if at > self.now {
                self.now = at;
            }
            self.deliver(event);
        }
    }

    fn deliver(&mut self, event: Event) {
        let shown = format!("{event:?}");
        self.tap_world_before(&event);
        let fx = self.core.handle(self.now, event, &self.host);
        for e in &fx {
            self.tap_world_effect(e);
        }
        if let Some(env) = self.tap_env.as_mut() {
            if self
                .core
                .abstract_tap(&env.object)
                .is_some_and(|t| t.reorder)
            {
                env.reorder_allowed = true;
            }
        }
        if self.check_invariants {
            let bad = conform::violations(&self.core);
            assert!(
                bad.is_empty(),
                "invariant(s) {bad:?} violated after {shown}\nstate: {:#?}",
                self.core.abstract_state()
            );
            if let Some(env) = &self.tap_env {
                let bad = conform::tap::violations(&self.core, env);
                assert!(
                    bad.is_empty(),
                    "tap invariant(s) {bad:?} violated after {shown}\ntap: {:#?}\nenvironment: {env:#?}",
                    self.core.abstract_tap(&env.object)
                );
            }
        }
        for e in fx {
            self.answer(&e);
            self.effects.push(e);
        }
    }

    /// The name of a slot in the tap environment.
    fn writer_of(&self, slot: crate::event::SlotId) -> Option<String> {
        self.core
            .slots()
            .into_iter()
            .find(|v| v.slot.slot == slot)
            .map(|v| conform::tap::writer_name(&v.group, v.index))
    }

    /// The tap environment moves before an event reaches the core: some
    /// traffic flows; a writer applies a message at the moment its `ack`
    /// is delivered (the model's `handle`); a writer whose process exits,
    /// or survives SIGKILL, loses its mailbox and writes no more; the tee empties T before `TapDrained`.
    fn tap_world_before(&mut self, event: &Event) {
        if self.tap_env.is_none() {
            return;
        }
        let writer = match event {
            Event::ManagedLine(r, _)
            | Event::Exited(r, _)
            | Event::ManagedClosed(r)
            | Event::StopDetached(r) => self
                .core
                .slots()
                .into_iter()
                .find(|v| v.slot == *r)
                .map(|v| conform::tap::writer_name(&v.group, v.index)),
            _ => None,
        };
        let traffic = self.tap_traffic;
        let Some(env) = self.tap_env.as_mut() else {
            return;
        };
        if traffic {
            env.tick();
        }
        match (event, writer) {
            (Event::ManagedLine(_, line), Some(w)) => {
                match crate::managed::proto::In::parse(line) {
                    crate::managed::proto::In::Ack(id) => env.answer(&w, id, true),
                    crate::managed::proto::In::Nack { id, .. } => env.answer(&w, id, false),
                    _ => {}
                }
            }
            // A process that survived SIGKILL never runs its own code
            // again (the kill is pending), so it writes nothing more.
            (Event::Exited(..) | Event::StopDetached(_), Some(w)) => env.down(&w),
            (Event::ManagedClosed(_), Some(w)) => env.lose_channel(&w),
            // A message pinout gives up on is one the writer never
            // applies (spec §10.3 treats silence as a refusal).
            (Event::Timer(crate::event::TimerKey::ManagedAck(id), _), _) => {
                let names: Vec<String> = env.writers.keys().cloned().collect();
                for w in names {
                    env.answer(&w, *id, false);
                }
            }
            (Event::TapDrained { .. }, _) => env.drain(),
            _ => {}
        }
    }

    /// The tap environment sees what the core asks of the world.
    fn tap_world_effect(&mut self, e: &Effect) {
        match e {
            Effect::StartTap { tap_queue, to, .. } if self.tap_env.is_none() => {
                // The first queue tap of the run gets an environment.
                let object = self
                    .core
                    .objects()
                    .objects
                    .iter()
                    .find(|o| o.physical.text == *to)
                    .map(|o| o.name.clone())
                    .unwrap_or_default();
                let mut env = conform::tap::Env::new(&object);
                for w in self.core.tap_writers(&object) {
                    let name = conform::tap::writer_name(&w.group, w.index);
                    env.add_writer(&name, w.settings.clone());
                    let live = self
                        .core
                        .slot_view(&w.group, w.index)
                        .is_some_and(|v| v.pid.is_some());
                    if !live {
                        env.down(&name);
                    }
                }
                env.tap_started(&tap_queue.physical);
                self.tap_env = Some(env);
            }
            Effect::StopTap { tap } => {
                let ours = self.tap_env.as_ref().is_some_and(|env| {
                    self.core
                        .abstract_tap(&env.object)
                        .is_some_and(|t| t.id == *tap)
                });
                if let (true, Some(env)) = (ours, self.tap_env.as_mut()) {
                    env.tap_stopped();
                }
            }
            Effect::ManagedSend { slot, line } => {
                let Some(name) = self.writer_of(slot.slot) else {
                    return;
                };
                let writers = match &self.tap_env {
                    Some(env) => self.core.tap_writers(&env.object),
                    None => return,
                };
                let Some(env) = self.tap_env.as_mut() else {
                    return;
                };
                // A slot the writer group has gained since the tap began.
                if let Some(w) = writers.iter().find(|w| w.slot.slot == slot.slot) {
                    if !env.writers.contains_key(&name) {
                        env.add_writer(&name, w.settings.clone());
                        env.down(&name);
                    }
                }
                env.on_line(&name, line);
            }
            _ => {}
        }
    }

    fn answer(&mut self, e: &Effect) {
        if let Effect::SetTimer { key, epoch, at } = e {
            self.seq += 1;
            self.queue
                .insert((*at, self.seq), Event::Timer(*key, *epoch));
            return;
        }
        if let Effect::Exit(code) = e {
            self.exit = Some(*code);
            return;
        }
        if let Effect::Cancel { slot } = e {
            self.cancel(*slot);
            return;
        }
        if let Some(custom) = self.custom.as_mut() {
            if let Some(events) = custom(e) {
                for (after, ev) in events {
                    self.schedule(after, ev);
                }
                return;
            }
        }
        let r = self.respond.clone();
        match e {
            Effect::CheckWatch { watch, epoch } => {
                let (watch, epoch) = (*watch, *epoch);
                self.schedule(Duration::ZERO, Event::WatchQuiet { watch, epoch });
            }
            Effect::RunHooks { point, .. } => {
                if let Some((d, required_failed)) = r.hooks {
                    self.schedule(
                        d,
                        Event::HooksDone {
                            point: *point,
                            required_failed: required_failed && *point == HookPoint::AtStart,
                        },
                    );
                }
            }
            Effect::CreateObjects(_) => {
                if let Some((d, result)) = r.objects {
                    self.schedule(d, Event::ObjectsCreated(result));
                }
            }
            Effect::DestroyObjects => {
                if let Some((d, failures)) = r.destroy {
                    self.schedule(d, Event::ObjectsDestroyed { failures });
                }
            }
            Effect::EvalInstance { slot, job } => {
                if let Some(d) = r.eval {
                    let done = job.clone().run(&self.host);
                    self.schedule(d, Event::SlotEvaluated(*slot, Box::new(done)));
                }
            }
            Effect::Launch { slot, plan } => match r.launch {
                Some((d, LaunchAnswer::Spawn)) => {
                    self.next_pid += 1;
                    self.schedule(d, Event::Spawned(*slot, self.next_pid));
                    // A managed process says `hello` first (MP-2).
                    if let (true, Some(hello)) = (plan.settings.is_some(), &r.managed.hello) {
                        self.schedule(
                            d + r.managed.delay,
                            Event::ManagedLine(*slot, hello.clone()),
                        );
                    }
                }
                Some((d, LaunchAnswer::Fail(f))) => {
                    self.schedule(d, Event::LaunchFailed(*slot, f));
                }
                None => {}
            },
            Effect::AwaitReady { slot, late, .. } => {
                if let Some((d, outcome)) = r.ready {
                    let ok = outcome == CheckOutcome::Ok;
                    self.schedule(d, Event::Readiness(*slot, outcome));
                    if let (true, false, Some((d2, o))) = (ok, late.on_ready.is_empty(), r.on_ready)
                    {
                        self.schedule(d + d2, Event::OnReady(*slot, o));
                    }
                }
            }
            Effect::Stop { slot, .. } => self.stop_answer(*slot, r.stop),
            Effect::Kill { slot, .. } => self.stop_answer(*slot, r.kill),
            Effect::RunOnStop { slot, .. } => {
                if let Some(d) = r.on_stop {
                    self.schedule(d, Event::OnStopDone(*slot));
                }
            }
            Effect::RunJob { job, .. } => {
                if let Some((d, outcome)) = r.job {
                    self.schedule(d, Event::JobFinished { job: *job, outcome });
                }
            }
            Effect::LoadConfig { reload, job } => {
                if let Some(d) = r.load {
                    let result = self.load(job);
                    self.schedule(
                        d,
                        Event::ConfigLoaded {
                            reload: *reload,
                            result,
                        },
                    );
                }
            }
            Effect::AddObjects { reload, .. } => {
                if let Some((d, result)) = r.add_objects {
                    self.schedule(
                        d,
                        Event::ObjectsAdded {
                            reload: *reload,
                            result,
                        },
                    );
                }
            }
            Effect::GatherStatus { request, .. } => {
                if let Some((d, input)) = r.status {
                    self.schedule(
                        d,
                        Event::StatusInput {
                            request: *request,
                            input: Box::new(input),
                        },
                    );
                }
            }
            Effect::Snapshot { request, .. } => {
                if let Some((d, result)) = r.snapshot {
                    self.schedule(
                        d,
                        Event::SnapshotDone {
                            request: *request,
                            result,
                        },
                    );
                }
            }
            Effect::RunEventHook { hook, .. } => {
                if let Some(d) = r.event_hook {
                    self.schedule(d, Event::EventHookDone { hook: *hook });
                }
            }
            Effect::ManagedSend { slot, line } => {
                use crate::managed::proto::Out;
                let m = &r.managed;
                let answer = match Out::parse(line) {
                    Out::SettingsEnd if m.ready => Some("ready".to_owned()),
                    Out::Set { id, .. } | Out::Hold(id) | Out::Release(id) if m.ack && id != 0 => {
                        Some(format!("ack {id}"))
                    }
                    Out::Ping(id) if m.pong => Some(format!("pong {id}")),
                    _ => None,
                };
                if let Some(line) = answer {
                    self.schedule(m.delay, Event::ManagedLine(*slot, line));
                }
            }
            Effect::StartTap { tap, .. } => {
                if let Some(d) = r.tap {
                    self.schedule(
                        d,
                        Event::TapStarted {
                            tap: *tap,
                            result: Ok(()),
                        },
                    );
                }
            }
            Effect::AwaitTapDrained { tap } => {
                if let Some(d) = r.tap {
                    self.schedule(d, Event::TapDrained { tap: *tap });
                }
            }
            Effect::StopTap { tap } => {
                if let Some(d) = r.tap {
                    self.schedule(d, Event::TapStopped { tap: *tap });
                }
            }
            Effect::StartOutputTap { tap, .. } => {
                if let Some(d) = r.tap {
                    self.schedule(
                        d,
                        Event::OutputTapStarted {
                            tap: *tap,
                            result: Ok(()),
                        },
                    );
                }
            }
            _ => {}
        }
    }

    fn stop_answer(&mut self, slot: SlotRef, answer: Option<(Duration, StopAnswer)>) {
        match answer {
            Some((d, StopAnswer::Exit(status))) => {
                // One exit per process, however many times it is signalled.
                let already = self
                    .queue
                    .values()
                    .any(|e| matches!(e, Event::Exited(s, _) if *s == slot));
                if !already {
                    self.schedule(d, Event::Exited(slot, status));
                }
            }
            Some((d, StopAnswer::Detach)) => self.schedule(d, Event::StopDetached(slot)),
            None => {}
        }
    }

    /// What a runtime does on [`Effect::Cancel`]: a launch not yet done
    /// reports `Cancelled`; a readiness task says nothing more.
    fn cancel(&mut self, slot: SlotRef) {
        let keys: Vec<(Time, u64)> = self.queue.keys().copied().collect();
        for k in keys {
            match self.queue.get(&k) {
                Some(Event::Spawned(s, _)) if *s == slot => {
                    self.queue
                        .insert(k, Event::LaunchFailed(slot, LaunchFailure::Cancelled));
                }
                Some(Event::Readiness(s, _) | Event::OnReady(s, _)) if *s == slot => {
                    self.queue.remove(&k);
                }
                _ => {}
            }
        }
    }

    // ----------------------------------------------------------- observations

    /// The current generation of a slot.
    #[must_use]
    pub fn slot(&self, group: &str, index: u32) -> SlotRef {
        self.core
            .slot_view(group, index)
            .unwrap_or_else(|| panic!("no slot {group} #{index}"))
            .slot
    }

    /// The pid of a slot's current process.
    #[must_use]
    pub fn pid(&self, group: &str, index: u32) -> Option<u32> {
        self.core.slot_view(group, index).and_then(|v| v.pid)
    }

    /// The internal state of a slot.
    #[must_use]
    pub fn slot_state(&self, group: &str, index: u32) -> SlotState {
        self.core
            .slot_view(group, index)
            .unwrap_or_else(|| panic!("no slot {group} #{index}"))
            .state
    }

    /// The displayed state of a slot.
    #[must_use]
    pub fn state(&self, group: &str, index: u32) -> &'static str {
        self.slot_state(group, index).display()
    }

    /// Asserts a slot's displayed state.
    #[track_caller]
    pub fn expect_state(&self, group: &str, index: u32, state: &str) {
        assert_eq!(
            self.state(group, index),
            state,
            "state of {group} #{index} at {:?}",
            self.now
        );
    }

    /// Asserts the application's displayed state.
    #[track_caller]
    pub fn expect_app(&self, state: AppDisplay) {
        assert_eq!(self.core.display(), state, "application state");
    }

    /// The exit code, once [`Effect::Exit`] has been emitted.
    #[must_use]
    pub const fn exit_code(&self) -> Option<u8> {
        self.exit
    }

    /// Every effect so far, in order.
    #[must_use]
    pub fn effects(&self) -> &[Effect] {
        &self.effects
    }

    /// The effects not yet consumed by [`Harness::expect`].
    #[must_use]
    pub fn unseen(&self) -> &[Effect] {
        &self.effects[self.cursor..]
    }

    /// Forgets the effects so far: the next [`Harness::expect`] looks only
    /// at what happens from now on.
    pub fn mark(&mut self) {
        self.cursor = self.effects.len();
    }

    /// Finds the next effect that matches, and moves past it. Effects are
    /// consumed in order, so two calls check an order.
    #[track_caller]
    pub fn expect(&mut self, what: &str, pred: impl Fn(&Effect) -> bool) -> Effect {
        let found = self.find_unseen(pred);
        self.take(what, found)
    }

    /// The position of the next unseen effect that matches. The first half
    /// of [`Harness::expect`], for predicates that read the harness.
    #[must_use]
    pub fn find_unseen(&self, pred: impl Fn(&Effect) -> bool) -> Option<usize> {
        self.effects[self.cursor..].iter().position(pred)
    }

    /// Moves past the effect [`Harness::find_unseen`] found, or fails.
    #[track_caller]
    pub fn take(&mut self, what: &str, found: Option<usize>) -> Effect {
        match found {
            Some(i) => {
                let e = self.effects[self.cursor + i].clone();
                self.cursor += i + 1;
                e
            }
            None => panic!(
                "expected effect {what}; unseen effects: {:#?}",
                &self.effects[self.cursor..]
            ),
        }
    }

    /// Asserts that no unseen effect matches.
    #[track_caller]
    pub fn expect_none(&self, what: &str, pred: impl Fn(&Effect) -> bool) {
        if let Some(e) = self.effects[self.cursor..].iter().find(|e| pred(e)) {
            panic!("unexpected effect {what}: {e:#?}");
        }
    }

    /// Counts the effects so far that match.
    #[must_use]
    pub fn count(&self, pred: impl Fn(&Effect) -> bool) -> usize {
        self.effects.iter().filter(|e| pred(e)).count()
    }

    /// Every reply so far.
    #[must_use]
    pub fn replies(&self) -> Vec<(ReplyTo, Reply)> {
        self.effects
            .iter()
            .filter_map(|e| match e {
                Effect::Reply { to, reply } => Some((to.clone(), reply.clone())),
                _ => None,
            })
            .collect()
    }

    /// Every log record so far.
    #[must_use]
    pub fn logs(&self) -> Vec<LogRecord> {
        self.effects
            .iter()
            .filter_map(|e| match e {
                Effect::Log(r) => Some(r.clone()),
                _ => None,
            })
            .collect()
    }

    /// True if a log line contains `text`.
    #[must_use]
    pub fn logged(&self, text: &str) -> bool {
        self.logs().iter().any(|r| r.message.contains(text))
    }

    /// True if events are still scheduled (timers or delayed answers).
    #[must_use]
    pub fn has_scheduled(&self) -> bool {
        !self.queue.is_empty()
    }
}

/// `expect!(h, Effect::Stop { .. })`: the next unseen effect matching the
/// pattern, by [`Harness::expect`].
#[macro_export]
macro_rules! expect {
    ($h:expr, $pat:pat $(if $guard:expr)?) => {
        {
            let found = $h.find_unseen(|e| matches!(e, $pat $(if $guard)?));
            $h.take(stringify!($pat), found)
        }
    };
}

/// `expect_none!(h, Effect::Launch { .. })`: no unseen effect matches.
#[macro_export]
macro_rules! expect_none {
    ($h:expr, $pat:pat $(if $guard:expr)?) => {
        $h.expect_none(stringify!($pat), |e| matches!(e, $pat $(if $guard)?))
    };
}
