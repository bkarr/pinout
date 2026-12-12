# pinout — Design

Status: Draft 1 · 2026-12-12
Requirements: [REQUIREMENTS.md](REQUIREMENTS.md) · Specification:
[SPECIFICATION.md](SPECIFICATION.md) · Models: [../spec/](../spec/README.md)

The requirements say *what* pinout must do. The specification says *how it
behaves*: config format, lifecycles, protocols and commands. This document
says **how the Rust code is built to behave that way**: crates and modules,
the main types, which task owns which state, how the event loop runs, how
each specified algorithm maps onto code, and how the code is tested against
the specification and its Quint models.

Section references like §7.5 point to the specification. IDs like `P-8`
point to the requirements. Where this design refines or departs from the
specification, it says so, and §17 lists those points so the specification
can be brought into line.

---

## 1. Design principles

1. **A pure core, an effectful shell.** Every decision pinout makes is
   taken in a synchronous state machine, `pinout-core`. It doesn't do I/O,
   read the clock or spawn tasks. It takes an `Event` and the current
   time, updates its state, and returns a list of `Effect`s. The runtime
   (`pinout`) performs those effects and turns their results into new
   events. This is the shape of the Quint models, too: a state, actions,
   and invariants over the state. So the models' properties can be checked
   directly against the Rust core (§15.3).
2. **One owner for mutable state.** The core lives inside a single tokio
   task, the *supervisor* (§1.3). Nothing else holds a reference to it.
   There is one documented exception: the counter and cycle draws
   (§5.4).
3. **Nothing blocks the supervisor.** Anything that can wait runs in a task
   or on a thread, and reports back through an event. That includes spawning,
   checks, shell commands, libshr waits and file I/O.
4. **Generations make late news harmless.** Every event about a process
   carries the slot and the generation it belongs to. The core drops events
   whose generation isn't current. Timers carry an epoch, so a cancelled
   timer that fires anyway does nothing.
5. **Errors are values after initialization.** Before the first object is
   created, `main` may panic with a clear message (NF-6a). After that, every
   fallible path returns `Result`, and the lints that forbid panicking calls
   are denied (§14.3).
6. **`unsafe` lives in two places**: `libshr-sys`/`shr` (FFI) and
   `pinout::os` (pre-exec setup, pidfds, signals, limits), as NF-2 requires.
   Every `unsafe` block carries a `// SAFETY:` comment, and
   `clippy::undocumented_unsafe_blocks` is denied.

---

## 2. Workspace

```
pinout/
├── Cargo.toml              # workspace; edition 2024; rust-version = "1.85";
│                           #   license = "MIT OR Apache-2.0"
├── crates/
│   ├── libshr-sys/         # raw FFI, build.rs (static link, version stamp)
│   ├── shr/                # safe wrapper: Queue, Map, ObjectKind, registry
│   ├── pinout-core/        # pure: config model, vars, state machines (no tokio)
│   └── pinout/             # binary: runtime, OS, I/O, CLI
├── tests/                  # integration scenarios (§15.4)
│   └── testproc/           # the `pinout-testproc` helper binary
└── xtask/                  # schema/reference generation, Quint trace replay
```

**Dependency graph**

```
libshr-sys ◄── shr ◄──────────────── pinout
                ▲                       │
                └── pinout-core ◄───────┘
                    (uses shr only for type names: Type, QueueOptions, MapOptions)
```

`pinout-core` depends on `serde`, `toml`, `serde_spanned`, `indexmap`,
`miette` (diagnostic types only) and `schemars`. It does **not** depend on
`tokio`, `rustix` or `std::process`, and `clippy.toml` lists
`std::time::Instant::now` and `std::time::SystemTime::now` under
`disallowed-methods` for this crate. Splitting it into its own crate is a
refinement of spec §1.1 (see §17): crate boundaries are the only way the
compiler can enforce that the core stays pure.

**Cargo features** (on `pinout`):

| Feature | Default | Effect |
|---|---|---|
| `p2` | on | P2 commands and config keys. Off gives a P1-only build used to check M4. |
| `journald` | on | `tracing-journald` output (O-1). |
| `head-age` | off | `Queue::head_age()` once libshr provides it (§1.4). |
| `skiplist` | off | The skiplist kind, when libshr defines it (SO-6c). |
| `bindgen` | off | Regenerate `libshr-sys` bindings. |

**Targets.** `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` are
first-class (NF-1, NF-8c). The `*-linux-musl` targets build a fully static
binary (NF-1a). libshr is built for musl in the same way.

---

## 3. `libshr-sys`

- **Declarations** are written by hand from `shared.h`, `shared_q.h` and
  `shared_map.h` (spec §1.4). The `bindgen` feature regenerates them, and a
  CI job diffs the two, to catch drift from the headers.
- **`sh_vec_s` differs by architecture.** On x86_64 it has a leading
  `uint32_t` pad before `type`, and elsewhere it doesn't. The declaration is
  `#[repr(C)]` with a `#[cfg(target_arch = "x86_64")]` pad field. A unit
  test asserts `size_of` and the field offsets on each target. This
  layout is one reason aarch64 CI is mandatory.
- **Item buffers belong to the caller.** `shr_q_remove*`, and every map
  call that returns a value, take a `void **buffer` and a `size_t *size`.
  libshr allocates or grows that buffer with `malloc`/`realloc`. So the
  buffer is the caller's to keep and to `free`.
- **`build.rs`**:
  - finds libshr through `LIBSHR_DIR`, or, failing that, a `pkg-config`
    entry;
  - links `libshr.a` statically, plus `atomic` and `rt` (NF-2a);
  - `LIBSHR_DYNAMIC=1` links the shared library instead, for development;
  - reads the version from `LIBSHR_DIR/VERSION` or the git describe output,
    and exposes it as `env!("LIBSHR_VERSION")`;
  - checks for optional symbols (head peek, key scan, notification,
    read-only open) with a link test, and emits `cfg`s
    (`libshr_key_scan` and so on). Required P2 features that are missing
    fail the build with a message, rather than failing at run time.

---

## 4. `shr`: safe libshr

### 4.1 Handles

```rust
pub struct Queue { raw: NonNull<sys::shr_q_s>, name: CString }
pub struct Map   { raw: NonNull<sys::shr_map_s>, name: CString }

unsafe impl Send for Queue {}   // a handle may move to another thread
unsafe impl Send for Map {}     // (both !Sync: see below)
```

Handles are `Send` but not `Sync`, as in the specification. libshr's own
stress harnesses open one handle per thread, and pinout follows that
pattern rather than relying on handle sharing that libshr doesn't
document. So each thread or task that writes to a queue owns its own
handle: the reply writer, the notifier, each start task's on-ready
actions, and each tee. Opening is cheap (an `mmap` of an existing file).
If libshr later documents shared handles as safe, adding `Sync` is a
one-line change. The remove buffer still moves out of the handle into a
separate `RecvBuf` (§4.2), so that one handle can serve several buffers,
and items can be borrowed rather than copied.

- `Drop` **closes** a handle (`shr_q_close`, `shr_map_close`). It never
  destroys the object. Destruction is always explicit:
  `Queue::destroy(self)`, or `shr::destroy(kind, name)` by name. That
  keeps cleanup an explicit path (§15.2), never a side effect of unwinding.
- Open modes: `Mode::{Read, Write, ReadWrite}` for queues. Maps get
  `Map::open_read_only` behind `cfg(libshr_ro_open)` (BB-11).

### 4.2 Buffers and items

