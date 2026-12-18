//! Object kinds: the one trait a kind implements, its object-safe twin,
//! the registry, and the checks that work across kinds.

use core::any::Any;
use core::fmt;
use core::marker::PhantomData;
use std::path::PathBuf;
use std::time::Duration;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::DeserializeOwned;

use crate::error::{Op, ShrError, Status};
use crate::map::Map;
use crate::options::{MapOptions, OptionError, QueueOptions};
use crate::queue::Queue;
use crate::types::Mode;

/// Where libshr keeps every object, whatever its kind.
pub const SHM_DIR: &str = "/dev/shm";

/// The longest object name: one file-name component.
pub const NAME_MAX: usize = 255;

/// A sample of an object's state (I-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Metrics {
    /// Queue depth, or the number of map entries.
    pub count: i64,
    /// Queues: time since an item was last added, in whole seconds. `None`
    /// for a queue never added to, and for other kinds.
    pub idle: Option<Duration>,
    /// Queues: age of the item at the front. `None` for an empty queue,
    /// for other kinds, and when libshr cannot report it.
    pub head_age: Option<Duration>,
    /// Maps: the shared memory the map occupies, in bytes: the length of
    /// its file in `/dev/shm`. libshr 0.20.0 has no call that reports a
    /// map's size or the bytes in use. `None` for other kinds.
    pub size: Option<u64>,
}

/// Everything a kind of shared object must provide (SO-1b).
///
/// Adding a kind is one implementation of this trait and one line in
/// [`KINDS`].
pub trait ObjectKind: 'static {
    /// The kind's name in configuration: `"queue"`, `"map"`.
    const KIND: &'static str;

    /// The kind's creation options.
    type Options: DeserializeOwned + JsonSchema + Clone + PartialEq + fmt::Debug + Send + Sync;

    /// Checks option values that parsing alone cannot (ranges, SO-6d).
    /// Empty means valid.
    fn validate(opts: &Self::Options) -> Vec<OptionError>;

    /// Creates the object and leaves it closed.
    ///
    /// # Errors
    ///
    /// libshr's status; [`ShrError::is_already_exists`] if the name is
    /// taken by an object of any kind.
    fn create(name: &str, opts: &Self::Options) -> Result<(), ShrError>;

    /// True if `name` exists *and* is an object of this kind.
    fn exists(name: &str) -> bool;

    /// Destroys the object.
    ///
    /// # Errors
    ///
    /// libshr's status; [`ShrError::is_not_found`] if there is none.
    fn destroy(name: &str) -> Result<(), ShrError>;

    /// Samples the object through a handle that cannot change it.
    ///
    /// # Errors
    ///
    /// libshr's status from opening the object.
    fn metrics(name: &str) -> Result<Metrics, ShrError>;
}

/// Options of some kind, with the kind erased.
///
/// Implemented for every type that can be an [`ObjectKind::Options`].
pub trait AnyOptions: Any + fmt::Debug + Send + Sync {
    /// The options as [`Any`], for downcasting to the concrete type.
    fn as_any(&self) -> &dyn Any;
    /// True if `other` is the same type and equal.
    fn dyn_eq(&self, other: &dyn AnyOptions) -> bool;
    /// A boxed copy.
    fn dyn_clone(&self) -> Box<dyn AnyOptions>;
}

impl<T: Any + fmt::Debug + Send + Sync + PartialEq + Clone> AnyOptions for T {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn dyn_eq(&self, other: &dyn AnyOptions) -> bool {
        other
            .as_any()
            .downcast_ref::<T>()
            .is_some_and(|o| self == o)
    }

    fn dyn_clone(&self) -> Box<dyn AnyOptions> {
        Box::new(self.clone())
    }
}

impl PartialEq for dyn AnyOptions {
    fn eq(&self, other: &Self) -> bool {
        self.dyn_eq(other)
    }
}

