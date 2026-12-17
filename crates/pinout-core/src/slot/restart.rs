//! Restart decisions (spec §7.6): what an exit leads to, the restart
//! history, backoff and give-up. Everything here is a pure function of a
//! few finite inputs, so the exit decision is tested over every
//! combination (TESTING §4.2).

use std::collections::VecDeque;
use std::time::Duration;

use super::{After, Intent};
use crate::event::Time;
use crate::model::RestartPolicy;
use crate::plan::SupervisePlan;

/// The application state, as far as an exit cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppPhase {
    /// Stages are still being started.
    Starting,
    /// Running or degraded.
    Running,
    /// Shutdown has begun.
    Stopping,
}

/// The state the slot was in when its process exited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitFrom {
    /// On the start path: launching, waiting for readiness, or running
    /// on-ready actions (P-6a).
    Start,
    /// Ready.
    Ready,
    /// Being stopped by pinout, with what the stop is followed by.
    Stopping(After),
}

/// The inputs of the exit decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitInput {
    /// Application state.
    pub app: AppPhase,
    /// Slot state.
    pub from: ExitFrom,
    /// What the operator last asked of the slot.
    pub intent: Intent,
    /// The group's restart policy.
    pub policy: RestartPolicy,
    /// True unless the process exited with status 0.
    pub failure: bool,
}

/// What an exit leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitDecision {
    /// Launch the next generation at once (a restart's second half, P-9c).
    Relaunch,
    /// Record a failure: backoff, or give up (S-4, S-4a, S-4c).
    CountFailure,
    /// The slot is `stopped`.
    Stopped,
    /// The slot is `exited` (S-2b).
    Exited,
    /// The slot is `failed` without a retry (`restart = "never"`, S-5).
    Failed,
    /// The slot is `exited` and startup is aborted (S-6).
    AbortStartup,
    /// The slot is deleted (scale-down, S-9).
    Delete,
}

const fn by_policy(policy: RestartPolicy, failure: bool) -> ExitDecision {
    match (policy, failure) {
        (RestartPolicy::Never, true) => ExitDecision::Failed,
        (RestartPolicy::Never | RestartPolicy::OnFailure, false) => ExitDecision::Exited,
        (RestartPolicy::Always, _) | (RestartPolicy::OnFailure, true) => ExitDecision::CountFailure,
    }
}

/// The exit decision of spec §7.6, as checked by `spec/lifecycle.qnt`
/// (`exitCurrent`).
#[must_use]
pub fn decide_exit(i: ExitInput) -> ExitDecision {
    let running = i.app == AppPhase::Running;
    match i.from {
        ExitFrom::Stopping(after) => match after {
            After::Launch => {
                // Shutdown rewrites `Launch` to `Shutdown`, so this guard
                // is a second line of defence (§6.3).
                if running || cfg!(mutant = "shutdown_relaunch") {
                    ExitDecision::Relaunch
                } else {
                    ExitDecision::Stopped
                }
            }
            After::Backoff if running => ExitDecision::CountFailure,
            After::Expired if running => by_policy(i.policy, true),
            // BB-4 counts it as a failed exit; during startup that is a
            // failed start (S-6). The model has no `max_runtime`.
            After::Expired if i.app == AppPhase::Starting => ExitDecision::AbortStartup,
            After::Delete => ExitDecision::Delete,
            After::Backoff | After::Expired | After::Stopped | After::Shutdown => {
                ExitDecision::Stopped
            }
        },
        ExitFrom::Start | ExitFrom::Ready => match i.app {
            AppPhase::Starting => ExitDecision::AbortStartup,
            AppPhase::Stopping if !cfg!(mutant = "exit_in_shutdown_follows_policy") => {
                ExitDecision::Stopped
            }
            AppPhase::Running | AppPhase::Stopping => match i.intent {
                Intent::Run => by_policy(i.policy, i.failure),
                // A slot stopped on purpose is never relaunched by policy
                // (C-2b).
                Intent::StoppedByCommand => ExitDecision::Stopped,
                Intent::Removing => ExitDecision::Delete,
            },
        },
    }
}

/// The backoff before restart number `k` (the number of failures in the
/// window, counted from 1): `min(backoff_max, backoff_initial × 2^(k-1))`.
#[must_use]
pub fn backoff_delay(k: u32, initial: Duration, max: Duration) -> Duration {
    let shift = k.saturating_sub(1);
    let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    initial.checked_mul(factor).map_or(max, |d| d.min(max))
}

/// What a counted failure leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureDecision {
    /// Wait this long, then launch again.
    Backoff(Duration),
    /// `give_up_after` failures fell within `give_up_window` (S-4a).
    GiveUp,
}

/// Drops the failures that have left the give-up window.
pub fn prune(history: &mut VecDeque<Time>, now: Time, window: Duration) {
    while history.front().is_some_and(|t| now.since(*t) > window) {
        history.pop_front();
    }
}

/// Records a failure at `now` and decides between backoff and give-up.
pub fn count_failure(
    history: &mut VecDeque<Time>,
    now: Time,
    sup: &SupervisePlan,
) -> FailureDecision {
    prune(history, now, sup.give_up_window);
    history.push_back(now);
    let k = u32::try_from(history.len()).unwrap_or(u32::MAX);
    if sup.give_up_after > 0 && k >= sup.give_up_after {
        FailureDecision::GiveUp
    } else {
        FailureDecision::Backoff(backoff_delay(k, sup.backoff_initial, sup.backoff_max))
    }
}
