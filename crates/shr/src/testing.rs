//! Support for tests that create real objects in `/dev/shm`.
//!
//! Enabled by the `testing` feature. Names are unique to the process and
//! the call, so tests can run in parallel and across test binaries, and a
//! [`ShmGuard`] removes its object when the test ends, pass or fail.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::kind::{kind_of, name_exists, shm_path};

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A name no other test uses: `pinout_test_<pid>_<n>`.
#[must_use]
pub fn unique_name() -> String {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("pinout_test_{}_{n}", std::process::id())
}

/// Destroys the object with its name when dropped, if it still exists.
#[derive(Debug)]
pub struct ShmGuard {
    name: String,
}

impl ShmGuard {
    /// A guard on a fresh [`unique_name`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            name: unique_name(),
        }
    }

    /// A guard on a given name.
    #[must_use]
    pub fn for_name(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }

    /// The guarded name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// True if the name still exists in `/dev/shm`.
    #[must_use]
    pub fn exists(&self) -> bool {
        name_exists(&self.name)
    }
}

impl Default for ShmGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ShmGuard {
    fn drop(&mut self) {
        if !name_exists(&self.name) {
            return;
        }
        // Destroy through libshr where the kind is known, so semaphores are
        // released; fall back to unlinking whatever file is left.
        if let Some(kind) = kind_of(&self.name) {
            let _ = kind.destroy(&self.name);
        }
        if let Some(path) = shm_path(&self.name) {
            let _ = std::fs::remove_file(path);
        }
    }
}
