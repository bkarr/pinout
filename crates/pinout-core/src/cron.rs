//! Calendar schedules of jobs (H-5c, spec §13.3): five-field cron.
//!
//! `minute hour day-of-month month day-of-week`, each field `*`, a value,
//! a range `a-b`, a step `*/n`, `a-b/n` or `a/n`, or a list of those
//! separated by commas. Months and weekdays also take three-letter
//! English names; Sunday is 0 or 7. As in cron, when both the day of the
//! month and the day of the week are restricted, a day that matches
//! either is taken. `@hourly`, `@daily` (`@midnight`), `@weekly`,
//! `@monthly` and `@yearly` (`@annually`) stand for the usual fields.
//!
//! Times are read in a time zone. A time that a change to summer time
//! skips is taken at the change; a time that a change to winter time
//! repeats is taken at its first occurrence. Either way it runs once.

use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::{AmbiguousOffset, TimeZone};

/// A parsed schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    minutes: u64,
    hours: u32,
    days: u32,
    months: u16,
    weekdays: u8,
    /// The day-of-month field is `*` (or starts with it).
    any_day: bool,
    /// The day-of-week field is `*` (or starts with it).
    any_weekday: bool,
}

/// How far ahead a match is looked for: nine years, which holds every
/// 29 February (none between 2096 and 2104).
const HORIZON_DAYS: u32 = 366 * 9;

struct Field {
    name: &'static str,
    min: u32,
    max: u32,
    names: &'static [&'static str],
}

const MINUTE: Field = Field {
    name: "minute",
    min: 0,
    max: 59,
    names: &[],
};
const HOUR: Field = Field {
    name: "hour",
    min: 0,
    max: 23,
    names: &[],
};
const DAY: Field = Field {
    name: "day of the month",
    min: 1,
    max: 31,
    names: &[],
};
const MONTH: Field = Field {
    name: "month",
    min: 1,
    max: 12,
    names: &[
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ],
};
const WEEKDAY: Field = Field {
    name: "day of the week",
    min: 0,
    max: 7,
    names: &["sun", "mon", "tue", "wed", "thu", "fri", "sat"],
};

impl Field {
    fn value(&self, s: &str) -> Result<u32, String> {
        let lower = s.to_ascii_lowercase();
        if let Some(i) = self.names.iter().position(|n| *n == lower) {
            let i = u32::try_from(i).unwrap_or(0);
            return Ok(i.saturating_add(self.min));
        }
        let n: u32 = s.parse().map_err(|_| {
            if self.names.is_empty() {
                format!("{}: `{s}` is not a number", self.name)
            } else {
                format!(
                    "{}: `{s}` is not a number or a name ({})",
                    self.name,
                    self.names.join(", ")
                )
            }
        })?;
        if n < self.min || n > self.max {
            return Err(format!(
                "{}: {n} is outside {} to {}",
                self.name, self.min, self.max
            ));
        }
        Ok(n)
    }

    /// The set of values, as bits.
    fn parse(&self, text: &str) -> Result<u64, String> {
        let mut bits = 0u64;
        for item in text.split(',') {
            if item.is_empty() {
                return Err(format!("{}: an empty item in `{text}`", self.name));
            }
            let (range, step) = match item.split_once('/') {
                Some((r, s)) => {
                    let step: u32 = s.parse().ok().filter(|n| *n > 0).ok_or_else(|| {
                        format!("{}: step `{s}` is not a positive number", self.name)
                    })?;
                    (r, Some(step))
                }
                None => (item, None),
            };
            let (lo, hi) = if range == "*" {
                (self.min, self.max)
            } else if let Some((a, b)) = range.split_once('-') {
                let (a, b) = (self.value(a)?, self.value(b)?);
                if a > b {
                    return Err(format!("{}: range `{range}` runs backwards", self.name));
                }
                (a, b)
            } else {
                let a = self.value(range)?;
                // `a/n` is `a-max/n`.
                (a, if step.is_some() { self.max } else { a })
            };
            let step = step.unwrap_or(1);
            let mut v = lo;
            while v <= hi {
                bits |= 1u64 << v;
                v = v.saturating_add(step);
            }
        }
        Ok(bits)
    }
}

fn has(bits: u64, v: impl TryInto<u32>) -> bool {
    v.try_into()
        .ok()
        .and_then(|v: u32| 1u64.checked_shl(v))
        .is_some_and(|b| bits & b != 0)
}

