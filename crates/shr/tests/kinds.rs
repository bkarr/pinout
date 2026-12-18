//! The kind registry and the checks that work across kinds, against real
//! `/dev/shm`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::time::Duration;

use shr::testing::{ShmGuard, unique_name};
use shr::{
    ErrorKind, KINDS, Map, MapKind, MapOptions, Mode, ObjectKind, Queue, QueueKind, QueueOptions,
    RecvBuf, Status, WhenFull, kind_by_name, kind_of, name_exists, shm_path,
};

fn table(text: &str) -> toml::Value {
    toml::Value::Table(toml::from_str(text).unwrap())
}

/// All kinds share one namespace. Whether a name is free is a question
/// about the file; whether it is a queue or a map is a question for the
/// kind.
///
/// verifies: SO-2, SO-2b; spec: §1.5
#[test]
fn existence_across_kinds() {
    let q = ShmGuard::new();
    let m = ShmGuard::new();
    let free = ShmGuard::new();
    QueueKind::create(q.name(), &QueueOptions::default()).unwrap();
    MapKind::create(m.name(), &MapOptions::default()).unwrap();

    assert!(name_exists(q.name()) && name_exists(m.name()));
    assert!(!name_exists(free.name()));

    assert!(QueueKind::exists(q.name()));
    assert!(!MapKind::exists(q.name()));
    assert!(MapKind::exists(m.name()));
    assert!(!QueueKind::exists(m.name()));
    assert!(!QueueKind::exists(free.name()) && !MapKind::exists(free.name()));

    assert_eq!(kind_of(q.name()).unwrap().kind(), "queue");
    assert_eq!(kind_of(m.name()).unwrap().kind(), "map");
    assert!(kind_of(free.name()).is_none());

    // a taken name is taken for every kind
    assert!(
        MapKind::create(q.name(), &MapOptions::default())
            .unwrap_err()
            .is_already_exists()
    );
    assert!(
        QueueKind::create(m.name(), &QueueOptions::default())
            .unwrap_err()
            .is_already_exists()
    );
    assert!(QueueKind::exists(q.name()) && MapKind::exists(m.name()));

    // opening as the other kind says so, and harms nothing
    let e = Queue::open(m.name(), Mode::Read).unwrap_err();
    assert_eq!((e.status, e.kind()), (Status::State, ErrorKind::WrongKind));
    let e = Map::open(q.name()).unwrap_err();
    assert_eq!((e.status, e.kind()), (Status::State, ErrorKind::WrongKind));
    assert_eq!(
        QueueKind::destroy(m.name()).unwrap_err().kind(),
        ErrorKind::WrongKind
    );
    assert_eq!(
        MapKind::destroy(q.name()).unwrap_err().kind(),
        ErrorKind::WrongKind
    );
    assert_eq!(
        QueueKind::metrics(m.name()).unwrap_err().kind(),
        ErrorKind::WrongKind
    );
    assert!(name_exists(q.name()) && name_exists(m.name()));
}

/// A file that is no libshr object still occupies its name.
///
/// verifies: SO-2b; spec: §1.5
#[test]
fn foreign_file_occupies_the_name() {
    let guard = ShmGuard::new();
    let path = shm_path(guard.name()).unwrap();

    for contents in [&b""[..], &b"not a libshr object"[..], &[0u8; 8192][..]] {
        std::fs::write(&path, contents).unwrap();
        assert!(name_exists(guard.name()));
        assert!(!QueueKind::exists(guard.name()));
        assert!(!MapKind::exists(guard.name()));
        assert!(kind_of(guard.name()).is_none());
        for kind in KINDS {
            let opts = kind.parse_options(table("")).unwrap();
            let e = kind.create(guard.name(), &*opts).unwrap_err();
            assert!(e.is_already_exists(), "{}: {e}", kind.kind());
            assert!(kind.destroy(guard.name()).is_err());
            assert!(kind.metrics(guard.name()).is_err());
        }
        assert_eq!(
            std::fs::read(&path).unwrap(),
            contents,
            "the file is untouched"
        );
    }
    // the guard removes the plain file
    drop(guard);
    assert!(!path.exists());
}

/// Every kind in the registry goes through the same life cycle with the
/// same calls.
///
/// verifies: SO-1, SO-1b, SO-4, SO-4a; spec: §1.4
#[test]
fn every_kind_same_life_cycle() {
    for kind in KINDS {
        let guard = ShmGuard::new();
        let name = guard.name();
        let opts = kind.parse_options(table("")).unwrap();
        assert!(kind.validate(&*opts).is_empty());

        assert!(!kind.exists(name));
        assert!(
            kind.destroy(name).unwrap_err().is_not_found(),
            "{}",
            kind.kind()
        );
        assert!(kind.metrics(name).unwrap_err().is_not_found());

        kind.create(name, &*opts).unwrap();
        assert!(kind.exists(name));
        assert!(name_exists(name));
        assert_eq!(kind_of(name).unwrap().kind(), kind.kind());
        assert!(kind.create(name, &*opts).unwrap_err().is_already_exists());
        assert_eq!(kind.metrics(name).unwrap().count, 0);

        // every other kind sees the name as not its own
        for other in KINDS.iter().filter(|k| k.kind() != kind.kind()) {
            assert!(!other.exists(name));
            assert!(
                other
                    .create(name, &*other.parse_options(table("")).unwrap())
                    .is_err()
            );
        }

        shr::destroy(kind.kind(), name).unwrap();
        assert!(!kind.exists(name));
        assert!(!name_exists(name));
        assert!(kind.destroy(name).unwrap_err().is_not_found());
    }
}

