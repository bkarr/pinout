# pinout — Testing and Verification Plan

Status: Draft 2 · 2026-12-17
Requirements: [REQUIREMENTS.md](REQUIREMENTS.md) ·
Specification: [SPECIFICATION.md](SPECIFICATION.md) ·
Design: [DESIGN.md](DESIGN.md) · Models: [../spec/](../spec/README.md)

This plan says how pinout is shown to meet its requirements and to behave
as its specification says. It covers every layer, from the formal models to
week-long soak runs. It refines REQUIREMENTS NF-8 to NF-8c and SPECIFICATION
§16, and it uses the structure of DESIGN.md: a pure core (`pinout-core`), a
runtime (`pinout`), and the libshr bindings (`libshr-sys`, `shr`).

Draft 2 brings the plan into line with what has been built. Each section
says what **exists** and what is still **planned**; a planned item is
marked as such and has no code behind it yet. The gaps are also listed in
one place, in PLAN.md §16.

---

## 1. Goals

1. **Every requirement is verified, and the evidence is traceable.** Each
   P1 and P2 requirement has at least one test or model property that
   names it. A tool builds the matrix and CI fails when a requirement due
   in the current milestone has none (§3).
2. **The specification is the oracle.** Tests are derived from the
   specification's tables, grammars, algorithms and examples, not from the
   code. When they disagree, one of the two is wrong, and the fix is
   recorded in whichever it is.
3. **Concurrency is verified, not only exercised.** The protocols where
   bugs hide in rare interleavings are model-checked exhaustively, and the
   code is tested for conformance with those models (§5).
4. **No input crashes pinout** (NF-6). Every parser and every external
   input is fuzzed (§7).
5. **The behaviour holds on real systems**: real processes, real
   `/dev/shm`, native x86_64 and aarch64, minimum and current kernels
   (§8, §11).
6. **Tests are fast and trustworthy.** The pull-request gate runs in under
   15 minutes. Tests wait on events, never on sleeps. A flaky test is a
   defect (§13).

## 2. Strategy at a glance

```
                      +-------------------------------+
                      |  soak, chaos, performance     |  nightly / release
                      +-------------------------------+
                    +-----------------------------------+
                    |  end-to-end: example applications |  nightly / release
                    +-----------------------------------+
                  +---------------------------------------+
                  |  integration: real processes, libshr  |  every PR (2 arch)
                  +---------------------------------------+
                +-------------------------------------------+
                |  conformance: Quint traces vs pinout-core |  every PR
                +-------------------------------------------+
              +-----------------------------------------------+
              |  core state-machine tests (virtual clock)     |  every PR
              +-----------------------------------------------+
            +---------------------------------------------------+
            |  unit + property tests (spec-driven)              |  every PR
            +---------------------------------------------------+
   alongside every layer:  model checking (spec/*.qnt) | fuzzing | sanitizers
                           mutation testing | coverage | doc-example checks
```

| Technique | Proves | Main tools | Section |
|---|---|---|---|
| Model checking | Protocol designs are safe in every interleaving | Quint, TLC (nightly: `cargo xtask models`) | §5.1 |
| Spec-driven unit tests | Each rule in the spec is implemented as written | `cargo test`, `insta` | §4 |
| Property-based tests | Rules hold for generated inputs, not only chosen ones | `proptest` | §6 |
| Conformance tests | The code implements the models | Quint ITF traces, `cargo xtask replay`, `cargo xtask mutants` | §5.2 |
| Fuzzing | No input crashes, hangs or corrupts state | `cargo-fuzz` (libFuzzer) | §7 |
| FFI and `unsafe` checks | Bindings and OS calls are memory-safe | layout tests (built); ASan, LSan, TSan, valgrind, Miri (planned) | §9 |
| Integration tests | Behaviour with real processes and objects | `pinout-testproc`, the `Run` harness | §8 |
| End-to-end, soak, chaos | Real applications, long runs, hostile conditions | example apps, soak and chaos tests (built; soak and chaos nightly) | §10 |
| Performance tests | NF-3, NF-4, NF-5, NF-5a budgets | `#[ignore]`d measurements in the integration suite | §11 |
| Mutation testing | The tests can fail | model mutants in the core (built); `cargo-mutants` (planned) | §12.2 |

---

## 3. Traceability

### 3.1 Tagging

Every test that verifies a requirement or a specification rule says so in
a doc comment directly above the test, in one fixed form:
`/// verifies: P-8, P-8a, P-8c; spec: §7.5`. A range may be written
`S-1 to S-4`; it is expanded in the order of the requirement tables.

Integration scenarios carry the tag on their test function, and name their
scenario (`IT-06`) in the same doc comment (§8.3). The Quint files are not
tagged; the conformance tests that replay their traces are (§5.2).

### 3.2 The matrix

`cargo xtask trace` (`xtask/src/main.rs`):

1. reads every requirement ID and priority from the tables of
   REQUIREMENTS.md;
2. collects the `verifies:` tags from every Rust file in the repository;
3. prints the matrix (requirement, priority, number of tagged tests), or
   with `--missing` only the requirements with no test, then one summary
   line per priority;
4. fails on a tag that names no requirement, naming the tag and its
   file;
5. with `--require P1` (or `P2`) fails if a requirement of that priority,
   or a more important one, has no test.

`cargo xtask ci` runs it with `--require P2`, so a P1 or P2 requirement
without a tagged test fails the gate. The state at this draft:

| Priority | Tagged | Without a tagged test |
|---|---|---|
| P1 | 152 of 152 | none |
| P2 | 98 of 98 | none |
| P3 | 6 of 11 | SO-6c, P-6d, P-12a, C-7f, I-8 |

Some of these tags are thin, because the requirement is about the
project as a whole. The test tagged NF-1 asserts the platform it runs on
(Linux, x86_64 or aarch64, kernel 5.3 or later), which CI runs on both.
The test tagged NF-1a checks that the sources compile for the static
musl target; the static binary itself is built, checked and tested by
the CI `musl` job, which no tag points to. The tests tagged NF-8c are the
layout tests that matter on aarch64, where CI runs them. A tag says that a test exists, not that the
requirement holds on every platform (PLAN.md §16.1).

**Planned, not built:** writing the matrix and an orphan list to files
under `target/trace/`; and an `inspect:` tag for a requirement
that can only be verified by inspection, such as NF-2's limit on where
`unsafe` may appear.

### 3.3 Spec coverage

**Planned, not built.** The same tool is to list the specification
sections that no test names, excluding sections that are pure description
(the glossary, open questions). Tests already carry the `spec:` half of
the tag; the tool does not read it yet.

---

## 4. Specification-driven unit tests

The specification is written as tables, grammars and algorithms, and each
of those becomes a test suite. The test data is written in the tests
themselves, next to the tag that names the specification section.
(Draft 1 planned separate data files under `tests/spec_tables/`; they
were not built, and the tables below say where each suite lives instead.)

Unit tests sit in `#[cfg(test)]` modules beside the code. Tests of a
crate's public behaviour sit in its `tests/` directory:
`crates/shr/tests/`, `crates/pinout-core/tests/`, `crates/pinout/tests/`
and `tests/testproc/tests/`.

### 4.1 From tables: decision-table tests