impl Schedule {
    /// Parses a schedule.
    ///
    /// # Errors
    ///
    /// A message naming the field and what is wrong with it.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let expanded = match text.to_ascii_lowercase().as_str() {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" | "@midnight" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            s if s.starts_with('@') => {
                return Err(format!(
                    "`{text}` is not a schedule: the shorthands are @hourly, @daily, @weekly, \
                     @monthly and @yearly"
                ));
            }
            _ => text,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        let [mi, h, d, mo, w] = fields.as_slice() else {
            return Err(format!(
                "`{text}` has {} field(s); a schedule has five: minute hour \
                 day-of-month month day-of-week (`0 2 * * *` is 02:00 every day)",
                fields.len()
            ));
        };
        let weekdays = WEEKDAY.parse(w)?;
        // Sunday is 0 and 7.
        let weekdays = (weekdays | (weekdays >> 7)) & 0x7f;
        let s = Self {
            minutes: MINUTE.parse(mi)?,
            hours: u32::try_from(HOUR.parse(h)?).unwrap_or(u32::MAX),
            days: u32::try_from(DAY.parse(d)? >> 1).unwrap_or(u32::MAX),
            months: u16::try_from(MONTH.parse(mo)? >> 1).unwrap_or(u16::MAX),
            weekdays: u8::try_from(weekdays).unwrap_or(u8::MAX),
            any_day: d.starts_with('*'),
            any_weekday: w.starts_with('*'),
        };
        // A schedule that never fires is an error, not a job that never runs.
        if s.next_civil(jiff::civil::date(2000, 1, 1).at(0, 0, 0, 0))
            .is_none()
        {
            return Err(format!("`{text}` never matches a date"));
        }
        Ok(s)
    }

    fn day_matches(&self, date: Date) -> bool {
        let dom = has(u64::from(self.days), date.day().saturating_sub(1));
        let dow = has(
            u64::from(self.weekdays),
            date.weekday().to_sunday_zero_offset(),
        );
        if self.any_day || self.any_weekday {
            dom && dow
        } else {
            dom || dow
        }
    }

    /// The first time, on a whole minute, strictly after `after` that the
    /// schedule matches, in civil time.
    #[must_use]
    pub fn next_civil(&self, after: DateTime) -> Option<DateTime> {
        let start = after
            .date()
            .at(after.hour(), after.minute(), 0, 0)
            .checked_add(jiff::Span::new().minutes(1))
            .ok()?;
        let mut date = start.date();
        for _ in 0..HORIZON_DAYS {
            let first_day = date == start.date();
            if has(u64::from(self.months), date.month().saturating_sub(1)) && self.day_matches(date)
            {
                for h in 0..24i8 {
                    if !has(u64::from(self.hours), h) || (first_day && h < start.hour()) {
                        continue;
                    }
                    for m in 0..60i8 {
                        if !has(self.minutes, m)
                            || (first_day && h == start.hour() && m < start.minute())
                        {
                            continue;
                        }
                        return Some(date.at(h, m, 0, 0));
                    }
                }
            }
            date = date.tomorrow().ok()?;
        }
        None
    }

    /// The first instant strictly after `now` at which the schedule falls
    /// due in `tz`. Searches civil time from `now`'s, so a time repeated
    /// by a change to winter time is not taken twice.
    #[must_use]
    pub fn next_after(&self, now: Timestamp, tz: &TimeZone) -> Option<Timestamp> {
        let mut civil = tz.to_datetime(now);
        // A few rounds at most: each skips a civil time that resolves to
        // an instant not after `now` (in a repeated hour, or a skipped one).
        for _ in 0..64 {
            let c = self.next_civil(civil)?;
            let amb = tz.to_ambiguous_timestamp(c);
            let at = match amb.offset() {
                AmbiguousOffset::Gap { .. } => {
                    // Skipped by summer time: at the change itself.
                    let before = amb.earlier().ok()?;
                    tz.following(before).next().map(|t| t.timestamp())?
                }
                _ => amb.earlier().ok()?,
            };
            if at > now {
                return Some(at);
            }
            civil = c;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    fn s(text: &str) -> Schedule {
        Schedule::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    fn next(text: &str, after: DateTime) -> DateTime {
        s(text).next_civil(after).unwrap()
    }

    /// verifies: H-5c; spec: §13.3
    #[test]
    fn fields_lists_ranges_steps_and_names() {
        let t = date(2027, 3, 10).at(10, 7, 30, 0); // a Wednesday
        assert_eq!(next("* * * * *", t), date(2027, 3, 10).at(10, 8, 0, 0));
        assert_eq!(next("0 2 * * *", t), date(2027, 3, 11).at(2, 0, 0, 0));
        assert_eq!(next("*/15 * * * *", t), date(2027, 3, 10).at(10, 15, 0, 0));
        assert_eq!(next("5,50 10 * * *", t), date(2027, 3, 10).at(10, 50, 0, 0));
        assert_eq!(next("0 9-17/4 * * *", t), date(2027, 3, 10).at(13, 0, 0, 0));
        assert_eq!(next("30 1 * * mon", t), date(2027, 3, 15).at(1, 30, 0, 0));
        assert_eq!(next("0 0 1 jan *", t), date(2028, 1, 1).at(0, 0, 0, 0));
        assert_eq!(next("0 0 * * 7", t), date(2027, 3, 14).at(0, 0, 0, 0));
        assert_eq!(next("0 0 * * SUN", t), date(2027, 3, 14).at(0, 0, 0, 0));
        assert_eq!(next("10/20 * * * *", t), date(2027, 3, 10).at(10, 10, 0, 0));
        // Day of month or day of week, when both are given.
        assert_eq!(next("0 0 13 * fri", t), date(2027, 3, 12).at(0, 0, 0, 0));
        assert_eq!(
            next("0 0 31 * *", date(2027, 4, 1).at(0, 0, 0, 0)),
            date(2027, 5, 31).at(0, 0, 0, 0)
        );
        assert_eq!(next("0 0 29 2 *", t), date(2028, 2, 29).at(0, 0, 0, 0));
        assert_eq!(next("@hourly", t), date(2027, 3, 10).at(11, 0, 0, 0));
        assert_eq!(next("@daily", t), date(2027, 3, 11).at(0, 0, 0, 0));
        assert_eq!(next("@weekly", t), date(2027, 3, 14).at(0, 0, 0, 0));
        assert_eq!(next("@monthly", t), date(2027, 4, 1).at(0, 0, 0, 0));
        assert_eq!(next("@yearly", t), date(2028, 1, 1).at(0, 0, 0, 0));
        // Strictly after: a time on the minute is not its own next.
        assert_eq!(
            next("0 2 * * *", date(2027, 3, 11).at(2, 0, 0, 0)),
            date(2027, 3, 12).at(2, 0, 0, 0)
        );
    }

    /// verifies: H-5c; spec: §13.3
    #[test]
    fn mistakes_are_explained() {
        for (text, says) in [
            ("0 2 * *", "has 4 field(s)"),
            ("02:00 daily", "has 2 field(s)"),
            ("60 * * * *", "minute: 60 is outside 0 to 59"),
            ("0 24 * * *", "hour: 24 is outside 0 to 23"),
            ("0 0 0 * *", "day of the month: 0 is outside 1 to 31"),
            ("0 0 * 13 *", "month: 13 is outside 1 to 12"),
            ("0 0 * * 8", "day of the week: 8 is outside 0 to 7"),
            ("0 0 * foo *", "month: `foo` is not a number or a name"),
            ("*/0 * * * *", "step `0` is not a positive number"),
            ("0 5-1 * * *", "range `5-1` runs backwards"),
            ("0,,5 * * * *", "an empty item"),
            ("@reboot", "the shorthands are"),
            ("0 0 30 2 *", "never matches a date"),
            ("0 0 31 4,6,9,11 *", "never matches a date"),
        ] {
            let e = Schedule::parse(text).unwrap_err();
            assert!(e.contains(says), "{text}: {e}");
        }
    }

    fn paris() -> TimeZone {
        TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap()
    }

    fn at(tz: &TimeZone, dt: DateTime) -> Timestamp {
        tz.to_ambiguous_timestamp(dt).earlier().unwrap()
    }

    /// verifies: H-5c; spec: §13.3
    #[test]
    fn local_time_with_summer_time() {
        let tz = paris();
        // 02:30 on 28 March 2027 does not exist: 02:00 becomes 03:00. The
        // run is at the change, once.
        let daily = s("30 2 * * *");
        let before = at(&tz, date(2027, 3, 28).at(0, 0, 0, 0));
        let run = daily.next_after(before, &tz).unwrap();
        assert_eq!(tz.to_datetime(run), date(2027, 3, 28).at(3, 0, 0, 0));
        let again = daily.next_after(run, &tz).unwrap();
        assert_eq!(tz.to_datetime(again), date(2027, 3, 29).at(2, 30, 0, 0));
        // Two times in the skipped hour: one run.
        let twice = s("15,45 2 * * *");
        let first = twice.next_after(before, &tz).unwrap();
        let second = twice.next_after(first, &tz).unwrap();
        assert_eq!(tz.to_datetime(second), date(2027, 3, 29).at(2, 15, 0, 0));

        // 02:30 on 31 October 2027 happens twice: the first one only.
        let before = at(&tz, date(2027, 10, 31).at(0, 0, 0, 0));
        let run = daily.next_after(before, &tz).unwrap();
        assert_eq!(
            run.as_second(),
            at(&tz, date(2027, 10, 31).at(2, 30, 0, 0)).as_second()
        );
        assert_eq!(tz.to_offset(run).seconds(), 7200);
        let again = daily.next_after(run, &tz).unwrap();
        assert_eq!(tz.to_datetime(again), date(2027, 11, 1).at(2, 30, 0, 0));
        // Every quarter hour through the repeated hour: the clock's times
        // once each, never an instant twice, always forward.
        let quarter = s("*/15 * * * *");
        let mut t = at(&tz, date(2027, 10, 31).at(1, 50, 0, 0));
        let mut seen = Vec::new();
        for _ in 0..8 {
            let n = quarter.next_after(t, &tz).unwrap();
            assert!(n > t);
            seen.push(tz.to_datetime(n).time().to_string());
            t = n;
        }
        assert_eq!(
            seen,
            [
                "02:00:00", "02:15:00", "02:30:00", "02:45:00", "03:00:00", "03:15:00", "03:30:00",
                "03:45:00"
            ]
        );
    }

    /// verifies: H-5c; spec: §13.3
    #[test]
    fn utc_has_no_surprises() {
        let tz = TimeZone::UTC;
        let t = Timestamp::from_second(1_800_000_000).unwrap(); // 2027-01-15T08:00:00Z
        let n = s("0 9 * * *").next_after(t, &tz).unwrap();
        assert_eq!(n.as_second() - t.as_second(), 3600);
    }
}