/// Creating a queue applies its options.
///
/// verifies: SO-6, SO-6a; spec: §3.4
#[test]
fn queue_kind_applies_options() {
    let guard = ShmGuard::new();
    let queue = kind_by_name("queue").unwrap();
    let opts = queue
        .parse_options(table(
            "max_depth = 2\ndiscard = true\nlimit_lifo = true\nlevel = 1\ntime_limit = \"1h\"\n",
        ))
        .unwrap();
    assert!(queue.validate(&*opts).is_empty());
    queue.create(guard.name(), &*opts).unwrap();

    let q = Queue::open(guard.name(), Mode::ReadWrite).unwrap();
    assert!(q.discard());
    assert!(q.limit_lifo());
    q.add(b"1").unwrap();
    q.add(b"2").unwrap();
    assert!(q.add(b"3").unwrap_err().is_full());

    let m = queue.metrics(guard.name()).unwrap();
    assert_eq!(m.count, 2);
    assert!(m.idle.unwrap() <= Duration::from_secs(2));
    #[cfg(libshr_q_head)]
    assert!(m.head_age.is_some());
    assert_eq!(m.size, None, "a size is reported for maps only");

    // defaults leave the settings off; a target delay turns discard on
    let plain = ShmGuard::new();
    QueueKind::create(plain.name(), &QueueOptions::default()).unwrap();
    let q = Queue::open(plain.name(), Mode::Immutable).unwrap();
    assert!(!q.discard() && !q.limit_lifo());
    let codel = ShmGuard::new();
    let opts = QueueOptions {
        target_delay: Some(Duration::from_millis(5)),
        ..Default::default()
    };
    QueueKind::create(codel.name(), &opts).unwrap();
    assert!(
        Queue::open(codel.name(), Mode::Immutable)
            .unwrap()
            .discard()
    );
}

/// Creating a map applies its options.
///
/// verifies: SO-6b, BB-8; spec: §3.4
#[test]
fn map_kind_applies_options() {
    let guard = ShmGuard::new();
    let map = kind_by_name("map").unwrap();
    let opts = map
        .parse_options(table("max_size = \"256KiB\"\nwhen_full = \"fail\"\n"))
        .unwrap();
    assert!(map.validate(&*opts).is_empty());
    map.create(guard.name(), &*opts).unwrap();

    let m = Map::open(guard.name()).unwrap();
    #[cfg(libshr_when_full)]
    assert_eq!(m.when_full(), WhenFull::Fail);
    m.put(b"a", b"1").unwrap();
    m.put(b"b", b"2").unwrap();
    assert_eq!(map.metrics(guard.name()).unwrap().count, 2);

    // a size libshr will not take is caught by validation, and refused by
    // create if validation is skipped
    let bad = MapOptions {
        max_size: 5000,
        when_full: WhenFull::Evict,
        ..Default::default()
    };
    assert_eq!(MapKind::validate(&bad).len(), 1);
    let unused = unique_name();
    assert_eq!(
        MapKind::create(&unused, &bad).unwrap_err().kind(),
        ErrorKind::InvalidArgument
    );
    assert!(!name_exists(&unused));
}

/// The guard destroys what a test leaves behind, of either kind, and is
/// harmless when there is nothing.
///
/// verifies: NF-7; spec: §16
#[test]
fn guard_cleans_up() {
    let names: Vec<String> = {
        let q = ShmGuard::new();
        let m = ShmGuard::new();
        let nothing = ShmGuard::new();
        let _open = Queue::create(q.name(), 0, Mode::ReadWrite).unwrap();
        Map::create(m.name(), 0).unwrap().put(b"k", b"v").unwrap();
        assert!(q.exists() && m.exists() && !nothing.exists());
        vec![
            q.name().to_owned(),
            m.name().to_owned(),
            nothing.name().to_owned(),
        ]
    };
    for name in &names {
        assert!(!name_exists(name), "{name}");
    }
    assert_ne!(unique_name(), unique_name());
    assert!(unique_name().starts_with(&format!("pinout_test_{}_", std::process::id())));
}

/// An object made through the registry is used through the concrete type.
///
/// verifies: SO-1b; spec: §1.4
#[test]
fn registry_and_handles_interoperate() {
    let guard = ShmGuard::new();
    QueueKind::create(
        guard.name(),
        &QueueOptions {
            max_depth: 8,
            ..Default::default()
        },
    )
    .unwrap();
    let q = Queue::open(guard.name(), Mode::ReadWrite).unwrap();
    q.add(b"x").unwrap();
    assert_eq!(QueueKind::metrics(guard.name()).unwrap().count, 1);
    let mut buf = RecvBuf::new();
    assert_eq!(q.remove(&mut buf).unwrap().unwrap().bytes(), b"x");
    drop(q);
    QueueKind::destroy(guard.name()).unwrap();
    assert!(!guard.exists());
}

/// verifies: I-3; spec: §12.3
///
/// libshr has no call for a map's size: `shr` reports the shared memory
/// the map occupies, the length of its file, which grows with the map.
#[test]
fn a_map_reports_its_entry_count_and_the_memory_it_occupies() {
    let guard = ShmGuard::new();
    let map = Map::create(guard.name(), 0).unwrap();
    let empty = map.metrics();
    assert_eq!(empty.count, 0);
    let before = empty.size.unwrap();
    assert!(before > 0 && before % 4096 == 0, "{before}");
    let value = vec![b'x'; 4096];
    for i in 0..64u32 {
        map.put(format!("key{i}").as_bytes(), &value).unwrap();
    }
    let full = MapKind::metrics(guard.name()).unwrap();
    assert_eq!(full.count, 64);
    let after = full.size.unwrap();
    assert!(after >= before + 64 * 4096, "{before} -> {after}");
    assert_eq!(after % 4096, 0);
    assert_eq!((full.idle, full.head_age), (None, None));
}
