//! Counter and cycle state (spec §4.4, NS-3b). This is the one piece of
//! state shared between the supervisor and evaluation tasks, so it sits
//! behind a mutex. Each draw is a short critical section with no I/O.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::model::{App, DefSite};

/// Identifies a counter or cycle: where it is defined, and its name.
pub type DrawKey = (DefSite, String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawState {
    /// `next` is `None` once the sequence has run past the `i64` range.
    Counter {
        next: Option<i64>,
    },
    Cycle {
        index: usize,
    },
}

/// A counter cannot hand out another value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("counter `{0}` is exhausted (64-bit overflow)")]
pub struct Exhausted(pub String);

/// A key that keeps its meaning when a reload replaces the configuration:
/// the defining site by name, and the variable name.
type StableKey = (String, String);

/// The names of an application's stages and groups, by id.
#[derive(Debug, Default)]
struct Names {
    stages: Vec<String>,
    groups: Vec<String>,
}

/// The draw state of every counter and cycle of an application instance.
///
/// Clones share the state. A handle made with [`Draws::for_app`] knows the
/// stage and group names of one configuration, so a counter defined in
/// group `server` continues across a reload even though the group's id
/// has changed (C-7c).
#[derive(Debug, Clone, Default)]
pub struct Draws {
    inner: Arc<Mutex<HashMap<StableKey, DrawState>>>,
    names: Arc<Names>,
}

impl Draws {
    /// Fresh state: nothing drawn yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A handle on the same state for the configuration `app`: keys are
    /// translated through its stage and group names.
    #[must_use]
    pub fn for_app(&self, app: &App) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            names: Arc::new(Names {
                stages: app.stages.iter().map(|s| s.name.clone()).collect(),
                groups: app.groups.iter().map(|g| g.name.clone()).collect(),
            }),
        }
    }

    fn stable(&self, key: &DrawKey) -> StableKey {
        let name = |list: &[String], id: u32, kind: &str| {
            usize::try_from(id)
                .ok()
                .and_then(|i| list.get(i))
                .map_or_else(|| format!("{kind}#{id}"), |n| format!("{kind}:{n}"))
        };
        let site = match key.0 {
            DefSite::Global => "global".to_owned(),
            DefSite::Stage(s) => name(&self.names.stages, s.0, "stage"),
            DefSite::Group(g) => name(&self.names.groups, g.0, "group"),
        };
        (site, key.1.clone())
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<StableKey, DrawState>> {
        // The map is consistent after every statement in a critical
        // section, so a poisoned lock is still usable.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A deep copy. A dry run draws from the copy, so it consumes nothing
    /// (CFG-10).
    #[must_use]
    pub fn snapshot(&self) -> Self {
        Self {
            inner: Arc::new(Mutex::new(self.lock().clone())),
            names: Arc::clone(&self.names),
        }
    }

    /// Draws the next value of a counter. `start` and `step` are used the
    /// first time; later draws continue the sequence, so no value is ever
    /// handed out twice (NS-3b).
    pub fn counter(&self, key: &DrawKey, start: i64, step: i64) -> Result<i64, Exhausted> {
        let mut map = self.lock();
        let state = map
            .entry(self.stable(key))
            .or_insert(DrawState::Counter { next: Some(start) });
        match state {
            DrawState::Counter { next } => {
                let value = next.ok_or_else(|| Exhausted(key.1.clone()))?;
                *next = value.checked_add(step);
                Ok(value)
            }
            DrawState::Cycle { .. } => Err(Exhausted(key.1.clone())),
        }
    }

    /// Draws the next index of a cycle over `len` elements (`len > 0`).
    pub fn cycle(&self, key: &DrawKey, len: usize) -> usize {
        let mut map = self.lock();
        let state = map
            .entry(self.stable(key))
            .or_insert(DrawState::Cycle { index: 0 });
        match state {
            DrawState::Cycle { index } => {
                let i = index.checked_rem(len).unwrap_or(0);
                *index = i.checked_add(1).unwrap_or(0);
                i
            }
            DrawState::Counter { .. } => 0,
        }
    }

    /// The value a counter would hand out next, if it has been drawn from.
    #[must_use]
    pub fn peek_counter(&self, key: &DrawKey) -> Option<i64> {
        match self.lock().get(&self.stable(key)) {
            Some(DrawState::Counter { next }) => *next,
            _ => None,
        }
    }
}
