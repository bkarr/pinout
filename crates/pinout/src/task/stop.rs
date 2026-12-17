//! The stop sequence (spec §7.5, P-8 to P-10).
//!
//! ```text
//! for step in steps:
//!     if exited: done
//!     wait up to step.wait for the exit; if it comes: done        (P-8a)
//!     run the step; a failure is logged and the next step runs   (P-8c)
//! wait a grace period: max(2 × longest wait, grace_min)          (P-10)
//! still alive: SIGKILL, wait `kill_wait`
//! still alive: critical "unkillable"; report it as detached      (P-10b)
//! ```

use std::io;
use std::time::Duration;

use pinout_core::plan::{StepPlan, StepPlanAction};

use super::action;
use super::shell;
use super::start::ShellContext;
use crate::observe::log::InstanceLogger;
use crate::os::pidfd::{Delivery, ExitStatus, Process, SIGKILL, SIGTERM};

/// How long a process gets to die after the final SIGKILL before it is
/// declared unkillable.
pub const KILL_WAIT: Duration = Duration::from_secs(5);

/// Sends `stop` on a managed instance's channel (MP-7).
pub type RequestStop<'a> = &'a (dyn Fn() -> Result<(), String> + Send + Sync);

/// What a stop sequence needs besides its steps.
#[derive(Clone, Copy)]
pub struct StopContext<'a> {
    /// For shell steps.
    pub shell: &'a ShellContext,
    /// Signal the instance's whole process group (the default, P-14), or
    /// only its main process.
    pub signal_group: bool,
    /// The least grace period before the final SIGKILL
    /// (`supervise.grace_min`).
    pub grace_min: Duration,
    /// Time allowed after the final SIGKILL; [`KILL_WAIT`] in production.
    pub kill_wait: Duration,
    /// For `request` steps; `None` if the instance is not managed.
    pub request: Option<RequestStop<'a>>,
}

impl std::fmt::Debug for StopContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StopContext")
            .field("shell", &self.shell)
            .field("signal_group", &self.signal_group)
            .field("grace_min", &self.grace_min)
            .field("kill_wait", &self.kill_wait)
            .field("request", &self.request.is_some())
            .finish()
    }
}

/// How a stop sequence ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// The process has exited and been reaped.
    Exited {
        /// Its status.
        status: ExitStatus,
        /// Steps that were run (not counting waits) before it exited.
        steps_run: usize,
        /// True if it took the final SIGKILL after the grace period.
        forced: bool,
    },
    /// The process survived SIGKILL (P-10b). It is still being watched:
    /// whoever holds the [`Process`] sees its exit when it comes.
    Detached,
}

/// The grace period after the last step: twice the longest `wait`, and at
/// least `grace_min` (P-10).
#[must_use]
pub fn grace(steps: &[StepPlan], grace_min: Duration) -> Duration {
    let longest = steps.iter().map(|s| s.wait).max().unwrap_or_default();
    longest.saturating_mul(2).max(grace_min)
}

/// A short name for a step, for log records.
fn step_name(action: &StepPlanAction) -> String {
    match action {
        StepPlanAction::Shell { command, .. } => format!("shell `{}`", command.display()),
        StepPlanAction::Queue { queue, .. } => format!("queue {}", queue.display()),
        StepPlanAction::Terminate => "terminate".to_owned(),
        StepPlanAction::Kill => "kill".to_owned(),
        StepPlanAction::Signal(s) => format!("signal {}", s.name),
        StepPlanAction::Request => "request".to_owned(),
    }
}

