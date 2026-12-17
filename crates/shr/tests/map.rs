//! Maps against real `/dev/shm`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

#[cfg(libshr_key_scan)]
use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;
#[cfg(libshr_notify)]
use std::time::{Duration, Instant};

use shr::testing::ShmGuard;
use shr::{ErrorKind, Map, MapError, RecvBuf, Status, Token, Type, WhenFull, name_exists};

#[cfg(libshr_notify)]
const SHORT: Duration = Duration::from_millis(60);
#[cfg(libshr_notify)]
const LONG: Duration = Duration::from_secs(10);

fn map() -> (ShmGuard, Map) {
    let guard = ShmGuard::new();
    let m = Map::create(guard.name(), 0).unwrap();
    (guard, m)
}

fn get(m: &Map, key: &[u8]) -> Option<(Token, Vec<u8>)> {
    let mut buf = RecvBuf::new();
    m.get(key, &mut buf)
        .unwrap()
        .map(|e| (e.token, e.value.bytes().to_vec()))
}

fn status(e: MapError) -> Status {
    match e {
        MapError::Shr(e) => e.status,
        other => panic!("expected a libshr status, got {other:?}"),
    }
}

/// verifies: SO-1, SO-6b, BB-3; spec: §11.3
#[test]
fn add_get_put_remove() {
    let (guard, m) = map();
    assert_eq!(m.name(), guard.name());
    assert_eq!(m.count(), 0);
    assert!(!m.is_read_only());
    assert_eq!(m.when_full(), WhenFull::Evict);
    assert_eq!(get(&m, b"color"), None);

    let t1 = m.add(b"color", b"green").unwrap();
    assert_eq!(m.count(), 1);
    let mut buf = RecvBuf::new();
    let entry = m.get(b"color", &mut buf).unwrap().unwrap();
    assert_eq!(entry.token, t1);
    assert_eq!(entry.value.ty, Type::Obj);
    assert_eq!(entry.value.bytes(), b"green");
    assert!(entry.value.timestamp.is_none());
    assert!(!entry.value.is_vector());

    // put replaces whatever is there, and adds what is not
    let t2 = m.put(b"color", b"blue").unwrap();
    assert_ne!(t2, t1);
    assert_eq!(get(&m, b"color"), Some((t2, b"blue".to_vec())));
    let t3 = m.put(b"shape", b"round").unwrap();
    assert_eq!(m.count(), 2);
    assert_eq!(get(&m, b"shape"), Some((t3, b"round".to_vec())));

    m.remove(b"color").unwrap();
    assert_eq!(get(&m, b"color"), None);
    assert_eq!(m.count(), 1);
    assert_eq!(m.remove(b"color"), Err(MapError::NotFound));
    m.remove(b"shape").unwrap();
    // an empty map answers the same way
    assert_eq!(m.remove(b"shape"), Err(MapError::NotFound));
    assert_eq!(get(&m, b"shape"), None);
    assert_eq!(m.count(), 0);
}

/// `add` claims a key atomically: the second add fails and reports the
/// entry that is there.
///
/// verifies: BB-3; spec: §11.3
#[test]
fn add_of_existing_key() {
    let (_guard, m) = map();
    let token = m.add(b"claim/1", b"agent-a").unwrap();
    assert_eq!(
        m.add(b"claim/1", b"agent-b"),
        Err(MapError::Exists { current: token })
    );
    assert_eq!(
        m.addv(b"claim/1", &[(Type::Utf8, b"agent-c")], Type::Tuple),
        Err(MapError::Exists { current: token })
    );
    assert_eq!(get(&m, b"claim/1"), Some((token, b"agent-a".to_vec())));
    assert_eq!(m.count(), 1);
}

