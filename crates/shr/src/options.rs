//! Kind-specific options (`[objects.<name>]` keys, SO-6) and the value
//! forms they accept.

use core::fmt;
use core::marker::PhantomData;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::de::{self, Deserializer, Visitor};

use crate::map::WhenFull;

/// A problem with an object's options.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct OptionError {
    /// The option at fault, when the problem is with one option.
    pub key: Option<String>,
    /// What is wrong.
    pub message: String,
}

impl fmt::Display for OptionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.key {
            Some(key) => write!(f, "{key}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl OptionError {
    pub(crate) fn for_key(key: &str, message: impl Into<String>) -> Self {
        Self {
            key: Some(key.to_owned()),
            message: message.into(),
        }
    }
}

/// Options of a queue.
///
/// `max_depth` is given to libshr at creation; the others are settings
/// applied right after it (SO-6a).
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct QueueOptions {
    /// Maximum number of items; 0 for no limit (SO-6).
    #[serde(deserialize_with = "int")]
    #[schemars(with = "IntValue")]
    pub max_depth: u32,
    /// Drop items that have exceeded `time_limit` (or that the
    /// `target_delay` algorithm selects) instead of delivering them.
    pub discard: bool,
    /// Adaptive LIFO: serve the newest items first while the depth is at
    /// or above `level`.
    pub limit_lifo: bool,
    /// CoDel-style target delay. Setting it also turns `discard` on.
    #[serde(deserialize_with = "opt_duration")]
    #[schemars(with = "Option<DurationValue>")]
    pub target_delay: Option<Duration>,
    /// Age at which an item raises a time-limit event.
    #[serde(deserialize_with = "opt_duration")]
    #[schemars(with = "Option<DurationValue>")]
    pub time_limit: Option<Duration>,
    /// Depth at which a level event is raised; at least 1.
    #[serde(deserialize_with = "opt_int")]
    #[schemars(with = "Option<IntValue>")]
    pub level: Option<u32>,
}

/// Options of a map.
///
/// `max_size` and `when_full` are given to libshr at creation. `seed`,
/// `seed_file` and `snapshot` are carried for the application that owns
/// the map; creating the map does not act on them.
#[derive(Debug, Clone, PartialEq, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct MapOptions {
    /// Memory limit in bytes; 0 for none, otherwise a multiple of 4096
    /// (SO-6b).
    #[serde(deserialize_with = "size")]
    #[schemars(with = "SizeValue")]
    pub max_size: u64,
    /// What a write does when the map is at its limit.
    pub when_full: WhenFull,
    /// Entries to write after creation.
    #[schemars(with = "Option<serde_json::Map<String, serde_json::Value>>")]
    pub seed: Option<toml::Table>,
    /// Path of a file of entries to write after creation.
    pub seed_file: Option<String>,
    /// Path to write the map's contents to at shutdown.
    pub snapshot: Option<String>,
}

// ---- value forms ----------------------------------------------------------

/// An integer, or a string holding one.
#[derive(JsonSchema)]
#[schemars(untagged)]
#[allow(dead_code)]
enum IntValue {
    Int(u32),
    Text(String),
}

/// Whole seconds, or a string with a unit: `ms`, `s`, `m`, `h`.
#[derive(JsonSchema)]
#[schemars(untagged)]
#[allow(dead_code)]
enum DurationValue {
    Seconds(u64),
    Text(String),
}

/// Bytes, or a string with a unit: `KiB`, `MiB`, `GiB`.
#[derive(JsonSchema)]
#[schemars(untagged)]
#[allow(dead_code)]
enum SizeValue {
    Bytes(u64),
    Text(String),
}

/// Parses a duration: whole seconds (`"30"`) or a number with a unit
/// (`"250ms"`, `"30s"`, `"5m"`, `"1h"`).
#[must_use]
pub fn parse_duration(text: &str) -> Option<Duration> {
    let (number, unit) = split_unit(text)?;
    match unit {
        "ms" => Some(Duration::from_millis(number)),
        "" | "s" => Some(Duration::from_secs(number)),
        "m" => number.checked_mul(60).map(Duration::from_secs),
        "h" => number.checked_mul(3600).map(Duration::from_secs),
        _ => None,
    }
}

