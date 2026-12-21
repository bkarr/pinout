//! `pinout run` (spec §6.2, DESIGN §13): the startup sequence up to the
//! async runtime, the runtime itself, and the way out.
//!
//! ```text
//! validate (single-threaded) ─► daemonize ─► core, pid file, limits, env ─► runtime
//!     exit 1                                    exit 1 / 2                    │
//!                                  supervisor loop until Effect::Exit ◄───────┘
//!                                  (a lost supervisor: emergency cleanup, exit 2)
//! ```

use std::io::Write;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use pinout_core::diag::{Diagnostics, Severity};
use pinout_core::event::{AppDisplay, Event, Sig};
use pinout_core::host::Host;
use pinout_core::plan::AppPlan;
use pinout_core::vars::secret::SecretSet;
use pinout_core::{Core, Input, Options, validate};
use tokio::net::TcpListener;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{mpsc, watch};

use crate::clean::{self, CleanOptions};
use crate::cli::RunArgs;
use crate::control::reply::ReplyWriter;
use crate::discover::{self, Roots};
use crate::emergency;
use crate::exec::objects::{self, Objects, SharedManifest};
use crate::exec::supervisor::{self, ConfigSource, Executor};
use crate::exec::{self, CatchUnwind, Ctx, EVENT_CAPACITY, lock};
use crate::exit::ExitCode;
use crate::host::lock::{LockError, SingletonLock};
use crate::host::pidfile::PidFile;
use crate::host::systemd::Systemd;
use crate::host::{RealHost, daemon, limits};
use crate::http::{self, Endpoint};
use crate::observe::log::{LogConfig, Logger, Target};
use crate::observe::metrics;
use crate::observe::notify::Notifier;
use crate::observe::output::{self, CHANNEL_LINES};

/// The log, for the panic hook: a panic in a task is caught and handled
/// (spec §15.2), but what it said belongs in the log.
static PANIC_LOG: OnceLock<Logger> = OnceLock::new();

/// Installs the panic hook (spec §15.2): a clear message on stderr and in
/// the log. What happens next is decided where the panic is caught.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let message = exec::panic_message(info.payload());
        let place = info
            .location()
            .map(|l| format!(" at {}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let text = format!("internal error (this is a bug in pinout): {message}{place}");
        let _ = writeln!(std::io::stderr(), "pinout: {text}");
        if let Some(log) = PANIC_LOG.get() {
            log.critical(&text);
        }
    }));
}

/// Where messages go between validation and the log being set up. After
/// `--daemon` has pointed the standard streams at `/dev/null`, that is
/// still the terminal pinout was started from.
struct Console(Option<std::fs::File>);

impl Console {
    fn say(&mut self, text: &str) {
        let text = if text.ends_with('\n') || text.is_empty() {
            text.to_owned()
        } else {
            format!("{text}\n")
        };
        let _ = match &mut self.0 {
            Some(f) => f.write_all(text.as_bytes()),
            None => std::io::stderr().write_all(text.as_bytes()),
        };
    }
}

/// Warns about dead instances of the same application, or cleans up
/// after them with `--clean-stale` (NF-7b).
fn stale_instances(app_id: &str, clean_stale: bool, console: &mut Console) {
    let roots = Roots::default();
    let Ok(instances) = discover::scan(&roots, true) else {
        return;
    };
    for i in instances.iter().filter(|i| i.app_id == app_id && !i.alive) {
        if !clean_stale {
            console.say(&format!(
                "pinout: warning: a dead instance {app_id}:{} left objects behind; \
                 remove them with `pinout clean {app_id}:{}` or run with --clean-stale",
                i.pid, i.pid
            ));
            continue;
        }
        match clean::clean_instance(app_id, i.pid, &CleanOptions::default()) {
            Ok(report) => console.say(&clean::describe(i, &report)),
            Err(e) => console.say(&format!("pinout: cannot clean {app_id}:{}: {e}", i.pid)),
        }
    }
}

/// Everything the runtime is built from.
struct Setup {
    core: Core,
    plan: AppPlan,
    host: RealHost,
    base_dir: PathBuf,
    logger: Logger,
    manifest: SharedManifest,
    secrets: SecretSet,
    source: ConfigSource,
}

