# pinout — Testing and Verification Plan

Status: Draft 1 · 2026-12-12
Requirements: [REQUIREMENTS.md](REQUIREMENTS.md) ·
Specification: [SPECIFICATION.md](SPECIFICATION.md) ·
Design: [DESIGN.md](DESIGN.md) · Models: [../spec/](../spec/README.md)

This plan says how pinout is shown to meet its requirements and to behave
as its specification says. It covers every layer, from the formal models to
week-long soak runs. It refines REQUIREMENTS NF-8 to NF-8c and SPECIFICATION
§16, and it uses the structure of DESIGN.md: a pure core (`pinout-core`), a
runtime (`pinout`), and the libshr bindings (`libshr-sys`, `shr`).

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
| Model checking | Protocol designs are safe in every interleaving | Quint, TLC | §5.1 |
| Spec-driven unit tests | Each rule in the spec is implemented as written | `cargo test`, `insta`, `rstest` | §4 |
| Property-based tests | Rules hold for generated inputs, not only chosen ones | `proptest`, `proptest-state-machine` | §6 |
| Conformance tests | The code implements the models | Quint ITF traces, `xtask replay` | §5.2 |
| Fuzzing | No input crashes, hangs or corrupts state | `cargo-fuzz` (libFuzzer), `arbitrary` | §7 |
| FFI and `unsafe` checks | Bindings and OS calls are memory-safe | ASan, LSan, TSan, valgrind, layout tests | §9 |
| Integration tests | Behaviour with real processes and objects | `pinout-testproc`, `assert_cmd` | §8 |
| End-to-end, soak, chaos | Real applications, long runs, hostile conditions | example apps, fault injection | §10 |
| Performance tests | NF-3, NF-4, NF-5, NF-5a budgets | `criterion`, scripted benchmarks | §11 |
| Mutation testing | The tests can fail | `cargo-mutants`, model mutants | §12.2 |

---

## 3. Traceability

### 3.1 Tagging

Every test that verifies a requirement or a specification rule says so in
a doc comment, in one fixed form:

```rust
/// verifies: P-8, P-8a, P-8c; spec: §7.5
#[test]
fn stop_runs_steps_in_order_and_skips_waits_after_exit() { ... }
```

Quint properties carry the same tag in a comment above the definition, and
integration scenarios carry it in their scenario table (§8.3).

### 3.2 The matrix

`cargo xtask trace`:

1. reads every requirement ID and priority from REQUIREMENTS.md, and every
   section number from SPECIFICATION.md;
2. collects the `verifies:` tags from Rust tests, Quint files and scenario
   tables;
3. writes `target/trace/matrix.md` (requirement → tests) and
   `target/trace/orphans.md` (tags that name no requirement, which are
   errors);
4. fails if a requirement due in the current milestone has no test. A
   requirement is due if its priority is covered by the milestone (P1 from
   M4, P2 from M6, and the milestone table of SPECIFICATION §17 for
   anything earlier).

A requirement that can only be verified by inspection, such as NF-2's limit
on where `unsafe` may appear, carries an `inspect:` tag that names the
check: for NF-2, the `unsafe` inventory of §9.4.

### 3.3 Spec coverage

The same tool lists the specification sections that no test names.
Sections that are pure description (the glossary, open questions) are
excluded by a list in `xtask`. Every other uncovered section is reported in
the nightly summary.

---

## 4. Specification-driven unit tests

The specification is written as tables, grammars and algorithms, and each
of those becomes a test suite. Test data that comes straight from a table
in the specification lives in `tests/spec_tables/*.toml`, with a comment
naming the table. Reviewers can then compare the two side by side.

### 4.1 From tables: decision-table tests

| Spec source | Test suite | Technique |
|---|---|---|
| §3.1 numbers, durations, sizes | `units.rs` | every unit, boundary (0, max, overflow), every malformed shape |
| §3.3 to §3.7 key tables | `config_keys.rs` | each key: default, accepted type, rejected type, wrong-kind error (SO-6d) |
| §4.3 kinds and levels | `levels.rs` | each kind × each `per` × each dependency level, with the expected level or error |
| §4.8 built-ins | `builtins.rs` | name, level and value; `instance+spawn` legal only in check, action, step and liveness fields (NS-6a) |
| §5.1 physical names | `naming.rs` | each object class, reserved prefixes, `_<pid>` splitting of ids that contain `_` |
| §7.6 exit handling | `exit_decisions.rs` | **exhaustive** decision table (§4.2) |
| §8.5 commands | `commands.rs` | each command's grammar, priority gate (P1 build rejects P2 commands), allow-list check (I-6) |
| §8.7 signals | `signals.rs` | each signal × each app state |
| §10.2 managed messages | `managed_proto.rs` | each message, each direction, capability checks |
| §11.1 seed values | `seed_values.rs` | each row: input value → exact stored bytes and type |
| §11.3 `pinout map` exit codes | `map_cli.rs` | each operation × outcome → exit code and output |
| §15.1 exit codes | `exit_codes.rs` | each code reached by at least one test, through the CLI |