/// `update` and `delete` are compare-and-swap on the entry's token.
///
/// verifies: BB-3; spec: §11.3
#[test]
fn token_compare_and_swap() {
    let (_guard, m) = map();
    let t1 = m.put(b"k", b"v1").unwrap();

    let t2 = m.update(b"k", t1, b"v2").unwrap();
    assert_ne!(t2, t1);
    assert_eq!(get(&m, b"k"), Some((t2, b"v2".to_vec())));

    // the old token no longer matches; the current one is reported
    assert_eq!(
        m.update(b"k", t1, b"v3"),
        Err(MapError::TokenMismatch { current: t2 })
    );
    assert_eq!(
        m.updatev(b"k", t1, &[(Type::Utf8, b"v3")], Type::Tuple),
        Err(MapError::TokenMismatch { current: t2 })
    );
    assert_eq!(
        m.delete(b"k", t1),
        Err(MapError::TokenMismatch { current: t2 })
    );
    assert_eq!(get(&m, b"k"), Some((t2, b"v2".to_vec())));

    // retry with the reported token
    let t3 = m
        .updatev(b"k", t2, &[(Type::Utf8, b"v3")], Type::Tuple)
        .unwrap();
    assert_eq!(get(&m, b"k"), Some((t3, b"v3".to_vec())));

    // a put by someone else invalidates the token too
    let t4 = m.put(b"k", b"v4").unwrap();
    assert_eq!(
        m.delete(b"k", t3),
        Err(MapError::TokenMismatch { current: t4 })
    );
    m.delete(b"k", t4).unwrap();
    assert_eq!(get(&m, b"k"), None);

    assert_eq!(m.delete(b"k", t4), Err(MapError::NotFound));
    assert_eq!(m.update(b"k", t4, b"v5"), Err(MapError::NotFound));
    m.put(b"other", b"x").unwrap();
    assert_eq!(m.delete(b"k", t4), Err(MapError::NotFound));
    assert_eq!(m.update(b"k", t4, b"v5"), Err(MapError::NotFound));
}

/// Values may be vectors of typed fields.
///
/// verifies: BB-1; spec: §11.1
#[test]
fn vector_values() {
    let (_guard, m) = map();
    let long = vec![7u8; 5000];
    let roster: [(Type, &[u8]); 3] = [
        (Type::Utf8, b"planner"),
        (Type::Utf8, b"critic"),
        (Type::Obj, &long),
    ];
    let t1 = m.addv(b"roster", &roster, Type::Tuple).unwrap();

    let mut buf = RecvBuf::new();
    let entry = m.get(b"roster", &mut buf).unwrap().unwrap();
    assert_eq!(entry.token, t1);
    assert_eq!(entry.value.ty, Type::Tuple);
    assert!(entry.value.is_vector());
    assert_eq!(entry.value.fields.iter().collect::<Vec<_>>(), roster);

    // one typed field is a plain value of that type
    let t2 = m
        .putv(b"roster", &[(Type::Utf8, b"solo")], Type::Tuple)
        .unwrap();
    let entry = m.get(b"roster", &mut buf).unwrap().unwrap();
    assert_eq!(
        (entry.token, entry.value.ty, entry.value.bytes()),
        (t2, Type::Utf8, &b"solo"[..])
    );

    let pair: [(Type, &[u8]); 2] = [(Type::Json, b"{\"n\":1}"), (Type::Integer, &[1])];
    let t3 = m.updatev(b"roster", t2, &pair, Type::Dict).unwrap();
    let entry = m.get(b"roster", &mut buf).unwrap().unwrap();
    assert_eq!(entry.token, t3);
    assert_eq!(entry.value.ty, Type::Dict);
    assert_eq!(entry.value.to_owned().field_refs(), pair);
}

