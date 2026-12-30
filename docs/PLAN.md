# pinout — Implementation Plan

**Status:** Draft 4 · 2026-12-19
**Inputs:** [REQUIREMENTS.md](REQUIREMENTS.md) (what), [SPECIFICATION.md](SPECIFICATION.md)
(exact behaviour), [DESIGN.md](DESIGN.md) (code structure),
[TESTING.md](TESTING.md) (how each step is verified), [spec/](../spec/) (Quint models).

This document says **in what order** pinout is built, **what each step
delivers**, and **when a step is done**. It adds no behaviour: where it
and the specification disagree, the specification wins.

Draft 3 recorded where the build stands; Draft 4 adds the first CI runs. Every work package has a
**Status** column, taken from the code and not from intentions: *done*,
*partly* (with what is missing), *in progress*, or *not done*. Everything
that is a gap rather than a decision is collected in §16.

In one line: M0 to M6 are built, with the gaps of §16, and all of M7
but affinity (P-12a) and skiplists (SO-6c). Every P1 and P2 requirement has a tagged test, and `cargo xtask
ci` passes in CI on native x86_64 and aarch64 runners, with Rust stable
and 1.85; a static musl binary is built and the tests pass against musl.
The latest release is 0.5.0; a tag `v<version>` makes one
(docs/RELEASING.md).

The milestones M1 to M7 are those of SPECIFICATION §17. Each is broken
into work packages (`M3-4` is the fourth package of M3). A work package is
one or a few pull requests, small enough to review in one sitting.

---

## 1. Rules of the build

1. **Core first.** In every milestone the pure logic in `pinout-core` is
   written and tested with the harness before the runtime that drives it
   (DESIGN §16). A behaviour that can be tested without processes is
   tested without processes.
2. **A thin slice early, then widen.** Each milestone starts with the
   narrowest end-to-end path that runs, and grows from there. For M3 that
   path is: one stage, one group, one `/bin/sleep`, started and stopped.
3. **Tests arrive with the code.** A package isn't merged without the
   tests TESTING.md assigns to it, each tagged
   `/// verifies: <ID>; spec: §<n>` (TESTING §3.1).
4. **The models are the reference for the protocols.** Lifecycle, reload
   and tap code is written against `spec/*.qnt`, and a change of protocol
   changes the model in the same pull request (TESTING §5.1).
5. **P1 before P2.** P2 code sits behind the `p2` feature from its first
   line, so the P1-only build that M4 ships stays buildable.
6. **No public interface is frozen before 1.0** (X-2), but every change to
   one after M4 is recorded in `CHANGELOG.md`.

**Definition of done for a work package**

- the code builds with no warnings under the workspace lints, on x86_64
  and aarch64;
- its tests pass, and are tagged with the requirement IDs they verify;
- no `unsafe` outside `libshr-sys`, `shr` and `pinout::os` (NF-2), and
  each new `unsafe` block has a `// SAFETY:` comment;
- nothing in `pinout-core` reads a clock, spawns a task or touches a file
  (enforced by `clippy.toml`, DESIGN §2);
- user-visible behaviour matches the specification section it names, or
  the specification is corrected in the same pull request.

---

## 2. Shape of the work

```
 M0 scaffold
  |
  v
 M1 libshr-sys, shr (queues)
  |
  +------------------------+
  v                        |
 M2 config, vars, check    |
  |                        |
  v                        v
 M3 core lifecycle  --->  M3 runtime: objects, spawn, start/stop, logs
  |
  v
 M4 control, CLI, signals, health, jobs, hooks, daemon
  |                                         ==> 0.1: all P1, first usable
  +------------------+------------------+
  v                  v                  v
 M5a control plane  M5b maps and       M5c host and
 replies, status,   blackboard         observability
 scale, reload                         (independent of 5a, 5b)
  |                  |
  +--------+---------+
           v
 M6 managed processes, taps, tee, tool groups
  |                                         ==> 1.0: all P2
  v
 M7 P3 items, as needed
```

M2 needs only type names from `shr`, so M1 and M2 can overlap. M5a, M5b
and M5c depend on M4 and hardly on each other, and can be done in any
order or in parallel. M5b waits on libshr additions (§11).

M3 and M5 are the two large milestones. M3 carries the most design risk
(the core, spawning, exit handling), so it gets the most verification
(the first model conformance work lands there).

---

## 3. M0 — Scaffold

**Goal:** an empty workspace in which every later package has a place to
go, and a gate that already runs.