### 4.2 Exhaustive decision tables

Some rules are a function of a small number of finite inputs. For those,
the test enumerates **every** combination, rather than picking examples.
The exit-handling rule (§7.6) is the main one:

```
inputs:  app state      { Starting, Running, Degraded, Stopping }
         slot state     { Starting, OnReady, Ready, Stopping(any AfterStop) }
         slot intent    { Run, StoppedByCommand, Removing }
         restart policy { always, on-failure, never }
         exit status    { 0, non-zero, signal, signal+core }
         history        { below give_up_after, reaching it }
output:  next slot state, effects (on-stop, backoff timer, abort, criticality)
```

The expected outputs are written once, in a reviewed table
(`tests/spec_tables/exit_decisions.toml`, about 1,000 rows generated from a
compact rule list, then checked by hand at the boundaries). The test runs
the core on every row. The same technique covers selector resolution
(§8.4), command merging (§8.6) and criticality (S-5, S-5a).

### 4.3 From grammars

The template grammar (§4.6), the expression grammar (§4.7), the control
line grammar (§8.2) and the selector grammar (§8.4) each get:

- one positive test per production, and one negative test per way a
  production can fail;
- every example written in the specification, extracted automatically
  (§4.6);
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
negative config that produces it. The test `every_code_is_tested` walks the
`CODES` table and fails on any code that no fixture triggers. Diagnostics
are snapshotted with `insta`, in the plain `file:line:col: path: message`
form, so a change in wording or position shows up in review (CFG-2,
CFG-2a). A further test checks that a config with *n* independent errors
reports all *n* (CFG-2a).

### 4.6 Executable documentation

`cargo xtask doc-examples` extracts every fenced `toml` block from
SPECIFICATION.md, ARCHITECTURE.md, README.md and the user guide, and runs
`pinout check` on each. A block is a full config, a fragment that is
completed from a named skeleton (marked with an HTML comment above it), or
deliberately invalid (marked `<!-- expect-error: code -->`). It does the
same for `pinout …` command lines in `sh` blocks, checking only that they
parse. So the documents can't drift from the implementation.

---

## 5. Formal verification and model conformance

### 5.1 Model checking

The Quint models in `spec/` are checked as described in
[spec/README.md](../spec/README.md):

| Model | Protocol | Checked in CI |
|---|---|---|
| `lifecycle.qnt` | application, stage and slot lifecycles, scheduling, shutdown | small configurations every PR; all configurations nightly |
| `reload.qnt` | reload with rolling restart, scaling, objects, queued reloads | as above |
| `tap.qnt` | tap and untap with writers, tee, restarts, hold and no-hold | as above |

Each model also keeps:

- **reachability witnesses**: properties expected to be violated, which
  show that the interesting states are reachable, so an invariant can't
  pass vacuously;
- **mutants**: deliberate design errors that must each violate an
  invariant. The CI job runs them and fails if a mutant passes.

**When the design changes.** A change to a modelled protocol (§6, §7.5 to
§7.7, §8.6, §9, §10.3, §10.7) must update the model in the same pull
request. The pull-request template asks the question, and review checks
it.

**Candidates for new models**, if a defect or a design change shows the
need: the managed settings exchange on its own (outstanding messages,
timeouts, relaunch), and the reply-queue protocol of `ctl`.

### 5.2 Conformance of the code with the models

The models only help if the code implements them. Three mechanisms tie the
two together (DESIGN §15.3):

1. **Invariants in Rust.** Every model invariant has a Rust function with
   the same name over `Core` (`atMostOneLive`, `noLaunchWhileStopping`,
   `minReadyKept`, `fifoPerWriter`, and so on). In test builds, the core
   harness calls all of them after every event, in every test. So every
   core test is also an invariant test.
