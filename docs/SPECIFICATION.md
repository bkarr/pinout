# pinout — Specification

Status: Draft 2 · 2026-12-12
Implementation design: [DESIGN.md](DESIGN.md).
Requirements: [REQUIREMENTS.md](REQUIREMENTS.md). IDs such as `P-8` or
`MP-9` refer to it, and every section below names the requirements it
implements.

This document says *how* pinout meets its requirements: the configuration
layout, the variable model, the lifecycles of the application, its objects
and its process instances, the control and managed-process protocols, and
the Rust architecture. Where it fixes a detail the requirements leave open,
it says so; the choices still open are listed in §18.

---

## 1. Architecture

### 1.1 Cargo workspace

```
pinout/
├── Cargo.toml                  # workspace; rust-version declared (NF-2);
│                               #   license = "MIT OR Apache-2.0"
├── crates/
│   ├── libshr-sys/             # raw FFI to libshr; build.rs links it statically (NF-2a)
│   ├── shr/                    # safe wrapper: Queue, Map, (Skiplist), ObjectKind, kind registry
│   ├── pinout-core/            # pure core: no I/O, no clock, no tokio
│   │   └── src/
│   │       ├── raw/, validate/, model/, diag.rs, schema.rs   # config (§3)
│   │       ├── vars/           # scopes, levels, templates, expressions, secrets (§4)
│   │       ├── objects.rs      # object table, naming (§5)
│   │       ├── app.rs, stage.rs, slot.rs, critical.rs        # lifecycles (§6, §7)
│   │       ├── control/        # command parsing, selectors, scheduler (§8)
│   │       ├── reload/         # diff and reload state machine (§9)
│   │       ├── managed/        # protocol, settings, tap state machine (§10)
│   │       ├── board/          # seed conversion, access guard, finish (§11)
│   │       └── status.rs       # status and describe documents (§12.5)
│   └── pinout/                 # the binary: runtime, OS calls, I/O, CLI
│       └── src/
│           ├── main.rs, cli/   # CLI (clap) → subcommands (§14)
│           ├── supervisor.rs   # the event loop around the core (§1.3)
│           ├── exec/           # performs the core's effects; task spawn wrapper
│           ├── os/             # spawn, pre_exec, pidfd, signals, limits (the unsafe OS calls)
│           ├── task/           # start, stop and exit-watcher tasks (§7)
│           ├── control/        # control queue readers, reply writer (§8)
│           ├── managed/        # managed channel task (§10)
│           ├── tee.rs          # `pinout tee` (§10.8)
│           ├── board/          # snapshots, `pinout map`, fan-out (§11)
│           ├── observe/        # logging, child output, HTTP, notifications, sampling (§12)
│           ├── host/           # limits, hooks, jobs, watch, daemon, systemd, lock (§13)
│           └── clean.rs, emergency.rs   # list/clean, emergency cleanup (§15)
├── xtask/                      # schema/reference generation, Quint trace replay
└── tests/                      # integration tests + the `pinout-testproc` helper (§16)
```

`pinout-core` holds every decision pinout makes, as a synchronous state
machine: it takes an event and the current time, updates its state, and
returns a list of effects for the runtime to perform. It doesn't depend on
`tokio`, `rustix` or `std::process`, and doesn't read the clock. Keeping it
a separate crate is what lets the compiler enforce that, and it is what
lets the Quint models' traces be replayed against the code (§16). The
details are in [DESIGN.md](DESIGN.md).

### 1.2 Main dependencies

| Need | Crate |
|---|---|
| CLI | `clap` (derive) |
| Config | `serde`, `toml` + `serde_spanned` (CFG-2 line and column), `serde_json` (JSON variable files, status), `schemars` (CFG-8) |
| Diagnostics | `miette` (source-annotated config errors) |
| Async runtime | `tokio` (rt-multi-thread, signal, time, net, sync, io-util; not `process`, §1.3), `tokio-util` (line codec, `DelayQueue`) |
| OS calls | `rustix` (pidfd, waitid, prlimit, setpriority, setpgid, prctl, socketpair, statvfs), `libc` (freeing libshr buffers) |
| Hashing | `blake3` (group fingerprints, §9) |
| Shell words | `shell-words` (P-1) |
| Logging | `tracing`, `tracing-subscriber`, `syslog`, `file-rotate`, `tracing-journald` (P2) |
| systemd | `sd-notify` (P2) |
| Errors | `thiserror` in libraries, `anyhow` only at the CLI edge |
| Tests | `assert_cmd`, `tempfile`, `proptest`, `insta` |

### 1.3 Concurrency model

pinout is built around one **supervisor actor**: a tokio task that owns all
mutable state (application state, groups, instances, variables, objects,
pending commands). Everything else sends it messages over a bounded
`mpsc` channel and never touches that state directly.

```
 control queue(s) ──► reader thread ──┐
 signals (tokio) ─────────────────────┤
 instance tasks (exit, ready, IO) ────┤        ┌──────────────────────────┐
 managed channels ────────────────────┼──Msg──►│     Supervisor actor     │
 jobs / watches / hook results ───────┤        │  app + instance state    │
 HTTP (status/describe queries) ──────┘        │  command scheduler (§8.6)│
                                               └────────────┬─────────────┘
                                                            │ spawns
                                     lifecycle tasks: start / stop / restart
                                     per instance; each reports back by Msg
```

- **The supervisor never blocks.** Starting, stopping, checks, shell
  commands and object operations that may wait all run in spawned tasks
  that report back. A 90-second stop of one group doesn't delay anything
  else (C-3).
- **libshr waits block a thread**, so each control queue has a dedicated OS
  thread that loops on a timed remove of at most 250 ms, checks a shutdown
  flag, and forwards items with `blocking_send` (NF-4).
- **Child exit** is detected with a pidfd registered in tokio's reactor:
  readable means exited (S-1, NF-3). The exit task then reaps the child
  with `waitid(P_PIDFD)`, exactly once.
- **Children are spawned with `std::process` and pidfds, never
  `tokio::process`.** tokio reaps its children itself from a SIGCHLD
  handler, so pinout couldn't guarantee that a process-group leader stays
  unreaped until its exit has been seen, and that guarantee is what keeps
  group signals safe from pgid reuse (§7.5, P-10a). `std::process::Child`
  doesn't reap on drop, so the exit task alone decides when to reap. Shell
  commands (checks, steps, hooks, jobs) are spawned the same way.
- **Generations.** Each launch of an instance has a generation number. Any
  message that carries a stale generation is ignored, so late events from a
  previous process of the same instance cannot affect the current one.
- **Signals** become messages from `tokio::signal::unix` streams. Nothing
  else runs in signal context (C-6c).

### 1.4 libshr bindings and the object-kind trait (G5, SO-1b)

`libshr-sys` declares the C API from `shared.h`, `shared_q.h` and
`shared_map.h` by hand (they are small and stable; `bindgen` is a feature
for regeneration). `build.rs` locates libshr through `LIBSHR_DIR`, links
`libshr.a` statically by default, and links `atomic` and `rt`. It records
the libshr version it was built against, which `pinout --version` prints.

`shr` wraps it safely. Every kind implements one trait, which is the whole
of what a new kind must provide (SO-1b):

```rust
pub trait ObjectKind: 'static {
    const KIND: &'static str;                     // "queue", "map", "skiplist"
    type Options: DeserializeOwned + JsonSchema + Clone + PartialEq;   // SO-6

    fn validate(opts: &Self::Options) -> Vec<OptionError>;   // ranges (SO-6d)
    fn create(name: &str, opts: &Self::Options) -> Result<()>;
    fn exists(name: &str) -> bool;                 // kind-specific validity check
    fn destroy(name: &str) -> Result<()>;
    fn metrics(name: &str) -> Result<Metrics>;     // I-3; opened read-only
}
```

