//! The supervisor task and the executor (DESIGN §6.1).
//!
//! The supervisor is one loop: take an event, pass it to the core, carry
//! out the effects. It is the only caller of the core, and it never
//! waits: the executor turns each effect into a spawned task or a call
//! that cannot block.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pinout_core::board::access::GroupAccess;
use pinout_core::control::{Reply, ReplyTo};
use pinout_core::event::{
    AppDisplay, Epoch, Event, Gen, LogRecord, Notification, SlotId, SlotLabel,
};
use pinout_core::host::Host;
use pinout_core::model::LogLevel;
use pinout_core::plan::{LaunchPlan, WatchPlan};
use pinout_core::reload::{LoadFailure, LoadJob, Loaded};
use pinout_core::vars::secret::SecretSet;
use pinout_core::{Core, Effect, Input, Options, OverlayInput, SlotRef};
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

use super::hooks::{self, RunningJobs};
use super::timer::Setting;
use super::{Ctx, fanout, instance, objects, spawn, spawn_blocking, tap};
use crate::control::reply::ReplyWriter;
use crate::host::RealHost;
use crate::host::systemd::{self, Systemd};
use crate::http::Query;
use crate::objects::manifest::{AccessLine, AllowLine};
use crate::observe::log::Labels;
use crate::observe::metrics;

/// Carries out the core's effects.
#[derive(Debug)]
pub struct Executor {
    ctx: Arc<Ctx>,
    host: RealHost,
    timers: mpsc::UnboundedSender<Setting>,
    replies: ReplyWriter,
    state: watch::Sender<AppDisplay>,
    /// The cancel switch of each slot's current launch.
    cancels: HashMap<SlotId, (Gen, watch::Sender<bool>)>,
    /// The stop task of each slot's current launch.
    stops: HashMap<SlotId, (Gen, AbortHandle)>,
    jobs: RunningJobs,
    secrets: SecretSet,
    /// What `pinout run` was given: a reload reads it again (C-7).
    source: ConfigSource,
    /// The task that polls the watched paths, and what asks it to look
    /// at one now.
    watcher: Option<(AbortHandle, mpsc::UnboundedSender<(u32, Epoch)>)>,
    /// The service manager, if there is one to tell (H-8).
    systemd: Option<Systemd>,
    /// A state the service manager has not been told yet.
    untold: Option<AppDisplay>,
    /// True once `READY=1` has been sent.
    ready_told: bool,
}

/// The config file and the command-line values of this run.
#[derive(Debug, Clone)]
pub struct ConfigSource {
    /// The config file, as given.
    pub config: String,
    /// Variable files and `name=value` pairs, as given.
    pub vars: Vec<String>,
}

/// The runtime's part of a reload (spec §9 step 1): read the config and
/// the overlay again, validate and evaluate.
fn load_config(
    host: &RealHost,
    source: &ConfigSource,
    overlay: Option<&Path>,
    job: LoadJob,
) -> Result<Box<Loaded>, LoadFailure> {
    let text = host
        .read_file(&source.config)
        .map_err(|e| LoadFailure::new(format!("{}: cannot read config: {e}", source.config)))?;
    let overlay = match overlay {
        Some(path) => {
            let name = path.to_string_lossy().into_owned();
            let text = host
                .read_file(&name)
                .map_err(|e| LoadFailure::new(format!("{name}: cannot read overlay: {e}")))?;
            Some((name, text))
        }
        None => None,
    };
    job.load(
        &Input {
            config_name: &source.config,
            config_text: &text,
            cli_vars: &source.vars,
            // The objects of the running application exist, and are its
            // own.
            options: Options {
                run_shell: false,
                check_owned: false,
            },
            overlay: overlay
                .as_ref()
                .map(|(name, text)| OverlayInput { name, text }),
        },
        host,
    )
}

fn labels(slot: &SlotLabel) -> Labels {
    Labels {
        stage: slot.stage.clone(),
        group: slot.group.clone(),
        index: slot.index,
        pid: slot.pid,
    }
}

