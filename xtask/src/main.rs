//! Project tasks: `cargo xtask <ci|trace|libshr|replay|mutants>`.
//!
//! - `ci` runs the pull-request gate (TESTING 13.1) locally.
//! - `trace` prints the requirement/test matrix (TESTING 3.2);
//!   `--require P1` fails when a requirement of that priority
//!   (or a more important one) has no test.
//! - `libshr` fetches and builds libshr at the revision in `libshr.rev`.
//! - `replay` replays the fixed Quint traces against the core (TESTING
//!   5.2); `--regen` rebuilds the fixed set with `quint`, `--fresh <n>`
//!   replays `n` new traces per model configuration.
//! - `mutants` builds the core with each model mutant switched on and
//!   checks that the conformance and invariant tests catch it.

mod conformance;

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
        Some("replay") => conformance::replay(&root, &args[1..]),
        Some("mutants") => conformance::mutants(&root, &args[1..]),
        _ => Err(
            "usage: cargo xtask <ci | trace [--require P1|P2] [--missing] | libshr \
             | replay [--regen | --fresh <n>] [--seed <s>] | mutants [<name>…]>"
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

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn run(root: &Path, program: &str, args: &[&str]) -> Result<(), String> {
    eprintln!("==> {program} {}", args.join(" "));
    let status = Command::new(program)
        .args(args)
        .current_dir(root)
        .status()
        .map_err(|e| format!("{program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} {} failed", args.join(" ")))
    }
}

fn ci(root: &Path) -> Result<(), String> {
    run(root, "cargo", &["fmt", "--all", "--check"])?;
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
    )?;
    run(root, "cargo", &["test", "--workspace"])?;
    run(root, "cargo", &["test", "--workspace", "--", "--ignored"])?;
    run(
        root,
        "cargo",
        &["build", "-p", "pinout", "--no-default-features"],
    )?;
    trace(root, &[])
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
    let dir = root.join("target/libshr");
    if !dir.join(".git").exists() {
        fs::create_dir_all(root.join("target")).map_err(|e| e.to_string())?;
        let d = dir.to_string_lossy().to_string();
        run(
            root,
            "git",
            &["clone", "https://github.com/bkarr/libshr", &d],
        )?;
    }
    run(&dir, "git", &["fetch", "--tags", "origin"])?;
    run(&dir, "git", &["checkout", "--detach", &commit])?;
    run(&dir, "make", &["-C", "src"])?;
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
        eprintln!("warning: unknown requirement id `{id}` in {}", f.display());
    }
    if gaps.is_empty() {
        Ok(())
    } else {
        Err(format!("no test verifies: {}", gaps.join(", ")))
    }
}