| # | Work | Refs | Status |
|---|---|---|---|
| M0-1 | Workspace `Cargo.toml`: four crates plus `xtask` and `tests/testproc`; edition 2024; `rust-version`; `[workspace.lints]` (deny `unsafe_code` by default, allowed per crate; deny `unwrap`/`expect`/`panic` outside tests and init); `clippy.toml` with the disallowed clock calls for `pinout-core` | DESIGN §2, §14.3; NF-2 | Done, except that `clippy.toml` holds only the test allowances: the rule that the core reads no clock is kept by the crate having no such dependency and by review, not by a disallowed-methods list |
| M0-2 | Pin libshr: record the commit pinout builds against in `libshr.rev`; `cargo xtask libshr` fetches and builds it at that commit into `target/libshr`, and sets `LIBSHR_DIR` | NF-2a | Done |
| M0-3 | `cargo xtask ci`: fmt, clippy, tests, the Quint small configurations. One command runs the same gate locally and in CI | TESTING §13.1 | Partly: fmt, clippy, a compile check of the fuzz targets, `cargo doc` with warnings denied, the tests, the fixed-trace replay, the P1-only build and its tests, two stress runs of the integration suite pinned to one CPU, the performance measurements in a release build, the compile check for the static target, and `trace --require P2`; it passes on the development machine. It does not run the Quint configurations, which run nightly with the soak and chaos runs (§16.6) |
| M0-4 | CI workflow on native x86_64 and aarch64 runners, plus a musl build job | NF-1, NF-8c, NF-1a | Done: `.github/workflows/ci.yml` runs the gate on `ubuntu-24.04` and `ubuntu-24.04-arm` with Rust stable and 1.85, and builds and tests a static musl binary on Alpine. All five jobs pass (first green run on 2026-12-19, about 7 to 8 minutes each) |
| M0-5 | `cargo xtask trace` skeleton: reads the requirement tables and the `verifies:` tags, prints the matrix, and can fail on gaps for a given priority | TESTING §3.2 | Done |
| M0-6 | `CHANGELOG.md`, pull-request template (asks "does this change a modelled protocol?") | TESTING §5.1 | Partly: `CHANGELOG.md` exists; no pull-request template |

**Exit:** `cargo xtask ci` passes on an empty workspace on both
architectures.

**State:** met: `cargo xtask ci` passes in CI on both architectures.

---

## 4. M1 — libshr bindings

**Goal:** safe queues from Rust, proven on both architectures.

| # | Work | Refs | Status |
|---|---|---|---|
| M1-1 | `libshr-sys/build.rs`: find libshr, link `libshr.a` with `atomic` and `rt`, `LIBSHR_DYNAMIC`, version stamp, link tests for optional symbols emitting `cfg`s | DESIGN §3; NF-2a | Done. Optional symbols are found by looking in the library file, not by link tests |
| M1-2 | Hand-written declarations for `shared.h`, `shared_q.h`, `shared_map.h`; `sh_vec_s` with the x86_64 pad; layout tests per target; `bindgen` feature and the diff job | spec §1.4; TESTING §9.1 | Partly: declarations and layout tests done; no `bindgen` feature, no diff job |
| M1-3 | `shr::Queue`: create, open, add, addv, timed remove, count, destroy, the post-creation settings; `RecvBuf` and `ItemRef`; `Send` but `!Sync` | spec §1.4; DESIGN §4.1, §4.2 | Done. Handles are `Send` **and** `Sync`: libshr 0.20.0 documents sharing a handle between threads, each thread with its own `RecvBuf` |
| M1-4 | `shr::Error` from `sh_status_e`, with the distinctions the supervisor needs (exists, not found, full, timeout, access) | DESIGN §4.3 | Done (`ShrError` with `ErrorKind`, and `MapError` for map outcomes) |
| M1-5 | `ObjectKind`, `DynKind`, `KINDS`, and the cross-kind existence check | spec §1.4, §1.5; SO-1b | Done for queue and map; no skiplist kind |
| M1-6 | Test support: unique `/dev/shm` names and a drop guard; ASan/LSan and valgrind jobs; Miri for the parts with no FFI | TESTING §9.2 | Partly: unique names and the drop guard (`shr::testing`) done; no sanitizer, valgrind or Miri job |

`shr::Map` was wrapped together with the queue, not left to M5b.

**Exit (spec §17):** queue round trip on x86_64 and aarch64 CI. TESTING
§15: layout tests, sanitizer job, bindgen diff.

**State:** the round trip and the layout tests pass on x86_64 and aarch64
in CI. The sanitizer job and the bindgen diff are open.

---

## 5. M2 — Configuration, variables, `check`

**Goal:** `pinout check` validates the example config of spec §3.8 and
reports every error in a broken one. Everything here is in `pinout-core`
except the CLI shell around it.