| Spec source | Where it is tested | Technique |
|---|---|---|
| §3.1 numbers, durations, sizes | `crates/pinout-core/src/units.rs` (unit tests), `tests/props.rs` | every unit, boundaries, malformed shapes; round-trip properties |
| §3.3 to §3.7 key tables | `crates/pinout-core/tests/config_keys.rs`, `tests/schema.rs` | defaults, accepted and rejected types, wrong-kind error (SO-6d); every key of the validator's table is in the JSON Schema and the reverse |
| §4.3 kinds and levels, §4.8 built-ins | `crates/pinout-core/tests/variables.rs`, unit tests in `src/vars/` | kinds, `per`, dependency levels; built-ins and where `instance+spawn` values are legal (NS-6a) |
| §5.1 physical names | unit tests in `crates/pinout-core/src/objects.rs` and `crates/pinout/src/discover.rs` | each object class, reserved prefix, `_<pid>` splitting of ids that contain `_` |
| §7.6 exit handling | `crates/pinout-core/tests/core_props.rs` | **exhaustive** decision table (§4.2) |
| §8.5 commands | unit tests in `crates/pinout-core/src/control/`, `tests/core_props.rs`, `tests/lifecycle.rs` | each command's grammar and round trip; allow-list check (I-6) |
| §8.7 signals | `crates/pinout-core/tests/lifecycle.rs`; IT-19 | each signal in each application state |
| §10.2 managed messages | `crates/pinout-core/tests/managed.rs`, `tests/proto_props.rs` | each message, each direction, capability checks |
| §11.1 seed values | `crates/pinout-core/tests/board.rs` | each row: input value to exact stored bytes and type |
| §11.3 `pinout map` exit codes | unit tests in `crates/pinout/src/mapcli.rs`; IT-28, IT-29 | each operation and outcome |
| §12.5 status and describe | `crates/pinout-core/tests/observe.rs` | `insta` snapshots of both documents, as JSON and as text |
| §15.1 exit codes | `crates/pinout/tests/cli.rs`, `crates/pinout/tests/list_clean.rs`, the IT scenarios | each code reached through the CLI |

### 4.2 Exhaustive decision tables

Some rules are a function of a small number of finite inputs. For those,
the test enumerates **every** combination, rather than picking examples.
The exit-handling rule (§7.6) is the main one:

```
inputs:  app phase      { Starting, Running, Stopping }
         exited from    { Start, Ready, Stopping(one of 6 reasons) }
         slot intent    { Run, StoppedByCommand, Removing }
         restart policy { always, on-failure, never }
         exit status    { success, failure }
output:  the exit decision: next slot state, backoff, abort
```

That is 3 x 8 x 3 x 3 x 2 = 432 rows. The expected outputs are written
once, as a first-match-wins rule list in the test
(`the_exit_decision_matches_the_table_for_every_input` in
`crates/pinout-core/tests/core_props.rs`), and the test runs the core's
decision function on every row. The give-up history and criticality are
separate functions with their own properties in the same file.

### 4.3 From grammars

The template grammar (§4.6), the expression grammar (§4.7), the control
line grammar (§8.2) and the selector grammar (§8.4) each get:

- one positive test per production, and one negative test per way a
  production can fail;
- the example config of the specification (§3.8), kept as
  `examples/demo.toml` and validated by
  `crates/pinout-core/tests/example.rs` (automatic extraction of every
  example is planned, §4.6);
- the documented edge cases: `$$`, a lone `$`, `.length` as the last
  segment, a table key named `length`, `/` and `%` on negative numbers
  (truncation toward zero), `i64::MIN / -1` (overflow error).

### 4.4 From algorithms

The algorithms written as pseudocode in the specification are tested step
by step, with a test per branch:

| Algorithm | Spec | Notable cases |
|---|---|---|
| `resolve` and pinning | §4.4 | shadowing; a global counter drawn per instance; `${id}` and an expression on it in one instance use one draw (NS-2d); restart keeps pins (P-9c); scale-down discards them (S-9) |
| Global scope build | §4.2 | layers and their order; a command-line literal replaces a definition and re-derives its dependents (NS-7a); variable-file paths that refer to `[vars]` are rejected |
| Stop sequence | §7.5 | each step kind; waits that end early on exit; failed steps continue; grace = max(2 × max wait, grace_min); unkillable → detached |
| Backoff | §7.6 | `min(backoff_max, initial × 2^(k-1))` for k = 1 to 64 without overflow; reset after `backoff_reset` in Ready |
| Reload diff | §9 | each kind of object and group change; fingerprints change when a dependency changes (C-7c); rejected changes (C-7d) |
| Tap and untap | §10.7 | each step, each refusal reason (MP-9a), revert on `nack` |
| Finish condition | §11.4 | all-exited, with failures, stopped-by-command, never launched |
| Lock | §13.7 | each branch of the link-count algorithm, including a stale lock on this host |

### 4.5 Diagnostics

Every diagnostic `code` in `pinout-core` (DESIGN §5.2) has at least one
negative config that produces it. The test `every_code_is_tested`
(`crates/pinout-core/tests/diagnostics.rs`) walks the `CODES` table and
fails on any code that no fixture triggers. Diagnostics are snapshotted
with `insta`, in the plain `file:line:col: path: message` form, so a
change in wording or position shows up in review (CFG-2, CFG-2a). A further test checks that a config with *n* independent errors
reports all *n* (CFG-2a).

### 4.6 Executable documentation

**Built:** the shipped examples are tested as they stand.
`examples/demo.toml` (the config of SPECIFICATION §3.8) and
`examples/board.toml` are validated by
`crates/pinout-core/tests/example.rs`; `examples/quotes/app.toml` and
`examples/board/app.toml` are run end to end (§10.1). The config
reference, docs/CONFIG.md, is generated from the validator's key table
(`cargo xtask gen-reference`), and `crates/pinout-core/tests/schema.rs`
checks that table against the validator, so the reference can't drift.
The same file checks that docs/CONFIG.md is what the table renders, and
that each table's example, merged into a minimal config, validates with
no warning (a table whose key is not implemented may show that one).

**Planned, not built:** `cargo xtask doc-examples`, which would extract
every fenced `toml` block from SPECIFICATION.md, ARCHITECTURE.md and
README.md and run `pinout check` on each (a full config, a fragment
completed from a named skeleton, or a block marked as deliberately
invalid), and check that `pinout ...` command lines in `sh` blocks parse.

---

## 5. Formal verification and model conformance

### 5.1 Model checking

The Quint models in `spec/` are checked as described in
[spec/README.md](../spec/README.md):

| Model | Protocol |
|---|---|
| `lifecycle.qnt` | application, stage and slot lifecycles, scheduling, shutdown |
| `reload.qnt` | reload with rolling restart, scaling, objects, queued reloads |
| `tap.qnt` | tap and untap with writers, tee, restarts, hold and no-hold |

`cargo xtask models` checks every configuration of the three models
exhaustively with TLC, and shows that `tap_nohold` still reorders; it
fails if a model file gains a configuration the command does not list.
The nightly workflow runs it (§13.1), in about four minutes. The gate
does not run Quint: on a pull request, the models are reached through the
fixed-trace replay only.

Each model also keeps:

- **reachability witnesses**: properties expected to be violated, which
  show that the interesting states are reachable, so an invariant can't
  pass vacuously;
- **mutants**: deliberate design errors that must each violate an
  invariant. Their twins in the code are checked by
  `cargo xtask mutants` (§5.2).