A trait with an associated const and type can't be used as `dyn`, but
pinout chooses a kind by name at run time. So `shr` also has an
object-safe twin, `DynKind`, implemented for every `ObjectKind` by a
blanket impl. It parses options from TOML into a type-erased
`Box<dyn AnyOptions>` (comparable with `dyn_eq`, which the reload diff uses,
C-7d) and provides each kind's options schema. The kinds are listed in one
static registry:

```rust
pub static KINDS: &[&dyn DynKind] = &[&Erased::<QueueKind>::NEW, &Erased::<MapKind>::NEW,
                                      #[cfg(feature = "skiplist")] &Erased::<SkiplistKind>::NEW];
```

A new kind is one `ObjectKind` impl and one line in `KINDS`. The config
schema (CFG-8) is generated from the registry, so the new kind appears in
`pinout schema` without further work.

The concrete types used by pinout's own features:

```rust
pub struct Queue { /* *mut shr_q_s */ }       // Send, !Sync: one handle per thread
impl Queue {
    pub fn create(name: &str, max_depth: u32, mode: Mode) -> Result<Self>;
    pub fn open(name: &str, mode: Mode) -> Result<Self>;
    pub fn add(&self, data: &[u8]) -> Result<()>;                  // non-blocking
    pub fn addv(&self, fields: &[(Type, &[u8])], repr: Type) -> Result<()>;  // vector item
    pub fn addv_timeout(&self, fields: &[(Type, &[u8])], repr: Type, t: Duration) -> Result<bool>;
    pub fn remove_timeout<'b>(&self, buf: &'b mut RecvBuf, t: Duration)
        -> Result<Option<ItemRef<'b>>>;
    pub fn count(&self) -> i64;
    pub fn destroy(self) -> Result<()>;
    // SO-6a setters: set_discard, set_limit_lifo, set_target_delay, set_level, set_time_limit
}
pub struct Map { /* *mut shr_map_s */ }       // Send, !Sync
impl Map {
    pub fn create(name: &str, max_size: usize) -> Result<Self>;
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<()>;
    pub fn remove(&self, key: &[u8]) -> Result<()>;
    pub fn count(&self) -> i64;
    pub fn destroy(self) -> Result<()>;
}
pub struct RecvBuf { /* malloc'd by libshr, grown with realloc, freed on drop */ }
pub struct ItemRef<'b> { pub ty: Type, pub fields: Fields<'b>, pub timestamp: Option<SystemTime> }
pub struct Item { pub ty: Type, pub fields: Vec<Vec<u8>>, pub timestamp: Option<SystemTime> }
```

- **Buffers are separate from handles.** libshr's remove and map calls
  take a caller-owned buffer, which libshr allocates and grows with
  `malloc`/`realloc`. `RecvBuf` owns that buffer and frees it with
  `libc::free`. A removed item is an `ItemRef` that borrows the buffer, so
  the tee (§10.8) can pass it straight to `addv` with no heap copy.
  `ItemRef::to_owned` gives an `Item` when one must be kept.
- **One handle per thread.** Handles are `Send`, but not `Sync`. libshr's
  own stress harnesses open one handle per thread, and pinout does the
  same. Each thread or task that writes a queue owns its own handle: the
  reply writer, the notifier, each start task's on-ready actions, and each
  tee.
- **Closing is not destroying.** Dropping a handle closes it. Destroying an
  object is always an explicit call, so cleanup never depends on `Drop`
  during unwinding (§15.2).
- **`sh_vec_s` differs by architecture**: on x86_64 it has a leading
  32-bit pad. The binding declares the pad under
  `cfg(target_arch = "x86_64")`, and a test checks the layout on each
  target (NF-8c).
- **Optional libshr features** (head peek, key scan, change notification,
  fail-when-full, read-only open) are detected by `build.rs` with a link
  test, and exposed as `cfg`s. A P2 build fails at compile time with a
  clear message if a feature it needs is missing.
- An empty timed remove maps to `Ok(None)`. Every other non-OK status
  becomes `Error { op, status, explain }`, with the text of `shr_explain`.
- pinout's own messages (on-ready, notifications, output taps) are written
  as vectors of `SH_UTF8_T` fields. The tee (§10.8) copies items with their
  original type and vector layout unchanged.
- The libshr **dependency** for I-3 (head peek and head-item age) appears
  here as `Queue::head_age()`. It is compiled only when libshr provides it
  (a cargo feature); otherwise the metric is reported as absent.

### 1.5 Existence checks across kinds

All kinds share one namespace: files in `/dev/shm`. So the check that a name
is free (SO-2b) is **kind-agnostic**: the file must not exist at all.
`ObjectKind::exists` is only used to confirm that an imported object exists
*and* is of the declared kind (SO-2).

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

- TOML 1.0. Unknown keys are errors (`deny_unknown_fields`), and every
  value keeps its span, so errors read
  `app.toml:42:7: process.writer.instances: expected integer` (CFG-2).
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

[app]                      # identity and app-wide settings      (§3.3)
[app.logging]              #                                     (§12.1)
[app.health]               # HTTP endpoint                       (§12.4)
[app.limits]               # pinout's own rlimits                (§13.1)
[app.env]                  # env vars for pinout and children    (§13.1)
[app.hooks]                # at_start / at_ready / at_exit       (§13.2)
[app.supervise]            # defaults for every group            (§3.7)
[app.control]              # control queue depth, parallelism    (§8)
[app.lock]                 # singleton lock, P3                  (§13.7)
[[app.on_event]]           # event hooks                         (§12.7)

[vars]                     # global variables                    (§4)
[objects.<name>]           # shared objects                      (§5)
[[stage]]                  # ordered stages                      (§3.5)
[process.<name>]           # process groups                      (§3.6)
[job.<name>]               # scheduled jobs                      (§13.3)
[watch.<name>]             # change watches                      (§13.4)
[fanout.<name>]            # queue fan-out                       (§11.5)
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
| `finish` | `{ groups = [string], when = "all-exited" }` | Shut down when these groups have finished (BB-5, §11.4). |

`[app.control]`:

| Key | Default | Notes |
|---|---|---|
| `depth` | 1024 | Control queue depth (SO-3b). |
| `parallel` | 64 | Instances started or stopped at once (ST-4). |
| `stage_stop_timeout` | `"10m"` | Ceiling for one stage's shutdown (§6.3). |
| `sample_interval` | `"10s"` | Object metric sampling (I-3). |

### 3.4 `[objects.<name>]`

`<name>` is the logical name, which is also a global variable (NS-5).

| Key | Type | Default | Notes |
|---|---|---|---|
| `kind` | `queue \| map \| skiplist` | `queue` | |
| `ownership` | `owned \| exported \| imported` | `owned` | SO-2 |
| `name` | string | owned: `"<name>_${pinout.pid}"`; exported: `"<name>"`; imported: required | Physical name template (SO-2a). |
| `persist` | bool | false | exported only (SO-2b) |
| `max_depth` | int* | 0 | queue (SO-6) |
| `discard`, `limit_lifo` | bool | false | queue, P2 (SO-6a) |
| `target_delay`, `time_limit` | dur* | — | queue, P2 |
| `level` | int* | — | queue, P2 |
| `max_size` | size* | 0 | map, P2 (SO-6b) |
| `seed`, `seed_file` | table / string | — | map, P2 (BB-1, §11.1) |
| `snapshot` | string | — | map, P2 (BB-2, §11.2) |
| `when_full` | `evict \| fail` | `evict` | map, P2 (BB-8, §11.6) |

A key that doesn't apply to the object's kind is a validation error (SO-6d).

### 3.5 `[[stage]]`

```toml
[[stage]]
name   = "sinks"                 # string!, unique (CFG-5)
groups = ["perf_log", "valve"]   # [string]!, each a [process.<name>]
vars   = { log_dir = "/var/log/demo/sinks" }   # P2, stage scope (NS-1b)
```

Every non-tool group must appear in exactly one stage's `groups`. A tool
group must appear in none (ST-1, I-5).

### 3.6 `[process.<name>]`

