//! Model conformance tasks (DESIGN 15.3, TESTING 5.2).
//!
//! Traces come from `quint run --mbt --out-itf` over `spec/lifecycle.qnt`,
//! `spec/reload.qnt` and `spec/tap.qnt`. Plain random simulation of a model's `step`
//! mostly ends in an early crash or shutdown, so the traces are drawn
//! from a *guided* step instead: the same actions of the same model,
//! chosen with a bias towards getting the application up and then
//! exercising commands, faults and reloads. Every guided trace is a trace
//! of the model.

use std::fs;
use std::path::Path;
use std::process::Command;

/// The configurations of `spec/lifecycle.qnt` (its `lc_*` modules), with
/// the same constants. Keep in step with that file and with
/// `crates/pinout-core/tests/conformance/lifecycle.rs`.
const LIFECYCLE: &[(&str, &str)] = &[
    (
        "lc_one",
        "SLOTS = Set(0), STAGE_OF = Map(0 -> 0), NSTAGES = 1, CRITICAL = Set(), \
         POLICY = \"always\", GIVE_UP = 2, MAX_FAULTS = 2, MAX_CMDS = 3",
    ),
    (
        "lc_stages",
        "SLOTS = Set(0, 1), STAGE_OF = Map(0 -> 0, 1 -> 1), NSTAGES = 2, CRITICAL = Set(), \
         POLICY = \"always\", GIVE_UP = 2, MAX_FAULTS = 2, MAX_CMDS = 2",
    ),
    (
        "lc_critical",
        "SLOTS = Set(0, 1), STAGE_OF = Map(0 -> 0, 1 -> 1), NSTAGES = 2, CRITICAL = Set(0), \
         POLICY = \"always\", GIVE_UP = 1, MAX_FAULTS = 2, MAX_CMDS = 2",
    ),
    (
        "lc_never",
        "SLOTS = Set(0, 1), STAGE_OF = Map(0 -> 0, 1 -> 1), NSTAGES = 2, CRITICAL = Set(1), \
         POLICY = \"never\", GIVE_UP = 2, MAX_FAULTS = 2, MAX_CMDS = 2",
    ),
    (
        "lc_wide",
        "SLOTS = Set(0, 1, 2), STAGE_OF = Map(0 -> 0, 1 -> 1, 2 -> 1), NSTAGES = 2, \
         CRITICAL = Set(), POLICY = \"always\", GIVE_UP = 2, MAX_FAULTS = 2, MAX_CMDS = 2",
    ),
];

const GUIDED: &str = r#"
  // Actions that move startup and shutdown forward, without faults.
  action calm = any {
    createObjects, onReady, stageReady, stopStage, stageStopped, onExit,
    nondet s = SLOTS.oneOf()
    any { check(s, true), die(s), dispatch(s), opDone(s), backoffFire(s) },
  }
  // Faults, commands and their consequences.
  action busy = any {
    onExit, onReady,
    nondet s = SLOTS.oneOf()
    any { backoffFire(s), dispatch(s), opDone(s), crash(s), die(s), check(s, true), check(s, false) },
    nondet s = SLOTS.oneOf()
    nondet op = Set("stop", "start", "restart").oneOf()
    command(s, op),
    nondet s = SLOTS.oneOf()
    any { dispatch(s), opDone(s), backoffFire(s), die(s), check(s, true) },
  }
  action guided =
    if (v.app == "running") any { busy, busy, busy, busy, busy, busy, busy, busy, calm, calm, step }
    else any { calm, calm, calm, calm, calm, calm, calm, calm, calm, calm, calm, calm, busy, step }
"#;

/// The configurations of `spec/reload.qnt` (its `rl_*` modules), with the
/// same constants. Keep in step with that file and with
/// `crates/pinout-core/tests/conformance/reload.rs`.
const RL_ABC: &str = r#"GROUPS = Set("a", "b", "c"), MAXC = 2"#;
const RL_C0: &str = r#"{ objs: Set("q1", "q2"), groups: Set("a", "b"), defs: Map(
        "a" -> { ver: 0, uses: Set("q1", "q2"), count: 2 },
        "b" -> { ver: 0, uses: Set("q2"), count: 1 },
        "c" -> { ver: 0, uses: Set(), count: 0 }) }"#;