| # | Work | Refs | Status |
|---|---|---|---|
| M2-1 | `diag`: diagnostic type, `CODES` table, rendering with file, line, column and key path | CFG-2; DESIGN §5.2 | Done |
| M2-2 | `raw`: serde model of spec §3 with spans and unknown-key rejection; number-or-template and duration fields | CFG-1, CFG-2, CFG-3a, CFG-3b, CFG-4 | Done, as a hand-written spanned tree over `toml_edit` rather than a serde model |
| M2-3 | `vars::template`: parser and renderer (`${a}`, `${a.b}`, `${a.length}`, `$$`, bare `$`) | CFG-3, NS-4 to NS-4c | Done |
| M2-4 | `vars::expr`: parser and checked 64-bit evaluator | NS-2b, NS-2d | Done |
| M2-5 | `vars::scope` and the dependency graph: kinds, evaluation levels, `per`, cycle detection | NS-1, NS-2, NS-7 to NS-7c | Done |
| M2-6 | `vars::eval` and `draws`: pinning, counters, cycles, shell variables through an injected runner | NS-2a, NS-3 to NS-3b, NS-7d | Done |
| M2-7 | Global scope: config variables, variable files, command-line files and pairs, precedence, overrides re-deriving dependents | CFG-6 to CFG-7c, NS-1a, NS-7a | Done |
| M2-8 | `vars::builtins` and availability checking; object names as variables | NS-5, NS-6, NS-6a, CFG-5a | Done |
| M2-9 | `vars::secret`: taint, redaction, the `args` warning | P-11b, P-11d to P-11f | Done |
| M2-10 | `validate` → `model`: names, stages, groups, objects and their options, paths and executables, every template checked including stop steps | CFG-4a, CFG-5, CFG-10, SO-1a, SO-2 to SO-2b, SO-6, SO-6d, ST-1, P-1, P-1b, P-2 | Done |
| M2-11 | `pinout check` with `--strict` and `--run-shell`; exit codes 0, 1, 64 | CLI-1a, CLI-2, CLI-2a, CLI-2d, CLI-3 | Done |
| M2-12 | Test machinery: spec-table loader (`tests/spec_tables/*.toml`), doc-example extraction (`xtask doc-examples`), fuzz targets `config`, `template`, `expr` | TESTING §4, §7; NF-8, NF-8b | Partly: the three fuzz targets done; no spec-table loader (test data is in the tests) and no `xtask doc-examples` |

M2-3 and M2-4 have no dependencies and are good first packages. M2-10 is
the largest, and is best split by config section.

**Exit (spec §17):** the §3.8 example validates, with complete error
reports. TESTING §15: spec-table suites for §3 and §4, one negative test
per diagnostic code, template and expression properties, the three fuzz
targets, doc-example check.

**State:** met, except the doc-example check. The example validates
(`examples/demo.toml`, tested by `crates/pinout-core/tests/example.rs`).

---

## 6. M3 — Objects, stages, supervision

**Goal:** `pinout run` starts an application in stage order, keeps it
running under the restart policy, and shuts it down in reverse, leaving
nothing behind on any exit path.

### 6.1 Core (no processes)

| # | Work | Refs | Status |
|---|---|---|---|
| M3-1 | `Event`, `Effect`, `Core::handle(now, event)`, generations and timer epochs; the `Harness` with its virtual clock and auto-responders | DESIGN §6.2, §6.3, §15.2 | Done. The signature is `Core::handle(now, event, &dyn Host)` |
| M3-2 | `app` and `stage`: application state machine, startup order, shutdown and abort | spec §6; ST-2 to ST-3, S-6 | Done (in `app.rs`; there is no separate `stage` module) |
| M3-3 | `slot`: instance state machine, launch plans, pinned variables kept across restarts, no relaunch before exit | spec §7.1, §7.2; P-9c, P-10c | Done |
| M3-4 | `slot::restart`: exit decision table, backoff, reset after stable, give-up window | spec §7.6; S-1 to S-4c | Done |
| M3-5 | `critical`: critical groups, degraded state, O(1) counters | S-5, S-5b | Done |
| M3-6 | Lifecycle conformance: invariants of `lifecycle.qnt` as Rust checks, `abstract_state()`, `xtask replay` over ITF traces, mutant switches | DESIGN §15.3; TESTING §5.2 | Done: 14 model invariants and 3 code-level ones, 120 fixed traces, 8 mutant switches |

### 6.2 Runtime

| # | Work | Refs | Status |
|---|---|---|---|
| M3-7 | `pinout run` and the startup sequence of spec §6.2: single-threaded validation, limits and environment for pinout itself, then the tokio runtime; supervisor task and executor; timers | CLI-1, H-3; DESIGN §6.1, §13 | Done |
| M3-8 | Objects: control queue first, create in order, destroy in reverse and keep going on errors, roll back on failure; manifest with `proc` lines | SO-3, SO-3a, SO-4 to SO-4b; spec §5.3, §5.5 | Done |
| M3-9 | `os::spawn`: `std::process` with `pre_exec` (own process group, limits, nice), stdin pipe, environment and inheritance modes, the instance marker; word splitting without a shell | P-1, P-11, P-11a, P-12, P-13, P-14, P-15a; spec §7.2 | Done |
| M3-10 | `os::pidfd` and the exit watcher; signalling only through the pidfd | S-1, P-10a; NF-3 | Done |
| M3-11 | Start task: pre-check, launch, ready-check with per-attempt timeout or settle time, on-ready queue action, `required` | P-5, P-5a, P-6 to P-6c, P-7, P-7c, P-7d | Done |
| M3-12 | Stop task: step kinds, `wait`, default sequence, grace kill, survivor of SIGKILL | P-8 to P-8d, P-10, P-10b | Done |
| M3-13 | Logging: levels, console, rotating file, syslog, instance fields | O-1 to O-1c | Done, with a purpose-built logger |
| M3-14 | Child output: line assembly, long-line split, lossy UTF-8, bounded channel with drop counting | O-2, O-2b, O-2c | Done |
| M3-15 | Panic boundary, `catch_unwind` wrapper, emergency cleanup from the manifest; exit code 2 and 3 paths | NF-6, NF-6a, NF-7; spec §15.2 | Done; the emergency path is tested through a debug-only fault hook |
| M3-16 | SIGTERM and SIGINT → shutdown, or abort during startup (the escalation on a second signal is M4-6) | C-6, C-6c | Done |
| M3-17 | `pinout-testproc`: `--crash-after`, `--exit-code`, `--hang`, `--ignore-term`, `--ready-after`, `--flood-lines`; the integration `Run` helper | NF-8a; TESTING §8.1, §8.2 | Done |

