//! Hooks and scheduled jobs (spec §13.2, §13.3): shell commands pinout
//! runs for the application, with their output in the log.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pinout_core::event::{Event, HookPoint, JobOutcome};
use pinout_core::plan::{HookPlan, JobPlan};
use pinout_core::vars::value::Rendered;

use super::instance::{exit_status, start_output};
use super::{Ctx, lock, spawn};
use crate::observe::log::Labels;
use crate::observe::output::Source;
use crate::os::pidfd::{ExitStatus, Process, SIGKILL, SIGTERM};
use crate::os::spawn::{SpawnSpec, Spawned, Stdio, spawn as spawn_process};

/// How long a job gets between SIGTERM and SIGKILL when shutdown begins
/// (H-5).
pub const JOB_TERM_WAIT: Duration = Duration::from_secs(5);

/// The jobs that are running now, by index in the job list.
pub type RunningJobs = Arc<Mutex<HashMap<u32, Arc<Process>>>>;

/// How a logged shell command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    Exited(ExitStatus),
    TimedOut,
    Failed(String),
}

/// Starts `shell -c command` in its own process group, with its output
/// going to the log under `group`.
fn start(
    ctx: &Arc<Ctx>,
    command: &str,
    cwd: Option<PathBuf>,
    group: &str,
) -> Result<Arc<Process>, String> {
    let mut spec = SpawnSpec::shell(&ctx.shell, command);
    spec.cwd = cwd;
    spec.stdout = Stdio::Pipe;
    spec.stderr = Stdio::Pipe;
    let Spawned {
        pid,
        pidfd,
        stdout,
        stderr,
        ..
    } = spawn_process(spec).map_err(|e| e.to_string())?;
    let process = Process::new(pidfd).map_err(|e| e.to_string())?;
    let labels = Labels::new(None, group, 0).with_pid(pid);
    start_output(ctx, stdout, stderr, Source::new(labels), None);
    Ok(Arc::new(process))
}

/// Waits for the command, for at most `timeout`; then its whole process
/// group is killed.
async fn finish(process: &Process, timeout: Duration) -> End {
    match process.wait_for(timeout).await {
        Ok(Some(status)) => End::Exited(status),
        Ok(None) => {
            let _ = process.signal_group(SIGKILL);
            match process.wait().await {
                Ok(_) => End::TimedOut,
                Err(e) => End::Failed(e.to_string()),
            }
        }
        Err(e) => End::Failed(e.to_string()),
    }
}

const fn point_name(point: HookPoint) -> &'static str {
    match point {
        HookPoint::AtStart => "at_start",
        HookPoint::AtReady => "at_ready",
        HookPoint::AtExit => "at_exit",
    }
}

/// [`pinout_core::Effect::RunHooks`]: the hooks in order (H-4). A failure
/// is logged; a required one ends the list.
pub async fn run_hooks(ctx: Arc<Ctx>, point: HookPoint, hooks: Arc<[HookPlan]>) {
    let name = point_name(point);
    let group = format!("hook:{name}");
    let mut required_failed = false;
    for hook in hooks.iter() {
        let shown = hook.command.display();
        ctx.logger.debug(&format!("{name} hook: {shown}"));
        let end = match start(&ctx, &hook.command.text, Some(ctx.base_dir.clone()), &group) {
            Ok(process) => finish(&process, hook.timeout).await,
            Err(e) => End::Failed(e),
        };
        let problem = match end {
            End::Exited(st) if st.success() => continue,
            End::Exited(st) => st.to_string(),
            End::TimedOut => "timed out".to_owned(),
            End::Failed(e) => e,
        };
        if hook.required {
            ctx.logger
                .error(&format!("required {name} hook failed: {problem}: {shown}"));
            required_failed = true;
            break;
        }
        ctx.logger
            .warning(&format!("{name} hook failed: {problem}: {shown}"));
    }
    ctx.send(Event::HooksDone {
        point,
        required_failed,
    })
    .await;
}

/// [`pinout_core::Effect::RunEventHook`]: one run of an event hook
/// (O-7b). A failure or a timeout is logged; the answer is the same.
pub async fn run_event_hook(ctx: Arc<Ctx>, hook: u32, command: Rendered, timeout: Duration) {
    let shown = command.display();
    let group = format!("hook:on_event.{hook}");
    let end = match start(&ctx, &command.text, Some(ctx.base_dir.clone()), &group) {
        Ok(process) => finish(&process, timeout).await,
        Err(e) => End::Failed(e),
    };
    let problem = match end {
        End::Exited(st) if st.success() => None,
        End::Exited(st) => Some(st.to_string()),
        End::TimedOut => Some("timed out".to_owned()),
        End::Failed(e) => Some(e),
    };
    if let Some(problem) = problem {
        ctx.logger
            .warning(&format!("event hook failed: {problem}: {shown}"));
    }
    ctx.send(Event::EventHookDone { hook }).await;
}

/// [`pinout_core::Effect::RunJob`]: one run of a job, with its timeout
/// (H-5). Its output is handled like a process's, under `job:<name>`.
pub async fn run_job(ctx: Arc<Ctx>, job: u32, plan: Arc<JobPlan>, running: RunningJobs) {
    let cwd = Some(ctx.abs(&plan.working_dir.text));
    let group = format!("job:{}", plan.name);
    let outcome = match start(&ctx, &plan.command.text, cwd, &group) {
        Err(e) => JobOutcome::Failed(e),
        Ok(process) => {
            lock(&running).insert(job, Arc::clone(&process));
            let end = finish(&process, plan.timeout).await;
            lock(&running).remove(&job);
            match end {
                End::Exited(st) => JobOutcome::Exited(exit_status(st)),
                End::TimedOut => JobOutcome::TimedOut,
                End::Failed(e) => JobOutcome::Failed(e),
            }
        }
    };
    ctx.send(Event::JobFinished { job, outcome }).await;
}

/// [`pinout_core::Effect::StopJobs`]: SIGTERM to every running job, and
/// SIGKILL to those still running 5 s later (H-5). Each job's own task
/// reports how it ended.
pub fn stop_jobs(ctx: &Arc<Ctx>, running: &RunningJobs) {
    let jobs: Vec<Arc<Process>> = lock(running).values().cloned().collect();
    for process in jobs {
        let _ = process.signal_group(SIGTERM);
        spawn("job stop", ctx, async move {
            if matches!(process.wait_for(JOB_TERM_WAIT).await, Ok(None)) {
                let _ = process.signal_group(SIGKILL);
            }
        });
    }
}
