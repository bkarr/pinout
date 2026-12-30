# pinout — Specification

Status: Draft 3 · 2026-12-17 (brought into line with the implementation)
Implementation design: [DESIGN.md](DESIGN.md).
Requirements: [REQUIREMENTS.md](REQUIREMENTS.md). IDs such as `P-8` or
`MP-9` refer to it, and every section below names the requirements it
implements.

This document says *how* pinout meets its requirements: the configuration
layout, the variable model, the lifecycles of the application, its objects
and its process instances, the control and managed-process protocols, and
the Rust architecture. Where it fixes a detail the requirements leave open,
it says so; the choices still open are listed in §18.

Draft 3 describes pinout as built. Where implementing the earlier draft
turned up a correction, the text below has it, and DESIGN.md §17 lists the
changes in one place. What is specified here but not built yet is listed in
PLAN.md, "Known deviations and open items".

---

## 1. Architecture

### 1.1 Cargo workspace

```
pinout/
+-- Cargo.toml              workspace; rust-version 1.85 (NF-2); lints;
|                           license = "MIT OR Apache-2.0"
+-- libshr.rev              the libshr release and revision pinout is built against
+-- crates/
|   +-- libshr-sys/         raw FFI to libshr; build.rs links it statically (NF-2a)
|   +-- shr/                safe wrapper: Queue, Map, RecvBuf, ObjectKind, kind registry
|   +-- pinout-core/        pure core: no I/O, no clock, no tokio, no libshr
|   |   +-- src/
|   |       +-- raw.rs, validate/, model.rs, diag.rs,
|   |       |   schema.rs, units.rs               config (section 3)
|   |       +-- host.rs     the Host trait: the core's one door to the outside
|   |       +-- vars/       scopes, levels, templates, expressions, secrets (4)
|   |       +-- objects.rs  object kinds and naming (5)
|   |       +-- plan.rs     what to launch and run, rendered per slot (7)
|   |       +-- event.rs    events in, effects out: the runtime contract
|   |       +-- app.rs, slot/, critical.rs        lifecycles (6, 7)
|   |       +-- control/    command parsing, selectors, scheduler (8)
|   |       +-- reload/     diff, fingerprints, reload state machine (9)
|   |       +-- managed/    protocol, settings, tap state machine (10)
|   |       +-- board/      seed conversion, snapshot, access guard, finish (11)
|   |       +-- status.rs, notify.rs              documents, notifications (12)
|   |       +-- conform.rs, conform/              model invariants as checks (16)
|   |       +-- testing.rs  the core test harness (feature "testing")
|   +-- pinout/             the binary: runtime, OS calls, I/O, CLI
|       +-- src/
|           +-- main.rs, cli.rs                   CLI (clap) and dispatch (14)
|           +-- run.rs      `pinout run`: startup sequence, runtime, way out (6.2)
|           +-- exec/       supervisor loop; performs the core's effects (1.3)
|           +-- os/         spawn, pre_exec, pidfd, signals, limits (the unsafe OS calls)
|           +-- task/       start, stop, shell and action tasks (7)
|           +-- control/    control queue readers, reply writer (8)
|           +-- objects/    object creation and destruction, the manifest (5)
|           +-- board.rs, mapcli.rs               seeding, snapshots, `pinout map` (11)
|           +-- tee.rs      `pinout tee` (10.8)
|           +-- observe/    log, child output, metrics sampling, notifications (12)
|           +-- http.rs, httpreq.rs               the HTTP endpoint (12.4)
|           +-- host/       RealHost, limits, daemon, pid file, systemd (13)
|           +-- check.rs, ctl.rs, discover.rs     `check`, `ctl`, finding instances (14)
|           +-- clean.rs, emergency.rs            `clean`, emergency cleanup (15)
+-- xtask/                  CI gate, requirement trace, libshr build, Quint trace
|                           replay, mutants, schema and reference generation
+-- fuzz/                   cargo-fuzz targets (own workspace, nightly)
+-- examples/               example applications, run by the integration tests
+-- spec/                   Quint models
+-- tests/testproc/         `pinout-testproc`, the helper process of the tests (16)
```

The integration tests live with the binary, in `crates/pinout/tests/`.

`pinout-core` holds every decision pinout makes, as a synchronous state
machine: it takes an event and the current time, updates its state, and
returns a list of effects for the runtime to perform. It doesn't depend on
`tokio`, `libc`, `std::process` or `shr`, and doesn't read the clock, the
filesystem or the environment. What validation and evaluation must learn
from outside (files, environment variables, the host name, whether an
object exists, the output of a shell command) they ask of a **`Host`**
trait that the caller passes in: the binary passes the real one, the tests
an in-memory one. Keeping the core a separate crate is what lets the
compiler enforce all that, and it is what lets the Quint models' traces be
replayed against the code (§16). The details are in [DESIGN.md](DESIGN.md).

### 1.2 Main dependencies

| Need | Crate |
|---|---|
| CLI | `clap` (derive) |
| Config | `toml_edit` (parser only): the core builds its own tree, with a span on every node, from the parsed document (CFG-2 line and column); `serde_json` (JSON variable files, seed files, status, the JSON Schema, CFG-8) |
| Diagnostics | none: the core renders its own source-annotated messages |
| Kind options in `shr` | `serde`, `toml`, `schemars` (the options type of each object kind, §1.4) |
| Async runtime | `tokio` (rt-multi-thread, macros, signal, time, net, sync, io-util; not `process`, §1.3) |
| OS calls | `libc`, behind the wrappers of the binary's `os` module (pidfd, waitid, prlimit, setpriority, setpgid, prctl, socketpair, statvfs) |
| Hashing | none: group fingerprints use FNV-1a, 128 bits, written out in the core (§9) |
| Shell words | none: word splitting is part of the core's launch plan (P-1) |
| Logging | none: a purpose-built logger (§12.1); syslog and journald are written as datagrams to their sockets |
| systemd | none: the notify protocol is a datagram to `NOTIFY_SOCKET` (§13.6) |
| Errors | `thiserror` |
| Ordered maps | `indexmap` |
| Tests | `tempfile`, `proptest`, `insta`, `jsonschema`; fuzzing with `libfuzzer-sys` |

The list is short on purpose. Each need in the table that says "none" was
planned as a dependency and turned out to be a few hundred lines that
pinout wanted to control anyway.

### 1.3 Concurrency model

pinout is built around one **supervisor**: a tokio task that owns the core,
and with it all mutable state (application state, groups, instances,
variables, objects, pending commands). Everything else sends it events over
a bounded `mpsc` channel (4096 events) and never touches that state
directly.

```
 control queue(s) --> reader thread ---+
 signals (tokio) ----------------------+
 instance tasks (exit, ready, I/O) ----+           +---------------------------+
 timers -------------------------------+-- Event ->|        supervisor         |
 jobs / watches / hook results --------+           | core.handle(now, event)   |
 config loads, object work ------------+           |   -> effects -> executor  |
                                                   +-------------+-------------+
 HTTP (status, describe) ---- Query (own channel) ---------^     | spawns
                                                                 v
                                   tasks: launch, readiness, stop, hooks, jobs;
                                   each reports back with an Event
```