impl Executor {
    /// An executor for one run.
    #[must_use]
    pub fn new(
        ctx: Arc<Ctx>,
        host: RealHost,
        timers: mpsc::UnboundedSender<Setting>,
        replies: ReplyWriter,
        state: watch::Sender<AppDisplay>,
        secrets: SecretSet,
        source: ConfigSource,
    ) -> Self {
        Self {
            ctx,
            host,
            timers,
            replies,
            state,
            cancels: HashMap::new(),
            stops: HashMap::new(),
            jobs: RunningJobs::default(),
            secrets,
            source,
            watcher: None,
            systemd: None,
            untold: None,
            ready_told: false,
        }
    }

    /// Reports state changes to this service manager (H-8).
    #[must_use]
    pub fn with_systemd(mut self, systemd: Option<Systemd>) -> Self {
        self.systemd = systemd;
        self
    }

    /// Tells the service manager about a state change (spec §13.6), once
    /// the effects of an event have been carried out and the core shows
    /// which instances have failed.
    fn tell_systemd(&mut self, core: &Core) {
        let (Some(display), Some(sd)) = (self.untold.take(), self.systemd.as_ref()) else {
            return;
        };
        let failed: Vec<String> = if display == AppDisplay::Degraded {
            core.slots()
                .iter()
                .filter(|s| s.state == pinout_core::slot::SlotState::Failed)
                .map(|s| format!("{}#{}", s.group, s.index))
                .collect()
        } else {
            Vec::new()
        };
        match display {
            AppDisplay::Running | AppDisplay::Degraded if !self.ready_told => {
                self.ready_told = true;
                sd.send("READY=1");
            }
            AppDisplay::Stopping => sd.send("STOPPING=1"),
            _ => {}
        }
        sd.send(&systemd::status_line(display.as_str(), &failed));
    }

    /// The switch that cancels the tasks of a launch; made on first use.
    fn cancel_switch(&mut self, slot: SlotRef) -> watch::Receiver<bool> {
        match self.cancels.get(&slot.slot) {
            Some((generation, tx)) if *generation == slot.generation => tx.subscribe(),
            _ => {
                let (tx, rx) = watch::channel(false);
                self.cancels.insert(slot.slot, (slot.generation, tx));
                rx
            }
        }
    }

    /// Secret values of a launch are scrubbed from every log record from
    /// now on, whoever writes them (P-11d).
    fn learn_secrets(&mut self, plan: &LaunchPlan) {
        let before = self.secrets.len();
        for value in plan
            .env
            .iter()
            .map(|e| &e.value)
            .chain(plan.argv.iter())
            .filter(|v| v.secret)
        {
            self.secrets.add(&value.text);
        }
        if self.secrets.len() != before {
            self.ctx.logger.set_secrets(self.secrets.clone());
        }
    }

    fn log(&self, record: &LogRecord) {
        let labels = record.slot.as_ref().map(labels);
        let fields: &[(&str, &dyn std::fmt::Display)] = if record.audit {
            &[("audit", &true)]
        } else {
            &[]
        };
        self.ctx
            .logger
            .log(record.level, labels.as_ref(), &record.message, fields);
    }

    /// Lifecycle events go to the log and to the notification queue
    /// (O-7); event hooks are the core's business.
    fn notify(&self, n: &Notification) {
        self.ctx.notifier.publish(n);
        let logger = &self.ctx.logger;
        match (&n.slot, &n.stage) {
            (Some(slot), _) => {
                // The core logs exits itself, with the status (S-1).
                let level = if n.name == "exited" {
                    LogLevel::Debug
                } else {
                    LogLevel::Info
                };
                let fields: &[(&str, &dyn std::fmt::Display)] = if n.detail.is_empty() {
                    &[]
                } else {
                    &[("detail", &n.detail)]
                };
                logger.log(level, Some(&labels(slot)), n.name, fields);
            }
            (None, Some(stage)) => {
                logger.log(LogLevel::Info, None, n.name, &[("stage", stage)]);
            }
            (None, None) => {
                logger.log(LogLevel::Debug, None, n.name, &[("detail", &n.detail)]);
            }
        }
    }

