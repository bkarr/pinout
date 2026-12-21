//! The nightly checks (TESTING 13.1), each a command, so that what the
//! nightly workflow runs can be run here the same way:
//!
//! - `props`: every property test of the core at nightly scale.
//! - `models`: every Quint configuration, checked exhaustively with TLC;
//!   `tap_nohold` must still show the reordering it is known for.
//! - `stress [n]`: the integration suite, pinned to one CPU, `n` times.
//! - `fuzz [secs] [target…]`: each fuzz target for `secs` seconds, with
//!   AddressSanitizer; `fuzz --list` prints the targets as JSON.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

/// Cases of `core_props`, of the other proptest suites, and random walks
/// of each tap configuration, at nightly scale (the gate runs 512, 256
/// and 200).
const CORE_CASES: &str = "100000";
const PROPTEST_CASES: &str = "10000";
const TAP_WALKS: &str = "5000";

pub fn props(root: &Path) -> Result<(), String> {
    crate::run_env(
        root,
        "cargo",
        &["test", "--release", "-p", "pinout-core"],
        &[
            ("PINOUT_CORE_CASES", CORE_CASES),
            ("PROPTEST_CASES", PROPTEST_CASES),
            ("PINOUT_TAP_WALKS", TAP_WALKS),
        ],
    )
}

/// A configuration of a model: its file, its module, the invariant, and
/// whether a violation is what the model says (`tap_nohold` reorders).
struct Check {
    file: &'static str,
    module: &'static str,
    invariant: &'static str,
    violated: bool,
}

const fn ok(file: &'static str, module: &'static str) -> Check {
    Check {
        file,
        module,
        invariant: "safety",
        violated: false,
    }
}

/// Every configuration at the end of the three model files
/// (spec/README.md), smallest first.
const CHECKS: &[Check] = &[
    ok("lifecycle.qnt", "lc_one"),
    ok("lifecycle.qnt", "lc_stages"),
    ok("lifecycle.qnt", "lc_critical"),
    ok("lifecycle.qnt", "lc_never"),
    ok("lifecycle.qnt", "lc_wide"),
    ok("reload.qnt", "rl_roll"),
    ok("reload.qnt", "rl_cmds"),
    ok("reload.qnt", "rl_change"),
    ok("reload.qnt", "rl_two"),
    ok("reload.qnt", "rl_overlay"),
    ok("reload.qnt", "rl_full"),
    ok("tap.qnt", "tap_small"),
    ok("tap.qnt", "tap_restarts"),
    ok("tap.qnt", "tap_3w"),
    ok("tap.qnt", "tap_hold"),
    ok("tap.qnt", "tap_2w3i"),
    Check {
        file: "tap.qnt",
        module: "tap_nohold",
        invariant: "fifoPerWriter",
        violated: true,
    },
];

/// The modules a model file ends with, which `CHECKS` must all list.
fn modules_in(text: &str) -> Vec<&str> {
    text.lines()
        .filter_map(|l| l.strip_prefix("module "))
        .filter_map(|l| l.split_whitespace().next())
        .collect()
}

pub fn models(root: &Path) -> Result<(), String> {
    let spec = root.join("spec");
    let quint = std::env::var("QUINT").unwrap_or_else(|_| "quint".to_owned());
    // A configuration added to a model and not here would go unchecked.
    for file in ["lifecycle.qnt", "reload.qnt", "tap.qnt"] {
        let text = fs::read_to_string(spec.join(file)).map_err(|e| format!("{file}: {e}"))?;
        for module in modules_in(&text).into_iter().skip(1) {
            if !CHECKS.iter().any(|c| c.file == file && c.module == module) {
                return Err(format!(
                    "{file}: configuration `{module}` is not in xtask/src/nightly.rs"
                ));
            }
        }
        crate::run(&spec, &quint, &["typecheck", file])?;
    }
    let mut failed = Vec::new();
    for c in CHECKS {
        let begun = Instant::now();
        // A violation the model expects is shown by simulation, which
        // finds it in moments; TLC is for the configurations that hold.
        let args: Vec<&str> = if c.violated {
            vec![
                "run",
                c.file,
                "--main",
                c.module,
                "--invariant",
                c.invariant,
                "--max-steps",
                "60",
                "--max-samples",
                "20000",
            ]
        } else {
            vec![
                "verify",
                c.file,
                "--main",
                c.module,
                "--backend",
                "tlc",
                "--invariant",
                c.invariant,
            ]
        };
        eprintln!("==> {quint} {}", args.join(" "));
        let out = Command::new(&quint)
            .args(&args)
            .current_dir(&spec)
            .output()
            .map_err(|e| format!("{quint}: {e} (install it, or set QUINT)"))?;
        let text = String::from_utf8_lossy(&out.stdout);
        // TLC's last count is the total; the earlier ones are progress.
        let states = text
            .lines()
            .rev()
            .find(|l| l.contains("distinct states found"))
            .unwrap_or("")
            .trim();
        // Quint prints this, from simulation and from TLC alike, only when
        // it found a counterexample; any other failure means the checker
        // did not run (a missing or too old Java, a download that failed),
        // and says nothing about the model.
        let found = text.contains("[violation]");
        if !out.status.success() && !found {
            eprintln!("{text}\n{}", String::from_utf8_lossy(&out.stderr));
            return Err(format!(
                "{}: the model checker did not run (above); TLC needs Java 21 or later",
                c.module
            ));
        }
        let verdict = match (c.violated, out.status.success()) {
            (false, true) => "holds",
            (true, false) => "violated, as the model says",
            (false, false) => {
                failed.push(format!("{}: `{}` violated", c.module, c.invariant));
                eprintln!("{text}\n{}", String::from_utf8_lossy(&out.stderr));
                "VIOLATED"
            }
            (true, true) => {
                failed.push(format!(
                    "{}: `{}` no longer violated; the model changed",
                    c.module, c.invariant
                ));
                "not violated (expected a violation)"
            }
        };
        eprintln!(
            "    {:<12} {:<14} {verdict} in {:.0?}. {states}",
            c.module,
            c.invariant,
            begun.elapsed()
        );
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("\n"))
    }
}