/// Parses a size: bytes (`"4096"`) or a number with a unit (`"64KiB"`,
/// `"16MiB"`, `"1GiB"`).
#[must_use]
pub fn parse_size(text: &str) -> Option<u64> {
    let (number, unit) = split_unit(text)?;
    let shift = match unit {
        "" | "B" => 0,
        "KiB" => 10,
        "MiB" => 20,
        "GiB" => 30,
        _ => return None,
    };
    number.checked_mul(1u64 << shift)
}

/// Splits `"250ms"` into `(250, "ms")`. The number is required.
fn split_unit(text: &str) -> Option<(u64, &str)> {
    let text = text.trim();
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at_checked(digits)?;
    Some((number.parse().ok()?, unit.trim_start()))
}

/// What a value of the three forms is parsed as.
trait Form: Sized {
    const EXPECTING: &'static str;
    fn from_int(n: u64) -> Option<Self>;
    fn from_text(s: &str) -> Option<Self>;
}

struct Int(u32);
impl Form for Int {
    const EXPECTING: &'static str = "a non-negative integer that fits in 32 bits";
    fn from_int(n: u64) -> Option<Self> {
        u32::try_from(n).ok().map(Self)
    }
    fn from_text(s: &str) -> Option<Self> {
        s.trim().parse().ok().map(Self)
    }
}

struct Dur(Duration);
impl Form for Dur {
    const EXPECTING: &'static str =
        "a duration: whole seconds, or a string with a unit (ms, s, m, h)";
    fn from_int(n: u64) -> Option<Self> {
        Some(Self(Duration::from_secs(n)))
    }
    fn from_text(s: &str) -> Option<Self> {
        parse_duration(s).map(Self)
    }
}

struct Size(u64);
impl Form for Size {
    const EXPECTING: &'static str = "a size: bytes, or a string with a unit (KiB, MiB, GiB)";
    fn from_int(n: u64) -> Option<Self> {
        Some(Self(n))
    }
    fn from_text(s: &str) -> Option<Self> {
        parse_size(s).map(Self)
    }
}

struct FormVisitor<F>(PhantomData<F>);

impl<F: Form> Visitor<'_> for FormVisitor<F> {
    type Value = F;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(F::EXPECTING)
    }

    fn visit_u64<E: de::Error>(self, n: u64) -> Result<F, E> {
        F::from_int(n).ok_or_else(|| E::invalid_value(de::Unexpected::Unsigned(n), &self))
    }

    fn visit_i64<E: de::Error>(self, n: i64) -> Result<F, E> {
        u64::try_from(n)
            .ok()
            .and_then(F::from_int)
            .ok_or_else(|| E::invalid_value(de::Unexpected::Signed(n), &self))
    }

    fn visit_str<E: de::Error>(self, s: &str) -> Result<F, E> {
        F::from_text(s).ok_or_else(|| E::invalid_value(de::Unexpected::Str(s), &self))
    }
}

fn form<'de, D: Deserializer<'de>, F: Form>(d: D) -> Result<F, D::Error> {
    d.deserialize_any(FormVisitor(PhantomData))
}

fn int<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    form::<D, Int>(d).map(|v| v.0)
}

fn opt_int<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    int(d).map(Some)
}

fn opt_duration<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    form::<D, Dur>(d).map(|v| Some(v.0))
}