2. **Trace replay.** `quint run --mbt --out-itf` produces random
   executions of each model. `cargo xtask replay` maps each model action to
   core events, runs them, and after each step compares the core's
   `abstract_state()` with the trace's state. The mapping for each model
   lives in `tests/conformance/<model>.rs`.
   - Every PR replays a fixed set of 200 seeds per model.
   - Nightly runs 5,000 fresh seeds per model. A failing seed is saved to
     `tests/conformance/regressions/` and replayed from then on.
3. **Mutant parity.** Each model mutant is re-created in the core behind
   `cfg(mutant = "…")`. CI builds each one and checks that the
   conformance tests fail. A surviving mutant means the mapping has lost
   coverage, and it fails the nightly job.

**Coverage of the mapping.** The replay records which model actions it
executed. If some action never appears across the fixed seeds, the job
fails, so a seed set can't quietly stop exercising part of a model.

---

## 6. Property-based testing

`proptest` runs with 256 cases per property in the PR gate, and 100,000
nightly with a fresh seed. Failures are minimised automatically, and the
minimised case is committed to `proptest-regressions/`.

### 6.1 Properties by area

| Area | Property | Req / spec |
|---|---|---|
| Templates | parse never panics; a template of literals only renders to itself with `$$` → `$`; rendering is deterministic; the result is secret iff some input was | CFG-3, NS-4, P-11d |
| Expressions | evaluation equals a reference evaluator on `i128` whenever the reference stays in `i64`, and is an overflow error otherwise; parse(print(e)) = e | NS-2b, NS-2c |
| Units | parse(print(d)) = d for durations and sizes; ordering is preserved | §3.1 |
| Variables | counter draws never repeat within an application instance, across any sequence of slot creations, deletions and restarts; a dry run leaves draws unchanged; pins survive any number of restarts | NS-3b, CFG-10, P-9c |
| Levels | computed level ≥ level of every dependency; adding a dependency never lowers a level | NS-7b |
| Control lines | parse(render(cmd)) = cmd for every command, with percent-encoding of arbitrary values; any line over 4 KiB or invalid UTF-8 is rejected, never mis-parsed | C-1a |
| Selectors | resolution returns a subset of live, non-tool slots; `*` returns all of them; a pid matches only the current generation | C-1b |
| Scheduler | per slot, operations complete in arrival order; a duplicate of current or last pending is never queued twice; shutdown leaves no pending operation | C-3, C-3a, C-3b, C-3c |
| Backoff | delays are non-decreasing in k and never exceed `backoff_max`; the history never holds events older than the window | S-4, S-4a |
| Reload diff | diff(a, a) is empty; diff is symmetric in added and removed; fingerprints are equal iff group-level renderings are equal | C-7c |
| Seeds and snapshots | for any map contents, snapshot then reseed gives byte-identical entries; compact JSON of a table is canonical (same bytes for equal tables) | BB-1, BB-2 |
| Manifest | read(write(m)) = m; a manifest with unknown line types is still readable (forward compatibility) | §5.5 |
| Managed protocol | parse(render(msg)) = msg; lines over 16 KiB are rejected; the rate limiter never passes more than 50 per second | MP-1, MP-6 |
| Output splitting | concatenating emitted pieces gives back the input bytes, for any chunking of the stream; no piece exceeds 64 KiB | O-2b |

### 6.2 Stateful properties of the core

`proptest-state-machine` drives `pinout-core` with random sequences of
events: commands, exits (with current and stale generations), check
results, timer firings (including cancelled ones), signals and reloads,
against a configuration drawn from a generator of small, valid
applications. After each event it checks:

- every model invariant (§5.2);
- no panic, and no effect that names a slot that doesn't exist;
- the effects are consistent with the state: no `Start` for a slot whose
  previous generation is alive (P-10c), and no `Start` at all once
  shutdown has begun;
- liveness under fairness: if the generator stops sending commands and
  every start succeeds, the core reaches `Running` or exits. This is
  checked by running the "everything succeeds" responder to quiescence.

This covers configurations and event mixes that the models abstract away,
such as larger groups, several stages and real templates. The models cover
exhaustiveness at small scale.

---

## 7. Fuzz testing

### 7.1 Targets

Fuzz targets live in `fuzz/` (`cargo-fuzz`, libFuzzer). Each target asserts
"no panic, no hang (1 s per input), no unbounded memory (256 MiB)", plus the
oracle listed.