pub fn stress(root: &Path, args: &[String]) -> Result<(), String> {
    let runs = match args.first() {
        Some(n) => n
            .parse::<u32>()
            .map_err(|_| format!("stress [runs]: `{n}` is not a number"))?,
        None => 100,
    };
    crate::stress_runs(root, runs)
}

/// The fuzz targets: the files of `fuzz/fuzz_targets/`.
fn fuzz_targets(root: &Path) -> Result<Vec<String>, String> {
    let dir = root.join("fuzz/fuzz_targets");
    let mut out: Vec<String> = fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".rs"))
                .map(str::to_owned)
        })
        .collect();
    out.sort();
    Ok(out)
}

/// `fuzz [--list | secs [target…]]`. Each target starts from its seeds
/// (`fuzz/seeds/<target>`, read only) and the working corpus
/// (`fuzz/corpus/<target>`, which libFuzzer adds to). A crash fails the
/// run; libFuzzer prints the input, and leaves it in `fuzz/artifacts/`.
pub fn fuzz(root: &Path, args: &[String]) -> Result<(), String> {
    let all = fuzz_targets(root)?;
    if args.first().map(String::as_str) == Some("--list") {
        println!(
            "{}",
            serde_json::to_string(&all).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    let secs = match args.first() {
        Some(s) => s
            .parse::<u64>()
            .map_err(|_| format!("fuzz [secs]: `{s}` is not a number"))?,
        None => 60,
    };
    let chosen: Vec<String> = if args.len() > 1 {
        args[1..].to_vec()
    } else {
        all.clone()
    };
    for t in &chosen {
        if !all.contains(t) {
            return Err(format!("no fuzz target `{t}` (fuzz/fuzz_targets/)"));
        }
    }
    let toolchain = std::env::var("PINOUT_FUZZ_TOOLCHAIN").unwrap_or_else(|_| "+nightly".into());
    let time = format!("-max_total_time={secs}");
    let mut failed = Vec::new();
    for t in &chosen {
        let corpus = format!("fuzz/corpus/{t}");
        fs::create_dir_all(root.join(&corpus)).map_err(|e| e.to_string())?;
        let seeds = format!("fuzz/seeds/{t}");
        let mut run_args = vec![toolchain.as_str(), "fuzz", "run", t.as_str(), &corpus];
        if root.join(&seeds).is_dir() {
            run_args.push(&seeds);
        }
        // Memory: AddressSanitizer's own bookkeeping grows over a long
        // run (the `expr` target reached libFuzzer's default 2 GB limit on
        // the process after an hour, while staying at 35 MB without the
        // sanitizer). The limit on the process is raised to leave room for
        // that; a single allocation is still held to 2 GB, so an input
        // that makes the code allocate without bound still fails the run,
        // and LeakSanitizer still reports leaks.
        run_args.extend([
            "--",
            &time,
            "-print_final_stats=1",
            "-rss_limit_mb=4096",
            "-malloc_limit_mb=2048",
        ]);
        if let Err(e) = crate::run(root, "cargo", &run_args) {
            failed.push(format!("{t}: {e}"));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "fuzz targets failed (inputs in fuzz/artifacts/):\n  {}",
            failed.join("\n  ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_configurations_are_read_from_the_file() {
        let text = "module tap {\n}\nmodule tap_small {\n  import tap(N = 1).*\n}\n";
        assert_eq!(modules_in(text), ["tap", "tap_small"]);
    }
}
