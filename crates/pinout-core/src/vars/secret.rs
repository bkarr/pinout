//! Secrets (spec §4.9): redaction of marked values, and a second line of
//! defence that replaces known secret text wherever it appears.

use std::collections::BTreeSet;

/// What a secret is shown as (P-11e).
pub const REDACTED: &str = "***";

/// Secret values shorter than this are not searched for in free text.
pub const MIN_SCRUB_LEN: usize = 4;

/// The known secret values of an application instance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretSet {
    values: BTreeSet<String>,
}

impl SecretSet {
    /// An empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a secret value. Values shorter than [`MIN_SCRUB_LEN`] are
    /// ignored: replacing them would mangle unrelated text.
    pub fn add(&mut self, value: &str) {
        if value.len() >= MIN_SCRUB_LEN {
            self.values.insert(value.to_owned());
        }
    }

    /// Adds every value of `other`.
    pub fn extend(&mut self, other: impl IntoIterator<Item = String>) {
        for v in other {
            self.add(&v);
        }
    }

    /// Number of values held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// True if no value is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Replaces every occurrence of a known secret with `***`. Longer
    /// secrets are replaced first, so a secret that contains another is
    /// removed whole.
    #[must_use]
    pub fn scrub(&self, text: &str) -> String {
        let mut by_len: Vec<&String> = self.values.iter().collect();
        by_len.sort_by_key(|v| std::cmp::Reverse(v.len()));
        let mut out = text.to_owned();
        for v in by_len {
            if out.contains(v.as_str()) {
                out = out.replace(v.as_str(), REDACTED);
            }
        }
        out
    }
}
