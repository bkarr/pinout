//! On-ready and on-stop actions (spec §7.4, P-7).
//!
//! | Kind | Effect |
//! |---|---|
//! | queue message | `addv` of the rendered fields, each UTF-8 |
//! | map put | `put` |
//! | map remove | `remove` |
//!
//! Every write is non-blocking: a full queue is a failure, not a wait.
//! Opening the object and writing are quick, memory-only operations, so
//! these functions may be called from an async task.

use pinout_core::plan::{ActionPlan, ActionPlanKind};
use shr::{Map, MapError, Mode, Queue, ShrError, Type};

use crate::observe::log::InstanceLogger;

/// Why an action failed.
#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    /// A queue operation failed (missing queue, full queue, empty field).
    #[error(transparent)]
    Queue(#[from] ShrError),
    /// A map operation failed.
    #[error("map {map}: {source}")]
    Map {
        /// Physical map name.
        map: String,
        /// The error.
        source: MapError,
    },
    /// A queue message with no fields.
    #[error("queue {0}: a message needs at least one field")]
    NoFields(String),
}

/// Adds one message of UTF-8 fields to a queue, without waiting.
///
/// # Errors
///
/// The queue does not exist, is full, or a field is empty.
pub fn queue_put(queue: &str, fields: &[&str]) -> Result<(), ActionError> {
    if fields.is_empty() {
        return Err(ActionError::NoFields(queue.to_owned()));
    }
    let q = Queue::open(queue, Mode::Write)?;
    let vector: Vec<(Type, &[u8])> = fields.iter().map(|f| (Type::Utf8, f.as_bytes())).collect();
    q.addv(&vector, Type::Tuple)?;
    Ok(())
}

/// Adds one plain item to a queue, without waiting (the `queue` stop step).
///
/// # Errors
///
/// The queue does not exist, is full, or the item is empty.
pub fn queue_add(queue: &str, item: &str) -> Result<(), ActionError> {
    Queue::open(queue, Mode::Write)?.add(item.as_bytes())?;
    Ok(())
}

/// Performs one action.
///
/// # Errors
///
/// See [`ActionError`]. Removing a key that is not in the map is not an
/// error: the action wants it gone, and it is.
pub fn perform(action: &ActionPlanKind) -> Result<(), ActionError> {
    let map_err = |map: &str| {
        let map = map.to_owned();
        move |source| ActionError::Map { map, source }
    };
    match action {
        ActionPlanKind::QueuePut { queue, fields } => {
            let fields: Vec<&str> = fields.iter().map(|f| f.text.as_str()).collect();
            queue_put(&queue.text, &fields)
        }
        ActionPlanKind::MapPut { map, key, value } => {
            let m = Map::open(&map.text).map_err(|e| map_err(&map.text)(e.into()))?;
            m.put(key.text.as_bytes(), value.text.as_bytes())
                .map(drop)
                .map_err(map_err(&map.text))
        }
        ActionPlanKind::MapRemove { map, key } => {
            let m = Map::open(&map.text).map_err(|e| map_err(&map.text)(e.into()))?;
            match m.remove(key.text.as_bytes()) {
                Ok(()) | Err(MapError::NotFound) => Ok(()),
                Err(e) => Err(map_err(&map.text)(e)),
            }
        }
    }
}

/// A short description for log records, with secrets hidden.
#[must_use]
pub fn describe(action: &ActionPlanKind) -> String {
    match action {
        ActionPlanKind::QueuePut { queue, fields } => {
            format!("queue {} ({} fields)", queue.display(), fields.len())
        }
        ActionPlanKind::MapPut { map, key, .. } => {
            format!("map {} put {}", map.display(), key.display())
        }
        ActionPlanKind::MapRemove { map, key } => {
            format!("map {} remove {}", map.display(), key.display())
        }
    }
}

/// How a list of on-ready actions went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionsOutcome {
    /// Every action ran; `failed` of them failed and were not required
    /// (P-7c).
    Done {
        /// Failures logged and passed over.
        failed: usize,
    },
    /// A required action failed, which fails the start (P-7d). The actions
    /// after it were not run.
    RequiredFailed {
        /// Its position in the list.
        index: usize,
        /// Why.
        error: String,
    },
}

/// Runs the on-ready actions in order (P-7). A failure is logged; a
/// required one stops the list.
pub fn on_ready(actions: &[ActionPlan], log: &InstanceLogger) -> ActionsOutcome {
    let mut failed = 0usize;
    for (index, action) in actions.iter().enumerate() {
        let Err(e) = perform(&action.kind) else {
            continue;
        };
        let what = describe(&action.kind);
        if action.required {
            log.error(&format!("required on-ready action failed: {what}: {e}"));
            return ActionsOutcome::RequiredFailed {
                index,
                error: e.to_string(),
            };
        }
        log.warning(&format!("on-ready action failed: {what}: {e}"));
        failed = failed.saturating_add(1);
    }
    ActionsOutcome::Done { failed }
}

/// Runs the on-stop actions, all of them, once the process has exited
/// (P-7b). Failures are logged. Returns how many failed.
pub fn on_stop(actions: &[ActionPlan], log: &InstanceLogger) -> usize {
    let mut failed = 0usize;
    for action in actions {
        if let Err(e) = perform(&action.kind) {
            log.warning(&format!(
                "on-stop action failed: {}: {e}",
                describe(&action.kind)
            ));
            failed = failed.saturating_add(1);
        }
    }
    failed
}