```rust
pub struct RecvBuf { ptr: *mut c_void, cap: usize }        // freed with libc::free
impl Drop for RecvBuf { fn drop(&mut self) { unsafe { libc::free(self.ptr) } } }

pub struct ItemRef<'b> {                                    // borrows the RecvBuf
    pub ty: Type,
    pub fields: Fields<'b>,                                 // one or more &'b [u8]
    pub timestamp: Option<SystemTime>,
}
pub struct Item { pub ty: Type, pub fields: Vec<Vec<u8>>, pub timestamp: Option<SystemTime> }

impl Queue {
    pub fn add(&self, data: &[u8]) -> Result<(), ShrError>;                 // non-blocking
    pub fn addv(&self, fields: &[(Type, &[u8])], repr: Type) -> Result<(), ShrError>;
    pub fn addv_timeout(&self, …, t: Duration) -> Result<bool, ShrError>;   // false = timed out
    pub fn remove_timeout<'b>(&self, buf: &'b mut RecvBuf, t: Duration)
        -> Result<Option<ItemRef<'b>>, ShrError>;
    pub fn count(&self) -> i64;
    // SO-6a: set_discard, set_limit_lifo, set_target_delay, set_level, set_time_limit
}
```

The tee forwards an `ItemRef` straight into `addv`, so an item crosses a
tap or fan-out without being copied on the heap (§10.8). `ItemRef::to_owned`
gives an `Item` where one must be kept.

### 4.3 Errors

```rust
#[derive(Debug, thiserror::Error)]
#[error("{op} {name}: {explain}")]
pub struct ShrError { pub op: Op, pub name: String, pub status: Status, pub explain: &'static str }
```

`Status` mirrors `sh_status_e`. `explain` comes from `shr_explain`, which
returns static strings. An empty timed remove is `Ok(None)`, not an error.
For maps, `SH_ERR_CONFLICT` (token mismatch), `SH_ERR_NO_MATCH` and
`SH_ERR_EXIST` become `MapError::{TokenMismatch { current }, NotFound,
Exists}`, because `pinout map` maps them to exit code 5 (§11.3).

### 4.4 `ObjectKind` and the kind registry (G5, SO-1b)

The specification's trait (§1.4) has an associated const and an associated
type, so it can't be used as `dyn ObjectKind`. pinout needs to pick a kind
by name at run time. So there are two layers:

```rust
pub trait ObjectKind: 'static {
    const KIND: &'static str;
    type Options: DeserializeOwned + JsonSchema + Clone + PartialEq + Debug + Send + Sync;
    fn validate(opts: &Self::Options) -> Vec<OptionError>;   // SO-6d ranges
    fn create(name: &str, opts: &Self::Options) -> Result<(), ShrError>;
    fn exists(name: &str) -> bool;                            // valid *and* this kind
    fn destroy(name: &str) -> Result<(), ShrError>;
    fn metrics(name: &str) -> Result<Metrics, ShrError>;
}

// Object-safe twin, implemented for every ObjectKind by a blanket impl
pub trait DynKind: Send + Sync {
    fn kind(&self) -> &'static str;
    fn parse_options(&self, v: toml::Value) -> Result<Box<dyn AnyOptions>, OptionError>;
    fn options_schema(&self, g: &mut SchemaGenerator) -> Schema;
    fn create(&self, name: &str, opts: &dyn AnyOptions) -> Result<(), ShrError>;
    fn exists(&self, name: &str) -> bool;
    fn destroy(&self, name: &str) -> Result<(), ShrError>;
    fn metrics(&self, name: &str) -> Result<Metrics, ShrError>;
}

pub static KINDS: &[&dyn DynKind] = &[&Erased::<QueueKind>::NEW, &Erased::<MapKind>::NEW,
                                      #[cfg(feature = "skiplist")] &Erased::<SkiplistKind>::NEW];
```

A new kind is one `ObjectKind` impl plus one line in `KINDS` (SO-1b). The
config schema (CFG-8) uses `options_schema` to generate the
`oneOf` for `[objects.*]`, so a new kind appears in `pinout schema` with
no further work. `AnyOptions` is `Any + Debug + Send + Sync` with `dyn_eq`,
which the reload diff uses to compare options (C-7d).

Kind-specific map behaviour that pinout itself uses (seed, snapshot,
`when_full`) is called on the concrete `Map` type, not through the trait.

---

## 5. `pinout-core`: configuration and variables

### 5.1 Three representations of the config

```
 TOML text ──serde──► raw::Config ──validate──► model::App ──instantiate──► runtime slots
 (spans kept)          (spanned,                (resolved, typed,            (pins, generations;
                        unvalidated)              Arc, immutable)              §7)
```

- **`raw`** mirrors the file one-to-one. Every struct is
  `#[serde(deny_unknown_fields)]`, and every leaf is `Spanned<T>` (CFG-2).
  Polymorphic fields have their own types: `IntOr<Template>`,
  `DurationSpec`, `SizeSpec`, `CriticalSpec`, `VarDef`. `schemars` derives
  the JSON schema from these types, so the schema and the parser can't
  disagree (CFG-8). `xtask gen-reference` renders the same schema as the
  config reference (NF-9).
- **`model`** is the validated application. Names are interned into ids
  (`GroupId`, `StageId`, `ObjectId`, `VarId`), and templates and
  expressions are parsed. Numbers, durations and sizes that depend only on
  global, stage or group variables are already resolved. Group-level fields
  whose value depends on instance variables stay `Template`s. A model is
  immutable, and it's shared as `Arc<model::App>`. A reload builds a new
  one (§9).
- **Runtime** state (slots, pins, generations) lives in the supervisor
  core (§7).

### 5.2 Diagnostics

Validation never stops at the first error (CFG-2a). It pushes into a
`Diagnostics` collector:

```rust
pub struct Diag { pub severity: Severity, pub code: &'static str,   // e.g. "vars::cycle"
                  pub span: Option<SourceSpan>, pub file: FileId,
                  pub path: String,                                  // "process.writer.instances"
                  pub message: String, pub help: Option<String> }
```

`Diag` implements `miette::Diagnostic`, so `check` prints source snippets.
The plain `file:line:col: path: message` form (CFG-2) is the `--format
plain` renderer, and is what tests snapshot with `insta`. Every `code` is
listed in one `const CODES` table, and a test checks that each code has a
negative test (§15.1).

Validation runs the passes of §14.3 in order. A pass whose input is broken
(for example, the template pass when the variable graph has a cycle) is
skipped for the affected items only, not globally. That way, independent
errors are still reported.

### 5.3 Templates, expressions and values

```rust
pub struct Template { segs: Box<[Seg]>, span: SourceSpan }
enum Seg { Lit(Box<str>), Ref { path: RefPath, default: Option<Box<str>> } }
struct RefPath { root: Name, steps: Box<[Step]> }          // .key, [i], trailing .length

pub enum Expr { Int(i64), Ref(RefPath), Neg(Box<Expr>), Bin(Op, Box<Expr>, Box<Expr>),
                Call(Func, Box<Expr>, Box<Expr>) }

pub enum Value { Str(Arc<str>), Int(i64), Float(f64), Bool(bool),
                 List(Arc<[Value]>), Table(Arc<IndexMap<Arc<str>, Value>>) }
pub struct Tagged { pub value: Value, pub secret: bool }   // P-11d
```

- The parsers are hand-written recursive descent (grammars in §4.6 and
  §4.7). They are small, they give exact spans, and they don't add parser
  dependencies. Both are fuzzed with `proptest` (NF-8b) for these
  properties: rendering a parsed literal-only template gives the input
  back; no input makes them panic; and `Expr` evaluation agrees with a
  reference evaluator on `i128` that checks for overflow.
- `Arc` inside `Value` makes cloning cheap. Values are cloned into status
  documents and event payloads.

### 5.4 The variable engine

**Scopes form a tree** in an arena:

```rust
pub struct Scopes { nodes: Vec<ScopeNode> }                  // ScopeId = index
struct ScopeNode {
    level: Level,                       // Global < Stage < Group < Instance
    parent: Option<ScopeId>,
    defs: IndexMap<Name, VarId>,        // definitions made here
    pins: HashMap<(ScopeId, Name), Tagged>,   // (defining scope, name) → value (§4.4)
    overrides: IndexMap<Name, Tagged>,  // instance only: start … k=v (P-16)
}
```