**Order inside M3.** M3-1 first. Then the thin slice: minimal M3-2, M3-3,
M3-7, M3-8, M3-9, M3-10 and M3-16, enough to run one `sleep` and stop it
with Ctrl-C. Everything else widens that slice, and M3-6 runs alongside
from the moment M3-2 and M3-3 exist.

**Exit (spec §17):** integration scenarios for stages, restart and stop
pass. TESTING §15: core harness, lifecycle conformance (invariants,
replay, mutant parity), exhaustive exit decision table, IT-01 to IT-03,
IT-06 to IT-08, IT-10 to IT-16 and IT-34.

**State:** met on x86_64 and aarch64. IT-10 checks the bystander process only where
the kernel lets the test choose a pid.

---

## 7. M4 — Control and CLI: first usable version

**Goal:** every P1 requirement is met. An operator or a process can
control a running application, and a dead one can be cleaned up.

| # | Work | Refs | Status |
|---|---|---|---|
| M4-1 | `control::parse`: line grammar, envelope, percent-encoding, round-trip rendering; fuzz target `control_line` | C-1a; spec §8.2 | Done |
| M4-2 | `control::select`: group, pid, `#index`, `name=value` | C-1b; spec §8.4 | Done |
| M4-3 | `control::sched`: per-instance ordering, concurrency across instances, merging, shutdown precedence; scheduler properties | C-3 to C-3c; spec §8.6 | Done |
| M4-4 | Commands `shutdown`, `abort`, `stop`, `start <selector>`, `restart` (bypasses backoff, clears failed state); audit logging | C-2 to C-2c, C-2e, C-1c, S-4b | Done |
| M4-5 | Control reader: one blocking thread per control queue with timed waits of at most 250 ms; processes send through `${pinout.control_q}` | C-1, NF-3, NF-4 | Done |
| M4-6 | Signals in full: second signal escalates; SIGHUP logged and ignored in a P1 build | C-6a, C-6b | Done |
| M4-7 | Instance discovery from `/dev/shm`; `pinout list`; targets and `<app_id>:<pid>`; `ctl --no-wait`; exit codes 4 and 64 | CLI-1b, CLI-1c, CLI-1g, CLI-3 | Done |
| M4-8 | `pinout clean`: manifest, `proc` lines and `/proc` scan, refusal of a live instance, `--force`; fuzz target `manifest` | CLI-1d, NF-7a; spec §15.3 | Done |
| M4-9 | `/health` endpoint | O-4 | Done |
| M4-10 | Hooks at start and at exit, `required`, timeouts | H-4 to H-4b | Done |
| M4-11 | Scheduled jobs: fixed interval, overlap skipped, timeout, output handled like a process's | H-5 to H-5b | Done |
| M4-12 | `--daemon`: detach before the runtime starts | H-7, H-7a | Done |
| M4-13 | Performance tests: exit and command latency, idle CPU, 500 instances and 100 objects, with the start-time and memory budgets | NF-3, NF-4, NF-5, NF-5a | Done, as `#[ignore]`d measurements; the memory budget is asserted in release builds only |
| M4-14 | P1 audit: `cargo xtask trace --require P1` has no gaps; the build with `--no-default-features` passes the whole P1 suite; `--help` text for each subcommand | TESTING §3.2 | Done: `--help` texts; `trace --require P1` has no gaps (152 of 152); the gate builds the P1-only binary and runs its tests |

**Exit (spec §17):** all P1 requirements met. TESTING §15: scheduler
properties, control fuzz target, IT-04, IT-09, IT-17 to IT-20, IT-35,
performance tests for NF-3 to NF-5, trace matrix with no P1 gaps.
**Release 0.1.**

**State:** the functions and the scenarios are built and pass in CI on
x86_64 and aarch64. The trace check with `--require P1` has no gaps.
Released in 0.1.0.

---

## 8. M5 — P2 core

Three tracks. Each can be released on its own (0.2, 0.3, 0.4).

### 8.1 M5a — Control plane

