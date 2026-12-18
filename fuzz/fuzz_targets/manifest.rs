//! Arbitrary bytes as a manifest file, as `pinout clean` reads one that a
//! dead instance left behind: parsing never panics; what parses renders
//! to a text that parses to the same manifest; and cleanup, which with a
//! manifest destroys exactly [`Manifest::destroy_order`], only ever names
//! objects the manifest lists as its own to destroy, each once, with the
//! control queues last.
#![no_main]

use libfuzzer_sys::fuzz_target;

// The manifest module belongs to the `pinout` binary; it has no
// dependency on the rest of it.
#[allow(dead_code, reason = "only the reading side is fuzzed")]
#[path = "../../crates/pinout/src/objects/manifest.rs"]
mod manifest;

use manifest::{Manifest, Role};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(m) = Manifest::parse(text) else {
        return;
    };
    let again = Manifest::parse(&m.render()).expect("a rendered manifest parses");
    assert_eq!(again.render(), m.render(), "render is a fixed point");

    let order = m.destroy_order();
    let mut control_seen = false;
    for o in &order {
        assert!(o.role.destroyed(), "{o:?} is not pinout's to destroy");
        assert!(m.objects.iter().any(|x| x == *o));
        if o.role == Role::Control {
            control_seen = true;
        } else {
            assert!(!control_seen, "an object after a control queue");
        }
    }
    let destroyable = m.objects.iter().filter(|o| o.role.destroyed()).count();
    assert_eq!(order.len(), destroyable);
});