    /// Carries out one effect. Returns the exit code for
    /// [`Effect::Exit`], which ends the supervisor loop.
    pub fn run(&mut self, effect: Effect) -> Option<u8> {
        let ctx = &self.ctx;
        match effect {
            Effect::RunHooks { point, hooks } => {
                spawn(
                    "hooks",
                    ctx,
                    hooks::run_hooks(Arc::clone(ctx), point, hooks),
                );
            }
            Effect::CreateObjects(plan) => {
                let c = Arc::clone(ctx);
                spawn("create objects", ctx, async move {
                    let b = Arc::clone(&c);
                    let created =
                        tokio::task::spawn_blocking(move || objects::create(&b, &plan)).await;
                    match created {
                        Ok(event) => {
                            if matches!(event, Event::ObjectsCreated(Ok(()))) {
                                // Spec §6.2 step 6: the notification queue
                                // exists, and the fan-outs start before
                                // the first stage.
                                c.notifier.arm(true);
                                fanout::start(&c);
                            }
                            c.send(event).await;
                        }
                        Err(e) => {
                            c.logger.critical(&format!(
                                "internal error: task `create objects` failed: {e}"
                            ));
                            c.send(Event::TaskPanicked("create objects".to_owned()))
                                .await;
                        }
                    }
                });
            }
            Effect::DestroyObjects => {
                let c = Arc::clone(ctx);
                spawn("destroy objects", ctx, async move {
                    // Every stage has stopped: the fan-outs forward what
                    // is left and go (spec §11.5), then the snapshots are
                    // written and the objects destroyed (§11.2).
                    fanout::stop(&c).await;
                    // The core has ended every tap by now, or has given
                    // up waiting for one: nothing of a tap outlives the
                    // objects.
                    tap::stop_all(&c).await;
                    let b = Arc::clone(&c);
                    let destroyed = tokio::task::spawn_blocking(move || {
                        b.notifier.arm(false);
                        objects::destroy(&b)
                    })
                    .await;
                    match destroyed {
                        Ok(event) => c.send(event).await,
                        Err(e) => {
                            c.logger.critical(&format!(
                                "internal error: task `destroy objects` failed: {e}"
                            ));
                            c.send(Event::ObjectsDestroyed { failures: 1 }).await;
                        }
                    }
                });
            }
            Effect::EvalInstance { slot, job } => {
                let host = self.host.clone();
                spawn_blocking("evaluate instance", ctx, move || {
                    Some(Event::SlotEvaluated(slot, Box::new(job.run(&host))))
                });
            }
            Effect::Launch { slot, plan } => {
                self.learn_secrets(&plan);
                let cancel = self.cancel_switch(slot);
                let ctx = &self.ctx;
                spawn(
                    "launch",
                    ctx,
                    instance::launch(Arc::clone(ctx), slot, plan, cancel),
                );
            }
            Effect::AwaitReady {
                slot, settle, late, ..
            } => {
                let cancel = self.cancel_switch(slot);
                let ctx = &self.ctx;
                spawn(
                    "readiness",
                    ctx,
                    instance::await_ready(Arc::clone(ctx), slot, settle, late, cancel),
                );
            }
            Effect::Cancel { slot } => {
                if let Some((generation, tx)) = self.cancels.get(&slot.slot) {
                    if *generation == slot.generation {
                        tx.send_replace(true);
                    }
                }
            }
            Effect::Stop {
                slot,
                steps,
                grace,
                signal_group,
                ..
            } => {
                let task = spawn(
                    "stop",
                    ctx,
                    instance::stop(Arc::clone(ctx), slot, steps, grace, signal_group),
                );
                self.stops
                    .insert(slot.slot, (slot.generation, task.abort_handle()));
            }
            Effect::Kill {
                slot, signal_group, ..
            } => {
                // The kill takes over from a stop sequence in progress.
                if let Some((generation, task)) = self.stops.remove(&slot.slot) {
                    if generation == slot.generation {
                        task.abort();
                    }
                }
                spawn(
                    "kill",
                    ctx,
                    instance::kill(Arc::clone(ctx), slot, signal_group),
                );
            }
            Effect::RunOnStop { slot, actions } => {
                spawn(
                    "on-stop actions",
                    ctx,
                    instance::on_stop(Arc::clone(ctx), slot, actions),
                );
            }
            Effect::SetTimer { key, epoch, at } => {
                let _ = self.timers.send((key, epoch, at));
            }
            Effect::Reply { to, reply } => self.replies.send(to, reply),
            Effect::Log(record) => self.log(&record),
            Effect::Notify(n) => self.notify(&n),
            Effect::AppState(display) => {
                self.state.send_replace(display);
                self.untold = Some(display);
            }
            Effect::Manifest(change) => ctx.objects.record(&change),
            Effect::RunJob { job, plan } => {
                spawn(
                    "job",
                    ctx,
                    hooks::run_job(Arc::clone(ctx), job, plan, Arc::clone(&self.jobs)),
                );
            }
            Effect::StopJobs => hooks::stop_jobs(ctx, &self.jobs),
            Effect::Exit(code) => {
                // A failed snapshot at shutdown does not stop the
                // shutdown, but the run did not end well (spec §11.2).
                return Some(if code == 0 && ctx.objects.snapshot_failed() {
                    2
                } else {
                    code
                });
            }
            Effect::LoadConfig { reload, job } => {
                let host = self.host.clone();
                let source = self.source.clone();
                // A relative overlay path is resolved against the
                // directory pinout was started in (spec §9 step 6).
                let overlay_path = job.overlay().map(|p| ctx.abs(p));
                spawn_blocking("load config", ctx, move || {
                    let result = load_config(&host, &source, overlay_path.as_deref(), *job);
                    Some(Event::ConfigLoaded { reload, result })
                });
            }
            Effect::AddObjects { reload, objects } => {
                let c = Arc::clone(ctx);
                spawn_blocking("add objects", ctx, move || {
                    Some(objects::add(&c, reload, &objects))
                });
            }
            Effect::RemoveObjects(objects) => {
                let c = Arc::clone(ctx);
                spawn_blocking("remove objects", ctx, move || {
                    objects::remove(&c, &objects);
                    None
                });
            }
            Effect::RunEventHook {
                hook,
                command,
                timeout,
            } => {
                spawn(
                    "event hook",
                    ctx,
                    hooks::run_event_hook(Arc::clone(ctx), hook, command, timeout),
                );
            }
            Effect::SetLogLevel { level, group } => {
                ctx.logger.set_level(level, group.as_deref());
            }
            Effect::GatherStatus { request, .. } => {
                let c = Arc::clone(ctx);
                spawn_blocking("gather status", ctx, move || {
                    Some(Event::StatusInput {
                        request,
                        input: Box::new(metrics::gather(&c)),
                    })
                });
            }
            Effect::Snapshot {
                request,
                app,
                object,
                physical,
                path,
            } => {
                let c = Arc::clone(ctx);
                spawn_blocking("snapshot", ctx, move || {
                    Some(objects::snapshot(
                        &c, request, &app, &object, &physical, &path,
                    ))
                });
            }
            Effect::StartWatches(watches) => {
                if let Some((old, _)) = self.watcher.take() {
                    old.abort();
                }
                if !watches.is_empty() {
                    let (check, checks) = mpsc::unbounded_channel();
                    let polls = watch_paths(Arc::clone(ctx), watches, checks);
                    let task = spawn("watches", ctx, polls);
                    self.watcher = Some((task.abort_handle(), check));
                }
            }
            Effect::CheckWatch { watch, epoch } => {
                if let Some((_, check)) = &self.watcher {
                    let _ = check.send((watch, epoch));
                }
            }
            Effect::StopWatches => {
                if let Some((old, _)) = self.watcher.take() {
                    old.abort();
                }
            }
            Effect::ManagedSend { slot, line } => instance::managed_send(ctx, slot, line),
            Effect::StartTap {
                tap,
                tap_queue,
                copy_queue,
                to,
            } => tap::start(
                ctx,
                tap::TapSpec {
                    tap,
                    tap_queue,
                    copy_queue,
                    to,
                },
            ),
            Effect::AwaitTapDrained { tap } => tap::await_drained(ctx, tap),
            Effect::StopTap { tap } => tap::stop(ctx, tap),
            Effect::StartOutputTap { tap, queue, slots } => {
                tap::start_output_tap(ctx, tap, queue, &slots);
            }
            Effect::StopOutputTap { tap } => tap::stop_output_tap(ctx, tap),
            other => {
                // Whatever the core gains: said, never dropped silently.
                let text = format!("{other:?}");
                let name = text
                    .split(|c: char| !c.is_alphanumeric())
                    .next()
                    .unwrap_or_default();
                ctx.logger.warning(&format!("unsupported effect: {name}"));
            }
        }
        None
    }
}

