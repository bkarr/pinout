//! Counter and cycle state (spec §4.4, NS-3b). This is the one piece of
//! state shared between the supervisor and evaluation tasks, so it sits
//! behind a mutex. Each draw is a short critical section with no I/O.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::model::DefSite;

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

/// The draw state of every counter and cycle of an application instance.
#[derive(Debug, Clone, Default)]
pub struct Draws {
    inner: Arc<Mutex<HashMap<DrawKey, DrawState>>>,
}

impl Draws {
    /// Fresh state: nothing drawn yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<DrawKey, DrawState>> {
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
        }
    }

    /// Draws the next value of a counter. `start` and `step` are used the
    /// first time; later draws continue the sequence, so no value is ever
    /// handed out twice (NS-3b).
    pub fn counter(&self, key: &DrawKey, start: i64, step: i64) -> Result<i64, Exhausted> {
        let mut map = self.lock();
        let state = map
            .entry(key.clone())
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
            .entry(key.clone())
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
        match self.lock().get(key) {
            Some(DrawState::Counter { next }) => *next,
            _ => None,
        }
    }
}