// `Box<dyn AnyOptions>` deliberately has no `Clone` impl (use
// [`AnyOptions::dyn_clone`]): with one, the box itself would satisfy the
// blanket impl above, and `boxed.dyn_eq(..)` would compare boxes instead of
// the options inside them.

/// The object-safe form of [`ObjectKind`], for choosing a kind by name at
/// run time. Implemented for every kind by [`Erased`].
pub trait DynKind: Send + Sync + fmt::Debug {
    /// The kind's name ([`ObjectKind::KIND`]).
    fn kind(&self) -> &'static str;

    /// Parses the kind's options from the kind-specific keys of an
    /// `[objects.<name>]` table. A key the kind does not have is an error
    /// (SO-6d).
    ///
    /// # Errors
    ///
    /// An [`OptionError`] describing the first problem.
    fn parse_options(&self, value: toml::Value) -> Result<Box<dyn AnyOptions>, OptionError>;

    /// [`ObjectKind::validate`]. Options of another kind are reported as
    /// an error.
    fn validate(&self, opts: &dyn AnyOptions) -> Vec<OptionError>;

    /// The JSON schema of the kind's options.
    fn options_schema(&self, generator: &mut SchemaGenerator) -> Schema;

    /// [`ObjectKind::create`].
    ///
    /// # Errors
    ///
    /// As [`ObjectKind::create`]; `SH_ERR_ARG` if `opts` are options of
    /// another kind.
    fn create(&self, name: &str, opts: &dyn AnyOptions) -> Result<(), ShrError>;

    /// [`ObjectKind::exists`].
    fn exists(&self, name: &str) -> bool;

    /// [`ObjectKind::destroy`].
    ///
    /// # Errors
    ///
    /// As [`ObjectKind::destroy`].
    fn destroy(&self, name: &str) -> Result<(), ShrError>;

    /// [`ObjectKind::metrics`].
    ///
    /// # Errors
    ///
    /// As [`ObjectKind::metrics`].
    fn metrics(&self, name: &str) -> Result<Metrics, ShrError>;
}

/// Turns an [`ObjectKind`] into a [`DynKind`] value.
pub struct Erased<K>(PhantomData<fn() -> K>);

impl<K> Erased<K> {
    /// The value to list in [`KINDS`].
    pub const NEW: Self = Self(PhantomData);
}

impl<K: ObjectKind> fmt::Debug for Erased<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Kind({})", K::KIND)
    }
}

impl<K: ObjectKind> DynKind for Erased<K> {
    fn kind(&self) -> &'static str {
        K::KIND
    }

    fn parse_options(&self, value: toml::Value) -> Result<Box<dyn AnyOptions>, OptionError> {
        let opts: K::Options = value.try_into().map_err(|e: toml::de::Error| OptionError {
            key: None,
            message: e.message().to_owned(),
        })?;
        Ok(Box::new(opts))
    }

    fn validate(&self, opts: &dyn AnyOptions) -> Vec<OptionError> {
        match opts.as_any().downcast_ref::<K::Options>() {
            Some(opts) => K::validate(opts),
            None => vec![OptionError {
                key: None,
                message: format!("options are not those of a {}", K::KIND),
            }],
        }
    }

    fn options_schema(&self, generator: &mut SchemaGenerator) -> Schema {
        generator.subschema_for::<K::Options>()
    }

    fn create(&self, name: &str, opts: &dyn AnyOptions) -> Result<(), ShrError> {
        let opts = opts
            .as_any()
            .downcast_ref::<K::Options>()
            .ok_or_else(|| ShrError::new(Op::Create, name, Status::Arg))?;
        K::create(name, opts)
    }

    fn exists(&self, name: &str) -> bool {
        K::exists(name)
    }

    fn destroy(&self, name: &str) -> Result<(), ShrError> {
        K::destroy(name)
    }

    fn metrics(&self, name: &str) -> Result<Metrics, ShrError> {
        K::metrics(name)
    }
}

