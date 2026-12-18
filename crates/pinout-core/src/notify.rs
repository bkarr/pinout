//! Notifications and event hooks (spec §12.7, O-7 to O-7b).
//!
//! Every lifecycle event leaves the core as [`Effect::Notify`]; the
//! runtime writes [`Notification::fields`] to the notification queue
//! without blocking, and counts what it has to drop (O-7a). Event hooks
//! are matched here: at most one run of a hook is in flight, and events
//! that arrive meanwhile are counted and handed to the next run as
//! `${event.coalesced}` (O-7b).

use indexmap::IndexMap;

use crate::app::{Core, Cx};
use crate::event::{Effect, Notification};
use crate::model::LogLevel;
use crate::vars::eval::{Evaluator, Mode};
use crate::vars::value::{Tagged, Value};

/// The `${event.*}` values of one event (O-7b).
#[must_use]
pub fn event_vars(n: &Notification, coalesced: u64) -> Value {
    let slot = n.slot.as_ref();
    let text = |s: &str| Value::Str(s.to_owned());
    let mut t = IndexMap::new();
    t.insert("name".to_owned(), text(n.name));
    t.insert("stage".to_owned(), text(n.stage_name()));
    t.insert(
        "group".to_owned(),
        text(slot.map_or("", |s| s.group.as_str())),
    );
    t.insert(
        "index".to_owned(),
        slot.map_or_else(|| text(""), |s| Value::Int(i64::from(s.index))),
    );
    t.insert(
        "pid".to_owned(),
        slot.and_then(|s| s.pid)
            .map_or_else(|| text(""), |p| Value::Int(i64::from(p))),
    );
    t.insert("detail".to_owned(), text(&n.detail));
    t.insert(
        "coalesced".to_owned(),
        Value::Int(i64::try_from(coalesced).unwrap_or(i64::MAX)),
    );
    Value::Table(t)
}

impl Core {
    /// Publishes a lifecycle event: to the notification queue, and to
    /// the event hooks that list it.
    pub(crate) fn publish(&mut self, n: Notification, cx: &mut Cx<'_>) {
        let app = std::sync::Arc::clone(&self.app);
        for (i, hook) in app.on_event.iter().enumerate() {
            if !hook.events.iter().any(|e| e == n.name) {
                continue;
            }
            let Some(rt) = self.hook_rt.get_mut(i) else {
                continue;
            };
            if rt.busy {
                rt.coalesced = rt.coalesced.saturating_add(1);
                continue;
            }
            let coalesced = std::mem::take(&mut rt.coalesced);
            // Global values are pinned already, so nothing runs here.
            let rendered = {
                let mut ev = Evaluator::new(&app, &mut self.base, &self.draws, cx.host, Mode::Real);
                ev.set_extra("event", Tagged::plain(event_vars(&n, coalesced)));
                let global = ev.scopes().global();
                ev.text(&hook.command, global)
            };
            match rendered {
                Ok(command) => {
                    if let Some(rt) = self.hook_rt.get_mut(i) {
                        rt.busy = true;
                    }
                    cx.fx.push(Effect::RunEventHook {
                        hook: u32::try_from(i).unwrap_or(u32::MAX),
                        command,
                        timeout: self
                            .app_plan
                            .on_event_timeouts
                            .get(i)
                            .copied()
                            .unwrap_or_default(),
                    });
                }
                Err(e) => cx.log(
                    LogLevel::Error,
                    format!("event hook {i} could not be rendered: {}", e.message),
                    None,
                ),
            }
        }
        cx.fx.push(Effect::Notify(n));
    }

    /// The hook's command has ended: the next matching event runs it again.
    pub(crate) fn on_hook_done(&mut self, hook: u32) {
        if let Some(rt) = usize::try_from(hook)
            .ok()
            .and_then(|i| self.hook_rt.get_mut(i))
        {
            rt.busy = false;
        }
    }
}