**When the design changes.** A change to a modelled protocol (§6, §7.5 to
§7.7, §8.6, §9, §10.3, §10.7) must update the model in the same pull
request, and review checks it. (A pull-request template that asks the
question is planned.)

**Candidates for new models**, if a defect or a design change shows the
need: the managed settings exchange on its own (outstanding messages,
timeouts, relaunch), and the reply-queue protocol of `ctl`.

### 5.2 Conformance of the code with the models

The models only help if the code implements them. Three mechanisms tie the
two together (DESIGN §15.3). All three are built, for all three models.

1. **Invariants in Rust.** Every model invariant has a Rust function with
   the same name over `Core`, in `crates/pinout-core/src/conform.rs`
   (lifecycle), `src/conform/reload.rs` and `src/conform/tap.rs`. The core
   harness (`pinout_core::testing::Harness`) checks them after every
   event, in every test, so every core test is also an invariant test.

   | Model | Invariants | Notes |
   |---|---|---|
   | lifecycle | 14 from the model (`atMostOneLive`, `noLaunchWhileStopping`, `giveUpBound`, ...) and 3 of the code that the model has no variables for (`noDuplicateOps`, `shutdownDropsOps`, `countersConsistent`) | |
   | reload | 11 (`objectsForLive`, `batchBound`, `minReadyKept`, `slotsKept`, `converged`, ...) | checked together with the lifecycle ones |
   | tap | 8 (`noDuplicates`, `fifoPerWriter`, `copyOrdered`, `conservation`, `noStranded`, ...) | need the simulated writers, tee and consumer of `conform/tap.rs`; `fifoPerWriter` is not required after an unordered untap (MP-9c) |

2. **Trace replay.** `quint run --mbt --out-itf` produces executions of
   each model as ITF traces. The conformance test
   (`crates/pinout-core/tests/conformance/`, one mapping per model in
   `lifecycle.rs`, `reload.rs` and `tap.rs`) maps each model action to
   core events, runs them, and after every step compares the core's
   abstract state with the trace's state.

   - **Guided generation.** Plain random simulation of a model's `step`
     mostly ends in an early crash or shutdown, so few traces reach the
     interesting states. `xtask` therefore writes a wrapper module beside a
     copy of the model, with a *guided* step: the same actions of the same
     model, chosen with a bias towards getting the application up and then
     exercising commands, faults, reloads and taps. Every guided trace is
     a trace of the model. The reload wrapper also takes `destroyObj` only
     when no exit is waiting to be reported, because the core learns of a
     death only from the exit event.
   - **The fixed set** lives in
     `crates/pinout-core/tests/conformance/traces/` and is replayed by
     `cargo test` on every run: 24 traces per model configuration, chosen
     from 400 samples per configuration as distinct traces, the longest
     half plus an even spread of the rest.

     | Model | Configurations | Fixed traces |
     |---|---|---|
     | lifecycle | `lc_one`, `lc_stages`, `lc_critical`, `lc_never`, `lc_wide` | 120 |
     | reload | `rl_change`, `rl_two`, `rl_roll`, `rl_cmds`, `rl_full`, `rl_overlay` | 144, plus 6 pinned traces in `crates/pinout-core/tests/conformance/traces/reload/pinned/` |
     | tap | `tap_small`, `tap_hold`, `tap_nohold`, `tap_restarts`, `tap_3w`, `tap_2w3i` | 144 |

     The pinned reload traces reach two situations that random samples
     rarely do, and the test fails if none of them does: the backoff of a
     slot that has left the configuration firing, and the destroy step
     being reached while a live process still uses an object to destroy.
     `rl_cmds` is `rl_roll` with two operator commands; with one command
     the model's `startCmd` action is never enabled.
     `rl_overlay` is replayed with a real overlay: the config file is
     its first configuration, the odd `reloadCmd`s send `reload
     overlay=<file>` and the even ones `reload no-overlay`. Its added
     group is a tool group, which the model does not have, so the replay
     maps two things: a group added again continues its slot indices in
     the core (`pinout.instance` is never reused) where the model starts
     at 0 again, and shutdown stops the tool group before the stage
     (SPECIFICATION §6.3) where the model stops every slot at once.
     Until the tool group has exited, a slot of the stage is still
     starting or ready (the model: stopping) or still in backoff (the
     model: stopped; its timer no longer fires once the app is stopping).
     The pinned `rl_overlay-starting-00` and `rl_overlay-backoff-00`
     reach the first and the last case, which nightly runs found.
   - `cargo xtask replay` replays the fixed set. `cargo xtask replay
     --regen` rebuilds it (needs `quint`; `--samples`, `--keep` and
     `--seed` change the defaults). `cargo xtask replay --fresh <n>`
     generates `n` new traces per configuration under `target/` with a
     seed taken from the clock (printed, and settable with `--seed`) and
     replays them.
   - The nightly workflow replays 400 fresh traces per configuration.
     A failing fresh trace is copied into the fixed set by hand (the
     pinned traces came about that way); saving it automatically is
     planned.
3. **Mutant parity.** Each model mutant is re-created in the core behind
   `cfg(mutant = "...")`. `cargo xtask mutants` builds the core with each
   one switched on and runs the conformance, lifecycle, property, reload,
   managed and tap tests; a mutant is caught if any of them fails. There
   are 20: 8 for lifecycle, 8 for reload, 4 for tap. Two are marked
   harmless in the model (`exit_in_shutdown_follows_policy`,
   `roll_before_removed_exit`): the model has a second rule that covers
   for them, so a survivor is reported but is not an error. At the last
   run every mutant was caught. The nightly workflow runs the command; it
   is not part of `cargo xtask ci`, which replays the fixed traces only
   (`cargo xtask replay` without arguments).

**Coverage of the mapping.** The replay records which model actions it
executed. If some action never appears across the fixed traces of a
model, or a configuration has no fixed trace, the test fails, so the
fixed set can't quietly stop exercising part of a model.

---

## 6. Property-based testing

`proptest` runs with its default of 256 cases per property (512 for the
stateful property of §6.2; `PINOUT_CORE_CASES` raises that for a longer
run). Failures are minimised automatically, and the minimised case is
committed beside the test (`crates/pinout-core/tests/core_props.proptest-regressions`).
`cargo xtask props` runs every property test of the core with 100,000
cases of `core_props`, 10,000 of the other suites and 5,000 tap walks per
configuration, each from a fresh seed; the nightly workflow runs it on
x86_64 and aarch64. It takes about two and a half minutes.

The properties live in `crates/pinout-core/tests/props.rs` (templates,
expressions, units, variables, levels, validation), `tests/core_props.rs`
(control lines, backoff, give-up, criticality, the stateful property) and
`tests/proto_props.rs` (managed protocol). The table marks the rows that
are not written as properties yet.

### 6.1 Properties by area