| # | Work | Refs | Status |
|---|---|---|---|
| M5a-1 | Reply queues and `ctl` waiting for the outcome; exit code 5 | CLI-1h; spec §8.3 | Done |
| M5a-2 | `status` and `describe` documents built in the core, with versions; `pinout status`, `pinout describe`; `/status` and `/describe` on loopback; fuzz target `http_request` | O-5 to O-5b, C-2h, CLI-1e, I-1, I-2, O-4a, X-4 | Done |
| M5a-3 | `scale`, `start <group> <count> [name=value]` with overrides, `max_instances`; start/stop concurrency limit | S-9, S-9a, BB-6, C-2d, C-2f, P-16, P-16a, ST-4 | Done |
| M5a-4 | Rolling restart in batches, restart sequence, `min_ready` threshold and the batch cap | P-9, P-9a, P-9b, S-5a, C-7h; spec §7.7 | Done |
| M5a-5 | `reload::diff`: classify each group and object as new, removed, changed, scaled or untouched; reject changed object options | C-7, C-7a, C-7c, C-7d | Done |
| M5a-6 | `reload::machine`: apply group by group, `reload <group>`, new stages, one reload at a time with queued requests merged; SIGHUP → reload | C-2g, C-7b, C-7e, C-7g, C-6b | Done |
| M5a-7 | Reload conformance against `reload.qnt`: invariants, replay, mutants | TESTING §5.2 | Done: 11 invariants, 120 fixed traces plus 4 pinned, 8 mutant switches |

### 8.2 M5b — Maps and the blackboard

| # | Work | Refs | Status |
|---|---|---|---|
| M5b-1 | `shr::Map` (create, open, add, put, get, update and delete with tokens, count, destroy) and its `ObjectKind`; map options | SO-1, SO-6b | Done |
| M5b-2 | Map actions: on-ready put, on-stop actions including remove | P-7a, P-7b | Done |
| M5b-3 | Seeding from inline entries and from TOML or JSON files; fuzz target `seed_file` | BB-1; spec §11.1 | Done |
| M5b-4 | Snapshots at shutdown and on command, readable as seeds; fuzz target `snapshot` | BB-2; spec §11.2 | Done |
| M5b-5 | `pinout map` with the access guard | BB-3, BB-3a; spec §11.3 | Done |
| M5b-6 | `max_runtime` and the finish condition | BB-4, BB-5 | Done |
| M5b-7 | Fan-out: the forwarding loop that the tee (M6-7) reuses, supervised in a hidden group; lossy and `blocking` outputs | BB-7; spec §11.5 | Done. The fan-out is a `pinout tee` child that the runtime supervises itself, not a slot of a hidden group |
| M5b-8 | Eviction warning and `when_full = "fail"`; the isolation statement in the documentation | BB-8, BB-10 | Partly: warning and `when_full` done; the isolation statement is in ARCHITECTURE.md and the `pinout map` help, and there is no user guide yet to carry it |

M5b-4, the `dump` part of M5b-5, and M5b-8 wait on libshr (§11). The rest
doesn't.

### 8.3 M5c — Host and observability

| # | Work | Refs | Status |
|---|---|---|---|
| M5c-1 | Notification queue and event hooks | O-7 to O-7b; spec §12.7 | Done |
| M5c-2 | journald output, JSON lines, `loglevel` command, per-group output levels and routing | O-1d to O-1f, O-2a, O-3 | Done |
| M5c-3 | systemd: notify, status line, watchdog; pid file; hook at ready | H-8, H-7b, H-4 | Done; example units in `examples/systemd/` (H-8a) |
| M5c-4 | Watches with settle time | H-6, H-6a | Done |
| M5c-5 | `file` variables; `shell = true` groups; pre-check retries; death signal; `min`/`max` in expressions; `${name[i]}`; stage variables | P-11c, P-1a, P-5b, P-15, NS-2c, NS-4d, NS-1b | Done |
| M5c-6 | Queue settings after creation; `/dev/shm` write check and free-space warning; control queue depth | SO-6a, SO-7, SO-7a, SO-3b | Done |
| M5c-7 | `check --show` and `--preflight`; `run --clean-stale` and the stale-instance warning; `format` guard | CLI-2b, CLI-2c, NF-7b, X-3 | Done |
| M5c-8 | `pinout schema`; config reference generated from the same source (`xtask`); semantic validation reports every error | CFG-8, CLI-1f, CFG-2a, NF-9 | Done; the schema and the reference come from a static key table in `schema.rs` |

**Exit:** TESTING §15: reload conformance, reload and board properties,
the seed, snapshot and HTTP fuzz targets, IT-05, IT-21 to IT-23, IT-27 to
IT-33, and the quotes and board example applications end to end.

**State:** met on x86_64 and aarch64. The reload-diff and seed/snapshot checks are
unit tests and fuzz targets rather than properties (TESTING §6.1).

---

## 9. M6 — Managed processes and taps: 1.0

**Goal:** every P2 requirement is met, and the public interfaces of X-1
are ready to freeze.

