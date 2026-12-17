//! Queues against real `/dev/shm`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use shr::testing::ShmGuard;
use shr::{ErrorKind, Mode, Queue, RecvBuf, Status, Type, name_exists};

const SHORT: Duration = Duration::from_millis(60);
const LONG: Duration = Duration::from_secs(10);

fn queue(max_depth: u32) -> (ShmGuard, Queue) {
    let guard = ShmGuard::new();
    let q = Queue::create(guard.name(), max_depth, Mode::ReadWrite).unwrap();
    (guard, q)
}

/// verifies: SO-1, SO-6; spec: §1.4
#[test]
fn add_remove_round_trip() {
    let (guard, q) = queue(0);
    assert_eq!(q.name(), guard.name());
    assert_eq!(q.mode(), Mode::ReadWrite);
    assert_eq!(q.count(), 0);

    let before = SystemTime::now() - Duration::from_secs(1);
    q.add(b"hello").unwrap();
    assert_eq!(q.count(), 1);

    let mut buf = RecvBuf::new();
    assert_eq!(buf.capacity(), 0);
    let item = q.remove_timeout(&mut buf, LONG).unwrap().unwrap();
    assert_eq!(item.ty, Type::Obj);
    assert_eq!(item.bytes(), b"hello");
    assert!(!item.is_vector());
    assert_eq!(item.fields.len(), 1);
    assert_eq!(item.fields.get(0), Some((Type::Obj, &b"hello"[..])));
    assert_eq!(item.fields.get(1), None);
    let added = item.timestamp.unwrap();
    assert!(added >= before && added <= SystemTime::now() + Duration::from_secs(1));
    assert!(buf.capacity() > 0);
    assert_eq!(q.count(), 0);
}

/// Items come out in the order they went in.
///
/// verifies: SO-1; spec: §1.4
#[test]
fn fifo_order() {
    let (_guard, q) = queue(0);
    for n in 0..100u32 {
        q.add(&n.to_le_bytes()).unwrap();
    }
    assert_eq!(q.count(), 100);
    let mut buf = RecvBuf::new();
    for n in 0..100u32 {
        let item = q.remove(&mut buf).unwrap().unwrap();
        assert_eq!(item.bytes(), n.to_le_bytes());
    }
    assert!(q.remove(&mut buf).unwrap().is_none());
}

/// A vector item keeps the type and bytes of every field, and its own
/// overall type.
///
/// verifies: SO-1; spec: §1.4
#[test]
fn vector_round_trip() {
    let (_guard, q) = queue(0);
    let long = vec![0xA5u8; 1000];
    let fields: Vec<(Type, &[u8])> = vec![
        (Type::Utf8, b"ready"),
        (Type::Integer, &[7]),
        (Type::Integer, &[1, 2, 3, 4, 5, 6, 7, 8]),
        (Type::Ascii, b"nine byte"),
        (Type::Obj, &long),
        (Type::Json, b"{\"a\":1}"),
        (Type::Other(77), b"x"),
    ];
    q.addv(&fields, Type::Tuple).unwrap();
    q.addv(&fields[..2], Type::Dict).unwrap();
    assert_eq!(q.count(), 2);

    let mut buf = RecvBuf::new();
    let item = q.remove_timeout(&mut buf, LONG).unwrap().unwrap();
    assert_eq!(item.ty, Type::Tuple);
    assert!(item.is_vector());
    assert_eq!(item.fields.len(), fields.len());
    assert_eq!(item.fields.iter().len(), fields.len());
    assert_eq!(item.fields.iter().collect::<Vec<_>>(), fields);
    assert_eq!(item.bytes(), b"ready");
    assert!(item.timestamp.is_some());
    let owned = item.to_owned();
    assert_eq!(owned.field_refs(), fields);
    assert_eq!(owned.bytes(), b"ready");

    let item = q.remove_timeout(&mut buf, LONG).unwrap().unwrap();
    assert_eq!(item.ty, Type::Dict);
    assert_eq!(item.fields.iter().collect::<Vec<_>>(), &fields[..2]);
    // the owned copy outlives the buffer's reuse
    assert_eq!(owned.fields.len(), fields.len());
}