| Area | Property | Req / spec |
|---|---|---|
| Templates | parse never panics; a template of literals only renders to itself with `$$` → `$`; rendering is deterministic; the result is secret iff some input was | CFG-3, NS-4, P-11d |
| Expressions | evaluation equals a reference evaluator on `i128` whenever the reference stays in `i64`, and is an overflow error otherwise; parse(print(e)) = e | NS-2b, NS-2c |
| Units | parse(print(d)) = d for durations and sizes; ordering is preserved | §3.1 |
| Variables | counter draws never repeat within an application instance, across any sequence of slot creations, deletions and restarts; a dry run leaves draws unchanged; pins survive any number of restarts | NS-3b, CFG-10, P-9c |
| Levels | computed level ≥ level of every dependency; adding a dependency never lowers a level | NS-7b |
| Control lines | parse(render(cmd)) = cmd for every command, with percent-encoding of arbitrary values; any line over 4 KiB or invalid UTF-8 is rejected, never mis-parsed | C-1a |
| Selectors (planned as a property; covered by unit tests in `control/select.rs` and by §6.2) | resolution returns a subset of live, non-tool slots; `*` returns all of them; a pid matches only the current generation | C-1b |
| Scheduler (checked through the stateful property and the code invariants `noDuplicateOps`, `shutdownDropsOps`) | per slot, operations complete in arrival order; a duplicate of current or last pending is never queued twice; shutdown leaves no pending operation | C-3, C-3a, C-3b, C-3c |
| Backoff | delays are non-decreasing in k and never exceed `backoff_max`; the history never holds events older than the window | S-4, S-4a |
| Reload diff (planned as a property; covered by unit tests in `reload/diff.rs`, `reload/fingerprint.rs` and `tests/reload.rs`) | diff(a, a) is empty; diff is symmetric in added and removed; fingerprints are equal iff group-level renderings are equal | C-7c |
| Seeds and snapshots (planned as a property; covered by `tests/board.rs` and the `seed_file` and `snapshot` fuzz targets) | for any map contents, snapshot then reseed gives byte-identical entries; compact JSON of a table is canonical (same bytes for equal tables) | BB-1, BB-2 |
| Manifest (covered by unit tests in `objects/manifest.rs` and the `manifest` fuzz target) | read(write(m)) = m; a manifest with unknown line types is still readable (forward compatibility) | §5.5 |
| Managed protocol | parse(render(msg)) = msg; lines over 16 KiB are rejected; the rate limiter never passes more than 50 per second | MP-1, MP-6 |
| Output splitting (covered by unit tests in `observe/output.rs`) | concatenating emitted pieces gives back the input bytes, for any chunking of the stream; no piece exceeds 64 KiB | O-2b |

### 6.2 Stateful properties of the core

`random_events_keep_every_invariant_and_shutdown_completes` in
`crates/pinout-core/tests/core_props.rs` drives the core, through the
harness, with random sequences of steps: commands, crashes, check
results, time advances, signals, reloads to variant configurations, and
whatever a managed process may say or fail to say. The configuration is
drawn from a fixed list of small applications. (It is written with plain
`proptest` strategies; `proptest-state-machine` is not used.) After each
event the harness checks:

- every invariant of §5.2, including the reload ones, and the tap ones
  from the first tap on;
- no panic;
- that a shutdown requested at the end always completes: the application
  exits and nothing is left pending.

This covers configurations and event mixes that the models abstract away,
such as several stages, managed groups and real templates. The models
cover exhaustiveness at small scale. The `core_events` fuzz target (§7.1)
runs the same kind of sequence under coverage guidance.

---

## 7. Fuzz testing

### 7.1 Targets

Fuzz targets live in `fuzz/` (`cargo-fuzz`, libFuzzer), a package outside
the workspace because fuzzing needs a nightly toolchain and its own lock
file. Each target asserts no panic, plus the oracle listed. Run one with
`cargo +nightly fuzz run <target> fuzz/seeds/<target>`.

| Target | Input | Oracle beyond no-crash | Status |
|---|---|---|---|
| `config` | arbitrary bytes as a TOML config; what follows a `#--- overlay` line is merged in as an overlay (SPECIFICATION §9) | diagnostics are well-formed (valid spans inside the input) | built |
| `template` | template text | render with a fixed scope never panics; parse/print round trip | built |
| `expr` | expression text | agrees with the reference evaluator | built |
| `control_line` | one control queue item (bytes) | accepted lines round-trip through render | built |
| `core_events` | a sequence of core events for a fixed app | all invariants hold (as §6.2, but guided by coverage) | built |
| `manifest` | manifest text | what parses renders to a text that parses the same; cleanup only names objects the manifest lists as its own to destroy, each once, control queues last | built |
| `seed_file` | TOML or JSON seed file | what a file gives can be written as a snapshot that gives the same entries again | built |
| `snapshot` | snapshot JSON | what reads is written back to a text that reads the same, and writing again changes no byte | built |
| `http_request` | raw HTTP request bytes | every request gets a route; the document routes are reached only by `GET` or `HEAD` of their exact path | built |
| `config_structured` | generated config trees, printed as TOML | a config that validates also renders every template in a dry run | planned |
| `managed_line` | one fd 3 line | unknown verbs are ignored, never fatal | built |
| `tee_items` | sequence of items with arbitrary types and vector layouts | output items are identical to input items, in order (real `/dev/shm`) | built |

### 7.2 Corpus and schedule

- **Seed corpus (built):** `fuzz/seeds/<target>/` holds a few hand-picked
  inputs per target (the example configs, sample control lines, seed
  files, snapshots, manifests and HTTP requests). libFuzzer's working
  corpus (`fuzz/corpus/`) and crash artifacts (`fuzz/artifacts/`) are
  local and not kept in the repository.