/// Every kind this build knows, in a fixed order.
pub static KINDS: &[&dyn DynKind] = &[&Erased::<QueueKind>::NEW, &Erased::<MapKind>::NEW];

/// The kind called `kind` in configuration.
#[must_use]
pub fn kind_by_name(kind: &str) -> Option<&'static dyn DynKind> {
    KINDS.iter().copied().find(|k| k.kind() == kind)
}

/// True if `name` can name an object: one non-empty file-name component
/// of at most [`NAME_MAX`] bytes, with no `/` and no NUL, and not `.` or
/// `..`.
#[must_use]
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX
        && name != "."
        && name != ".."
        && !name.bytes().any(|b| b == b'/' || b == 0)
}

/// The file behind an object name, if the name is valid.
#[must_use]
pub fn shm_path(name: &str) -> Option<PathBuf> {
    is_valid_name(name).then(|| PathBuf::from(SHM_DIR).join(name))
}

/// The kind-agnostic existence check (SO-2b): true if *anything* called
/// `name` exists in `/dev/shm`, whether or not it is a libshr object.
///
/// All kinds share that one namespace, so this, not
/// [`ObjectKind::exists`], decides whether a name is free.
#[must_use]
pub fn name_exists(name: &str) -> bool {
    shm_path(name).is_some_and(|p| p.symlink_metadata().is_ok())
}

/// The kind of the object called `name`: `None` if there is no such name
/// or it is not an object of a known kind.
#[must_use]
pub fn kind_of(name: &str) -> Option<&'static dyn DynKind> {
    if !is_valid_name(name) {
        return None;
    }
    KINDS.iter().copied().find(|k| k.exists(name))
}

/// Destroys the object `name` of kind `kind`.
///
/// # Errors
///
/// `SH_ERR_NOSUPPORT` for an unknown kind; otherwise as
/// [`ObjectKind::destroy`].
pub fn destroy(kind: &str, name: &str) -> Result<(), ShrError> {
    kind_by_name(kind)
        .ok_or_else(|| ShrError::new(Op::Destroy, name, Status::NoSupport))?
        .destroy(name)
}

// ---- queue ----------------------------------------------------------------

/// The queue kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueKind;

/// libshr's limit on `max_depth` (`SEM_VALUE_MAX`).
const MAX_DEPTH: u32 = i32::MAX.unsigned_abs();

impl ObjectKind for QueueKind {
    const KIND: &'static str = "queue";
    type Options = QueueOptions;

    fn validate(opts: &QueueOptions) -> Vec<OptionError> {
        let mut errors = Vec::new();
        if opts.max_depth > MAX_DEPTH {
            errors.push(OptionError::for_key(
                "max_depth",
                format!("must be at most {MAX_DEPTH}"),
            ));
        }
        match opts.level {
            Some(0) => errors.push(OptionError::for_key("level", "must be at least 1")),
            Some(n) if n > MAX_DEPTH => {
                errors.push(OptionError::for_key(
                    "level",
                    format!("must be at most {MAX_DEPTH}"),
                ));
            }
            _ => {}
        }
        for (key, value) in [
            ("target_delay", opts.target_delay),
            ("time_limit", opts.time_limit),
        ] {
            if value.is_some_and(|d| d.is_zero()) {
                errors.push(OptionError::for_key(key, "must be greater than 0"));
            }
        }
        errors
    }

    fn create(name: &str, opts: &QueueOptions) -> Result<(), ShrError> {
        let queue = Queue::create(name, opts.max_depth, Mode::ReadWrite)?;
        let settings = || -> Result<(), ShrError> {
            if opts.limit_lifo {
                queue.set_limit_lifo(true)?;
            }
            if let Some(level) = opts.level {
                queue.set_level(level)?;
            }
            if let Some(limit) = opts.time_limit {
                queue.set_time_limit(limit)?;
            }
            if let Some(delay) = opts.target_delay {
                // libshr turns discard on with the target delay.
                queue.set_target_delay(delay)?;
            }
            if opts.discard {
                queue.set_discard(true)?;
            }
            Ok(())
        };
        match settings() {
            Ok(()) => Ok(()),
            Err(e) => {
                // Leave nothing half-configured behind; report the setting
                // that failed, not the cleanup.
                let _ = queue.destroy();
                Err(e)
            }
        }
    }