/// More fields than are laid out on the stack.
///
/// spec: §1.4
#[test]
fn vector_with_many_fields() {
    let (_guard, q) = queue(0);
    let data: Vec<String> = (0..40).map(|n| format!("field-{n}")).collect();
    let fields: Vec<(Type, &[u8])> = data.iter().map(|s| (Type::Utf8, s.as_bytes())).collect();
    q.addv(&fields, Type::Tuple).unwrap();
    let mut buf = RecvBuf::new();
    let item = q.remove(&mut buf).unwrap().unwrap();
    assert_eq!(item.fields.into_iter().collect::<Vec<_>>(), fields);
}

/// One field makes a plain item of that field's type.
///
/// spec: §1.4
#[test]
fn single_field_vector_is_a_plain_item() {
    let (_guard, q) = queue(0);
    q.addv(&[(Type::Utf8, b"text")], Type::Tuple).unwrap();
    let mut buf = RecvBuf::new();
    let item = q.remove(&mut buf).unwrap().unwrap();
    assert_eq!(item.ty, Type::Utf8);
    assert_eq!(
        item.fields.iter().collect::<Vec<_>>(),
        [(Type::Utf8, &b"text"[..])]
    );
}

/// An empty timed remove is `Ok(None)` after the timeout, not an error.
///
/// verifies: NF-4; spec: §1.4
#[test]
fn remove_times_out() {
    let (_guard, q) = queue(0);
    let mut buf = RecvBuf::new();
    assert!(q.remove(&mut buf).unwrap().is_none());
    let start = Instant::now();
    assert!(q.remove_timeout(&mut buf, SHORT).unwrap().is_none());
    let waited = start.elapsed();
    assert!(waited >= SHORT - Duration::from_millis(5), "{waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    assert!(
        q.remove_timeout(&mut buf, Duration::ZERO)
            .unwrap()
            .is_none()
    );
}

/// A timed remove returns as soon as an item arrives.
///
/// spec: §1.4
#[test]
fn remove_wakes_on_arrival() {
    let (guard, q) = queue(0);
    let name = guard.name().to_owned();
    let writer = thread::spawn(move || {
        let q = Queue::open(&name, Mode::Write).unwrap();
        thread::sleep(SHORT);
        q.add(b"late").unwrap();
    });
    let mut buf = RecvBuf::new();
    let start = Instant::now();
    let item = q.remove_timeout(&mut buf, LONG).unwrap().unwrap();
    assert_eq!(item.bytes(), b"late");
    assert!(start.elapsed() < LONG);
    writer.join().unwrap();
}

/// At its maximum depth a queue refuses a non-blocking add, and a timed
/// add waits and then reports `false`.
///
/// verifies: SO-6; spec: §1.4
#[test]
fn full_queue() {
    let (_guard, q) = queue(2);
    q.add(b"1").unwrap();
    q.addv(&[(Type::Utf8, b"2"), (Type::Utf8, b"b")], Type::Tuple)
        .unwrap();
    assert_eq!(q.count(), 2);

    let e = q.add(b"3").unwrap_err();
    assert!(e.is_full(), "{e}");
    assert_eq!(e.status, Status::Limit);
    assert_eq!(e.kind(), ErrorKind::Full);
    assert!(
        q.addv(&[(Type::Utf8, b"3")], Type::Tuple)
            .unwrap_err()
            .is_full()
    );

    let start = Instant::now();
    assert!(!q.add_timeout(b"3", SHORT).unwrap());
    assert!(start.elapsed() >= SHORT - Duration::from_millis(5));
    assert!(
        !q.addv_timeout(&[(Type::Utf8, b"3")], Type::Tuple, SHORT)
            .unwrap()
    );
    assert_eq!(q.count(), 2);

    let mut buf = RecvBuf::new();
    assert_eq!(q.remove(&mut buf).unwrap().unwrap().bytes(), b"1");
    assert!(q.add_timeout(b"3", SHORT).unwrap());
    assert!(q.add(b"4").unwrap_err().is_full());
    assert_eq!(q.count(), 2);
}