const RL_C1: &str = r#"{ objs: Set("q1", "q3"), groups: Set("a", "c"), defs: Map(
        "a" -> { ver: 1, uses: Set("q1", "q3"), count: 2 },
        "b" -> { ver: 0, uses: Set(), count: 0 },
        "c" -> { ver: 0, uses: Set("q3"), count: 1 }) }"#;
const RL_C2: &str = r#"{ objs: Set("q1", "q3"), groups: Set("a", "c"), defs: Map(
        "a" -> { ver: 1, uses: Set("q1", "q3"), count: 1 },
        "b" -> { ver: 0, uses: Set(), count: 0 },
        "c" -> { ver: 0, uses: Set("q3"), count: 2 }) }"#;

const RL_O0: &str = r#"{ objs: Set("q1"), groups: Set("a"), defs: Map(
        "a" -> { ver: 0, uses: Set("q1"), count: 2 },
        "d" -> { ver: 0, uses: Set(), count: 0 }) }"#;
const RL_O1: &str = r#"{ objs: Set("q1", "q2"), groups: Set("a", "d"), defs: Map(
        "a" -> { ver: 1, uses: Set("q1", "q2"), count: 2 },
        "d" -> { ver: 0, uses: Set("q2"), count: 1 }) }"#;

fn reload_configs() -> Vec<(&'static str, String)> {
    vec![
        (
            "rl_change",
            format!(
                "{RL_ABC}, CFGS = [{RL_C0}, {RL_C1}], \
                 BATCH = 2, MIN_READY = 1, MAX_FAULTS = 1, MAX_CMDS = 1"
            ),
        ),
        (
            "rl_two",
            format!(
                "{RL_ABC}, CFGS = [{RL_C0}, {RL_C1}, {RL_C2}], \
                 BATCH = 2, MIN_READY = 1, MAX_FAULTS = 1, MAX_CMDS = 0"
            ),
        ),
        (
            "rl_roll",
            r#"GROUPS = Set("a"), MAXC = 3, CFGS = [
                { objs: Set("q1"), groups: Set("a"), defs: Map("a" -> { ver: 0, uses: Set("q1"), count: 3 }) },
                { objs: Set("q1"), groups: Set("a"), defs: Map("a" -> { ver: 1, uses: Set("q1"), count: 3 }) }],
                BATCH = 1, MIN_READY = 2, MAX_FAULTS = 1, MAX_CMDS = 1"#
                .to_string(),
        ),
        // Not a module of spec/reload.qnt: `rl_roll` with two operator
        // commands. With MAX_CMDS <= 1, as in every configuration of
        // the file, `startCmd` is never enabled (a slot is stopped only
        // by `stopCmd`, which uses up the one command), so the traces
        // of those configurations cannot cover it.
        (
            "rl_cmds",
            r#"GROUPS = Set("a"), MAXC = 3, CFGS = [
                { objs: Set("q1"), groups: Set("a"), defs: Map("a" -> { ver: 0, uses: Set("q1"), count: 3 }) },
                { objs: Set("q1"), groups: Set("a"), defs: Map("a" -> { ver: 1, uses: Set("q1"), count: 3 }) }],
                BATCH = 1, MIN_READY = 2, MAX_FAULTS = 1, MAX_CMDS = 2"#
                .to_string(),
        ),
        (
            "rl_full",
            format!(
                "{RL_ABC}, CFGS = [{RL_C0}, {RL_C1}, {RL_C2}], \
                 BATCH = 2, MIN_READY = 1, MAX_FAULTS = 2, MAX_CMDS = 1"
            ),
        ),
        // The replay applies and removes a real overlay for it.
        (
            "rl_overlay",
            format!(
                "GROUPS = Set(\"a\", \"d\"), MAXC = 2, \
                 CFGS = [{RL_O0}, {RL_O1}, {RL_O0}, {RL_O1}], \
                 BATCH = 1, MIN_READY = 1, MAX_FAULTS = 1, MAX_CMDS = 1"
            ),
        ),
    ]
}

