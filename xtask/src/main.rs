//! Project tasks: `cargo xtask <ci|trace|libshr|replay|mutants|soak|cross|schema|gen-reference|dist|release-check|release-notes|props|models|stress|fuzz>`.
//!
//! - `ci` runs the pull-request gate (TESTING 13.1) locally: format,
//!   clippy, the compile check of the fuzz targets, documentation, the
//!   tests, the fixed-trace replay, the P1-only build and its tests, the
//!   integration suite again on one CPU (the stress runs), the
//!   performance measurements in a release build, the compile check for
//!   the static target, and `trace --require P2`.
//!   `PINOUT_STRESS_RUNS` sets how many stress runs there are (default 2;
//!   0 skips them).
//! - `trace` prints the requirement/test matrix (TESTING 3.2);
//!   `--require P1` fails when a requirement of that priority
//!   (or a more important one) has no test. A `verifies:` tag that names
//!   no requirement always fails it.
//! - `soak` runs the soak and chaos suites (TESTING 10.2, 10.3) against a
//!   release build, for the given number of seconds each (default 60).
//! - `libshr` fetches and builds libshr at the revision in `libshr.rev`.
//! - `replay` replays the fixed Quint traces against the core (TESTING
//!   5.2); `--regen` rebuilds the fixed set with `quint`, `--fresh <n>`
//!   replays `n` new traces per model configuration.
//! - `mutants` builds the core with each model mutant switched on and
//!   checks that the conformance and invariant tests catch it.
//! - `schema` prints the JSON Schema of the config format (CFG-8), and
//!   `gen-reference` prints the config reference (docs/CONFIG.md, which a
//!   test keeps equal to it) rendered from the same
//!   table, as Markdown (NF-9).
//! - `cross [directory]` runs the current pinout against the previous
//!   release (`tests/compat/previous-release`), which it downloads, or
//!   against the release archive unpacked in `directory` (TESTING 14).
//! - `dist` builds the release archive; `release-check <tag>` and
//!   `release-notes <version>` serve the release workflow
//!   (docs/RELEASING.md).
//! - `props`, `models`, `stress [runs]` and `fuzz [secs]` are the nightly
//!   checks (`nightly.rs`, TESTING 13.1).

