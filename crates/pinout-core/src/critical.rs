//! Criticality, degradation and the finish condition (spec §7.6, §11.4;
//! DESIGN §7.8). `critical = true` is decided where a slot fails
//! (`Core::mark_failed`, as in the model); what is decided here depends on
//! counts, and is re-evaluated after any slot changes state.

use crate::app::{AppState, Core, Cx};
use crate::board::finish::{SlotEnd, finished};
use crate::event::{AppDisplay, Effect, Notification};
use crate::model::LogLevel;
use crate::plan::CriticalPlan;
use crate::slot::{Intent, SlotState};

/// The `min_ready` rule (S-5a): shut down if a slot has failed and the
/// ready slots, plus those that are down on purpose (stopped by command,
/// or in a rolling restart), are fewer than the threshold.
#[must_use]
pub const fn below_min_ready(ready: u32, on_purpose: u32, failed: u32, min_ready: u32) -> bool {
    failed > 0 && ready.saturating_add(on_purpose) < min_ready
}

impl Core {
    pub(crate) fn review(&mut self, cx: &mut Cx<'_>) {
        if self.state != AppState::Running {
            return;
        }
        // S-5a.
        let mut tripped = None;
        for g in &self.groups {
            let CriticalPlan::MinReady(n) = g.plan.critical else {
                continue;
            };
            if g.failed == 0 {
                continue;
            }
            let on_purpose = g
                .slots
                .iter()
                .filter_map(|id| self.slots.get(id))
                .filter(|s| {
                    s.state != SlotState::Ready
                        && (s.intent != Intent::Run || s.rolling || s.reload_roll)
                })
                .count();
            let on_purpose = u32::try_from(on_purpose).unwrap_or(u32::MAX);
            if below_min_ready(g.ready, on_purpose, g.failed, n) {
                tripped = Some(format!(
                    "group `{}` has {} ready instance(s), below min_ready = {n}",
                    g.name, g.ready
                ));
                break;
            }
        }
        if let Some(reason) = tripped {
            self.begin_shutdown(2, reason, cx);
            return;
        }
        // BB-5.
        if let Some(code) = self.finished() {
            self.begin_shutdown(
                code,
                "finish condition met: every instance of the listed groups has exited".to_owned(),
                cx,
            );
            return;
        }
        // S-5b.
        // A tool group is never counted (I-5).
        let degraded = self.groups.iter().any(|g| !g.tool && g.failed > 0);
        if degraded != self.degraded {
            self.degraded = degraded;
            let (name, level, d) = if degraded {
                ("degraded", LogLevel::Critical, AppDisplay::Degraded)
            } else {
                ("recovered", LogLevel::Info, AppDisplay::Running)
            };
            cx.log(level, format!("application is {}", d.as_str()), None);
            cx.fx.push(Effect::AppState(d));
            self.publish(
                Notification {
                    name,
                    slot: None,
                    stage: None,
                    detail: String::new(),
                },
                cx,
            );
        }
    }

    /// The exit code if the finish condition holds: 0 if every slot of
    /// the listed groups ended `exited`, 2 if any ended `failed`.
    fn finished(&self) -> Option<u8> {
        let finish = self.app.finish.as_ref()?;
        let mut ends = Vec::new();
        for gid in &finish.groups {
            // The listed groups are those of the current configuration;
            // the core's group table is found by name.
            let name = &self.app.group(*gid)?.name;
            let g = self.group_rt(self.group_by_name(name)?)?;
            for s in g.slots.iter().filter_map(|id| self.slots.get(id)) {
                let end = match s.state {
                    SlotState::Exited => SlotEnd::Exited,
                    SlotState::Failed => SlotEnd::Failed,
                    SlotState::Stopped if s.intent == Intent::StoppedByCommand => {
                        SlotEnd::StoppedByCommand
                    }
                    _ => SlotEnd::Active,
                };
                ends.push((end, s.ever_launched));
            }
        }
        finished(ends)
    }
}