| Key | Type | Default | Req. |
|---|---|---|---|
| `instances` | int* | required | P-1, P-1b |
| `working_dir` | string | required | P-1 (`~` expanded) |
| `exec` | string | required | P-1, P-2 |
| `args`, `prefix` | string | `""` | P-1 |
| `shell` | bool | false | P-1a |
| `env` | table of templates | {} | P-11 |
| `inherit_env` | `"all" \| "none" \| [string]` | `"all"` | P-11a |
| `allow_secret_args` | bool | false | P-11f |
| `nice` | int* | — | P-12 |
| `limits` | `{ stack, core, nofile }` (size* / int*) | — | P-12 |
| `stdin` | `"pipe" \| "null"` | `"pipe"` | P-13 |
| `signal_group` | bool | true | P-14 |
| `death_signal` | signal name | — | P-15 |
| `restart` | `"always" \| "on-failure" \| "never"` | `"always"` | S-2 |
| `critical` | bool or `{ min_ready = int* }` | false | S-5, S-5a |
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
| `settings` | table of templates | {} | MP-3 |
| `vars` | table | {} | group scope (§4) |

Sub-tables:

```toml
[process.<name>.pre_check]        # P-5
command     = "…"                 # shell template, !
expect_exit = 0
retries     = 0                   # P2 (P-5b): extra attempts
interval    = "2s"
timeout     = "30s"

[process.<name>.ready]            # P-6, MP-5
command     = "…"                 # shell ready-check; optional if notify = true
expect_exit = 0
retries     = 20
interval    = "5s"
timeout     = "30s"               # per attempt (P-6b)
notify      = false               # managed only: wait for `ready` message (MP-5)
notify_timeout = "60s"

[[process.<name>.on_ready]]       # P-7, P-7a, P-7d
queue    = "${token_q}"           # either queue + fields …
fields   = ["${port}", "server${id}"]
required = false
# map = "${registry}", key = "server${id}", value = "${pinout.host}:${port}"   (P2)

[[process.<name>.on_stop]]        # P-7b (P2): same kinds, plus
# map = "${registry}", remove = "server${id}"

[process.<name>.restart_seq]      # P-9 (P2)
steps = [ … ]                     # Step list; default = stop
batch = "${limit}"                # int*, default = all instances (P-9a, P-9b)

[process.<name>.supervise]        # overrides [app.supervise] (§3.7)

[process.<name>.liveness]         # MP-8 (P2), managed only
interval = "10s"
timeout  = "5s"
```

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

### 3.7 `[app.supervise]` and `[process.<name>.supervise]`

| Key | Default | Req. |
|---|---|---|
| `backoff_initial` | `"1s"` | S-4 |
| `backoff_max` | `"60s"` | S-4 |
| `backoff_reset` | `"5m"` | S-4 |
| `give_up_after` | 5 | S-4a; 0 = never |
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
instance scope   overrides from `start … k=v` (P-16), built-ins pinout.instance, pinout.instance_pid
  └─ group scope    [process.X.vars], built-in pinout.group
       └─ stage scope   [[stage]].vars, built-in pinout.stage         (tool groups: no stage scope)
            └─ global scope  merged [vars] + variable files + command line (§4.2),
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

### 4.3 Kinds, levels and the dependency graph

| Kind | Form | Stateful | Default level |
|---|---|---|---|
| literal | any TOML value; strings are templates | no | from deps |
| shell | `{ shell = "…", type = "string" \| "integer" \| "lines", timeout = "30s" }` | no | from deps |
| counter | `{ counter = { start = int*, step = int* = 1 } }` | yes | `instance` |
| cycle | `{ cycle = [ … ] \| "${list}" }` | yes | `instance` |
| map | `{ map = "${key}", pairs = { … } \| "${table}", default = … }` | no | from deps |
| expr | `{ expr = "…" }` | no | from deps |
| file (P2) | `{ file = "path template" }` | no | from deps |

Any entry may add `per = "instance" | "group" | "stage" | "global"`
(NS-7c) and `secret = true` (P-11d). A table literal that has one of the
kind keys as its only key must be written `{ literal = { … } }`.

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
    D ← innermost scope from S outward that defines `name`
    L ← level(name as defined in D)
    T ← the scope at level L on the path from S to D   (T = D if L is D's own level)
    if T.pins has (D, name): return it
    v ← evaluate(definition, in context T)   # refs resolved via resolve(·, T)
    T.pins[(D, name)] ← v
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
  Instance values are evaluated when the slot is created.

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

- Every rendered physical name must be a valid libshr name and must not
  start with a reserved prefix (`pinout_`).
- owned and exported: the file must not exist (SO-2b), except for a
  `persist` export, which must, if it exists, be of the declared kind.
- imported: must exist and be of the declared kind (SO-2).
- Options must match the kind (SO-6d), and must resolve to values in range.

### 5.3 Creation and destruction (SO-3, SO-4)

```
create order:   control queue → group control queues → objects in config order
                (owned and exported; imported only opened and checked)
destroy order:  exact reverse; control queue last
```

- If creating any object fails, everything already created is destroyed,
  and pinout exits with code 3 if the name existed, or 2 otherwise (SO-4a).
- Each destroy is attempted independently, and failures are logged
  (SO-4b).
- A `persist` export is never destroyed. Imported objects are never
  destroyed.
- Before creating anything: `statvfs("/dev/shm")`, and a test create and
  unlink of a scratch file, give a clear error if `/dev/shm` isn't writable
  (SO-7). Free space below `[app].shm_warn_free` (default `"256MiB"`) gives
  a warning (SO-7a).

### 5.4 Run-time objects (SO-5)

Created only by pinout's own features (taps, output taps, §10.7 and
§12.6). Each has an owner, the tap that created it, and is destroyed when
that tap ends or at shutdown, whichever comes first. Each is added to the
manifest (§5.5) before it is created, and removed from it after it is
destroyed.

### 5.5 Manifest (supports CLI-1d, NF-7a)

pinout keeps a text file `/dev/shm/pinout_ctl_<app_id>_<pid>.manifest`, one
line per created object (`<kind> <physical name> <ownership> <logical name>`),
one line per group and map it may access (`access <group> <map> r|rw`,
§11.3), and one line per live process instance
(`proc <group> <index> <pid>`), plus a header line with the application id,
pinout's pid and start time. It is written atomically (write to a temporary
file, then rename) whenever the set of objects changes, and when an
instance is spawned or reaped. Process changes are coalesced, so the
manifest is rewritten for them at most once per 100 ms.

`pinout map` uses it to find a map's physical name (§11.3). `clean` uses
it to know exactly what to destroy, including objects with
custom names, which a pid-suffix scan would miss. Its `proc` lines tell
`clean` which process groups to stop (§15.3), and they let pinout's
emergency cleanup (§15.2) stop every instance without the supervisor. If the
manifest is missing, `clean` falls back to the control queue plus every
`/dev/shm` name ending in `_<pid>`, and says so.

---

## 6. Application lifecycle

### 6.1 State machine

```
Init ─► Validating ─► Creating ─► Starting(stage i) ─► Running ◄──► Degraded
  │          │            │            │                  │            │
  ▼          ▼            ▼            ▼                  ▼            ▼
 exit 64   exit 1      exit 2/3    Aborting ──────────► Stopping(stage i, reverse) ─► Destroying ─► exit
                                  (signal, failure)
```

`Degraded` is `Running` with at least one failed instance in a non-critical
group (S-5b). It returns to `Running` when no instance is failed any more.

### 6.2 Startup sequence

1. **Init.** Parse the CLI. Panics are permitted from here to step 5
   (NF-6a).
2. **Validate.** Load the config and build the global scope (§4.2). Build
   stage and group scopes, evaluating shell variables and so on. Run every
   validation of §14.3 except the side-effect-free-only ones that `check`
   skips. Collect all semantic errors (CFG-2a), print them, exit 1.
   Validation runs **single-threaded, before the async runtime exists**:
   shell variables are run with blocking waits, which is safe because
   nothing else is running yet.