| Target | Input | Oracle beyond no-crash |
|---|---|---|
| `config` | arbitrary bytes as a TOML config | diagnostics are well-formed (valid spans inside the input) |
| `config_structured` | `arbitrary`-generated config ASTs, printed as TOML | a config that validates also renders every template in a dry run |
| `template` | template text | render with a fixed scope never panics; parse/print round trip |
| `expr` | expression text | agrees with the reference evaluator |
| `control_line` | one control queue item (bytes) | accepted lines round-trip through render |
| `managed_line` | one fd 3 line | unknown verbs are ignored, never fatal |
| `seed_file` | TOML or JSON seed file | entries convert per the §11.1 table |
| `snapshot` | snapshot JSON | read then write is byte-identical for valid inputs |
| `manifest` | manifest text | `clean` planning never selects a name outside the manifest or the fallback rule |
| `http_request` | raw HTTP request bytes | only `/health`, `/status`, `/describe` succeed; headers over 8 KiB are refused |
| `core_events` | `arbitrary` sequence of core events for a fixed app | all invariants hold (as §6.2, but guided by coverage) |
| `tee_items` | sequence of items with arbitrary types and vector layouts | output items are identical to input items, in order (real `/dev/shm`) |

### 7.2 Corpus and schedule

- **Seed corpus**: every config and fragment in the documents and tests,
  every control line in the spec, the testproc's managed transcripts, and
  snapshots from integration runs.
- **PR gate**: each target runs for 60 s, to catch obvious regressions in
  parsers touched by the PR.
- **Nightly**: each target runs for 1 hour with ASan, and the corpus is
  merged and kept in a separate repository to stay small.
- **Crashes** become regression tests: the minimised input goes into
  `tests/fuzz_regressions/<target>/`, and a unit test replays all of them on
  every PR.
- **Coverage reports** for the fuzz corpus are generated weekly, to find
  parser branches the corpus never reaches.

---

## 8. Integration testing

### 8.1 Harness

Integration tests run the real `pinout` binary against real libshr objects
in `/dev/shm`, with `pinout-testproc` playing every kind of component.

- **Isolation.** Each test gets a unique app id (`t_<test>_<rand>`), a
  `tempfile` working directory, and its own object names. Tests run in
  parallel.
- **Waiting.** The harness reads pinout's JSON log through a pipe, and
  `run.wait_for(event, timeout)` waits for a matching record. There are no
  fixed sleeps. Timeouts are generous (10× the expected time) and only
  bound failures.
- **Leak check.** After every test, the harness checks that no `/dev/shm`
  name of the test's app id remains and no process with its
  `PINOUT_INSTANCE` value is alive. A leak fails the test, even if the test
  itself passed (NF-7).
- **Teardown.** If a test fails or panics, a drop guard SIGKILLs pinout
  and runs `pinout clean --force`, so a failure never affects later tests.
- **Time control.** Backoff, give-up and timeout values in test configs are
  scaled down (milliseconds), so timing scenarios run in seconds.

### 8.2 `pinout-testproc`

One helper binary, configured by flags and by a script on stdin, so a test
can change its behaviour while it runs:

| Capability | Flags |
|---|---|
| Exit, crash, core dump | `--exit-code`, `--crash-after`, `--abort` |
| Hang, ignore signals | `--hang`, `--ignore-term`, `--block-signals` |
| Slow or failed readiness | `--ready-after` (opens a port, or sends `ready` when managed), `--never-ready` |
| Flood output | `--flood-lines`, `--line-length` |
| Children | `--fork-children n` (for process-group kills), `--daemonize-child` (escapes the group: tests the limits of P-14) |
| Queues | `--write-seq <q>` writes sequence-numbered items tagged with its id; `--read-check <q>` reads and verifies per-writer order, no loss, no duplicates |
| Maps | `--map-claim <map>` claims tasks with compare-and-swap |
| Control | `--send-command <q> <cmd>` |
| Managed | `--managed` speaks §10, records every setting, hold and release to a log, and supports `--nack`, `--slow-ack`, `--no-cap hold` |
| Environment | `--dump-env <file>`, `--dump-limits <file>` |

### 8.3 Scenario catalogue

Each scenario is one test function, and the table is also the trace source
(§3). The NF-8a scenarios are marked ★.

