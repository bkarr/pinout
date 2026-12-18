//! Conformance of the core with the Quint models (DESIGN §15.3, TESTING
//! §5.2): traces produced by `quint run --mbt --out-itf` are replayed
//! against the core, and after every step the core's `abstract_state()`
//! must equal the model's state.
//!
//! The fixed traces live in `tests/conformance/traces/`. Regenerate them
//! with `cargo xtask replay --regen`; replay a directory of fresh traces
//! with `cargo xtask replay --fresh <n>`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed assumption should fail the test"
)]

mod itf;
mod lifecycle;
mod reload;
mod tap;

/// The directory of raw traces a helper test works on, from the
/// environment variable `var`. Only `cargo xtask replay` sets it: without
/// it the helper has nothing to do, says so and passes, so that a plain
/// `cargo test -- --ignored` does not fail.
fn trace_dir(var: &str) -> Option<String> {
    let dir = std::env::var(var).ok().filter(|d| !d.is_empty());
    if dir.is_none() {
        eprintln!("skipped: {var} is not set; run this through `cargo xtask replay`");
    }
    dir
}