A tool group's scope sits directly under the global scope.

**Static analysis** runs once per model (validation):
- `deps(v)` from the template and expression ASTs;
- `level(v)` by a topological pass over the dependency graph (§4.3);
- cycles reported with Tarjan's SCC, naming every variable in a cycle
  (NS-7);
- `per` checked against the computed level (NS-7c);
- `instance+spawn` uses (NS-6a) checked against the field each template sits
  in. Every model field is tagged with a `FieldClass` (`Launch`, `Check`,
  `Action`, `Step`, `Other`), and the check is a table lookup.

**Evaluation** is the `resolve` algorithm of §4.4, written as:

```rust
pub struct Evaluator<'a, S: ShellRunner> {
    model: &'a model::App,
    scopes: &'a mut Scopes,
    draws: &'a Draws,          // counters and cycles (below)
    shell: &'a S,              // runs shell variables (sync interface)
    mode: Mode,                // Real | DryRun { run_shell: bool }
}
impl Evaluator<'_, _> {
    pub fn resolve(&mut self, name: &RefPath, at: ScopeId) -> Result<Tagged, EvalError>;
    pub fn render(&mut self, t: &Template, at: ScopeId) -> Result<Rendered, EvalError>;
}
```

- **`ShellRunner`** is a trait with a synchronous `run(cmd, timeout)`. At
  validation, the runtime provides one that spawns and waits, which is fine
  because nothing else is running yet. At run time, a slot's instance
  scope is evaluated **off the supervisor**, in a lifecycle task (§7.3),
  using the same runner. Tests use a table-driven fake.
- **`Draws`** holds each counter's `next` and each cycle's index, keyed by
  `(defining ScopeId, Name)`. It's the one piece of shared mutable state:
  a `std::sync::Mutex<HashMap<…>>` behind an `Arc`, because instance
  evaluation that runs a shell variable happens in a task. Each draw is a
  short critical section with no I/O in it, so draws stay unique and never
  repeat (NS-3b) wherever evaluation runs. A dry run (CFG-10) uses
  `Draws::snapshot()`, a deep copy, so it consumes nothing.
- **Fast path.** An instance scope whose variables need no shell command
  (the usual case) is evaluated inline in the core when the slot is
  created. Only instance scopes with instance-level shell variables take
  the task route. Which route a group takes is decided at validation, and
  stored as `Group::instance_eval: InstanceEval::{Inline, Task}`.
- **Pins live with the slot.** The instance `ScopeNode` is owned by the
  slot's entry in the scope arena. It's freed when the slot is deleted
  (S-9), and kept across restarts (P-9c). A reload that changes a group's
  definition re-evaluates only the pins of variables whose definitions
  changed. A changed definition invalidates every dependent pin, found by
  walking the reverse dependency edges (§9).

**Secrets.** `Tagged::secret` propagates through `render` and expression
evaluation (P-11d). `Rendered { text: String, secret: bool }` carries the
flag to every consumer. The output layer (§12.1) also holds a
`SecretSet` (an Aho–Corasick automaton over every secret value of 4 bytes
or more) for the second line of defence (§4.9). It's rebuilt whenever a
new secret is resolved.

### 5.5 Built-ins and the global scope

`GlobalBuilder` implements §4.2 step by step. Each layer is an
`IndexMap<Name, (Layer, Source, VarDef | Literal)>`, and the merge is a
fold. The result records each name's source (file and line, or `cli:arg 3`)
for `check --show` and for error messages. Built-ins are inserted as a
fixed table (§4.8). `pinout.instance_pid` is bound by the runtime when a
generation spawns, as an instance pin with level `InstanceSpawn`.

---

## 6. Runtime architecture

### 6.1 Tasks and threads

```
                       ┌────────────────────── tokio runtime (multi-thread, 2 workers) ──────────────────────┐
 control reader thread ─┐                                                                                    │
 (1 per control queue)  │ blocking_send                                                                      │
                        ▼                                                                                    │
 signals ──────────► events: mpsc::Sender<Envelope> (cap 4096) ──► SUPERVISOR TASK                            │
 HTTP listener ────►                                                │  owns Core (pinout-core)                │
 timer wheel ──────►                                                │  loop { ev = recv; core.handle(now, ev, │
 lifecycle tasks ──►                                                │         &mut fx); exec.run(fx) }         │
 exit watchers ────►                                                ▼                                         │
 managed channels ─►                                        Executor (effects → tasks)                       │
 jobs/watches/hooks►                                                                                          │
                       └─────────────────────────────────────────────────────────────────────────────────────┘
 blocking pool (spawn_blocking): object create/destroy, snapshots, manifest writes, reply writes, tee joins
```

- **Supervisor task.** One loop. It receives an event, passes it to
  `Core::handle`, and hands the resulting effects to the `Executor`, which
  turns each into a spawned task or a non-blocking call. The loop is the
  only caller of `Core`. Its cycle is bounded: `handle` is pure and doesn't
  allocate per slot on the hot path, and the executor only spawns. This is
  what keeps command latency under 50 ms (NF-3).
- **Event channel.** Bounded at 4096. Producers that may block (the control
  reader threads, exit watchers) wait. Producers that mustn't block (output
  readers report only drop counts, never lines; §12.2) use `try_send` and
  count drops. Lifecycle tasks send at most a few events per operation, so
  the bound can't deadlock: the supervisor never sends into its own
  channel while holding a permit.
- **Two worker threads** are enough. Everything heavy runs in the blocking
  pool, or in child processes. A small runtime keeps pinout's own CPU and
  memory low (NF-4, NF-5a).

### 6.2 Events and effects

```rust
pub struct Envelope { pub at: Instant, pub ev: Event }     // `at` stamped by the producer

pub enum Event {
    // control
    Command(Command, Source, Option<ReplyTo>),
    Signal(Sig),
    // instance lifecycle (every one carries SlotRef { slot: SlotId, gen: Gen })
    SlotEvaluated(SlotRef, Result<InstanceScope, EvalError>),
    PreCheck(SlotRef, CheckOutcome),
    Spawned(SlotRef, Pid),
    SpawnFailed(SlotRef, SpawnError),
    Readiness(SlotRef, CheckOutcome),
    OnReady(SlotRef, ActionsOutcome),
    Exited(SlotRef, ExitStatus),
    StopFinished(SlotRef, StopOutcome),          // Exited | Detached (P-10b)
    OnStopDone(SlotRef),
    Managed(SlotRef, ManagedIn),                 // hello, ready, ack, nack, pong, status, metric, eof
    // time
    Timer(TimerKey, Epoch),
    // app-level work finished
    ObjectsCreated(Result<(), ObjectFailure>),
    ObjectsDestroyed(Vec<ShrError>),
    HookDone(HookRef, HookOutcome),
    JobFinished(JobId, JobOutcome),
    WatchFired(WatchId),
    ReloadLoaded(ReloadId, Result<Arc<model::App>, Diagnostics>),
    SnapshotDone(ObjectId, Result<PathBuf, SnapshotError>),
    TeeEvent(TeeId, TeeIn),                      // drained, exited, drop counts
    TaskPanicked(TaskName),                      // §14.3
}

pub enum Effect {
    EvalInstance { slot: SlotRef, plan: EvalPlan },
    Start  { slot: SlotRef, plan: Arc<LaunchPlan>, token: CancelId },
    Stop   { slot: SlotRef, steps: Arc<[StepPlan]>, grace: Duration, pid: Pid, pgid: Option<Pid> },
    KillGroup { slot: SlotRef, pid: Pid },        // escalation, ceiling
    Cancel(CancelId),
    RunOnStop { slot: SlotRef, actions: Arc<[ActionPlan]> },
    ManagedSend { slot: SlotRef, msg: ManagedOut },
    SetTimer { key: TimerKey, epoch: Epoch, at: Instant },
    Reply { to: ReplyTo, body: ReplyBody },
    Notify(NotifyEvent),                         // queue + on_event hooks (§12.7)
    CreateObjects(Vec<ObjectPlan>), DestroyObjects(Vec<ObjectRef>),
    WriteManifest(Arc<Manifest>),
    RunHooks(HookRef, Arc<[HookPlan]>),
    StartJobs, StopJobs, StartWatches, StopWatches,
    StartTee { tee: TeeId, args: TeeArgs }, StopTee(TeeId),
    LoadReload(ReloadId),
    Snapshot { object: ObjectId, path: PathBuf },
    Systemd(SdMessage),
    SetHealth(HealthState),
    SetLogFilter(LogFilterChange),
    Exit(ExitCode),
}
```