    fn exists(name: &str) -> bool {
        is_valid_name(name) && Queue::is_valid(name)
    }

    fn destroy(name: &str) -> Result<(), ShrError> {
        Queue::open(name, Mode::Immutable)
            .map_err(|e| ShrError {
                op: Op::Destroy,
                ..e
            })?
            .destroy()
    }

    fn metrics(name: &str) -> Result<Metrics, ShrError> {
        let queue = Queue::open(name, Mode::Immutable).map_err(|e| ShrError {
            op: Op::Metrics,
            ..e
        })?;
        Ok(queue.metrics())
    }
}

// ---- map ------------------------------------------------------------------

/// The map kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapKind;

/// libshr requires a map's size limit to be a multiple of this.
const MAP_SIZE_UNIT: u64 = 4096;

impl ObjectKind for MapKind {
    const KIND: &'static str = "map";
    type Options = MapOptions;

    fn validate(opts: &MapOptions) -> Vec<OptionError> {
        let mut errors = Vec::new();
        if opts.max_size % MAP_SIZE_UNIT != 0 {
            errors.push(OptionError::for_key(
                "max_size",
                format!("must be 0 or a multiple of {MAP_SIZE_UNIT} bytes"),
            ));
        }
        if usize::try_from(opts.max_size).is_err() {
            errors.push(OptionError::for_key(
                "max_size",
                "is too large for this platform",
            ));
        }
        #[cfg(not(libshr_when_full))]
        if opts.when_full == crate::map::WhenFull::Fail {
            errors.push(OptionError::for_key(
                "when_full",
                "\"fail\" needs a libshr that provides shr_map_create_mode",
            ));
        }
        errors
    }

    fn create(name: &str, opts: &MapOptions) -> Result<(), ShrError> {
        let max_size = usize::try_from(opts.max_size)
            .map_err(|_| ShrError::new(Op::Create, name, Status::Arg))?;
        Map::create_with(name, max_size, opts.when_full).map(drop)
    }

    fn exists(name: &str) -> bool {
        is_valid_name(name) && Map::is_valid(name)
    }

    fn destroy(name: &str) -> Result<(), ShrError> {
        Map::open(name)
            .map_err(|e| ShrError {
                op: Op::Destroy,
                ..e
            })?
            .destroy()
    }

