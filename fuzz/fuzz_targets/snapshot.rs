//! Arbitrary text as a snapshot file (spec §11.2): reading never panics;
//! what reads is written back to a text that reads to the same snapshot,
//! and writing that again changes no byte.
#![no_main]

use libfuzzer_sys::fuzz_target;
use pinout_core::board::snapshot;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(first) = snapshot::read(text) else {
        return;
    };
    let written = snapshot::write(&first);
    let second = snapshot::read(&written).expect("a written snapshot reads");
    assert_eq!(second, first);
    assert_eq!(snapshot::write(&second), written, "writing is a fixed point");
});