fn signal(process: &Process, sig: i32, group: bool) -> Result<(), String> {
    match process.send(sig, group) {
        // `Gone` is not a failure: the next thing the sequence does is
        // notice the exit.
        Ok(Delivery::Sent | Delivery::Gone) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

async fn run_step(
    action: &StepPlanAction,
    process: &Process,
    ctx: &StopContext<'_>,
) -> Result<(), String> {
    match action {
        StepPlanAction::Terminate => signal(process, SIGTERM, ctx.signal_group),
        StepPlanAction::Kill => signal(process, SIGKILL, ctx.signal_group),
        StepPlanAction::Signal(s) => signal(process, s.number, ctx.signal_group),
        StepPlanAction::Shell { command, timeout } => {
            match shell::run(&ctx.shell.spec(&command.text, *timeout)).await {
                Ok(r) if r.exited_with(0) => Ok(()),
                Ok(r) => Err(r.describe()),
                Err(e) => Err(e.to_string()),
            }
        }
        StepPlanAction::Queue { queue, command } => {
            action::queue_add(&queue.text, &command.text).map_err(|e| e.to_string())
        }
        StepPlanAction::Request => match ctx.request {
            Some(request) => request(),
            None => Err("the instance has no managed channel".to_owned()),
        },
    }
}

/// Runs a stop (or restart) sequence on a running instance and makes sure
/// the process is gone (P-10).
///
/// Group signals go through [`Process::signal_group`], which sends nothing
/// once the leader has been reaped (P-10a). The function may be cancelled
/// by dropping its future; a shell step that is running is then killed, and
/// the instance is left as it is.
///
/// # Errors
///
/// Waiting on the process failed.
pub async fn stop(
    process: &Process,
    steps: &[StepPlan],
    ctx: &StopContext<'_>,
    log: &InstanceLogger,
) -> io::Result<StopOutcome> {
    stop_with(process, steps, ctx, log, || {
        process.send(SIGKILL, ctx.signal_group)
    })
    .await
}

/// [`stop`], with the final kill as a parameter so a test can stand in a
/// process that SIGKILL does not end.
async fn stop_with(
    process: &Process,
    steps: &[StepPlan],
    ctx: &StopContext<'_>,
    log: &InstanceLogger,
    final_kill: impl FnOnce() -> io::Result<Delivery>,
) -> io::Result<StopOutcome> {
    let mut steps_run = 0usize;
    let exited = |status, steps_run| StopOutcome::Exited {
        status,
        steps_run,
        forced: false,
    };
    for step in steps {
        if let Some(status) = process.exit_status() {
            return Ok(exited(status, steps_run));
        }
        if !step.wait.is_zero() {
            if let Some(status) = process.wait_for(step.wait).await? {
                return Ok(exited(status, steps_run));
            }
        }
        let name = step_name(&step.action);
        log.debug(&format!("stop step: {name}"));
        if let Err(e) = run_step(&step.action, process, ctx).await {
            log.warning(&format!("stop step {name} failed: {e}"));
        }
        steps_run = steps_run.saturating_add(1);
    }
    if let Some(status) = process.wait_for(grace(steps, ctx.grace_min)).await? {
        return Ok(exited(status, steps_run));
    }
    log.warning("still running after the stop sequence and its grace period; sending SIGKILL");
    if let Err(e) = final_kill() {
        log.error(&format!("cannot send SIGKILL: {e}"));
    }
    match process.wait_for(ctx.kill_wait).await? {
        Some(status) => Ok(StopOutcome::Exited {
            status,
            steps_run,
            forced: true,
        }),
        None => {
            log.critical(
                "unkillable: the process survived SIGKILL; it is left running and watched",
            );
            Ok(StopOutcome::Detached)
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arithmetic_side_effects, reason = "test code")]
    use std::time::Instant;

    use pinout_core::model::{LogFormat, LogLevel, Signal};
    use pinout_core::vars::value::Rendered;
    use shr::testing::ShmGuard;
    use shr::{Mode, Queue, RecvBuf};

    use super::*;
    use crate::observe::log::{Labels, Logger, MemoryLog};
    use crate::os::spawn::{SpawnSpec, Stdio, spawn};
    use crate::testutil::{self, TIMEOUT};

    const MS: Duration = Duration::from_millis(1);

    fn logger() -> (InstanceLogger, MemoryLog) {
        let (log, mem) = Logger::memory(LogLevel::Debug, LogFormat::Text);
        (log.instance(Labels::new(Some("s"), "server", 0)), mem)
    }

    fn testproc(args: &[&str]) -> Process {
        let mut argv = vec![testutil::testproc().to_str().unwrap().to_owned()];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        let mut spec = SpawnSpec::command(argv);
        spec.stdin = Stdio::Null;
        spec.stdout = Stdio::Null;
        spec.stderr = Stdio::Null;
        Process::new(spawn(spec).unwrap().pidfd).unwrap()
    }

    fn step(action: StepPlanAction, wait: Duration) -> StepPlan {
        StepPlan { action, wait }
    }

    fn ctx(shell: &ShellContext) -> StopContext<'_> {
        StopContext {
            shell,
            signal_group: true,
            grace_min: TIMEOUT,
            kill_wait: TIMEOUT,
            request: None,
        }
    }

    /// The default sequence of P-8b, with a short wait.
    fn default_steps(kill_after: Duration) -> Vec<StepPlan> {
        vec![
            step(StepPlanAction::Terminate, Duration::ZERO),
            step(StepPlanAction::Kill, kill_after),
        ]
    }

    /// verifies: P-8, P-8a, P-8b; spec: §7.5
    #[tokio::test]
    async fn terminate_stops_a_cooperative_process_and_ends_the_sequence() {
        let p = testproc(&["--hang"]);
        let (log, mem) = logger();
        let sh = ShellContext::default();
        let started = Instant::now();
        let out = stop(&p, &default_steps(TIMEOUT), &ctx(&sh), &log)
            .await
            .unwrap();
        // The exit came during the wait before `kill`: that step never ran.
        assert_eq!(
            out,
            StopOutcome::Exited {
                status: ExitStatus::Signaled {
                    signal: SIGTERM,
                    core_dumped: false
                },
                steps_run: 1,
                forced: false,
            }
        );
        assert!(started.elapsed() < TIMEOUT);
        assert!(mem.contains("stop step: terminate"));
        assert!(!mem.contains("stop step: kill"));
    }

    /// verifies: P-8, P-8a, P-10; spec: §7.5
    #[tokio::test]
    async fn a_process_that_ignores_term_is_killed_by_the_next_step() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let p = testproc(&[
            "--write-pid",
            pidfile.to_str().unwrap(),
            "--ignore-term",
            "--hang",
        ]);
        // Wait until it really ignores the signal.
        testutil::wait_pid_file(&pidfile).await;
        let (log, mem) = logger();
        let sh = ShellContext::default();
        let started = Instant::now();
        let out = stop(&p, &default_steps(200 * MS), &ctx(&sh), &log)
            .await
            .unwrap();
        assert_eq!(
            out,
            StopOutcome::Exited {
                status: ExitStatus::Signaled {
                    signal: SIGKILL,
                    core_dumped: false
                },
                steps_run: 2,
                forced: false,
            }
        );
        // The whole wait before `kill` was used.
        assert!(started.elapsed() >= 200 * MS);
        assert!(mem.contains("stop step: kill"));
    }

    /// verifies: P-10, P-14; spec: §7.5
    #[tokio::test]
    async fn after_the_grace_period_the_group_gets_sigkill() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let p = testproc(&[
            "--write-pid",
            pidfile.to_str().unwrap(),
            "--ignore-term",
            "--fork-child",
            "--hang",
        ]);
        testutil::wait_pid_file(&pidfile).await;
        let child = testutil::wait_pid_file(&dir.path().join("pid.child")).await;
        let _guard = testutil::KillOnDrop(vec![child]);
        let (log, mem) = logger();
        let sh = ShellContext::default();
        // A sequence that never kills: terminate, wait, terminate again.
        let steps = vec![
            step(StepPlanAction::Terminate, Duration::ZERO),
            step(StepPlanAction::Terminate, 50 * MS),
        ];
        let c = StopContext {
            grace_min: 150 * MS,
            ..ctx(&sh)
        };
        assert_eq!(grace(&steps, c.grace_min), 150 * MS);
        let started = Instant::now();
        let out = stop(&p, &steps, &c, &log).await.unwrap();
        assert_eq!(
            out,
            StopOutcome::Exited {
                status: ExitStatus::Signaled {
                    signal: SIGKILL,
                    core_dumped: false
                },
                steps_run: 2,
                forced: true,
            }
        );
        assert!(started.elapsed() >= 200 * MS);
        assert!(mem.contains("WARN  s/server#0 still running after the stop sequence"));
        // The forked child, which also ignores SIGTERM, went with it.
        testutil::wait_gone(child).await;
    }

    /// verifies: P-10; spec: §7.5
    #[test]
    fn grace_is_twice_the_longest_wait_but_at_least_the_minimum() {
        let steps = |waits: &[u64]| -> Vec<StepPlan> {
            waits
                .iter()
                .map(|w| step(StepPlanAction::Terminate, Duration::from_secs(*w)))
                .collect()
        };
        let min = Duration::from_secs(5);
        assert_eq!(grace(&steps(&[]), min), min);
        assert_eq!(grace(&steps(&[0, 1]), min), min);
        assert_eq!(grace(&steps(&[0, 10, 3]), min), Duration::from_secs(20));
        assert_eq!(grace(&steps(&[u64::MAX]), min), Duration::MAX);
    }

    /// verifies: P-14; spec: §7.5
    #[tokio::test]
    async fn signal_group_false_signals_only_the_main_process() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let p = testproc(&[
            "--write-pid",
            pidfile.to_str().unwrap(),
            "--fork-child",
            "--hang",
        ]);
        let child = testutil::wait_pid_file(&dir.path().join("pid.child")).await;
        let _guard = testutil::KillOnDrop(vec![child]);
        let (log, _) = logger();
        let sh = ShellContext::default();
        let c = StopContext {
            signal_group: false,
            ..ctx(&sh)
        };
        let out = stop(&p, &default_steps(TIMEOUT), &c, &log).await.unwrap();
        assert!(matches!(out, StopOutcome::Exited { forced: false, .. }));
        assert!(
            testutil::alive(child),
            "only the main process was signalled"
        );
        testutil::kill_stray(child);
        testutil::wait_gone(child).await;
    }

    /// verifies: P-8, P-8c, P-8d; spec: §7.5
    #[tokio::test]
    async fn failed_steps_are_logged_and_the_sequence_continues() {
        let dir = tempfile::tempdir().unwrap();
        let p = testproc(&["--hang"]);
        let (log, mem) = logger();
        let sh = ShellContext {
            cwd: Some(dir.path().to_owned()),
            ..ShellContext::default()
        };
        let steps = vec![
            // Errors.
            step(
                StepPlanAction::Shell {
                    command: Rendered::plain("echo one >> ran; exit 9"),
                    timeout: TIMEOUT,
                },
                Duration::ZERO,
            ),
            // Times out (P-8d).
            step(
                StepPlanAction::Shell {
                    command: Rendered::plain("echo two >> ran; exec sleep 600"),
                    timeout: 100 * MS,
                },
                Duration::ZERO,
            ),
            // The queue does not exist.
            step(
                StepPlanAction::Queue {
                    queue: Rendered::plain("pinout_test_no_such_queue"),
                    command: Rendered::plain("quit"),
                },
                Duration::ZERO,
            ),
            // Not a managed instance.
            step(StepPlanAction::Request, Duration::ZERO),
            // Works.
            step(
                StepPlanAction::Shell {
                    command: Rendered::plain("echo three >> ran"),
                    timeout: TIMEOUT,
                },
                Duration::ZERO,
            ),
            step(
                StepPlanAction::Signal(Signal::by_name("SIGINT").unwrap()),
                Duration::ZERO,
            ),
        ];
        let out = stop(&p, &steps, &ctx(&sh), &log).await.unwrap();
        assert_eq!(
            out,
            StopOutcome::Exited {
                status: ExitStatus::Signaled {
                    signal: libc::SIGINT,
                    core_dumped: false
                },
                steps_run: 6,
                forced: false,
            }
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("ran")).unwrap(),
            "one\ntwo\nthree\n"
        );
        let failures: Vec<String> = mem
            .lines()
            .into_iter()
            .filter(|l| l.contains("WARN "))
            .collect();
        assert_eq!(failures.len(), 4, "{failures:#?}");
        assert!(
            failures[0].contains("stop step shell `echo one >> ran; exit 9` failed: exit status 9")
        );
        assert!(failures[1].contains("failed: timed out"));
        assert!(failures[2].contains("stop step queue pinout_test_no_such_queue failed"));
        assert!(
            failures[3].contains("stop step request failed: the instance has no managed channel")
        );
    }

    /// verifies: P-8; spec: §7.5
    #[tokio::test]
    async fn queue_and_request_steps_deliver_their_message() {
        let g = ShmGuard::new();
        let q = Queue::create(g.name(), 4, Mode::ReadWrite).unwrap();
        let p = testproc(&["--hang"]);
        let (log, mem) = logger();
        let sh = ShellContext::default();
        let requested = std::sync::atomic::AtomicU32::new(0);
        let request = || {
            requested.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        };
        let c = StopContext {
            request: Some(&request),
            ..ctx(&sh)
        };
        let steps = vec![
            step(
                StepPlanAction::Queue {
                    queue: Rendered::plain(g.name()),
                    command: Rendered::plain("quit."),
                },
                Duration::ZERO,
            ),
            step(StepPlanAction::Request, Duration::ZERO),
            step(StepPlanAction::Terminate, 20 * MS),
        ];
        let out = stop(&p, &steps, &c, &log).await.unwrap();
        assert!(matches!(
            out,
            StopOutcome::Exited {
                steps_run: 3,
                forced: false,
                ..
            }
        ));
        let mut buf = RecvBuf::new();
        assert_eq!(q.remove(&mut buf).unwrap().unwrap().bytes(), b"quit.");
        assert_eq!(requested.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(!mem.contains("failed"));
    }

    /// verifies: P-8a; spec: §7.5
    #[tokio::test]
    async fn nothing_runs_for_a_process_that_has_already_exited() {
        let dir = tempfile::tempdir().unwrap();
        let p = testproc(&["--exit-code", "3"]);
        p.wait().await.unwrap();
        let (log, mem) = logger();
        let sh = ShellContext {
            cwd: Some(dir.path().to_owned()),
            ..ShellContext::default()
        };
        let steps = vec![step(
            StepPlanAction::Shell {
                command: Rendered::plain("touch ran"),
                timeout: TIMEOUT,
            },
            Duration::ZERO,
        )];
        let out = stop(&p, &steps, &ctx(&sh), &log).await.unwrap();
        assert_eq!(
            out,
            StopOutcome::Exited {
                status: ExitStatus::Exited(3),
                steps_run: 0,
                forced: false
            }
        );
        assert!(!dir.path().join("ran").exists());
        assert!(mem.lines().is_empty());
    }

    /// verifies: P-10b; spec: §7.5
    ///
    /// No ordinary process survives SIGKILL, so the final kill is replaced
    /// by one that does nothing: what the sequence then sees is exactly
    /// what a process stuck in uninterruptible I/O looks like.
    #[tokio::test]
    async fn a_survivor_of_sigkill_is_reported_and_stays_watched() {
        let p = testproc(&["--hang"]);
        let (log, mem) = logger();
        let sh = ShellContext::default();
        let c = StopContext {
            grace_min: 10 * MS,
            kill_wait: 50 * MS,
            ..ctx(&sh)
        };
        // The only step sends a signal the process survives.
        let steps = vec![step(
            StepPlanAction::Signal(Signal::by_name("SIGWINCH").unwrap()),
            Duration::ZERO,
        )];
        let started = Instant::now();
        let out = stop_with(&p, &steps, &c, &log, || Ok(Delivery::Sent))
            .await
            .unwrap();
        assert_eq!(out, StopOutcome::Detached);
        // It did not block for ever: grace, then the bounded wait.
        assert!(started.elapsed() >= 60 * MS && started.elapsed() < TIMEOUT);
        assert!(mem.contains("WARN  s/server#0 still running after the stop sequence"));
        assert!(mem.contains("CRIT  s/server#0 unkillable"));
        // The watch goes on: the exit is still seen when it comes.
        assert_eq!(p.exit_status(), None);
        p.signal(SIGKILL).unwrap();
        let st = tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st.signal(), Some(SIGKILL));
    }
}