| ID | Scenario | Verifies |
|---|---|---|
| IT-01 ★ | Three stages start in order; each waits for the previous to be ready; shutdown in reverse | ST-2, ST-3 |
| IT-02 ★ | Crash, restart with backoff timings within tolerance; give-up after N in window | S-1, S-2, S-4, S-4a |
| IT-03 ★ | Critical group failure shuts down with exit 2; `min_ready` threshold | S-5, S-5a |
| IT-04 | Non-critical failure → degraded; `/health` 503; recovery → 200 | S-5b, O-4, O-4a |
| IT-05 ★ | Rolling restart in batches; next batch waits for ready | P-9, P-9a |
| IT-06 ★ | Stop steps in order; `--ignore-term` escalates to SIGKILL after grace | P-8, P-8a, P-10 |
| IT-07 ★ | Failure in stage 2 at startup: stage 1 stopped, all objects destroyed, exit 2 | S-6, SO-4a |
| IT-08 ★ | Orphans: `sh -c` wrapper and forked children all killed by group signal; pinout killed → children get `death_signal` | P-14, P-15 |
| IT-09 ★ | `kill -9` pinout; `pinout clean` removes processes and objects; second clean is a no-op | NF-7a, CLI-1d |
| IT-10 | Pid reuse: a stopped leader's pid is reused by an unrelated process; pinout never signals it | P-10a |
| IT-11 | No relaunch before exit: restart of a slow-to-exit process never overlaps | P-10c |
| IT-12 | Pre-check failure and retries; ready-check timeout per attempt | P-5, P-6, P-6b |
| IT-13 | On-ready queue message written with the right fields; required action failure fails the start | P-7, P-7d |
| IT-14 | Variables: per-instance ports, pinned across restarts; command-line override | NS-3, P-9c, CFG-6 |
| IT-15 | Environment: `inherit_env` modes, `PINOUT_*` markers, limits and nice applied | P-11, P-11a, P-12, P-15a |
| IT-16 | Output flood: pinout keeps reading, drops are counted and reported, the child never blocks | O-2, O-2c |
| IT-17 ★ | Control commands from a process via the control queue; merging of duplicates | C-1, C-3b |
| IT-18 | Concurrency: a 90 s stop of one group doesn't delay a command for another (< 50 ms) | C-3, NF-3 |
| IT-19 | Signals: TERM → shutdown; second TERM → escalate; HUP → reload (P2) | C-6, C-6a |
| IT-20 | Two instances of one app run side by side; `list` and `<app>:<pid>` targeting | G7, CLI-1g |
| IT-21 | `ctl` replies: accepted and done; timeouts; wrong target exit 4 | CLI-1h |
| IT-22 | Reload: each kind of diff applied; `min_ready` kept during roll; queued reload | C-7 to C-7h |
| IT-23 | Scale up and down; counters never reuse values; `max_instances` refusal | S-9, S-9a, BB-6 |
| IT-24 | Managed: handshake, settings, `set` with ack, nack revert, timeout revert, liveness restart | MP-1 to MP-8 |
| IT-25 | Tap and untap under load with three sequence writers; reader verifies order and completeness; a writer restarts mid-tap | MP-9, MP-9a, MP-4 |
| IT-26 | Unordered untap: no loss or duplicates, reordering allowed | MP-9c |
| IT-27 | Fan-out: blocking and lossy outputs, drops counted, order per output | BB-7 |
| IT-28 | Blackboard run: seed, agents claim tasks by CAS, finish condition, snapshot; reseed from snapshot | BB-1 to BB-5 |
| IT-29 | `pinout map` access guard inside and outside the app; `--no-guard` | BB-3, BB-3a |
| IT-30 | Jobs: fixed rate, overlap skipped, timeout kill; watches trigger reload after settle | H-5, H-6 |
| IT-31 | Daemon mode and pid file; systemd notify socket messages and watchdog | H-7, H-8 |
| IT-32 | Logging outputs: file rotation, syslog, journald; secrets redacted in every output | O-1, P-11d |
| IT-33 | `/dev/shm` not writable or nearly full: clear error or warning | SO-7, SO-7a |
| IT-34 | Object name already exists: exit 3, nothing else created | SO-2b, SO-4a |
| IT-35 | 500 instances and 100 objects start, run and stop cleanly | NF-5 |

### 8.4 CLI tests

`assert_cmd` tests for every subcommand: usage errors (exit 64), `--help`
output snapshotted with `insta` (NF-9), JSON output validated against its
JSON schema (O-5, I-1), and each exit code of §15.1.