/// The guided step of the reload model. `destroyObj` is taken only when
/// no exit is waiting to be reported: the model destroys an object as
/// soon as no process that uses it is alive, while the core, which hears
/// of a death only through `onExit`, waits for that. Every trace with
/// this restriction is still a trace of the model.
const RELOAD_GUIDED: &str = r#"
  action destroyKnown = all { v.exits.size() == 0, destroyObj }
  // Actions that move startup, a reload and shutdown forward.
  action calm = any {
    startupDone, onExit, finishShutdown, stutter,
    reloadRemove, removeDone, rollDone, reloadScale, reloadAdd, destroyKnown, destroyDone,
    nondet g = GROUPS.oneOf()
    rollStep(g),
    nondet sl = SLOTS.oneOf()
    any { ready(sl), die(sl), backoffFire(sl) },
  }
  // Faults and commands.
  action busy = any {
    onExit, reloadCmd,
    nondet sl = SLOTS.oneOf()
    any { crash(sl), stopCmd(sl), startCmd(sl), die(sl), ready(sl), backoffFire(sl) },
  }
  action guided =
    if (v.app == "running")
      any { calm, calm, calm, calm, calm, calm, busy, busy, busy, reloadCmd, reloadCmd, reloadCmd, shutdown }
    else calm
"#;

/// The configurations of `spec/tap.qnt` (its `tap_*` modules), with the
/// same constants, and the invariant each must keep: `tap_nohold` is
/// expected to violate `fifoPerWriter`, so its traces are drawn under
/// every other invariant. Keep in step with that file and with
/// `crates/pinout-core/tests/conformance/tap.rs`.
const TAP: &[(&str, &str, &str)] = &[
    (
        "tap_hold",
        r#"WRITERS = Set("a", "b"), N_ITEMS = 2, USE_HOLD = true, MAX_RESTARTS = 1"#,
        "safety",
    ),
    (
        "tap_nohold",
        r#"WRITERS = Set("a", "b"), N_ITEMS = 2, USE_HOLD = false, MAX_RESTARTS = 1"#,
        "safetyUnordered",
    ),
    (
        "tap_small",
        r#"WRITERS = Set("a"), N_ITEMS = 2, USE_HOLD = true, MAX_RESTARTS = 0"#,
        "safety",
    ),
    (
        "tap_restarts",
        r#"WRITERS = Set("a"), N_ITEMS = 3, USE_HOLD = true, MAX_RESTARTS = 2"#,
        "safety",
    ),
    (
        "tap_3w",
        r#"WRITERS = Set("a", "b", "c"), N_ITEMS = 1, USE_HOLD = true, MAX_RESTARTS = 1"#,
        "safety",
    ),
    (
        "tap_2w3i",
        r#"WRITERS = Set("a", "b"), N_ITEMS = 3, USE_HOLD = true, MAX_RESTARTS = 2"#,
        "safety",
    ),
];

/// The guided step of the tap model: traffic, the protocol and restarts
/// in proportions that get most runs through a whole tap and untap.
const TAP_GUIDED: &str = r#"
  val safetyUnordered: bool = all {
    noDuplicates, copyOrdered, conservation, noStranded, cleanAfterUntap, copyFromTee, canProgress,
  }
  action traffic = any {
    nondet w = WRITERS.oneOf()
    any { write(w), handle(w), handle(w) },
    teeTake, consume,
    nondet keep = Set(true, true, false).oneOf()
    teeForward(keep),
  }
  action protocol = any {
    startTap, tapComplete, startUntap, holdComplete, drainComplete,
    switchComplete, releaseComplete, drainAfterSwitch, stutter,
  }
  action fault =
    nondet w = WRITERS.oneOf()
    restart(w)
  action lose =
    nondet w = WRITERS.oneOf()
    loseChannel(w)
  action recover =
    nondet w = WRITERS.oneOf()
    relaunch(w)
  action guided = any {
    traffic, traffic, traffic, traffic, protocol, protocol, protocol, fault, lose, recover, recover, step,
  }
"#;

