//! The finish condition (spec §11.4, BB-5) as a pure function.

/// How one slot of a listed group stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlotEnd {
    /// Still going: starting, ready, stopping, backing off, or never
    /// launched and not stopped.
    Active,
    /// `exited`.
    Exited,
    /// `failed`.
    Failed,
    /// Stopped by command: counts as finished.
    StoppedByCommand,
}

/// The exit code if the condition holds: every slot of the listed groups
/// has ended and at least one of them was ever launched. 0 if none ended
/// `failed`, 2 otherwise. Each item is a slot's end and whether it was
/// ever launched.
#[must_use]
pub fn finished(slots: impl IntoIterator<Item = (SlotEnd, bool)>) -> Option<u8> {
    let mut any_launched = false;
    let mut any_failed = false;
    for (end, launched) in slots {
        match end {
            SlotEnd::Active => return None,
            SlotEnd::Failed => any_failed = true,
            SlotEnd::Exited | SlotEnd::StoppedByCommand => {}
        }
        any_launched |= launched;
    }
    any_launched.then_some(if any_failed { 2 } else { 0 })
}