Each `Effect` has exactly one executor function. For example,
`Effect::Start` spawns the start task of §7.3. Every task ends by sending
the events its effect promises, or a `TaskPanicked` if it panics (§14.3).

**Time.** The core never reads a clock. Each `Envelope` carries `at`, the
`tokio::time::Instant` at which the producer observed the event. Timers are
`SetTimer` effects with absolute deadlines. The executor keeps them in a
`tokio_util::time::DelayQueue` keyed by `TimerKey`, and re-setting a key
replaces its entry. Because the core is clock-free, tests can drive it with
a virtual clock, and replay Quint traces (§15.3).

### 6.3 The core's state

```rust
pub struct Core {
    model: Arc<model::App>,               // installed definitions (§9 "installed at step 1")
    app: AppState,                        // §6.1 state machine
    stages: Vec<StageRt>,                 // in installed order; state + slot membership
    groups: IndexMap<GroupId, GroupRt>,   // count, criticality, restart history policy
    slots: Slab<Slot>,                    // SlotId = slab key; never reused while referenced
    scopes: Scopes,                       // §5.4
    sched: Scheduler,                     // §8
    objects: ObjectTable,                 // logical → physical, ownership, run-time owners
    reload: ReloadMachine,                // §9
    taps: TapTable,                       // §10.4
    fanouts: Vec<FanoutRt>,               // §11.5
    finish: Option<FinishRt>,             // §11.4
    notifier: NotifyState,                // drop counts, coalescing for on_event
    epoch: EpochGen, gen: GenGen, ids: IdGen,
}
```

`Slab` keys aren't reused while an event could still name them, because a
`SlotRef` carries the generation too, and generations are global and
monotonic (`GenGen`). A stale event for a deleted and reused key is
therefore always stale.

---

## 7. Process instances

### 7.1 Slot state

```rust
pub struct Slot {
    group: GroupId, index: u32, scope: ScopeId,
    def: DefVersion,                       // which installed definition it runs (§9)
    gen: Gen, pid: Option<Pid>,
    state: SlotState,
    intent: Intent,                        // Run | StoppedByCommand | Removing (scale/reload)
    history: RestartHistory,               // event timestamps in give_up_window (S-4a)
    ready_since: Option<Instant>,          // backoff_reset (S-4)
    last_exit: Option<ExitStatus>,
    managed: Option<ManagedRt>,            // desired settings, hold, outstanding (§10)
    runtime_deadline: Option<Instant>,     // max_runtime (BB-4)
    ever_launched: bool,                   // finish condition (§11.4)
}

pub enum SlotState {
    Idle,
    Evaluating,                            // instance scope being built in a task
    PreCheck { cancel: CancelId },
    Launching { cancel: CancelId },
    Starting { cancel: CancelId },         // readiness pending
    OnReady  { cancel: CancelId },
    Ready,
    Stopping { why: StopWhy, then: AfterStop },
    Backoff  { until: Instant, epoch: Epoch },
    Exited, Failed, Stopped,
    Detached,                              // unkillable (P-10b): watcher still running
}
pub enum AfterStop { Nothing, Relaunch, CountFailure, Delete }
```

`SlotState` is the §7.1 diagram, plus two states the specification
describes only in prose: `Evaluating`, and `Stopping` carrying what comes
after the stop (`then`). `then` is how three cases share one stop path:

- a restart (stop, then relaunch);
- a failed start whose process is still running (§7.6 step 5): stop, then
  count the failure and back off;
- scale-down (stop, then delete).

`Core::display_state(&Slot)` maps the internal states to the seven
displayed names (O-5).

**Transition rule.** All changes to `Slot::state` go through
`Core::transition(slot, to, why)`. It asserts the edge is legal (a
`debug_assert!` in tests, an internal-error abort in release, per NF-6),
emits the notification event (§12.7), updates the stage and group
counters, and re-evaluates criticality and the finish condition when the
new state is `Failed`, `Exited` or `Stopped`. Keeping those checks in one
place is what makes the invariants of `lifecycle.qnt` checkable in one
place (§15.3).

### 7.2 Launch plans

A `LaunchPlan` is everything needed to start one generation, fully
rendered by the core (or by the `EvalInstance` task) beforehand:

```rust
pub struct LaunchPlan {
    argv: Vec<OsString>, exe: PathBuf, cwd: PathBuf,
    env: Vec<(OsString, OsString)>,            // complete; inherit_env already applied
    stdin: StdinMode, stdout: OutputMode, stderr: OutputMode,
    pgroup: bool, nice: Option<i32>, limits: Limits, death_signal: Option<Signal>,
    managed: Option<ManagedLaunch>,           // settings + hold to send after welcome
    pre_check: Option<CheckPlan>, ready: ReadyPlan, on_ready: Arc<[ActionPlan]>,
    settle: Duration, labels: LogLabels,      // stage/group/index for logs (O-1c)
}
```

Templates that use `pinout.instance_pid` (ready checks, on-ready actions,
steps, liveness) can't be rendered until the pid exists. They are kept as
`Deferred<Template>` and rendered by the start or stop task, against a
read-only copy of the slot's pins plus the pid.

### 7.3 The start task

`Effect::Start` runs one task per generation:

```
start_task(slot, plan, cancel):
    pre-check (with retries)      → if failed: send PreCheck(fail); return
    check cancel
    spawn (§7.4)                  → send Spawned(pid) | SpawnFailed
    spawn exit watcher (§7.5)     # independent of this task
    managed handshake, if managed (§10.1)
    readiness: ready.command attempts ‖ notify wait ‖ settle   (select! with cancel)
                                  → send Readiness(ok|fail)
    if ok: on-ready actions       → send OnReady(outcome)
```

Each step selects on its cancellation token. The core cancels the task
when:

- the exit watcher reports an exit during Starting (P-6a);
- shutdown preempts a start (C-3c);
- the slot is stopped by command.

A cancelled task stops at its next step, and kills any check command it
started (each runs in its own process group). It never touches the
instance process itself: stopping the instance is a separate `Stop`
effect, issued by the core.

### 7.4 Spawning

pinout doesn't use `tokio::process`. tokio reaps its children itself from
a SIGCHLD handler, which breaks a guarantee pinout relies on: the leader
mustn't be reaped until pinout has seen its exit, so its pgid can't be
recycled (§7.5, P-10a). Instead, `pinout::os::spawn`:

1. Builds a `std::process::Command` from the `LaunchPlan`. It sets up
   stdio pipes and, for managed groups, a `socketpair` whose child end is
   moved to fd 3 (MP-1).
2. Installs a `pre_exec` closure. The closure is `unsafe`, and it only
   makes async-signal-safe calls, through `rustix`:
   `setpgid(0,0)`, reset the signal mask and dispositions, `setpriority`,
   `setrlimit`, and `prctl(PR_SET_PDEATHSIG)` followed by
   `getppid() == pinout_pid` (§7.2 step 6). Every value it needs is
   computed *before* the fork and moved into the closure: it allocates
   nothing.
