//! Durations and sizes (spec §3.1, CFG-3b).

use std::time::Duration;

/// A malformed duration or size.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct UnitError(pub String);

fn split_number(text: &str) -> Option<(u64, &str)> {
    let t = text.trim();
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    let n = t.get(..digits)?.parse::<u64>().ok()?;
    Some((n, t.get(digits..)?.trim_start()))
}

/// Parses `"500ms"`, `"5s"`, `"2m"`, `"1h"`, or a bare number of seconds.
pub fn parse_duration(text: &str) -> Result<Duration, UnitError> {
    let bad = || {
        UnitError(format!(
            "{text:?} is not a duration (expected e.g. 500ms, 5s, 2m, 1h)"
        ))
    };
    let (n, unit) = split_number(text).ok_or_else(bad)?;
    let ms = match unit {
        "ms" => Some(n),
        "s" | "" => n.checked_mul(1000),
        "m" => n.checked_mul(60_000),
        "h" => n.checked_mul(3_600_000),
        _ => return Err(bad()),
    };
    ms.map(Duration::from_millis)
        .ok_or_else(|| UnitError(format!("duration {text:?} is too large")))
}

/// Prints a duration in the largest unit that loses nothing.
#[must_use]
pub fn print_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms % 3_600_000 == 0 && ms > 0 {
        format!("{}h", ms / 3_600_000)
    } else if ms % 60_000 == 0 && ms > 0 {
        format!("{}m", ms / 60_000)
    } else if ms % 1000 == 0 {
        format!("{}s", ms / 1000)
    } else {
        format!("{ms}ms")
    }
}

/// Parses `"64MiB"`, `"4KiB"`, `"1GiB"`, or a bare number of bytes.
pub fn parse_size(text: &str) -> Result<u64, UnitError> {
    let bad = || {
        UnitError(format!(
            "{text:?} is not a size (expected e.g. 4096, 64KiB, 16MiB, 1GiB)"
        ))
    };
    let (n, unit) = split_number(text).ok_or_else(bad)?;
    let shift = match unit {
        "" => 0u32,
        "KiB" => 10,
        "MiB" => 20,
        "GiB" => 30,
        _ => return Err(bad()),
    };
    n.checked_mul(1u64 << shift)
        .ok_or_else(|| UnitError(format!("size {text:?} is too large")))
}

/// Prints a size in the largest unit that loses nothing.
#[must_use]
pub fn print_size(n: u64) -> String {
    if n > 0 && n % (1 << 30) == 0 {
        format!("{}GiB", n >> 30)
    } else if n > 0 && n % (1 << 20) == 0 {
        format!("{}MiB", n >> 20)
    } else if n > 0 && n % (1 << 10) == 0 {
        format!("{}KiB", n >> 10)
    } else {
        n.to_string()
    }
}