/// The mutants of `spec/README.md`, as `cfg(mutant = "…")` switches in
/// the core, and whether the model's invariants catch them.
const MUTANTS: &[(&str, &str, bool)] = &[
    (
        "shutdown_relaunch",
        "shutdown lets an in-progress `restart` relaunch",
        true,
    ),
    (
        "stop_keeps_backoff",
        "`stop` doesn't cancel a backoff timer",
        true,
    ),
    (
        "ready_ignores_gen",
        "readiness results not checked against the generation",
        true,
    ),
    (
        "backoff_fires_in_shutdown",
        "backoff timers still fire during shutdown",
        true,
    ),
    (
        "failed_start_no_stop",
        "a failed start goes to backoff without stopping its process",
        true,
    ),
    (
        "stage_started_early",
        "a stage counts as started before its slots are ready",
        true,
    ),
    (
        "critical_no_shutdown",
        "a failed critical slot doesn't shut down",
        true,
    ),
    // Harmless in the model: backoff can't fire during shutdown, so the
    // two rules back each other up. The replay still sees the state
    // differ, so it is reported, but a survivor is not an error.
    (
        "exit_in_shutdown_follows_policy",
        "an exit during shutdown follows the restart policy",
        false,
    ),
    // spec/reload.qnt.
    (
        "destroy_ignores_live",
        "reload: objects destroyed once no definition uses them (ignoring live processes)",
        true,
    ),
    (
        "objects_after_install",
        "reload: objects created after the new definitions are installed",
        true,
    ),
    (
        "batch_ignores_min_ready",
        "reload: rolling batch not capped by min_ready",
        true,
    ),
    (
        "shutdown_keeps_reload",
        "reload: shutdown doesn't abandon the reload in progress",
        true,
    ),
    (
        "roll_deletes_slots",
        "reload: a rolling restart deletes and recreates slots",
        true,
    ),
    (
        "reload_done_early",
        "reload: a reload completes before its slots are up",
        true,
    ),
    // Harmless in the model: a removed group's slots are never
    // relaunched, and rolling touches installed groups only.
    (
        "roll_before_removed_exit",
        "reload: rolling starts before removed groups have exited",
        false,
    ),
    // Reachable, though rarely (about one guided trace in a thousand): a
    // reload that shrinks a group installs the new count at `reloadCmd`,
    // and a slot beyond it that is in backoff can fire before
    // `reloadScale` deletes it. The traces pinned in
    // `tests/conformance/traces/reload/pinned/` take that path.
    (
        "backoff_ignores_config",
        "reload: backoff relaunches slots no longer in the config",
        true,
    ),
    // spec/tap.qnt.
    (
        "relaunch_acked_settings",
        "tap: a relaunched writer gets the last acknowledged settings, not the desired ones",
        true,
    ),
    (
        "dead_messages_outstanding",
        "tap: messages to a process that has died stay outstanding",
        true,
    ),
    (
        "untap_no_hold",
        "tap: an ordered untap switches the writers back without holding them",
        true,
    ),
    // Not in the model, whose `restart` is one step: a writer whose
    // channel closed writes on until it exits. Caught by core_props.
    (
        "tap_ignores_closed_writer",
        "tap: a step completes while a writer with a closed channel still runs",
        true,
    ),
];

fn arg<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn quint() -> String {
    std::env::var("QUINT").unwrap_or_else(|_| "quint".to_string())
}

fn quint_run(dir: &Path, main: &str, name: &str, samples: u32, seed: &str) -> Result<(), String> {
    quint_run_with(dir, main, name, samples, seed, "safety", "80")
}

fn quint_run_with(
    dir: &Path,
    main: &str,
    name: &str,
    samples: u32,
    seed: &str,
    invariant: &str,
    max_steps: &str,
) -> Result<(), String> {
    let out = format!("{name}_{{seq}}.itf.json");
    let n = samples.to_string();
    let args = [
        "run",
        "guided.qnt",
        "--main",
        main,
        "--step",
        "guided",
        "--mbt",
        "--out-itf",
        &out,
        "--max-steps",
        max_steps,
        "--max-samples",
        &n,
        "--n-traces",
        &n,
        "--seed",
        seed,
        "--invariant",
        invariant,
    ];
    eprintln!("==> quint {}", args.join(" "));
    let status = Command::new(quint())
        .args(args)
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("quint: {e} (install it, or set QUINT)"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("quint run failed for {name}"))
    }
}