---

## 9. FFI, `unsafe` and OS-level verification

### 9.1 Layout and ABI

- `size_of` and field offsets of `sh_vec_s`, `sq_item_s` and `sm_item_s`
  asserted on every target, against values a small C program prints in
  `build.rs` (catches the x86_64 pad, DESIGN §3).
- The CI `bindgen` job diffs hand-written declarations against generated
  ones.

### 9.2 Sanitizers and checkers

| Tool | Runs on | Catches |
|---|---|---|
| AddressSanitizer | `shr` tests, fuzz targets, nightly integration | use-after-free and overflow around libshr buffers |
| LeakSanitizer | `shr` tests | `RecvBuf` not freed, handles not closed |
| ThreadSanitizer | `shr` multi-thread tests, nightly | data races across reader threads and the blocking pool |
| valgrind memcheck | `shr` tests, weekly | uninitialised reads passed to C |
| Miri | `pinout-core` | undefined behaviour in pure code (the core has no FFI, so Miri can run it) |

### 9.3 Spawn safety

- A stress test spawns 1,000 children while other threads allocate and log
  heavily, to expose a `pre_exec` closure that allocates or takes a lock.
- A test checks the `PR_SET_PDEATHSIG` race: pinout is killed between
  `fork` and `exec`, and the child must exit, not run orphaned.
- Every `unsafe` block is listed by `cargo xtask unsafe-inventory`. A new
  block fails the check until it's added to the inventory with a reviewed
  justification (NF-2).

### 9.4 Weak memory

libshr's own lock-free correctness is libshr's to verify, with its own
models and harnesses. pinout's part is to run every test, integration ones
included, natively on aarch64 (NF-8c). The tap and fan-out tests under
load (IT-25, IT-27) are repeated 100 times nightly on aarch64.

---

## 10. End-to-end, soak and chaos testing

### 10.1 Example applications

Two applications in `examples/`, which also serve the user guide (NF-9):

- **quotes**: three stages, readers → servers → writer, with queues, a map
  registry, per-instance ports, a managed handler and a job;
- **board**: a blackboard of agent processes, which are scripted testprocs
  rather than real AI agents, with seed, fan-out, finish and snapshot.

Each has an end-to-end test that runs it, drives it with load, exercises
the operator workflow (status, tap, reload, scale, restart), shuts it down,
and checks its outputs.

### 10.2 Soak

Nightly for 2 hours, and before each release for 24 hours: the quotes
application under steady load, with a random operator action every minute.
The test watches pinout's RSS, file descriptors, threads and `/dev/shm`
usage, and fails on growth beyond fixed bounds. That catches leaks of
handles, timers or slab entries.

### 10.3 Chaos

A chaos driver injects faults during soak runs, and each fault has an
expected outcome:

| Fault | Expected |
|---|---|
| `kill -9` of random instances | restart per policy; no item loss beyond what the killed process held |
| `SIGSTOP` of an instance for longer than its liveness timeout | hang detected, restarted (MP-8) |
| `SIGSTOP` of pinout for 30 s | after `SIGCONT`, all exits during the pause are handled; no double launch |
| `/dev/shm` filled | object creation fails cleanly at reload; running objects unaffected |
| file descriptor limit reached | spawn failures handled as failed starts, never a crash |
| log destination blocked (syslog down, disk full) | children keep running; drops counted (O-2c) |
| `kill -9` of pinout at a random moment | `pinout clean` recovers fully (NF-7a) |
| clock jump (wall clock) | no effect: timers use the monotonic clock |

---

## 11. Performance and resource tests

| Requirement | Test | Pass |
|---|---|---|
| NF-3 exit detection | testproc exits on a signal from the harness; time to `exited` log record, 1,000 samples | p99 < 50 ms |
| NF-3 command latency | `ctl --no-wait status` to the accepted log record, idle app | p99 < 50 ms |
| NF-4 idle CPU | utime + stime over 60 s, with 100 objects and 50 idle instances | < 0.5 % of one core |
| NF-5 scale | IT-35 | passes |
| NF-5a start overhead | 500 instances of `/bin/sleep`, no checks, time to Running | < 5 s |
| NF-5a memory | RSS at Running in the test above | < 50 MB |
| Core throughput | `criterion`: events per second through `Core::handle`; status document for 500 slots | regression > 10 % fails nightly; status < 5 ms |
| Tap overhead | per-item latency added by a tap, 1 KiB items | reported, tracked (open question 2 in SPECIFICATION §18) |