/// verifies: BB-2, BB-3; spec: §11.2
#[cfg(libshr_key_scan)]
#[test]
fn scan_all_and_by_prefix() {
    let (_guard, m) = map();
    let mut expect = BTreeMap::new();
    for n in 0..200u32 {
        let key = format!("{}/{n}", if n % 4 == 0 { "task" } else { "note" });
        let value = format!("value-{n}");
        let token = m
            .putv(
                key.as_bytes(),
                &[(Type::Utf8, value.as_bytes())],
                Type::Tuple,
            )
            .unwrap();
        expect.insert(key.into_bytes(), (token, value.into_bytes()));
    }
    m.putv(
        b"vec",
        &[(Type::Utf8, b"a"), (Type::Utf8, b"bc")],
        Type::Tuple,
    )
    .unwrap();

    let mut buf = RecvBuf::new();

    // everything
    let mut all = BTreeMap::new();
    let mut scan = m.scan(b"");
    while let Some(e) = scan.next(&mut buf).unwrap() {
        let value = e.value.unwrap();
        assert_eq!(e.ty, value.ty);
        assert_eq!(e.field_count, value.fields.len());
        all.insert(e.key.to_vec(), (e.token, value.bytes().to_vec()));
    }
    assert!(
        scan.next(&mut buf).unwrap().is_none(),
        "a finished scan stays finished"
    );
    assert_eq!(all.len(), 201);
    assert_eq!(all.remove(&b"vec"[..]).unwrap().1, b"a");
    assert_eq!(all, expect);

    // by prefix
    let mut tasks = Vec::new();
    let mut scan = m.scan(b"task/");
    while let Some(e) = scan.next(&mut buf).unwrap() {
        assert!(e.key.starts_with(b"task/"));
        tasks.push(e.key.to_vec());
    }
    assert_eq!(tasks.len(), 50);
    let mut scan = m.scan(b"nothing-has-this-prefix");
    assert!(scan.next(&mut buf).unwrap().is_none());

    // keys only: no values copied, but their shape reported
    let mut keys = 0;
    let mut scan = m.scan(b"").keys_only(true);
    while let Some(e) = scan.next(&mut buf).unwrap() {
        assert!(e.value.is_none());
        if e.key == b"vec" {
            assert_eq!((e.ty, e.field_count), (Type::Tuple, 2));
        } else {
            let (token, value) = &expect[e.key];
            assert_eq!(e.token, *token);
            assert_eq!(
                (e.ty, e.field_count, e.value_len),
                (Type::Utf8, 1, value.len())
            );
        }
        keys += 1;
    }
    assert_eq!(keys, 201);
}

/// A scan of an empty map finishes at once.
///
/// spec: §11.2
#[cfg(libshr_key_scan)]
#[test]
fn scan_of_empty_map() {
    let (_guard, m) = map();
    let mut buf = RecvBuf::new();
    assert!(m.scan(b"").next(&mut buf).unwrap().is_none());
    assert!(
        m.scan(b"x")
            .keys_only(true)
            .next(&mut buf)
            .unwrap()
            .is_none()
    );
}

/// Scanning after a mark returns only what was written since.
///
/// verifies: BB-9; spec: §11.7
#[cfg(all(libshr_key_scan, libshr_notify))]
#[test]
fn scan_after_mark() {
    let (_guard, m) = map();
    for n in 0..20u8 {
        m.put(&[b'a', n], b"old").unwrap();
    }
    let mark = m.mark();
    let t_new = m.put(b"new", b"1").unwrap();
    let t_changed = m.put(&[b'a', 3], b"changed").unwrap();
    assert!(t_new > mark && t_changed > mark);

    let mut buf = RecvBuf::new();
    let mut seen = Vec::new();
    let mut scan = m.scan(b"").after(mark);
    while let Some(e) = scan.next(&mut buf).unwrap() {
        seen.push((e.key.to_vec(), e.token));
    }
    seen.sort();
    assert_eq!(seen, [(vec![b'a', 3], t_changed), (b"new".to_vec(), t_new)]);
}