mod conformance;
mod cross;
mod dist;
mod nightly;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{env, fs};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let root = root();
    let result = match args.first().map(String::as_str) {
        Some("ci") => ci(&root),
        Some("trace") => trace(&root, &args[1..]),
        Some("libshr") => libshr(&root),
        Some("soak") => soak(&root, &args[1..]),
        Some("replay") => conformance::replay(&root, &args[1..]),
        Some("mutants") => conformance::mutants(&root, &args[1..]),
        Some("cross") => cross::cross(&root, args.get(1).map(String::as_str)),
        Some("schema") => schema(),
        Some("dist") => dist::dist(&root),
        Some("props") => nightly::props(&root),
        Some("models") => nightly::models(&root),
        Some("stress") => nightly::stress(&root, &args[1..]),
        Some("fuzz") => nightly::fuzz(&root, &args[1..]),
        Some("release-check") => match args.get(1) {
            Some(tag) => dist::release_check(&root, tag),
            None => Err("usage: cargo xtask release-check <tag>".into()),
        },
        Some("release-notes") => match args.get(1) {
            Some(version) => dist::release_notes(&root, version),
            None => Err("usage: cargo xtask release-notes <version>".into()),
        },
        Some("gen-reference") => {
            print!("{}", pinout_core::schema::reference_markdown());
            Ok(())
        }
        _ => Err(
            "usage: cargo xtask <ci | trace [--require P1|P2] [--missing] | libshr \
             | replay [--regen | --fresh <n>] [--seed <s>] | mutants [<name>…] \
             | soak [<seconds>] | cross [<directory>] | schema | gen-reference | dist \
             | release-check <tag> | release-notes <version> | props | models \
             | stress [<runs>] | fuzz [--list | <seconds> [<target>…]]>"
                .into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn schema() -> Result<(), String> {
    let text = serde_json::to_string_pretty(&pinout_core::schema::json_schema())
        .map_err(|e| e.to_string())?;
    println!("{text}");
    Ok(())
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn run(root: &Path, program: &str, args: &[&str]) -> Result<(), String> {
    run_env(root, program, args, &[])
}

fn run_env(root: &Path, program: &str, args: &[&str], env: &[(&str, &str)]) -> Result<(), String> {
    eprintln!("==> {program} {}", args.join(" "));
    let status = Command::new(program)
        .args(args)
        .envs(env.iter().copied())
        .current_dir(root)
        .status()
        .map_err(|e| format!("{program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} {} failed", args.join(" ")))
    }
}

/// The pull-request gate (TESTING 13.1), in the order of cost. Every step
/// must pass; nothing here needs `quint` or the network.
fn ci(root: &Path) -> Result<(), String> {
    let begun = std::time::Instant::now();
    let step = |name: &str, r: Result<(), String>| {
        eprintln!("==> [{:>5.0?}] {name}: done", begun.elapsed());
        r
    };
    step("format", run(root, "cargo", &["fmt", "--all", "--check"]))?;
    step(
        "clippy",
        run(
            root,
            "cargo",
            &[
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        ),
    )?;
    // The fuzz targets are their own workspace, which nothing above
    // builds: check that they still compile against the crates they fuzz.
    step(
        "fuzz targets compile",
        run(
            root,
            "cargo",
            &["check", "--manifest-path", "fuzz/Cargo.toml", "--bins"],
        ),
    )?;
    step(
        "documentation",
        run_env(
            root,
            "cargo",
            &["doc", "--workspace", "--no-deps"],
            &[("RUSTDOCFLAGS", "-Dwarnings")],
        ),
    )?;
    step("tests", run(root, "cargo", &["test", "--workspace"]))?;
    // The fixed Quint traces, replayed against the core (TESTING 5.2).
    step("fixed-trace replay", conformance::replay(root, &[]))?;
    // The P1-only binary (spec 14.1) and its own tests.
    step(
        "P1-only build",
        run(
            root,
            "cargo",
            &["build", "-p", "pinout", "--no-default-features"],
        ),
    )?;
    step(
        "P1-only tests",
        run(
            root,
            "cargo",
            &["test", "-p", "pinout", "--no-default-features"],
        ),
    )?;
    step("stress runs", stress(root))?;
    // The performance bounds (NF-3, NF-5) hold for a release build, one
    // measurement at a time.
    step(
        "performance",
        run(
            root,
            "cargo",
            &[
                "test",
                "--release",
                "-p",
                "pinout",
                "--test",
                "it",
                "--",
                "--ignored",
                "--test-threads=1",
                "--nocapture",
                "perf_",
            ],
        ),
    )?;
    // The static target (NF-1a): the sources compile for musl. The test
    // skips itself where that Rust target is not installed.
    step(
        "static-target check",
        run(
            root,
            "cargo",
            &[
                "test",
                "-p",
                "pinout",
                "--test",
                "cli",
                "--",
                "--ignored",
                "the_sources_compile_for_the_static_musl_target",
            ],
        ),
    )?;
    // The soak and chaos runs are not part of the gate: `cargo xtask soak`.
    step(
        "traceability",
        trace(root, &["--require".into(), "P2".into(), "--missing".into()]),
    )
}

/// The integration suite again, its tests in parallel on one CPU, so that
/// processes, pinout and the tests contend for it and timing races show
/// (TESTING 13.1). `PINOUT_STRESS_RUNS` sets the number of runs.
fn stress(root: &Path) -> Result<(), String> {
    let runs = match env::var("PINOUT_STRESS_RUNS") {
        Ok(s) if !s.trim().is_empty() => s
            .trim()
            .parse::<u32>()
            .map_err(|_| format!("PINOUT_STRESS_RUNS: `{s}` is not a number"))?,
        _ => 2,
    };
    stress_runs(root, runs)
}

/// `runs` runs of the integration suite, pinned to one CPU where
/// `taskset` can pin.
fn stress_runs(root: &Path, runs: u32) -> Result<(), String> {
    let test = ["cargo", "test", "-p", "pinout", "--test", "it"];
    let cpu = first_allowed_cpu();
    let pinned = cpu.as_ref().is_some_and(|c| {
        Command::new("taskset")
            .args(["-c", c, "true"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    });
    if runs > 0 && !pinned {
        eprintln!(
            "==> stress runs: `taskset` is not available; the runs are not pinned to one CPU"
        );
    }
    for n in 1..=runs {
        eprintln!("==> stress run {n} of {runs}");
        let result = match (&cpu, pinned) {
            (Some(c), true) => {
                let mut args = vec!["-c", c.as_str()];
                args.extend(test);
                run(root, "taskset", &args)
            }
            _ => run(root, test[0], &test[1..]),
        };
        result.map_err(|e| format!("stress run {n} of {runs}: {e}"))?;
    }
    Ok(())
}

/// The first CPU this process may run on, from `Cpus_allowed_list`: CPU 0
/// may not be among them in a container.
fn first_allowed_cpu() -> Option<String> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let list = status
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))?;
    let first: String = list
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    (!first.is_empty()).then_some(first)
}

/// The soak and chaos runs (TESTING 10.2, 10.3) against a release build:
/// `cargo xtask soak [seconds]`, 60 seconds each by default.
fn soak(root: &Path, args: &[String]) -> Result<(), String> {
    let secs = match args.first() {
        Some(s) => s
            .parse::<u64>()
            .map_err(|_| "soak [seconds]: not a number")?,
        None => 60,
    };
    run_env(
        root,
        "cargo",
        &[
            "test",
            "--release",
            "-p",
            "pinout",
            "--test",
            "it",
            "--",
            "--ignored",
            "--test-threads=1",
            "--nocapture",
            "soak::",
        ],
        &[("PINOUT_SOAK_SECS", &secs.to_string())],
    )
}

fn libshr(root: &Path) -> Result<(), String> {
    let rev =
        fs::read_to_string(root.join("libshr.rev")).map_err(|e| format!("libshr.rev: {e}"))?;
    let commit = rev
        .lines()
        .nth(1)
        .ok_or("libshr.rev: second line must be a commit")?
        .trim()
        .to_string();
    // In the cargo target directory, so that a build for another C
    // library (CARGO_TARGET_DIR set, docs/RELEASING.md) has its own.
    let target = env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let dir = target.join("libshr");
    let has_commit = |dir: &Path| {
        Command::new("git")
            .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
            .current_dir(dir)
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    // A clone left in `target` (by an earlier run, or restored by a CI
    // cache that trims `target`) may be missing the commit, or be broken:
    // fetch, and if the commit is still not there, clone again.
    if dir.join(".git").exists() && !has_commit(&dir) {
        let _ = run(&dir, "git", &["fetch", "--tags", "origin"]);
    }
    if !dir.join(".git").exists() || !has_commit(&dir) {
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&target).map_err(|e| e.to_string())?;
        let d = dir.to_string_lossy().to_string();
        run(
            root,
            "git",
            &["clone", "https://github.com/bkarr/libshr", &d],
        )?;
    }
    run(&dir, "git", &["checkout", "--detach", &commit, "--"])?;
    // libshr's makefiles name `gcc` themselves, so another compiler (a musl
    // or cross one) has to be given on make's command line, not only in the
    // environment.
    match std::env::var("CC") {
        Ok(cc) if !cc.is_empty() => {
            let ar = std::env::var("AR").unwrap_or_else(|_| "ar".into());
            run(&dir, "make", &["-C", "src", "clean"])?;
            run(&dir, "make", &["-C", "src", &format!("CC={cc}")])?;
            // The shared library is linked with the host `gcc` by
            // `lib/Makefile`; with another compiler only the archive is made.
            let _ = fs::remove_file(dir.join("lib/libshr.a"));
            let _ = fs::remove_file(dir.join("lib/libshr.so"));
            run(
                &dir,
                &ar,
                &[
                    "rcs",
                    "lib/libshr.a",
                    "src/shared_q.o",
                    "src/shared_map.o",
                    "src/shared_skiplist.o",
                    "src/shared.o",
                    "src/shared_int.o",
                ],
            )?;
        }
        _ => {
            run(&dir, "make", &["-C", "src"])?;
            run(&dir, "make", &["-C", "lib"])?;
        }
    }
    println!("LIBSHR_DIR={}", dir.display());
    Ok(())
}

/// One row of a requirements table: `| CFG-1 | P1 | text |`.
fn requirements(root: &Path) -> Result<Vec<(String, String)>, String> {
    let text = fs::read_to_string(root.join("docs/REQUIREMENTS.md")).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for line in text.lines() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        if let [_, id, pri, ..] = cells.as_slice() {
            let is_id = id.split_once('-').is_some_and(|(a, b)| {
                !a.is_empty()
                    && a.chars().all(|c| c.is_ascii_uppercase())
                    && b.starts_with(|c: char| c.is_ascii_digit())
            });
            if is_id && pri.len() == 2 && pri.starts_with('P') {
                out.push(((*id).to_string(), (*pri).to_string()));
            }
        }
    }
    Ok(out)
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let name = e.file_name();
        if p.is_dir() {
            if name != "target" && name != ".git" {
                rust_files(&p, out);
            }
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Expands `S-1 to S-4` using the order of the requirement tables.
fn expand(tag: &str, order: &[String]) -> Vec<String> {
    let mut ids = Vec::new();
    for part in tag.split(',') {
        let part = part.trim();
        if let Some((a, b)) = part.split_once(" to ") {
            let (ia, ib) = (
                order.iter().position(|x| x == a.trim()),
                order.iter().position(|x| x == b.trim()),
            );
            if let (Some(ia), Some(ib)) = (ia, ib) {
                if ia <= ib {
                    ids.extend(order[ia..=ib].iter().cloned());
                    continue;
                }
            }
        }
        ids.push(part.to_string());
    }
    ids
}

fn trace(root: &Path, args: &[String]) -> Result<(), String> {
    let reqs = requirements(root)?;
    let order: Vec<String> = reqs.iter().map(|(id, _)| id.clone()).collect();
    let mut files = Vec::new();
    rust_files(root, &mut files);
    let mut tests: BTreeMap<String, usize> = BTreeMap::new();
    let mut unknown: BTreeMap<String, PathBuf> = BTreeMap::new();
    for f in &files {
        let Ok(text) = fs::read_to_string(f) else {
            continue;
        };
        for line in text.lines() {
            let Some(rest) = line.trim().strip_prefix("/// verifies:") else {
                continue;
            };
            let ids = rest.split(';').next().unwrap_or_default();
            for id in expand(ids, &order) {
                if order.contains(&id) {
                    *tests.entry(id).or_default() += 1;
                } else if !id.is_empty() {
                    unknown.insert(id, f.clone());
                }
            }
        }
    }
    let require = args
        .iter()
        .position(|a| a == "--require")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let only_missing = args.iter().any(|a| a == "--missing");
    let mut gaps = Vec::new();
    let mut by_pri: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (id, pri) in &reqs {
        let n = tests.get(id).copied().unwrap_or(0);
        let e = by_pri.entry(pri.clone()).or_default();
        e.1 += 1;
        if n > 0 {
            e.0 += 1;
        }
        if n == 0 && require.as_ref().is_some_and(|r| pri <= r) {
            gaps.push(id.clone());
        }
        if !only_missing || n == 0 {
            println!(
                "{id:<8} {pri}  {}",
                if n == 0 {
                    "-".to_string()
                } else {
                    n.to_string()
                }
            );
        }
    }
    for (pri, (covered, total)) in &by_pri {
        eprintln!("{pri}: {covered}/{total} requirements have a tagged test");
    }
    for (id, f) in &unknown {
        eprintln!("error: unknown requirement id `{id}` in {}", f.display());
    }
    if !unknown.is_empty() {
        let ids: Vec<&str> = unknown.keys().map(String::as_str).collect();
        return Err(format!(
            "`verifies:` tags name no requirement: {}",
            ids.join(", ")
        ));
    }
    if gaps.is_empty() {
        Ok(())
    } else {
        Err(format!("no test verifies: {}", gaps.join(", ")))
    }
}
