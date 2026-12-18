//! The application's shared objects (spec §5.3): creating them in order,
//! destroying them in reverse, and the manifest that records them.
//!
//! ```text
//! create order:   control queue → group control queues → objects in config order
//!                 (owned and exported; imported only checked)
//! destroy order:  exact reverse; control queue last
//! ```

pub mod manifest;

use std::path::Path;

use pinout_core::model::{Ownership, WhenFull};
use pinout_core::objects::{ObjectKind, ObjectOptions};
use pinout_core::plan::ObjectPlan;
use shr::{AnyOptions, DynKind, ShrError};

use self::manifest::{ObjectLine, Role};
use crate::exit::ExitCode;
use crate::observe::log::Logger;
use crate::os::sys;

/// A control queue to create: the main one first, then one per tool group
/// (I-6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlQueue {
    /// Physical name (`pinout_ctl_<app_id>_<pid>`, `pinout_gctl_...`).
    pub physical: String,
    /// What the manifest calls it: `control`, or the group's name.
    pub logical: String,
    /// Maximum depth (`[app.control].depth`).
    pub depth: u32,
}

/// One object pinout has created, or checked and left alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Kind.
    pub kind: ObjectKind,
    /// Physical name.
    pub physical: String,
    /// Logical name.
    pub logical: String,
    /// What cleanup does with it.
    pub role: Role,
}

impl Entry {
    /// The entry's manifest line.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn line(&self) -> ObjectLine {
        ObjectLine {
            kind: self.kind.as_str().to_owned(),
            physical: self.physical.clone(),
            role: self.role,
            logical: self.logical.clone(),
        }
    }
}

/// Why object creation failed. Everything created before the failure has
/// already been destroyed again (SO-4a).
#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    /// The name is already taken in `/dev/shm`: another instance holds it,
    /// or a crashed one left it behind (SO-2b).
    #[error("{kind} `{logical}`: the name `{physical}` already exists in /dev/shm")]
    Exists {
        /// Kind name.
        kind: &'static str,
        /// Logical name.
        logical: String,
        /// Physical name.
        physical: String,
    },
    /// A `persist` export exists but is not an object of the declared kind.
    #[error("{kind} `{logical}`: `{physical}` exists but is not a {kind}")]
    WrongKind {
        /// Kind name.
        kind: &'static str,
        /// Logical name.
        logical: String,
        /// Physical name.
        physical: String,
    },
    /// An imported object does not exist (any more), or is of another kind.
    #[error("imported {kind} `{logical}`: `{physical}` does not exist or is not a {kind}")]
    ImportMissing {
        /// Kind name.
        kind: &'static str,
        /// Logical name.
        logical: String,
        /// Physical name.
        physical: String,
    },
    /// libshr refused.
    #[error("{kind} `{logical}`: {source}")]
    Shr {
        /// Kind name.
        kind: &'static str,
        /// Logical name.
        logical: String,
        /// libshr's error.
        source: ShrError,
    },
    /// This build cannot create the kind.
    #[error("{kind} `{logical}`: this build of pinout cannot create a {kind}")]
    Unsupported {
        /// Kind name.
        kind: &'static str,
        /// Logical name.
        logical: String,
    },
}

impl CreateError {
    /// The exit code of spec §5.3: 3 if a name existed, 2 otherwise.
    #[must_use]
    pub const fn exit_code(&self) -> ExitCode {
        match self {
            Self::Exists { .. } | Self::WrongKind { .. } => ExitCode::Conflict,
            _ => ExitCode::Runtime,
        }
    }
}

/// The objects of a running application, in creation order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ObjectSet {
    entries: Vec<Entry>,
    /// Physical names this set really created: an imported object and a
    /// `persist` export that already existed are not among them.
    created: Vec<String>,
}

fn role_of(plan: &ObjectPlan) -> Role {
    match (plan.ownership, plan.persist) {
        (Ownership::Owned, _) => Role::Owned,
        (Ownership::Exported, false) => Role::Exported,
        (Ownership::Exported, true) => Role::Persist,
        (Ownership::Imported, _) => Role::Imported,
    }
}