/// A timed add blocked on a full queue goes through when a reader makes
/// room (back-pressure).
///
/// verifies: SO-6; spec: §10.8
#[test]
fn timed_add_waits_for_room() {
    let (guard, q) = queue(1);
    q.add(b"first").unwrap();
    let name = guard.name().to_owned();
    let reader = thread::spawn(move || {
        let q = Queue::open(&name, Mode::Read).unwrap();
        let mut buf = RecvBuf::new();
        thread::sleep(SHORT);
        q.remove(&mut buf).unwrap().unwrap().to_owned()
    });
    assert!(
        q.addv_timeout(&[(Type::Utf8, b"second")], Type::Tuple, LONG)
            .unwrap()
    );
    assert_eq!(reader.join().unwrap().bytes(), b"first");
    assert_eq!(q.count(), 1);
}

/// verifies: SO-6a; spec: §3.4
#[test]
fn settings() {
    let (_guard, q) = queue(0);
    assert!(!q.discard());
    assert!(!q.limit_lifo());

    q.set_discard(true).unwrap();
    assert!(q.discard());
    q.set_discard(false).unwrap();
    assert!(!q.discard());

    q.set_limit_lifo(true).unwrap();
    assert!(q.limit_lifo());
    q.set_limit_lifo(false).unwrap();
    assert!(!q.limit_lifo());

    q.set_level(10).unwrap();
    assert_eq!(
        q.set_level(0).unwrap_err().kind(),
        ErrorKind::InvalidArgument
    );
    assert_eq!(
        q.set_level(u32::MAX).unwrap_err().kind(),
        ErrorKind::InvalidArgument
    );
    q.set_time_limit(Duration::from_millis(1500)).unwrap();

    // the target delay turns discard on
    q.set_target_delay(Duration::from_millis(5)).unwrap();
    assert!(q.discard());
}

/// Settings are stored in the queue, not the handle.
///
/// verifies: SO-6a; spec: §3.4
#[test]
fn settings_are_shared() {
    let (guard, q) = queue(0);
    q.set_discard(true).unwrap();
    q.set_limit_lifo(true).unwrap();
    let other = Queue::open(guard.name(), Mode::Immutable).unwrap();
    assert!(other.discard());
    assert!(other.limit_lifo());
}

/// With discard on, an item older than the time limit is dropped at the
/// front instead of being delivered.
///
/// verifies: SO-6a; spec: §3.4
#[test]
fn discard_drops_expired_items() {
    let (_guard, q) = queue(0);
    q.set_time_limit(Duration::from_millis(20)).unwrap();
    q.set_discard(true).unwrap();
    q.add(b"stale").unwrap();
    thread::sleep(Duration::from_millis(80));
    q.add(b"fresh").unwrap();
    let mut buf = RecvBuf::new();
    let item = q.remove_timeout(&mut buf, SHORT).unwrap().unwrap();
    assert_eq!(item.bytes(), b"fresh");
    assert!(q.remove(&mut buf).unwrap().is_none());
}

/// With adaptive LIFO on and no level, the newest item is served first.
///
/// verifies: SO-6a; spec: §3.4
#[test]
fn limit_lifo_serves_newest_first() {
    let (_guard, q) = queue(0);
    q.set_limit_lifo(true).unwrap();
    for n in 0..3u8 {
        q.add(&[n]).unwrap();
    }
    let mut buf = RecvBuf::new();
    let first = q.remove(&mut buf).unwrap().unwrap().to_owned();
    assert_eq!(first.bytes(), [2]);
    assert_eq!(q.count(), 2);
}

/// The handle's mode limits what it may do.
///
/// spec: §1.4
#[test]
fn modes() {
    let (guard, q) = queue(0);
    q.add(b"x").unwrap();
    let mut buf = RecvBuf::new();

    let w = Queue::open(guard.name(), Mode::Write).unwrap();
    w.add(b"y").unwrap();
    let e = w.remove(&mut buf).unwrap_err();
    assert_eq!((e.status, e.kind()), (Status::State, ErrorKind::WrongMode));
    assert_eq!(
        w.remove_timeout(&mut buf, SHORT).unwrap_err().kind(),
        ErrorKind::WrongMode
    );

    let r = Queue::open(guard.name(), Mode::Read).unwrap();
    assert_eq!(r.add(b"z").unwrap_err().kind(), ErrorKind::WrongMode);
    assert_eq!(
        r.addv(&[(Type::Utf8, b"z")], Type::Tuple)
            .unwrap_err()
            .kind(),
        ErrorKind::WrongMode
    );
    assert_eq!(
        r.add_timeout(b"z", SHORT).unwrap_err().kind(),
        ErrorKind::WrongMode
    );
    assert_eq!(r.remove(&mut buf).unwrap().unwrap().bytes(), b"x");

    let i = Queue::open(guard.name(), Mode::Immutable).unwrap();
    assert_eq!(i.count(), 1);
    assert_eq!(i.add(b"z").unwrap_err().kind(), ErrorKind::WrongMode);
    assert_eq!(i.remove(&mut buf).unwrap_err().kind(), ErrorKind::WrongMode);
}