3. Calls `spawn()`. std reports exec failures through its CLOEXEC pipe, so
   `ENOENT` or `EACCES` arrive as `SpawnFailed` with the real errno.
4. Calls `pidfd_open(pid)`, wraps the fd in `tokio::io::unix::AsyncFd`, and
   moves the `std::process::Child` into the exit watcher. std doesn't reap
   on `Drop`, so the watcher alone decides when to reap.

Shell commands (checks, steps, hooks, jobs, shell variables at run time)
go through the same function with a `ShellPlan`, so they too get their own
process group, a timeout that kills the whole group, and output captured
to the log (§12.2).

### 7.5 Exit watcher

```
exit_watcher(slot, pidfd, child):
    pidfd.readable().await          # wakes within one reactor turn of exit (NF-3)
    status = waitid(P_PIDFD, pidfd, WEXITED)   # reap now, exactly once
    send Exited(slot, status)
```

- **Signals to the group** (`kill(-pgid)`) are sent by the stop task only
  while the core's slot still shows the generation as running. The core
  learns of the reap and the signal stops in one step, because `Exited` is
  sent right after the `waitid`. A stop task that is told the process has
  exited (through a `watch` channel the watcher sets before reaping) stops
  sending group signals (P-10a).
- **Individual signals** use `pidfd_send_signal`, which can't hit a
  recycled pid.
- An `Exited` event is the only way a slot leaves `Ready`, `Starting`,
  `Stopping` or `Detached`. That makes "no launch while the previous
  generation lives" (P-10c) a property of the core: `Start` is only issued
  from states that can only be reached after `Exited`. `lifecycle.qnt`
  checks this as `atMostOneLive`.

### 7.6 The stop task

`Effect::Stop` runs §7.5's algorithm. Waits are
`select!(exited.changed(), sleep(wait))` on the watcher's `watch`
channel. A failed step is logged and the next one runs (P-8c). The
grace kill and the "unkillable" outcome follow the specification.
`StopOutcome::Detached` leaves the exit watcher running. When the process
finally exits, the core moves the slot from `Detached` to `Stopped`.

### 7.7 Exit handling and restart decisions

`Core::on_exited(slot, status)` is the §7.6 algorithm, as a `match` on
`(app.state, slot.state, slot.intent, restart policy, status)`. It
produces:

- the log record;
- `RunOnStop`, and *after* `OnStopDone`, the restart decision. So on-stop
  actions always finish before any relaunch (P-7b);
- `SetTimer(Backoff)`, or a transition to `Failed`, `Exited` or `Stopped`.

`RestartHistory` is a `VecDeque<Instant>` pruned to `give_up_window` on
each event. The backoff is
`min(backoff_max, backoff_initial << (k - 1))`, computed with
`checked_shl` and saturating to `backoff_max`. Leaving `Ready` after
`backoff_reset` clears the history. The clearing is a timer set at
`Ready`, so nothing polls.

### 7.8 Criticality, degradation, finish

These are evaluated in `transition` (§7.1) and are pure functions of the
group's slot counters, which `transition` keeps up to date. Nothing is
recounted per event, so a 500-slot group costs O(1) per transition (NF-5).

- `critical = true` and a slot `Failed` → `begin_shutdown(Reason::Critical)`.
- `min_ready = N`: `ready_count < N && failed_count > 0` → shutdown.
  Slots whose intent is `StoppedByCommand`, and slots down for a rolling
  restart (`Stopping { why: Rolling }`), are excluded from the count, as
  the specification requires (S-5a, C-7h).
- `Degraded` ⇔ `failed_count > 0` over non-critical groups.
- `finish`: all listed groups have `exited + failed + stopped_by_cmd ==
  slots` and `ever_launched` is set for at least one. The exit code is
  chosen from `failed_count`.

---

## 8. Control

### 8.1 Readers

For each control queue (main and per-group, I-6) there is one
`std::thread` named `ctl:<queue>`:

```
loop {
    if shutdown_flag.load(Acquire) { break }
    match queue.remove_timeout(&mut buf, 250ms) {      // NF-4
        Ok(Some(item)) => events.blocking_send(parse(item, source)),
        Ok(None)       => continue,
        Err(e)         => { log; sleep(250ms) }        // a failing queue can't spin
    }
}
```

Parsing (§8.2) happens on the reader thread. It's pure code in
`pinout-core::control::parse`, and it gives `Command`, or a `Rejected`
command that keeps its reply target. So the supervisor only ever receives
parsed commands. Group queues add `Source::Group(g)`, and the allow-list
check runs in the core (I-6), where the policy is.

### 8.2 Commands

```rust
pub enum Command {
    Shutdown, Abort(Option<String>),
    Stop(Selector), Start(Selector), StartNew { group: Name, count: u32, overrides: Vec<(Name, String)> },
    Restart(Selector), Scale { group: Name, n: u32 }, Reload(Option<Name>),
    Status, Describe { history: bool }, LogLevel { level: Level, group: Option<Name> },
    Set { sel: Selector, pairs: Vec<(Name, String)> },
    Tap { object: Name, unordered: bool }, Untap { object: Name, unordered: bool },
    TapOutput(Selector), UntapOutput(TapId), Snapshot { object: Name, path: Option<PathBuf> },
    Approve(u64), Deny(u64),
}
```

`Command` derives `PartialEq`, which is what merging uses (C-3b).

### 8.3 The scheduler

```rust
pub struct Scheduler {
    per_slot: HashMap<SlotId, SlotOps>,          // current + FIFO pending (C-3a)
    locks: HashMap<Feature, FeatureLock>,        // Reload, Tap(object), Snapshot(object), …
    commands: Slab<CommandRun>,                  // reply target, remaining ops, results
}
struct SlotOps { current: Option<Op>, pending: VecDeque<Op> }
pub struct Op { verb: Verb, args: OpArgs, command: CommandRunId }
```

- **Dispatch** resolves the selector against current slots (§8.4), then
  creates one `Op` per slot. An `Op` equal (verb and args) to the slot's
  `current`, or to the last `pending`, is dropped and logged (C-3b). The
  command's `remaining` counts only the `Op`s it really queued.
- **Running an `Op`** turns it into slot transitions and effects: a `stop`
  is a `Stop` effect plus `intent = StoppedByCommand`. An `Op` completes
  when the slot reaches the state its verb targets. That is checked in
  `transition`. When `remaining` reaches 0, the command's reply is sent.
- **Group restarts** become a `Rolling` run (§7.7 of the spec) that queues
  one batch's `Op`s at a time. The run is itself a `CommandRun` child, so a
  `restart server` reply comes when the last batch is done.
- **Shutdown** clears every `pending`, logging each dropped command and
  replying `ok:false, "dropped: shutdown"`. It cancels starts, and lets
  stops run (C-3c). A `restart` caught in its stop phase has its
  `AfterStop::Relaunch` rewritten to `Nothing`.
- **Feature locks** serialise slotless commands. `reload` uses the reload
  machine's own queue instead (§9).

### 8.4 Replies

`ReplyTo { queue: String, id: Option<u64> }`. Replies go through a
`ReplyWriter` on the blocking pool. It keeps up to 32 open reply queues in
an LRU, opened write-only. A failed write is logged and dropped (§8.3).
`accepted` is sent when the command is dispatched, and `done` when its
`CommandRun` completes.

### 8.5 Signals

`tokio::signal::unix` streams for TERM, INT and HUP become
`Event::Signal`. SIGPIPE is set to `SIG_IGN` at startup, before the runtime
is built (C-6). The §8.7 table is one `match` in the core.

---

## 9. Reload

```
ReloadMachine { current: Option<ReloadRun>, queued: Option<ReloadRequest> }

ReloadRun { id, scope: Option<GroupId>, diff: Diff, phase: Phase, waiting: WaitSet, origin }
Phase = Load → CreateObjects → Install → RemoveGroups → Roll(group…) → Scale → AddGroups
        → Settle → DestroyObjects → InstallStageOrder → Done
```