/// What a poll sees of a watched path (spec §13.4).
type Seen = Option<(u64, u64, Option<std::time::SystemTime>, Option<PathBuf>)>;

fn look(path: &std::path::Path) -> Seen {
    use std::os::unix::fs::MetadataExt;
    let link = std::fs::read_link(path).ok();
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.ino(), meta.len(), meta.modified().ok(), link))
}

/// [`Effect::StartWatches`]: polls every path at its interval and sends
/// [`Event::WatchChanged`] for each poll that differs from the one
/// before (H-6). Settling is the core's business; when it asks
/// ([`Effect::CheckWatch`]), a path is looked at without waiting for its
/// next poll.
async fn watch_paths(
    ctx: Arc<Ctx>,
    watches: Arc<[WatchPlan]>,
    mut checks: mpsc::UnboundedReceiver<(u32, Epoch)>,
) {
    let mut state: Vec<(u32, PathBuf, Duration, tokio::time::Instant, Seen)> = Vec::new();
    let now = tokio::time::Instant::now();
    for (i, w) in watches.iter().enumerate() {
        let Ok(index) = u32::try_from(i) else { break };
        let path = ctx.abs(&w.path.text);
        let poll = w.poll.max(Duration::from_millis(10));
        let seen = look(&path);
        state.push((
            index,
            path,
            poll,
            now.checked_add(poll).unwrap_or(now),
            seen,
        ));
    }
    loop {
        let Some(next) = state.iter().map(|s| s.3).min() else {
            return;
        };
        let check = tokio::select! {
            () = tokio::time::sleep_until(next) => None,
            Some(check) = checks.recv() => Some(check),
        };
        if let Some((watch, epoch)) = check {
            if let Some((_, path, _, _, seen)) = state.iter_mut().find(|s| s.0 == watch) {
                let current = look(path);
                let event = if current == *seen {
                    Event::WatchQuiet { watch, epoch }
                } else {
                    *seen = current;
                    Event::WatchChanged(watch)
                };
                ctx.send(event).await;
            }
            continue;
        }
        let now = tokio::time::Instant::now();
        for (index, path, poll, due, seen) in &mut state {
            if *due > now {
                continue;
            }
            *due = now.checked_add(*poll).unwrap_or(now);
            let current = look(path);
            if current != *seen {
                *seen = current;
                ctx.send(Event::WatchChanged(*index)).await;
            }
        }
    }
}