/// Writes the guided modules next to a copy of the model and runs the
/// simulator: `samples` traces of each configuration into `dir`.
fn generate(root: &Path, dir: &Path, samples: u32, seed: &str) -> Result<(), String> {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    fs::copy(root.join("spec/lifecycle.qnt"), dir.join("lifecycle.qnt"))
        .map_err(|e| format!("spec/lifecycle.qnt: {e}"))?;
    let mut text = String::from("// Generated by `cargo xtask replay`. Do not edit.\n");
    for (name, consts) in LIFECYCLE {
        text.push_str(&format!(
            "module g_{name} {{\n  import lifecycle({consts}).* from \"./lifecycle\"\n{GUIDED}}}\n\n"
        ));
    }
    fs::write(dir.join("guided.qnt"), text).map_err(|e| e.to_string())?;
    for (name, _) in LIFECYCLE {
        quint_run(dir, &format!("g_{name}"), name, samples, seed)?;
    }
    Ok(())
}

/// The same for `spec/reload.qnt`.
fn generate_reload(root: &Path, dir: &Path, samples: u32, seed: &str) -> Result<(), String> {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    fs::copy(root.join("spec/reload.qnt"), dir.join("reload.qnt"))
        .map_err(|e| format!("spec/reload.qnt: {e}"))?;
    let configs = reload_configs();
    let mut text = String::from("// Generated by `cargo xtask replay`. Do not edit.\n");
    for (name, consts) in &configs {
        text.push_str(&format!(
            "module g_{name} {{\n  import reload({consts}).* from \"./reload\"\n{RELOAD_GUIDED}}}\n\n"
        ));
    }
    fs::write(dir.join("guided.qnt"), text).map_err(|e| e.to_string())?;
    for (name, _) in &configs {
        quint_run(dir, &format!("g_{name}"), name, samples, seed)?;
    }
    Ok(())
}

/// The same for `spec/tap.qnt`.
fn generate_tap(root: &Path, dir: &Path, samples: u32, seed: &str) -> Result<(), String> {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    fs::copy(root.join("spec/tap.qnt"), dir.join("tap.qnt"))
        .map_err(|e| format!("spec/tap.qnt: {e}"))?;
    let mut text = String::from("// Generated by `cargo xtask replay`. Do not edit.\n");
    for (name, consts, _) in TAP {
        text.push_str(&format!(
            "module g_{name} {{\n  import tap({consts}).* from \"./tap\"\n{TAP_GUIDED}}}\n\n"
        ));
    }
    fs::write(dir.join("guided.qnt"), text).map_err(|e| e.to_string())?;
    for (name, _, invariant) in TAP {
        quint_run_with(
            dir,
            &format!("g_{name}"),
            name,
            samples,
            seed,
            invariant,
            "160",
        )?;
    }
    Ok(())
}

fn cargo_test(root: &Path, extra: &[&str], env: &[(&str, &str)]) -> Result<(), String> {
    cargo_test_in(root, &[], extra, env)
}

/// As `cargo_test`, with `profile` (`--release`) before the test name.
fn cargo_test_in(
    root: &Path,
    profile: &[&str],
    extra: &[&str],
    env: &[(&str, &str)],
) -> Result<(), String> {
    let mut args = vec!["test"];
    args.extend_from_slice(profile);
    args.extend(["-p", "pinout-core", "--test", "conformance", "--"]);
    args.extend_from_slice(extra);
    eprintln!("==> cargo {}", args.join(" "));
    let mut cmd = Command::new("cargo");
    cmd.args(&args).current_dir(root);
    for (k, v) in env {
        cmd.env(k, v);
    }
    match cmd.status() {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err("conformance tests failed".into()),
        Err(e) => Err(format!("cargo: {e}")),
    }
}