- **Schedule:** `cargo xtask fuzz <secs> [target…]` fuzzes each target
  for `secs` from its seeds and the working corpus, with AddressSanitizer
  (cargo fuzz's default). The nightly workflow runs every target for an
  hour, each in a job of its own, the list taken from `cargo xtask fuzz
  --list`. Planned: 60 s per target in the pull-request gate, and weekly
  coverage reports for the corpus.
- **Crashes (planned):** a directory of minimised crash inputs per
  target, replayed by a unit test on every run.

---

## 8. Integration testing

### 8.1 Harness

Integration tests run the real `pinout` binary against real libshr objects
in `/dev/shm`, with `pinout-testproc` playing every kind of component.
They are the test target `it` of the `pinout` crate
(`crates/pinout/tests/it/`): `harness.rs` holds the `Run` helper,
`main.rs` and `more.rs` the P1 scenarios, `p2.rs` and `p2b.rs` the P2
ones, `examples.rs` the example applications (§10.1) and `perf.rs` the
measurements of §11. They are ordinary tests, not `#[ignore]`d: `cargo
test` runs them. Only the performance measurements are ignored by
default.

- **Isolation.** Each test gets a unique app id, a `tempfile` working
  directory, and its own object names. Tests run in parallel.
- **Waiting.** The harness reads pinout's JSON log through a pipe, and
  `run.wait_for(what, predicate)` waits for a matching record. There are
  no fixed sleeps. The timeout (30 s) only bounds how long a failure
  takes.
- **Leak check.** When a `Run` is dropped after pinout has exited, the
  harness checks that no `/dev/shm` name of the test's app id remains and
  no process with its `PINOUT_INSTANCE` value is alive. A leak fails the
  test, even if the test itself passed (NF-7).
- **Teardown.** If pinout is still running when the `Run` is dropped (a
  failed or panicking test), the drop guard kills it and runs `pinout
  clean --force`, so a failure never affects later tests.
- **Time control.** Backoff, give-up and timeout values in test configs are
  scaled down (milliseconds), so timing scenarios run in seconds.
- **Fault hooks.** A debug build of pinout reads a few `PINOUT_FAULT_*`
  environment variables that let a test provoke what it cannot cause
  from outside: a supervisor panic (the emergency cleanup of
  SPECIFICATION §15.2), an unwritable shared-memory directory, and
  stand-in syslog and journald sockets. A release build ignores them.

### 8.2 `pinout-testproc`

One helper binary (`tests/testproc/`), configured by flags. The harness
builds it on first use; `PINOUT_TESTPROC` names a prebuilt one instead.

| Capability | Flags | Status |
|---|---|---|
| Exit, crash | `--exit-code`, `--crash-after`, `--run-for` | built |
| Hang, ignore signals | `--hang`, `--ignore-term` | built |
| Slow readiness | `--ready-after` with `--ready-file` or `--ready-port` | built |
| Flood output | `--flood-lines`, `--line-length` | built |
| Children | `--fork-child` (for process-group kills) | built |
| Queues | `--produce <q> <n> <prefix>`, `--relay <in> <out> <tag>`, `--sink <q> <file>` | built |
| Control | `--send-command <q> <cmd>` | built |
| Environment | `--print-env`, `--print-limits`, `--write-pid <file>`, `--echo-stdin-eof` | built |
| Managed | `--managed`: speak SPECIFICATION §10, record every setting, hold and release, with switches to `nack`, answer slowly or leave out a capability | built |
| Core dump, blocked signals, a child that leaves the group | `--abort`, `--block-signals`, `--daemonize-child` | planned |
| Sequence-checked queue traffic | `--write-seq <q>`, `--read-check <q>` (per-writer order, no loss, no duplicates) | built |
| Maps | `--map-claim <map>`; the board example claims tasks through `pinout map` from shell scripts instead | planned |

### 8.3 Scenario catalogue

Each scenario is one test function, named `it_NN_...`, with its
`verifies:` tag (§3). The NF-8a scenarios are marked `*`. Every scenario
exists. IT-24 is thirteen test functions, IT-25 and IT-26 one each, in
`crates/pinout/tests/it/m6.rs`. The same file has scenarios without a
catalogue number for output taps, tool groups and group control queues;
their logic is also covered without processes by
`crates/pinout-core/tests/managed.rs`, `tests/tap.rs`, `tests/observe.rs`
and the tap conformance traces.

| ID | Scenario | Verifies |
|---|---|---|
| IT-01 * | Three stages start in order; each waits for the previous to be ready; shutdown in reverse | ST-2, ST-3 |
| IT-02 * | Crash, restart with backoff timings within tolerance; give-up after N in window | S-1, S-2, S-4, S-4a |
| IT-03 * | Critical group failure shuts down with exit 2; `min_ready` threshold | S-5, S-5a |
| IT-04 | Non-critical failure → degraded; `/health` 503; recovery → 200 | S-5b, O-4, O-4a |
| IT-05 * | Rolling restart in batches; next batch waits for ready | P-9, P-9a |
| IT-06 * | Stop steps in order; `--ignore-term` escalates to SIGKILL after grace | P-8, P-8a, P-10 |
| IT-07 * | Failure in stage 2 at startup: stage 1 stopped, all objects destroyed, exit 2 | S-6, SO-4a |
| IT-08 * | Orphans: `sh -c` wrapper and forked children all killed by group signal; pinout killed → children get `death_signal` | P-14, P-15 |
| IT-09 * | `kill -9` pinout; `pinout clean` removes processes and objects; second clean is a no-op | NF-7a, CLI-1d |
| IT-10 | Pid reuse: a stopped leader's pid is reused by an unrelated process; pinout never signals it. The bystander half needs the kernel to let the test choose a pid; where it does not, that half is skipped and only the slot's behaviour is checked | P-10a |
| IT-11 | No relaunch before exit: restart of a slow-to-exit process never overlaps | P-10c |
| IT-12 | Pre-check failure and retries; ready-check timeout per attempt | P-5, P-6, P-6b |
| IT-13 | On-ready queue message written with the right fields; required action failure fails the start | P-7, P-7d |
| IT-14 | Variables: per-instance ports, pinned across restarts; command-line override | NS-3, P-9c, CFG-6 |
| IT-15 | Environment: `inherit_env` modes, `PINOUT_*` markers, limits and nice applied | P-11, P-11a, P-12, P-15a |
| IT-16 | Output flood: pinout keeps reading, drops are counted and reported, the child never blocks | O-2, O-2c |
| IT-17 * | Control commands from a process via the control queue; merging of duplicates | C-1, C-3b |
| IT-18 | Concurrency: a 90 s stop of one group doesn't delay a command for another (< 50 ms) | C-3, NF-3 |
| IT-19 | Signals: TERM → shutdown; INT during startup → abort; second signal → escalate; HUP stops nothing | C-6, C-6a, C-6b |
| IT-20 | Two instances of one app run side by side; `list` and `<app>:<pid>` targeting | SO-3a, CLI-1g, CLI-1c |
| IT-21 | `ctl` replies: accepted and done; timeouts; wrong target exit 4 | CLI-1h |
| IT-22 | Reload: each kind of diff applied; `min_ready` kept during roll; queued reload | C-7 to C-7h |
| IT-23 | Scale up and down; counters never reuse values; `max_instances` refusal | S-9, S-9a, BB-6 |
| IT-24 | Managed: handshake, settings, `set` with ack, nack revert, timeout revert, liveness restart | MP-1 to MP-8 |
| IT-25 | Tap and untap under load with three sequence writers; reader verifies order and completeness; a writer restarts mid-tap | MP-9, MP-9a, MP-4 |
| IT-26 | Unordered untap: no loss or duplicates, reordering allowed | MP-9c |
| IT-27 | Fan-out: blocking and lossy outputs, drops counted, order per output | BB-7 |
| IT-28 | Blackboard run (the board example, §10.1): seed, agents claim tasks by CAS, finish condition, snapshot; reseed from snapshot | BB-1 to BB-5 |
| IT-29 | `pinout map` access guard inside and outside the app; `--no-guard` | BB-3, BB-3a |
| IT-30 | Jobs: fixed rate, overlap skipped, timeout kill; watches trigger reload after settle | H-5, H-6 |
| IT-31 | Daemon mode and pid file; systemd notify socket messages and watchdog | H-7, H-8 |
| IT-32 | Logging outputs: file rotation, syslog, journald; secrets redacted in every output | O-1, P-11d |
| IT-33 | `/dev/shm` not writable or nearly full: clear error or warning | SO-7, SO-7a |
| IT-34 | Object name already exists: exit 3, nothing else created | SO-2b, SO-4a |
| IT-35 | 500 instances and 100 objects start, run and stop cleanly | NF-5 |

Further tests in the same target have no catalogue number: the emergency
cleanup after a supervisor panic (`more.rs`), `run --clean-stale`
(`p2b.rs`), and others named by what they verify.

### 8.4 CLI tests

`crates/pinout/tests/cli.rs` and `crates/pinout/tests/list_clean.rs` run
the binary with `std::process::Command`, and
`crates/pinout/tests/systemd_units.rs` checks the example units of
`examples/systemd/` (H-8a): `check` and its flags, usage
errors (exit 64), every subcommand of the synopsis, `schema`, the format
guard (X-3), `list`, `clean` with and without a manifest, ambiguous and
malformed targets. `crates/pinout-core/tests/schema.rs` validates configs
against the generated JSON Schema.

`crates/pinout/tests/help.rs` snapshots every `--help` text (NF-9) with
`insta`: `pinout --help` and each subcommand's, the hidden `tee`
included. The subcommands are read from `pinout --help`, so a new one
gets a snapshot without a change to the test.

The status and describe documents are validated against the strict form
of their JSON Schemas (`docschema.rs`, spec §12.5), which refuses any
member the schema does not list, wherever documents are made: the fixed
documents of `crates/pinout-core/tests/observe.rs` (whose shape the
`insta` snapshots also pin), the current documents of the 1.0 corpus, the
documents of every random run of `core_props.rs`, before and during
shutdown, and in the integration tests every document a running
application gives over the control queue (`p2::status`), the CLI and
HTTP, where the published schema is taken from `pinout schema
status|describe`. `crates/pinout-core/tests/docschema.rs` checks the
schemas themselves: valid draft-7 schemas, open where published and
closed where strict, and refusing a missing member, a wrong type, an
unlisted value or another version.

---

## 9. FFI, `unsafe` and OS-level verification

### 9.1 Layout and ABI

- **Built:** unit tests in `crates/libshr-sys/src/lib.rs` assert the
  size, alignment and field offsets of `sh_vec_s`, `sq_item_s` and
  `sm_item_s`, with the x86_64 pad under `cfg(target_arch)` (DESIGN §3),
  and that the version and the optional symbols found at build time are
  the ones the library has. The expected values are written in the test;
  they are not yet compared with what a C compiler prints.
- **Not built:** a `bindgen` feature and a job that diffs the hand-written
  declarations against generated ones.

### 9.2 Sanitizers and checkers

None of these jobs exists yet; all are planned.

| Tool | Runs on | Catches |
|---|---|---|
| AddressSanitizer | `shr` tests, fuzz targets, nightly integration | use-after-free and overflow around libshr buffers |
| LeakSanitizer | `shr` tests | `RecvBuf` not freed, handles not closed |
| ThreadSanitizer | `shr` multi-thread tests, nightly | data races across reader threads and the blocking pool |
| valgrind memcheck | `shr` tests, weekly | uninitialised reads passed to C |
| Miri | `pinout-core` | undefined behaviour in pure code (the core has no FFI, so Miri can run it) |

### 9.3 Spawn safety

- **Built:** the spawn path is covered by unit tests in
  `crates/pinout/src/os/spawn.rs` and by IT-08 and IT-15 (process group,
  limits, environment, death signal). Because `PR_SET_PDEATHSIG` fires
  when the spawning *thread* ends, children are spawned from a runtime
  worker or the main thread, never from the blocking pool; IT-08 covers
  the signal arriving when pinout is killed.
- **Planned:** a stress test that spawns 1,000 children while other
  threads allocate and log heavily, to expose a `pre_exec` closure that
  allocates or takes a lock; a test of the race where pinout is killed
  between `fork` and `exec`; and `cargo xtask unsafe-inventory`, which
  would list every `unsafe` block and fail on one not in a reviewed
  inventory (NF-2). Today `unsafe_code` is denied workspace-wide and
  allowed only in `libshr-sys`, `shr` and `pinout`'s `os` module, each
  block with a `SAFETY` comment.

### 9.4 Weak memory

libshr's own lock-free correctness is libshr's to verify, with its own
models and harnesses. pinout's part is to run every test, integration ones
included, natively on aarch64 (NF-8c). The CI workflow has an aarch64
runner for that, and the gate passes there (§13.1). Repeating the tap and fan-out tests
under load (IT-25, IT-27) is done nightly: `cargo xtask stress` runs the
whole integration suite on one CPU, 100 times on aarch64 (four jobs of
25) and 25 times on x86_64.

---

## 10. End-to-end, soak and chaos testing

### 10.1 Example applications

Three applications in `examples/`, of which the first two also serve the
user guide (NF-9):

- **quotes** (`examples/quotes/app.toml`): three stages, reader, servers
  and writer, with queues, a map registry kept by on-ready and on-stop
  actions, per-instance variables, a restart sequence and a job, and
  beside them a managed group of tickers writing a numbered sequence to
  a queue, which is what the taps of the soak run are put on;
- **board** (`examples/board/`): a blackboard of agent processes, which
  are shell scripts and testprocs rather than real AI agents, with seed,
  fan-out, finish and snapshot;
- **webquote** (`examples/webquote/`): a web service of managed processes
  in Python on pyshr. The integration tests only check its config, because
  they cannot count on pyshr. `examples/webquote/test_webquote.py` runs it,
  by hand.

The first two each have an end-to-end test in
`crates/pinout/tests/it/examples.rs` that runs them as shipped. The quotes test drives it with load, looks at status,
scales it, restarts the servers one at a time, reloads a changed config,
shuts it down, and checks that no request was lost. The board test is
IT-28. Tapping the quotes example is part of the soak and chaos runs
(§10.2, §10.3).

### 10.2 Soak

**Built** (`crates/pinout/tests/it/soak.rs`,
`soak_quotes_under_operator_actions`), and run by hand with `cargo xtask
soak [seconds]` against a release build; it is `#[ignore]`d and not part
of the gate. The quotes application runs under steady load while a
random operator action is taken several times a second: restart of the
servers or of one ticker, stop and start, scale, reload, tap and untap
(ordered and unordered), `set`, status and describe. `PINOUT_SOAK_SEED`
repeats a run. Checked throughout: every status document is consistent
with what was asked for; a counter value is never given to a second
slot; no tick is lost, doubled or reordered on its way through any tap;
pinout's RSS, file descriptors and threads and the names in `/dev/shm`
do not grow beyond fixed bounds. At the end the application shuts down
cleanly and nothing is left.

**Last run, 300 s (release, x86_64):** 1241 operator actions; 853,737
items read through the taps, with 0 duplicates, 0 holes and 0 reorders.

The nightly workflow runs the soak and chaos suites for an hour each, on
x86_64 and aarch64. **Planned:** 24 hours before each release. The
longest recorded run is the one above.

### 10.3 Chaos

**Built** (`chaos_quotes_and_board_under_random_faults` in the same
file, run by the same command). The soak run with faults on top:
`kill -9` of random instances and of the tap's tee, and instances frozen
with `SIGSTOP` for longer than their liveness timeout; meanwhile the
board example is run again and again with its fan-out's tee killed. One
missing item is allowed per killed tee, which loses the item it holds
(SPECIFICATION §10.8, §18 item 10); nothing else may be lost.

**Last run, 300 s (release, x86_64):** 276 operator actions with 48
instance kills or freezes and 4 tee kills; 493,759 items read, with 0
duplicates and 1 hole (allowed: at most one per tee kill); pinout's RSS
flat at about 17 to 18 MB, file descriptors flat.

Faults and their expected outcomes; the first three rows and the tee
kill are what the chaos run injects today, the rest is planned:

| Fault | Expected |
|---|---|
| `kill -9` of random instances | restart per policy; no item loss beyond what the killed process held |
| `SIGSTOP` of an instance for longer than its liveness timeout | hang detected, restarted (MP-8) |
| `kill -9` of a tee (tap or fan-out) | the tee is started again; at most the one item it held is lost |
| `SIGSTOP` of pinout for 30 s | after `SIGCONT`, all exits during the pause are handled; no double launch |
| `/dev/shm` filled | object creation fails cleanly at reload; running objects unaffected |
| file descriptor limit reached | spawn failures handled as failed starts, never a crash |
| log destination blocked (syslog down, disk full) | children keep running; drops counted (O-2c) |
| `kill -9` of pinout at a random moment | `pinout clean` recovers fully (NF-7a) |
| clock jump (wall clock) | no effect: timers use the monotonic clock |

---

## 11. Performance and resource tests

The measurements are three `#[ignore]`d tests in
`crates/pinout/tests/it/perf.rs`. `cargo xtask ci` runs them in a release
build, one at a time; by hand, on a quiet machine:
`cargo test -p pinout --release --test it -- --ignored --test-threads=1
--nocapture perf_`. They print the numbers they measure.

| Requirement | Test | Pass | Last recorded (release, x86_64) |
|---|---|---|---|
| NF-3 exit detection | testproc is killed by the harness; time to the exit record | p99 < 50 ms | p99 2.8 ms |
| NF-3 command latency | a control command to its log record, idle app | p99 < 50 ms | p99 0.5 ms |
| NF-4 idle CPU | utime + stime of pinout over 10 s, with about 20 idle instances (the planned load is 100 objects and 50 instances over 60 s) | < 0.5 % of one core | about 0 % |
| NF-5 scale | IT-35 | passes | passes |
| NF-5a start overhead | 500 instances of `/bin/sleep` and 100 queues, time to Running | < 5 s | 1.3 s |
| NF-5a memory | RSS at Running in the test above | < 50 MB | 41.1 MB |

The bounds are asserted in release builds only, which is how the gate
runs the tests: a debug build prints the numbers and asserts nothing (its
RSS is about 50 MB and would fail the budget).

**Planned:** `criterion` benchmarks of `Core::handle` throughput and of
the status document for 500 slots; the per-item latency a tap adds (open
question 2 in SPECIFICATION §18); dedicated runners for both
architectures, with results stored per commit and a nightly trend.

---

## 12. Test adequacy

### 12.1 Coverage

Coverage is not measured yet. The targets, for `cargo llvm-cov` on unit,
property, core and conformance tests, once a job exists:

| Crate | Line | Branch |
|---|---|---|
| `pinout-core` | ≥ 90 % | ≥ 85 % |
| `shr` | ≥ 85 % | — |
| `pinout` (runtime), including integration tests | ≥ 75 % | — |

Coverage is a floor and a pointer to gaps, not a goal in itself. A pull
request that lowers coverage of `pinout-core` must say why.

### 12.2 Mutation testing

- **Built:** the code twins of the model mutants, checked by
  `cargo xtask mutants` (§5.2): 20 mutants, all caught at the last run.
- **Planned:** `cargo-mutants` weekly on `pinout-core`, and on any pull
  request that changes `crates/pinout-core/src/{slot,control,reload,managed}`
  (scoped to the changed files). Surviving mutants are triaged: a new
  test, or a recorded reason the mutant is equivalent.

---

## 13. Continuous integration

### 13.1 Pipelines

**What exists.** One command is the gate, locally and in CI:
`cargo xtask ci` runs, in order,

1. `cargo fmt --all --check`;
2. `cargo clippy --workspace --all-targets -- -D warnings` (the deny
   lints of DESIGN §14.3);
3. `cargo check --manifest-path fuzz/Cargo.toml --bins`: the fuzz
   targets (§7), a workspace of their own, still compile;
4. `cargo doc --workspace --no-deps` with `RUSTDOCFLAGS=-Dwarnings`;
5. `cargo test --workspace`: unit, property, core, conformance (the fixed
   traces) and integration tests;
6. the fixed-trace replay on its own (`cargo xtask replay`, §5.2);
7. `cargo build -p pinout --no-default-features` (the P1-only build) and
   `cargo test -p pinout --no-default-features`;
8. the stress runs: the integration suite run again, twice, pinned to one
   CPU with `taskset`, its tests still in parallel, so that the tests,
   pinout and the processes it supervises contend for that CPU and
   timing races show. `PINOUT_STRESS_RUNS` sets the number of runs (0
   skips them). Without `taskset` the runs are not pinned, and the gate
   says so;
9. the performance measurements of §11, in a release build, one at a
   time;
10. the compile check of the sources for the static musl target (NF-1a),
   which skips itself where that Rust target is not installed;
11. `cargo xtask trace --require P2` (§3.2).

On the development machine the whole gate takes about four and a half
minutes with a warm build cache, three of them the stress runs.

The `#[ignore]`d tests are run by name, each where it belongs: the
performance measurements and the compile check by the gate, the soak and
chaos runs by `cargo xtask soak [seconds]` (§10.2, §10.3), the runs
against the previous release by `cargo xtask cross` (§14), and the six
trace helpers of the conformance target by `cargo xtask replay --regen`
and `--fresh <n>`, which give them their trace directories. A plain
`cargo test --workspace -- --ignored` does not fail for want of those
directories or that release: without them the tests say that they were
skipped, and pass. It does run the soak and chaos tests at their default of 60 s
each, in whatever build it was given.

`.github/workflows/ci.yml` runs that command on push to `master` and on
pull requests, in a matrix of native `ubuntu-24.04` (x86_64) and
`ubuntu-24.04-arm` (aarch64) runners with stable Rust and with 1.85, the
declared minimum, after building libshr at the pinned revision with
`cargo xtask libshr`. A second job, in an Alpine container (libshr
has to be compiled against musl too), makes the release archive with `cargo
xtask dist` (a static release binary that reports the workspace version,
the licences of what is compiled into it, the schemas it prints;
docs/RELEASING.md), and runs `cargo test --workspace`. A third makes that
archive on aarch64, where it links differently, and runs the tests of `shr`.

`.github/workflows/release.yml` runs on a tag `v<version>`: the whole of
`ci.yml` on the tagged commit, a check of the tag against the workspace
version and CHANGELOG.md, and the archive built natively on an x86_64 and
an aarch64 runner, which it publishes as a GitHub release. Run by hand,
it does the same and publishes nothing. Of the release pipeline below,
only that is built.

`.github/workflows/nightly.yml` runs every night at 03:17 UTC, and by
hand with its durations and counts as inputs. Each job is one `cargo
xtask` command:

| Job | Command | Runners |
|---|---|---|
| props | `props`: the core's property tests at 100,000 / 10,000 cases | x86_64, aarch64 |
| models | `models`: TLC, every configuration | x86_64 |
| fresh-traces | `replay --fresh 400`: new traces replayed in a release build | x86_64 |
| mutants | `mutants` | x86_64 |
| stress | `stress 25`: the integration suite on one CPU | 4 × aarch64, 1 × x86_64 |
| soak | `soak 3600`: soak and chaos, an hour each | x86_64, aarch64 |
| cross | `cross`: against the previous release, both ways (§14) | x86_64, aarch64 |
| fuzz | `fuzz 3600 <target>`, one job per target | x86_64 |

Of the nightly column below, sanitizers other than ASan, Miri, the
performance trend and `cargo-mutants` are not built.

All five jobs pass; each takes about 7 to 8 minutes, most of it the
stress runs. GitHub-hosted Ubuntu 24.04 and Alpine are the only
environments CI covers (PLAN.md §16.1).

**Planned pipelines.** Everything below that is not in the list above is
planned:

```
 pull request (gate, < 15 min)            nightly                        release
 -----------------------------            -------                        -------
 fmt, clippy (deny lints, DESIGN 14.3)    proptest 100k cases            everything in nightly
 unit, property and core tests            fuzz 1 h/target (ASan)         24 h soak + chaos
 conformance: the fixed traces            all model configs + mutants    kernel matrix (5.4, LTS, latest)
 integration: x86_64 + aarch64 native     replay of fresh traces         distro matrix (glibc, musl)
 P1-only build, musl build                mutant parity                  upgrade tests (X-2)
 trace check (milestone)                  sanitizers, Miri               trace matrix: no P1/P2 gaps
 model check: small configs               integration x100 on aarch64
 fuzz smoke 60 s/target                   soak 2 h, perf + trends
 doc examples                             cargo-mutants (weekly)
```

### 13.2 Platforms

| Dimension | Values |
|---|---|
| Architecture | x86_64, aarch64: native runners only (NF-8c) |
| C library | glibc, musl static (NF-1a) |
| Kernel | planned: 5.4 (oldest LTS with pidfds, standing in for the 5.3 minimum), current LTS, latest stable: release pipeline, in VMs. Today: whatever the runner or development machine has |
| Rust | the declared `rust-version`, and current stable (NF-2) |

### 13.3 Flaky tests

There are no automatic retries in the gate. A test that fails
intermittently is quarantined (moved to a `quarantine` group that runs
nightly only) with an issue, within one working day, and fixed or removed
within two weeks. A flaky concurrency test is treated as a possible real
race until shown otherwise.

---

## 14. Compatibility and upgrade testing (X-1 to X-4)

From 1.0, the public interfaces of X-1 are frozen within a major version.

The golden corpus has been started: `tests/compat/1.0/`
holds configs, control lines, managed messages and a session, notification
messages and status/describe documents, and
`crates/pinout-core/tests/compat.rs` replays them against the core. It
becomes the 1.0 corpus when the interfaces are frozen. The format guard
is built and tested (also `a_newer_config_format_is_refused` in
`crates/pinout/tests/cli.rs`). The cross-version runs are built
(`crates/pinout/tests/it/cross.rs`, run by `cargo xtask cross` and every
night).

- **Golden corpus.** Configs, control lines, notification messages,
  managed transcripts and status/describe documents from each release are
  stored in `tests/compat/<version>/`. Every later version must accept the
  configs and commands, and produce documents that still validate against
  the older schemas (additions allowed, removals not).
- **Format guard.** A config with a newer `format` than supported is
  rejected with a clear message (X-3).
- **Managed protocol.** A testproc speaking version 1 with unknown extra
  capabilities and messages runs against the current pinout, and the
  current testproc runs against the previous release.
- **Previous release.** `cargo xtask cross` downloads the release named in
  `tests/compat/previous-release`, checks its pinned SHA-256 sum, and runs
  it against the current pinout in both directions: an application run by
  one is listed, controlled, read (`status`, `describe`, `map`), reloaded
  and shut down with the command line of the other, and cleaned up by the
  other after its pinout was killed. Documents of the current pinout are
  valid against the previous release's schemas, and no schema has lost a
  key, a type or an accepted value. What a version breaks on purpose is
  listed in `cross.rs` (`DELIBERATE`), for the previous release it breaks
  with only.

---

## 15. Milestone entry and exit criteria

| Milestone | Test work planned before exit | State at this draft |
|---|---|---|
| M1 | `shr` tests on both architectures; layout tests; sanitizers job; bindgen diff | `shr` and layout tests built, run on x86_64 only; no sanitizer job; no bindgen diff |
| M2 | Spec-table suites for §3 and §4; diagnostics coverage; template and expression properties; `config`, `template`, `expr` fuzz targets; doc-example check | built, except the separate spec-table files (the data is in the tests) and the doc-example check |
| M3 | Core harness; lifecycle conformance (invariants, replay, mutant parity); exit decision table; integration IT-01 to IT-03, IT-06 to IT-08, IT-10 to IT-16, IT-34 | built; IT-10 checks the bystander only where the kernel lets it choose a pid |
| M4 | Scheduler properties; control fuzz target; IT-04, IT-09, IT-17 to IT-20, IT-35; performance tests for NF-3 to NF-5; trace matrix with no P1 gaps. **First usable version.** | built; the trace matrix has no P1 gaps (§3.2) |
| M5 | Reload conformance; reload and board properties; seed, snapshot and HTTP fuzz targets; IT-05, IT-21 to IT-23, IT-27 to IT-33; quotes and board examples end to end | built; reload-diff and seed/snapshot checks are unit tests and fuzz targets rather than properties |
| M6 | Tap conformance; managed protocol fuzz target; IT-24 to IT-26; soak and chaos; compatibility corpus started; trace matrix with no P2 gaps. **1.0.** | tap conformance built; `managed_line` and `tee_items` fuzz targets built; IT-24 to IT-26 built; soak and chaos built and run for 300 s each (§10.2, §10.3); the corpus started; the trace matrix has no P2 gaps. CI runs on x86_64 and aarch64; 1.0 is not released, the latest release is 0.5.1 |

## 16. Defect policy

1. Every defect gets a regression test at the **lowest layer** that
   reproduces it: a unit or core test before an integration test.
2. A defect in a modelled protocol (§5.1) also gets a model change: either
   the model allowed the bug (fix the model and the invariant), or the
   code diverged from the model (add the missing conformance mapping).
3. A defect found by fuzzing keeps its minimised input (§7.2).
4. The fix's pull request names the defect and the test, so the trace
   matrix shows both.

## 17. Tooling summary

| Tool | Use | Status |
|---|---|---|
| `cargo test`, `insta` | unit, table and snapshot tests | in use |
| `proptest` | property and stateful tests | in use |
| `jsonschema` | validating configs against the generated schema | in use |
| `cargo-fuzz` (nightly toolchain) | fuzzing | in use, nightly (`cargo xtask fuzz`) |
| Quint | model checking, ITF trace generation | in use, nightly (`cargo xtask models`, `replay --fresh`) and by `cargo xtask replay --regen` |
| `cargo xtask` (`ci`, `trace`, `libshr`, `replay`, `mutants`, `soak`, `cross`, `schema`, `gen-reference`, `dist`, `props`, `models`, `stress`, `fuzz`) | project-specific checks | in use |
| `tempfile`, `pinout-testproc`, the `Run` harness | integration tests | in use |
| TLC (Java) | exhaustive model checking of every configuration | nightly (`cargo xtask models`), see spec/README.md |
| `cargo xtask doc-examples`, `cargo xtask unsafe-inventory` | document and `unsafe` checks | planned |
| `criterion` | benchmarks | planned |
| `cargo-llvm-cov`, `cargo-mutants` | adequacy | planned |
| ASan, LSan, TSan, valgrind, Miri | memory and thread safety | planned |

## 18. Known limits

- **libshr internals** are trusted, not verified here. pinout tests what it
  relies on (round trips, blocking and non-blocking behaviour, error codes)
  and runs on both architectures. libshr's own models and stress harnesses
  cover its lock-free algorithms.
- **Timing.** Latency budgets are tested statistically on unloaded
  runners. A heavily loaded host can exceed them, and that is not treated
  as a failure.
- **Real AI agents** aren't used in tests. The board example uses scripted
  processes, so results are deterministic. pinout never interprets board
  contents, so agent behaviour doesn't change what is being tested.
- **Only one machine so far.** Everything reported as passing in this
  document was run on one x86_64 development machine. aarch64, musl, the
  minimum Rust version and other kernels wait for the first CI run.
- **Kernel 5.3 itself** isn't in the matrix, since no maintained
  distribution ships it. 5.4 is the oldest kernel tested.