/// The manifest's `allow` lines for a configuration (spec §5.5): the
/// commands each group may send on its own control queue, for the tools
/// of `pinout mcp` (I-8).
fn allow_lines(core: &Core) -> Vec<AllowLine> {
    core.app()
        .groups
        .iter()
        .filter_map(|g| {
            let c = g.control.as_ref().filter(|c| !c.allow.is_empty())?;
            Some(AllowLine {
                group: g.name.clone(),
                commands: c.allow.clone(),
                approve: c.approve,
            })
        })
        .collect()
}

/// The manifest's `access` lines for a configuration (spec §5.5): what
/// each group may do to each map, for the guard of `pinout map` (BB-3a).
fn access_lines(core: &Core) -> Vec<AccessLine> {
    let app = core.app();
    let maps: Vec<&str> = app
        .objects
        .iter()
        .filter(|o| o.kind == pinout_core::objects::ObjectKind::Map)
        .map(|o| o.name.as_str())
        .collect();
    let mut lines = Vec::new();
    for group in &app.groups {
        let Some(access) = GroupAccess::of(app, &group.name) else {
            continue;
        };
        for map in &maps {
            let (read, write) = access.on(map);
            if read || write {
                lines.push(AccessLine {
                    group: group.name.clone(),
                    map: (*map).to_owned(),
                    read,
                    write,
                });
            }
        }
    }
    lines
}