/// A map created to fail when full refuses writes at its limit and keeps
/// what it has; one created to evict keeps accepting them.
///
/// verifies: BB-8, SO-6b; spec: §11.6
#[cfg(libshr_when_full)]
#[test]
fn when_full() {
    const LIMIT: usize = 64 * 4096;
    let value = vec![1u8; 2000];

    let guard = ShmGuard::new();
    let m = Map::create_with(guard.name(), LIMIT, WhenFull::Fail).unwrap();
    assert_eq!(m.when_full(), WhenFull::Fail);
    let mut stored = 0u32;
    let refused = loop {
        match m.put(format!("key-{stored}").as_bytes(), &value) {
            Ok(_) => stored += 1,
            Err(e) => break e,
        }
        assert!(stored < 10_000, "a 256 KiB map never filled");
    };
    assert_eq!(refused, MapError::Full);
    assert!(stored > 0);
    assert_eq!(m.count(), i64::from(stored));
    assert_eq!(m.add(b"one-more", &value), Err(MapError::Full));
    // nothing was evicted to make room
    assert_eq!(get(&m, b"key-0").unwrap().1, value);
    // the mode is the map's, not the handle's
    assert_eq!(Map::open(guard.name()).unwrap().when_full(), WhenFull::Fail);
    // freeing an entry makes room for one of the same size
    m.remove(b"key-0").unwrap();
    m.put(b"key-again", &value).unwrap();

    let guard = ShmGuard::new();
    let m = Map::create_with(guard.name(), LIMIT, WhenFull::Evict).unwrap();
    assert_eq!(m.when_full(), WhenFull::Evict);
    for n in 0..(stored * 3) {
        m.put(format!("key-{n}").as_bytes(), &value).unwrap();
    }
    assert!(m.count() < i64::from(stored * 3), "entries were evicted");
    assert!(m.count() > 0);
}

/// verifies: BB-11; spec: §11.8
#[cfg(libshr_ro_open)]
#[test]
fn read_only_handle() {
    let (guard, m) = map();
    let token = m.put(b"fact", b"water is wet").unwrap();

    let ro = Map::open_read_only(guard.name()).unwrap();
    assert!(ro.is_read_only());
    assert_eq!(get(&ro, b"fact"), Some((token, b"water is wet".to_vec())));
    assert_eq!(ro.count(), 1);

    assert_eq!(ro.add(b"new", b"x"), Err(MapError::ReadOnly));
    assert_eq!(
        ro.addv(b"new", &[(Type::Utf8, b"x")], Type::Tuple),
        Err(MapError::ReadOnly)
    );
    assert_eq!(ro.put(b"fact", b"x"), Err(MapError::ReadOnly));
    assert_eq!(
        ro.putv(b"fact", &[(Type::Utf8, b"x")], Type::Tuple),
        Err(MapError::ReadOnly)
    );
    assert_eq!(ro.update(b"fact", token, b"x"), Err(MapError::ReadOnly));
    assert_eq!(ro.delete(b"fact", token), Err(MapError::ReadOnly));
    assert_eq!(ro.remove(b"fact"), Err(MapError::ReadOnly));
    assert_eq!(get(&m, b"fact"), Some((token, b"water is wet".to_vec())));

    #[cfg(libshr_key_scan)]
    {
        let mut buf = RecvBuf::new();
        assert_eq!(ro.scan(b"").next(&mut buf).unwrap().unwrap().key, b"fact");
    }

    // destroy is refused, the handle is released, and the map is intact
    let e = ro.destroy().unwrap_err();
    assert_eq!((e.status, e.kind()), (Status::Access, ErrorKind::Access));
    assert!(name_exists(guard.name()));
    assert_eq!(m.count(), 1);
}