#[cfg(test)]
mod tests {
    use pinout_core::model::{LogFormat, LogLevel};
    use pinout_core::vars::value::Rendered;
    use shr::testing::ShmGuard;
    use shr::{RecvBuf, WhenFull};

    use super::*;
    use crate::observe::log::{Labels, Logger};

    fn r(s: &str) -> Rendered {
        Rendered::plain(s)
    }

    fn put(queue: &str, fields: &[&str], required: bool) -> ActionPlan {
        ActionPlan {
            kind: ActionPlanKind::QueuePut {
                queue: r(queue),
                fields: fields.iter().map(|f| r(f)).collect(),
            },
            required,
        }
    }

    fn logger() -> (InstanceLogger, crate::observe::log::MemoryLog) {
        let (log, mem) = Logger::memory(LogLevel::Debug, LogFormat::Text);
        (log.instance(Labels::new(Some("s"), "server", 1)), mem)
    }

    /// verifies: P-7, P-7a; spec: §7.4
    #[test]
    fn queue_action_adds_one_vector_of_utf8_fields() {
        let g = ShmGuard::new();
        let q = Queue::create(g.name(), 4, Mode::ReadWrite).unwrap();
        let (log, mem) = logger();
        let out = on_ready(
            &[put(
                g.name(),
                &["register", "server1", "127.0.0.1:29001"],
                true,
            )],
            &log,
        );
        assert_eq!(out, ActionsOutcome::Done { failed: 0 });
        assert!(mem.lines().is_empty());
        assert_eq!(q.count(), 1);
        let mut buf = RecvBuf::new();
        let item = q.remove(&mut buf).unwrap().unwrap().to_owned();
        let fields = item.field_refs();
        assert_eq!(
            fields,
            [
                (Type::Utf8, &b"register"[..]),
                (Type::Utf8, &b"server1"[..]),
                (Type::Utf8, &b"127.0.0.1:29001"[..]),
            ]
        );
    }

    /// verifies: P-7, P-7c, P-7d; spec: §7.3
    #[test]
    fn a_full_queue_is_a_failure_not_a_wait() {
        let g = ShmGuard::new();
        let q = Queue::create(g.name(), 1, Mode::ReadWrite).unwrap();
        let (log, mem) = logger();
        let actions = [
            put(g.name(), &["one"], true),
            // Full now. Not required: logged, and the list goes on.
            put(g.name(), &["two"], false),
            // Required: the start fails here and the last one never runs.
            put(g.name(), &["three"], true),
            put(g.name(), &["four"], false),
        ];
        let out = on_ready(&actions, &log);
        let ActionsOutcome::RequiredFailed { index, error } = out else {
            panic!("{out:?}");
        };
        assert_eq!(index, 2);
        assert!(!error.is_empty());
        assert_eq!(q.count(), 1);
        let lines = mem.lines();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("WARN  s/server#1 on-ready action failed: queue"));
        assert!(lines[1].contains("ERROR s/server#1 required on-ready action failed: queue"));
    }

    /// verifies: P-7c, P-7d; spec: §7.3
    #[test]
    fn a_missing_queue_and_an_empty_message_fail() {
        let g = ShmGuard::new();
        let (log, _) = logger();
        assert_eq!(
            on_ready(&[put(g.name(), &["x"], false)], &log),
            ActionsOutcome::Done { failed: 1 }
        );
        assert!(matches!(
            on_ready(&[put(g.name(), &["x"], true)], &log),
            ActionsOutcome::RequiredFailed { index: 0, .. }
        ));
        let _q = Queue::create(g.name(), 1, Mode::ReadWrite).unwrap();
        assert!(matches!(
            perform(&put(g.name(), &[], true).kind),
            Err(ActionError::NoFields(_))
        ));
        assert!(perform(&put(g.name(), &[""], true).kind).is_err());
    }

    /// verifies: P-7a, P-7b; spec: §7.4
    #[test]
    fn map_put_and_remove() {
        let g = ShmGuard::new();
        let m = Map::create_with(g.name(), 0, WhenFull::Evict).unwrap();
        let (log, mem) = logger();
        let put = ActionPlan {
            kind: ActionPlanKind::MapPut {
                map: r(g.name()),
                key: r("server1"),
                value: r("host:29001"),
            },
            required: true,
        };
        assert_eq!(on_ready(&[put], &log), ActionsOutcome::Done { failed: 0 });
        let mut buf = RecvBuf::new();
        assert!(m.get(b"server1", &mut buf).unwrap().is_some());
        drop(buf);

        let remove = ActionPlan {
            kind: ActionPlanKind::MapRemove {
                map: r(g.name()),
                key: r("server1"),
            },
            required: false,
        };
        // All on-stop actions run; removing twice is not a failure.
        assert_eq!(on_stop(&[remove.clone(), remove], &log), 0);
        assert_eq!(m.count(), 0);
        assert!(mem.lines().is_empty());

        let gone = ActionPlan {
            kind: ActionPlanKind::MapRemove {
                map: r("pinout_test_no_such_map"),
                key: r("k"),
            },
            required: false,
        };
        assert_eq!(on_stop(&[gone.clone(), gone], &log), 2);
        assert_eq!(mem.lines().len(), 2);
    }

    /// verifies: P-11e; spec: §4.9
    #[test]
    fn descriptions_hide_secrets() {
        let action = ActionPlanKind::MapPut {
            map: r("registry"),
            key: Rendered {
                text: "token-abc".into(),
                secret: true,
                unknown: false,
            },
            value: r("v"),
        };
        assert_eq!(describe(&action), "map registry put ***");
    }
}