3. **Daemonize**, if `--daemon` (H-7a): double fork, `setsid`, `chdir /`,
   stdio to `/dev/null`. Then write the pid file if configured (H-7b).
   This happens before the runtime starts because forking a
   multi-threaded process is unsafe: only the forking thread survives in
   the child.
4. **Host setup.** Take the singleton lock if configured (H-1, exit 3 if
   held). Apply `[app.limits]` and `[app.env]` to pinout itself (H-3), still
   single-threaded, since changing the environment is unsound once other
   threads may read it (`std::env::set_var` is `unsafe` in edition 2024).
   Only then build the tokio runtime. Set up logging (§12.1). Start the HTTP
   endpoint, which reports `starting`.
5. **at_start hooks** (H-4). A required hook that fails gives exit 2.
6. **Create objects** (§5.3). From this point, panics are forbidden, and
   every error leads to an orderly abort (NF-6, NF-6a). Seed maps (§11.1),
   then start fan-outs (§11.5).
7. **Start control readers.** Commands other than `shutdown`, `abort`,
   `status` and `describe` are rejected while starting.
8. **Stages, in order** (ST-2): for stage *i*, create the slots of every
   group (`instances` of them), and start them all concurrently, within the
   parallelism limit (`[app.control].parallel`, default 64, ST-4). The
   stage is started when every slot is *ready*. Any failed start → **Aborting**
   (S-6). A stage whose groups all have 0 instances is started at once.
9. **Running.** Send systemd `READY=1` (H-8), run the at_ready hooks, start
   jobs (first run one interval later, H-5) and watches, and set the HTTP
   endpoint to report healthy.

### 6.3 Shutdown and abort

**Orderly shutdown** (`shutdown`, `abort`, first SIGTERM or SIGINT, a
critical failure, or a fatal internal error):

1. Enter `Stopping`. Notify systemd `STOPPING=1`. Drop pending commands
   (C-3c). Stop jobs and watches, and end taps (untap, §10.7).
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
5. Write map snapshots (§11.2).
6. Destroy the objects (§5.3). Remove the manifest, the lock and the pid file.
7. Exit 0 for `shutdown`, signals and a finish condition met without
   failures; 2 for `abort`, a critical failure, a finish condition with
   failures, a failed snapshot, or an internal error (CLI-3).

**Abort during startup** (S-6, C-6): the same as above, but step 2 covers
only the stages started so far, including the one in progress.

**Escalation** (C-6a): a second SIGTERM or SIGINT while `Stopping` sends
SIGKILL to the process group of every remaining instance, skips at_exit,
destroys the objects, releases the lock, and exits 2.

**Ceiling.** If one stage takes longer than `[app.control].stage_stop_timeout`
(default `"10m"`) to stop, pinout sends SIGKILL to the rest of that stage
and carries on.

---

## 7. Process instances

### 7.1 Instance state machine

```
             ┌──────────── start / restart (command or policy) ─────────────┐
             ▼                                                               │
  Idle ─► PreCheck ─► Launch ─► Starting ─► OnReady ─► Ready ──exit──► Exited ─┤ policy: restart → Backoff ─► PreCheck
             │fail      │fail     │fail/exit    │required fail  │stop          │ policy: none    → (stays Exited)
             └──────────┴─────────┴─────────────┴───► StartFailed            ▼
                                                        │                 Stopping ─► Stopped
                                    count as restart (S-4c) → Backoff, or Failed (give up)
```

Displayed states (O-5): `starting` (PreCheck, Launch, Starting, OnReady),
`ready`, `backoff`, `stopping`, `stopped`, `exited`, `failed`.

### 7.2 Launch (P-1, P-1a, P-11 to P-15a, MP-1)

1. **argv.** `shell_words::split(prefix) ++ [exec] ++ shell_words::split(args)`.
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
5. **Managed channel.** `socketpair(AF_UNIX, SOCK_STREAM)`. The child's end is
   moved to fd 3 with close-on-exec cleared (MP-1).
6. **`pre_exec`** in the child, before exec: `setpgid(0, 0)` (P-14); reset
   the signal mask and dispositions; `setpriority` (P-12); `setrlimit` for
   stack, core and nofile (P-12); `prctl(PR_SET_PDEATHSIG)` if
   `death_signal` (P-15), followed by a check that the parent is still
   pinout (to close the race where pinout dies first).
7. **After spawn.** `pidfd_open(pid)`. Register the exit watcher. Bind
   `pinout.instance_pid`. Start the output readers (§12.2) and, for a
   managed group, the channel task (§10).

P-10c: a slot is never launched while a previous generation of it is
still alive. The exit watcher must have reported before Launch begins.

### 7.3 Checks and readiness (P-5, P-6, MP-5)

- **PreCheck**: run `pre_check.command`, with `timeout`. Success means
  exit status == `expect_exit`. It runs before every launch (P-5a). With
  `retries`, the attempts are spaced `interval` apart (P-5b).
- **Starting**, as soon as the process is launched:
  - with a `ready.command`: attempt 1 immediately, then up to `retries`
    more, `interval` apart, each with its `timeout` (P-6, P-6b);
  - with `ready.notify` (managed): wait for the `ready` message within
    `notify_timeout` (MP-5). With both configured, both must succeed;
  - with neither: the process must stay alive for `settle` (P-6c).
  - If the process exits during Starting, the start fails at once (P-6a).
- **OnReady**: run the on-ready actions in order (P-7). A non-required
  failure is logged (P-7c). A required failure means StartFailed (P-7d).
  Queue writes use non-blocking `add`, so a full queue is a failure, not a
  wait.

### 7.4 Actions (P-7, P-7a, P-7b)

| Kind | Config | Effect |
|---|---|---|
| queue message | `queue`, `fields` | `addv` of the rendered fields, each `SH_UTF8_T`. |
| map put (P2) | `map`, `key`, `value` | `put`. |
| map remove (P2, on-stop only) | `map`, `remove` | `remove`. |

On-stop actions run once the process has exited, for any reason, and
before any restart or backoff (P-7b).

### 7.5 Stop algorithm (P-8, P-9, P-10, P-14, MP-7)

```
stop(slot, steps):
    for step in steps:
        if exited: break
        if step.wait > 0 and wait_exit(step.wait): break
        run step:
            terminate/kill/signal → pidfd_send_signal to the pid, or, if signal_group,
                                    kill(-pgid, sig), because the group leader's pgid
                                    stays valid until pinout reaps the leader
            shell                 → run with timeout (P-8d)
            queue                 → add(step.command) to step.queue
            request               → send "stop" on the managed channel
        a failed step is logged; continue (P-8c)
    grace = max(2 × max(step.wait), supervise.grace_min)
    if not wait_exit(grace): SIGKILL (group); wait_exit(5 s)
    if still alive: log critical "unkillable"; keep the exit watcher running
                    in the background; report the slot as stopped-detached (P-10b)
```

Process-group signals stay safe from pid reuse because pinout doesn't reap
the leader until its exit has been seen through the pidfd. Until then the
pgid can't be recycled. After the leader is reaped, group signals are no
longer sent (P-10a).

### 7.6 Exit handling, backoff and give-up (S-1 to S-6)

On exit of a slot in Ready or Starting that pinout didn't initiate:

1. Log the exit status, or the signal and whether it dumped core (S-1).
2. Run the on-stop actions.
3. If the application is starting: Aborting (S-6).
4. Otherwise apply `restart`:
   - `never`, or `on-failure` with exit 0: the slot becomes `exited`. If the
     exit was a failure under `never`, the slot is `failed` (S-5).
   - otherwise: record the event in the slot's history. If `give_up_after`
     events fall within `give_up_window`, the slot becomes `failed` (S-4a).
     Otherwise go to Backoff for
     `min(backoff_max, backoff_initial × 2^(k-1))`, where *k* is the number
     of events in the window, then PreCheck.