/// The libshr options for a plan's options.
fn shr_options(options: &ObjectOptions) -> Option<Box<dyn AnyOptions>> {
    Some(match options {
        ObjectOptions::Queue(q) => Box::new(shr::QueueOptions {
            max_depth: q.max_depth,
            discard: q.discard,
            limit_lifo: q.limit_lifo,
            target_delay: q.target_delay,
            time_limit: q.time_limit,
            level: q.level,
        }),
        ObjectOptions::Map(m) => Box::new(shr::MapOptions {
            max_size: m.max_size,
            when_full: match m.when_full {
                WhenFull::Evict => shr::WhenFull::Evict,
                WhenFull::Fail => shr::WhenFull::Fail,
            },
            ..shr::MapOptions::default()
        }),
        ObjectOptions::None => return None,
    })
}

/// What the manifest must list **before** anything is created, so that a
/// crash half-way through creation can still be cleaned up: every control
/// queue and every object of the config, in creation order.
#[must_use]
pub fn planned_lines(control: &[ControlQueue], plans: &[ObjectPlan]) -> Vec<ObjectLine> {
    let control = control.iter().map(|c| ObjectLine {
        kind: ObjectKind::Queue.as_str().to_owned(),
        physical: c.physical.clone(),
        role: Role::Control,
        logical: c.logical.clone(),
    });
    let objects = plans.iter().map(|p| ObjectLine {
        kind: p.kind.as_str().to_owned(),
        physical: p.physical.text.clone(),
        role: role_of(p),
        logical: p.name.clone(),
    });
    control.chain(objects).collect()
}

