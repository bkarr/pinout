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
use crate::slot::SlotState;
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
        Self::with_app(app, host)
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
            custom: None,
            now: Time::ZERO,
            seq: 0,
            queue: BTreeMap::new(),
            effects: Vec::new(),
            cursor: 0,
            next_pid: 1000,
            exit: None,
            check_invariants: true,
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
        let fx = self.core.handle(self.now, event, &self.host);
        if self.check_invariants {
            let bad = conform::violations(&self.core);
            assert!(
                bad.is_empty(),
                "invariant(s) {bad:?} violated after {shown}\nstate: {:#?}",
                self.core.abstract_state()
            );
        }
        for e in fx {
            self.answer(&e);
            self.effects.push(e);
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
            Effect::Launch { slot, .. } => match r.launch {
                Some((d, LaunchAnswer::Spawn)) => {
                    self.next_pid += 1;
                    self.schedule(d, Event::Spawned(*slot, self.next_pid));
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