/// verifies: SO-2b, SO-4a; spec: §5.3
#[test]
fn error_mapping() {
    let (guard, q) = queue(0);

    let e = Queue::create(guard.name(), 0, Mode::ReadWrite).unwrap_err();
    assert!(e.is_already_exists(), "{e}");
    assert_eq!(e.status, Status::Exist);
    assert_eq!(e.name, guard.name());
    assert_eq!(
        e.to_string(),
        format!("create {}: existence error", guard.name())
    );

    let missing = ShmGuard::new();
    let e = Queue::open(missing.name(), Mode::Read).unwrap_err();
    assert!(e.is_not_found(), "{e}");
    assert!(!e.is_already_exists());

    assert_eq!(
        Queue::create("bad\0name", 0, Mode::Read)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidName
    );
    assert_eq!(
        Queue::open("", Mode::Read).unwrap_err().kind(),
        ErrorKind::InvalidName
    );
    assert_eq!(
        Queue::create(missing.name(), u32::MAX, Mode::Read)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidArgument
    );
    assert!(!missing.exists());

    // what libshr will not store
    assert_eq!(q.add(b"").unwrap_err().kind(), ErrorKind::InvalidArgument);
    assert_eq!(
        q.addv(&[], Type::Tuple).unwrap_err().kind(),
        ErrorKind::InvalidArgument
    );
    assert_eq!(
        q.addv(&[(Type::Utf8, b"")], Type::Tuple)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidArgument
    );
    let tuple_field: [(Type, &[u8]); 2] = [(Type::Utf8, b"a"), (Type::Tuple, b"b")];
    assert_eq!(
        q.addv(&tuple_field, Type::Tuple).unwrap_err().kind(),
        ErrorKind::InvalidArgument
    );
    assert_eq!(
        q.addv_timeout(&tuple_field, Type::Tuple, SHORT)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidArgument
    );
    assert_eq!(q.count(), 0);
}

/// Dropping a handle closes it and leaves the queue; destroying removes it.
///
/// verifies: SO-4; spec: §1.4
#[test]
fn drop_closes_destroy_removes() {
    let guard = ShmGuard::new();
    let q = Queue::create(guard.name(), 0, Mode::ReadWrite).unwrap();
    q.add(b"kept").unwrap();
    drop(q);
    assert!(name_exists(guard.name()));
    assert!(Queue::is_valid(guard.name()));

    let q = Queue::open(guard.name(), Mode::ReadWrite).unwrap();
    assert_eq!(q.count(), 1);
    q.close().unwrap();
    assert!(name_exists(guard.name()));

    Queue::open(guard.name(), Mode::ReadWrite)
        .unwrap()
        .destroy()
        .unwrap();
    assert!(!name_exists(guard.name()));
    assert!(!Queue::is_valid(guard.name()));
    assert!(
        Queue::open(guard.name(), Mode::Read)
            .unwrap_err()
            .is_not_found()
    );

    // the name is free again
    Queue::create(guard.name(), 0, Mode::ReadWrite)
        .unwrap()
        .destroy()
        .unwrap();
}