/// verifies: BB-9; spec: §11.7
#[cfg(libshr_notify)]
#[test]
fn change_notification() {
    let (guard, m) = map();
    let seen = m.changes();

    // nothing changes: the wait runs out
    let start = Instant::now();
    assert!(!m.wait(seen, Some(SHORT)).unwrap());
    assert!(start.elapsed() >= SHORT - Duration::from_millis(5));

    // a write in another thread, through its own handle, ends the wait
    let name = guard.name().to_owned();
    let writer = thread::spawn(move || {
        let m = Map::open(&name).unwrap();
        thread::sleep(SHORT);
        m.put(b"k", b"v").unwrap();
    });
    let start = Instant::now();
    assert!(m.wait(seen, Some(LONG)).unwrap());
    assert!(start.elapsed() < LONG);
    writer.join().unwrap();
    let after_put = m.changes();
    assert_ne!(after_put, seen);

    // a count that is already stale returns at once
    assert!(m.wait(seen, None).unwrap());

    // wake ends a wait without changing the map, here one with no time
    // limit on a shared handle
    let m = Arc::new(m);
    let waiter = {
        let m = Arc::clone(&m);
        thread::spawn(move || m.wait(after_put, None).unwrap())
    };
    thread::sleep(SHORT);
    m.wake().unwrap();
    assert!(waiter.join().unwrap());
    assert_ne!(m.changes(), after_put);
    assert_eq!(m.count(), 1);
}

/// Several threads sharing one handle increment a counter with get and
/// update, retrying on a token mismatch: no increment is lost. This is the
/// use libshr 0.20.0 documents and the reason `Map` is `Sync`.
///
/// verifies: NF-2, BB-3; spec: §11.3
#[test]
fn threads_share_one_handle() {
    const THREADS: u64 = 4;
    const PER_THREAD: u64 = 2_000;

    let (_guard, m) = map();
    m.put(b"counter", &0u64.to_le_bytes()).unwrap();
    let m = Arc::new(m);

    let workers: Vec<_> = (0..THREADS)
        .map(|t| {
            let m = Arc::clone(&m);
            thread::spawn(move || {
                let mut buf = RecvBuf::new();
                let mut conflicts = 0u64;
                for i in 0..PER_THREAD {
                    loop {
                        let entry = m.get(b"counter", &mut buf).unwrap().unwrap();
                        let n = u64::from_le_bytes(entry.value.bytes().try_into().unwrap());
                        match m.update(b"counter", entry.token, &(n + 1).to_le_bytes()) {
                            Ok(_) => break,
                            Err(MapError::TokenMismatch { current }) => {
                                assert_ne!(current, entry.token);
                                conflicts += 1;
                            }
                            Err(e) => panic!("{e}"),
                        }
                    }
                    // unrelated keys alongside, to exercise growth
                    m.put(format!("t{t}/{i}").as_bytes(), b"x").unwrap();
                }
                conflicts
            })
        })
        .collect();
    let _conflicts: u64 = workers.into_iter().map(|w| w.join().unwrap()).sum();

    let (_, bytes) = get(&m, b"counter").unwrap();
    assert_eq!(
        u64::from_le_bytes(bytes.try_into().unwrap()),
        THREADS * PER_THREAD
    );
    assert_eq!(m.count(), i64::try_from(THREADS * PER_THREAD + 1).unwrap());
    Arc::try_unwrap(m).unwrap().destroy().unwrap();
}