fn size<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    form::<D, Size>(d).map(|v| v.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(text: &str) -> Result<QueueOptions, toml::de::Error> {
        toml::from_str(text)
    }

    fn map(text: &str) -> Result<MapOptions, toml::de::Error> {
        toml::from_str(text)
    }

    /// verifies: SO-6; spec: §3.4
    #[test]
    fn queue_defaults() {
        let o = queue("").unwrap();
        assert_eq!(o, QueueOptions::default());
        assert_eq!(o.max_depth, 0);
        assert!(!o.discard && !o.limit_lifo);
        assert!(o.target_delay.is_none() && o.time_limit.is_none() && o.level.is_none());
    }

    /// verifies: SO-6, SO-6a; spec: §3.4
    #[test]
    fn queue_all_keys() {
        let o = queue(
            "max_depth = 100\ndiscard = true\nlimit_lifo = true\n\
             target_delay = \"5ms\"\ntime_limit = 2\nlevel = 10\n",
        )
        .unwrap();
        assert_eq!(o.max_depth, 100);
        assert!(o.discard && o.limit_lifo);
        assert_eq!(o.target_delay, Some(Duration::from_millis(5)));
        assert_eq!(o.time_limit, Some(Duration::from_secs(2)));
        assert_eq!(o.level, Some(10));
    }

    /// A number may arrive as a string once a template has been rendered.
    ///
    /// verifies: SO-6d; spec: §3.1
    #[test]
    fn numbers_as_strings() {
        assert_eq!(queue("max_depth = \"8\"").unwrap().max_depth, 8);
        assert_eq!(queue("level = \"3\"").unwrap().level, Some(3));
        assert!(queue("max_depth = \"eight\"").is_err());
        assert!(queue("max_depth = -1").is_err());
        assert!(queue("max_depth = 4294967296").is_err());
        assert!(queue("max_depth = 1.5").is_err());
    }

    /// A key of another kind is rejected.
    ///
    /// verifies: SO-6d; spec: §3.4
    #[test]
    fn unknown_and_foreign_keys() {
        assert!(queue("max_size = 4096").is_err());
        assert!(queue("depth = 1").is_err());
        assert!(map("max_depth = 1").is_err());
        assert!(map("when_full = \"drop\"").is_err());
    }

    /// verifies: SO-6b; spec: §3.4
    #[test]
    fn map_keys() {
        let o = map("").unwrap();
        assert_eq!(o, MapOptions::default());
        assert_eq!((o.max_size, o.when_full), (0, WhenFull::Evict));

        let o = map(
            "max_size = \"16MiB\"\nwhen_full = \"fail\"\nseed_file = \"a.toml\"\n\
             snapshot = \"b.json\"\nseed = { problem = \"p\", roster = [\"x\", \"y\"] }\n",
        )
        .unwrap();
        assert_eq!(o.max_size, 16 << 20);
        assert_eq!(o.when_full, WhenFull::Fail);
        assert_eq!(o.seed_file.as_deref(), Some("a.toml"));
        assert_eq!(o.snapshot.as_deref(), Some("b.json"));
        assert_eq!(o.seed.unwrap().len(), 2);
        assert_eq!(map("max_size = 8192").unwrap().max_size, 8192);
    }

    /// spec: §3.1
    #[test]
    fn durations() {
        assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("30"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("5m"), Some(Duration::from_secs(300)));
        assert_eq!(parse_duration("1h"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_duration(" 2 s "), Some(Duration::from_secs(2)));
        for bad in ["", "s", "1d", "-1s", "1.5s", "18446744073709551615h", "１s"] {
            assert_eq!(parse_duration(bad), None, "{bad:?}");
        }
    }

    /// spec: §3.1
    #[test]
    fn sizes() {
        assert_eq!(parse_size("4096"), Some(4096));
        assert_eq!(parse_size("64KiB"), Some(64 << 10));
        assert_eq!(parse_size("16MiB"), Some(16 << 20));
        assert_eq!(parse_size("1GiB"), Some(1 << 30));
        for bad in [
            "",
            "MiB",
            "1MB",
            "1kib",
            "-1",
            "99999999999999999999",
            "17179869184GiB",
        ] {
            assert_eq!(parse_size(bad), None, "{bad:?}");
        }
    }

    /// verifies: CFG-8; spec: §1.4
    #[test]
    fn schemas_list_every_key() {
        let schema = serde_json::to_value(schemars::schema_for!(QueueOptions)).unwrap();
        let props = schema["properties"].as_object().unwrap();
        for key in [
            "max_depth",
            "discard",
            "limit_lifo",
            "target_delay",
            "time_limit",
            "level",
        ] {
            assert!(props.contains_key(key), "{key}");
        }
        assert_eq!(
            schema["additionalProperties"],
            serde_json::Value::Bool(false)
        );

        let schema = serde_json::to_value(schemars::schema_for!(MapOptions)).unwrap();
        let props = schema["properties"].as_object().unwrap();
        for key in ["max_size", "when_full", "seed", "seed_file", "snapshot"] {
            assert!(props.contains_key(key), "{key}");
        }
    }
}