- **The supervisor never blocks.** Starting, stopping, checks, shell
  commands and object operations that may wait all run in spawned tasks
  (libshr calls on tokio's blocking pool) that report back. A 90-second
  stop of one group doesn't delay anything else (C-3).
- **libshr waits block a thread**, so each control queue has a dedicated OS
  thread that loops on a timed remove of at most 250 ms, checks a stop
  flag, and forwards items with `blocking_send` (NF-4). The reply writer,
  the notifier and the writer of child output to the log are threads of
  their own for the same reason.
- **Child exit** is detected with a pidfd registered in tokio's reactor:
  readable means exited (S-1, NF-3). The exit watcher then reaps the child
  with `waitid(P_PIDFD)`, exactly once, and sends exactly one `Exited`
  event for every process that was spawned.
- **Children are spawned with `std::process` and pidfds, never
  `tokio::process`.** tokio reaps its children itself from a SIGCHLD
  handler, so pinout couldn't guarantee that a process-group leader stays
  unreaped until its exit has been seen, and that guarantee is what keeps
  group signals safe from pgid reuse (§7.5, P-10a). `std::process::Child`
  doesn't reap on drop, so the exit watcher alone decides when to reap.
  Shell commands (checks, steps, hooks, jobs) are spawned the same way.
- **Children are spawned from the runtime's long-lived worker threads**,
  never from the blocking pool. `PR_SET_PDEATHSIG` (P-15) fires when the
  *thread* that spawned the child ends, and blocking-pool threads come and
  go.
- **Generations.** Each launch of an instance has a generation number. Any
  event that carries a stale generation is ignored, so late news from a
  previous process of the same instance cannot affect the current one.
  Timers carry an epoch in the same way.
- **Cancellation** of a launch or a readiness wait is by dropping its
  future; the instance process itself is not touched.
- **Signals** become events from `tokio::signal::unix` streams. Nothing
  else runs in signal context (C-6c).
- **HTTP** requests for a document go to the supervisor on a channel of
  their own; it answers them between events, from the core's state.

### 1.4 libshr bindings and the object-kind trait (G5, SO-1b)

`libshr-sys` declares the C API from `shared.h`, `shared_q.h` and
`shared_map.h` by hand (they are small and stable). `build.rs` locates
libshr through `LIBSHR_DIR` (the repository's cargo configuration points it
at `../libshr`; without it the usual system library directories are
searched), links `libshr.a` statically by default (`LIBSHR_DYNAMIC=1` links
the shared library instead), and links `rt` and `pthread`. A libshr that
leaves its 16-byte compare-and-swap to libatomic (before 0.21.2, on aarch64)
is refused. It reads the libshr version from the tree's `VERSION` file and
passes it on; `shr::LIBSHR_VERSION` holds it. pinout is built and tested
against libshr 0.21.6, the release named in `libshr.rev`.

`shr` wraps it safely. Every kind implements one trait, which is the whole
of what a new kind must provide (SO-1b):

```rust
pub trait ObjectKind: 'static {
    const KIND: &'static str;                     // "queue", "map"
    type Options: DeserializeOwned + JsonSchema + Clone + PartialEq + Debug + Send + Sync;  // SO-6

    fn validate(opts: &Self::Options) -> Vec<OptionError>;   // ranges (SO-6d)
    fn create(name: &str, opts: &Self::Options) -> Result<(), ShrError>;
    fn exists(name: &str) -> bool;                 // exists and is of this kind
    fn destroy(name: &str) -> Result<(), ShrError>;
    fn metrics(name: &str) -> Result<Metrics, ShrError>;     // I-3; cannot change the object
}
```

A trait with an associated const and type can't be used as `dyn`, but
pinout chooses a kind by name at run time. So `shr` also has an
object-safe twin, `DynKind`, implemented for every `ObjectKind` through
`Erased<K>`. It parses options from TOML into a type-erased
`Box<dyn AnyOptions>` (comparable with `dyn_eq`), validates them, and
provides each kind's options schema. The kinds are listed in one static
registry:

```rust
pub static KINDS: &[&dyn DynKind] = &[&Erased::<QueueKind>::NEW, &Erased::<MapKind>::NEW];
```

A new kind in `shr` is one `ObjectKind` impl and one line in `KINDS`. The
binary finds a kind with `shr::kind_by_name` when it creates, checks,
samples or destroys an object.

Because `pinout-core` does not depend on `shr` (§1.1), the core has a table
of its own: `pinout_core::objects::KINDS` lists each kind's name, whether
this version can create it, and its option keys, and the validator works
from it. The JSON Schema (CFG-8) and the generated config reference come
from the static key table of §3.1. Adding a kind to pinout is therefore one
entry in each of the two tables, plus the kind's options reader in the
validator. The skiplist kind is in the core's table, marked
not available: the validator recognises `kind = "skiplist"` and rejects it
with "not available in this version" (SO-1, P3).

The concrete types used by pinout's own features:

```rust
pub struct Queue { /* handle */ }             // Send + Sync
impl Queue {
    pub fn create(name: &str, max_depth: u32, mode: Mode) -> Result<Self, ShrError>;
    pub fn open(name: &str, mode: Mode) -> Result<Self, ShrError>;
    pub fn add(&self, data: &[u8]) -> Result<(), ShrError>;        // non-blocking
    pub fn add_timeout(&self, data: &[u8], t: Duration) -> Result<bool, ShrError>;
    pub fn addv(&self, fields: &[(Type, &[u8])], repr: Type) -> Result<(), ShrError>;
    pub fn addv_timeout(&self, fields: &[(Type, &[u8])], repr: Type, t: Duration)
        -> Result<bool, ShrError>;
    pub fn forward(&self, item: &ItemRef<'_>) -> Result<(), ShrError>;   // as it lies in the buffer
    pub fn forward_timeout(&self, item: &ItemRef<'_>, t: Duration) -> Result<bool, ShrError>;
    pub fn remove<'b>(&self, buf: &'b mut RecvBuf) -> Result<Option<ItemRef<'b>>, ShrError>;
    pub fn remove_timeout<'b>(&self, buf: &'b mut RecvBuf, t: Duration)
        -> Result<Option<ItemRef<'b>>, ShrError>;
    pub fn count(&self) -> i64;
    pub fn idle_time(&self) -> Option<Duration>;                   // whole seconds
    pub fn head_age(&self) -> Result<Option<Duration>, ShrError>;  // cfg(libshr_q_head)
    pub fn metrics(&self) -> Metrics;
    pub fn close(self) -> Result<(), ShrError>;
    pub fn destroy(self) -> Result<(), ShrError>;
    // SO-6a setters: set_discard, set_limit_lifo, set_target_delay, set_level, set_time_limit
}
pub struct Map { /* handle */ }               // Send + Sync
impl Map {
    pub fn create(name: &str, max_size: usize) -> Result<Self, ShrError>;
    pub fn create_with(name: &str, max_size: usize, when_full: WhenFull) -> Result<Self, ShrError>;
    pub fn open(name: &str) -> Result<Self, ShrError>;
    pub fn open_read_only(name: &str) -> Result<Self, ShrError>;   // cfg(libshr_ro_open)
    pub fn add(&self, key: &[u8], value: &[u8]) -> Result<Token, MapError>;
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<Token, MapError>;
    pub fn update(&self, key: &[u8], token: Token, value: &[u8]) -> Result<Token, MapError>;
    pub fn delete(&self, key: &[u8], token: Token) -> Result<(), MapError>;   // if the token matches
    pub fn remove(&self, key: &[u8]) -> Result<(), MapError>;                 // unconditionally
    pub fn get<'b>(&self, key: &[u8], buf: &'b mut RecvBuf) -> Result<Option<MapItem<'b>>, ShrError>;
    pub fn scan(&self, prefix: &[u8]) -> Scan<'_>;                  // cfg(libshr_key_scan)
    pub fn count(&self) -> i64;
    pub fn destroy(self) -> Result<(), ShrError>;
    // addv, putv, updatev: the same with a vector of typed fields
}
pub struct RecvBuf { /* malloc'd by libshr, grown with realloc, freed on drop */ }
pub struct ItemRef<'b> { pub ty: Type, pub fields: Fields<'b>, pub timestamp: Option<SystemTime> }
pub struct Item { pub ty: Type, pub fields: Vec<(Type, Vec<u8>)>, pub timestamp: Option<SystemTime> }
```

- **Buffers are separate from handles.** libshr's remove and map calls
  take a caller-owned buffer, which libshr allocates and grows with
  `malloc`/`realloc`. `RecvBuf` owns that buffer and frees it with
  `libc::free`. A removed item is an `ItemRef` that borrows the buffer, so
  the tee (§10.8) passes it straight to `forward` with no heap copy.
  `ItemRef::to_owned` gives an `Item` when one must be kept.
- **Handles may be shared between threads.** `Queue` and `Map` are `Send`
  and `Sync`: libshr 0.20.0 documents that one handle may be used by any
  number of threads at once, on three conditions, and the types enforce
  each of them statically. *Each thread has its own buffer*: the buffer is
  a separate `RecvBuf`, taken by `&mut`. *The handle is closed only after
  every other thread has finished with it*: closing happens on drop, which
  needs ownership. *Likewise for destroy*: `destroy` takes `self`. Sharing
  has one cost: while a thread is blocked in a timed call, the handle keeps
  the old mappings made as the object's memory grew, until it is next idle.
  A thread that blocks for long periods on a queue that grows a great deal
  can open a handle of its own, which is cheap. pinout's long-lived
  writers (the reply writer, the notifier, each tee) each hold their own.
- **Closing is not destroying.** Dropping a handle closes it. Destroying an
  object is always an explicit call, so cleanup never depends on `Drop`
  during unwinding (§15.2).
- **`sh_vec_s` differs by architecture**: on x86_64 it has a leading
  32-bit pad. The binding declares the pad under
  `cfg(target_arch = "x86_64")`, and a test checks the layout on each
  target (NF-8c).
- **Optional libshr features** are detected by `build.rs`, which looks for
  each feature's symbol in the library, and are exposed as `cfg`s:
  `libshr_q_head` (head peek and head-item age), `libshr_key_scan`,
  `libshr_notify` (map change notification), `libshr_when_full`,
  `libshr_ro_open`. libshr 0.20.0 provides all five. Built against a
  library without one, the calls that need it are absent, the head-age
  metric is reported as absent, and `when_full = "fail"` is refused when
  the map is created. These `cfg`s are the only switches: the `pinout`
  crate has one cargo feature, `p2` (§14.1), and none for journald
  output, the head-age metric or the skiplist kind.
- **Errors.** An empty timed remove maps to `Ok(None)`, and a timed add
  that ran out of time to `Ok(false)`. Every other non-OK status becomes a
  `ShrError { op, name, status }`, displayed with the text of
  `shr_explain`. libshr reuses status codes, so what an error *means* is
  worked out from the operation and the status together
  (`ShrError::kind()`): `SH_ERR_EXIST` is "already exists" from create and
  "not found" from open or destroy. Map calls return a `MapError` whose
  first cases are outcomes a caller handles, not faults: `NotFound`,
  `Exists { current }` (an `add` of a key that is there; libshr reports
  `SH_ERR_CONFLICT`), `TokenMismatch { current }`, `Full` (a write to a
  full map created with `when_full = "fail"`; libshr reports `SH_ERR_NOMEM`)
  and `ReadOnly`.
- **Values.** libshr rejects zero-length items, keys and fields, so `shr`
  does too, before the call. A plain `put`, `add` or `update` takes no
  type: libshr stores the value as `SH_OBJ_T`. To store one string *as a
  string*, pinout writes a vector of one `SH_UTF8_T` field (§11.1).
- pinout's own messages (on-ready, notifications, output taps) are written
  as vectors of `SH_UTF8_T` fields. The tee (§10.8) copies items with their
  original type and vector layout unchanged.
- **Opening a foreign file.** Before opening, `shr` checks with the kind's
  validity test that an existing name really is an object of that kind,
  and refuses it otherwise. libshr would refuse it too, but on some of its
  failure paths for a file that is no libshr object it does not release
  the file descriptor.

### 1.5 Existence checks across kinds

All kinds share one namespace: files in `/dev/shm`. So the check that a name
is free (SO-2b) is **kind-agnostic**: the file must not exist at all
(`shr::name_exists`). `ObjectKind::exists` is only used to confirm that an
imported object exists *and* is of the declared kind (SO-2).

---

## 2. Glossary of internal terms

These refine the terms of REQUIREMENTS §1.3 for this document.

| Term | Meaning |
|---|---|
| Slot | One process instance's identity within its group: index, pinned values, settings. It survives restarts. Each launch of a slot gets a new generation. |
| Generation | Counter incremented at each launch of a slot (§1.3). |
| Level | The evaluation level of a variable: `global`, `stage`, `group` or `instance` (NS-7b). |
| Pin table | Per-scope storage of values evaluated at that scope's level (§4.4). |
| Envelope | Optional `@key=value` prefix tokens on a control command (§8.2). |
| Manifest | A file listing everything an application instance created, used by `clean` (§5.5). |

---

## 3. Configuration format

### 3.1 Conventions

- TOML 1.0. The file is parsed into a tree in which every node keeps its
  span, so errors read
  `app.toml:42:7: process.writer.instances: expected integer` (CFG-2). The
  validator reads the keys it knows from that tree; a key nobody read is
  an error (`unknown key`), as is a wrong type or a missing required key.
  All of them are collected, not just the first (CFG-2a).
- **One key table.** Every table and key of the format is also listed in
  one static table in the core (`schema.rs`). `pinout schema` (or
  `pinout schema config`) prints the JSON Schema generated from it (CFG-8), and `cargo xtask gen-reference`
  prints the config reference, docs/CONFIG.md. A test holds the table against the
  validator in both directions, so they cannot drift apart.
- **Names.** Group, stage, job, watch and fan-out names match
  `[A-Za-z_][A-Za-z0-9_-]*`; a group cannot be called `no-overlay`, which
  `reload` gives another meaning (§8.5). Variable names and logical object names match
  `[A-Za-z_][A-Za-z0-9_]*`, since they are used in `${...}`.
- **Signal names** are written with or without `SIG`: `"SIGTERM"` or
  `"TERM"`.
- **Templates.** Every string is a template (§4.6).
- **Numbers** (`int*` below) accept an integer, or a string template that
  resolves to one (CFG-3a). **Durations** (`dur*`) accept integer seconds or
  a string with a unit: `ms`, `s`, `m`, `h` (CFG-3b). **Sizes** (`size*`)
  accept integer bytes or a string with a unit: `KiB`, `MiB`, `GiB`.
- **Order.** Stage order comes from the `[[stage]]` array, whose order the
  TOML spec guarantees (ST-1). Everything else is keyed by name, and its
  file order carries no meaning.
- Notation below: `key: type = default`; `!` marks required keys.

### 3.2 Top level

```toml
format = 1                 # X-3; optional, but recommended

[app]                      # identity and app-wide settings      (section 3.3)
[app.logging]              #                                     (section 12.1)
[app.health]               # HTTP endpoint                       (section 12.4)
[app.limits]               # pinout's own rlimits                (section 13.1)
[app.env]                  # env vars for pinout and children    (section 13.1)
[app.hooks]                # at_start / at_ready / at_exit       (section 13.2)
[app.supervise]            # defaults for every group            (section 3.7)
[app.control]              # control queue depth, parallelism    (section 8)
[app.lock]                 # singleton lock                      (section 13.7)
[[app.on_event]]           # event hooks                         (section 12.7)

[vars]                     # global variables                    (section 4)
[objects.<name>]           # shared objects                      (section 5)
[[stage]]                  # ordered stages                      (section 3.5)
[process.<name>]           # process groups                      (section 3.6)
[job.<name>]               # scheduled jobs                      (section 13.3)
[watch.<name>]             # change watches                      (section 13.4)
[fanout.<name>]            # queue fan-out                       (section 11.5)
```

### 3.3 `[app]`

| Key | Type | Notes |
|---|---|---|
| `id` | string! | `[a-z0-9_-]+` after substitution (CFG-4a). May use global variables, e.g. `"demo_${region}"`. |
| `title`, `description` | string | |
| `variable_files` | [string] = [] | Loaded in order (CFG-7). A path may use variables from the files before it and from the command line (§4.2). |
| `shell` | string = `"/bin/sh"` | Used for every shell command: shell variables, checks, steps, hooks, jobs. |
| `notify` | string | Logical name of the notification queue (O-7). |
| `pid_file` | string | Written after daemonizing, removed at exit (H-7b). |
| `shm_warn_free` | size* = `"256MiB"` | Warn at startup below this free space in `/dev/shm` (SO-7a). |
| `finish` | `{ groups = [string]!, when = "all-exited" }` | Shut down when these groups have finished (BB-5, §11.4). `when` has one value, which is its default. |

`[app.control]`:

| Key | Default | Notes |
|---|---|---|
| `depth` | 1024 | Control queue depth (SO-3b). |
| `parallel` | 64 | Instances started or stopped at once (ST-4). |
| `stage_stop_timeout` | `"10m"` | Ceiling for one stage's shutdown (§6.3). |
| `sample_interval` | `"10s"` | Object metric sampling (I-3). |

`depth` accepts 1 to 1048576, `parallel` 1 to 65535.

`[app.lock]` (§13.7): `dir` (string!, the directory of the lock file,
which must exist: `path::lock_dir`) and `name` (string, the lock file's
name without `.lock`; default: the application id).

### 3.4 `[objects.<name>]`

`<name>` is the logical name, which is also a global variable (NS-5).

| Key | Type | Default | Notes |
|---|---|---|---|
| `kind` | `queue \| map` | `queue` | `skiplist` is recognised and rejected as not available in this version (SO-1, P3). |
| `ownership` | `owned \| exported \| imported` | `owned` | SO-2 |
| `name` | string | owned: `"<name>_${pinout.pid}"`; exported: `"<name>"`; imported: required | Physical name template (SO-2a). |
| `persist` | bool | false | exported only (SO-2b) |
| `max_depth` | int* | 0 | queue; 0 = unlimited (SO-6) |
| `discard` | bool | false | queue (SO-6a): drop, instead of delivering, items that have exceeded `time_limit` or that the `target_delay` algorithm selects |
| `limit_lifo` | bool | false | queue (SO-6a): serve the newest items first while the depth is at or above `level` |
| `target_delay` | dur* | — | queue (SO-6a): CoDel-style delay target. libshr turns `discard` on when it is set. |
| `time_limit` | dur* | — | queue (SO-6a): item age at which a time-limit event fires |
| `level` | int* | — | queue (SO-6a): depth at which a level event fires; at least 1 |
| `max_size` | size* | 0 | map (SO-6b): 0 = unlimited, otherwise a multiple of 4096 bytes |
| `seed`, `seed_file` | table / string | — | map (BB-1, §11.1) |
| `snapshot` | string | — | map (BB-2, §11.2) |
| `when_full` | `evict \| fail` | `evict` | map (BB-8, §11.6) |

A key that doesn't apply to the object's kind is a validation error (SO-6d).

- **`discard` does not mean "drop when full".** It is libshr's setting of
  that name: with it, the queue drops items at the front that have expired
  (`time_limit`) or that the delay algorithm selects (`target_delay`),
  instead of handing them to a reader. What happens on an add to a queue at
  `max_depth` is not a queue option: the writer chooses, by calling the
  non-blocking add (which fails) or a waiting one. pinout's own lossy
  writes (copy queues of taps and fan-outs, output taps, notifications,
  replies) are lossy because pinout uses the non-blocking add and counts
  the failures.
- **`max_size`** must be 0 or a multiple of 4096 bytes: libshr sizes a
  map's memory in pages. Any other value is a validation error
  (`objects::option`, SO-6b, CLI-2), reported by `check` whether the
  value is written out or comes from a variable. The kind (`shr`, §1.4)
  makes the same check, and the range checks of the queue options, when
  the object is created.
- A rendered physical name is at most 255 bytes, one file-name component,
  and does not start with `pinout_` (§5.2).

### 3.5 `[[stage]]`

```toml
[[stage]]
name   = "sinks"                 # string!, unique (CFG-5)
groups = ["perf_log", "valve"]   # [string]!, each a [process.<name>]
vars   = { log_dir = "/var/log/demo/sinks" }   # P2, stage scope (NS-1b)
```

Every non-tool group must appear in exactly one stage's `groups`. A tool
group must appear in none (ST-1, I-5). A config needs at least one stage.

### 3.6 `[process.<name>]`

| Key | Type | Default | Req. |
|---|---|---|---|
| `instances` | int* | required; a tool group may omit it (0) | P-1, P-1b, I-5. 0 to 65535. |
| `working_dir` | string | required | P-1 (`~` expanded) |
| `exec` | string | required | P-1, P-2 |
| `args`, `prefix` | string | `""` | P-1 |
| `shell` | bool | false | P-1a |
| `env` | table of templates | {} | P-11 |
| `inherit_env` | `"all" \| "none" \| [string]` | `"all"` | P-11a |
| `allow_secret_args` | bool | false | P-11f |
| `nice` | int* | — | P-12 |
| `limits` | `{ stack, core, nofile }`, each size* or `"unlimited"` | — | P-12 |
| `stdin` | `"pipe" \| "null"` | `"pipe"` | P-13 |
| `signal_group` | bool | true | P-14 |
| `death_signal` | signal name | — | P-15 |
| `restart` | `"always" \| "on-failure" \| "never"` | `"always"`; for a tool group `"never"` | S-2, I-5 |
| `critical` | bool or `{ min_ready = int* }` | false | S-5, S-5a. A tool group cannot be critical. |
| `max_instances` | int* | — | S-9a, BB-6 |
| `max_runtime` | dur* | — | BB-4 (§11.4) |
| `read_only` | [object name] | [] | BB-11 (P3) |
| `stop` | [Step] | `[{action="terminate"},{action="kill",wait=10}]` | P-8, P-8b |
| `settle` | dur* | `"1s"` | P-6c |
| `stdout_level`, `stderr_level` | level | `info`, `error` | O-2, O-2a |
| `output` | `"log" \| "null" \| "inherit" \| <path template>` | `"log"` | O-3 |
| `reads`, `writes` | [object name] | [] | I-2 |
| `tool` | bool | false | I-5 |
| `control` | `{ allow = [cmd…], approve = bool, maps = { name = "r" \| "rw" } }` | — | I-6, I-7, BB-9 |
| `managed` | bool | false | MP-1 |
| `settings` | table of templates, numbers or booleans | {} | MP-3 |
| `vars` | table | {} | group scope (§4) |

Sub-tables:

```toml
[process.<name>.pre_check]        # P-5
command     = "..."                 # shell template, !
expect_exit = 0
retries     = 0                   # P2 (P-5b): extra attempts
interval    = "2s"
timeout     = "30s"

[process.<name>.ready]            # P-6, P-6d, MP-5
command     = "..."                 # shell ready-check; or one of:
# tcp       = "${port}"           #   a TCP port accepting, "port" or "host:port" (P-6d, P3)
# file      = "run/up"            #   a path existing, from working_dir (P-6d, P3)
# line      = 'listening on \d+'  #   an output line matching, a regex (P-6d, P3)
expect_exit = 0
retries     = 20
interval    = "5s"
timeout     = "30s"               # per attempt (P-6b)
notify      = false               # managed only: wait for `ready` message (MP-5)
notify_timeout = "60s"

[[process.<name>.on_ready]]       # P-7, P-7a, P-7d
queue    = "${token_q}"           # either queue + fields ...
fields   = ["${port}", "server${id}"]
required = false
# map = "${registry}", key = "server${id}", value = "${pinout.host}:${port}"   (P2)

[[process.<name>.on_stop]]        # P-7b (P2): same kinds, without `required`, plus
# map = "${registry}", remove = "server${id}"

[process.<name>.restart_seq]      # P-9 (P2)
steps = [ ... ]                     # Step list; default = stop
batch = "${limit}"                # int*, default = all instances (P-9a, P-9b)

[process.<name>.supervise]        # overrides [app.supervise] (section 3.7)

[process.<name>.liveness]         # MP-8 (P2), managed only
interval = "10s"
timeout  = "5s"
```

**`output`** is one of its three words or a path, and a path contains a
`/`. Any other text, as rendered, is an error (`group::option`): it is
more likely a misspelt word than a file name. A file in the directory
pinout was started in is `"./server.log"`.

**Step** (P-8, MP-7): `{ action, wait, command, queue, signal, timeout }`.

| `action` | Required keys | Effect |
|---|---|---|
| `shell` | `command` | Run a shell command (timeout default 60 s, P-8d). |
| `queue` | `queue`, `command` | Add `command` (a template) as one item to `queue`. |
| `terminate` | — | SIGTERM |
| `kill` | — | SIGKILL |
| `signal` | `signal` | The named signal, e.g. `"SIGUSR1"`. |
| `request` | — | Managed only: send `stop` on the channel (MP-7). |

`wait` (dur*) is the time to wait for exit *before* the step runs (P-8a).
Each action accepts only its own keys: `timeout` belongs to `shell`,
`signal` to `signal`, `queue` and `command` to `queue`.

**Tool groups** (`tool = true`, I-5) differ in their defaults: `instances`
may be omitted and is then 0, `restart` defaults to `"never"` (a tool is
started on request and not brought back), and `critical` is an error.

### 3.7 `[app.supervise]` and `[process.<name>.supervise]`

| Key | Default | Req. |
|---|---|---|
| `backoff_initial` | `"1s"` | S-4 |
| `backoff_max` | `"60s"` | S-4 |
| `backoff_reset` | `"5m"` | S-4 |
| `give_up_after` | 5 | S-4a; 0 = never; at most 1000000 |
| `give_up_window` | `"5m"` | S-4a |
| `grace_min` | `"5s"` | P-10 |

### 3.8 Example

```toml
format = 1

[app]
id             = "demo_${region}"
title          = "demo request service"
variable_files = ["/etc/demo/${region}.toml"]
notify         = "events_q"

[app.logging]
output = "syslog"

[app.health]
port = 4409

[vars]
base   = "/opt/demo/${region}"
nodes  = { shell = "numactl --hardware | awk '/available/ {print $2}'", type = "integer" }
limit  = { expr = "max(1, ${server_count} / 8)" }
min_servers = { expr = "${server_count} / 2" }

[objects]
query_q   = { max_depth = "${server_count}" }
output_q  = { max_depth = "${server_count}" }
token_q   = { max_depth = "${server_count}" }
events_q  = { max_depth = 4096 }
token_map = { kind = "map", max_size = "64MiB" }

[[stage]]
name   = "sinks"
groups = ["perf_log"]

[[stage]]
name   = "workers"
groups = ["server", "handler"]

[[stage]]
name   = "sources"
groups = ["reader", "token_monitor"]

[process.perf_log]
instances   = 2
working_dir = "${base}/perf_log"
exec        = "./perf_log"
args        = "${region} ${output_q}"
reads       = ["output_q"]

[process.server]
instances   = "${server_count}"
critical    = { min_ready = "${min_servers}" }
prefix      = "numactl --preferred=${node} --cpunodebind=${node}"
working_dir = "${base}/server"
exec        = "./server"
args        = "--id server${id} --port ${port}"
stop = [
  { action = "shell", command = "echo quit. | nc -w 60 127.0.0.1 ${port}" },
  { action = "terminate", wait = 60 },
  { action = "kill", wait = 90 },
]

[process.server.vars]
port = { counter = { start = "${port_base}" } }
id   = { counter = { start = 1 } }
node = { expr = "${id} % ${nodes}" }

[process.server.pre_check]
command     = "ss -ltn | grep -q ':${port} '"
expect_exit = 1
retries     = 5
interval    = "2s"

[process.server.ready]
command  = "echo ping. | nc -w 2 localhost ${port}"
retries  = 20
interval = "5s"

[[process.server.on_ready]]
queue  = "${token_q}"
fields = ["${port}", "server${id}"]

[process.server.restart_seq]
batch = "${limit}"
steps = [
  { action = "shell", command = "echo quit. | nc -w 120 127.0.0.1 ${port}" },
  { action = "terminate", wait = 60 },
]

[process.handler]
instances   = "${server_count}"
managed     = true
working_dir = "${base}/handler"
exec        = "./handler"
settings    = { input = "${query_q}", output = "${output_q}", tokens = "${token_q}" }
reads       = ["query_q", "token_q"]
writes      = ["output_q"]

[process.reader]
instances   = "${reader_count}"
working_dir = "${base}/reader"
exec        = "./reader"
args        = "${hub} ${query_q}"
writes      = ["query_q"]
vars        = { hub = { cycle = "${hubs}" } }
env         = { MQ_PASSWORD = "${pinout.env.DEMO_MQ_PW}" }
inherit_env = "none"

[process.token_monitor]
instances   = 1
critical    = true
working_dir = "${base}/token_monitor"
exec        = "./token_monitor"
args        = "300 ${token_q} ${pinout.control_q}"

[process.agent]
tool        = true
instances   = 0
working_dir = "/opt/agent"
exec        = "./analyze"
args        = "--app ${pinout.app_id}"
control     = { allow = ["status", "describe", "tap", "untap", "tap-output"] }

[job.metrics]
interval    = "60s"
working_dir = "/opt/demo/bin"
command     = "./push_metrics.sh ${pinout.app_id} ${output_q}"
timeout     = "30s"
```

With `server_count`, `reader_count`, `port_base` and `hubs` supplied by
`/etc/demo/<region>.toml` or on the command line, e.g.
`pinout run demo.toml region=eu1 server_count=32`.

---

## 4. Variables

### 4.1 Scopes (NS-1)

```
instance scope   overrides from `start ... k=v` (P-16), built-ins pinout.instance, pinout.instance_pid
  +- group scope    [process.X.vars], built-in pinout.group
       +- stage scope   [[stage]].vars, built-in pinout.stage         (tool groups: no stage scope)
            +- global scope  merged [vars] + variable files + command line (4.2),
                             object names (NS-5), pinout.app_id, pinout.pid, pinout.host,
                             pinout.control_q, pinout.env.*
```

A lookup goes from the innermost scope outward. The first scope that
*defines* the name wins (shadowing). *Where a name is defined* and *at which
level it's evaluated* are separate questions (§4.3).

### 4.2 Building the global scope (CFG-6, CFG-7, CFG-7b, NS-1a, NS-7a)

1. Parse the command-line `vars`, in order. An argument containing `=`
   whose part before the first `=` is a valid name is a pair. Otherwise it
   must be an existing file (`.toml`, or `.json`, CFG-7a). Anything else is
   an error (CFG-7c).
2. Parse `[vars]` as **definitions** (layer 0).
3. Load `[app].variable_files` in order (layer 1). A path template may refer
   to command-line values and to earlier variable files; it may not refer to
   `[vars]` (to avoid circular loading).
4. Apply command-line files and pairs in order (layer 2). Later wins.
5. Merge: for each name, the highest layer wins, and later entries win
   within a layer. A winning value from layers 1 and 2 is a **literal**; it
   replaces the definition entirely, whatever its kind (NS-7a). Dependents
   then see the literal.
6. A name that clashes with an object's logical name, or with `pinout`, is an
   error, whichever layer it comes from (CFG-5a, NS-6).

Values from variable files keep their TOML or JSON types. Command-line
pairs are strings, which are converted where a number is required (CFG-3a).
A value from a variable file or the command line is always a literal: a
table there that looks like a kind (`{ shell = "..." }`) is a table, not a
definition.

Relative paths (the config, variable files, seed files, a log file, a pid
file) are resolved against the directory pinout was started in, also after
`--daemon` has changed the working directory.

### 4.3 Kinds, levels and the dependency graph

| Kind | Form | Stateful | Default level |
|---|---|---|---|
| literal | any TOML value; strings are templates | no | from deps |
| shell | `{ shell = "…", type = "string" \| "integer" \| "lines", timeout = "30s" }` | no | from deps |
| counter | `{ counter = { start = int* = 0, step = int* = 1 } }`; `step` is not 0 | yes | `instance` |
| cycle | `{ cycle = [ … ] \| "${list}" }` | yes | `instance` |
| map | `{ map = "${key}", pairs = { … } \| "${table}", default = … }` | no | from deps |
| expr | `{ expr = "…" }` | no | from deps |
| file (P2) | `{ file = "path template" }` | no | from deps |

Any entry may add `per = "instance" | "group" | "stage" | "global"`
(NS-7c) and `secret = true` (P-11d). A table with exactly one of the kind
keys (`shell`, `counter`, `cycle`, `map`, `expr`, `file`, `literal`) is a
definition of that kind; a table with none of them is a table literal. A
table literal that has the name of a kind among its keys must be written
`{ literal = { … } }`, which is also how a literal is given `per` or
`secret`. A shell variable's `timeout` is a literal duration, not a
template.

**Level computation** (at load time, per variable *v*, NS-7b):

```
deps(v)    = variables and built-ins referenced by v's templates/expression
             (+ the counter's start/step, the cycle's list, the map's key and pairs)
level(v)   = max( kind_default(v), max over d in deps(v) of level(d), per(v) )
             with global < stage < group < instance
built-in levels: pinout.stage = stage, pinout.group = group,
                 pinout.instance = instance, pinout.instance_pid = instance+spawn
```

- `per(v)` lower than `max(kind_default, deps)` is a validation error (NS-7c).
- `per` lower than `instance` on a counter or cycle is allowed (NS-3a).
- A cycle in the graph is a validation error naming the variables in it (NS-7).
- A variable whose level is *more specific* than the scope where it's
  defined is evaluated **once per scope of its level, below its
  definition**. For example, a `port` counter defined globally with level
  `instance` is drawn once in each instance.
- `instance+spawn` marks values that exist only after the process has been
  launched (NS-6a). A template that uses one is legal only in ready-checks,
  on-ready and on-stop actions, steps and liveness. Anywhere else it is a
  validation error.

### 4.4 Evaluation and pinning (NS-3, NS-3b, NS-7d, P-9c)

Each scope has a **pin table**: values evaluated at that scope's level.

```
resolve(name, S):                      # S = the scope asking (often an instance)
    D <- innermost scope from S outward that defines `name`
    L <- level(name as defined in D)
    T <- the scope at level L on the path from S to D   (T = D if L is D's own level)
    if T.pins has (D, name): return it
    v <- evaluate(definition, in context T)   # refs resolved via resolve(., T)
    T.pins[(D, name)] <- v
    return v
```

- **Counters** keep their `next` in the *defining* scope D, so every draw for
  a counter defined in a group comes from that group's sequence, and draws
  never repeat while the application instance lives (NS-3b). A draw happens
  only in `evaluate`, so a value is drawn once per scope of its level and
  then pinned.
- **Cycles** keep their index in D in the same way.
- Because an expression's references are resolved through the same pin
  tables, `${id}` and `${id} % ${nodes}` within one instance always use the
  same draw of `id` (NS-2d).
- A slot's instance scope (pins and overrides) lives as long as the slot, so
  a restart keeps every pinned value (P-9c). Lowering the instance count
  (S-9) deletes the slots removed; their values are never handed out again.
- **Shell variables** run in `evaluate`, once per scope of their level,
  after their references are resolved (NS-7d). They run through
  `[app].shell -c` with a timeout. Failure, timeout or unparseable output is
  an error (NS-2a). At startup that's a validation error. When a new
  instance is created at run time, it's a failed start for that instance
  (S-4c).
- **Evaluation time.** Global, stage and group values are evaluated during
  startup, before any object is created. So a bad shell variable or an
  undefined name stops startup before anything has been created (CFG-10).
  Instance values are evaluated when the slot is created, off the
  supervisor, since they may run shell variables.
- **Shell variables run once.** `pinout run` validates the config without
  running shell variables (values that depend on one are treated as
  unknown, as in `check` without `--run-shell`), then pins the global,
  stage and group values, running each shell variable exactly once. An
  error found only then is reported like a validation error, with exit 1.
  Pinning happens after `--daemon` has detached, so `${pinout.pid}` is the
  pid of the process that runs the application.

### 4.5 Values

```rust
enum Value { Str(String), Int(i64), Float(f64), Bool(bool), List(Vec<Value>), Table(IndexMap<String, Value>) }
struct Tagged { value: Value, secret: bool }       // P-11d taint
```

### 4.6 Templates (CFG-3, NS-4)

Grammar:

```
template   := ( literal | "$$" | "$" not-followed-by-"{"-or-"$" | ref )*
ref        := "${" path [ "|" default ] "}"
path       := ident ( "." ident | "[" digits "]" )*
ident      := [A-Za-z_][A-Za-z0-9_]*
default    := any text without "}"             (only valid for pinout.env.*, P-11b)
```

- `$$` → `$`. A lone `$` passes through, so `$HOME` reaches the shell (CFG-3).
- `.length` as the **last** segment gives the length of a list, or the key
  count of a table (NS-4). A table key literally named `length` can't be
  reached with dot syntax. This is documented, and accepted.
- `.key` indexes a table (NS-4b). `[i]` indexes a list (NS-4d, P2). A missing
  key or out-of-range index is an error.
- Rendering: `Str` as is; `Int`, `Float`, `Bool` via `Display`; `List`
  joined by single spaces (NS-4a); `Table` is an error (NS-4c).
- Templates are parsed once at load into segments. **Every** template in the
  config is rendered at validation against a *dry-run* scope chain (CFG-10).
  A dry run clones counter and cycle state, so it consumes no draws, and it
  marks shell-dependent values as unknown unless `--run-shell` is given
  (CLI-2a).
- The rendered result is secret if any referenced value is secret (P-11d).

### 4.7 Expressions (NS-2b, NS-2c)

```
expr     := sum
sum      := product ( ("+" | "-") product )*
product  := unary ( ("*" | "/" | "%") unary )*
unary    := "-" unary | atom
atom     := integer | "${" path "}" | "(" expr ")" | func "(" expr "," expr ")"
func     := "min" | "max"                                   (P2)
```

`i64` arithmetic, checked: overflow, division or remainder by zero, and a
referenced value that isn't an integer (or a string that parses as one) are
errors. `/` and `%` truncate toward zero (Rust semantics). Expressions are
parsed at load, so syntax errors are reported with the config span.

### 4.8 Built-ins (NS-6)

| Name | Level | Value |
|---|---|---|
| `pinout.app_id` | global | rendered `[app].id` |
| `pinout.pid` | global | pinout's pid |
| `pinout.host` | global | hostname up to the first `.` |
| `pinout.control_q` | global, or group for groups with their own control queue (I-6) | physical name |
| `pinout.env.NAME` | global, secret (P-11d) | pinout's environment; `${pinout.env.NAME\|default}` |
| `pinout.stage` | stage | stage name |
| `pinout.group` | group | group name |
| `pinout.instance` | instance | slot index, 0-based, never reused within the group |
| `pinout.instance_pid` | instance+spawn | OS pid of the current generation |

### 4.9 Secrets (P-11d to P-11f)

- Taint propagates through every evaluation: a rendered string, expression
  result or `map` result is secret if any input was.
- **Redaction** happens at two layers: structured fields marked secret are
  rendered as `***` by every output path (logs, status, describe, `check`);
  as a second line of defence, the log layer also replaces any substring
  equal to a known secret value (of at least 4 bytes) with `***`.
- Secret values in `args` or `prefix` produce a validation warning unless
  `allow_secret_args = true` (P-11f). Secrets in `env`, `settings` and files
  are not warned about.

---

## 5. Shared objects

### 5.1 Physical names (SO-2, SO-2a, SO-3a)

| Object | Physical name |
|---|---|
| control queue | `pinout_ctl_<app_id>_<pid>` |
| group control queue (I-6) | `pinout_gctl_<app_id>_<pid>_<group>` |
| owned | `name` template, default `<logical>_<pid>` |
| exported | `name` template, default `<logical>` |
| imported | `name` template (required) |
| run-time (SO-5) | `pinout_rt_<app_id>_<pid>_<seq>` |
| CLI reply queue (§8.3) | `pinout_reply_<app_id>_<cli pid>_<seq>` |

The fixed `pinout_ctl_` prefix is how `list` finds application instances.
Nothing else may start with it. An application id may contain `_`, so tools
split the name by matching `_<pid>` at the end.

### 5.2 Validation (part of §6.2 step 2)

- Every rendered physical name must be a valid libshr name (one file-name
  component of at most 255 bytes) and must not start with the reserved
  prefix `pinout_`.
- owned and exported: the file must not exist (SO-2b), except for a
  `persist` export, which must, if it exists, be of the declared kind.
- imported: must exist and be of the declared kind (SO-2).
- Options must match the kind (SO-6d), and must resolve to values in range.
- When the host cannot tell what a name is (it exists, but cannot be
  examined), validation gives it the benefit of the doubt where a kind is
  expected; creation then decides.

### 5.3 Creation and destruction (SO-3, SO-4)

```
create order:   control queue -> group control queues -> objects in config order
                (owned and exported; imported only checked)
destroy order:  exact reverse; control queue last
```

- If creating any object fails, everything already created is destroyed,
  and pinout exits with code 3 if the name existed, or 2 otherwise (SO-4a).
  A name that validation already finds taken is a validation error; if
  such errors are the only ones, the exit code is 3 as well, otherwise 1
  (§15.1).
- A queue's settings (SO-6a) are applied by the kind right after creation.
  If one of them fails, the queue is destroyed again.
- Each destroy is attempted independently, and failures are logged
  (SO-4b).
- A `persist` export is never destroyed. Imported objects are never
  destroyed.
- Before creating anything: a test create and unlink of a scratch file
  gives a clear error if `/dev/shm` isn't writable (SO-7), and `statvfs`
  gives the free space. Free space below `[app].shm_warn_free` (default
  `"256MiB"`) gives a warning (SO-7a).
- An imported object, and a `persist` export that already exists, is
  checked again at this point: it must still exist and be of the declared
  kind.

### 5.4 Run-time objects (SO-5)

Created only by pinout's own features (taps, output taps, §10.7 and
§12.6). Each has an owner, the tap that created it, and is destroyed when
that tap ends or at shutdown, whichever comes first. Each is added to the
manifest (§5.5) before it is created, and removed from it after it is
destroyed.