- **Load** is an effect: `LoadReload` reads and validates the files on the
  blocking pool, reusing the same `pinout-core` pipeline as `run` with the
  original command-line vars. The result comes back as `ReloadLoaded`.
- **Diff** (pure, `pinout-core::reload::diff`) compares two models by name.
  A group's fingerprint is a `blake3` hash of its canonical
  serialisation, with templates rendered at group level and `instances`
  left out (§9 step 2). Objects are compared with `dyn_eq` on their
  options, plus the physical name.
- **The phases are those of `spec/reload.qnt`.** `Settle` waits until no
  slot touched by the reload is starting, or stopping with a relaunch to
  follow. `DestroyObjects` waits until no installed definition and no live
  process references the object. That is the `canDestroyDone` guard that
  the model's `rl_two` counterexample led to (C-7g).
- **Installing definitions.** `Core::model` is swapped at `Install`. Each
  slot carries a `DefVersion`, so a slot can tell which definition it runs,
  and the rolling phase skips slots that relaunched under the new one in
  the meantime (§9 item 5).
- **Batch size** is `max(1, min(batch, instances − min_ready))` (C-7h). It
  is computed in one function, `effective_batch`, that the conformance
  tests compare with the model's `effBatch` (§15.3).
- **Queuing.** A reload request during a run sets `queued`, and further
  requests merge into it. When the run reaches `Done`, a queued request
  starts with a fresh `Load`. Shutdown drops both (§9 item 5).

---

## 10. Managed processes

### 10.1 The channel task

One task per managed generation owns the parent end of the socketpair as a
`tokio::net::UnixStream`, with a `LinesCodec` limited to 16 KiB
(`tokio-util`). It:

- runs the handshake: waits up to 10 s for `hello`, replies `welcome 1`,
  then sends the settings, `hold` if the slot is held, and `settings-end`
  (§10.3);
- parses incoming lines into `ManagedIn` and forwards them as events. A
  token bucket (50 per second) drops and counts excess messages (MP-6).
  Unknown verbs are logged once per instance;
- writes `ManagedOut` messages it receives on its own `mpsc` from the
  executor (`Effect::ManagedSend` routes there by `SlotRef`);
- reports EOF without exit as `ManagedIn::Eof` (§10.1).

### 10.2 Settings, hold and outstanding messages

All of this state lives in the core, in `Slot::managed`:

```rust
pub struct ManagedRt {
    caps: Caps,                                   // from hello
    desired: IndexMap<Name, Tagged>,              // §10.3: updated when a set is sent
    held: bool,
    outstanding: HashMap<MsgId, Outstanding>,     // set/hold/release awaiting ack
}
struct Outstanding { msg: ManagedOut, revert: Revert, deadline_epoch: Epoch, command: Option<CommandRunId> }
```

- **Sending** `set`, `hold` or `release` updates `desired` or `held` at
  once, records an `Outstanding` with a 10 s `SetTimer`, and emits
  `ManagedSend`.
- **`ack`** removes the entry. **`nack`**, or the timer firing while the
  generation is still live, applies `revert` and fails the command.
- **Relaunch** builds `ManagedLaunch` from `desired` and `held`, and
  completes every outstanding entry of the previous generation as
  delivered. This is the "relaunch delivers the desired values" rule. The
  tap model found that relaunching with the last *acknowledged* values
  breaks ordering, so the conformance tests replay `tap.qnt` traces that
  include restarts against this code (§15.3).

### 10.3 Liveness

`[process.X.liveness]` sets a repeating `SetTimer(Ping)`. Each tick sends
`ping <id>` and sets a `PongDeadline` timer. A `pong` cancels the deadline
(by bumping its epoch). A deadline that fires enqueues a `restart` `Op`
for the slot, with source `liveness` (MP-8).

### 10.4 Taps

A tap is a small state machine in `TapTable`, keyed by the queue's
`ObjectId`. Its phases mirror `spec/tap.qnt`:

```
Tap:   Check → CreateRt(T, C) → StartTee → Switch(writers → T; await acks) → Active
Untap: ordered:   Hold(await acks) → Drain(T empty ∧ tee idle) → Switch(back) → Release → StopTee → DestroyRt
       unordered: Switch(back; await acks) → Drain → StopTee → DestroyRt
```

- Checks (MP-9a): every writer group (from `writes`, I-2) is managed, and,
  unless the tap is `unordered`, every running writer slot declared `hold`.
- **Which settings to switch** is decided at validation: each managed
  group records which of its `settings` templates reference which object
  (`SettingRefs`). A tap on `q` sends `set <id> <name> <T>` for each
  setting that references `q`.
- **Run-time objects** T and C are recorded in the manifest before they
  are created, and removed from it after they are destroyed (SO-5).
- **Drain detection.** The tee reports `TeeIn::Idle` once it has had
  nothing in hand for 2 consecutive empty removes after `T.count() == 0`.
  The core advances `Drain` only on that event. A writer slot that
  restarts mid-sequence relaunches with `desired` (§10.2), which already
  points where the sequence put it.

### 10.5 The tee

`pinout tee` is a separate mode of the binary. It's single-threaded, uses
blocking libshr calls only, and has no tokio:

```
loop {
    if term_flag { finish the item in hand; break }
    item = from.remove_timeout(&mut buf, 250ms)?                 // NF-4
    for q in to   { loop { if q.addv_timeout(item, 250ms)? { break } if term_flag … } }   // back-pressure
    for q in copy { if q.addv(item).is_err_full() { drops[q] += 1 } }
    every 1 s or on idle: write "drops q=n …" and "idle" lines to stdout
}
```

Its stdout is a managed-style status line stream that the supervisor
reads, as with any instance. The tee runs as a hidden internal slot of a
built-in group `pinout.tee`, which has `restart = "always"`, so it gets
supervision, stop sequences (`terminate`, then `kill` after 10 s) and
logging for free. Hidden slots are excluded from selectors, `status`
groups and stage ordering, and are shown under `internal` in `describe`.

---

## 11. Blackboard features

- **Seeding** (`board::seed`) converts TOML or JSON values to
  `SeedValue::{Utf8(String), Vector(Vec<String>), Raw(Type, Vec<u8>)}`,
  using the §11.1 table. Compact JSON with sorted keys is produced by
  `serde_json` over a `BTreeMap` conversion, so the bytes are
  deterministic. Golden tests pin the exact bytes. Seeding runs in the
  `CreateObjects` effect, right after each map is created, so a failure
  rolls back like any creation failure (exit 2).
- **Snapshots** (`board::snapshot`) run on the blocking pool. They use the
  key scan (`cfg(libshr_key_scan)`), write `<path>.tmp.<pid>`, `fsync`,
  and rename. Encoding: UTF-8 strings as JSON strings, vectors as arrays,
  anything else `{base64, type}`. A property test checks that seeding from
  a snapshot and snapshotting again gives byte-identical entries.
- **`pinout map`** is synchronous CLI code with no tokio runtime and no
  supervisor involvement:
  1. resolve the target (§14.2);
  2. read the manifest;
  3. apply the access guard (§11.3) from `PINOUT_INSTANCE`, `PINOUT_GROUP`
     and the manifest's `access` lines;
  4. open the map and do one call.

  The guard function `board::access(group, map, op, &manifest) ->
  Result<(), Denied>` is shared with the MCP tools (BB-9).
- **`max_runtime`** is a slot timer set at `Spawned`. When it fires on a
  slot that is `Starting` or `Ready`, the core issues a `Stop` with
  `AfterStop::CountFailure` (§11.4).
- **Finish** is §7.8.
- **Fan-outs** are tees (§10.5) with several `--to` and `--copy` outputs,
  started in the `CreateObjects` phase's continuation, and stopped after
  the last stage. At that point the core sends `StopTee` with a 5 s drain
  allowance (the tee drains until `from` is empty or 5 s have passed, then
  exits).