| # | Work | Refs | Status |
|---|---|---|---|
| M6-1 | `managed::proto`: line grammar, `hello` and version negotiation; fuzz target `managed_line` | MP-1, MP-2; spec §10.2 | Done |
| M6-2 | Channel task: socket pair on fd 3, `PINOUT_FD`, end-of-file on pinout's death | MP-1; DESIGN §10.1 | Done (`crates/pinout/src/exec/managed.rs`); IT-24 |
| M6-3 | `managed::settings`: full set after `hello`, `set` with `ack`/`nack`, timeout and revert, persistence across restarts, hold | MP-3, MP-4; spec §10.3 | Done; IT-24 |
| M6-4 | Self-reported readiness, the `request` stop step, liveness ping | MP-5, MP-7, MP-8 | Done; IT-24 |
| M6-5 | `status` and `metric` messages with rate limits, shown in status and describe; object metrics sampling with history | MP-6, I-3 | Done; IT-24 for the managed `status` and `metric` messages |
| M6-6 | `managed::tap`: tap and untap machines, refusal rules, unordered mode; conformance against `tap.qnt` | MP-9, MP-9a, MP-9c, SO-5; spec §10.7 | Done: tap and untap machines, 8 invariants, 144 fixed traces, 3 mutant switches in the core; the runtime side in `crates/pinout/src/exec/tap.rs`. IT-25 taps and untaps under load, IT-26 does the unordered untap |
| M6-7 | `pinout tee`: single-threaded blocking mode with `drops` and `idle` lines; fuzz target `tee_items` | MP-9b; spec §10.8 | Done (`pinout tee`, with `--drain`) |
| M6-8 | Output taps | I-4; spec §12.6 | Done in the core and in `exec/tap.rs`, with an integration scenario in `tests/it/m6.rs`; the lines an output tap dropped are in the status document |
| M6-9 | Tool groups; per-group control queues with allow-lists | I-5, I-6 | Done, each with an integration scenario in `tests/it/m6.rs` |
| M6-10 | testproc `--managed` and `--send-command`; soak and chaos suites | TESTING §8.2, §10 | Done: `tests/it/soak.rs`, run with `cargo xtask soak [seconds]`; not part of the gate |
| M6-11 | 1.0 readiness: `xtask trace --require P2` has no gaps; compatibility corpus `tests/compat/1.0/`; guide, example systemd units, `--help` review | X-1, X-2, NF-9, H-8a; TESTING §14 | Partly: `trace --require P2` has no gaps and is in the gate; the compatibility corpus exists and is replayed by `crates/pinout-core/tests/compat.rs`; example systemd units done (`examples/systemd/`); the guide is `docs/GUIDE.md` |

**Exit (spec §17):** all P2 requirements met. TESTING §15: tap
conformance, managed fuzz target, IT-24 to IT-26, soak and chaos,
compatibility corpus started. **Release 1.0.**

**State:** met, in CI on x86_64 and aarch64 (§16.1 has what CI does not cover). The protocol, the settings exchange
and the tap machines are built in `pinout-core` and held to
`spec/tap.qnt`; the runtime's part (the channel on fd 3, the tap and
output-tap effects, the tee supervision) is built; IT-24 (thirteen
scenarios), IT-25 and IT-26 run it against the real binary, with
scenarios for output taps, tool groups and group control queues beside
them. The soak and chaos suites exist and have been run for 300 s each
(TESTING §10.2, §10.3). Released in 0.1.0.

---

## 10. M7 — P3, as needed

Not scheduled; the singleton lock (H-1, H-1a), calendar schedules
(H-5c), read-only maps (BB-11), held commands (I-7), the MCP tools
(BB-9, I-8), the built-in ready checks (P-6d) and reload overlays
(C-7f) are built. What the code already does about the others:
`kind = "skiplist"` is recognised and refused as not available. See
§16.4.

Each item is independent, and is taken up when someone
needs it: affinity and NUMA policy (P-12a), skiplists (SO-6c).

---

## 11. What pinout needs from libshr

Checked against libshr **0.21.6** (`libshr.rev`), which provides
everything pinout asked for. In 0.21.0 a process killed in the middle of
a queue call no longer leaves the queue inconsistent (found by the soak
runs of taps); its queues have a new memory layout. 0.21.1 fixes a map
that reported itself empty after such a kill, and objects that could be
opened half made; its layout is that of 0.21.0. 0.21.3 does its 16-byte
compare-and-swap without libatomic on aarch64 too, where some versions of
libatomic take a lock private to the process. 0.21.4 fixes two rare faults
after which adds to a queue or removes from it never return. In 0.21.5 and
0.21.6 a queue no longer reports itself empty while it holds an item, waits
work again after a `shr_q_prod`, and the idle time is right below a second.
0.20.1 had two
fixes over 0.20.0 that the musl build needed: libshr compiles against musl, whose `limits.h`
defines `PAGE_SIZE`, and the 16-byte compare-and-swap on x86_64 is
inlined, where it had been a call into libatomic, which on musl takes a
lock private to the process.

| Need | Status in libshr 0.21.6 | First needed by |
|---|---|---|
| Queue API, map API with tokens | present | M1, M5b-1 |
| A version to pin | `VERSION` file and the `v0.21.6` tag | M0-2 |
| Map key scan by prefix | present (`shr_map_scan`) | M5b-4, M5b-5 (`dump`) |
| Map fail-when-full mode | present | M5b-8 |
| Queue head item time (`shr_q_head`) | present | used: object metrics report the head item's age |
| Map change notification | present | not used by pinout itself; agents use it |
| Read-only map open | present | bound as `Map::open_read_only`; instances use it (BB-11) |
| Documented sharing of a handle between threads | present | M1-3 (decides `Sync`) |
| Skiplist | present (`shared_skiplist`) | M7 (SO-6c); not bound in `libshr-sys` or `shr` |