### 5.5 Manifest (supports CLI-1d, NF-7a)

pinout keeps a text file `/dev/shm/pinout_ctl_<app_id>_<pid>.manifest`:

```
pinout demo_eu1 4242 1797069600            header: app id, pinout's pid, its start time
start 51342                                 its start in clock ticks since boot
queue pinout_ctl_demo_eu1_4242 control control
queue work_q_4242 owned work_q              <kind> <physical name> <role> <logical name>
map registry exported registry
access workers registry rw                  access <group> <map> r|w|rw
allow agent status,restart approve          allow <group> <commands> [approve]
proc server 3 48211                         proc <group> <index> <pid>
```

- The **header** is the word `pinout`, the application id, pinout's pid,
  and the start time of the pinout *process* in seconds since the epoch
  (from `/proc/<pid>/stat` and the boot time). The start time tells a live
  owner from an unrelated process that was later given the same pid.
- The **`start`** line gives the same start in clock ticks since boot
  (field 22 of `/proc/<pid>/stat`). The header's start time is computed
  from the boot time, which moves whenever the wall clock is stepped (a
  virtual machine's clock is stepped every few seconds); the ticks never
  move. A reader that finds the line compares the ticks and ignores the
  header's start time. Manifests of 0.2.0 and earlier have no such line.
- One line per **object**. The role is `owned`, `exported`, `persist` (an
  exported object marked `persist`), `imported`, `runtime` (SO-5, §5.4) or
  `control` (a control queue). Cleanup destroys objects whose role is
  `owned`, `exported`, `runtime` or `control`, the control queues last.
- One **`access`** line per group and map the group may access (§11.3):
  `r` (get, dump), `w` or `rw`. A group with a map in its `writes` but not
  its `reads` gets `w`.
- One **`allow`** line per group with a `control.allow` (§8.1): its
  commands, comma-separated, and `approve` if it has `control.approve`
  (§8.8). `pinout mcp` offers a group the tools these admit (§11.7).
- One **`proc`** line per live process instance. The tee children of
  fan-outs and taps (§10.8, §11.5) have `proc` lines too, under the group
  `pinout.tee`.
- A line of a type this version does not know is skipped, so an older
  `pinout clean` can read a newer manifest.

The manifest is written **before** the first object is created, already
listing every object the startup will create, so a crash half-way through
creation can still be cleaned up. It is written atomically (write to a
temporary file, then rename) whenever the set of objects changes, and when
an instance is spawned or reaped. Process changes are coalesced, so the
manifest is rewritten for them at most once per 100 ms.

`pinout map` uses it to find a map's physical name and the caller's access
(§11.3). `clean` uses it to know exactly what to destroy, including objects
with custom names, which a pid-suffix scan would miss. Its `proc` lines
tell `clean` which process groups to stop (§15.3), and they let pinout's
emergency cleanup (§15.2) stop every instance without the supervisor. If the
manifest is missing, `clean` falls back to the control queue plus every
`/dev/shm` name ending in `_<pid>`, and says so. Names that start with
`.shr_new_`, objects that libshr is still creating, are left alone.

---

## 6. Application lifecycle

### 6.1 State machine

```
Init -> Validating -> Creating -> Starting(stage i) -> Running <-> Degraded
 |          |            |              |                 |            |
 v          v            v              v                 v            v
exit 64   exit 1     exit 2/3       Aborting --------> Stopping(stage i, reverse) -> Destroying -> exit
                                (signal, failure)
```

`Degraded` is `Running` with at least one failed instance in a non-critical
group (S-5b). It returns to `Running` when no instance is failed any more.

In the code the states are `Init`, `StartHooks`, `Creating`, `Starting`,
`Running` (with a `degraded` flag), `Stopping`, `ExitHooks`, `Destroying`
and `Exited`. Validation happens before the core exists, and `Aborting` is
`Stopping` entered from `Starting`. Outside pinout the state is shown as
`starting`, `running`, `degraded`, `stopping` or `exited`.

### 6.2 Startup sequence

1. **Init.** Parse the CLI. Panics are permitted from here to step 5
   (NF-6a).
2. **Validate.** Load the config and build the global scope (§4.2). Run
   every validation of §14.3, including the check that owned objects do
   not exist yet, which `check` skips. Collect all errors (CFG-2a), print
   them, exit 1 (or 3, if the only errors are names already taken, §15.1).
   Shell variables are not run in this step (§4.4). Validation runs
   **single-threaded, before the async runtime exists**. Then look for
   dead instances of the same application: warn about each, or clean up
   after it with `--clean-stale` (§15.3).
3. **Daemonize**, if `--daemon` (H-7a): double fork, `setsid`, `chdir /`,
   stdio to `/dev/null`. This happens before the runtime starts because
   forking a multi-threaded process is unsafe: only the forking thread
   survives in the child.
4. **Pin and set up the host.** Build the core: pin the global, stage and
   group values, running shell variables with blocking waits, which is
   safe because nothing else is running yet (§4.4). An error exits 1.
   Write the pid file if configured (H-7b). Apply `[app.limits]` and
   `[app.env]` to pinout itself (H-3), still single-threaded, since
   changing the environment is unsound once other threads may read it
   (`std::env::set_var` is `unsafe` in edition 2024). Set up logging
   (§12.1). Only then build the tokio runtime (two worker threads), and
   start the threads and tasks around the supervisor: signal streams, the
   HTTP endpoint (which reports `starting`), the metric sampler, timers,
   the manifest writer. A failure in this step exits 2. The singleton
   lock (§13.7), if configured, is taken first in this step, before the
   pid file: a lock held by another pinout exits 3.
5. **at_start hooks** (H-4). A required hook that fails gives exit 2.
6. **Create objects** (§5.3): the manifest first, then the objects. From
   this point, panics are forbidden, and every error leads to an orderly
   abort (NF-6, NF-6a). Seed maps (§11.1), then start fan-outs (§11.5).
7. **Start control readers**, as the last part of creating the objects.
   `shutdown`, `abort`, `status`, `describe` and `loglevel` are accepted
   in every state. Every other command is rejected while starting, with
   the reply "the application is still starting".
8. **Stages, in order** (ST-2): for stage *i*, create the slots of every
   group (`instances` of them), and start them all concurrently, within the
   parallelism limit (`[app.control].parallel`, default 64, ST-4). A slot
   beyond the limit waits its turn. The stage is started when every slot
   is *ready*. Any failed start → **Aborting**
   (S-6). A stage whose groups all have 0 instances is started at once.
9. **Running.** Send systemd `READY=1` (H-8), run the at_ready hooks, start
   jobs (first run one interval later, H-5) and watches, and set the HTTP
   endpoint to report healthy.

### 6.3 Shutdown and abort

**Orderly shutdown** (`shutdown`, `abort`, first SIGTERM or SIGINT, a
critical failure, or a fatal internal error):

1. Enter `Stopping`. Notify systemd `STOPPING=1`. Drop pending commands
   (C-3c). Abandon a reload in progress (§9). Stop jobs and watches. End
   every queue tap and output tap; pinout waits for each tap's tee to be
   gone and its queues destroyed before it destroys the objects (§10.7).
2. Stop **tool** groups first (I-5), then stages in reverse order. All
   instances of a stage stop concurrently, each with its stop sequence (§7.5).
   The next stage up starts stopping only when every instance of this stage
   has exited (ST-3).
   **Nothing is launched once shutdown has begun.** Backoff timers stop
   firing, a slot in backoff becomes `stopped` when its stage is reached, and
   an instance of a lower stage that exits while upper stages are stopping
   becomes `stopped`, whatever its restart policy (checked by
   `spec/lifecycle.qnt`).
3. Stop fan-outs, letting each forward what's left (§11.5).
4. Run the at_exit hooks, while the objects still exist (H-4).
5. Write map snapshots (§11.2), as the first part of the destroy step.
6. Destroy the objects (§5.3). Remove the manifest and the pid file.
7. Exit 0 for `shutdown`, a signal while running, and a finish condition
   met without failures; 2 for `abort`, a signal during startup, a failed
   start during startup, a critical failure, a finish condition with
   failures, a failed snapshot, or an internal error (CLI-3). When several
   causes meet, the highest code wins.

**Abort during startup** (S-6, C-6): the same as above, but step 2 covers
only the stages started so far, including the one in progress. A `shutdown`
*command* during startup stops what has started and exits 0: the operator
asked for it. A *signal* during startup is an abort and exits 2. Before the
first stage (hooks, object creation), either one lets the step in progress
finish and then takes the same way out.

**Escalation** (C-6a): a second SIGTERM or SIGINT while `Stopping` sends
SIGKILL to the process group of every remaining instance, waits up to 5 s
for them to be reaped (a survivor is reported as unkillable and left
behind, P-10b), skips at_exit, destroys the objects, and exits 2. If the
at_exit hooks are already running, pinout goes straight to destroying the
objects.

**Ceiling.** If one stage takes longer than `[app.control].stage_stop_timeout`
(default `"10m"`) to stop, pinout sends SIGKILL to the rest of that stage,
gives them 5 s, and carries on.

---

## 7. Process instances

### 7.1 Instance state machine

```
          +--------------- start / restart (command or policy) ----------------+
          v                                                                    |
 Idle -> Queued -> Evaluating -> Launching -> Starting -> OnReady -> Ready     |
                       |fail        |fail        |fail/exit  |required fail    |
                       +------------+------------+-----------+                 |
                                    v                            exit of a ready process
                              failed start                                     |
          (a process that is still running is stopped first)                   v
                                    |                               exit decision (7.6):
                                    v                                restart -> Backoff -> Queued
               counted failure: Backoff, or Failed (give up)         none    -> Exited or Failed

 stop (command, shutdown, scale-down) from any live state:  Stopping -> Stopped
 a process that survives SIGKILL:                           Stopping -> Detached
```

- `Queued` is a launch waiting for a place under the parallelism limit
  (ST-4). `Evaluating` is the slot's instance scope being evaluated, off
  the supervisor (§4.4).
- `Launching` covers the pre-check **and** the spawn. The earlier draft had
  two states, PreCheck and Launch; the runtime performs both as one step
  and answers once, with "spawned" or "no process", so the core has one
  state. A pre-check behaves like a readiness check that runs before the
  launch, which is also how `spec/lifecycle.qnt` treats it.
- `Detached` is a slot whose process survived SIGKILL (P-10b). Its exit
  watcher keeps running.

Displayed states (O-5): `idle` (created, never launched: its stage has not
started), `starting` (Queued, Evaluating, Launching, Starting, OnReady),
`ready`, `backoff`, `stopping`, `stopped` (also a detached slot), `exited`,
`failed`.

### 7.2 Launch (P-1, P-1a, P-11 to P-15a, MP-1)

1. **argv.** `words(prefix) ++ [exec] ++ words(args)`, where `words` splits a
   string into words by shell quoting rules (no expansion).
   With `shell = true`: `[app.shell, "-c", "exec " + prefix + " " + exec + " " + args]`.
2. **Executable.** A path containing `/` is resolved against `working_dir`.
   A bare name is searched for on `PATH` from the child's environment.
3. **Environment.** Start from `inherit_env`: all of pinout's environment;
   or none, plus `PATH HOME USER LANG TZ`; or the listed names and prefixes.
   Add the group's `env` (rendered for this slot), then always:
   `PINOUT_INSTANCE=<app_id>_<pinout pid>` (P-15a), `PINOUT_APP=<app_id>`,
   `PINOUT_GROUP`, `PINOUT_INDEX`, and `PINOUT_FD=3` for managed groups.
4. **Standard streams.** stdin is a pipe held by pinout, or `/dev/null`
   (P-13). stdout and stderr are pipes read by pinout, or as set by `output`
   (O-3).
5. **Managed channel.** For a managed group: `socketpair(AF_UNIX,
   SOCK_STREAM)`. The child's end is moved to fd 3 with close-on-exec
   cleared (MP-1). pinout keeps the other end, and from the moment the
   process is spawned forwards every line read from it to the core (§10.1).
6. **`pre_exec`** in the child, before exec: `setpgid(0, 0)` (P-14); reset
   the signal mask and dispositions; `setpriority` (P-12); `setrlimit` for
   stack, core and nofile (P-12); `prctl(PR_SET_PDEATHSIG)` if
   `death_signal` (P-15), followed by a check that the parent is still
   pinout (to close the race where pinout dies first).
7. **After spawn.** `pidfd_open(pid)`. Register the exit watcher. Bind
   `pinout.instance_pid`. Start the output readers (§12.2) and, for a
   managed group, the channel task (§10).

P-10c: a slot is never launched while a previous generation of it is
still alive. The exit watcher must have reported before the launch begins.
The exit watcher reports **exactly once for every process spawned**,
whatever has happened to the slot since; the core relies on it.

### 7.3 Checks and readiness (P-5, P-6, MP-5)

- **Pre-check** (first part of Launching): run `pre_check.command`, with
  `timeout`. Success means
  exit status == `expect_exit`. It runs before every launch (P-5a). With
  `retries`, the attempts are spaced `interval` apart (P-5b).
- **Starting**, as soon as the process is launched:
  - with a `ready.command`: attempt 1 immediately, then up to `retries`
    more, `interval` apart, each with its `timeout` (P-6, P-6b);
  - with a built-in check instead (P-6d, P3), the same attempts, where an
    attempt passes when:
    - `tcp`: a connection to the address succeeds within `timeout`. The
      address is `port` (on 127.0.0.1) or `host:port`, with an IPv6 host
      in brackets. A connection of the socket to itself, which the kernel
      can make when nothing listens, does not count;
    - `file`: the path exists; a relative path is from the group's
      `working_dir`;
  - with `line`: a line of the instance's stdout or stderr matches the
    regular expression (the `regex-lite` syntax) within `timeout`, which
    here is the whole wait; `retries` and `interval` do not apply. Lines
    are kept from the launch until the check starts, up to 1000, so a line
    written at once counts. It needs `output = "log"` or a file:
    `"null"` and `"inherit"` leave pinout nothing to read
    (`group::option`). The matching line is logged at debug;
  - a ready check has exactly one of `command`, `tcp`, `file` and `line`.
    Each is a template rendered per instance, like `command`. `pinout
    check` reports an address or a pattern that cannot work, once per
    group (`group::option`);
  - with `ready.notify` (managed): wait for the `ready` message within
    `notify_timeout` (MP-5). With both configured, both must succeed. The
    runtime's readiness task handles the command and the settle time; the
    `ready` message is the core's business, since it arrives on the
    managed channel (§10.4);
  - with neither: the process must stay alive for `settle` (P-6c).
  - If the process exits during Starting, the start fails at once (P-6a).
- **OnReady**: run the on-ready actions in order (P-7). A non-required
  failure is logged (P-7c). A required failure is a failed start (P-7d).
  Queue writes use non-blocking `add`, so a full queue is a failure, not a
  wait.

### 7.4 Actions (P-7, P-7a, P-7b)

| Kind | Config | Effect |
|---|---|---|
| queue message | `queue`, `fields` | `addv` of the rendered fields, each `SH_UTF8_T`. |
| map put (P2) | `map`, `key`, `value` | `put`. |
| map remove (P2, on-stop only) | `map`, `remove` | `remove`. |

On-stop actions run once the process has exited, for any reason and from
any state (ready, starting, being stopped), and before any restart or
backoff (P-7b). A map remove of a key that is not there counts as done.

### 7.5 Stop algorithm (P-8, P-9, P-10, P-14, MP-7)

```
stop(slot, steps):
    for step in steps:
        if exited: break
        if step.wait > 0 and wait_exit(step.wait): break
        run step:
            terminate/kill/signal -> pidfd_send_signal to the pid, or, if signal_group,
                                     kill(-pgid, sig), because the group leader's pgid
                                     stays valid until pinout reaps the leader
            shell                 -> run with timeout (P-8d)
            queue                 -> add(step.command) to step.queue
            request               -> send "stop" on the managed channel
        a failed step is logged; continue (P-8c)
    grace = max(2 x max(step.wait), supervise.grace_min)
    if not wait_exit(grace): SIGKILL (group, if signal_group); wait_exit(5 s)
    if still alive: log critical "unkillable"; keep the exit watcher running
                    in the background; report the slot as stopped-detached (P-10b)
```

- A shell step runs to completion (or its timeout) even if the process
  exits meanwhile; the exit is noticed before the next step.
- The final SIGKILL honours `signal_group`, like every other signal.
- A `request` step is left out when the process did not declare the `stop`
  capability or its channel is closed (§10.5).

Process-group signals stay safe from pid reuse because pinout doesn't reap
the leader until its exit has been seen through the pidfd. Until then the
pgid can't be recycled. After the leader is reaped, group signals are no
longer sent (P-10a).

### 7.6 Exit handling, backoff and give-up (S-1 to S-6)

On exit of a slot in Ready or on the start path that pinout didn't initiate:

1. Log the exit status, or the signal and whether it dumped core (S-1).
2. Run the on-stop actions.
3. If the application is starting: Aborting (S-6).
4. Otherwise apply `restart`:
   - `never`, or `on-failure` with exit 0: the slot becomes `exited`. If the
     exit was a failure under `never`, the slot is `failed` (S-5).
   - otherwise (`always` with any exit status, `on-failure` with a
     failure): record the event in the slot's history. If `give_up_after`
     events fall within `give_up_window`, the slot becomes `failed` (S-4a).
     Otherwise go to Backoff for
     `min(backoff_max, backoff_initial x 2^(k-1))`, where *k* is the number
     of events in the window, then launch again.

   **Every exit under `restart = "always"` counts, also one with status
   0.** A process that exits cleanly again and again is still a process
   that does not stay up, so it backs off and can give up like any other.
   `spec/lifecycle.qnt` has it this way, and the code follows the model.
5. A failed start at run time (a failed pre-check or spawn, a failed
   readiness check, a required on-ready action that failed, a failed
   evaluation of the instance's values) is an event of the same kind
   (S-4c): **it is counted and backs off whatever the restart policy
   is**, also under `never` and `on-failure`. The restart policy speaks
   about exits of a process that was running; a start that failed is
   retried, with backoff, until it succeeds or the slot gives up. (Again
   the model's rule.) If the process is still running (a failed
   ready-check or a required on-ready action), it is **first stopped with
   the group's stop sequence**. The failure is counted, and Backoff
   begins, only once the exit has been seen, so a relaunch can never
   overlap it (P-10c).
6. A slot that stays Ready for `backoff_reset` has its history cleared (S-4).
7. A slot stopped because its `max_runtime` expired is handled like an
   unplanned failed exit, from step 2 on (BB-4, §11.4).

An exit while the application is shutting down makes the slot `stopped`,
whatever its policy (§6.3).

**Criticality** is evaluated whenever a slot becomes `failed` (S-5):
- `critical = true` → orderly shutdown, exit 2;
- `critical = { min_ready = N }` → shutdown if the number of ready slots
  that aren't stopped on purpose is below N, and at least one slot is
  `failed` (S-5a);
- otherwise, the application is `Degraded` (S-5b).

A slot stopped by command is never a failure (C-2b), and slots stopped
by command don't count against `min_ready`.

### 7.7 Rolling restart and scaling (P-9a, S-9)

- **Group restart:** slots in index order, in batches of `batch`. Each batch
  is stopped with the restart sequence and restarted concurrently. The next
  batch begins when every slot of this batch is `ready`, `failed`,
  `exited`, stopped or detached. A slot in backoff is waited for, so no
  more instances are taken down while one keeps failing. A `start` or
  `restart` of one slot is complete, and its reply is sent, when the slot
  is `ready`, in backoff, `failed`, `exited` or detached.
  A slot that has been removed, or is being removed, when its batch comes
  up is not restarted. The reply counts it as failed.
- **Scale up:** create new slots (next indices; counters draw new values,
  NS-3b) and start them concurrently.
- **Scale down:** stop the highest-indexed slots with their stop sequence,
  then delete them. Their pinned values are discarded.

---

## 8. Control

### 8.1 Control queues (C-1, SO-3, I-6)

- The **main** control queue accepts every command.
- A group with `control = { allow = [...] }` gets its **own** control queue,
  and for that group `${pinout.control_q}` resolves to it. Commands arriving
  there are checked against `allow` and rejected otherwise (I-6). With
  `approve = true`, accepted commands are held for operator approval
  instead (I-7, P3; §8.8).
- Every command is logged with its source (C-1c): `cli:<pid>` from the CLI's
  envelope, `group:<name>` for a group control queue, `queue` otherwise.

### 8.2 Wire format and envelope (C-1a)

One queue item holds one line of UTF-8:

```
line      := { envelope " " } command { " " arg }
envelope  := "@" key "=" value          (keys: id, reply, from)
```

- `@id=<n>` correlates a reply. `@reply=<queue>` asks for a reply on that
  queue. `@from=cli:<pid>` tags the source. Envelope tokens are optional,
  so `restart server port=29001` on its own is a valid command.
- Arguments are separated by single spaces. A `name=value` argument takes
  the value up to the next space. A value that needs spaces is
  percent-encoded (`%20`).
- Lines longer than 4 KiB (4096 bytes), invalid UTF-8, bad
  percent-encoding, or unknown commands are rejected and logged with the
  reason (C-1c). They get a reply if one was asked for and the envelope
  could be read.

### 8.3 Replies (CLI-1h, O-5a, I-1)

When `@reply` is given, pinout adds one JSON item to that queue when the
command is **accepted**, and a second when it **completes**:

```json
{"v":1,"id":17,"phase":"accepted"}
{"v":1,"id":17,"phase":"done","ok":true,"message":"log level of pinout is now debug"}
```

A command that is refused gets one item: `done` with `ok: false` and the
reason. `status` and `describe` put their JSON document in `data`, and the
text form of the document in `message`. `tap` and `tap-output` answer with
the tap in `data`, under the names it has in the status document (§12.5):
`{"id": 2, "kind": "queue", "of": "output_q", "queue": "<C>", "tap_queue":
"<T>", "unordered": false}`, and `{"id": 3, "kind": "output", "of":
"server#3", "queue": "…"}`. An observer reads `queue`. The requester
creates and destroys the reply queue. The CLI uses
`pinout_reply_<app_id>_<cli pid>_<seq>` with depth 16. A reply write that
fails (missing or full queue) is logged and dropped, never retried.
SIGINT, SIGTERM or SIGHUP while the CLI (or `pinout mcp`) waits for an
answer ends it only after it has destroyed the queue, within 250 ms, and
still by that signal. The queue of a command that was killed is left for
`clean` (§15.3).

### 8.4 Instance selectors (C-1b)

```
selector  := "*" | group [ "#" index ] | group " " qualifier
qualifier := pid | "#" index | name "=" value
```

`server#3` is the instance with index 3, written as the log and `status`
write it. It is one word, so a shell passes it on without quotes.
`server #3`, in two words, means the same, and is what pinout itself
writes on a queue; typed in a shell without quotes, it is `server`,
the whole group, because the shell takes `#3` for a comment. No group
name contains a `#`.

`*` means every group (tool groups excluded). A pid matches the current
generation's pid. The pid form does not exist for `start`: there a number
after the group is a count of new instances (§8.5), and a stopped slot has
no pid to name anyway. `name=value` matches slots whose pinned value of `name`
renders exactly as `value`. A selector that matches nothing is logged and
ignored, and gets a reply of `ok: false` (C-1b).

### 8.5 Command reference

| Command | Pri | Meaning |
|---|---|---|
| `shutdown` | P1 | Orderly shutdown, exit 0 (C-2). |
| `abort [reason…]` | P1 | Orderly shutdown, logged critical, exit 2 (C-2a). |
| `stop <selector>` | P1 | Stop; slots stay stopped (C-2b). |
| `start <selector>` | P1 | Start slots that are stopped, exited or failed (C-2c). |
| `start <group> <count> [name=value…]` | P2 | Create and start `count` new slots with overrides (C-2d, P-16). A number after the group always has this meaning. |
| `restart <selector>` | P1 | Restart with the restart sequence. A whole group goes in batches. Bypasses backoff and clears failed state (C-2e, S-4b). |
| `scale <group> <n>` | P2 | Set the instance count (C-2f, S-9). |
| `reload [<group>]` | P2 | §9 (C-2g). |
| `reload overlay=<path>` / `reload no-overlay` | P3 | Apply or remove an overlay (§9 step 6, C-7f). |
| `status` | P2 | Status document (O-5). |
| `describe [history]` | P2 | Describe document (I-1); with `history`, the metric samples too. |
| `loglevel <level> [<group>]` | P2 | Change log level (O-1f). |
| `set <instances> name=value…` | P2 | Managed settings (MP-4). `<instances>` is `*`, a group, `group#index` or a group and a pid. It cannot be `group name=value`: every `name=value` is a setting. |
| `tap <object> [unordered]` / `untap <object> [unordered]` | P2 | Queue tap (MP-9, MP-9c). |
| `tap-output <selector>` / `untap-output <tap id>` | P2 | Output tap (I-4). |
| `snapshot <object> [path]` | P2 | Write a map snapshot (BB-2, §11.2). |
| `approve <id>` / `deny <id>` | P3 | Run or drop a held command (I-7, §8.8). |

`shutdown`, `abort`, `status`, `describe` and `loglevel` are accepted in
every state. The others are refused unless the application is running
(§6.2 step 7), with the reason in the reply.

A pinout built without the `p2` cargo feature has the P2 commands in its
grammar and refuses them, as it refuses the P2 subcommands of the CLI
(§14.1) and the `/status` and `/describe` paths (§12.4). The config format
is the same in both builds.

### 8.6 Scheduling (C-3)

- Each command is turned into an **operation set** for the slots its
  selector resolves to at dispatch time. Commands without slots
  (`status`, `reload`, `tap`, …) take a per-feature lock instead.
- Each slot has one **current operation** and a FIFO of pending ones.
  Operations on different slots proceed at the same time (C-3). Operations
  on one slot run in arrival order (C-3a).
- **Merging** (C-3b): a new operation equal to the slot's current
  operation, or to the last pending one, is dropped and logged. Equal means
  the same verb, and the same arguments for `set`. A `restart` that arrives
  while a restart of that slot is in progress is therefore dropped.
- `shutdown` and `abort` empty every pending FIFO (logging each dropped
  command) and preempt the current operations: a running start is
  abandoned at its next step, and a running stop continues (C-3c). A
  `restart` in its stop phase finishes stopping and does **not** relaunch.
- `stop` on a slot in backoff cancels the timer, so the slot is never
  relaunched by policy after it (C-2b).
- A slot that is being removed, by `scale` or by a reload, is removed
  whatever is asked of it meanwhile: a `start`, `stop` or `restart` of it
  is logged and fails.
- Results of readiness checks and exit notifications carry the generation
  they belong to. A result for an earlier generation is ignored, so a check
  that passed for a process that has since been replaced can't mark its
  successor ready (§1.3).
- These rules are checked by `spec/lifecycle.qnt`.

### 8.7 Signals (C-6)

| Signal | State | Action |
|---|---|---|
| SIGTERM, SIGINT | Starting | abort startup, exit 2 (§6.3) |
| SIGTERM, SIGINT | Running, Degraded | shutdown |
| SIGTERM, SIGINT | Stopping | escalate (C-6a) |
| SIGHUP | Running, Degraded | reload (C-6b) |
| SIGHUP | any other | logged and ignored |
| SIGPIPE | any | ignored |

### 8.8 Held commands (I-7, P3)

A group with `control = { allow = [...], approve = true }` has its
commands held for an operator:

- A command from the group's queue that `allow` admits is not carried
  out. It is held, under an id that pinout gives it (1, 2, …, never
  reused while pinout runs), and logged at warning in the command audit
  trail: ``command 3 from group:agent held for approval: restart worker
  (`pinout ctl demo approve 3` or `deny 3`)``. `status`, `describe`,
  `tap-output` and `untap-output` change nothing and are answered at
  once: they only look, and a held tap would have no one to read it by
  the time it was approved.
- The requester gets no reply while its command is held. Approved, the
  command is carried out as if it had just arrived, with the requester's
  `@id` and `@reply`, so it gets the command's own replies. Denied, it
  gets one reply, `ok: false` with `denied by cli:4120`.
- `approve <id>` first checks the command against the group's `allow` as
  it is now, which a reload may have changed. A command the group may no
  longer send is not run, and both sides get `ok: false` with the reason.
- The decider's own reply is `approved 3: restart worker` or
  `denied 3: restart worker`. An id that is not held is refused (exit 5
  from the CLI). A group may send `approve` and `deny` if its `allow`
  lists them, but never for its own commands; that is refused at once,
  before it could be held itself.
- At most 64 commands are held at once; past that, a group's command is
  refused with the reason until some are decided.
- Held commands are listed in the status document (`held`, §12.5) and in
  `pinout status`: `held 3 from group agent for 2m: restart worker`.
- Shutdown answers every held command `ok: false` with `not approved
  before the application shut down`, and logs how many there were. A
  reload keeps them.

---

## 9. Reload (C-7, P2)

1. **Load.** Re-read the config file, the overlay file if one is applied
   or being applied (step 6), and the variable files, re-apply the
   original command-line vars (§4.2), and validate the whole result, off
   the supervisor. On any error, nothing changes, and the errors are
   logged and sent in the reply (C-7). The check that owned objects do not
   exist yet is left out, since the running application's own objects
   exist. Values pinned at the global, stage or group level are taken over
   when the variable's definition, and everything it depends on, is
   unchanged: an unchanged shell variable is not run again, and an
   unchanged group-level counter keeps its value.
2. **Diff** the old and new models by name:
   - objects: added, removed, or changed (options or physical name);
   - groups: added, removed, changed, or count-only;
   - stages: added, removed, reordered, membership changed.

   A group's **fingerprint** is a hash (FNV-1a, 128 bits) of its
   definition in a canonical text form: every field of the group except
   `instances`, the name of its stage, the application-level settings that
   go into a launch, and the definition of every variable it refers to,
   directly or through other variables. No template is rendered for it.
   Positions in the file are left out, so moving a group or adding a
   comment changes nothing; changing a variable changes the fingerprint of
   every group that uses it (C-7c). A value from a variable file or the
   command line is part of the variable's definition, so a new value is a
   change. A shell variable changes a fingerprint when its *command*
   changes, not when its output would. The fingerprint only ever compares
   two configurations inside one process; it is not stored or sent.
3. **Reject** if an existing object's options, kind, ownership or physical
   name changed (C-7d: it cannot be changed in place, because recreating it
   would lose its contents), if a fan-out was added, removed or re-wired
   (§11.5: fan-outs are started once, with the application), or if the new
   config changes `[app].id`. The reply names what changed.
   `reload <group>` looks only at its group, and is not rejected for a
   changed fan-out.
4. **Apply**, with `reload <group>` limited to that group (C-7b):
   1. create added objects (C-7d);
   2. stop removed groups (tool groups first, then in reverse stage order);
   3. for changed groups, a rolling restart with the new definition. Slots
      keep their indices and pinned values, which are re-evaluated only if
      their own definition changed;
   4. scale count-only groups;
   5. start added groups, in stage order. Groups in a new stage start
      without waiting for the stages after it (C-7e);
   6. destroy removed objects once no installed group's definition uses
      them **and no live process does**, including processes still being
      stopped by an operator command with an older definition (C-7d);
   7. install the new stage order for future shutdowns.

   **A group that moves to another stage** has a changed definition (its
   stage is part of the fingerprint, and its stage variables may differ),
   so it is restarted in place by the rolling restart of step 3. It is not
   stopped and started again in the new stage's position; the new position
   counts from the next shutdown on.

   **Application-level settings.** A full reload installs the new hooks,
   event hooks, jobs, watches, finish condition and parallelism limit.
   Settings the runtime reads once at startup are **not** reloaded:
   `[app.logging]`, `[app.health]`, `[app.lock]`, `pid_file` and the
   control queue depth. If one of them differs, the reload logs a warning
   that the change takes effect at the next start, and applies the rest.
   (`loglevel` changes the log level while running, §12.1.)
5. **Rules while applying** (checked by `spec/reload.qnt`):
   - **One reload at a time.** A `reload` (or SIGHUP, or watch) arriving
     during a reload is queued; further ones merge into it (C-3b). The queued
     reload re-reads the config when it starts.
   - **New definitions are installed at step 1**, right after the added
     objects exist. From then on, any launch of a kept group's slot (a
     crash relaunch, a backoff, a `start`) uses the new definition, and
     such a slot is not restarted again by the rolling restart. Slots of
     removed groups are never relaunched.
   - **Rolling batches keep `min_ready`.** For a group with
     `critical = { min_ready = N }`, the batch is capped at
     `max(1, instances − N)`, so a reload never takes the group below N on
     its own (S-5a). Slots down because of a rolling restart are not
     failures, and never trigger criticality.
   - **Completion.** A reload is complete, and `ctl reload` gets `done`,
     only once removed objects are destroyed and every slot it started or
     restarted is ready, backing off or failed. The queued reload starts
     after that, so it never sees a half-started group.
   - **Shutdown** during a reload abandons its remaining steps and drops a
     queued reload. Shutdown then proceeds as usual (§6.3) and destroys
     every object that exists, including ones the reload created.
   - **A backoff that fires for a slot the new configuration no longer
     has.** A reload that shrinks a group installs the new count at once,
     and deletes the surplus slots in its scale step. In between, the
     backoff timer of such a slot may fire. The slot is then deleted, not
     launched (`spec/reload.qnt`, `backoffFire`).
6. **Overlays** (C-7f, P3). An overlay is a second TOML file
   that redefines some groups for a while (a debug build, more logging,
   an extra tracing tool) without editing the config. The running
   configuration is then **the config as if the overlay were edited into
   it**: steps 1 to 5 apply to that result exactly as to any other, so an
   overlay is never a different kind of reload, only a different input
   (`spec/reload.qnt`, `rl_overlay`: applied, reverted, applied again).
   - **Commands.** `reload overlay=<path>` applies an overlay, or replaces
     the one applied; there is at most one. `reload no-overlay` removes it.
     A plain `reload`, SIGHUP and a watch's `reload` keep it: they re-read
     both files. `reload <group>` keeps it too, and reloads that group
     from the config with the overlay; an overlay cannot be combined with
     `<group>`, since it applies to the application as a whole.
   - **Path.** `pinout ctl` makes a relative path absolute from its own
     working directory before sending the command. A relative path that
     arrives otherwise (a group's control queue, a watch) is resolved
     against the directory pinout was started in, as other relative paths
     are (§4.2).
   - **What an overlay may contain.** `format = 1` (optional), and:
     - `[process.<name>]` for a group of the config: merged into it key
       by key. A nested table (`ready`, `restart_seq`, `liveness`,
       `control`, `env`, …) is merged the same way; any other value,
       arrays and arrays of tables (`on_ready`, `stop`) included, replaces
       the config's. The definitions in a group's `vars` are replaced
       whole, as those of `[vars]` are: a `{ shell = … }` and a `{ file =
       … }` never mix. A key can be replaced but not removed. `tool` cannot
       be changed, since an overlay cannot change stages.
     - `[process.<name>]` for a group the config does not have: a whole
       new group, which must be a tool group (`tool = true`).
     - `[vars]`: definitions that replace the config's of the same name,
       or add new ones (layer 0, §4.2). Variable files and command-line
       values still win over them. A changed variable changes every group
       that uses it (C-7c).
     - `[objects.<name>]` for an object the config does not have. An
       object of the config cannot be redefined: that reload would be
       rejected anyway (step 3).

     Anything else (`[app]`, `[[stage]]`, `[fanout]`, `[job]`, `[watch]`,
     an object of the config, `tool` on a group of the config) is a
     validation error, `overlay::table`, at its place in the overlay file.
     What it refused is left out and the rest is validated, so one run
     reports every error (CFG-2a). Every other error is reported with
     positions in whichever file the key came from.
   - **Failure.** A reload whose config or overlay does not validate, or
     is rejected, changes nothing: an overlay that was applied stays
     applied, and one that was being applied is not.
   - **Queued reloads** (C-7g). A request carries one of: keep the
     overlay, apply `<path>`, remove it. When requests merge, an explicit
     apply or remove wins over keep, and a later explicit one wins over
     an earlier one; the scopes merge as before.
   - **Visibility.** While an overlay is applied, the status document has
     `app.overlay = {"path": ..., "since_s": ..., "groups": [...]}` (the
     groups the overlay names), `pinout status` shows `overlay
     /srv/demo/debug.toml since 12m: valve, tracer`, and each reload that
     keeps it logs at warning `overlay /srv/demo/debug.toml is still
     applied`, so a forgotten overlay does not go unnoticed. Applying and
     removing one are audited like any command, and logged with the
     groups the overlay changes.
   - **Restart.** An overlay lives in the running pinout only. A new
     `pinout run` starts from the config alone; to start with an overlay,
     edit it into the config. `pinout check <config> --overlay <file>`
     validates the result before it is applied (§14.3).

---

## 10. Managed processes (§2.11, P2)

### 10.1 Channel (MP-1)

A stream socket on fd 3. Lines are UTF-8, end with `\n`, and are at most
16 KiB. Fields are separated by single spaces. Where a message's last field
is free text (`<text>`, `<value>`, `<reason>`), it runs to the end of the
line. Values can't contain newlines. Settings that need them must be encoded
by the application.

**Who does what.** The runtime owns the socket and nothing else. It gives
the child one end as fd 3, forwards every line it reads to the core, in
order and uninterpreted, reports end-of-file once, and writes the lines the
core hands it. The grammar, the handshake, the rate limit, settings,
readiness and liveness are all decided in the core, so they are covered by
the core's tests and by `spec/tap.qnt`. Two details are the reader's: a
line longer than 16 KiB is skipped up to its newline and logged, and bytes
that are not UTF-8 are replaced. The runtime writes nothing on the channel
by itself, with one exception: the `request` stop step writes `stop`
(§10.5). A line written to the channel may hold a secret setting in clear,
so it is never logged.

### 10.2 Messages

| Direction | Message | Meaning |
|---|---|---|
| P → pinout | `hello <version> [cap…]` | First message. Capabilities: `ready`, `hold`, `ping`, `stop`. |
| pinout → P | `welcome <version>` / `reject <reason>` | Version chosen, or the instance is refused (MP-2). |
| pinout → P | `setting <name> <value>` … `settings-end` | Full settings, sent after `welcome` (MP-3). |
| pinout → P | `set <id> <name> <value>` | Change one setting (MP-4). |
| pinout → P | `hold <id>` / `release <id>` | Stop / resume writing to outputs (§10.7). |
| pinout → P | `ping <id>` | Liveness (MP-8). |
| pinout → P | `stop` | Request a clean exit (MP-7). |
| P → pinout | `ready` | Self-reported readiness (MP-5). |
| P → pinout | `ack <id>` / `nack <id> <reason>` | Reply to `set`, `hold`, `release`. |
| P → pinout | `pong <id>` | Reply to `ping`. |
| P → pinout | `status <text>` | Latest status line (MP-6). |
| P → pinout | `metric <name>=<number> …` | Latest metric values (MP-6). |

- A process must send `hello` within 10 s of launch, or the start fails.
  Version 1 is the only version defined.
- `status`, `metric` and unknown messages arriving faster than 50 per
  second per instance are dropped and counted (MP-6). Protocol answers
  (`ack`, `nack`, `pong`, `ready`) are never dropped.
- An unknown message is logged once per instance and ignored, so newer
  processes can run on older pinout versions. A process must do the same
  with a message it does not know. pinout sends a message that needs an
  answer only to a process that declared the capability for it, `set`
  excepted.
- When the channel reaches end-of-file without the process exiting, pinout
  logs a warning and treats the instance as unmanaged until its next launch.
  There is one exception: if a queue tap has re-pointed the instance's
  group, pinout restarts the instance, because a writer it cannot talk to
  could never be pointed back to the original queue (§10.7).

### 10.3 Settings (MP-3, MP-4)

- Rendered per slot from `settings` templates. They are sent in full after
  `welcome`, on every launch, using the slot's *current* values.
- pinout keeps each slot's **desired** settings, and its hold state.
  Sending `set` (or `hold`/`release`) updates the desired value at once and
  marks the message outstanding. `ack` completes it. `nack`, or no answer
  within 10 s from a live process, reverts the desired value, and the reply
  reports it.
- **A relaunch delivers the desired values**, including an active hold
  (sent as `hold` before `settings-end`, so the process writes nothing
  first). It completes every message that was outstanding to the previous
  process. So a writer that restarts during a tap or untap comes back
  pointing at the right queue and in the right hold state. This rule is
  checked by `spec/tap.qnt`, where relaunching with the last *acknowledged*
  values breaks ordering and strands items.
- Desired values persist across restarts of the slot (MP-4). A reload that
  changes the group's `settings` replaces them with the newly rendered
  values.
- A secret setting is sent to the process in clear, but redacted everywhere
  else (P-11e).
- A setting's value is a template, or a number or boolean, which is taken
  as the text it reads as: `batch = 50` and `batch = "50"` send the same
  line, `setting batch 50`. A float is sent in its shortest exact form
  (`1e3` as `1000`); `nan` and `inf` are refused (`config::value`), and
  so is any other type (`config::type`). On the channel every value is
  text.

### 10.4 Readiness and liveness (MP-5, MP-8)

- `ready.notify = true` requires the `ready` capability and message.
- With `[process.X.liveness]`, pinout sends `ping` every `interval`. A
  missing `pong` within `timeout` counts as a hang: the slot is restarted as
  if by `restart` (MP-8). If the process didn't declare `ping`, it is
  refused at `hello` (`reject <reason>`), which is a failed start. The
  same holds for `ready.notify` without the `ready` capability, and for a
  writer of a tapped queue that comes up without `hold` while an ordered
  tap is active (§10.7).

### 10.5 Stop request (MP-7)

The `request` step sends `stop`. If the process didn't declare the `stop`
capability, or its channel is closed, the step is skipped: the core leaves
it out of the steps it hands to the runtime.

### 10.6 Status and metrics (MP-6)

pinout keeps the latest `status` text and the latest value of each metric
per slot. They appear in `status` and `describe`, and in the notification
detail when they change.

### 10.7 Queue taps (MP-9, MP-9a)

`tap <object>`:

1. **Check.** The object must be a queue, have at least one declared writer
   (I-2), and every writer group must be managed and have a setting whose
   template refers to the object (otherwise it could not be re-pointed).
   Unless the tap is `unordered` (MP-9c), every running writer slot must
   have declared `hold`. Otherwise the tap is refused with the reason
   (MP-9a).
2. Create **T**, the tap queue, and **C**, the copy queue, as run-time
   objects (SO-5), recorded in the manifest before they exist. Both have
   the original queue's depth. The tee writes to C without waiting, so a
   slow observer can never block the data path: a copy that finds C full
   is dropped and counted.
3. Start the **tee**: `pinout tee --from T --to <original> --copy C --fence F`, as a
   child of pinout that the runtime supervises for the tap. It is **not an
   instance**: it has no slot, no group in the configuration and no place
   in the core's lifecycle. The runtime restarts it whenever it exits, logs
   its output, and reports its count of dropped copies. (The earlier draft
   made the tee a hidden instance of a built-in group. Giving the tap one
   owner that holds both queues and the tee turned out simpler, and keeps
   the instance lifecycle free of a special case.)
4. Send every writer slot `set <id> <setting> <T>` for each setting whose
   template references the object, and wait for every `ack`. If any `nack`
   arrives, or an answer does not come in time, the tap fails: the writers
   that switched are switched back, by the steps of an unordered untap, and
   the command reports the failure.
5. Reply with the tap id and the physical name of C, for the observer
   (§8.3).

`untap <object>` (ordered, the default):

1. Send `hold` to every writer slot and wait for the `ack`s.
2. Wait until T has **drained**: T is empty and the tee has nothing in
   hand (see below).
3. Send `set` to switch the writers back to the original queue, then
   `release`.
4. Stop the tee. Destroy T and C.

`untap <object> unordered` (MP-9c), or the untap of a tap created
`unordered`:

1. Send `set` to switch the writers back to the original queue, and wait for
   the `ack`s.
2. Wait until T has drained.
3. Stop the tee. Destroy T and C.

Items written before the switch-back may still be in T when later items
reach the original queue directly, so a writer's items can be reordered.
None is lost or duplicated (`spec/tap.qnt`, configuration `tap_nohold`).

**Drained means observed after the request.** The earlier draft had the
untap wait for T to be empty and for an `idle` line from the tee. That is
unsound: an `idle` line says the tee was idle when it wrote it, and the tee
may have taken an item since. The core therefore asks the runtime an
explicit question ("tell me when the tap queue has drained") and waits for
an explicit answer, which must rest on observations made *after* the
question: everything that was in T forwarded and the tee with nothing in
hand. When the core asks, no writer writes to T any more (they are held,
or switched back).

**T's count is not asked.** At a count of 0 the tee may still have the last
item in hand. Before libshr 0.21.0 the count could also be wrong for good
after a process (a writer, or a tee) was killed in the middle of a call.

**A fence is.** The runtime adds a *fence* to T, an item whose text is
unique to the tap and known to its tee (`--fence`). T is first in, first
out and the tee handles one item at a time, so when it takes a fence, all
that was in T before the question has been forwarded. The tee forwards no
fence: it reports it (`fence`). A tee that is killed may take a fence with
it, so the runtime adds another every 100 ms until one is reported. It
then stops the tee with SIGTERM, does not start it again, and answers once
it has exited. A tee that dies before that is started again. If T refuses
fences while the tee says it finds nothing to take (T's room is lost,
which libshr 0.21.0 should not let happen), T is given up: what is left in
it is lost, which is logged as an error, and the untap goes on.

**Ordering.** A writer switches between two items. Items it already wrote
to the original queue are ahead of anything forwarded later, so per-writer
order is preserved when tapping. When untapping, the hold-drain-switch
sequence ensures nothing written directly to the original can overtake
items still in T (MP-9).

**A writer that restarts while tapped** relaunches with its desired
settings, which still point to T (§10.3), so the tap stays intact. A
writer whose channel is lost while tapped is restarted for the same reason
(§10.2). Until that process has exited it cannot be told anything and goes
on writing where it was last told to, so no step of a tap or an untap
completes while a writer has a running process with a closed channel: an
untap that went on would stop the tee while the process still writes to T.
A writer whose channel closed before the tap is restarted when the tap
starts, for the same reason. A writer whose process survived SIGKILL
(detached, §7.1) is not waited for: with the kill pending it never runs its
own code again, so it writes nothing more. (`spec/tap.qnt`: `loseChannel`, `relaunch`,
and `allAcked`, which requires every writer to be reachable.)

**A refusal during an untap suspends it.** If a writer answers `nack` to
`hold`, to the switch-back or to `release`, or does not answer in time,
the untap does not fall back and does not carry on without that writer:
either would break the order or strand items. The desired values stay as
the untap set them, the command is answered as failed, and the untap goes
on when the writer restarts (its handshake delivers the desired values,
§10.3) or when `untap` is sent again.

**Stopping the tee** (the last step, and every tap that is left at
shutdown): SIGTERM, SIGKILL after 10 s, no restart; then both queues are
destroyed and taken out of the manifest. The core waits for the runtime to
confirm, for at most 20 s, after which it gives the tap up so that neither
an `untap` nor a shutdown can hang; the queues are then destroyed with the
application's objects at the latest.

### 10.8 The tee (MP-9b)

`pinout tee --from A [--to B]... [--copy C]... [--drain <dur>]
[--fence <text>]` is a mode of the pinout binary. It loops: timed remove from A; forward to each `--to`
queue **waiting for room** (preserving back-pressure); forward to each
`--copy` queue without waiting, with a count of dropped copies per queue.
An item is forwarded as it lies in the receive buffer, so its type and
vector layout are kept and nothing is copied on the heap. A tap uses one
`--to` (the original queue) and one `--copy`; a fan-out (§11.5) uses any
number of each.

The tee is single-threaded and uses blocking libshr calls only. Its waits
are timed (250 ms) so it notices SIGTERM (NF-4). A waiting `--to` write is
a loop of timed attempts. On SIGTERM:

- without `--drain` (a tap), it forwards the item in hand, however long a
  `--to` queue makes it wait, and exits. It never drops that item; whoever
  stops the tee kills it if that takes too long;
- with `--drain <dur>` (a fan-out), it goes on forwarding what is left in A
  for at most that long, without waiting for more, and exits.

It reports on stdout, which pinout reads, with two kinds of line:

- `drops <queue>=<n> ...`: dropped copies per `--copy` queue, at most once a
  second and only when a count changed. These feed status (§11.5).
- `idle`: written once the tee has nothing in hand and its timed remove
  from A has come back empty twice in a row. It is informational: nothing
  relies on it (§10.7).

A tee takes an item off A before it offers it. A tee that ends on SIGTERM
therefore loses nothing; a tee that is killed (SIGKILL, or a crash) loses
at most the one item it held, and never duplicates one. Its successor goes
on with what is in A.

Every tee child, of a tap or of a fan-out, carries the instance marker
`PINOUT_INSTANCE` in its environment and has a `proc` line in the manifest
under the group name `pinout.tee`, so `clean` and the emergency cleanup
find it like any instance (§5.5, §15.3). `pinout.tee` is only that label:
it is not a group, is not matched by selectors and is in no stage.

---

## 11. Blackboard and agent workloads (§2.12, P2)

These features make pinout a good host for agents that collaborate through a
shared map (the *board*). None of them is specific to AI agents, and none
interprets the board's contents.

### 11.1 Seeding a map (BB-1)

```toml
[objects.board]
kind      = "map"
seed      = { "problem" = "${problem}", "roster" = ["planner", "critic"] }
seed_file = "${base}/board_seed.toml"      # path template
snapshot  = "${base}/runs/board_${pinout.pid}.json"   # section 11.2
```

- `seed` (inline) and `seed_file` may both be given. The file is written
  first, then the inline entries, so inline entries win on a shared key.
  Keys and values are templates, rendered against the global scope.
- Entry values (in TOML, in JSON, and inline):

  | Value | Written as |
  |---|---|
  | string | one `SH_UTF8_T` field, with `putv` |
  | array of strings | a vector of `SH_UTF8_T` fields, with `putv` |
  | `{ base64 = "…", type = "<sh_type name>" }` (exactly these keys) | raw bytes of that libshr type |
  | number, boolean | its decimal or `true`/`false` text, as one `SH_UTF8_T` field |
  | any other table, or an array not entirely of strings | **compact JSON text**, keys sorted, as one `SH_UTF8_T` field |

  A single string is written as a vector of one field because libshr's
  plain `put` takes no type and stores the value as `SH_OBJ_T` (§1.4);
  the one-field vector is how a value keeps the type "UTF-8 string". A
  number that JSON cannot express (`inf`, `nan`) is an error. libshr
  stores no zero-length key or value.

  For example
  `seed = { "task/1" = { status = "open", goal = "triage logs", budget = 20 } }`
  stores `{"budget":20,"goal":"triage logs","status":"open"}`. Templates
  in string leaves are rendered first. TOML dates and times become RFC 3339
  strings. This conversion is a convenience for writing seeds by hand, and
  happens only on the way in: pinout never parses or validates board values
  (non-goal: payload formats), and agents may use any format they like.
- A seed file is TOML or JSON (by its name, else by its content) with the shape
  `{ format = 1, entries = [ { key = "…", value = … }, … ] }`. In TOML,
  `[entries]` may instead be a plain table of key = value, for
  hand-written files. A file whose `format` is newer than this pinout
  supports is refused (X-3).
- Seeding runs at §6.2 step 6, right after the map is created and before any
  process starts. A failed write aborts startup with exit 2 (BB-1). Seeding
  applies to owned and exported maps, and to a `persist` export only when
  it's created, never when it already exists. A map added by a reload is
  seeded in the same way when it is created (§9).

### 11.2 Snapshots (BB-2)

- `snapshot` (a path template) on a map writes it at shutdown: after every
  stage and every fan-out (§11.5) has stopped and the at_exit hooks have run,
  as the first part of the step that destroys the objects (§6.3). `snapshot <object> [path]` does
  the same on command, for any map, while the application runs.
- Values are written back **exactly as stored**, never re-parsed: a value
  seeded from a table appears as its JSON text string. Re-encoding JSON
  could change bytes (key order, spacing, number format), so only this keeps
  snapshot and reseed byte-identical. Pipe `map dump --json` through `jq`
  for a readable view.
- The file is JSON in the seed-file shape (§11.1), with a header:
  `{"format":1, "app":"…", "object":"board", "taken":"<RFC 3339 time>",
  "entries":[{"key":…, "value":…}, …]}`. Keys and values that are valid
  UTF-8 are written as strings, vectors as arrays, and anything else in the
  base64 form. A snapshot can therefore be given as `seed_file` to resume a
  run.
- It's written to a temporary file in the target directory, then renamed,
  so a reader never sees a partial file.
- A snapshot taken while agents run is consistent **per entry**, not as a
  whole: entries may change while it's being written. The one at shutdown
  is complete, since every process has stopped by then.
- A failed snapshot at shutdown is logged as an error and doesn't stop the
  shutdown. The exit code becomes 2.
- Uses libshr's map key scan (REQUIREMENTS §2.12 dependencies), which
  libshr 0.20.0 provides. Entries are written in the order the scan gives
  them.
- The reply to the `snapshot` command gives the number of entries written.

### 11.3 `pinout map` (BB-3)

```
pinout map <target> <object> get    <key>                    [--json]
pinout map <target> <object> add    <key> <value...>           [--stdin | --file <path>]
pinout map <target> <object> put    <key> <value...>           [--stdin | --file <path>]
pinout map <target> <object> update <key> <token> <value...>   [--stdin | --file <path>]
pinout map <target> <object> delete <key> [<token>]
pinout map <target> <object> dump   [<prefix>]               [--json]
```

- `<object>` is the logical name. The CLI resolves it through the
  manifest (§5.5) and opens the map directly. pinout's supervisor is not
  involved, so access is as fast as libshr allows.
- **Values.** One argument is written as a UTF-8 string, several as a
  vector of UTF-8 fields. With `--stdin` or `--file`, the bytes are written
  as one UTF-8 item (invalid UTF-8 is rejected), which suits large agent
  output.
- **Tokens.** `get`, `add`, `put` and `update` print the entry's token
  (stderr in text mode; a `token` field with `--json`, whose documents
  have `"v": 1`). `update` and `delete
  <key> <token>` succeed only if the token still matches: compare-and-swap.
  `delete` without a token removes the key unconditionally.
- **Output.** `get` prints the value: a string as is, a vector as one field
  per line. With `--json` it prints `{"v","key","value","token","type"}`. `dump`
  prints `key<TAB>value` lines, or the snapshot JSON (§11.2) with `--json`.
  `dump` uses libshr's key scan.
- **Exit codes** (CLI-3): 0 success; 4 target or object not found; 5 key
  not found (`get`, `update`, `delete`), key exists (`add`), token
  mismatch (`update`, `delete`), or access denied by the guard. In the
  mismatch case, the current token is printed so the caller can retry.
  64 for a usage error: an unknown operation, wrong arguments, or a value
  from `--stdin` or `--file` that is not valid UTF-8. 2 for a failure of
  the map itself, including a write to a full map created with
  `when_full = "fail"`.
- **Access guard** (BB-3a). When the CLI runs inside an instance of the
  target application (its environment has `PINOUT_INSTANCE` equal to the
  target's `<app_id>_<pid>`), it applies that instance's group's map access,
  taken from `PINOUT_GROUP` and the manifest (§5.5):
  - `control.maps` gives the access explicitly: `r` (get, dump) or `rw`
    (everything);
  - the access is read from the manifest's `access` lines, which a reload
    rewrites when it installs a new configuration;
  - without it, a group may read the maps in its `reads` and write those in
    its `writes` (I-2), and has no access to other maps;
  - a refused operation exits 5 with `access denied: group worker has r on
    board`.

  Outside the application (an operator's shell, a job, a hook), or with
  `--no-guard`, there is no restriction. This is a guard against mistakes,
  such as an agent writing the wrong map, and not a security boundary: any
  process can drop the variables or open the map itself (BB-10). The MCP map
  tools (§11.7) apply the same rules.

### 11.4 Bounded agents (BB-4, BB-5, BB-6)

**`max_runtime`** (a group key, dur*): a timer starts at launch. On expiry
the instance is stopped with its stop sequence (§7.5), and logged as
`max_runtime expired after 30m`. It's then handled as a **failed exit**
(§7.6): `on-failure` and `always` restart it, counting towards give-up, and
`never` leaves it `failed`. Expiry during a stop already in progress is
ignored.

**Finish condition** (`[app].finish`):

```toml
[app]
finish = { groups = ["worker", "planner"], when = "all-exited" }
```

- Evaluated whenever a slot of a listed group changes state, once the
  application is Running. It holds when every slot of the listed groups is
  `exited` or `failed`, and at least one slot of them has ever been
  launched. Slots stopped by command count as finished, too.
- When it holds, pinout begins an orderly shutdown (§6.3), with source
  `finish`. The exit code is 0 if every slot ended `exited`, and 2 if any
  ended `failed`.
- A listed group with `restart = "always"` never finishes, so validation
  rejects it. Tool groups may be listed. Groups started later by a
  controlling process (C-2d) count from the moment their slots exist.

**Spawn limit**: `max_instances` (S-9a, now P2) is checked for `scale`
and for `start <group> <count>` alike. A request that would exceed it is
rejected as a whole, with a reply giving the limit and the current count
(BB-6).

### 11.5 Fan-out (BB-7)

```toml
[fanout.board_events]
from     = "events_q"                      # a queue (logical name)
to       = ["ev_planner", "ev_workers", "ev_audit"]
blocking = ["ev_planner"]                  # outputs that apply back-pressure
```

- pinout runs `pinout tee --from <from> --to <q>… --copy <q>… --drain 5s`
  as a child that the runtime supervises (like the tap tee, §10.8). It is
  not an instance and not part of the core's lifecycle. Outputs listed in
  `blocking` are `--to`: the tee waits for room in them. The others are
  `--copy`: a full queue drops that copy, and the drops are counted per
  output, logged, and shown in status (`fanout_drops`, §12.5).
- Each item is copied whole: its type and vector layout are unchanged.
  Each output sees the items in `from`'s order. Ordering between different
  outputs is not defined.
- **Lifecycle.** Fan-outs start after the objects are created and before
  the first stage (§6.2 step 6). A tee that exits is restarted, after a
  backoff that starts at 1 s and doubles up to 30 s, and starts over once
  a tee has run for 10 s. They stop after the last stage has stopped: each
  tee gets SIGTERM, forwards what's left in `from` (for at most 5 s), then
  exits; one that has not exited after 10 s is killed. Fan-outs are read
  at startup and a reload does not restart them, so a full reload whose
  config adds, removes or changes a fan-out (its `from`, `to` or
  `blocking`) is **rejected** with that explanation, and nothing changes
  (§9 step 3). Otherwise the old tees would go on running under a config
  that no longer describes them, and a removed queue could be destroyed
  under a running tee. Changing the fan-outs takes a restart of the
  application.
- **Validation.** `from` and every output are queues. Outputs are
  distinct and don't include `from`. No queue is the `from` of two fan-outs,
  or of a fan-out and a tap, since their readers would split its items. A
  queue in `to` should have no other writers; `check` warns if a group
  declares `writes` to it.

### 11.6 Eviction warning (BB-8)

`check` and `run` warn when a map with `max_size > 0` is named in any
group's `reads` or `writes`:
`objects.board: max_size set; when full, the map evicts entries silently
(set when_full = "fail" to refuse writes instead)`. The map key
`when_full = "evict" | "fail"` (default `"evict"`) selects libshr's mode.
With `"fail"` there is no warning: a full map makes writers get an error,
which they see and can handle.

### 11.7 MCP tools (BB-9, I-8, P3)

`pinout mcp <target>` is a Model Context Protocol server on standard
input and output: one JSON-RPC 2.0 message per line, protocol versions
2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05 (a client that asks for
another is offered the newest). It serves tools only: the map tools of
BB-9 and the application tools of I-8. Standard output carries nothing
but protocol messages.

- **Target.** It is resolved as for `ctl` (§14.2) when the server starts;
  a target that is not running exits 4 before anything is served. Each
  call reads the manifest again, so a reload, or a new pinout of the same
  application, is followed.
- **Map tools.** Each takes the map's logical name, `map`:

  | Tool | Arguments | Result |
  |---|---|---|
  | `map_get` | `map`, `key` | `{key, value, token, type}` |
  | `map_scan` | `map`, `prefix` (default `""`), `limit` (1 to 1000, default 100) | `{entries: [{key, value}], truncated}`, sorted by key |
  | `map_add` | `map`, `key`, `value` | `{key, token}`; only if the key is absent |
  | `map_put` | `map`, `key`, `value` | `{key, token}` |
  | `map_update` | `map`, `key`, `token`, `value` | `{key, token}`; only if the entry still has `token` |
  | `map_delete` | `map`, `key`, `token` (optional) | `{key, deleted: true}`; with a token, only if the entry still has it |

  A value is a string or a list of strings; a stored value of another
  type is read in the snapshot's form (§11.2). The map tools do not go
  through pinout: they call libshr directly, as `pinout map` does.
- **Application tools.** Each sends one or two control commands (§8) and
  waits for the outcome, as `pinout ctl` does (§14.4). Its commands carry
  `@from=mcp:<pid>`, so pinout logs them with that source; through a
  group's queue the source is `group:<name>` (§8.1):

  | Tool | Arguments | Commands | Result |
  |---|---|---|---|
  | `status` | none | `status` | the status document (§12.5) |
  | `describe` | `history` (default false) | `describe [history]` | the describe document (§12.5) |
  | `object_metrics` | `object` (optional), `history` (default false) | `status`, or `describe history` | `{objects: [...]}`, the status document's `objects`, or the one named |
  | `output_tail` | `selector`, `seconds` (1 to 60, default 5), `max_lines` (1 to 5000, default 200) | `tap-output`, then `untap-output` | `{lines: [{group, index, pid, stream, line}], truncated}` |
  | `control` | `command`, `timeout_s` (1 to 600, optional) | the command | `{ok, message, data?}` |

  `output_tail` reads its tap (§12.6) for `seconds`, or until `max_lines`
  lines, then ends it; it ends it also when reading fails. `control`
  waits as long as `pinout ctl` would (§14.4) unless given `timeout_s`.
- **Access.** Outside the application every tool and map is offered, and
  commands go to the main control queue. Run inside an instance of the
  target, the server applies the group's access:
  - Map tools follow the group's map access, as `pinout map` does (§11.3,
    BB-3a), with `read_only` (§11.8). A tool's `map` argument lists only
    the maps the group may use with it (read for `map_get` and
    `map_scan`, write for the rest). A tool that no map allows is left
    out of `tools/list`, and a call on another map is refused.
  - Commands go to the group's own control queue, so pinout applies its
    `control.allow` and `control.approve` (§8.1, §8.8), as for any of the
    group's processes. The server reads them from the manifest's `allow`
    line (§5.5). `status` and `object_metrics` need `status`, `describe`
    needs `describe`, and `output_tail` needs both `tap-output` and
    `untap-output`. `control` is offered if anything is allowed, and its
    description lists what. A group without `control.allow` gets no
    application tools. With `approve`, a command other than `status`,
    `describe` and the output taps gets no outcome until an operator
    decides (§8.8). `control` then
    waits 10 s by default and answers that the command is waiting for
    approval; it stays held.

  As with `pinout map`, this guards against mistakes; it is not a security
  boundary (BB-10).
- **Errors.** What goes wrong in a call is a result with `isError: true`
  and `{error}`, for the model to read. For example: a missing key, an
  absent map, access denied, a bad argument, a command that is not
  allowed or that failed. After `exists` or a token mismatch it also has
  the entry's current `token`, so the agent can read and retry. An
  unknown tool or method, a message that is not JSON, and a batch are
  JSON-RPC errors.
- **Results.** A result is in `structuredContent`, and as JSON text in
  `content`.

### 11.8 Isolation and read-only access (BB-10, BB-11)

- The user documentation states, in the section on agents, that every
  process runs as pinout's user, can open every object, and that allow-lists
  are a policy and not a security boundary. Agents that execute generated
  code need their own sandbox.
- **Read-only maps** (P3, using libshr's read-only open, which libshr
  0.20.0 provides): a group key `read_only = ["facts"]` lists maps the
  group must only read. Each must also be in its `reads`, and must not be
  in its `writes` or `rw` in its `control.maps` (`group::option`).
  - pinout passes the list, comma-separated in the order given, to every
    instance as `PINOUT_READ_ONLY=facts,plan`, and to a managed group's
    instances also as the setting `read_only`, sent after the group's own
    settings. A group that defines a setting of that name itself is an
    error (`group::option`).
  - The process opens those maps read-only (`Map::open_read_only` in the
    `shr` crate, libshr's `shr_map_open_mode`), so that libshr refuses
    its writes. pinout does not open maps on a group's behalf, so this
    part is the process's.
  - The guard of `pinout map` (§11.3) never allows a write to a group's
    read-only map, and neither will the MCP tools (§11.7). Since the
    validation already rules out write access, this is a second check.

---

## 12. Observability

### 12.1 pinout's log (O-1)

- A small purpose-built logger: five fixed levels, the fields `stage`,
  `group`, `index`, `pid` on every instance-related record (O-1c), one
  output, and a level that can be changed while running. A logger is a
  handle passed to whatever needs to log; there is no global state.
  Writing a record takes a lock and writes to the output directly, which
  suits pinout's own sparse records. Child output never takes that path
  from the task that reads the pipe (§12.2).
- `[app.logging]`: `level` (default `info`); `output` = `console` (stderr) |
  `file` | `syslog` | `journald` | `null`; `path`, `max_size`
  (`"10MiB"`), `keep` (3, at most 1000) for file output (O-1a); `facility`
  (`"local0"`) for syslog, `ident` (default app id) for syslog and
  journald (O-1b); `format` = `text` | `json` (O-1e; journald ignores it).
- syslog and journald are written directly, as datagrams to `/dev/log`
  and to `/run/systemd/journal/socket`. journald gets the instance fields
  as journal fields (O-1d).
- Levels map to syslog priorities as: critical → `LOG_CRIT`, error →
  `LOG_ERR`, warning → `LOG_WARNING`, info → `LOG_INFO`, debug →
  `LOG_DEBUG`.
- `loglevel <level> [<group>]` changes the level at run time (O-1f): of
  pinout's log, or, with a group, of that group's output lines only. It is
  accepted in every application state.
- The log layer scrubs known secret values from every record (§4.9), and
  a newline inside a message cannot forge a record.
- Text format:
  `2026-12-12T10:00:00.123Z INFO  workers/server#3[48211] ready (port=29001)`.

### 12.2 Process output (O-2, O-3)

- One reader task per stream reads into a 64 KiB buffer, splits it into
  lines, and holds a partial line until its newline or the end of the stream.
  A line longer than 64 KiB is emitted in pieces marked `…` (O-2b). Bytes
  are decoded lossily.
- Lines go to a bounded channel (4096 lines) feeding the log writer, which
  blocks on the log and so runs on a thread of its own. When
  it's full, lines are **dropped and counted**, and the reader never stops
  reading. A summary `dropped N lines from server#3` is logged once the
  channel drains (O-2c).
- Levels come from `stdout_level` and `stderr_level` (O-2a).
- `output = "null"` sends the stream to `/dev/null`; `"inherit"` passes
  pinout's own descriptors; a path template opens a rotating file per slot
  (O-3): pinout still reads the stream through a pipe and writes the file
  itself, with the rotation settings of `[app.logging]`.

### 12.3 Instance and object metrics (I-3)

Every `[app.control].sample_interval` (default `"10s"`), pinout samples each
object's metrics (queue depth, idle time, age of the head item, map entry
count) and keeps the last 60 samples per object. Status shows a fresh
sample; `describe` with history shows the kept samples.

- **Idle time has a resolution of one second.** libshr has no call that
  returns it, only a test of whether a queue has been idle for longer than
  a given time. pinout finds the value by bisection on that test, in whole
  seconds. A queue that has never been added to reports no idle time.
- **Head age** comes from libshr's head peek (0.20.0). It is absent for an
  empty queue.
- A map reports its entry count and its size (`size_bytes`, I-3). libshr
  0.20.0 has no call that returns a map's size or the bytes in use, so the
  size is the extent of the map's shared memory: the length of its file in
  `/dev/shm`, in whole pages. Queues report no size.
- Sampling opens each object through a handle that cannot change it.

### 12.4 HTTP endpoint (O-4, O-5, I-1)

`[app.health]`: `address` (default `"0.0.0.0"`), `port` (0 = off),
`detail_address` (default `"127.0.0.1"`, O-5b), `degraded_status` (`503`,
O-4a).

| Request | Served on | Response |
|---|---|---|
| `GET /health` | `address` | `200 OK` when Running; `503` with the state name when starting or stopping; `degraded_status` when degraded |
| `GET /status` | `detail_address` | status JSON |
| `GET /describe`, `GET /describe?history` | `detail_address` | describe JSON, with the metric samples if asked |
| anything else | | `404` |

The server is a minimal HTTP/1.1 implementation on a tokio `TcpListener`:
one request per connection, headers capped at 8 KiB, 5 s read timeout. A
request for a document is handed to the supervisor, which builds it from
the core's state between two events.

**Which connections get the detail paths** (O-5b). Both addresses use the
one `port`:

- `detail_address` equal to `address`: one listener, which serves
  everything.
- `address` unspecified (`0.0.0.0` or `::`) and `detail_address` a
  specific IP address, which is the default: one listener on every
  address. A second one could not bind the same port. The detail paths are
  served only to connections that **arrived at** `detail_address` (the
  connection's local address); on any other they answer `404`.
- otherwise: two listeners, `/health` on `address` and everything on
  `detail_address`.

A pinout built without the `p2` feature answers `404` on the detail paths.

### 12.5 Status and describe documents (O-5, I-1, I-2)

```json
{
  "v": 1,
  "app": {"id": "demo_eu1", "pid": 48121, "state": "running", "degraded": false,
          "uptime_s": 8312, "notifications_dropped": 0,
          "overlay": {"path": "/srv/demo/debug.toml", "since_s": 720, "groups": ["valve"]}},
  "stages": [
    {"name": "workers", "state": "started", "groups": [
      {"name": "server", "critical": {"min_ready": 16}, "instances": 32, "ready": 32,
       "slots": [
         {"index": 3, "state": "ready", "pid": 48390, "generation": 2, "uptime_s": 610,
          "restarts": 1, "last_exit": "signal 11 (SIGSEGV, core dumped)",
          "vars": {"port": 29003, "id": 4}, "status": null, "metrics": {},
          "resources": {"cpu_ms": 5120, "rss_bytes": 11653120}}
       ]}
    ]}
  ],
  "tools": [ ... ],
  "objects": [
    {"logical": "output_q", "kind": "queue", "physical": "output_q_48121",
     "ownership": "owned", "count": 12, "idle_ms": 3000, "head_age_ms": 40},
    {"logical": "registry", "kind": "map", "physical": "registry_48121",
     "ownership": "owned", "count": 32, "idle_ms": null, "head_age_ms": null,
     "size_bytes": 16384}
  ],
  "taps": [
    {"id": 2, "kind": "output", "of": "server#3", "phase": "active",
     "queue": "pinout_rt_demo_eu1_48121_2", "dropped": 5}
  ],
  "fanout_drops": [ {"fanout": "board_events", "output": "ev_audit", "dropped": 17} ],
  "held": [ {"id": 3, "group": "agent", "command": "restart worker", "age_s": 120} ]
}
```

`app.state` is `starting`, `running`, `stopping` or `exited`; `degraded` is
a separate flag. A slot's `state` is one of the displayed states of §7.1.
`last_exit` is text: `exit status 3`, `signal 15 (SIGTERM)`, or
`signal 11 (SIGSEGV, core dumped)`: the signal's number, then its name.
A real-time signal, which has no fixed name, is given by number only
(`signal 40`). `metrics` holds what a managed process reported (§10.6) and
nothing else; what pinout measures of a process is in `resources`:
`cpu_ms`, the processor time used, and `rss_bytes`, its resident memory.
Neither counts the process's children, and `resources` is empty without a
process. `messages_dropped` counts the managed messages dropped for coming
too fast (§10.2), and is left out when none were. An object that could not
be sampled has `null` metrics; `size_bytes` is present for maps only
(§12.3). `app.overlay` is the overlay applied (§9 step 6): its path as
the command gave it, the seconds since it was applied, and the groups it
names; it is left out when none is applied. `taps`, `fanout_drops` and
`held` are left out when empty;
`held` lists the commands held for approval, oldest first (§8.8);
`fanout_drops` has one entry per fan-out output that has dropped a copy.
Each entry of `taps` has the tap's `id`, its `kind` (`queue` or
`output`), what it is `of` (the tapped queue, or the selector of an
output tap), its `phase` (`starting`, `active` or `ending`, for both
kinds), the `queue` an observer reads and, for a queue
tap, the `tap_queue`. `dropped` counts what the tap lost because its
observer was not reading fast enough: copies the tee of a queue tap
could not write, or lines an output tap could not add (§12.6). The text
form of the document shows the taps and the three kinds of drop count
(notifications, fan-out copies, tap copies and lines) at its head, after
the overlay, if one is applied.

`describe` adds to each slot its resolved `argv`, `working_dir`, `env` and
current managed `settings`, all with secrets as `"***"`. `env` lists the
variables the configuration sets (the group's `env` and pinout's own
`PINOUT_*`), not the environment the process inherits. It adds object
options, and a `graph` array of `{"from": "reader", "object": "query_q",
"to": "handler", "declared": true}` edges (I-2). Edges inferred from
template use, with direction unknown, have `"declared": false` and no
`from` or `to`.

**Schemas.** `pinout schema status` and `pinout schema describe` print a
JSON Schema (draft 7) of each document, built in the core
(`docschema.rs`), and `pinout schema list` that of `pinout list --json`
(§14.2). Each member is listed with its type, whether it is
always there, its values where they are a fixed set (the states, phases,
object kinds and ownerships above), and a description. Members a schema
does not list are allowed: a later release of format version 1 may add
members, but never removes one or changes its type (X-4). A consumer that
must refuse what it does not know checks `v`. The tests hold every
document pinout writes to a strict form of the same schemas, which
refuses unlisted members, so the schemas cannot fall behind the
documents.

### 12.6 Output taps (I-4)

`tap-output <selector>` creates a run-time queue (SO-5) and copies every
output line of the selected slots onto it, as a vector
`[stage, group, index, pid, "out"|"err", line]`. The tap follows a slot
across restarts. Writes are non-blocking: a line that finds the queue full
is dropped and counted, so reading a process's output never waits for an
observer. The count is logged, at the first drop and at every tenfold,
and shown in status as the tap's `dropped` (§12.5).
The reply carries the tap id and the queue's physical name.
`untap-output <id>` ends the tap and destroys the queue. Taps also end at
shutdown.

### 12.7 Notifications and event hooks (O-7)

- With `[app].notify` naming a queue, pinout adds a vector for each event:
  `["1", event, stage, group, index, pid, detail]`. The leading `"1"` is the
  format version (X-4). Events: `started`, `ready`, `exited`, `backoff`,
  `failed`, `stopped`, `stage-started`, `stage-stopped`, `app-state`,
  `degraded`, `recovered`. Writes are non-blocking. Drops are counted and
  shown in status (O-7a).
  - A field that does not apply (the group of a stage event, the pid of a
    slot without a process) is written as `-`: libshr has no empty field.
  - `app-state` is published when the application becomes `running` and
    when it becomes `stopping`, with the state as detail. `degraded` and
    `recovered` have events of their own; the notification queue does not
    exist yet while starting, nor any more once the application has
    exited.
  - `exited` is published for every exit of a process, whatever follows.
  - The supervisor hands a notification to a writer thread through a
    bounded channel (1024) and never waits for the queue; what does not
    fit in the channel or in the queue is dropped and counted.
- `[[app.on_event]]`: `events = [ … ]`, `command` (shell template),
  `timeout` (`"30s"`). The command may use `${event.name}`,
  `${event.stage}`, `${event.group}`, `${event.index}`, `${event.pid}` and
  `${event.detail}`; in this command `event` is always the event, and hides
  a variable of that name. At most one run per hook at a time; further events for
  a busy hook are counted, and the count is passed as `${event.coalesced}`
  to the next run (O-7b).

---

## 13. Host integration

### 13.1 Limits and environment (H-3)

`[app.limits]`: `core`, `stack`, `nofile`, each a size* or `"unlimited"`.
These are set with `setrlimit` on pinout itself at §6.2 step 4, as soft
limits (the hard limit is raised only if it is below the value asked
for), and children inherit them unless a group sets its own `limits`. `[app.env]` is applied to
pinout's own environment at the same step. Its templates are rendered
against the global scope.

### 13.2 Hooks (H-4)

```toml
[app.hooks]
at_start = ["/opt/demo/bin/dumpstats &", { command = "...", required = true, timeout = "2m" }]
at_ready = ["register-lb ${pinout.host}"]
at_exit  = ["pkill dumpstats"]
```

Entries are strings or tables, run in order through the shell. The default
timeout is 60 s (H-4b). A failure is logged. A `required` at_start hook that
fails aborts startup with exit 2 (H-4a). at_ready hooks run after systemd
`READY=1`. at_exit hooks run before objects are destroyed.

### 13.3 Scheduled jobs (H-5)

```toml
[job.<name>]
interval    = "60s"          # dur*!
working_dir = "..."            # !
command     = "..."            # shell template !
timeout     = "30s"          # default 60s (H-5a)
```

- A per-job timer starts when the application becomes Running. The first
  run is one interval later. Timers are fixed-rate, measured from Running,
  not from the end of the last run.
- A tick that finds the previous run still going is skipped and logged
  (H-5a). A run that times out is killed, together with its process group.
- Output is handled like a process's output (§12.2), with
  `group = "job:<name>"`. A non-zero exit is logged as a warning (H-5b).
- Jobs stop when shutdown begins. A running job is sent SIGTERM, then
  SIGKILL after 5 s.
- `schedule` (P3, H-5c) is an alternative to `interval`; a job has one
  of the two, not both. It is five cron fields, `minute hour
  day-of-month month day-of-week`: each `*`, a value, a range `a-b`, a
  step `*/n`, `a-b/n` or `a/n`, or a comma-separated list of those;
  months and weekdays also take three-letter English names, and Sunday
  is 0 or 7. When both day fields are restricted, a day matching either
  is taken, as in cron. `@hourly`, `@daily` (`@midnight`), `@weekly`,
  `@monthly` and `@yearly` (`@annually`) are shorthands. A schedule that
  does not parse, or never matches a date (`0 0 30 2 *`), is an error
  (`job::schedule`).
- Times are read in the host's local time zone (`TZ`, then
  `/etc/localtime`); without one, in UTC, with a warning at startup. A
  time that the change to summer time skips runs at the change; a time
  the change back repeats runs at its first occurrence. Either way, once.
- A scheduled job runs from when the application becomes Running: the
  first run is the first matching time after that. Each time it is
  armed, the next run is looked for from the wall clock's present time,
  and its timer wakes at least once a minute to read the clock again.
  So a clock that is set or jumps (NTP, a resumed suspend) is followed
  within a minute, and runs it skipped are one run, not one each. Setting
  the clock back can repeat a run, as in cron. The first next run is
  logged at info, ``job `compact`: next run at 2027-03-28 03:00 +02:00``,
  and each later one at debug.

### 13.4 Watches (H-6)

```toml
[watch.<name>]
path   = "/opt/demo/active"     # template
action = "reload server"         # shutdown | restart <selector> | reload [<group>]
settle = "5s"
poll   = "2s"
```

Every `poll`, pinout records `(inode, mtime, size, symlink target)` for the
path. A change arms the watch. If no further change arrives within `settle`,
and one more look at the path at that moment finds none either (the last
poll may have been a while ago), the action is injected as a control command with source `watch:<name>`
(H-6a). The runtime only polls and reports each difference; the settle time
is kept by the core, so it is tested on the virtual clock. Polling rather than inotify is deliberate: it works for symlink
swaps and network filesystems alike.

### 13.5 Daemon mode and pid file (H-7)

`--daemon` performs §6.2 step 3. `[app].pid_file` (template) is written
after daemonizing, and removed at exit (H-7b). Messages printed before
logging is set up still reach the terminal the daemon was started from.

### 13.6 systemd (H-8)

If `NOTIFY_SOCKET` is set: `READY=1` when Running; `STATUS=running`,
`STATUS=degraded: 2 failed (server#3, handler#0)` and so on, on state
changes; `STOPPING=1` when shutdown begins; `WATCHDOG=1` at half of
`WATCHDOG_USEC`, sent from the supervisor loop, so a stuck supervisor stops
petting the watchdog. The messages are datagrams written directly to the
socket; a name in the abstract namespace (`@name`) is supported. Two
example units ship in `examples/systemd/` (H-8a): `app.service` for one
application, and the template unit `app@.service`, installed under a name
of the operator's choosing (`demo@.service`), which runs `pinout run
/etc/pinout/app.toml region=%i`, so that `demo@eu1` and `demo@us2` are
two instances of one application.

### 13.7 Singleton lock (H-1, P3)

`[app.lock]` (`dir`, `name`, §3.3) is taken at startup, after
daemonizing and before the pid file and anything else is created (§15.1
step 4). It relies on `link(2)` and link counts, which NFS keeps exact,
so it works with `dir` on a shared filesystem; `O_EXCL` and `flock` are
not used to hold it.

```
hfile = <dir>/<name>.<host>.<pid>;  lfile = <dir>/<name>.lock
remove a leftover hfile (only a dead pinout with our pid can have left it)
create hfile (O_EXCL), write "<host> <pid>\n", fsync
link(hfile, lfile), result ignored; held <=> stat(hfile).nlink == 2
else if lfile names this host and a pid that is not alive, once (H-1a):
     flock(<dir>/<name>.lock.break); if lfile still says the same:
     warn, unlink lfile and the dead holder's hfile; unlock; try again
else unlink hfile; exit 3, naming the holder's pid and host
release (every exit of run): unlink lfile if it still holds "<host> <pid>"
     and hfile has two links; unlink hfile
```

`link` can report failure on NFS when it succeeded, so the link count
decides. The `flock` makes breaking a stale lock safe when two pinouts of
one host start together after a crash: without it, the second could
remove the lock the first had just taken. `<name>.lock.break` is left in
place. A holder on another host is never broken: its pid cannot be
checked, and the message says to remove the file by hand. A pid that has
been reused by another process counts as alive. pinout's own log notes
`holding the lock <path>`. The lock is not in the manifest, and `clean`
leaves it: the next start of the application on the same host breaks
it.

---

## 14. CLI

### 14.1 Synopsis

```
pinout run      <config> [vars...] [--daemon] [--clean-stale]
pinout check    <config> [vars...] [--run-shell] [--preflight] [--show] [--strict] [--overlay <file>]
pinout ctl      <target> <command> [args...] [--no-wait] [--timeout <dur>]
pinout list     [--json]
pinout clean    <target> [--force]
pinout status   <target> [--json]                                (P2)
pinout describe <target> [--json] [--history]                    (P2)
pinout schema   [config | status | describe | list]              (P2)
pinout map      <target> <object> <op> [args...] [--json] [--no-guard]
                                           [--stdin | --file <path>]   (P2, 11.3)
pinout tee      --from <q> [--to <q>]... [--copy <q>]... [--drain <dur>] [--fence <text>]   (P2, internal)
pinout mcp      <target>                                         (P3)
```

`[vars...]` are variable files and `name=value` pairs, in any order; later
wins (§4.2). `pinout --version` prints pinout's version and the version
of libshr the binary was built against and links (NF-2a): `pinout 0.5.0
(libshr 0.21.6)`. `tee` is hidden
from the command list of `--help`. A pinout built without the `p2` cargo
feature keeps the P2 subcommands in its `--help` and refuses them with a
message.

`<target>` is `<app_id>` or `<app_id>:<pid>`. If an app id matches several
live instances, the command lists them and exits 4 (CLI-1g).

### 14.2 Finding instances (CLI-1c, CLI-1g)

`list` scans `/dev/shm` for `pinout_ctl_*` names (a control queue, or a
manifest whose queue is gone). It splits each into an app id and a pid and
decides whether the owner is alive. If the instance's manifest has a
`start` line (§5.5), the owner is alive exactly when the pid exists and
started at that tick, whatever its executable is called. Without that line,
`/proc/<pid>/exe` must be a pinout binary (the one that asks, or one named
`pinout`) and, when the manifest can be read, the process must have started
at the time in its header. Either way a reused pid is not mistaken for the
owner. It reads uptime from `/proc/<pid>/stat`, and prints id, pid, alive
or dead, and uptime. With `--json` it prints
`{"v": 1, "instances": [{"id": "demo", "pid": 4242, "alive": true,
"uptime_s": 12}]}`; `uptime_s` is null for a dead instance.

Commands that talk to an instance (`ctl`, `status`, `describe`, `map`)
resolve a bare `<app_id>` among the live instances; `clean` resolves it
among the dead ones.

### 14.3 `check` (CLI-2)

Validation runs in this order, collecting errors (CFG-2a):

1. TOML syntax and types, with spans (CFG-2).
2. Names: valid identifiers; unique (CFG-5); no clashes with objects or
   `pinout` (CFG-5a); every non-tool group in exactly one stage (ST-1).
3. Variables: kinds and options; the dependency graph is acyclic (NS-7);
   levels are consistent (NS-7c); built-ins are used only where available
   (NS-6a).
4. Every template renders in the dry-run scope chain (CFG-10).
   Shell-dependent values are unknown unless `--run-shell` (CLI-2a).
5. Numbers in range (CFG-3a); kind-specific options (SO-6d).
6. Paths: working directories exist; executables exist and are executable
   (P-2), for each distinct rendering across startup slots.
7. Objects: imported ones exist; exported ones don't, unless `persist`.
   Owned objects are not checked (their names depend on the pid of a future
   run).
8. Managed and tap prerequisites: `ready.notify` and `liveness` only on
   managed groups; `reads` and `writes` name existing objects.
9. Blackboard (§11): seed entries well-formed; `control.maps` names maps;
   `finish` names
   groups that exist and none with `restart = "always"`; fan-out sources and
   outputs are distinct queues, and no queue feeds two readers (§11.5);
   `read_only` maps are also in `reads`, and not in `writes` or `rw` in
   `control.maps`.
10. Warnings: secrets in `args` or `prefix` (P-11f); `/dev/shm` free space;
   maps with `max_size` used by groups (BB-8); fan-out outputs that groups
   also write. `--strict` makes warnings fail the check.

`--preflight` then runs each startup slot's pre-check and reports the
results (CLI-2b). It is skipped if the config has errors, and a pre-check
that depends on a value not known without running shell variables is
reported as not run. `--show` prints the resolved application, with secrets
redacted (CLI-2c). Exit 0 unless there are errors, or warnings with
`--strict` (CLI-2d).

`--overlay <file>` validates the config with the overlay merged in, as
`reload overlay=<file>` would (§9 step 6); errors in what the overlay
gives are reported at their place in it.

### 14.4 `ctl` (CLI-1b, CLI-1h)

The CLI parses the command first, with the core's own parser; a command
that is not understood is a usage error (exit 64) and is never sent. It
then creates a reply queue (§8.3), sends
`@id=1 @reply=<q> @from=cli:<pid> <command...>`, and waits for `done` (default
timeout 10 min for restart and reload, 30 s otherwise; `--timeout <dur>`
overrides it). It prints the message, and exits 0 if `ok`, 5 if not, 4 if
the target is not found or ambiguous, and 2 if no answer came in time or
the instance exited before the command was done. If the reply has `data`
(`status`, `describe`, `tap`, `tap-output`), it prints that as JSON in
place of the message. With `--no-wait`, it
sends without `@reply` and exits 0 once the command is queued.

`pinout status <target>` and `pinout describe <target>` are `ctl` with the
`status` and `describe` commands: they print the text form of the document,
or the JSON document with `--json`.

---

## 15. Errors, exit codes and robustness

### 15.1 Exit codes (CLI-3)

| Code | Meaning |
|---|---|
| 0 | Success; for `run`, a clean shutdown. |
| 1 | Configuration or validation error; nothing started. |
| 2 | Runtime failure: startup aborted (also by a signal), a critical group failed, `abort`, escalated shutdown, a finish condition met with failures, a failed snapshot, internal error. For `ctl`: no answer in time, or the instance exited first. For `clean`: the instance is alive and `--force` was not given, or something could not be removed. For `pinout map`: the map operation itself failed, including a full map. |
| 3 | Conflict: lock held, or an object to be created already exists. |
| 4 | Target not found or ambiguous. |
| 5 | Control command delivered but refused or failed; for `pinout map`, key missing or present, token mismatch, or access denied. |
| 64 | Usage error, including a control command that `ctl` cannot parse. |

**Validation and code 3.** That a name to be created is already taken is
found by validation, before anything is created (SO-2b). Strictly that is
a validation error, code 1; but scripts want to tell "the config is wrong"
from "another instance holds the name". So: if every error of a validation
is of that one kind (the name of an owned or exported object exists),
`run` exits 3; if the config has any other error as well, it exits 1. A
name that is taken between validation and creation gives 3 through SO-4a
(§5.3).

### 15.2 Panic boundary and cleanup (NF-6, NF-6a, NF-7)

- `main` installs a panic hook that prints a clear message, on stderr and
  in the log. Until §6.2 step 6 (object creation), that is the whole
  story: nothing exists yet to clean up.
- From step 6 on, all work runs in code paths that return `Result`.
  `clippy::unwrap_used`, `expect_used`, `panic`, `indexing_slicing` and
  `arithmetic_side_effects` are denied across the workspace (tests
  excepted). Every task is
  spawned through one wrapper that catches a panic (`catch_unwind`) and
  reports it to the supervisor, which turns it into an orderly abort
  (exit 2).
- If the supervisor itself panics, its state is lost, so an orderly
  shutdown is impossible. `main` then runs an **emergency cleanup** from its
  copy of the manifest (§5.5): SIGKILL to each instance's process group in
  the `proc` lines, destroy the manifest's objects, remove the manifest
  and the pid file, and exit 2. This path needs no supervisor. It is
  tested by injecting a panic into the supervisor of a debug build.
- Cleanup does not rely on `Drop` during unwinding. It's an explicit
  shutdown path (§6.3) that every exit route takes. The only exits that skip
  it are those pinout can't catch, which `clean` covers (NF-7a).

### 15.3 `clean` (CLI-1d, P-15a, NF-7a, NF-7b)

1. Resolve the target to `(app_id, pid)`. A bare `<app_id>` means the
   application's only dead instance. If nothing is found, there is nothing
   to clean: `clean` says so and exits 0, so that cleaning twice, or after
   an interrupted clean, is harmless. `<app_id>:<pid>` is cleaned even if
   nothing of it shows in `list` any more, since processes may still carry
   its marker. If the owner is alive (§14.2), refuse (exit 2) unless
   `--force` is given. **With `--force`, the live pinout is killed first**
   (SIGKILL through a pidfd, after checking again that it is the owner):
   otherwise it would restart what the next step stops.
2. Find surviving processes: the `proc` lines of the manifest (§5.5),
   kept only if `/proc/<pid>/environ` still contains
   `PINOUT_INSTANCE=<app_id>_<pid>` (the pid may have been reused), plus every
   other `/proc/<n>/environ` readable by this user that contains it, to
   catch processes the manifest missed. Send each process group SIGTERM,
   wait 10 s, then SIGKILL, and wait 5 s more.
3. Destroy every object in the manifest that's owned, non-persistent
   exported, or run-time (§5.5); then the control queues; then the manifest.
   Without a manifest, use the fallback of §5.5.
4. Destroy the reply queues (§8.3) of commands to the application `<app_id>`
   whose process no longer exists. This is also done when step 1 finds no
   instance for a bare `<app_id>`.
5. Exit 0, or 2 if a process survived SIGKILL or an object could not be
   removed.

Every step tolerates the thing already being gone. A singleton lock the
dead instance held is not removed here: the next start on the same host
breaks it (§13.7).

`run --clean-stale` (NF-7b) runs this for every dead instance with the same
app id, after validating and before anything is created. Without it, `run`
only warns about them.

---

## 16. Testing (NF-8)

This section summarises the layers as built. The full plan, including
traceability, fuzzing, model conformance, soak and chaos testing, and the
CI pipeline, with what is still planned, is [TESTING.md](TESTING.md).

| Layer | Coverage |
|---|---|
| `shr` | Unit tests on real `/dev/shm`, with a unique name per test and a guard that destroys it: create, open, add, addv, forward, remove, destroy, metrics, head age; map add, put, update, delete, get, scan, change notification; timeouts; error mapping; the `sh_vec_s` layout. |
| config | `crates/pinout-core/tests/`: one test per key and per error class (`config_keys.rs`, `diagnostics.rs`), the example configs (`example.rs`), and the key table held against the validator and against a JSON Schema validator (`schema.rs`). |
| vars | `variables.rs`: shadowing, levels, pinning, counters across groups, `per`, command-line overrides re-deriving dependents, secrets taint. Property tests for templates and expressions (`props.rs`, NF-8b). |
| core | State-machine tests of `pinout-core` with a virtual clock and no processes, through the harness of `pinout_core::testing`: events in, effects and states checked (`lifecycle.rs`, `reload.rs`, `managed.rs`, `tap.rs`, `board.rs`, `observe.rs`). The exit decision of §7.6 is tested over every combination of its inputs (`core_props.rs`). |
| conformance | Each invariant of the three Quint models (`spec/`) is a Rust check over the core, run after every event by the test harness. Traces of the models (`quint run --mbt --out-itf`) are replayed against the core, and the core's state, reduced to the model's variables, must match each step: 120 fixed traces of `lifecycle.qnt`, 124 of `reload.qnt` and 144 of `tap.qnt` are in the repository and run with `cargo test`; `cargo xtask replay --fresh <n>` replays new ones. The models' mutants exist in the core as `cfg(mutant)` switches (19), and `cargo xtask mutants` checks that each is caught, or survives if the model says it is harmless. |
| fuzzing | `fuzz/`: eleven `cargo-fuzz` targets (config, template, expression, control line, core events, manifest, seed file, snapshot, HTTP request, managed line, tee items), run by hand. |
| soak and chaos | `crates/pinout/tests/it/soak.rs`, run by hand with `cargo xtask soak [seconds]`: the quotes example under load with a random operator action several times a second, and the same with instances and tees killed and frozen while the board example runs beside it. Results of the 300 s runs are in TESTING.md §10.2 and §10.3. |
| runtime | Unit tests in the binary's modules against real processes, pipes and `/dev/shm`, and integration tests in `crates/pinout/tests/` that run the real binary with `pinout-testproc`, a helper that plays every kind of component, driven by flags (crash, exit code, hang, ignore SIGTERM, become ready late, flood output, send a control command, produce, relay and consume queue items, speak the managed protocol). The helper is built on first use. |
| scenarios (NF-8a) | `crates/pinout/tests/it/`: stage order on startup and shutdown; crash restart, backoff, give-up; critical and `min_ready` shutdown; degraded state; rolling restart batches; stop-step escalation and grace kill; startup abort cleanup; process-group kill of a `sh -c` wrapper; `PR_SET_PDEATHSIG`; `clean` after `kill -9` of pinout; the lost-supervisor path; command merging; reload; maps, seeds, snapshots, fan-out; the example applications end to end; the managed channel; tap and untap under load, ordered and unordered; output taps; tool groups; group control queues. TESTING.md §8.3 has the catalogue. |
| CI (NF-8c) | `cargo xtask ci` is the gate: format, clippy, `cargo doc` with warnings denied, the tests, the fixed-trace replay, the P1-only build and its tests, two stress runs of the integration suite on one CPU, the performance measurements in a release build, the compile check for the static target, and `cargo xtask trace --require P2`. `.github/workflows/ci.yml` runs it on native x86_64 and aarch64 runners with Rust stable and 1.85, and builds and tests a static musl binary on Alpine; all of it passes. |

`cargo xtask trace` prints which requirements have a tagged test
(TESTING.md §3.2): all 152 P1 and all 98 P2 requirements do. A tag that
names no requirement fails it.

---

## 17. Milestones

| # | Content | Exit criterion | Status |
|---|---|---|---|
| M1 | `libshr-sys`, `shr` (queue, map), `ObjectKind` | Queue round-trip on x86_64 and aarch64 CI | Built against libshr 0.21.6; tested in CI on x86_64 and aarch64. No `bindgen` feature; skiplist not bound. |
| M2 | Config model, variables, templates, expressions, `check` | Example config (§3.8) validates, with complete error reports | Built. |
| M3 | Objects, stages, instance lifecycle, checks, stop, restart policy, backoff, criticality, logging, child output | Integration scenarios for stages, restart and stop pass | Built. |
| M4 | Control queue, selectors, scheduler, `ctl`, `list`, `clean`, signals, `/health`, jobs, hooks, daemon | **All P1 requirements met** — first usable version | Built; every P1 requirement has a tagged test. |
| M5 | Replies, `status`, `describe`, maps, reload, scale, notifications, event hooks, journald, systemd, pid file, watches, secrets from files; map seeding and snapshots, `pinout map` with its access guard, `max_runtime`, `max_instances`, finish condition, fan-out, eviction warning | P2 core | Built. |
| M6 | Managed protocol, settings, taps, tee, output taps, tool groups, group control queues | **All P2 requirements met** — 1.0 | Built; the core is checked against `spec/tap.qnt`, and every P2 requirement has a tagged test. The managed channel, tap and untap under load (ordered and unordered), output taps, tool groups and group control queues are tested end to end; the soak and chaos suites have been run for 300 s each. CI passes on x86_64 and aarch64, and a static musl binary is built and tested on x86_64. The guide has no generated config reference (NF-9). |
| M7 | Overlays, approval, MCP (map tools may come first), calendar schedules, lock, affinity, read-only maps | P3 as needed | The lock (§13.7), calendar schedules (§13.3), read-only maps (§11.8), held commands (§8.8), the MCP tools (§11.7) and the built-in ready checks (§7.3) are built. |

The detailed status of every work package, and the list of known
deviations and open items, is in [PLAN.md](PLAN.md).

---

## 18. Open questions

1. ~~Untap needs `hold`~~ — resolved: ordered untap uses `hold`; an
   `unordered` option skips it for tolerant consumers (MP-9c, §10.7).
2. **Tee latency.** While tapped, every item takes one extra queue hop
   through the tee. Is that acceptable for latency-sensitive queues, or
   should tap be refused on queues marked latency-critical? Still open; no
   measurement has been made yet.
3. ~~Envelope syntax~~ — resolved: the `@id=`, `@reply=` and `@from=`
   prefixes (§8.2) stay. No command starts with `@`.
4. ~~Manifest file in `/dev/shm`~~ — resolved: it stays a text file
   (§5.5), which `clean` and the emergency cleanup can read without
   libshr. It is not a public interface (X-1).
5. ~~Head-item peek and age in libshr~~ — resolved: libshr 0.20.0 provides
   the head peek, with the time the head item was added (§1.4, §12.3).
6. **Skiplist options** (SO-6c). libshr 0.20.0 has the skiplist; pinout
   does not bind it yet, and its options are still to be defined.
7. ~~1.0 depends on a libshr key scan~~ — resolved: libshr 0.20.0 provides
   the map key scan and the other REQUIREMENTS §2.12 dependencies (change
   notification, fail-when-full, read-only open).
8. ~~Board value encoding~~ — resolved: seeds accept TOML tables and
   mixed arrays and store them as compact JSON text with sorted keys.
   Snapshots write values back exactly as stored (§11.1, §11.2).
9. ~~`pinout map` bypasses allow-lists~~ — resolved: inside the application,
   the CLI applies the caller's group map access as a guard (§11.3, BB-3a).
10. **A killed tee loses the item in its hand** (§10.8). A tee that ends on
    SIGTERM loses nothing, but SIGKILL or a crash between taking an item
    off the tap queue and adding it to the original loses that one item.
    MP-9 asks for no loss. Closing the gap needs a non-destructive peek
    and a remove-by-id in the tee, which libshr's head peek may allow.
11. **Idle time by bisection** (§12.3). A getter in libshr for a queue's
    last-add time would replace about 32 calls per sample by one and give
    better than one-second resolution.
12. ~~Status of P3 keys that are accepted and do nothing~~ — resolved:
    every key of the format now has its effect. While some did not, the
    validator warned for each (`config::not_implemented`).
13. **A map's size** (§12.3). pinout reports the extent of the map's
    shared memory, since libshr has no call for a map's size or the bytes
    in use. A getter in libshr would let status show how full a
    size-limited map is.