/// verifies: SO-2b, SO-4a; spec: §5.3
#[test]
fn error_mapping() {
    let (guard, m) = map();

    let e = Map::create(guard.name(), 0).unwrap_err();
    assert!(e.is_already_exists(), "{e}");
    let missing = ShmGuard::new();
    assert!(Map::open(missing.name()).unwrap_err().is_not_found());
    #[cfg(libshr_ro_open)]
    assert!(
        Map::open_read_only(missing.name())
            .unwrap_err()
            .is_not_found()
    );
    assert_eq!(
        Map::create("bad\0name", 0).unwrap_err().kind(),
        ErrorKind::InvalidName
    );
    assert_eq!(Map::open("").unwrap_err().kind(), ErrorKind::InvalidName);

    // a size limit must be a multiple of the page size
    assert_eq!(
        Map::create(missing.name(), 1000).unwrap_err().kind(),
        ErrorKind::InvalidArgument
    );
    assert!(!missing.exists());

    // what libshr will not store
    assert_eq!(status(m.put(b"", b"v").unwrap_err()), Status::Arg);
    assert_eq!(status(m.put(b"k", b"").unwrap_err()), Status::Arg);
    assert_eq!(status(m.add(b"k", b"").unwrap_err()), Status::Arg);
    assert_eq!(
        status(m.putv(b"k", &[], Type::Tuple).unwrap_err()),
        Status::Arg
    );
    assert_eq!(
        status(m.addv(b"k", &[(Type::Utf8, b"")], Type::Tuple).unwrap_err()),
        Status::Arg
    );
    let tuple_field: [(Type, &[u8]); 2] = [(Type::Utf8, b"a"), (Type::Tuple, b"b")];
    assert_eq!(
        status(m.putv(b"k", &tuple_field, Type::Tuple).unwrap_err()),
        Status::Arg
    );
    let mut buf = RecvBuf::new();
    assert_eq!(m.get(b"", &mut buf).unwrap_err().status, Status::Arg);
    assert_eq!(m.count(), 0);

    // a zero token is not a token
    m.put(b"k", b"v").unwrap();
    assert_eq!(
        status(m.update(b"k", Token(0), b"w").unwrap_err()),
        Status::Arg
    );
    assert_eq!(status(m.delete(b"k", Token(0)).unwrap_err()), Status::Arg);
    assert_eq!(get(&m, b"k").unwrap().1, b"v");
}

/// Dropping a handle closes it and leaves the map; destroying removes it.
///
/// verifies: SO-4; spec: §1.4
#[test]
fn drop_closes_destroy_removes() {
    let guard = ShmGuard::new();
    let m = Map::create(guard.name(), 0).unwrap();
    m.put(b"kept", b"yes").unwrap();
    drop(m);
    assert!(name_exists(guard.name()));
    assert!(Map::is_valid(guard.name()));

    let m = Map::open(guard.name()).unwrap();
    assert_eq!(get(&m, b"kept").unwrap().1, b"yes");
    m.close().unwrap();
    assert!(name_exists(guard.name()));

    Map::open(guard.name()).unwrap().destroy().unwrap();
    assert!(!name_exists(guard.name()));
    assert!(!Map::is_valid(guard.name()));
    assert!(Map::open(guard.name()).unwrap_err().is_not_found());
}

/// One buffer serves values of any size and both kinds of object.
///
/// spec: §1.4
#[test]
fn buffer_is_reused() {
    let (_guard, m) = map();
    let big = vec![9u8; 200_000];
    m.put(b"small", b"s").unwrap();
    m.put(b"big", &big).unwrap();
    let mut buf = RecvBuf::new();
    assert_eq!(
        m.get(b"small", &mut buf).unwrap().unwrap().value.bytes(),
        b"s"
    );
    assert_eq!(m.get(b"big", &mut buf).unwrap().unwrap().value.bytes(), big);
    let cap = buf.capacity();
    assert!(cap >= big.len());
    assert_eq!(
        m.get(b"small", &mut buf).unwrap().unwrap().value.bytes(),
        b"s"
    );
    assert!(m.get(b"absent", &mut buf).unwrap().is_none());
    assert_eq!(buf.capacity(), cap);

    // a map value goes onto a queue unchanged
    let qg = ShmGuard::new();
    let q = shr::Queue::create(qg.name(), 0, shr::Mode::ReadWrite).unwrap();
    m.putv(
        b"vec",
        &[(Type::Utf8, b"a"), (Type::Json, b"[]")],
        Type::Dict,
    )
    .unwrap();
    let entry = m.get(b"vec", &mut buf).unwrap().unwrap();
    q.forward(&entry.value).unwrap();
    let mut qbuf = RecvBuf::new();
    let item = q.remove(&mut qbuf).unwrap().unwrap();
    assert_eq!(item.ty, Type::Dict);
    assert_eq!(
        item.fields.iter().collect::<Vec<_>>(),
        [(Type::Utf8, &b"a"[..]), (Type::Json, &b"[]"[..])]
    );
}
