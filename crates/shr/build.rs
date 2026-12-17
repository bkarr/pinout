//! Repeats, for this crate, the `cfg`s that `libshr-sys` found in the
//! library (`libshr_q_head`, `libshr_key_scan`, `libshr_notify`,
//! `libshr_when_full`, `libshr_ro_open`). `libshr-sys` passes them through
//! its `links = "shr"` metadata as `DEP_SHR_CFGS`.

use std::env;

const KNOWN: &[&str] = &[
    "libshr_key_scan",
    "libshr_notify",
    "libshr_when_full",
    "libshr_ro_open",
    "libshr_q_head",
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=DEP_SHR_CFGS");
    for cfg in KNOWN {
        println!("cargo:rustc-check-cfg=cfg({cfg})");
    }
    let found = env::var("DEP_SHR_CFGS").unwrap_or_default();
    for cfg in found.split_whitespace() {
        if KNOWN.contains(&cfg) {
            println!("cargo:rustc-cfg={cfg}");
        }
    }
}
