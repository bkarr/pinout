//! Locates libshr, links it, and reports what the library provides.
//!
//! Inputs (environment):
//! - `LIBSHR_DIR`: a libshr tree with `lib/libshr.a` (and `lib/libshr.so`),
//!   `include/` and a `VERSION` file. Without it, the usual system library
//!   directories are searched.
//! - `LIBSHR_DYNAMIC=1`: link `libshr.so` instead of the static archive.
//!
//! Outputs:
//! - link directives for libshr and the system libraries it needs;
//! - `LIBSHR_VERSION` for `env!`;
//! - one `cfg` per optional libshr feature whose symbol is in the library:
//!   `libshr_key_scan`, `libshr_notify`, `libshr_when_full`,
//!   `libshr_ro_open`, `libshr_q_head`;
//! - `DEP_SHR_VERSION`, `DEP_SHR_CFGS`, `DEP_SHR_LIB_DIR` for the build
//!   scripts of dependent crates (through `links = "shr"`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::exit;

/// Optional features: the `cfg` to emit and the symbol that proves it.
const FEATURES: &[(&str, &str)] = &[
    ("libshr_key_scan", "shr_map_scan"),
    ("libshr_notify", "shr_map_wait"),
    ("libshr_when_full", "shr_map_create_mode"),
    ("libshr_ro_open", "shr_map_open_mode"),
    ("libshr_q_head", "shr_q_head"),
];

/// Symbols every supported libshr has. Their absence means the file found
/// is not a usable libshr.
const REQUIRED: &[&str] = &[
    "shr_q_create",
    "shr_q_addv",
    "shr_map_create",
    "shr_explain",
];

/// Where a system-wide libshr may be installed.
const SYSTEM_LIB_DIRS: &[&str] = &[
    "/usr/local/lib",
    "/usr/local/lib64",
    "/usr/lib",
    "/usr/lib64",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
];

fn fail(msg: &str) -> ! {
    eprintln!("error: libshr-sys: {msg}");
    eprintln!(
        "  Set LIBSHR_DIR to a built libshr tree (containing lib/libshr.a, include/ and VERSION),"
    );
    eprintln!("  or install libshr system-wide. `cargo xtask libshr` builds the pinned revision.");
    exit(1);
}

struct Found {
    lib_dir: PathBuf,
    lib_file: PathBuf,
    version: String,
}

fn lib_name(dynamic: bool) -> &'static str {
    if dynamic { "libshr.so" } else { "libshr.a" }
}

fn locate(dynamic: bool) -> Found {
    let file = lib_name(dynamic);
    if let Some(dir) = env::var_os("LIBSHR_DIR").filter(|d| !d.is_empty()) {
        let root = PathBuf::from(dir);
        let lib_dir = root.join("lib");
        let lib_file = lib_dir.join(file);
        if !lib_file.is_file() {
            fail(&format!(
                "LIBSHR_DIR is {} but {} does not exist (has libshr been built?)",
                root.display(),
                lib_file.display()
            ));
        }
        let include = root.join("include");
        for header in ["shared.h", "shared_q.h", "shared_map.h"] {
            let h = include.join(header);
            if !h.is_file() {
                fail(&format!(
                    "LIBSHR_DIR is {} but {} is missing",
                    root.display(),
                    h.display()
                ));
            }
            println!("cargo:rerun-if-changed={}", h.display());
        }
        let version_file = root.join("VERSION");
        println!("cargo:rerun-if-changed={}", version_file.display());
        let version = fs::read_to_string(&version_file)
            .map(|s| s.trim().to_owned())
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        return Found {
            lib_dir,
            lib_file,
            version,
        };
    }
    for dir in SYSTEM_LIB_DIRS {
        let lib_dir = PathBuf::from(dir);
        let lib_file = lib_dir.join(file);
        if lib_file.is_file() {
            return Found {
                lib_dir,
                lib_file,
                version: "unknown".to_owned(),
            };
        }
    }
    fail(&format!(
        "LIBSHR_DIR is not set and {file} was not found in any of: {}",
        SYSTEM_LIB_DIRS.join(", ")
    ));
}

/// True if `name` occurs in `bytes` as a whole NUL-terminated string, which
/// is how a symbol name is stored in an archive's symbol index and in an
/// ELF string table.
fn has_symbol(bytes: &[u8], name: &str) -> bool {
    let needle = name.as_bytes();
    let mut prev: Option<u8> = None;
    let mut rest = bytes;
    while let Some((&first, tail)) = rest.split_first() {
        let at_start = prev.is_none_or(|p| !(p.is_ascii_alphanumeric() || p == b'_'));
        if at_start && rest.starts_with(needle) && rest.get(needle.len()) == Some(&0) {
            return true;
        }
        prev = Some(first);
        rest = tail;
    }
    false
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=LIBSHR_DIR");
    println!("cargo:rerun-if-env-changed=LIBSHR_DYNAMIC");

    let dynamic = env::var("LIBSHR_DYNAMIC").is_ok_and(|v| !v.is_empty() && v != "0");
    let found = locate(dynamic);
    println!("cargo:rerun-if-changed={}", found.lib_file.display());

    let bytes = match fs::read(&found.lib_file) {
        Ok(b) => b,
        Err(e) => fail(&format!("cannot read {}: {e}", found.lib_file.display())),
    };
    for sym in REQUIRED {
        if !has_symbol(&bytes, sym) {
            fail(&format!(
                "{} does not define `{sym}`; it is not a usable libshr",
                found.lib_file.display()
            ));
        }
    }

    println!("cargo:rustc-link-search=native={}", found.lib_dir.display());
    if dynamic {
        // libshr.so records its own dependency on libatomic.
        println!("cargo:rustc-link-lib=dylib=shr");
    } else {
        println!("cargo:rustc-link-lib=static=shr");
        // What libshr's own makefiles link: 128-bit compare-and-swap may be
        // a call into libatomic; POSIX semaphores, shm_open and
        // clock_gettime live in pthread/rt on older C libraries.
        if env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "musl") {
            // A static build (NF-1a): musl has semaphores, shm_open and
            // clock_gettime in its libc, and a shared library must not
            // be named. libatomic has to be a static archive built for
            // musl; `LIBATOMIC_DIR` says where it is, if not next to
            // libshr.a.
            println!("cargo:rerun-if-env-changed=LIBATOMIC_DIR");
            if let Some(dir) = env::var_os("LIBATOMIC_DIR").filter(|d| !d.is_empty()) {
                println!(
                    "cargo:rustc-link-search=native={}",
                    PathBuf::from(dir).display()
                );
            }
            println!("cargo:rustc-link-lib=static=atomic");
        } else {
            println!("cargo:rustc-link-lib=dylib=atomic");
            println!("cargo:rustc-link-lib=dylib=rt");
            println!("cargo:rustc-link-lib=dylib=pthread");
        }
    }

    let mut cfgs: Vec<&str> = Vec::new();
    for (cfg, sym) in FEATURES {
        println!("cargo:rustc-check-cfg=cfg({cfg})");
        if has_symbol(&bytes, sym) {
            println!("cargo:rustc-cfg={cfg}");
            cfgs.push(cfg);
        }
    }

    println!("cargo:rustc-env=LIBSHR_VERSION={}", found.version);
    println!("cargo:version={}", found.version);
    println!("cargo:cfgs={}", cfgs.join(" "));
    println!("cargo:lib_dir={}", display_abs(&found.lib_dir));
}

fn display_abs(p: &Path) -> String {
    fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .display()
        .to_string()
}