Performance tests run on dedicated, unshared runners for both
architectures. Results are stored per commit, and the nightly report shows
the trend.

---

## 12. Test adequacy

### 12.1 Coverage

`cargo llvm-cov` on unit, property, core and conformance tests:

| Crate | Line | Branch |
|---|---|---|
| `pinout-core` | ≥ 90 % | ≥ 85 % |
| `shr` | ≥ 85 % | — |
| `pinout` (runtime), including integration tests | ≥ 75 % | — |

Coverage is a floor and a pointer to gaps, not a goal in itself. A pull
request that lowers coverage of `pinout-core` must say why.

### 12.2 Mutation testing

- `cargo-mutants` runs weekly on `pinout-core`, and on any PR that changes
  `pinout-core/src/{slot,sched,reload,managed}` (scoped to the changed
  files). Surviving mutants are triaged: a new test, or a recorded reason
  the mutant is equivalent.
- The model mutants (§5.1) and their code twins (§5.2) are checked as part
  of their jobs.

---

## 13. Continuous integration

### 13.1 Pipelines

```
 pull request (gate, < 15 min)            nightly                        release
 -----------------------------            -------                        -------
 fmt, clippy (deny lints, DESIGN 14.3)    proptest 100k cases            everything in nightly
 unit + spec tables + doc examples        fuzz 1 h/target (ASan)         24 h soak + chaos
 proptest 256 cases                       all model configs + mutants    kernel matrix (5.4, LTS, latest)
 core harness + invariants                replay 5,000 fresh seeds       distro matrix (glibc, musl)
 conformance: 200 seeds/model             mutant parity                  upgrade tests (X-2)
 model check: small configs               sanitizers, Miri               trace matrix: no P1/P2 gaps
 fuzz smoke 60 s/target                   integration x100 on aarch64
 integration: x86_64 + aarch64 native     soak 2 h, perf + trends
 trace check (milestone)                  cargo-mutants (weekly)
 musl build
```

### 13.2 Platforms

| Dimension | Values |
|---|---|
| Architecture | x86_64, aarch64: native runners only (NF-8c) |
| C library | glibc, musl static (NF-1a) |
| Kernel | 5.4 (oldest LTS with pidfds, standing in for the 5.3 minimum), current LTS, latest stable: release pipeline, in VMs |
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

---

## 15. Milestone entry and exit criteria

| Milestone | Test work completed before exit |
|---|---|
| M1 | `shr` tests on both architectures; layout tests; sanitizers job; bindgen diff |
| M2 | Spec-table suites for §3 and §4; diagnostics coverage; template and expression properties; `config`, `template`, `expr` fuzz targets; doc-example check |
| M3 | Core harness; lifecycle conformance (invariants, replay, mutant parity); exit decision table; integration IT-01 to IT-03, IT-06 to IT-08, IT-10 to IT-16, IT-34 |
| M4 | Scheduler properties; control fuzz target; IT-04, IT-09, IT-17 to IT-20, IT-35; performance tests for NF-3 to NF-5; trace matrix with no P1 gaps. **First usable version.** |
| M5 | Reload conformance; reload and board properties; seed, snapshot and HTTP fuzz targets; IT-05, IT-21 to IT-23, IT-27 to IT-33; quotes and board examples end to end |
| M6 | Tap conformance; managed protocol fuzz target; IT-24 to IT-26; soak and chaos; compatibility corpus started; trace matrix with no P2 gaps. **1.0.** |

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

| Tool | Use |
|---|---|
| `cargo test`, `rstest`, `insta` | unit, spec-table and snapshot tests |
| `proptest`, `proptest-state-machine` | property and stateful tests |
| `cargo-fuzz`, `arbitrary` | fuzzing |
| Quint, TLC (Java) | model checking, ITF trace generation |
| `cargo xtask` (`trace`, `replay`, `doc-examples`, `unsafe-inventory`) | project-specific checks |
| `assert_cmd`, `tempfile`, `pinout-testproc` | integration tests |
| `criterion` | benchmarks |
| `cargo-llvm-cov`, `cargo-mutants` | adequacy |
| ASan, LSan, TSan, valgrind, Miri | memory and thread safety |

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
- **Kernel 5.3 itself** isn't in the matrix, since no maintained
  distribution ships it. 5.4 is the oldest kernel tested.