Nothing in libshr now holds up 1.0.

---

## 12. Tracks that run through every milestone

- **Traceability.** `cargo xtask ci` ends with `cargo xtask trace
  --require P2`: a P1 or P2 requirement without a tagged test fails the
  gate, and so does a `verifies:` tag that names no requirement.
- **Fuzzing.** Each parser gets its fuzz target in the package that
  introduces it. `core_events` is added in M3 and widened as the core
  grows. Eleven targets exist; `config_structured` does not (TESTING
  §7.1).
- **Model checking.** The three models are checked every night, every
  configuration with TLC (`cargo xtask models`). The gate does not run
  Quint.
- **Documentation.** Config reference text lives in the static key table
  of `crates/pinout-core/src/schema.rs`, which drives the JSON Schema and
  the reference (docs/CONFIG.md, written by `cargo xtask gen-reference`)
  and is checked against the validator by a test. A test fails when
  docs/CONFIG.md differs from what the table renders, and each table's
  example must validate. The README status line and roadmap are updated at each
  milestone exit.
- **Specification upkeep.** A point the specification leaves open or gets
  wrong is fixed there, in the pull request that finds it.

---

## 13. Risks, and what is done early because of them

| Risk | Early action |
|---|---|
| `sh_vec_s` layout or memory ordering on aarch64 | Native aarch64 CI is part of M0, not added later. Done: the gate passes on an aarch64 runner. Memory ordering is exercised only as far as the tests reach (TESTING §9.4) |
| The pure-core split costs more than it gives | M3-1 and the thin slice prove the event/effect shape on a real process before the core grows |
| Conformance mapping to the Quint models is hard to keep exact | M3-6 starts as soon as M3-2 and M3-3 exist, on the smallest model configuration, so the mapping shapes the core rather than being fitted afterwards |
| Spawn and exit races (pid reuse, relaunch before exit) | M3-10 is in the thin slice; IT-10 and IT-11 are written with it |
| Cleanup misses an exit path | M3-15 lands before the M3 runtime is widened; every integration test ends by asserting `/dev/shm` and `/proc` are clean |
| libshr additions arrive late or differ | §11; all use is behind `shr` and `cfg`s (DESIGN §18) |
| M5 sprawls | Three tracks with separate releases; none blocks the others |

---

## 14. Decisions taken at the start

These were open in Draft 1. The build proceeds on the recommended answers,
and each is cheap to change:

1. **CI:** GitHub Actions on `ubuntu-24.04` and `ubuntu-24.04-arm`
   (`.github/workflows/ci.yml`), plus an Alpine container for the musl
   build; `cargo xtask ci` is the same gate locally.
2. **libshr pin:** `libshr.rev` holds the tag and commit. `cargo xtask
   libshr` fetches and builds it. Local builds default to `../libshr`
   through `.cargo/config.toml`.
3. **Minimum Rust version:** 1.85.

---

## 15. First steps

These were the first steps as planned in Draft 1; all are done. In order, each one pull
request:

1. M0-1: workspace, lints, empty crates.
2. M0-2, M0-3: libshr pin and `cargo xtask ci`.
3. M1-1, M1-2: `libshr-sys` with layout tests.
4. M2-3: template parser, with its properties and fuzz target.
5. M2-4: expression parser and evaluator.
6. M1-3, M1-4: `shr::Queue`.
7. M2-1, M2-2: diagnostics and the raw config model.
8. M0-4: CI on both architectures, once decision 1 is made.

---

## 16. Known deviations and open items

What the build has not done, or does differently from what the documents
ask, as found in the code at this draft. Decisions that changed the
specification or the design are recorded in those documents, not here.

### 16.1 Platforms and CI

1. **CI covers few environments.** It runs on GitHub's hosted Ubuntu
   24.04 runners, x86_64 and aarch64, and in an Alpine container; the
   development machine is WSL2. There is no kernel or distribution
   matrix, and nothing runs on a schedule.
2. **aarch64 is tested by the gate only** (NF-1, NF-8c). The gate,
   integration tests and layout tests included, passes on a native
   aarch64 runner. The soak and chaos runs, and the repeated tap and
   fan-out runs of TESTING §9.4, have not been run there.
3. **The static musl binary is tested on x86_64 only** (NF-1a). CI
   makes the release archive on Alpine with `cargo xtask dist` (a static
   release binary, checked) and runs the whole test suite against musl (a
   debug build, as the gate does). The release workflow builds the
   aarch64 archive too, natively, but only on a tag or by hand, and runs
   no tests on aarch64 musl (docs/RELEASING.md).
4. **Rust 1.85 is tested** (NF-2): the gate passes with it in CI, on both
   architectures. Clippy on the newest stable can still flag new lints at
   any time and fail the gate.
5. **Some tags are thin.** The test tagged NF-1 asserts the platform it
   runs on, now x86_64 and aarch64. The test tagged NF-1a is still the
   compile check in the gate; the static binary itself is checked by the
   CI job, which no tag points to.

### 16.2 libshr bindings

6. **No `bindgen` feature** and no job that diffs the hand-written
   declarations against generated ones (DESIGN §3, TESTING §9.1).