    fn metrics(name: &str) -> Result<Metrics, ShrError> {
        #[cfg(libshr_ro_open)]
        let map = Map::open_read_only(name);
        #[cfg(not(libshr_ro_open))]
        let map = Map::open(name);
        Ok(map
            .map_err(|e| ShrError {
                op: Op::Metrics,
                ..e
            })?
            .metrics())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// verifies: SO-1, SO-1b; spec: §1.4
    #[test]
    fn registry_lists_each_kind_once() {
        let names: Vec<_> = KINDS.iter().map(|k| k.kind()).collect();
        assert_eq!(names, ["queue", "map"]);
        assert_eq!(kind_by_name("queue").unwrap().kind(), "queue");
        assert_eq!(kind_by_name("map").unwrap().kind(), "map");
        assert!(kind_by_name("skiplist").is_none());
        assert_eq!(format!("{:?}", KINDS[0]), "Kind(queue)");
    }

    /// spec: §5.2
    #[test]
    fn names() {
        assert!(is_valid_name("orders_1234"));
        assert!(is_valid_name(&"n".repeat(NAME_MAX)));
        for bad in ["", ".", "..", "a/b", "/a", "a\0b"] {
            assert!(!is_valid_name(bad), "{bad:?}");
            assert!(!name_exists(bad));
            assert!(kind_of(bad).is_none());
        }
        assert!(!is_valid_name(&"n".repeat(NAME_MAX + 1)));
        assert_eq!(shm_path("x").unwrap(), PathBuf::from("/dev/shm/x"));
    }

    /// verifies: SO-6d; spec: §5.2
    #[test]
    fn queue_ranges() {
        assert!(QueueKind::validate(&QueueOptions::default()).is_empty());
        let bad = QueueOptions {
            max_depth: u32::MAX,
            level: Some(0),
            target_delay: Some(Duration::ZERO),
            time_limit: Some(Duration::ZERO),
            ..QueueOptions::default()
        };
        let keys: Vec<_> = QueueKind::validate(&bad)
            .into_iter()
            .map(|e| e.key.unwrap())
            .collect();
        assert_eq!(keys, ["max_depth", "level", "target_delay", "time_limit"]);
        let big = QueueOptions {
            level: Some(u32::MAX),
            ..QueueOptions::default()
        };
        assert_eq!(QueueKind::validate(&big).len(), 1);
    }

    /// verifies: SO-6b, SO-6d; spec: §5.2
    #[test]
    fn map_ranges() {
        assert!(MapKind::validate(&MapOptions::default()).is_empty());
        let ok = MapOptions {
            max_size: 1 << 20,
            ..MapOptions::default()
        };
        assert!(MapKind::validate(&ok).is_empty());
        let bad = MapOptions {
            max_size: 1000,
            ..MapOptions::default()
        };
        let errors = MapKind::validate(&bad);
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].to_string(),
            "max_size: must be 0 or a multiple of 4096 bytes"
        );
    }

    /// verifies: SO-6d, C-7d; spec: §1.4
    #[test]
    fn erased_options() {
        let queue = kind_by_name("queue").unwrap();
        let map = kind_by_name("map").unwrap();
        let table = |s: &str| toml::Value::Table(toml::from_str(s).unwrap());

        let a = queue.parse_options(table("max_depth = 4")).unwrap();
        let b = queue.parse_options(table("max_depth = \"4\"")).unwrap();
        let c = queue.parse_options(table("max_depth = 5")).unwrap();
        let m = map.parse_options(table("")).unwrap();
        assert!(a.dyn_eq(&*b));
        assert!(!a.dyn_eq(&*c));
        assert!(!a.dyn_eq(&*m));
        assert!(*a == *a.dyn_clone());
        assert!(a.dyn_clone().dyn_eq(&*b));
        assert_eq!(
            a.as_any().downcast_ref::<QueueOptions>().unwrap().max_depth,
            4
        );

        // a key of another kind
        let e = queue.parse_options(table("max_size = 4096")).unwrap_err();
        assert!(e.to_string().contains("max_size"), "{e}");
        let e = map.parse_options(table("level = 1")).unwrap_err();
        assert!(e.to_string().contains("level"), "{e}");

        // options of the wrong kind
        assert!(queue.validate(&*a).is_empty());
        assert_eq!(queue.validate(&*m).len(), 1);
        let e = queue.create("pinout_test_never_created", &*m).unwrap_err();
        assert_eq!(e.status, Status::Arg);
        assert!(!name_exists("pinout_test_never_created"));
    }

    /// verifies: CFG-8; spec: §1.4
    #[test]
    fn schemas_from_registry() {
        let mut generator = SchemaGenerator::default();
        for kind in KINDS {
            let schema = serde_json::to_value(kind.options_schema(&mut generator)).unwrap();
            assert!(schema.is_object());
        }
        let defs = serde_json::to_value(generator.definitions()).unwrap();
        assert!(defs.get("QueueOptions").is_some());
        assert!(defs.get("MapOptions").is_some());
    }

    /// verifies: SO-4a; spec: §5.3
    #[test]
    fn unknown_kind_cannot_be_destroyed() {
        let e = destroy("skiplist", "pinout_test_none").unwrap_err();
        assert_eq!(e.status, Status::NoSupport);
    }
}