5. A start failure (StartFailed) at run time is an event of the same kind
   (S-4c). If the process is still running (a failed ready-check or a
   required on-ready action), it is **first stopped with the group's stop
   sequence**. The failure is counted, and Backoff begins, only once the
   exit has been seen, so a relaunch can never overlap it (P-10c).
6. A slot that stays Ready for `backoff_reset` has its history cleared (S-4).
7. A slot stopped because its `max_runtime` expired is handled like an
   unplanned failed exit, from step 2 on (BB-4, §11.4).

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
  batch begins when every slot of this batch is `ready` or `failed`.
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
  instead (I-7, P3).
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
- Lines longer than 4 KiB, invalid UTF-8, or unknown commands are rejected
  and logged with the reason (C-1c). They get a reply if one was asked for.

### 8.3 Replies (CLI-1h, O-5a, I-1)

When `@reply` is given, pinout adds one JSON item to that queue when the
command is **accepted**, and a second when it **completes**:

```json
{"v":1,"id":17,"phase":"accepted"}
{"v":1,"id":17,"phase":"done","ok":true,"message":"restarted server #3, pid 48211 → 48390","data":{…}}
```

`status` and `describe` put their JSON document in `data`. The requester
creates and destroys the reply queue. The CLI uses
`pinout_reply_<app_id>_<cli pid>_<seq>` with depth 16. A reply write that
fails (missing or full queue) is logged and dropped, never retried.

### 8.4 Instance selectors (C-1b)

```
selector  := "*" | group [ qualifier ]
qualifier := pid | "#" index | name "=" value
```

`*` means every group (tool groups excluded). A pid matches the current
generation's pid. `name=value` matches slots whose pinned value of `name`
renders exactly as `value`. A selector that matches nothing is logged and
ignored, and gets a reply of `ok: false` (C-1b).

### 8.5 Command reference

| Command | Pri | Meaning |
|---|---|---|
| `shutdown` | P1 | Orderly shutdown, exit 0 (C-2). |
| `abort [reason…]` | P1 | Orderly shutdown, logged critical, exit 2 (C-2a). |
| `stop <selector>` | P1 | Stop; slots stay stopped (C-2b). |
| `start <selector>` | P1 | Start slots that are stopped, exited or failed (C-2c). |
| `start <group> <count> [name=value…]` | P2 | Create and start `count` new slots with overrides (C-2d, P-16). |
| `restart <selector>` | P1 | Restart with the restart sequence. A whole group goes in batches. Bypasses backoff and clears failed state (C-2e, S-4b). |
| `scale <group> <n>` | P2 | Set the instance count (C-2f, S-9). |
| `reload [<group>]` | P2 | §9 (C-2g). |
| `status` | P2 | Status document (O-5). |
| `describe` | P2 | Describe document (I-1). |
| `loglevel <level> [<group>]` | P2 | Change log level (O-1f). |
| `set <selector> name=value…` | P2 | Managed settings (MP-4). |
| `tap <object> [unordered]` / `untap <object> [unordered]` | P2 | Queue tap (MP-9, MP-9c). |
| `tap-output <selector>` / `untap-output <tap id>` | P2 | Output tap (I-4). |
| `snapshot <object> [path]` | P2 | Write a map snapshot (BB-2, §11.2). |
| `approve <id>` / `deny <id>` | P3 | Held commands (I-7). |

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
- Results of readiness checks and exit notifications carry the generation
  they belong to. A result for an earlier generation is ignored, so a check
  that passed for a process that has since been replaced can't mark its
  successor ready (§1.3).
- These rules are checked by `spec/lifecycle.qnt`.

### 8.7 Signals (C-6)

| Signal | State | Action |
|---|---|---|
| SIGTERM, SIGINT | Starting | abort startup (§6.3) |
| SIGTERM, SIGINT | Running, Degraded | shutdown |
| SIGTERM, SIGINT | Stopping | escalate (C-6a) |
| SIGHUP | Running, Degraded | reload (P2); before P2, logged and ignored (C-6b) |
| SIGPIPE | any | ignored |

---

## 9. Reload (C-7, P2)

1. **Load.** Re-read the config file and variable files, re-apply the
   original command-line vars (§4.2), and validate the whole result. On any
   error, nothing changes, and the errors are logged and sent in the reply
   (C-7).
2. **Diff** the old and new models by name:
   - objects: added, removed, or changed (options or physical name);
   - groups: added, removed, changed, or count-only;
   - stages: added, removed, reordered, membership changed.

   A group's **fingerprint** is its definition with templates rendered at
   the group level (instance-level values excluded) and `instances`
   omitted. It changes when a variable it depends on changes (C-7c).
3. **Reject** if an existing object's options or physical name changed
   (C-7d), or if the new config changes `[app].id`.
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
6. **Overlay** (C-7f, P3): `reload --overlay <file>` merges `[process.*]`
   tables from the overlay over the config before step 2. A later
   `reload` without `--overlay` returns to the plain config.

---

## 10. Managed processes (§2.11, P2)

### 10.1 Channel (MP-1)

A stream socket on fd 3. Lines are UTF-8, end with `\n`, and are at most
16 KiB. Fields are separated by single spaces. Where a message's last field
is free text (`<text>`, `<value>`, `<reason>`), it runs to the end of the
line. Values can't contain newlines. Settings that need them must be encoded
by the application.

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
- Messages arriving faster than 50 per second per instance are dropped and
  counted (MP-6).
- An unknown message is logged once per instance and ignored, so newer
  processes can run on older pinout versions.
- When the channel reaches end-of-file without the process exiting, pinout
  logs a warning and treats the instance as unmanaged until its next launch.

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

### 10.4 Readiness and liveness (MP-5, MP-8)

- `ready.notify = true` requires the `ready` capability and message.
- With `[process.X.liveness]`, pinout sends `ping` every `interval`. A
  missing `pong` within `timeout` counts as a hang: the slot is restarted as
  if by `restart` (MP-8). If the process didn't declare `ping`, that's a
  validation error, raised at `hello`.

### 10.5 Stop request (MP-7)

The `request` step sends `stop`. If the process didn't declare the `stop`
capability, the step is skipped, with a log line.

### 10.6 Status and metrics (MP-6)

pinout keeps the latest `status` text and the latest value of each metric
per slot. They appear in `status` and `describe`, and in the notification
detail when they change.

### 10.7 Queue taps (MP-9, MP-9a)

`tap <object>`:

1. **Check.** The object must be a queue, have at least one declared writer
   (I-2), and every writer group must be managed. Unless the tap is
   `unordered` (MP-9c), every running writer slot must have declared `hold`.
   Otherwise the tap is refused with the reason (MP-9a).
2. Create **T**, the tap queue, and **C**, the copy queue, as run-time
   objects (SO-5). Both have the original queue's depth. C uses `discard`, so
   a slow observer can never block the data path.
3. Start the **tee**: `pinout tee --from T --to <original> --copy C`, as a
   hidden internal instance (supervised, restart `always`, not shown as a
   group).
4. Send every writer slot `set <id> <setting> <T>` for each setting whose
   template references the object, and wait for every `ack`. If any `nack`
   arrives, revert the ones that switched and fail the command.
5. Reply with the tap id and the physical name of C, for the observer.

`untap <object>` (ordered, the default):

1. Send `hold` to every writer slot and wait for the `ack`s.
2. Wait until T is empty and the tee has reported `idle` (§10.8), so it
   has forwarded its last item.
3. Send `set` to switch the writers back to the original queue, then
   `release`.
4. Stop the tee. Destroy T and C.

`untap <object> unordered` (MP-9c), or the untap of a tap created
`unordered`:

1. Send `set` to switch the writers back to the original queue, and wait for
   the `ack`s.
2. Wait until T is empty and the tee has reported `idle` (§10.8).
3. Stop the tee. Destroy T and C.