pub fn replay(root: &Path, args: &[String]) -> Result<(), String> {
    let dir = root.join("target/itf");
    let dir_s = dir.to_string_lossy().to_string();
    let rl_dir = root.join("target/itf-reload");
    let rl_dir_s = rl_dir.to_string_lossy().to_string();
    let tap_dir = root.join("target/itf-tap");
    let tap_dir_s = tap_dir.to_string_lossy().to_string();
    let seed = arg(args, "--seed");
    if args.iter().any(|a| a == "--regen") {
        let samples = arg(args, "--samples")
            .and_then(|n| n.parse().ok())
            .unwrap_or(400);
        generate(root, &dir, samples, seed.unwrap_or("0x70696e"))?;
        generate_reload(root, &rl_dir, samples, seed.unwrap_or("0x70696e"))?;
        generate_tap(root, &tap_dir, samples, seed.unwrap_or("0x70696e"))?;
        let keep = arg(args, "--keep").unwrap_or("24");
        cargo_test(
            root,
            &["--ignored", "regenerate_fixed_traces"],
            &[
                ("PINOUT_ITF_DIR", &dir_s),
                ("PINOUT_RELOAD_ITF_DIR", &rl_dir_s),
                ("PINOUT_TAP_ITF_DIR", &tap_dir_s),
                ("PINOUT_ITF_KEEP", keep),
            ],
        )?;
    } else if let Some(n) = arg(args, "--fresh") {
        let samples = n.parse().map_err(|_| "--fresh <n>: not a number")?;
        let fresh = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_secs());
        let fresh = format!("0x{fresh:x}");
        let seed = seed.unwrap_or(&fresh);
        eprintln!("seed {seed}");
        generate(root, &dir, samples, seed)?;
        generate_reload(root, &rl_dir, samples, seed)?;
        generate_tap(root, &tap_dir, samples, seed)?;
        // Thousands of traces: a release build replays them three times
        // faster than the gate's debug build.
        return cargo_test_in(
            root,
            &["--release"],
            &["--ignored", "fresh_traces_replay"],
            &[
                ("PINOUT_ITF_DIR", &dir_s),
                ("PINOUT_RELOAD_ITF_DIR", &rl_dir_s),
                ("PINOUT_TAP_ITF_DIR", &tap_dir_s),
            ],
        );
    }
    cargo_test(root, &[], &[])
}

/// Mutant parity: with a mutant switched on, the core's tests must fail.
pub fn mutants(root: &Path, args: &[String]) -> Result<(), String> {
    let target = root.join("target/mutants");
    let mut survivors = Vec::new();
    for (name, what, must_fail) in MUTANTS {
        if !args.is_empty() && !args.iter().any(|a| a == name) {
            continue;
        }
        eprintln!("==> mutant `{name}`: {what}");
        let flags = format!("--cfg mutant=\"{name}\"");
        let out = Command::new("cargo")
            .args([
                "test",
                "-p",
                "pinout-core",
                "--no-fail-fast",
                "--test",
                "conformance",
                "--test",
                "lifecycle",
                "--test",
                "core_props",
                "--test",
                "reload",
                "--test",
                "managed",
                "--test",
                "tap",
            ])
            .current_dir(root)
            .env("RUSTFLAGS", &flags)
            .env("CARGO_TARGET_DIR", &target)
            .env("PROPTEST_CASES", "64")
            .output()
            .map_err(|e| format!("cargo: {e}"))?;
        let text = String::from_utf8_lossy(&out.stdout);
        if text.lines().all(|l| !l.starts_with("test result:")) {
            return Err(format!(
                "mutant `{name}`: the tests did not run:\n{}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        let failed: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("test ") && l.ends_with("FAILED"))
            .collect();
        if out.status.success() {
            println!(
                "{name:<34} SURVIVED{}",
                if *must_fail {
                    ""
                } else {
                    " (harmless in the model)"
                }
            );
            if *must_fail {
                survivors.push(*name);
            }
        } else {
            println!("{name:<34} caught by {} test(s)", failed.len());
            for l in failed.iter().take(6) {
                println!("    {l}");
            }
        }
    }
    if survivors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "mutant(s) not caught: {}. The conformance mapping has lost coverage.",
            survivors.join(", ")
        ))
    }
}