- **Eviction warning, `when_full`** are validation (`check` item 10) and an
  option on `MapKind` (`fail` maps to libshr's fail-when-full mode).

---

## 12. Observability

### 12.1 Logging

`tracing` with one `Registry`, plus:

- a `reload::Layer<EnvFilter>` for `loglevel` (O-1f). Per-group levels are
  filter directives on the `group` field;
- a redaction layer that wraps the writer and applies the `SecretSet`
  (§5.4);
- one output layer chosen by `[app.logging].output`: console, file
  (`file-rotate`), syslog (`syslog` crate, facility and ident from config),
  journald (`tracing-journald`) or none. Text or JSON formatting is
  `tracing-subscriber`'s `fmt` with a custom `FormatEvent` for the §12.1
  text layout.

Instance events go through the `slot_span!` macro, which builds a span with
`stage`, `group`, `index` and `pid` (O-1c). Output lines from children are
logged inside that span.

### 12.2 Child output

One reader task per piped stream. It reads 64 KiB chunks, splits them into
lines (handling partial lines and over-long lines as in §12.2), and sends
`LogLine { slot, stream, bytes }` to the **log writer task** through a
bounded `mpsc` of 4096. When `try_send` fails, the reader increments its
`AtomicU64` drop counter, and never blocks on it (O-2c). The log writer
emits the summary line once it catches up. Output taps (I-4) are a
`broadcast` subscription inside the log writer: matching lines are copied
with a non-blocking `addv` to the tap queue. File outputs (`output = path`)
bypass the channel and write directly with their own rotation.

### 12.3 Status, describe, HTTP

- `Core::status(&self, now) -> StatusDoc` and `Core::describe(&self, now,
  history) -> DescribeDoc` are pure and `serde::Serialize`. The supervisor
  builds them when asked, either by an `Event::Query(kind, oneshot)` from
  the HTTP task, or by the `status`/`describe` commands.
- Building a document for 500 slots must take under 5 ms, since it runs on
  the supervisor. A benchmark (`criterion`) tracks this.
- **Object metrics** (I-3) come from a sampler task, every
  `sample_interval`. It calls `DynKind::metrics` on the blocking pool, and
  sends the samples to the supervisor, which keeps them in per-object ring
  buffers of 60.
- **HTTP** is a hand-written HTTP/1.1 server over `tokio::net::TcpListener`
  (§12.4). It reads one request line and headers (8 KiB cap, 5 s timeout),
  routes on method and path, writes a response, and closes. That's about
  200 lines, with no framework dependency (G3).

### 12.4 Notifications and event hooks

`Effect::Notify(ev)` goes to a notifier task. It writes the §12.7 vector to
the notify queue with non-blocking `addv` (counting drops), and dispatches
`on_event` hooks: each hook has a `busy` flag and a `coalesced` counter,
so at most one run is in flight per hook (O-7b).

---

## 13. Host integration

| Concern | Module | Notes |
|---|---|---|
| Limits, env (H-3) | `host::limits` | `rustix::process::setrlimit`; `std::env::set_var` is `unsafe` in edition 2024, so `[app.env]` is applied in `main` **before** the tokio runtime and any thread start. |
| Hooks (H-4) | `host::hooks` | Shell plans (§7.4); `at_start` runs before `CreateObjects`. |
| Jobs (H-5) | `host::jobs` | `tokio::time::interval_at(running_at + interval, interval)` with `MissedTickBehavior::Skip`; `busy` flag skips overlapping ticks (H-5a). |
| Watches (H-6) | `host::watch` | Poll loop per watch; `(dev, ino, mtime, size, readlink)` fingerprint; settle timer; injects a `Command` with `Source::Watch`. |
| Daemon (H-7) | `host::daemon` | Double fork with `rustix`, **before** the tokio runtime is built (forking a multi-threaded process is unsafe). §6.2 step 3 is therefore ordered so that validation (single-threaded, no runtime) finishes first. |
| systemd (H-8) | `host::systemd` | `sd-notify`; the watchdog ping is a supervisor timer, so a wedged supervisor stops petting it. |
| Lock (H-1, P3) | `host::lock` | The link-count algorithm of §13.7. |

**Startup ordering in `main`.** Order matters because of `fork` and
`set_var`:

```
main():
    parse CLI (clap)                                   # exit 64 on usage error
    install panic hook; ignore SIGPIPE
    load + validate (pinout-core; ShellRunner = blocking std::process)  # exit 1
    daemonize if --daemon; write pid file
    apply [app.limits], [app.env]                      # still single-threaded
    build tokio runtime (2 workers); runtime.block_on(run(app))
```

---

## 14. Errors, exit and cleanup

### 14.1 Error types

| Layer | Type | Notes |
|---|---|---|
| `shr` | `ShrError`, `MapError` | §4.3 |
| core | `EvalError`, `Diag`, `Rejection` | values; never panics |
| runtime | `RuntimeError` (thiserror enum) | each variant states whether it is fatal (→ abort, exit 2) or local (→ logged, slot or command fails) |
| CLI edge | `anyhow::Error` | only in `main` and the `ctl`/`list`/`clean`/`map` subcommands |

`ExitCode` is an enum with the values of §15.1, and `main` maps outcomes
to it in one place.

### 14.2 The shutdown path

`Core::begin_shutdown(reason)` is the only way into `Stopping`. It is
idempotent: a second call keeps the most severe exit code and changes
nothing else. Escalation (C-6a) is a separate entry point,
`Core::escalate()`. Every exit route, including internal errors and task
panics, calls one of these two. The supervisor loop exits only on
`Effect::Exit`, which the core emits after `ObjectsDestroyed`. So "objects
destroyed before exit" holds on every path the process survives (NF-7).

### 14.3 Panics

- `main` installs a panic hook that writes a clear message and exits.
  Before the `CreateObjects` effect, that's the whole story (NF-6a).
- After that point, `#![deny(clippy::unwrap_used, clippy::expect_used,
  clippy::panic, clippy::indexing_slicing, clippy::arithmetic_side_effects)]`
  holds in `pinout-core`, `shr` and the runtime modules. Initialization
  code (`main.rs`, `init/`) has a module-level `allow` with a comment.
- Tasks are spawned through `exec::spawn(name, fut)`. It wraps the future
  in `AssertUnwindSafe(..).catch_unwind()` and turns a panic into
  `Event::TaskPanicked(name)`, which the core turns into
  `begin_shutdown(InternalError)`. The supervisor task itself runs inside
  the same wrapper, and a panic there leaves `main` with the `Core` lost.
  So `main` holds the last manifest copy, an `Arc<Mutex<Manifest>>`
  updated by `WriteManifest`, and runs an **emergency cleanup**: send
  SIGKILL to every process group in the manifest's pid list, destroy the
  manifest's objects, exit 2. That path needs no supervisor.

### 14.4 The manifest as a recovery record

The manifest (§5.5) also lists each live instance's pid and pgid (a
`proc <group> <index> <pid>` line, rewritten on spawn and reap, at most
once per 100 ms and coalesced). That serves the emergency cleanup above.
It also makes `clean` cheaper than scanning `/proc/*/environ`, which stays
as the fallback for processes the manifest missed. This adds a line type to
§5.5 (see §17).

---

## 15. Testing

### 15.1 Unit tests (`pinout-core`, `shr`)

- Config golden tests, and one negative test per diagnostic `code`,
  enforced by a test that walks `CODES` (§5.2). Diagnostics are snapshotted
  with `insta`.
- Variable table tests for every rule in §4.4, as listed in spec §16.
- `proptest` for templates and expressions (§5.3), seeds and snapshots
  (§11), the control-line parser (round trip of percent-encoding), and the
  managed-line parser.