/// An item is forwarded with its type and vector layout unchanged,
/// straight from the receive buffer.
///
/// verifies: MP-9b; spec: §10.8
#[test]
fn forward_keeps_type_and_layout() {
    let (_ga, a) = queue(0);
    let (_gb, b) = queue(0);
    let (_gc, c) = queue(1);

    let fields: [(Type, &[u8]); 3] = [
        (Type::Utf8, b"order"),
        (Type::Integer, &[1, 0, 0, 0]),
        (Type::Json, b"{}"),
    ];
    a.addv(&fields, Type::Dict).unwrap();
    a.addv(&[(Type::Ascii, b"plain")], Type::Tuple).unwrap();
    a.add(b"raw").unwrap();

    let mut buf = RecvBuf::new();
    let mut out = RecvBuf::new();
    let mut seen = Vec::new();
    while let Some(item) = a.remove(&mut buf).unwrap() {
        assert!(b.forward_timeout(&item, LONG).unwrap());
        // a copy queue that is full drops, without blocking
        if let Err(e) = c.forward(&item) {
            assert!(e.is_full());
        }
        let copy = b.remove(&mut out).unwrap().unwrap();
        assert_eq!(copy.ty, item.ty);
        assert_eq!(
            copy.fields.iter().collect::<Vec<_>>(),
            item.fields.iter().collect::<Vec<_>>()
        );
        seen.push(copy.to_owned());
    }
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].ty, Type::Dict);
    assert_eq!(seen[0].field_refs(), fields);
    assert_eq!((seen[1].ty, seen[1].bytes()), (Type::Ascii, &b"plain"[..]));
    assert_eq!((seen[2].ty, seen[2].bytes()), (Type::Obj, &b"raw"[..]));
    assert_eq!(c.count(), 1);
    assert!(!c.forward_timeout(&b_item(&a, &mut buf), SHORT).unwrap());
}

/// Puts one item through `q` and hands it back.
fn b_item<'b>(q: &Queue, buf: &'b mut RecvBuf) -> shr::ItemRef<'b> {
    q.add(b"again").unwrap();
    q.remove(buf).unwrap().unwrap()
}

/// One buffer serves items of any size, growing as needed, and several
/// queues in turn.
///
/// spec: §1.4
#[test]
fn buffer_is_reused_and_grows() {
    let (_ga, a) = queue(0);
    let (_gb, b) = queue(0);
    let big = vec![0x5Au8; 300_000];
    a.add(b"small").unwrap();
    a.add(&big).unwrap();
    a.add(b"tiny").unwrap();
    b.add(b"other queue").unwrap();

    let mut buf = RecvBuf::new();
    assert_eq!(a.remove(&mut buf).unwrap().unwrap().bytes(), b"small");
    let small_cap = buf.capacity();
    assert_eq!(a.remove(&mut buf).unwrap().unwrap().bytes(), big);
    let big_cap = buf.capacity();
    assert!(big_cap > small_cap && big_cap >= big.len());
    assert_eq!(a.remove(&mut buf).unwrap().unwrap().bytes(), b"tiny");
    assert_eq!(buf.capacity(), big_cap);
    assert_eq!(b.remove(&mut buf).unwrap().unwrap().bytes(), b"other queue");
    assert!(a.remove(&mut buf).unwrap().is_none());
    assert_eq!(buf.capacity(), big_cap);
}

/// verifies: I-3; spec: §12.3
#[test]
fn idle_time_and_metrics() {
    let (_guard, q) = queue(0);
    assert_eq!(q.idle_time(), None);
    let m = q.metrics();
    assert_eq!((m.count, m.idle, m.head_age), (0, None, None));

    q.add(b"x").unwrap();
    q.add(b"y").unwrap();
    assert!(!q.exceeds_idle_time(Duration::from_secs(3600)));
    assert!(q.exceeds_idle_time(Duration::ZERO));
    let idle = q.idle_time().unwrap();
    assert!(idle <= Duration::from_secs(2), "{idle:?}");
    let m = q.metrics();
    assert_eq!(m.count, 2);
    assert!(m.idle.is_some());
    #[cfg(libshr_q_head)]
    assert!(m.head_age.unwrap() < Duration::from_secs(5));
}