/// In a build without the `p2` feature: the refusal of a control command
/// of priority P2 (spec §8.5). Such a command never reaches the core.
fn p1_refusal(event: &Event) -> Option<(Option<ReplyTo>, String)> {
    use pinout_core::control::Command as C;
    if cfg!(feature = "p2") {
        return None;
    }
    let Event::Command(request) = event else {
        return None;
    };
    let Ok(command) = &request.command else {
        return None;
    };
    if matches!(
        command,
        C::Shutdown | C::Abort(_) | C::Stop(_) | C::Start(_) | C::Restart(_)
    ) {
        return None;
    }
    let to = request.reply.as_ref().map(|queue| ReplyTo {
        queue: queue.clone(),
        id: request.id,
    });
    let word = request
        .text
        .split_whitespace()
        .find(|w| !w.starts_with('@'));
    Some((
        to,
        format!(
            "`{}` is not available: this pinout was built without the P2 features",
            word.unwrap_or_default()
        ),
    ))
}

/// What the supervisor waits for.
enum Next {
    Event(Option<Event>),
    Query(Query),
    Watchdog,
}

/// The supervisor loop: runs the application from [`Event::Start`] to
/// [`Effect::Exit`] and returns the exit code. Between events it answers
/// document requests from the HTTP endpoint and pets the service
/// manager's watchdog, so a stuck supervisor stops doing either.
pub async fn run(
    mut core: Core,
    mut exec: Executor,
    mut events: mpsc::Receiver<Event>,
    mut queries: mpsc::Receiver<Query>,
) -> u8 {
    let ctx = Arc::clone(&exec.ctx);
    let host = exec.host.clone();
    ctx.fanouts.configure(fanout::specs(&core));
    let mut config = Arc::as_ptr(core.app());
    ctx.objects
        .set_access(access_lines(&core), allow_lines(&core));
    let mut watchdog = exec
        .systemd
        .as_ref()
        .and_then(Systemd::watchdog)
        .map(tokio::time::interval);
    let mut next = Some(Event::Start);
    loop {
        let Some(event) = next.take() else {
            // Unreachable while `ctx` holds a sender; if it happens, the
            // core is told so that it shuts down in order.
            ctx.logger
                .critical("internal error: the event channel closed");
            return 2;
        };
        #[cfg(debug_assertions)]
        fault::check();
        let effects = match p1_refusal(&event) {
            Some((to, message)) => {
                ctx.logger.warning(&format!("command refused: {message}"));
                if let Some(to) = to {
                    let reply = Reply::Done { ok: false, message };
                    exec.replies.send(to, reply);
                }
                Vec::new()
            }
            None => core.handle(ctx.now(), event, &host),
        };
        for effect in effects {
            if let Some(code) = exec.run(effect) {
                return code;
            }
        }
        exec.tell_systemd(&core);
        if Arc::as_ptr(core.app()) != config {
            // A reload installed a new configuration.
            config = Arc::as_ptr(core.app());
            ctx.objects
                .set_access(access_lines(&core), allow_lines(&core));
        }
        next = loop {
            let waited = tokio::select! {
                biased;
                e = events.recv() => Next::Event(e),
                Some(q) = queries.recv() => Next::Query(q),
                Some(_) = async {
                    match watchdog.as_mut() {
                        Some(w) => Some(w.tick().await),
                        None => None,
                    }
                } => Next::Watchdog,
            };
            match waited {
                Next::Event(e) => break e,
                Next::Query(q) => {
                    let doc = core.document(ctx.now(), host.pid(), q.kind, &q.input);
                    let _ = q.reply.send(doc.to_json());
                }
                Next::Watchdog => {
                    if let Some(sd) = &exec.systemd {
                        sd.send("WATCHDOG=1");
                    }
                }
            }
        };
    }
}

/// Fault injection for the tests of the lost-supervisor path (spec
/// §15.2). Debug builds only: a release binary has no such switch.
#[cfg(debug_assertions)]
mod fault {
    use std::path::PathBuf;
    use std::sync::OnceLock;

    /// The variable that names a trigger file.
    const VAR: &str = "PINOUT_FAULT_SUPERVISOR_PANIC";

    /// Panics in the supervisor, as a bug in the core would, once the
    /// file named by [`VAR`] exists.
    #[allow(clippy::panic, reason = "the panic is the fault being injected")]
    pub fn check() {
        static TRIGGER: OnceLock<Option<PathBuf>> = OnceLock::new();
        let trigger = TRIGGER.get_or_init(|| std::env::var_os(VAR).map(PathBuf::from));
        if trigger.as_ref().is_some_and(|p| p.exists()) {
            panic!("injected fault ({VAR})");
        }
    }
}
