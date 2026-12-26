//! Shared object kinds, their options and their names (spec §3.4, §5.1,
//! §5.2). The core does not link libshr: it knows kinds only as data.

use std::time::Duration;

use crate::model::WhenFull;

/// A shared object kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    /// A queue.
    Queue,
    /// A shared map.
    Map,
    /// A skiplist (SO-6c, P3).
    Skiplist,
}

/// One row of the kind table.
#[derive(Debug, Clone, Copy)]
pub struct KindInfo {
    /// The kind.
    pub kind: ObjectKind,
    /// Its config spelling.
    pub name: &'static str,
    /// False for kinds this build cannot create yet.
    pub available: bool,
    /// The kind-specific option keys of `[objects.<name>]` (SO-6d).
    pub option_keys: &'static [&'static str],
}

/// Every kind. Adding a kind is one entry here (plus its options reader in
/// `validate`, if it has options).
pub static KINDS: &[KindInfo] = &[
    KindInfo {
        kind: ObjectKind::Queue,
        name: "queue",
        available: true,
        option_keys: &[
            "max_depth",
            "discard",
            "limit_lifo",
            "target_delay",
            "time_limit",
            "level",
        ],
    },
    KindInfo {
        kind: ObjectKind::Map,
        name: "map",
        available: true,
        option_keys: &["max_size", "seed", "seed_file", "snapshot", "when_full"],
    },
    KindInfo {
        kind: ObjectKind::Skiplist,
        name: "skiplist",
        available: false,
        option_keys: &[],
    },
];

impl ObjectKind {
    /// The table row of this kind.
    #[must_use]
    pub fn info(self) -> &'static KindInfo {
        const FALLBACK: KindInfo = KindInfo {
            kind: ObjectKind::Queue,
            name: "queue",
            available: true,
            option_keys: &[],
        };
        KINDS.iter().find(|k| k.kind == self).unwrap_or(&FALLBACK)
    }

    /// The config spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.info().name
    }

    /// The kind with this config spelling.
    #[must_use]
    pub fn by_name(name: &str) -> Option<Self> {
        KINDS.iter().find(|k| k.name == name).map(|k| k.kind)
    }

    /// The kind an option key belongs to, if it is kind-specific.
    #[must_use]
    pub fn of_option(key: &str) -> Option<Self> {
        KINDS
            .iter()
            .find(|k| k.option_keys.contains(&key))
            .map(|k| k.kind)
    }
}

/// Validated queue options (SO-6, SO-6a).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueueOptions {
    /// Maximum depth; 0 = unlimited.
    pub max_depth: u32,
    /// Drop front items that exceeded `time_limit` or that the delay
    /// algorithm selected (not: drop when full).
    pub discard: bool,
    /// Adaptive LIFO.
    pub limit_lifo: bool,
    /// CoDel-style delay target.
    pub target_delay: Option<Duration>,
    /// Item age at which a time-limit event fires.
    pub time_limit: Option<Duration>,
    /// Depth at which a level event fires.
    pub level: Option<u32>,
}

/// libshr sizes a map in whole pages: a size limit is 0 or a multiple of
/// this many bytes (SO-6b).
pub const MAP_SIZE_UNIT: u64 = 4096;

/// Validated map options (SO-6b, BB-8).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MapOptions {
    /// Maximum size in bytes; 0 = unlimited.
    pub max_size: u64,
    /// Behaviour when full.
    pub when_full: WhenFull,
}

/// Validated options of any kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectOptions {
    /// Queue options.
    Queue(QueueOptions),
    /// Map options.
    Map(MapOptions),
    /// A kind without options.
    None,
}

/// Prefix reserved for pinout's own objects (spec §5.2).
pub const RESERVED_PREFIX: &str = "pinout_";
/// Prefix of main control queues, by which `list` finds instances.
pub const CONTROL_PREFIX: &str = "pinout_ctl_";

/// Physical name of the main control queue (spec §5.1).
#[must_use]
pub fn control_queue_name(app_id: &str, pid: u32) -> String {
    format!("pinout_ctl_{app_id}_{pid}")
}

/// Physical name of a group's control queue (I-6).
#[must_use]
pub fn group_control_queue_name(app_id: &str, pid: u32, group: &str) -> String {
    format!("pinout_gctl_{app_id}_{pid}_{group}")
}

/// Physical name of a run-time object (SO-5).
#[must_use]
pub fn runtime_object_name(app_id: &str, pid: u32, seq: u64) -> String {
    format!("pinout_rt_{app_id}_{pid}_{seq}")
}

/// Physical name of a CLI reply queue (spec §8.3).
#[must_use]
pub fn reply_queue_name(app_id: &str, cli_pid: u32, seq: u64) -> String {
    format!("pinout_reply_{app_id}_{cli_pid}_{seq}")
}

/// Splits the name of a reply queue into application id and the pid of the
/// command that made it. The id may contain `_`: both numbers are matched
/// at the end.
#[must_use]
pub fn split_reply_queue_name(name: &str) -> Option<(&str, u32)> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (rest, seq) = name.strip_prefix("pinout_reply_")?.rsplit_once('_')?;
    let (id, pid) = rest.rsplit_once('_')?;
    if id.is_empty() || !digits(pid) || !digits(seq) {
        return None;
    }
    Some((id, pid.parse().ok()?))
}

/// Splits a control queue name into application id and pid. The id may
/// contain `_`, so the pid is matched at the end.
#[must_use]
pub fn split_control_queue_name(name: &str) -> Option<(&str, u32)> {
    let rest = name.strip_prefix(CONTROL_PREFIX)?;
    let (id, pid) = rest.rsplit_once('_')?;
    if id.is_empty() || pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((id, pid.parse().ok()?))
}

/// Why a physical name is not usable.
#[must_use]
pub fn physical_name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("is empty")
    } else if name.len() > 255 {
        Some("is longer than 255 bytes")
    } else if name.starts_with('.') {
        Some("starts with `.`")
    } else if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        Some("has characters other than letters, digits, `_`, `-` and `.`")
    } else if name.starts_with(RESERVED_PREFIX) {
        Some("starts with the reserved prefix `pinout_`")
    } else {
        None
    }
}

/// True if `id` is a valid application id (CFG-4a).
#[must_use]
pub fn is_app_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}
