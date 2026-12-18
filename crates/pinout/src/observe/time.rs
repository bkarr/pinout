//! Timestamps, without a calendar library.

use std::time::{SystemTime, UNIX_EPOCH};

/// A UTC date and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Utc {
    /// Year.
    pub year: i64,
    /// Month, 1 to 12.
    pub month: u32,
    /// Day, 1 to 31.
    pub day: u32,
    /// Hour.
    pub hour: u32,
    /// Minute.
    pub minute: u32,
    /// Second.
    pub second: u32,
    /// Milliseconds.
    pub millis: u32,
}

impl Utc {
    /// The time `millis` milliseconds after the Unix epoch.
    #[must_use]
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "calendar arithmetic on values bounded by u64 milliseconds: nothing can overflow an i64"
    )]
    pub fn from_unix_millis(millis: u64) -> Self {
        let ms = (millis % 1000) as u32;
        let secs = (millis / 1000) as i64;
        let days = secs / 86_400;
        let rem = (secs % 86_400) as u32;
        // Days to civil date (H. Hinnant's algorithm), for the proleptic
        // Gregorian calendar.
        let z = days + 719_468;
        let era = z / 146_097;
        let doe = z % 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
        let year = yoe + era * 400 + i64::from(month <= 2);
        Self {
            year,
            month,
            day,
            hour: rem / 3600,
            minute: rem % 3600 / 60,
            second: rem % 60,
            millis: ms,
        }
    }

    /// Now.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn now() -> Self {
        Self::from_unix_millis(unix_millis(SystemTime::now()))
    }

    /// `2026-12-12T10:00:00.123Z`.
    #[must_use]
    pub fn rfc3339(&self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            self.year, self.month, self.day, self.hour, self.minute, self.second, self.millis
        )
    }
}

/// Milliseconds since the Unix epoch; 0 for a time before it.
#[must_use]
pub fn unix_millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Seconds since the Unix epoch.
#[must_use]
#[allow(dead_code, reason = "used by tests and by later milestones")]
pub fn unix_secs_now() -> u64 {
    unix_millis(SystemTime::now()) / 1000
}

#[cfg(test)]
mod tests {
    use super::*;

    /// verifies: O-1; spec: §12.1
    #[test]
    fn formats_known_instants() {
        assert_eq!(
            Utc::from_unix_millis(0).rfc3339(),
            "1970-01-01T00:00:00.000Z"
        );
        // 2026-12-12T10:00:00.123Z, the example of spec §12.1.
        assert_eq!(
            Utc::from_unix_millis(1_797_069_600_123).rfc3339(),
            "2026-12-12T10:00:00.123Z"
        );
        // A leap day and the last millisecond of a year.
        assert_eq!(
            Utc::from_unix_millis(1_709_164_800_000).rfc3339(),
            "2024-02-29T00:00:00.000Z"
        );
        assert_eq!(
            Utc::from_unix_millis(1_735_689_599_999).rfc3339(),
            "2024-12-31T23:59:59.999Z"
        );
    }
}