7. **No pkg-config lookup and no version fallback.** The build script of
   `libshr-sys` finds libshr through `LIBSHR_DIR` or a fixed list of
   system directories; a library found without a `VERSION` file is
   reported as version `unknown`, and `pinout --version` then prints
   `libshr unknown`.
8. **The skiplist kind is not wired** (SO-1, SO-6c). libshr 0.20.0 has
   it; `libshr-sys` and `shr` do not bind it, and the validator refuses
   `kind = "skiplist"` as "not available in this version".
9. **A map's size is the extent of its shared memory, not the bytes in
   use** (I-3). libshr 0.20.0 has no call that reports a map's size, so
   `size_bytes` in the status document is the length of the map's file in
   `/dev/shm`, in whole pages.
10. **A libshr defect is worked around, not fixed upstream**: opening a
    name that exists but is not a libshr object can leak a file
    descriptor inside libshr, so `shr` checks the file first.
11. **No sanitizer, valgrind or Miri job** (TESTING §9.2).

### 16.3 Managed processes and taps (M6)

12. **A tee that is killed loses the item it holds** (MP-9, MP-9b). On
    SIGTERM a tee finishes the item in hand, so untap, shutdown and reload
    lose nothing; SIGKILL or a crash between taking an item off its input
    and adding it to its output loses that one item (SPECIFICATION §10.8,
    §18 item 10). The chaos run counts at most one missing item per tee
    it kills.
13. **The soak and chaos suites run for an hour each, nightly**
    (`cargo xtask soak 3600`), not the 24 hours planned before a release.
    The longest recorded runs are 300 s each (TESTING §10.2, §10.3).
14. **The compatibility corpus cannot be called the 1.0 corpus yet.**
    `tests/compat/1.0/` exists and is replayed by
    `crates/pinout-core/tests/compat.rs`, but the interfaces are not
    frozen. Until then the runs against the previous release (TESTING
    §14) are what guards them.

### 16.4 P3: not built

15. ~~**P3 keys accepted with no effect**~~: resolved; `[app.lock]`, a
    job's `schedule`, `read_only` and `control.approve` are built
    (SPECIFICATION §13.7, §13.3, §11.8, §8.8), and the warning
    `config::not_implemented` is gone with them.
16. ~~**`pinout mcp` serves the map tools only**~~: resolved; the
    application tools of I-8 (status, describe, object metrics, output
    tails and allow-listed control) are built (SPECIFICATION §11.7).
17. **Not started at all:** affinity and NUMA policy (P-12a). The
    built-in ready checks (P-6d) are built (SPECIFICATION §7.3), and so
    are reload overlays (C-7f): `reload overlay=<path>`, `reload
    no-overlay`, their queueing, the status field and `pinout check
    --overlay` (SPECIFICATION §9 step 6), checked against
    `spec/reload.qnt`'s `rl_overlay` by the trace replay.

### 16.5 Documentation and interfaces

18. ~~**The guide has no generated config reference**~~ (NF-9):
    resolved; docs/CONFIG.md is generated from the key table, with an
    example per table that is validated, and the guide links to it.
19. ~~**`last_exit` gives the signal as a number**~~: resolved; it gives
    the number and the name, `signal 11 (SIGSEGV, core dumped)`
    (SPECIFICATION §12.5).
20. ~~**No `--help` snapshots and no published schema for the status and
    describe documents**~~: resolved. Every `--help` text is snapshotted,
    and `pinout schema status|describe` print the documents' JSON
    Schemas, which every document the tests make is held to (TESTING
    §8.4, SPECIFICATION §12.5).

### 16.6 Test machinery

21. **IT-10 is half a test on most hosts.** Its bystander part needs the
    kernel to let the test choose a pid; elsewhere it is skipped, and
    only the slot's own behaviour is checked.
22. **The performance bounds (NF-3, NF-4, NF-5a) are asserted in release
    builds only**, which is how the gate runs them; a debug build prints
    the numbers and asserts nothing (it measures about 50 MB of RSS,
    against the budget of 50).
23. **Mutant parity, fresh-trace replay, fuzzing and model checking run
    nightly, not on pull requests** (`.github/workflows/nightly.yml`,
    TESTING §13.1). The gate replays the fixed traces only. A failing
    fresh trace or fuzz input is added to the fixed set by hand.
24. **Not built, from TESTING.md:** `xtask doc-examples`, `xtask
    unsafe-inventory`, the spec-table data files, the `config_structured`
    fuzz target, `criterion` benchmarks, coverage measurement,
    `cargo-mutants`, the spawn stress test, the kernel and distribution
    matrix, `inspect:` tags in `xtask trace`, and a pull-request
    template.

### 16.7 Behaviour that differs from a requirement

25. **A new object kind is not one implementation in one place**
    (SO-1b): besides `shr`'s `ObjectKind`, it needs a row in
    `pinout_core::objects::KINDS`, a reader in the validator, rows in the
    key table and a mapping in the binary (DESIGN §4.4).
26. ~~**A managed setting must be written as a string**~~: resolved; a
    number or boolean is taken as its text, so MP-3's `batch = 50` is
    accepted (SPECIFICATION §10.3).
