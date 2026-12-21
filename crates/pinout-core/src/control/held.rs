//! Commands held for approval (spec §8.8, I-7).
//!
//! A command from the queue of a group with `control.approve = true` that
//! its `allow` admits is not run: it is held, under an id of pinout's,
//! until `approve <id>` runs it or `deny <id>` refuses it. `status` and
//! `describe` change nothing and are never held. The requester hears
//! nothing while its command is held; it gets the command's own replies
//! once approved, or `ok: false` when denied or when the application shuts
//! down first.

use serde::Serialize;

use super::sched::{done, send};
use super::{Command, Reply, ReplyTo, Source};
use crate::app::{Core, Cx, GroupRt};
use crate::event::Time;
use crate::model::LogLevel;

/// The most commands held at once; a group that sends more is refused
/// until some are approved or denied.
pub const MAX_HELD: usize = 64;

/// One held command.
#[derive(Debug, Clone)]
pub(crate) struct Held {
    id: u64,
    group: String,
    source: Source,
    command: Command,
    /// The command as received, without its envelope.
    text: String,
    reply: Option<ReplyTo>,
    at: Time,
}

/// The held commands, in the order they came.
#[derive(Debug, Clone, Default)]
pub(crate) struct HeldCommands {
    list: Vec<Held>,
    last_id: u64,
}

/// A held command in the status document (spec §12.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldDoc {
    /// The id to approve or deny it by.
    pub id: u64,
    /// The group whose queue it came from.
    pub group: String,
    /// The command, without its envelope.
    pub command: String,
    /// Seconds it has been held.
    pub age_s: u64,
}

impl HeldCommands {
    /// The held commands, for the status document.
    pub(crate) fn docs(&self, now: Time) -> Vec<HeldDoc> {
        self.list
            .iter()
            .map(|h| HeldDoc {
                id: h.id,
                group: h.group.clone(),
                command: h.text.clone(),
                age_s: now.since(h.at).as_secs(),
            })
            .collect()
    }
}

impl Core {
    /// True if a command from group `g`'s queue is to be held. What only
    /// looks is never held: `status`, `describe`, and an output tap and its
    /// end (spec §8.8).
    pub(crate) fn needs_approval(&self, g: &str, command: &Command) -> bool {
        if matches!(
            command,
            Command::Status
                | Command::Describe { .. }
                | Command::TapOutput(_)
                | Command::UntapOutput(_)
        ) {
            return false;
        }
        self.group_by_name(g)
            .and_then(|g| self.group_rt(g))
            .and_then(GroupRt::def)
            .and_then(|g| g.control.as_ref())
            .is_some_and(|c| c.approve)
    }

    /// Why `by` may not decide on held command `id`: it is the group that
    /// sent it. Checked before the decision could itself be held.
    pub(crate) fn own_decision(&self, by: &Source, id: u64) -> Option<String> {
        let Source::Group(g) = by else {
            return None;
        };
        self.held
            .list
            .iter()
            .any(|h| h.id == id && h.group == *g)
            .then(|| format!("group `{g}` may not decide on its own commands"))
    }

    /// Holds a command from group `group`'s queue.
    pub(crate) fn hold(
        &mut self,
        group: &str,
        source: Source,
        command: Command,
        line: &str,
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) {
        if self.held.list.len() >= MAX_HELD {
            let why = format!(
                "{MAX_HELD} commands are already held for approval; approve or deny some first"
            );
            cx.audit(LogLevel::Warning, format!("command rejected: {why}"));
            return done(to, false, why, cx);
        }
        self.held.last_id = self.held.last_id.saturating_add(1);
        let id = self.held.last_id;
        let target = self.app_plan.id.display().to_owned();
        let words: Vec<&str> = line
            .split(' ')
            .skip_while(|w| w.is_empty() || w.starts_with('@'))
            .collect();
        let text = words.join(" ");
        cx.audit(
            LogLevel::Warning,
            format!(
                "command {id} from {source} held for approval: {text} \
                 (`pinout ctl {target} approve {id}` or `deny {id}`)"
            ),
        );
        self.held.list.push(Held {
            id,
            group: group.to_owned(),
            source,
            command,
            text,
            reply: to.cloned(),
            at: cx.now,
        });
    }

    /// `approve <id>` or `deny <id>`, from `by`. Refused with the reason
    /// if there is no such command, or `by` is the group that sent it.
    pub(crate) fn decide(
        &mut self,
        id: u64,
        approve: bool,
        by: &Source,
        to: Option<&ReplyTo>,
        cx: &mut Cx<'_>,
    ) -> Result<(), String> {
        let i = self
            .held
            .list
            .iter()
            .position(|h| h.id == id)
            .ok_or_else(|| format!("no command {id} is held for approval"))?;
        if let Some(why) = self.own_decision(by, id) {
            return Err(why);
        }
        let h = self.held.list.remove(i);
        let text = h.text.clone();
        send(to, Reply::Accepted, cx);
        if !approve {
            cx.audit(
                LogLevel::Info,
                format!("command {id} from {} denied by {by}: {text}", h.source),
            );
            done(to, true, format!("denied {id}: {text}"), cx);
            done(h.reply.as_ref(), false, format!("denied by {by}"), cx);
            return Ok(());
        }
        // A reload may have changed what the group may send.
        let allowed = self
            .group_by_name(&h.group)
            .and_then(|g| self.group_rt(g))
            .and_then(GroupRt::def)
            .and_then(|g| g.control.as_ref())
            .is_some_and(|c| c.allow.iter().any(|a| a == h.command.verb()));
        if !allowed {
            let why = format!(
                "group `{}` may no longer send `{}`",
                h.group,
                h.command.verb()
            );
            cx.audit(
                LogLevel::Warning,
                format!("command {id} approved by {by} and not run: {why}"),
            );
            done(to, false, format!("{id} not run: {why}"), cx);
            done(h.reply.as_ref(), false, why, cx);
            return Ok(());
        }
        cx.audit(
            LogLevel::Info,
            format!("command {id} from {} approved by {by}: {text}", h.source),
        );
        done(to, true, format!("approved {id}: {text}"), cx);
        self.execute(h.command, &h.source, h.reply.as_ref(), cx);
        Ok(())
    }

    /// At shutdown: every held command is answered and dropped.
    pub(crate) fn drop_held(&mut self, cx: &mut Cx<'_>) {
        if self.held.list.is_empty() {
            return;
        }
        let held = std::mem::take(&mut self.held.list);
        cx.audit(
            LogLevel::Warning,
            format!(
                "{} command(s) held for approval dropped at shutdown",
                held.len()
            ),
        );
        for h in held {
            done(
                h.reply.as_ref(),
                false,
                "not approved before the application shut down",
                cx,
            );
        }
    }
}