/// Runs an application until it has shut down. Returns the exit code
/// (spec §15.1).
pub fn run(args: &RunArgs) -> ExitCode {
    let mut console = Console(None);
    let base_dir = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            console.say(&format!("pinout: cannot tell the working directory: {e}"));
            return ExitCode::Runtime;
        }
    };
    // Relative paths keep their meaning after `--daemon` has changed the
    // working directory.
    let host = RealHost::in_dir(&base_dir);

    // Step 2: validate, single-threaded. Shell variables are not run here
    // but once, when the core pins its values below.
    let text = match host.read_file(&args.config) {
        Ok(t) => t,
        Err(e) => {
            console.say(&format!("{}: cannot read config: {e}", args.config));
            return ExitCode::Config;
        }
    };
    let outcome = validate(
        &Input {
            config_name: &args.config,
            config_text: &text,
            cli_vars: &args.vars,
            options: Options {
                run_shell: false,
                check_owned: true,
            },
            overlay: None,
        },
        &host,
    );
    let secrets = outcome
        .resolved
        .as_ref()
        .map(|r| r.secrets.clone())
        .unwrap_or_default();
    console.say(&secrets.scrub(&outcome.diags.render_plain(&outcome.sources)));
    let Some(app) = outcome.app.clone() else {
        console.say(&format!(
            "{}: {} error(s); nothing was started",
            args.config,
            outcome.diags.error_count()
        ));
        // A name that is already taken is a validation error (SO-2b)
        // with the exit code of a conflict (CLI-3), unless the config
        // has other errors as well.
        let only_conflicts = outcome
            .diags
            .all()
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .all(|d| d.code == "objects::exists");
        return if only_conflicts {
            ExitCode::Conflict
        } else {
            ExitCode::Config
        };
    };
    if let Some(r) = &outcome.resolved {
        if !r.app.id.unknown {
            stale_instances(&r.app.id.text, args.clean_stale, &mut console);
        }
    }

    // Step 3: daemonize, before any thread exists.
    if args.daemon {
        let saved = std::io::stderr().as_fd().try_clone_to_owned();
        if let Err(e) = daemon::daemonize() {
            console.say(&format!("pinout: {e}"));
            return ExitCode::Runtime;
        }
        console = Console(saved.ok().map(std::fs::File::from));
    }

    // The core, built by the process that will run it: owned object names
    // carry its pid. Global, stage and group values are pinned here, shell
    // variables included, with blocking waits (nothing else runs yet).
    let core = match Core::new(app, &host) {
        Ok(c) => c,
        Err(errors) => {
            let mut diags = Diagnostics::new();
            for e in errors.iter().filter(|e| !e.echo) {
                diags.push(e.code, &e.at, e.message.clone());
            }
            console.say(&secrets.scrub(&diags.render_plain(&outcome.sources)));
            console.say(&format!(
                "{}: {} error(s); nothing was started",
                args.config,
                diags.error_count()
            ));
            return ExitCode::Config;
        }
    };
    let plan = core.app_plan().clone();
    let abs = |p: &str| -> PathBuf {
        if Path::new(p).is_absolute() {
            PathBuf::from(p)
        } else {
            base_dir.join(p)
        }
    };

    // The singleton lock (H-1), before anything is created: the pid file
    // included, which would otherwise name the wrong pinout. It is held
    // until `run` returns, on every path.
    let singleton = match &plan.lock {
        None => None,
        Some((dir, name)) => {
            match SingletonLock::acquire(
                &abs(&dir.text),
                &name.text,
                &host.hostname(),
                host.pid(),
                crate::os::sys::pid_exists,
                |w| console.say(&format!("pinout: warning: {w}")),
            ) {
                Ok(l) => Some(l),
                Err(e @ LockError::Held { .. }) => {
                    console.say(&format!("pinout: {e}"));
                    return ExitCode::Conflict;
                }
                Err(e) => {
                    console.say(&format!("pinout: {e}"));
                    return ExitCode::Runtime;
                }
            }
        }
    };

    let pid_file = match plan
        .pid_file
        .as_ref()
        .map(|p| PidFile::write(&abs(&p.text)))
    {
        None => None,
        Some(Ok(f)) => Some(f),
        Some(Err(e)) => {
            console.say(&format!("pinout: cannot write the pid file: {e}"));
            return ExitCode::Runtime;
        }
    };
    let leave = |code: ExitCode, pid_file: &Option<PidFile>| {
        if let Some(f) = pid_file {
            let _ = f.remove();
        }
        code
    };

    // Step 4: host setup, still single-threaded.
    if let Err(e) = limits::apply_limits(&plan.limits).and_then(|()| limits::apply_env(&plan.env)) {
        console.say(&format!("pinout: {e}"));
        return leave(ExitCode::Runtime, &pid_file);
    }
    let logger = LogConfig::from_plan(&plan)
        .map(|mut c| {
            if let Target::File { path, .. } = &mut c.target {
                if path.is_relative() {
                    *path = base_dir.join(&*path);
                }
            }
            c
        })
        .and_then(|c| Logger::new(&c));
    let logger = match logger {
        Ok(l) => l,
        Err(e) => {
            console.say(&format!("pinout: {e}"));
            return leave(ExitCode::Runtime, &pid_file);
        }
    };
    logger.set_secrets(secrets.clone());
    let _ = PANIC_LOG.set(logger.clone());
    if let Some(l) = &singleton {
        logger.info(&format!("holding the lock {}", l.path().display()));
    }
    if plan.jobs.iter().any(|j| j.cron.is_some()) {
        if let Err(e) = jiff::tz::TimeZone::try_system() {
            logger.warning(&format!(
                "no time zone found ({e}): job schedules are read in UTC"
            ));
        }
    }
    drop(console);

    let pid = host.pid();
    let start_time = discover::process_start(Path::new("/proc"), pid).unwrap_or(0);
    let start_ticks = discover::start_ticks(Path::new("/proc"), pid);
    let manifest = objects::new_manifest(&plan.id.text, pid, start_time, start_ticks);
    let setup = Setup {
        core,
        plan,
        host,
        base_dir,
        logger: logger.clone(),
        manifest: Arc::clone(&manifest),
        secrets,
        source: ConfigSource {
            config: args.config.clone(),
            vars: args.vars.clone(),
        },
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("pinout")
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            logger.critical(&format!("cannot start the runtime: {e}"));
            return leave(ExitCode::Runtime, &pid_file);
        }
    };
    let code = match runtime.block_on(CatchUnwind::new(supervise(setup))) {
        Ok(code) => code,
        Err(message) => {
            // The supervisor is lost, and the core with it: no orderly
            // shutdown is possible (spec §15.2).
            logger.critical(&format!(
                "internal error: the supervisor panicked: {message}; emergency cleanup"
            ));
            let copy = lock(&manifest).manifest.clone();
            let report = emergency::cleanup(
                &copy,
                &Roots::default(),
                pid_file.as_ref().map(PidFile::path),
            );
            logger.critical(&format!(
                "emergency cleanup: killed {} process group(s), removed {} object(s), {} failure(s)",
                report.killed.len(),
                report.objects.removed.len(),
                report.objects.failed.len()
            ));
            2
        }
    };
    runtime.shutdown_background();
    leave(ExitCode::from_run(code), &pid_file)
}