Items written before the switch-back may still be in T when later items
reach the original queue directly, so a writer's items can be reordered.
None is lost or duplicated (`spec/tap.qnt`, configuration `tap_nohold`).

**Ordering.** A writer switches between two items. Items it already wrote
to the original queue are ahead of anything forwarded later, so per-writer
order is preserved when tapping. When untapping, the hold-drain-switch
sequence ensures nothing written directly to the original can overtake
items still in T (MP-9).

If a writer slot restarts while tapped, it relaunches with its current
settings, which still point to T (MP-4), so the tap stays intact.

### 10.8 The tee (MP-9b)

`pinout tee --from A [--to B]… [--copy C]…` is a mode of the pinout binary.
It loops: timed remove from A; `addv` to each `--to` queue **blocking**
(preserving back-pressure); non-blocking `addv` to each `--copy` queue,
with a count of dropped copies per queue. It keeps each item's type and
vector layout. It exits on SIGTERM after forwarding the item in hand. A tap
uses one `--to` (the original queue) and one `--copy`; a fan-out (§11.5)
uses any number of each.

The tee is single-threaded and uses blocking libshr calls only. Its waits
are timed (250 ms) so it notices SIGTERM (NF-4). A blocking `--to` write is
a loop of timed `addv` attempts. It reports to pinout on stdout, which
pinout reads like any instance's output, with two kinds of line:

- `drops <queue>=<n> …`: dropped copies per `--copy` queue, at most once a
  second and only when a count changed. These feed status (§11.5).
- `idle`: written once the tee has nothing in hand and its timed remove
  from A has come back empty twice in a row. It is written again after
  each later item, once the tee is idle again. Untap's drain step relies on
  it (§10.7).

The tee runs as a hidden slot of a built-in group, `pinout.tee`, with
restart `always` and the stop sequence `terminate`, then `kill` after
10 s. Hidden slots aren't matched by selectors, aren't part of any stage,
and are listed under `internal` in `describe`.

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
snapshot  = "${base}/runs/board_${pinout.pid}.json"   # §11.2
```

- `seed` (inline) and `seed_file` may both be given. The file is written
  first, then the inline entries, so inline entries win on a shared key.
  Keys and values are templates, rendered against the global scope.
- Entry values (in TOML, in JSON, and inline):

  | Value | Written as |
  |---|---|
  | string | one `SH_UTF8_T` item, with `put` |
  | array of strings | a vector of `SH_UTF8_T` fields, with `putv` |
  | `{ base64 = "…", type = "<sh_type name>" }` (exactly these keys) | raw bytes of that libshr type |
  | number, boolean | its decimal or `true`/`false` text, as one `SH_UTF8_T` item |
  | any other table, or an array not entirely of strings | **compact JSON text**, keys sorted, as one `SH_UTF8_T` item |

  For example
  `seed = { "task/1" = { status = "open", goal = "triage logs", budget = 20 } }`
  stores `{"budget":20,"goal":"triage logs","status":"open"}`. Templates
  in string leaves are rendered first. TOML dates and times become RFC 3339
  strings. This conversion is a convenience for writing seeds by hand, and
  happens only on the way in: pinout never parses or validates board values
  (non-goal: payload formats), and agents may use any format they like.
- A seed file is TOML (`.toml`) or JSON (`.json`) with the shape
  `{ format = 1, entries = [ { key = "…", value = … }, … ] }`. In TOML,
  `[entries]` may instead be a plain table of key = value, for
  hand-written files.
- Seeding runs at §6.2 step 6, right after the map is created and before any
  process starts. A failed write aborts startup with exit 2 (BB-1). Seeding
  applies to owned and exported maps, and to a `persist` export only when
  it's created, never when it already exists.

### 11.2 Snapshots (BB-2)

- `snapshot` (a path template) on a map writes it at shutdown: after every
  stage and every fan-out (§11.5) has stopped and the at_exit hooks have run,
  and before the objects are destroyed (§6.3). `snapshot <object> [path]` does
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
- Uses libshr's map key scan (§2.12 dependencies), which libshr will provide
  before this work starts.

### 11.3 `pinout map` (BB-3)

```
pinout map <target> <object> get    <key>                    [--json]
pinout map <target> <object> add    <key> <value…>           [--stdin | --file <path>]
pinout map <target> <object> put    <key> <value…>           [--stdin | --file <path>]
pinout map <target> <object> update <key> <token> <value…>   [--stdin | --file <path>]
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
  (stderr in text mode; a `token` field with `--json`). `update` and `delete
  <key> <token>` succeed only if the token still matches: compare-and-swap.
  `delete` without a token removes the key unconditionally.
- **Output.** `get` prints the value: a string as is, a vector as one field
  per line. With `--json` it prints `{"key","value","token","type"}`. `dump`
  prints `key<TAB>value` lines, or the snapshot JSON (§11.2) with `--json`.
  `dump` uses libshr's key scan.
- **Exit codes** (CLI-3): 0 success; 4 target or object not found; 5 key
  not found (`get`, `update`, `delete`), key exists (`add`), or token
  mismatch (`update`, `delete`). In the mismatch case, the current token is
  printed so the caller can retry.