impl ObjectSet {
    /// Every entry, in creation order.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The manifest lines of the set.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn lines(&self) -> Vec<ObjectLine> {
        self.entries.iter().map(Entry::line).collect()
    }

    fn create_one(
        kind: ObjectKind,
        physical: &str,
        logical: &str,
        role: Role,
        options: &ObjectOptions,
    ) -> Result<Entry, CreateError> {
        let name = kind.as_str();
        let entry = Entry {
            kind,
            physical: physical.to_owned(),
            logical: logical.to_owned(),
            role,
        };
        let unsupported = || CreateError::Unsupported {
            kind: name,
            logical: logical.to_owned(),
        };
        let dyn_kind: &dyn DynKind = shr::kind_by_name(name).ok_or_else(unsupported)?;
        let fields = || (logical.to_owned(), physical.to_owned());
        match role {
            Role::Imported => {
                // Validation saw it; it must still be there (SO-2).
                if !dyn_kind.exists(physical) {
                    let (logical, physical) = fields();
                    return Err(CreateError::ImportMissing {
                        kind: name,
                        logical,
                        physical,
                    });
                }
                return Ok(entry);
            }
            Role::Persist if shr::name_exists(physical) => {
                // Reused as it is (SO-2b), if it is what it should be.
                if !dyn_kind.exists(physical) {
                    let (logical, physical) = fields();
                    return Err(CreateError::WrongKind {
                        kind: name,
                        logical,
                        physical,
                    });
                }
                return Ok(entry);
            }
            _ => {}
        }
        let opts = shr_options(options).ok_or_else(unsupported)?;
        // The kind applies its settings right after creation (SO-6a) and
        // leaves nothing behind if one of them fails.
        match dyn_kind.create(physical, opts.as_ref()) {
            Ok(()) => Ok(entry),
            Err(e) if e.is_already_exists() => {
                let (logical, physical) = fields();
                Err(CreateError::Exists {
                    kind: name,
                    logical,
                    physical,
                })
            }
            Err(source) => Err(CreateError::Shr {
                kind: name,
                logical: logical.to_owned(),
                source,
            }),
        }
    }

    /// Creates the control queues and then the application's objects, in
    /// order (SO-3, SO-4). Imported objects are only checked; an existing
    /// `persist` export is reused.
    ///
    /// # Errors
    ///
    /// The first failure. Everything this call had created is destroyed
    /// again, in reverse, before it returns (SO-4a); see
    /// [`CreateError::exit_code`].
    pub fn create(
        control: &[ControlQueue],
        plans: &[ObjectPlan],
        log: &Logger,
    ) -> Result<Self, CreateError> {
        let mut set = Self::default();
        // Entries this call really created: an existing persist export
        // that was reused is not undone by a rollback.
        let mut made: Vec<Entry> = Vec::new();
        let control = control.iter().map(|c| {
            (
                ObjectKind::Queue,
                c.physical.clone(),
                c.logical.clone(),
                Role::Control,
                ObjectOptions::Queue(pinout_core::objects::QueueOptions {
                    max_depth: c.depth,
                    ..Default::default()
                }),
            )
        });
        let objects = plans.iter().map(|p| {
            (
                p.kind,
                p.physical.text.clone(),
                p.name.clone(),
                role_of(p),
                p.options.clone(),
            )
        });
        for (kind, physical, logical, role, options) in control.chain(objects) {
            let existed = shr::name_exists(&physical);
            match Self::create_one(kind, &physical, &logical, role, &options) {
                Ok(entry) => {
                    log.debug(&format!(
                        "{} {} `{logical}` as {physical}",
                        if existed { "using" } else { "created" },
                        kind.as_str()
                    ));
                    if !existed {
                        made.push(entry.clone());
                        set.created.push(entry.physical.clone());
                    }
                    set.entries.push(entry);
                }
                Err(e) => {
                    log.error(&format!("cannot create objects: {e}"));
                    for entry in made.iter().rev() {
                        destroy_entry(entry, log);
                    }
                    return Err(e);
                }
            }
        }
        Ok(set)
    }

    /// True if this set created the object, as opposed to finding it
    /// (an imported object, an existing `persist` export). Only an object
    /// that was created is seeded (spec §11.1).
    #[must_use]
    pub fn was_created(&self, physical: &str) -> bool {
        self.created.iter().any(|n| n == physical)
    }

    /// Takes over the entries of a set created later (objects a reload
    /// adds, C-7d): they are destroyed with the rest from now on.
    pub fn absorb(&mut self, later: Self) {
        self.entries.extend(later.entries);
        self.created.extend(later.created);
    }

    /// Destroys the entries with these physical names now, in reverse
    /// creation order, and forgets them (objects a reload removes, C-7d).
    /// Imported objects and `persist` exports are only forgotten. Returns
    /// the names that could not be destroyed.
    pub fn destroy_some(&mut self, physical: &[&str], log: &Logger) -> Vec<String> {
        let (gone, kept): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut self.entries)
            .into_iter()
            .partition(|e| physical.contains(&e.physical.as_str()));
        self.entries = kept;
        self.created.retain(|n| !physical.contains(&n.as_str()));
        gone.iter()
            .rev()
            .filter(|e| !destroy_entry(e, log))
            .map(|e| e.physical.clone())
            .collect()
    }

    /// Records a run-time object pinout created by itself (SO-5), so that
    /// it is destroyed with the rest.
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn add_runtime(&mut self, kind: ObjectKind, physical: &str, logical: &str) {
        self.entries.push(Entry {
            kind,
            physical: physical.to_owned(),
            logical: logical.to_owned(),
            role: Role::Runtime,
        });
    }

    /// Destroys one run-time object now and forgets it. Returns false if
    /// destroying it failed (it is forgotten all the same).
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn destroy_runtime(&mut self, physical: &str, log: &Logger) -> bool {
        let Some(i) = self
            .entries
            .iter()
            .position(|e| e.role == Role::Runtime && e.physical == physical)
        else {
            return true;
        };
        let entry = self.entries.remove(i);
        destroy_entry(&entry, log)
    }

    /// Destroys the objects in the exact reverse of creation order, the
    /// main control queue last (SO-4). Imported objects and `persist`
    /// exports are left alone. Each destroy is attempted whatever happened
    /// to the others, and each failure is logged (SO-4b).
    ///
    /// Returns the physical names that could not be destroyed.
    pub fn destroy(self, log: &Logger) -> Vec<String> {
        self.entries
            .iter()
            .rev()
            .filter(|e| !destroy_entry(e, log))
            .map(|e| e.physical.clone())
            .collect()
    }
}

