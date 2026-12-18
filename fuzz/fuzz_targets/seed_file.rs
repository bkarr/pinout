//! Arbitrary bytes as a seed file (spec §11.1), TOML or JSON by the
//! first byte: reading never panics; and what a file gives can be
//! written as a snapshot that gives the same entries again, so a board
//! can always be resumed from what was seeded.
#![no_main]

use libfuzzer_sys::fuzz_target;
use pinout_core::board::{seed, snapshot};

fuzz_target!(|data: &[u8]| {
    let Some((kind, rest)) = data.split_first() else {
        return;
    };
    let Ok(text) = std::str::from_utf8(rest) else {
        return;
    };
    let name = if kind % 2 == 0 { "seed.toml" } else { "seed.json" };
    let Ok(entries) = seed::parse_file(name, text) else {
        return;
    };
    let written = snapshot::write(&snapshot::Snapshot {
        app: "app".to_owned(),
        object: "board".to_owned(),
        taken: "2026-01-01T00:00:00.000Z".to_owned(),
        entries: entries.clone(),
    });
    let again = seed::parse_file("snapshot.json", &written).expect("a snapshot is a seed file");
    assert_eq!(again, entries, "a snapshot of the seed gives the seed");
});