- **Access guard** (BB-3a). When the CLI runs inside an instance of the
  target application (its environment has `PINOUT_INSTANCE` equal to the
  target's `<app_id>_<pid>`), it applies that instance's group's map access,
  taken from `PINOUT_GROUP` and the manifest (§5.5):
  - `control.maps` gives the access explicitly: `r` (get, dump) or `rw`
    (everything);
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

- pinout runs `pinout tee --from <from> --to <q>… --copy <q>…` as a
  hidden internal instance (like the tap tee, §10.8). Outputs listed in
  `blocking` are `--to`: the tee waits for room in them. The others are
  `--copy`: a full queue drops that copy, and the drops are counted per
  output and shown in status.
- Each item is copied whole: its type and vector layout are unchanged.
  Each output sees the items in `from`'s order. Ordering between different
  outputs is not defined.
- **Lifecycle.** Fan-outs start after the objects are created and before
  the first stage (§6.2 step 6). They are supervised with restart `always`.
  They stop after the last stage has stopped: each fan-out forwards what's
  left in `from` (for at most 5 s), then exits.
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

### 11.7 MCP map tools (BB-9, P3)

`pinout mcp` (I-8) exposes, for each map on the calling group's allow-list,
the tools `map_get`, `map_add`, `map_put`, `map_update` (with a token),
`map_delete` and `map_scan` (by prefix). The
allow-list is `control = { maps = { board = "rw", facts = "r" } }`, where
`r` allows get and scan, and `rw` allows everything. These tools may be
delivered before the rest of `pinout mcp`.

### 11.8 Isolation and read-only access (BB-10, BB-11)

- The user documentation states, in the section on agents, that every
  process runs as pinout's user, can open every object, and that allow-lists
  are a policy and not a security boundary. Agents that execute generated
  code need their own sandbox.
- **Read-only maps** (P3, using libshr's read-only open): a group key
  `read_only = ["facts"]` lists maps the group must only read. They must
  also be in its `reads`. pinout passes the list to the instances as
  `PINOUT_READ_ONLY=facts` and, for managed groups, as a setting, and the
  process opens them read-only. pinout's own map CLI and MCP tools respect
  the mode for that group's allow-list.

---

## 12. Observability

### 12.1 pinout's log (O-1)

- `tracing` with these fields on every instance-related event: `stage`,
  `group`, `index`, `pid` (O-1c).
- `[app.logging]`: `level` (default `info`); `output` = `console` (stderr) |
  `file` | `syslog` | `journald` (P2) | `null`; `path`, `max_size`
  (`"10MiB"`), `keep` (3) for file output (O-1a); `facility` (`"local0"`)
  and `ident` (default app id) for syslog (O-1b); `format` = `text` |
  `json` (P2, O-1e).
- Levels map to syslog priorities as: critical → `LOG_CRIT`, error →
  `LOG_ERR`, warning → `LOG_WARNING`, info → `LOG_INFO`, debug →
  `LOG_DEBUG`.
- `loglevel <level> [<group>]` swaps a reloadable filter at run time (O-1f).
- Text format:
  `2026-12-12T10:00:00.123Z INFO  workers/server#3[48211] ready (port=29001)`.

### 12.2 Process output (O-2, O-3)

- One reader task per stream reads into a 64 KiB buffer, splits it into
  lines, and holds a partial line until its newline or the end of the stream.
  A line longer than 64 KiB is emitted in pieces marked `…` (O-2b). Bytes
  are decoded lossily.
- Lines go to a bounded channel (4096 lines) feeding the log writer. When
  it's full, lines are **dropped and counted**, and the reader never stops
  reading. A summary `dropped N lines from server#3` is logged once the
  channel drains (O-2c).
- Levels come from `stdout_level` and `stderr_level` (O-2a).
- `output = "null"` sends the stream to `/dev/null`; `"inherit"` passes
  pinout's own descriptors; a path template opens a rotating file per slot
  (O-3).

### 12.3 Instance and object metrics (I-3)

Every `[app.control].sample_interval` (default `"10s"`), pinout samples each
object's metrics (queue depth, idle time, head age once available, map
count) and keeps the last 60 samples per object. Status shows the latest
value; `describe --history` shows the samples.

### 12.4 HTTP endpoint (O-4, O-5, I-1)

`[app.health]`: `address` (default `"0.0.0.0"`), `port` (0 = off),
`detail_address` (default `"127.0.0.1"`, O-5b), `degraded_status` (`503`,
O-4a).

| Request | Served on | Response |
|---|---|---|
| `GET /health` | `address` | `200 OK` when Running; `503` with the state name when starting, stopping, or degraded (configurable) |
| `GET /status` | `detail_address` | status JSON |
| `GET /describe` | `detail_address` | describe JSON |
| anything else | | `404` |

The server is a minimal HTTP/1.1 implementation on a tokio `TcpListener`:
one request per connection, headers capped at 8 KiB, 5 s read timeout. The
detail paths run on a second listener when `detail_address` differs from
`address`.

### 12.5 Status and describe documents (O-5, I-1, I-2)

```json
{
  "v": 1,
  "app": {"id": "demo_eu1", "pid": 48121, "state": "running", "degraded": false,
          "uptime_s": 8312, "notifications_dropped": 0},
  "stages": [
    {"name": "workers", "state": "started", "groups": [
      {"name": "server", "critical": {"min_ready": 16}, "instances": 32, "ready": 32,
       "slots": [
         {"index": 3, "state": "ready", "pid": 48390, "generation": 2, "uptime_s": 610,
          "restarts": 1, "last_exit": "signal SIGSEGV (core dumped)",
          "vars": {"port": 29003, "id": 4}, "status": null, "metrics": {}}
       ]}
    ]}
  ],
  "tools": [ … ],
  "objects": [
    {"logical": "output_q", "kind": "queue", "physical": "output_q_48121",
     "ownership": "owned", "count": 12, "idle_ms": 3, "head_age_ms": null}
  ]
}
```

`describe` adds to each slot its resolved `argv`, `working_dir`, `env` and
current managed `settings`, all with secrets as `"***"`. It adds object
options, and a `graph` array of `{"from": "reader", "object": "query_q",
"to": "handler", "declared": true}` edges (I-2). Edges inferred from
template use, with direction unknown, have `"declared": false` and no
`from` or `to`.

### 12.6 Output taps (I-4)

`tap-output <selector>` creates a run-time queue (SO-5, `discard` on) and
copies every output line of the selected slots onto it, as a vector
`[stage, group, index, pid, "out"|"err", line]`. Writes are non-blocking.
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
- `[[app.on_event]]`: `events = [ … ]`, `command` (shell template),
  `timeout` (`"30s"`). The command may use `${event.name}`,
  `${event.stage}`, `${event.group}`, `${event.index}`, `${event.pid}` and
  `${event.detail}`. At most one run per hook at a time; further events for
  a busy hook are counted, and the count is passed as `${event.coalesced}`
  to the next run (O-7b).

---

## 13. Host integration

### 13.1 Limits and environment (H-3)

`[app.limits]`: `core` (size* or `"unlimited"`), `stack`, `nofile`. These
are set with `setrlimit` on pinout itself at §6.2 step 4, and children
inherit them unless a group sets its own `limits`. `[app.env]` is applied to
pinout's own environment at the same step. Its templates are rendered
against the global scope.

### 13.2 Hooks (H-4)

```toml
[app.hooks]
at_start = ["/opt/demo/bin/dumpstats &", { command = "…", required = true, timeout = "2m" }]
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
working_dir = "…"            # !
command     = "…"            # shell template !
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
- `schedule = "cron expr"` (P3, H-5c) is an alternative to `interval`.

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
the action is injected as a control command with source `watch:<name>`
(H-6a). Polling rather than inotify is deliberate: it works for symlink
swaps and network filesystems alike.

### 13.5 Daemon mode and pid file (H-7)

`--daemon` performs §6.2 step 3. `[app].pid_file` (template) is written
after daemonizing, and removed at exit (H-7b).

### 13.6 systemd (H-8)

If `NOTIFY_SOCKET` is set: `READY=1` when Running; `STATUS=running`,
`STATUS=degraded: 2 failed (server#3, handler#0)` and so on, on state
changes; `STOPPING=1` when shutdown begins; `WATCHDOG=1` at half of
`WATCHDOG_USEC`, sent from the supervisor loop, so a stuck supervisor stops
petting the watchdog. The documentation ships a template unit
`pinout@.service` running
`pinout run /etc/pinout/%i.toml region=%i` (H-8a).

### 13.7 Singleton lock (H-1, P3)

```
hfile = <dir>/<name>.<host>.<pid>;  lfile = <dir>/<name>.lock
create hfile (O_EXCL), write "<host> <pid>"; link(hfile, lfile); held ⇔ stat(hfile).nlink == 2
else if lfile names this host and that pid is not alive: warn, unlink lfile, retry once (H-1a)
else unlink hfile; exit 3
release: unlink lfile, unlink hfile
```

---

## 14. CLI

### 14.1 Synopsis

```
pinout run      <config> [vars…] [--daemon] [--clean-stale]
pinout check    <config> [vars…] [--run-shell] [--preflight] [--show] [--strict]
pinout ctl      <target> <command> [args…] [--no-wait] [--timeout <dur>]
pinout list     [--json]
pinout clean    <target> [--force]
pinout status   <target> [--json]                               (P2)
pinout describe <target> [--json] [--history]                   (P2)
pinout schema                                                   (P2)
pinout map      <target> <object> <op> [args…] [--json]          (P2, §11.3)
pinout tee      --from <q> [--to <q>]… [--copy <q>]…            (P2, internal)
pinout mcp      <target>                                        (P3)
```

`<target>` is `<app_id>` or `<app_id>:<pid>`. If an app id matches several
live instances, the command lists them and exits 4 (CLI-1g).

### 14.2 Finding instances (CLI-1c, CLI-1g)

`list` scans `/dev/shm` for `pinout_ctl_*` names that are not `.manifest`
files. It splits each into an app id and a pid, checks whether the pid is
alive (`kill(pid, 0)`, and whether `/proc/<pid>/exe` is a pinout binary),
reads uptime from `/proc/<pid>/stat`, and prints id, pid, alive or dead,
and uptime.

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
   `read_only` maps are also in `reads`.
10. Warnings: secrets in `args` or `prefix` (P-11f); `/dev/shm` free space;
   maps with `max_size` used by groups (BB-8); fan-out outputs that groups
   also write.

`--preflight` then runs each startup slot's pre-check and reports the
results (CLI-2b). `--show` prints the resolved application, with secrets
redacted (CLI-2c). Exit 0 unless there are errors, or warnings with
`--strict` (CLI-2d).

### 14.4 `ctl` (CLI-1b, CLI-1h)

The CLI creates a reply queue (§8.3), sends
`@id=1 @reply=<q> @from=cli:<pid> <command…>`, and waits for `done` (default
timeout 10 min for restart and reload, 30 s otherwise). It prints the
message, and exits 0 if `ok`, 5 if not, 4 if the target is wrong. With
`--no-wait`, it sends without `@reply` and exits 0 once the command is
queued (P1 behaviour before replies exist).

---

## 15. Errors, exit codes and robustness

### 15.1 Exit codes (CLI-3)

| Code | Meaning |
|---|---|
| 0 | Success; for `run`, a clean shutdown. |
| 1 | Configuration or validation error; nothing started. |
| 2 | Runtime failure: startup aborted, a critical group failed, `abort`, escalated shutdown, a finish condition met with failures, a failed snapshot, internal error. |
| 3 | Conflict: lock held, or an object to be created already exists. |
| 4 | Target not found or ambiguous. |
| 5 | Control command delivered but failed; for `pinout map`, key missing or present, or token mismatch. |
| 64 | Usage error. |

### 15.2 Panic boundary and cleanup (NF-6, NF-6a, NF-7)

- `main` installs a panic hook that prints a clear message and exits 1 or 2.
  Until §6.2 step 6 (object creation), that is the whole story: nothing
  exists yet to clean up.
- From step 6 on, all work runs in code paths that return `Result`.
  `clippy::unwrap_used`, `expect_used` and `panic` are denied in the crates
  outside initialization, and indexing is checked in review. Every task is
  spawned through one wrapper that catches a panic (`catch_unwind`) and
  reports it to the supervisor, which turns it into an orderly abort
  (exit 2).
- If the supervisor itself panics, its state is lost, so an orderly
  shutdown is impossible. `main` then runs an **emergency cleanup** from its
  copy of the manifest (§5.5): SIGKILL to each instance's process group in
  the `proc` lines, destroy the manifest's objects, remove the manifest,
  the lock and the pid file, and exit 2. This path needs no supervisor.
- Cleanup does not rely on `Drop` during unwinding. It's an explicit
  shutdown path (§6.3) that every exit route takes. The only exits that skip
  it are those pinout can't catch, which `clean` covers (NF-7a).

### 15.3 `clean` (CLI-1d, P-15a, NF-7a, NF-7b)

1. Resolve the target to `(app_id, pid)`. If the pid is alive and is pinout,
   refuse (exit 2) unless `--force` is given.
2. Find surviving processes: the `proc` lines of the manifest (§5.5),
   kept only if `/proc/<pid>/environ` still contains
   `PINOUT_INSTANCE=<app_id>_<pid>` (the pid may have been reused), plus every
   other `/proc/<n>/environ` readable by this user that contains it, to
   catch processes the manifest missed. Send each process group SIGTERM,
   wait 10 s, then SIGKILL.
3. Destroy every object in the manifest that's owned, non-persistent
   exported, or run-time (§5.5); then the control queues; then the manifest.
   Without a manifest, use the fallback of §5.5.
4. Remove a lock that this host and pid held.

`run --clean-stale` (NF-7b) runs this for every dead instance with the same
app id before validating. Without it, `run` only warns about them.

---

## 16. Testing (NF-8)

This section summarises the layers. The full plan, including
traceability, fuzzing, model conformance, soak and chaos testing, and the
CI pipelines, is [TESTING.md](TESTING.md).

| Layer | Coverage |
|---|---|
| `shr` | Create, open, add, addv, remove, destroy, metrics on real `/dev/shm`, with unique names per test; map put, get, remove; timeouts. |
| config | Golden parse tests; one negative test per error class, with `insta` snapshots of the diagnostics (CFG-2). |
| vars | Table tests for §4.4: shadowing, levels, pinning, counters across groups, `per`, command-line overrides re-deriving dependents, secrets taint. Property tests for templates and expressions (NF-8b). |
| core | State-machine tests of `pinout-core` with a virtual clock and no processes: events in, effects and states checked. Most scenarios below run here first. |
| conformance | Each invariant of the Quint models (`spec/`) is a Rust check over the core, run after every event in debug tests. Random traces from the models (`quint run --mbt --out-itf`) are replayed against the core, and the core's abstract state must match each step. The models' mutants are re-created in the core, and each must fail a conformance test. |
| supervisor | Integration tests with `pinout-testproc`, a helper binary driven by flags: `--crash-after`, `--exit-code`, `--hang`, `--ignore-term`, `--ready-after` (opens a port, or sends `ready` when managed), `--flood-lines`, `--send-command <q> <cmd>`, `--managed` (speaks §10 and records settings). |
| scenarios (NF-8a) | Stage order on startup and shutdown; crash restart, backoff timing, give-up; critical and `min_ready` shutdown; degraded state; rolling restart batches; stop-step escalation and grace kill; startup abort cleanup; process-group kill of a `sh -c` wrapper; `PR_SET_PDEATHSIG`; `clean` after `kill -9` of pinout; command merging; reload diffs; tap and untap with ordered sequence numbers. |
| CI (NF-8c) | GitHub Actions or equivalent on native x86_64 and aarch64 runners. Integration tests are `#[ignore]`d by default and run with `--include-ignored` in CI. |

---

## 17. Milestones

| # | Content | Exit criterion |
|---|---|---|
| M1 | `libshr-sys`, `shr` (queue), `ObjectKind` | Queue round-trip on x86_64 and aarch64 CI |
| M2 | Config model, variables, templates, expressions, `check` | Example config (§3.8) validates, with complete error reports |
| M3 | Objects, stages, instance lifecycle, checks, stop, restart policy, backoff, criticality, logging, child output | Integration scenarios for stages, restart and stop pass |
| M4 | Control queue, selectors, scheduler, `ctl --no-wait`, `list`, `clean`, signals, `/health`, jobs, hooks, daemon | **All P1 requirements met** — first usable version |
| M5 | Replies, `status`, `describe`, maps, reload, scale, notifications, event hooks, journald, systemd, pid file, watches, secrets from files; map seeding and snapshots, `pinout map` with its access guard, `max_runtime`, `max_instances`, finish condition, fan-out, eviction warning | P2 core |
| M6 | Managed protocol, settings, taps, tee, output taps, tool groups, group control queues | **All P2 requirements met** — 1.0 |
| M7 | Overlays, approval, MCP (map tools may come first), calendar schedules, lock, affinity, read-only maps | P3 as needed |

---

## 18. Open questions

1. ~~Untap needs `hold`~~ — resolved: ordered untap uses `hold`; an
   `unordered` option skips it for tolerant consumers (MP-9c, §10.7).
2. **Tee latency.** While tapped, every item takes one extra queue hop
   through the tee. Is that acceptable for latency-sensitive queues, or
   should tap be refused on queues marked latency-critical?
3. **Envelope syntax.** `@id=`, `@reply=` and `@from=` prefixes (§8.2) are
   the only addition to the plain command line. Is the `@` prefix
   acceptable, given that a group or variable value can't start with `@`?
4. **Manifest file in `/dev/shm`.** It's the one non-libshr file pinout
   writes there (§5.5). Is a tmpfs file fine, or should the manifest live in
   a libshr map once maps are available?
5. **Head-item peek and age in libshr.** The exact API (§1.4) is to be agreed
   in libshr. pinout only needs the timestamp of the head item, and
   optionally a copy of it.
6. **Skiplist options** (SO-6c) wait until libshr defines the structure.
7. ~~1.0 depends on a libshr key scan~~ — resolved: libshr adds the map
   key scan (and the other §2.12 dependencies) before pinout needs them.
8. ~~Board value encoding~~ — resolved: seeds accept TOML tables and
   mixed arrays and store them as compact JSON text with sorted keys.
   Snapshots write values back exactly as stored (§11.1, §11.2).
9. ~~`pinout map` bypasses allow-lists~~ — resolved: inside the application,
   the CLI applies the caller's group map access as a guard (§11.3, BB-3a).