/// Destroys one entry if its role says so. Returns false on failure.
fn destroy_entry(entry: &Entry, log: &Logger) -> bool {
    if !entry.role.destroyed() {
        return true;
    }
    match shr::destroy(entry.kind.as_str(), &entry.physical) {
        Ok(()) => {
            log.debug(&format!(
                "destroyed {} `{}` ({})",
                entry.kind.as_str(),
                entry.logical,
                entry.physical
            ));
            true
        }
        Err(e) => {
            log.error(&format!(
                "cannot destroy {} `{}`: {e}",
                entry.kind.as_str(),
                entry.logical
            ));
            false
        }
    }
}

/// Checks, before anything is created, that objects can be created at all
/// (SO-7): makes and removes a scratch file in `shm_dir`. Warns if less
/// than `warn_free` bytes are free there (SO-7a).
///
/// # Errors
///
/// A message that says what is wrong with `/dev/shm`, which a bare libshr
/// status would not.
pub fn preflight(shm_dir: &Path, warn_free: u64, log: &Logger) -> Result<(), String> {
    let scratch = shm_dir.join(format!("pinout_probe_{}", std::process::id()));
    std::fs::write(&scratch, b"")
        .and_then(|()| std::fs::remove_file(&scratch))
        .map_err(|e| {
            format!(
                "cannot create files in {}: {e}; shared objects cannot be created",
                shm_dir.display()
            )
        })?;
    if let Some(free) = sys::fs_free(shm_dir) {
        if free < warn_free {
            log.warning(&format!(
                "{} has {free} bytes free, below shm_warn_free ({warn_free}); queues and maps grow on demand and may fail later",
                shm_dir.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use pinout_core::model::{LogFormat, LogLevel, ObjectId};
    use pinout_core::objects::{MapOptions, QueueOptions};
    use pinout_core::vars::value::Rendered;
    use shr::testing::{ShmGuard, unique_name};
    use shr::{Mode, Queue};

    use super::*;
    use crate::observe::log::MemoryLog;

    fn logger() -> (Logger, MemoryLog) {
        Logger::memory(LogLevel::Debug, LogFormat::Text)
    }

    fn plan(
        logical: &str,
        kind: ObjectKind,
        ownership: Ownership,
        physical: &str,
        persist: bool,
    ) -> ObjectPlan {
        ObjectPlan {
            id: ObjectId(0),
            name: logical.to_owned(),
            kind,
            ownership,
            physical: Rendered::plain(physical),
            persist,
            options: match kind {
                ObjectKind::Queue => ObjectOptions::Queue(QueueOptions {
                    max_depth: 8,
                    ..QueueOptions::default()
                }),
                ObjectKind::Map => ObjectOptions::Map(MapOptions::default()),
                ObjectKind::Skiplist => ObjectOptions::None,
            },
            seed: Vec::new(),
            seed_file: None,
            snapshot: None,
        }
    }

    fn control(g: &ShmGuard) -> Vec<ControlQueue> {
        vec![ControlQueue {
            physical: g.name().to_owned(),
            logical: "control".to_owned(),
            depth: 16,
        }]
    }

    /// verifies: SO-3, SO-4, SO-1b; spec: §5.3
    #[test]
    fn creates_in_order_control_queue_first_and_destroys_in_reverse() {
        let (ctl, gctl, q, m) = (
            ShmGuard::new(),
            ShmGuard::new(),
            ShmGuard::new(),
            ShmGuard::new(),
        );
        let (log, mem) = logger();
        let mut controls = control(&ctl);
        controls.push(ControlQueue {
            physical: gctl.name().to_owned(),
            logical: "tools".to_owned(),
            depth: 4,
        });
        let plans = [
            plan(
                "work_q",
                ObjectKind::Queue,
                Ownership::Owned,
                q.name(),
                false,
            ),
            plan(
                "registry",
                ObjectKind::Map,
                Ownership::Exported,
                m.name(),
                false,
            ),
        ];
        let lines = planned_lines(&controls, &plans);
        let set = ObjectSet::create(&controls, &plans, &log).unwrap();
        assert_eq!(set.lines(), lines);
        let order: Vec<&str> = set.entries().iter().map(|e| e.physical.as_str()).collect();
        assert_eq!(order, [ctl.name(), gctl.name(), q.name(), m.name()]);
        let created: Vec<String> = mem
            .lines()
            .into_iter()
            .filter(|l| l.contains("created"))
            .collect();
        assert_eq!(created.len(), 4);
        assert!(
            created[0].contains(ctl.name()),
            "the control queue comes first"
        );
        // Each exists and is of its kind.
        assert_eq!(shr::kind_of(ctl.name()).unwrap().kind(), "queue");
        assert_eq!(shr::kind_of(m.name()).unwrap().kind(), "map");

        assert!(set.destroy(&log).is_empty());
        let destroyed: Vec<String> = mem
            .lines()
            .into_iter()
            .filter(|l| l.contains("destroyed"))
            .collect();
        let names = [m.name(), q.name(), gctl.name(), ctl.name()];
        assert_eq!(destroyed.len(), 4);
        for (line, name) in destroyed.iter().zip(names) {
            assert!(line.contains(name), "{line} should be about {name}");
        }
        for g in [&ctl, &gctl, &q, &m] {
            assert!(!g.exists());
        }
    }

    /// verifies: SO-6, SO-6a; spec: §5.3
    #[test]
    fn queue_settings_are_applied_after_creation() {
        let (ctl, q) = (ShmGuard::new(), ShmGuard::new());
        let (log, _) = logger();
        let mut p = plan("q", ObjectKind::Queue, Ownership::Owned, q.name(), false);
        p.options = ObjectOptions::Queue(QueueOptions {
            max_depth: 2,
            discard: true,
            limit_lifo: true,
            target_delay: None,
            time_limit: Some(std::time::Duration::from_secs(5)),
            level: Some(1),
        });
        let set = ObjectSet::create(&control(&ctl), &[p], &log).unwrap();
        let h = Queue::open(q.name(), Mode::ReadWrite).unwrap();
        assert!(h.discard());
        assert!(h.limit_lifo());
        // max_depth was given at creation: the third add is refused.
        h.add(b"1").unwrap();
        h.add(b"2").unwrap();
        assert!(h.add(b"3").unwrap_err().is_full());
        drop(h);
        // The control queue has the configured depth.
        let c = Queue::open(ctl.name(), Mode::Write).unwrap();
        for _ in 0..16 {
            c.add(b"x").unwrap();
        }
        assert!(c.add(b"x").unwrap_err().is_full());
        drop(c);
        assert!(set.destroy(&log).is_empty());
    }

    /// verifies: SO-4a, SO-2b; spec: §5.3
    #[test]
    fn a_failure_rolls_back_everything_created_and_reports_a_conflict() {
        let (ctl, a, taken, never) = (
            ShmGuard::new(),
            ShmGuard::new(),
            ShmGuard::new(),
            ShmGuard::new(),
        );
        let (log, mem) = logger();
        // Someone else holds the third name.
        let theirs = Queue::create(taken.name(), 1, Mode::ReadWrite).unwrap();
        let plans = [
            plan("a", ObjectKind::Queue, Ownership::Owned, a.name(), false),
            plan("b", ObjectKind::Map, Ownership::Owned, taken.name(), false),
            plan(
                "c",
                ObjectKind::Queue,
                Ownership::Owned,
                never.name(),
                false,
            ),
        ];
        let e = ObjectSet::create(&control(&ctl), &plans, &log).unwrap_err();
        assert!(matches!(e, CreateError::Exists { .. }), "{e}");
        assert_eq!(e.exit_code(), ExitCode::Conflict);
        assert!(e.to_string().contains(taken.name()));
        // What was created is gone again, newest first; the object that was
        // in the way is untouched; nothing after the failure was created.
        assert!(!a.exists() && !ctl.exists() && !never.exists());
        assert!(taken.exists());
        theirs.add(b"still usable").unwrap();
        let lines = mem.lines();
        let pos = |needle: &str| lines.iter().position(|l| l.contains(needle)).unwrap();
        assert!(pos("cannot create objects") < pos(&format!("destroyed queue `a` ({})", a.name())));
        assert!(
            pos(&format!("destroyed queue `a` ({})", a.name()))
                < pos(&format!("destroyed queue `control` ({})", ctl.name()))
        );
    }

    /// verifies: SO-4a; spec: §5.3
    #[test]
    fn a_failure_that_is_not_a_conflict_is_a_runtime_error() {
        let ctl = ShmGuard::new();
        let (log, _) = logger();
        // A name libshr cannot use.
        let plans = [plan(
            "bad",
            ObjectKind::Queue,
            Ownership::Owned,
            "no/such/name",
            false,
        )];
        let e = ObjectSet::create(&control(&ctl), &plans, &log).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::Runtime);
        assert!(!ctl.exists());

        let plans = [plan(
            "s",
            ObjectKind::Skiplist,
            Ownership::Owned,
            &unique_name(),
            false,
        )];
        let e = ObjectSet::create(&control(&ctl), &plans, &log).unwrap_err();
        assert!(matches!(e, CreateError::Unsupported { .. }));
        assert_eq!(e.exit_code(), ExitCode::Runtime);
        assert!(!ctl.exists());
    }

    /// verifies: SO-4b; spec: §5.3
    #[test]
    fn every_destroy_is_attempted_and_failures_are_logged() {
        let (ctl, a, b, c) = (
            ShmGuard::new(),
            ShmGuard::new(),
            ShmGuard::new(),
            ShmGuard::new(),
        );
        let (log, mem) = logger();
        let plans = [
            plan("a", ObjectKind::Queue, Ownership::Owned, a.name(), false),
            plan("b", ObjectKind::Map, Ownership::Owned, b.name(), false),
            plan("c", ObjectKind::Queue, Ownership::Owned, c.name(), false),
        ];
        let set = ObjectSet::create(&control(&ctl), &plans, &log).unwrap();
        // Two of them vanish behind pinout's back.
        std::fs::remove_file(shr::shm_path(c.name()).unwrap()).unwrap();
        std::fs::remove_file(shr::shm_path(b.name()).unwrap()).unwrap();
        let mut failed = set.destroy(&log);
        failed.sort();
        let mut expect = vec![b.name().to_owned(), c.name().to_owned()];
        expect.sort();
        assert_eq!(failed, expect);
        // The failures did not stop the rest.
        assert!(!a.exists() && !ctl.exists());
        assert!(mem.contains("ERROR cannot destroy queue `c`"));
        assert!(mem.contains("ERROR cannot destroy map `b`"));
    }

    /// verifies: SO-2, SO-2b; spec: §5.3
    #[test]
    fn imported_and_persistent_objects_are_never_destroyed() {
        let (ctl, imp, per, fresh) = (
            ShmGuard::new(),
            ShmGuard::new(),
            ShmGuard::new(),
            ShmGuard::new(),
        );
        let (log, _) = logger();
        let theirs = Queue::create(imp.name(), 1, Mode::ReadWrite).unwrap();
        let kept = shr::Map::create(per.name(), 0).unwrap();
        drop(kept);
        let plans = [
            plan(
                "in_q",
                ObjectKind::Queue,
                Ownership::Imported,
                imp.name(),
                false,
            ),
            // Exists already: reused as it is.
            plan(
                "settings",
                ObjectKind::Map,
                Ownership::Exported,
                per.name(),
                true,
            ),
            // Does not exist yet: created, and still kept at the end.
            plan(
                "history",
                ObjectKind::Map,
                Ownership::Exported,
                fresh.name(),
                true,
            ),
        ];
        let set = ObjectSet::create(&control(&ctl), &plans, &log).unwrap();
        let roles: Vec<Role> = set.entries().iter().map(|e| e.role).collect();
        assert_eq!(
            roles,
            [Role::Control, Role::Imported, Role::Persist, Role::Persist]
        );
        assert!(fresh.exists());
        assert!(set.destroy(&log).is_empty());
        assert!(imp.exists() && per.exists() && fresh.exists());
        assert!(!ctl.exists());
        drop(theirs);
    }

    /// verifies: SO-2, SO-2b, SO-4a; spec: §5.2
    #[test]
    fn import_and_persist_checks() {
        let (ctl, missing, wrong) = (ShmGuard::new(), ShmGuard::new(), ShmGuard::new());
        let (log, _) = logger();
        let e = ObjectSet::create(
            &control(&ctl),
            &[plan(
                "in_q",
                ObjectKind::Queue,
                Ownership::Imported,
                missing.name(),
                false,
            )],
            &log,
        )
        .unwrap_err();
        assert!(matches!(e, CreateError::ImportMissing { .. }));
        assert_eq!(e.exit_code(), ExitCode::Runtime);
        assert!(!ctl.exists());

        // A persist export that exists must be of the declared kind; a
        // rollback never destroys it.
        let q = Queue::create(wrong.name(), 1, Mode::ReadWrite).unwrap();
        let e = ObjectSet::create(
            &control(&ctl),
            &[plan(
                "settings",
                ObjectKind::Map,
                Ownership::Exported,
                wrong.name(),
                true,
            )],
            &log,
        )
        .unwrap_err();
        assert!(matches!(e, CreateError::WrongKind { .. }));
        assert_eq!(e.exit_code(), ExitCode::Conflict);
        assert!(wrong.exists() && !ctl.exists());
        drop(q);

        // A reused persist export survives a later failure's rollback.
        let ok = shr::Map::create(missing.name(), 0).unwrap();
        drop(ok);
        let e = ObjectSet::create(
            &control(&ctl),
            &[
                plan(
                    "settings",
                    ObjectKind::Map,
                    Ownership::Exported,
                    missing.name(),
                    true,
                ),
                plan(
                    "dup",
                    ObjectKind::Queue,
                    Ownership::Owned,
                    wrong.name(),
                    false,
                ),
            ],
            &log,
        )
        .unwrap_err();
        assert!(matches!(e, CreateError::Exists { .. }));
        assert!(missing.exists());
    }

    /// verifies: SO-5; spec: §5.4
    #[test]
    fn runtime_objects_are_destroyed_on_request_or_with_the_rest() {
        let (ctl, t1, t2) = (ShmGuard::new(), ShmGuard::new(), ShmGuard::new());
        let (log, _) = logger();
        let mut set = ObjectSet::create(&control(&ctl), &[], &log).unwrap();
        for g in [&t1, &t2] {
            drop(Queue::create(g.name(), 0, Mode::ReadWrite).unwrap());
            set.add_runtime(ObjectKind::Queue, g.name(), "tap");
        }
        assert_eq!(
            set.lines()
                .iter()
                .filter(|l| l.role == Role::Runtime)
                .count(),
            2
        );
        assert!(set.destroy_runtime(t1.name(), &log));
        assert!(!t1.exists() && t2.exists());
        assert!(set.destroy_runtime("pinout_test_not_recorded", &log));
        assert!(set.destroy(&log).is_empty());
        assert!(!t2.exists() && !ctl.exists());
    }

    /// verifies: SO-7, SO-7a; spec: §5.3
    #[test]
    fn preflight_reports_an_unwritable_directory_and_low_space() {
        let (log, mem) = logger();
        let e = preflight(Path::new("/nonexistent-pinout-shm"), 0, &log).unwrap_err();
        assert!(e.contains("cannot create files in /nonexistent-pinout-shm"));

        let dir = tempfile::tempdir().unwrap();
        preflight(dir.path(), 0, &log).unwrap();
        assert!(mem.lines().is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        preflight(dir.path(), u64::MAX, &log).unwrap();
        assert!(mem.contains("below shm_warn_free"));
    }
}
