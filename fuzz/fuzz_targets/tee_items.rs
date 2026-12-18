//! Items through the tee (spec §10.8): whatever the items are, plain or
//! vectors, of whatever types, every one reaches the blocking output
//! whole and in order, with its type and its vector layout; the lossy
//! output gets the first ones that fit, in order, and the rest is
//! counted, never more and never fewer; and the `drops` line the tee
//! writes is read back to the same counts.
//!
//! The rest of the input is given to the reader of `drops` lines as it
//! is: it never panics, and what it reads is what was written.
//!
//! The queues are real ones in `/dev/shm`, made and destroyed in every
//! run.
#![no_main]

use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use shr::testing::ShmGuard;
use shr::{Mode, Queue, RecvBuf, Type};

// The tee belongs to the `pinout` binary; of the rest of it, it needs
// the exit codes and the termination flag.
#[allow(dead_code, reason = "only the forwarding loop is fuzzed")]
#[path = "../../crates/pinout/src/exit.rs"]
mod exit;
mod os {
    pub mod sys {
        use std::sync::atomic::AtomicBool;

        #[allow(dead_code, reason = "only `pinout tee` itself asks for it")]
        pub fn watch_termination() -> &'static AtomicBool {
            static NEVER: AtomicBool = AtomicBool::new(false);
            &NEVER
        }
    }
}
#[allow(dead_code, reason = "only the forwarding loop is fuzzed")]
#[path = "../../crates/pinout/src/tee.rs"]
mod tee;

use tee::{Step, Tee, parse_drops};

const TYPES: [Type; 8] = [
    Type::Obj,
    Type::Integer,
    Type::Float,
    Type::Ascii,
    Type::Utf8,
    Type::Dict,
    Type::Json,
    Type::Xml,
];

type Item = (Type, Vec<(Type, Vec<u8>)>);

/// Takes items off the front of `data`: a field count, a type for the
/// whole, then each field as a type, a length and that many bytes.
fn items(data: &mut &[u8]) -> Vec<Item> {
    let mut out = Vec::new();
    while out.len() < 32 {
        let [count, repr, rest @ ..] = *data else {
            break;
        };
        if *count == 0xff {
            // The end of the items; the rest is a `drops` line.
            *data = rest;
            break;
        }
        *data = rest;
        let mut fields = Vec::new();
        for _ in 0..=(count % 4) {
            let [ty, len, rest @ ..] = *data else {
                break;
            };
            let len = (usize::from(*len) % 48 + 1).min(rest.len());
            if len == 0 {
                *data = rest;
                break;
            }
            let (bytes, rest) = rest.split_at(len);
            fields.push((TYPES[usize::from(*ty) % TYPES.len()], bytes.to_vec()));
            *data = rest;
        }
        if fields.is_empty() {
            break;
        }
        // A plain item has the type of its one field.
        let ty = if fields.len() == 1 {
            fields[0].0
        } else {
            TYPES[usize::from(*repr) % TYPES.len()]
        };
        out.push((ty, fields));
    }
    out
}

fn drain(q: &Queue) -> Vec<Item> {
    let mut buf = RecvBuf::new();
    let mut out = Vec::new();
    while let Some(item) = q.remove(&mut buf).expect("the queue can be read") {
        let fields = item.fields.iter().map(|(t, b)| (t, b.to_vec())).collect();
        out.push((item.ty, fields));
    }
    out
}

fuzz_target!(|data: &[u8]| {
    let Some((depth, mut data)) = data.split_first() else {
        return;
    };
    let depth = u32::from(depth % 8) + 1;
    let sent = items(&mut data);

    // The reader of `drops` lines, on anything.
    let line = String::from_utf8_lossy(data);
    if let Some(counts) = parse_drops(&line) {
        let again: Vec<String> = counts.iter().map(|(q, n)| format!("{q}={n}")).collect();
        let again = format!("drops {}", again.join(" "));
        assert_eq!(parse_drops(&again), Some(counts));
    }
    if sent.is_empty() {
        return;
    }

    let (from, to, copy) = (ShmGuard::new(), ShmGuard::new(), ShmGuard::new());
    let source = Queue::create(from.name(), 0, Mode::ReadWrite).expect("the source");
    let kept = Queue::create(to.name(), 0, Mode::ReadWrite).expect("the blocking output");
    let lossy = Queue::create(copy.name(), depth, Mode::ReadWrite).expect("the lossy output");
    for (ty, fields) in &sent {
        let refs: Vec<(Type, &[u8])> = fields.iter().map(|(t, b)| (*t, b.as_slice())).collect();
        source.addv(&refs, *ty).expect("the item can be added");
    }

    let mut tee = Tee::open(
        from.name(),
        &[to.name().to_owned()],
        &[copy.name().to_owned()],
    )
    .expect("the tee opens its queues");
    let mut forwarded = 0usize;
    // Nobody reads the outputs meanwhile: the blocking one has room for
    // everything, so the tee never has to give up on it.
    while tee
        .step(Duration::ZERO, &mut || true)
        .expect("the source can be read")
        == Step::Forwarded
    {
        forwarded += 1;
    }
    assert_eq!(forwarded, sent.len());
    assert_eq!(source.count(), 0);

    // Everything, whole and in order, where back-pressure applies.
    assert_eq!(drain(&kept), sent);
    // What fitted, in order, where it does not; the rest counted.
    let fit = sent.len().min(depth as usize);
    assert_eq!(drain(&lossy), sent[..fit]);
    let dropped = u64::try_from(sent.len() - fit).expect("a count");
    let report = tee.drops_line().expect("a lossy output is always reported");
    assert_eq!(
        parse_drops(&report),
        Some(vec![(copy.name().to_owned(), dropped)])
    );
});