/// The head of the queue is read without removing it.
///
/// verifies: I-3; spec: §1.4
#[cfg(libshr_q_head)]
#[test]
fn head_peek() {
    let (_guard, q) = queue(0);
    assert_eq!(q.head().unwrap(), None);
    assert_eq!(q.head_age().unwrap(), None);

    q.add(b"first").unwrap();
    thread::sleep(Duration::from_millis(30));
    q.add(b"second").unwrap();

    let head = q.head().unwrap().unwrap();
    assert_eq!(q.head().unwrap().unwrap(), head);
    assert_eq!(q.count(), 2);
    let age = q.head_age().unwrap().unwrap();
    assert!(
        age >= Duration::from_millis(25) && age < Duration::from_secs(5),
        "{age:?}"
    );

    let mut buf = RecvBuf::new();
    let removed = q.remove(&mut buf).unwrap().unwrap();
    assert_eq!(removed.timestamp.unwrap(), head.added);
    let next = q.head().unwrap().unwrap();
    assert_ne!(next.id, head.id);
    assert!(next.added > head.added);

    // readable through a handle that can neither add nor remove
    let peek = Queue::open(q.name(), Mode::Immutable).unwrap();
    assert_eq!(peek.head().unwrap().unwrap(), next);
}

/// One handle shared by many threads, each with its own buffer: every item
/// added is removed exactly once. This is the use libshr 0.20.0 documents
/// and the reason `Queue` is `Sync`.
///
/// verifies: NF-2; spec: §1.4
#[test]
fn threads_share_one_handle() {
    const PRODUCERS: u64 = 4;
    const CONSUMERS: u64 = 4;
    const PER_PRODUCER: u64 = 5_000;

    let (_guard, q) = queue(64);
    let q = Arc::new(q);
    let sum = Arc::new(AtomicU64::new(0));
    let taken = Arc::new(AtomicU64::new(0));

    let consumers: Vec<_> = (0..CONSUMERS)
        .map(|_| {
            let (q, sum, taken) = (Arc::clone(&q), Arc::clone(&sum), Arc::clone(&taken));
            thread::spawn(move || {
                let mut buf = RecvBuf::new();
                while taken.load(Ordering::SeqCst) < PRODUCERS * PER_PRODUCER {
                    if let Some(item) = q
                        .remove_timeout(&mut buf, Duration::from_millis(20))
                        .unwrap()
                    {
                        let fields: Vec<_> = item.fields.iter().collect();
                        assert_eq!(fields.len(), 2);
                        assert_eq!(fields[0], (Type::Utf8, &b"n"[..]));
                        let n = u64::from_le_bytes(fields[1].1.try_into().unwrap());
                        sum.fetch_add(n, Ordering::SeqCst);
                        taken.fetch_add(1, Ordering::SeqCst);
                    }
                }
            })
        })
        .collect();

    let producers: Vec<_> = (0..PRODUCERS)
        .map(|p| {
            let q = Arc::clone(&q);
            thread::spawn(move || {
                for i in 0..PER_PRODUCER {
                    let n = (p * PER_PRODUCER + i).to_le_bytes();
                    let fields: [(Type, &[u8]); 2] = [(Type::Utf8, b"n"), (Type::Integer, &n)];
                    while !q
                        .addv_timeout(&fields, Type::Tuple, Duration::from_millis(20))
                        .unwrap()
                    {}
                }
            })
        })
        .collect();

    for t in producers.into_iter().chain(consumers) {
        t.join().unwrap();
    }
    let total = PRODUCERS * PER_PRODUCER;
    assert_eq!(taken.load(Ordering::SeqCst), total);
    assert_eq!(sum.load(Ordering::SeqCst), total * (total - 1) / 2);
    assert_eq!(q.count(), 0);
    // every other user has finished, so the handle can be taken back and
    // destroyed
    Arc::try_unwrap(q).unwrap().destroy().unwrap();
}

/// A handle and a buffer move to another thread.
///
/// spec: §1.4
#[test]
fn handle_and_buffer_are_send() {
    let (_guard, q) = queue(0);
    q.add(b"moved").unwrap();
    let mut buf = RecvBuf::new();
    assert!(q.remove(&mut buf).unwrap().is_some());
    q.add(b"moved again").unwrap();
    let got = thread::spawn(move || {
        let item = q.remove(&mut buf).unwrap().unwrap().to_owned();
        (item, buf.capacity())
    })
    .join()
    .unwrap();
    assert_eq!(got.0.bytes(), b"moved again");
    assert!(got.1 > 0);
}