- `shr` tests against real `/dev/shm`, with names
  `pinout_test_<pid>_<n>`, and a drop guard that destroys them.

### 15.2 Core state-machine tests

Because the core is pure (§1), most supervisor behaviour is tested without
processes:

```rust
let mut h = Harness::new(config!(r#" … "#));     // virtual clock, fake ids
h.command("restart server");
h.expect(Effect::Stop { slot: s(0), .. });
h.event(Exited(s(0), exit(0)));
h.advance(Duration::from_secs(1));
h.expect_state(s(0), "starting");
```

The `Harness` has a per-effect auto-responder (for example "every `Start`
succeeds after 2 s"), so a scenario only scripts its interesting events.
Most of the spec §16 scenarios run here first, in milliseconds.

### 15.3 Conformance with the Quint models

The three models are not only design aids. They are also test oracles:

1. **Invariants as Rust checks.** Every invariant of `lifecycle.qnt`,
   `reload.qnt` and `tap.qnt` has a Rust function over `Core` with the
   same name (`atMostOneLive`, `minReadyKept`, `fifoPerWriter`, …). In
   debug builds, `Harness` calls them all after every event.
2. **Trace replay.** `quint run --mbt --out-itf` produces random traces
   from each model. `xtask replay` maps each model action to an `Event`,
   or a group of events, for the core, applies them, and checks after each
   step that the core's abstract state (an `abstract_state()` projection
   onto the model's variables) equals the trace's state. The mapping lives
   in `tests/conformance/{lifecycle,reload,tap}.rs`. CI replays a fixed
   seed set on every change, and a nightly job runs fresh seeds.
3. **Mutation parity.** The mutants listed in `spec/README.md` are
   re-created as `cfg(mutant = "...")` switches in the core. CI checks
   that each one fails at least one conformance test, as each failed the
   model. A mutant that doesn't fail means the conformance mapping lost
   coverage.

This is what ties the implementation to the reasoning in the models, rather
than leaving the models as documentation.

### 15.4 Integration tests

As spec §16, with `pinout-testproc` (`tests/testproc`). Each test gets a
unique app id, `/dev/shm` names, and a `tempfile` work dir. A `Run` helper
starts `pinout run`, tails its JSON log to wait for events (with timeouts,
no sleeps), and on drop SIGKILLs it and runs `pinout clean --force`, so a
failing test leaves nothing behind. These are `#[ignore]` by default, and
CI runs them with `--include-ignored` on native x86_64 and aarch64 runners
(NF-8c).

### 15.5 Performance checks

- `bench/start500`: 500 instances of `/bin/sleep`, no checks. Asserts less
  than 5 s to Running, and less than 50 MB RSS for pinout (NF-5a).
- Exit latency: the testproc exits, and the time to the `exited` log
  record must be under 50 ms at p99 (NF-3).
- Idle CPU: `/proc/self/stat` utime+stime over 10 s idle with 100 objects
  must be under 0.5 % (NF-4).

---

## 16. Module map

| Requirement area | Spec | Code |
|---|---|---|
| Config (CFG) | §3 | `pinout-core::{raw, validate, model, diag, schema}` |
| Variables (NS) | §4 | `pinout-core::vars::{scope, eval, draws, template, expr, builtins, secret}` |
| Objects (SO) | §5 | `shr::{queue, map, kind}`; `pinout-core::objects`; `pinout::objects` (create/destroy/manifest effects) |
| Stages, lifecycle (ST, P) | §6, §7 | `pinout-core::{app, slot, stage}`; `pinout::{os::spawn, os::pidfd, task::{start, stop, exit}}` |
| Supervision (S) | §7.6 | `pinout-core::slot::restart`, `pinout-core::critical` |
| Control (C) | §8 | `pinout-core::control::{parse, select, sched}`; `pinout::control::{reader, reply}` |
| Reload (C-7) | §9 | `pinout-core::reload::{diff, machine}`; `pinout::reload` (load effect) |
| Managed (MP) | §10 | `pinout-core::managed::{proto, settings, tap}`; `pinout::managed::channel`; `pinout::tee` |
| Blackboard (BB) | §11 | `pinout-core::board::{seed, access, finish}`; `pinout::board::{snapshot, map_cli, fanout}` |
| Observability (O, I) | §12 | `pinout::observe::{log, output, http, notify, sample}`; `pinout-core::status` |
| Host (H) | §13 | `pinout::host::{limits, hooks, jobs, watch, daemon, systemd, lock}` |
| CLI | §14 | `pinout::cli::{run, check, ctl, list, clean, status, map, tee, schema}` |
| Robustness (NF) | §15 | `pinout::exec` (spawn wrapper), `pinout::emergency`, lints in `Cargo.toml` `[workspace.lints]` |

**Build order** follows the milestones (§17 of the spec). The core grows
first in each milestone, with harness tests, and the runtime is wired to it
after:

| Milestone | Core first | Then runtime |
|---|---|---|
| M1 | — | `libshr-sys`, `shr`, CI on both architectures |
| M2 | `raw`, `validate`, `vars`, `diag`, `check` printing | `pinout check` |
| M3 | `app`, `slot`, `stage`, `critical`, harness + lifecycle conformance | spawn, pidfd, start/stop tasks, logging, output |
| M4 | `control`, `sched` | readers, `ctl --no-wait`, `list`, `clean`, signals, health, jobs, hooks, daemon |
| M5 | `reload`, `board`, `status`; reload conformance | replies, maps, snapshots, `pinout map`, notifications, systemd, fan-out |
| M6 | `managed`, `tap`; tap conformance | channel task, tee, output taps, group control queues |
| M7 | as needed | overlays, approval, MCP, lock, read-only maps |

---

## 17. Refinements made to the specification

These follow from the design, and were applied to SPECIFICATION.md (Draft
2, 2026-12-12) in the sections named. None changes externally visible
behaviour, except the third (one new manifest line type).

1. **§1.1 workspace:** added the `pinout-core` crate (pure core) and
   `xtask`. Module names change accordingly (§16).
2. **§1.4 `Queue`:** the remove buffer moves out of the handle into
   `RecvBuf`, with `ItemRef` for copy-free forwarding. Handles stay
   `!Sync`, with one handle per thread.
   `ObjectKind` gets an object-safe twin `DynKind` and a `KINDS` registry
   (§4.4).
3. **§5.5 manifest:** add `proc <group> <index> <pid>` lines for
   emergency cleanup and a faster `clean` (§14.4).
4. **§7.2 / §1.3:** state that children are spawned with `std::process`
   plus pidfds, never `tokio::process`, and why (§7.4).
5. **§6.2 step 3:** daemonizing happens before the async runtime starts.
   Validation therefore runs single-threaded, with blocking shell
   variables (§13).
6. **§10.8 tee:** the tee reports drop counts and an `idle` marker on
   stdout, which untap's drain step relies on (§10.4).

## 18. Design risks

| Risk | Mitigation |
|---|---|
| `sh_vec_s` layout or memory-ordering differences on aarch64 | Layout tests per target; native aarch64 CI from M1 (NF-8c). |
| Conformance mapping drifts from the models | Mutation parity (§15.3) fails CI when the mapping loses power. |
| The supervisor becomes a bottleneck at 500 slots | O(1) counters per transition (§7.8); status build benchmark (§12.3); heavy work never on the supervisor. |
| `Draws` mutex as hidden shared state | Only counters and cycles; no I/O under the lock; the inline fast path avoids it for most groups (§5.4). |
| libshr additions (key scan, notification, fail-when-full, read-only open) arrive with different APIs | Confined to `shr` behind `cfg`s detected by `build.rs` (§3); pinout code calls only `shr`. |
| Pre-exec code that allocates or deadlocks | Values computed before fork; only `rustix` raw calls inside; a test that spawns 1,000 children concurrently with heavy logging, to shake out deadlocks. |