async fn forward_signals(ctx: Arc<Ctx>, mut term: Signal, mut int: Signal, mut hup: Signal) {
    loop {
        let sig = tokio::select! {
            _ = term.recv() => Sig::Term,
            _ = int.recv() => Sig::Int,
            _ = hup.recv() => Sig::Hup,
        };
        ctx.send(Event::Signal(sig)).await;
    }
}

/// Waits, for at most `limit`, until the lines of child output handed
/// over so far have been written to the log.
async fn drain_output(ctx: &Ctx, limit: Duration) {
    let step = Duration::from_millis(5);
    let mut waited = Duration::ZERO;
    while ctx.output.capacity() < ctx.output.max_capacity() && waited < limit {
        tokio::time::sleep(step).await;
        waited = waited.saturating_add(step);
    }
    // The line the writer has just taken off the channel.
    tokio::time::sleep(step).await;
}

/// Steps 4 to 9 of spec §6.2 and the whole run: the tasks around the
/// supervisor, then the supervisor loop itself, on this task.
async fn supervise(setup: Setup) -> u8 {
    let Setup {
        core,
        plan,
        host,
        base_dir,
        logger,
        manifest,
        secrets,
        source,
    } = setup;
    let (events_tx, events_rx) = mpsc::channel::<Event>(EVENT_CAPACITY);
    let (output_tx, output_rx) = mpsc::channel(CHANNEL_LINES);
    // The notification queue (O-7), by the physical name the core gave it.
    let notify_queue = core.app().notify.and_then(|id| {
        core.objects()
            .objects
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.physical.text.clone())
    });
    let notifier = match Notifier::start(notify_queue, logger.clone()) {
        Ok(n) => n,
        Err(e) => {
            logger.critical(&format!("cannot start the notifier: {e}"));
            return 2;
        }
    };
    let ctx = Arc::new(Ctx {
        events: events_tx,
        logger: logger.clone(),
        origin: tokio::time::Instant::now(),
        app_id: plan.id.text.clone(),
        shell: plan.shell.text.clone(),
        base_dir,
        output: output_tx,
        rotation: (plan.log_max_size, plan.log_keep),
        instances: Mutex::default(),
        objects: Objects::new(manifest, plan.shm_warn_free),
        samples: metrics::Samples::default(),
        notifier,
        fanouts: exec::fanout::Fanouts::default(),
        taps: exec::tap::Taps::default(),
        out_taps: Arc::default(),
    });
    let fatal = |what: &str, e: &dyn std::fmt::Display| {
        logger.critical(&format!("{what}: {e}"));
        2
    };

    // The log writer for child output blocks on the log, so it has a
    // thread of its own (spec §12.2).
    let writer_log = logger.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("output".to_owned())
        .spawn(move || output::write_lines(output_rx, &writer_log))
    {
        return fatal("cannot start the output writer", &e);
    }
    let (replies, reply_thread) = match ReplyWriter::start(logger.clone()) {
        Ok(r) => r,
        Err(e) => return fatal("cannot start the reply writer", &e),
    };

    // Signals become events; nothing else happens in signal context
    // (spec §8.7, C-6c).
    let streams = signal(SignalKind::terminate()).and_then(|term| {
        Ok((
            term,
            signal(SignalKind::interrupt())?,
            signal(SignalKind::hangup())?,
        ))
    });
    let (term, int, hup) = match streams {
        Ok(s) => s,
        Err(e) => return fatal("cannot listen for signals", &e),
    };
    exec::spawn(
        "signals",
        &ctx,
        forward_signals(Arc::clone(&ctx), term, int, hup),
    );

    let (state_tx, state_rx) = watch::channel(AppDisplay::Starting);
    let (query_tx, query_rx) = mpsc::channel::<http::Query>(16);
    if plan.health_port != 0 {
        let (detail, second) = http::layout(&plan.health_address.text, &plan.detail_address.text);
        let mut wanted = vec![(plan.health_address.text.clone(), detail)];
        wanted.extend(second.map(|address| (address, http::Detail::All)));
        for (address, detail) in wanted {
            match TcpListener::bind((address.as_str(), plan.health_port)).await {
                Ok(listener) => {
                    let endpoint = Endpoint {
                        state: state_rx.clone(),
                        degraded_status: plan.degraded_status,
                        detail,
                        queries: query_tx.clone(),
                    };
                    exec::spawn(
                        "http",
                        &ctx,
                        http::serve(Arc::clone(&ctx), listener, endpoint),
                    );
                }
                Err(e) => {
                    return fatal(
                        &format!("cannot listen on {address}:{}", plan.health_port),
                        &e,
                    );
                }
            }
        }
    }
    drop((state_rx, query_tx));
    exec::spawn(
        "sampler",
        &ctx,
        metrics::sampler(Arc::clone(&ctx), plan.sample_interval),
    );

    let (timer_tx, timer_rx) = mpsc::unbounded_channel();
    exec::spawn("timers", &ctx, exec::timer::run(Arc::clone(&ctx), timer_rx));
    exec::spawn(
        "manifest writer",
        &ctx,
        objects::manifest_writer(Arc::clone(&ctx)),
    );

    logger.info(&format!(
        "pinout {} starting application {} (pid {})",
        env!("CARGO_PKG_VERSION"),
        ctx.app_id,
        std::process::id()
    ));
    let executor = Executor::new(
        Arc::clone(&ctx),
        host,
        timer_tx,
        replies,
        state_tx,
        secrets,
        source,
    )
    .with_systemd(Systemd::from_env());
    let code = supervisor::run(core, executor, events_rx, query_rx).await;
    let c = Arc::clone(&ctx);
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || c.notifier.finish()),
    )
    .await;

    // The executor is gone, and with it the last sender of replies: the
    // writer finishes what it has and ends.
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || reply_thread.join()),
    )
    .await;
    drain_output(&ctx, Duration::from_millis(500)).await;
    logger.info(&format!("exit {code}"));
    code
}
