# pinout — Design

Status: Draft 2 · 2026-12-17 (brought into line with the implementation)
Requirements: [REQUIREMENTS.md](REQUIREMENTS.md) · Specification:
[SPECIFICATION.md](SPECIFICATION.md) · Models: [../spec/](../spec/README.md)

The requirements say *what* pinout must do. The specification says *how it
behaves*: config format, lifecycles, protocols and commands. This document
says **how the Rust code is built to behave that way**: crates and modules,
the main types, which task owns which state, how the event loop runs, how
each specified algorithm maps onto code, and how the code is tested against
the specification and its Quint models.

Section references like §7.5 point to the specification. IDs like `P-8`
point to the requirements. This draft describes the code as it was built.
§17 lists what changed between the first draft and the implementation, and
what the design named that was not built.

---

## 1. Design principles

1. **A pure core, an effectful shell.** Every decision pinout makes is
   taken in a synchronous state machine, `pinout-core`. It doesn't do I/O,
   read the clock or spawn tasks. It takes an `Event` and the current
   time, updates its state, and returns a list of `Effect`s. The runtime
   (`pinout`) performs those effects and turns their results into new
   events. This is the shape of the Quint models, too: a state, actions,
   and invariants over the state. So the models' properties can be checked
   directly against the Rust core (§15.3). Whatever the core must learn
   from outside while it validates or evaluates (files, the environment,
   the host name, shared objects, shell commands) it asks of a `Host`
   trait, which the binary implements for real and tests implement in
   memory (§5.6).
2. **One owner for mutable state.** The core lives inside a single tokio
   task, the *supervisor* (§1.3). Nothing else holds a reference to it.
   There is one documented exception: the counter and cycle draws
   (§5.4).
3. **Nothing blocks the supervisor.** Anything that can wait runs in a task
   or on a thread, and reports back through an event. That includes spawning,
   checks, shell commands, libshr waits and file I/O.
4. **Generations make late news harmless.** Every event about a process
   carries the slot and the generation it belongs to. The core drops events
   whose generation isn't current. Timers carry an epoch, so a timer that
   was replaced and fires anyway does nothing.
5. **Errors are values after initialization.** Before the first object is
   created, `main` may panic with a clear message (NF-6a). After that, every
   fallible path returns `Result`, and the lints that forbid panicking calls
   are denied (§14.3).
6. **`unsafe` lives in two places**: `libshr-sys`/`shr` (FFI) and
   `pinout::os` (pre-exec setup, pidfds, signals, limits), as NF-2 requires.
   `unsafe_code` is denied for the workspace and allowed only in those
   three places. Every `unsafe` block carries a `// SAFETY:` comment.

---

## 2. Workspace

```
pinout/
+-- Cargo.toml              # workspace; edition 2024; rust-version = "1.85";
|                           #   license = "MIT OR Apache-2.0"; [workspace.lints]
+-- clippy.toml             # tests may unwrap, expect, panic and index
+-- libshr.rev              # the libshr tag and commit pinout is built against
+-- crates/
|   +-- libshr-sys/         # raw FFI, build.rs (static link, version, feature cfgs)
|   +-- shr/                # safe wrapper: Queue, Map, ObjectKind, registry
|   +-- pinout-core/        # pure: config, vars, validation, state machines
|   +-- pinout/             # binary: runtime, OS, I/O, CLI
|       +-- tests/it/       # integration scenarios (sec. 15.4)
+-- tests/testproc/         # the `pinout-testproc` helper binary
+-- xtask/                  # ci gate, traceability, libshr build, trace replay,
|                           #   mutants, schema and reference generation
+-- fuzz/                   # cargo-fuzz targets (its own workspace, nightly)
+-- examples/               # example applications, run by the integration tests
+-- spec/                   # the Quint models
```

**Dependency graph**

```
libshr-sys <--- shr <--------- pinout ------> pinout-core <--- xtask
                 ^                                 ^
                 |                                 |
                 +-------- pinout-testproc         +---------- pinout-fuzz
```

`pinout-core` depends on `toml_edit` (parser only), `serde`, `serde_json`
(with `preserve_order`), `indexmap` and `thiserror`. It does **not** depend
on `shr`, `tokio`, `libc` or `std::process`, and it reads no clock: time
enters only as the `now` argument of `Core::handle` (§6.2). It keeps its
own small table of object kinds and their option keys (`objects.rs`); the
binary maps a validated object onto `shr`'s kind registry when it creates
it. Because the core links no C code, its tests, the fuzz targets and
`xtask` build without libshr.

`shr` depends on `libshr-sys`, `libc`, `thiserror`, `serde`, `toml` and
`schemars` (the last three for the kinds' typed options, §4.4). `pinout`
depends on `pinout-core`, `shr`, `clap`, `serde_json`, `libc`, `thiserror`
and `tokio` (features `rt-multi-thread`, `macros`, `signal`, `time`,
`net`, `sync`, `io-util`; never `process`, §7.4). System calls go through
`libc` in `pinout::os`.

Splitting the core into its own crate is a refinement of spec §1.1 (see
§17): crate boundaries are the only way the compiler can enforce that the
core stays pure.

**Cargo features** (on `pinout`):

| Feature | Default | Effect |
|---|---|---|
| `p2` | on | The P2 subcommands (`status`, `describe`, `schema`, `map`, `tee`), control commands and the HTTP documents. A build without it has them in `--help` and refuses them with a message. Config keys are not gated. Off gives the P1-only build that the CI gate compiles and tests. |

`p2` is the only feature. The first drafts also declared `journald`,
`head-age` and `skiplist`; nothing was ever conditional on them, and they
have been removed. journald output is always compiled in (§12.1): it is
a datagram to a socket and needs no dependency. Head-item age follows the
library, not a feature: it is detected at build time
(`cfg(libshr_q_head)`, §3). The skiplist kind is not wired (§4.4).
There is no `bindgen` feature (§3).

**Targets.** `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` are
first-class (NF-1, NF-8c). The CI workflow runs the gate on both and builds
a static `x86_64-unknown-linux-musl` binary (NF-1a), with libshr built for
musl the same way.

---

## 3. `libshr-sys`

- **Declarations** are written by hand from `shared.h`, `shared_q.h` and
  `shared_map.h` (spec §1.4), for libshr 0.20.0. There is no `bindgen`
  feature and no job that diffs the declarations against the headers;
  the revision in `libshr.rev` pins what they were written from.
- **`sh_vec_s` differs by architecture.** On x86_64 it has a leading
  `uint32_t` pad before `type`, and elsewhere it doesn't. The declaration is
  `#[repr(C)]` with a `#[cfg(target_arch = "x86_64")]` pad field. Either
  way the struct is 24 bytes with `len` at offset 8 and `base` at 16, and a
  unit test asserts that. This layout is one reason aarch64 CI is
  mandatory.
- **Item buffers belong to the caller.** `shr_q_remove*`, and every map
  call that returns a value, take a `void **buffer` and a `size_t *size`.
  libshr allocates or grows that buffer with `malloc`/`realloc`. So the
  buffer is the caller's to keep and to `free`.
- **`build.rs`**:
  - finds libshr through `LIBSHR_DIR` (a tree with `lib/libshr.a`,
    `include/` and a `VERSION` file) or, without it, in the usual system
    library directories. There is no `pkg-config` lookup. `cargo xtask
    libshr` fetches and builds the pinned revision;
  - links `libshr.a` statically, plus `atomic`, `rt` and `pthread`
    (NF-2a);
  - `LIBSHR_DYNAMIC=1` links the shared library instead, for development;
  - reads the version from `LIBSHR_DIR/VERSION` and exposes it as
    `env!("LIBSHR_VERSION")`. A system-wide library without that file
    reports `unknown`; there is no git-describe fallback;
  - checks that the library defines the symbols every supported libshr
    has, and fails the build with a message if it doesn't;
  - looks for the symbol of each optional feature in the library file and
    emits one `cfg` per feature found: `libshr_key_scan`, `libshr_notify`,
    `libshr_when_full`, `libshr_ro_open`, `libshr_q_head`. Through
    `links = "shr"` the list reaches `shr`'s build script, which repeats
    the `cfg`s for its own code. libshr 0.20.0 provides all five. Code
    that needs a missing feature is compiled out, and reports
    `SH_ERR_NOSUPPORT` or an absent metric at run time.

---

## 4. `shr`: safe libshr

### 4.1 Handles

```rust
pub struct Queue { raw: NonNull<sys::shr_q_s>, name: String, mode: Mode }
pub struct Map   { /* raw handle, name, read-only flag */ }

unsafe impl Send for Queue {}   unsafe impl Sync for Queue {}
unsafe impl Send for Map {}     unsafe impl Sync for Map {}
```

Handles are `Send` **and** `Sync`. libshr 0.20.0 documents that one handle
may be used by any number of threads at once, on three conditions, and the
types enforce each of them statically:

- *each thread has its own buffer*: the buffer is a separate `RecvBuf`
  (§4.2), taken by `&mut`;
- *the handle is closed only after every other thread has finished with
  it*: closing happens in `Drop`, which needs ownership;
- *likewise for destroy*: `Queue::destroy(self)` and `Map::destroy(self)`
  take the handle by value.

Sharing has one cost: while a thread is blocked in a timed call, the
handle keeps the old mappings made as the object's memory grew. That is
address space only, released when the handle is next idle. So a thread
that blocks for long periods (a control reader, the tee) still opens a
handle of its own, which is cheap (one `mmap`).

- `Drop` **closes** a handle. It never destroys the object. Destruction is
  always explicit: `Queue::destroy(self)`, or `shr::destroy(kind, name)`
  by name. That keeps cleanup an explicit path (§15.2), never a side
  effect of unwinding.
- Open modes: `Mode::{Read, Write, ReadWrite}` for queues. Maps have
  `Map::open_read_only` under `cfg(libshr_ro_open)` (BB-11).
- **Opening a foreign file.** A name that exists but is not an object of
  the kind being opened is refused before libshr maps it (`not_foreign`,
  using the kind's read-only validity check). libshr 0.20.0 would refuse
  it too, but on some failure paths for a file that is no libshr object at
  all it does not release the file descriptor; the check works around
  that.

### 4.2 Buffers and items

```rust
pub struct RecvBuf { /* malloc'd by libshr, grown with realloc */ }   // freed with libc::free

pub struct ItemRef<'b> {                        // borrows the RecvBuf
    pub ty: Type,
    pub fields: Fields<'b>,                     // one or more (Type, &'b [u8])
    pub timestamp: Option<SystemTime>,          // queues only
}
pub struct Item { pub ty: Type, pub fields: Vec<(Type, Vec<u8>)>,
                  pub timestamp: Option<SystemTime> }

impl Queue {
    pub fn add(&self, data: &[u8]) -> Result<(), ShrError>;             // non-blocking
    pub fn add_timeout(&self, data: &[u8], t: Duration) -> Result<bool, ShrError>;
    pub fn addv(&self, fields: &[(Type, &[u8])], repr: Type) -> Result<(), ShrError>;
    pub fn addv_timeout(&self, fields: &[(Type, &[u8])], repr: Type, t: Duration)
        -> Result<bool, ShrError>;                                      // false = timed out
    pub fn forward(&self, item: &ItemRef<'_>) -> Result<(), ShrError>;  // as it lies in the buffer
    pub fn forward_timeout(&self, item: &ItemRef<'_>, t: Duration) -> Result<bool, ShrError>;
    pub fn remove<'b>(&self, buf: &'b mut RecvBuf) -> Result<Option<ItemRef<'b>>, ShrError>;
    pub fn remove_timeout<'b>(&self, buf: &'b mut RecvBuf, t: Duration)
        -> Result<Option<ItemRef<'b>>, ShrError>;
    pub fn count(&self) -> i64;
    pub fn idle_time(&self) -> Option<Duration>;                        // whole seconds
    pub fn head_age(&self) -> Result<Option<Duration>, ShrError>;       // cfg(libshr_q_head)
    pub fn metrics(&self) -> Metrics;
    // SO-6a: set_discard, set_limit_lifo, set_target_delay, set_level, set_time_limit
}
```

The tee forwards an `ItemRef` with `Queue::forward`, so an item crosses a
tap or fan-out with its type and vector layout unchanged and without being
copied on the heap (§10.8). `ItemRef::to_owned` gives an `Item` where one
must be kept. Each field carries its own type. libshr rejects zero-length
items, keys and fields, and so do these calls (`SH_ERR_ARG`).

`Map` has `add`, `put`, `update` (with a token), `delete` (with a token),
`remove` and `get`, each with a vector form (`addv`, `putv`, `updatev`).
The writes take no item type: a plain value is stored as `SH_OBJ_T`, and
pinout writes a single UTF-8 string as a one-field vector. `Map::get`
returns `Ok(None)` for a missing key. Under their `cfg`s there are
`Map::scan` (key scan by prefix, resumable by token), `Map::wait` and
`Map::wake` (change notification) and `Map::create_with(.., WhenFull)`.

### 4.3 Errors

```rust
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{op} {name}: {explain}")]
pub struct ShrError { pub op: Op, pub name: String, pub status: Status, pub explain: &'static str }
```

`Status` mirrors `sh_status_e`. `explain` comes from `shr_explain`, which
returns static strings. An empty timed remove is `Ok(None)`, not an error.

libshr reuses status codes, so what an error *means* is worked out from
the operation and the status together, as `ShrError::kind() -> ErrorKind`:

| Operation | Status | `ErrorKind` |
|---|---|---|
| create | `SH_ERR_EXIST` | `AlreadyExists` (a file of any kind has the name) |
| open, destroy | `SH_ERR_EXIST` | `NotFound` |
| open | `SH_ERR_STATE` | `WrongKind` |
| add and other calls | `SH_ERR_STATE` | `WrongMode` |
| non-blocking add | `SH_ERR_LIMIT` | `Full` |
| any | `SH_ERR_ACCESS`, `SH_ERR_PATH`, `SH_ERR_ARG`, `SH_ERR_NOMEM` | `Access`, `InvalidName`, `InvalidArgument`, `NoMemory` |

Map writes report their outcome in the item, and map onto `MapError`,
whose first three variants are outcomes a caller is expected to handle:

| Status | From | `MapError` |
|---|---|---|
| `SH_ERR_CONFLICT` | `add` | `Exists { current }` (the key is there; its token) |
| `SH_ERR_CONFLICT` | `update`, `delete` | `TokenMismatch { current }` |
| `SH_ERR_NO_MATCH`, `SH_ERR_EMPTY` | `update`, `delete`, `remove` | `NotFound` |
| `SH_ERR_NOMEM` | a write to a map created with `WhenFull::Fail` | `Full` |
| `SH_ERR_ACCESS` | a write through a read-only handle | `ReadOnly` |
| anything else | | `Shr(ShrError)` |

`pinout map` maps the first three to exit code 5 (§11.3).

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

// Object-safe twin, implemented for every ObjectKind by Erased<K>
pub trait DynKind: Send + Sync + Debug {
    fn kind(&self) -> &'static str;
    fn parse_options(&self, v: toml::Value) -> Result<Box<dyn AnyOptions>, OptionError>;
    fn validate(&self, opts: &dyn AnyOptions) -> Vec<OptionError>;
    fn options_schema(&self, g: &mut SchemaGenerator) -> Schema;
    fn create(&self, name: &str, opts: &dyn AnyOptions) -> Result<(), ShrError>;
    fn exists(&self, name: &str) -> bool;
    fn destroy(&self, name: &str) -> Result<(), ShrError>;
    fn metrics(&self, name: &str) -> Result<Metrics, ShrError>;
}

pub static KINDS: &[&dyn DynKind] = &[&Erased::<QueueKind>::NEW, &Erased::<MapKind>::NEW];
```

In `shr`, a new kind is one `ObjectKind` impl plus one line in `KINDS`.
`AnyOptions` is `Any + Debug + Send + Sync` with `dyn_eq` and `dyn_clone`.
`kind_by_name`, `kind_of` (which kind a name holds), `name_exists` (the
kind-agnostic check that a name is free, spec §1.5) and `destroy(kind,
name)` complete the registry. `MapKind::validate` requires `max_size` to
be 0 or a multiple of 4096 bytes, as libshr does. The core's validator
makes the same check on the resolved value
(`pinout_core::objects::MAP_SIZE_UNIT`), so that `pinout check` reports
it and no run gets as far as a failed creation (SO-6b, CLI-2).

Because `pinout-core` does not depend on `shr` (§2), a kind is known in
two places, and SO-1b's "one trait" holds for `shr` only:

- `shr::KINDS` creates, checks, destroys and samples objects. The binary
  uses it for exactly that (`pinout::objects`, `observe::metrics`,
  `RealHost::object`).
- `pinout_core::objects::KINDS` is the validator's table: the kind's name,
  whether this build can create it, and its option keys. The config schema
  (CFG-8) is generated from the core's own key table (§5.1), not from
  `DynKind::options_schema`.

So adding a kind to pinout is: the `ObjectKind` impl and its line in
`shr::KINDS`; one row in the core's table plus an options reader in
`validate`; the rows of the schema table; and the mapping from the core's
validated options to the kind's `Options` in `pinout::objects`.

The **skiplist** kind is not wired: libshr 0.20.0 provides the structure,
but `shr` has no `SkiplistKind`. The core's table lists `skiplist` with
`available: false`, so a config that names it gets the validation error
"object kind `skiplist` is not available in this version".

Kind-specific map behaviour that pinout itself uses (seed, snapshot,
`when_full`) is called on the concrete `Map` type, not through the trait.

---

## 5. `pinout-core`: configuration and variables

### 5.1 Three representations of the config

```
 TOML text --raw--> spanned tree --validate--> model::App --plan--> AppPlan, GroupPlan,
 (toml_edit)        (raw::Node,                (typed, parsed       LaunchPlan, LatePlan
                     every value                templates, Arc,     (rendered for one
                     keeps its span)            immutable)           app, group or slot)
```

- **`raw`** is a hand-written tree over `toml_edit`'s parsed document:
  `Node { span, kind }` with `NodeKind::{Str, Int, Float, Bool, Datetime,
  Array, Table}`, in which every value and every key keeps its byte span
  (CFG-2). There are no serde-derived config structs. Tables are read
  through typed readers (`TableR::text`, `int_or`, `dur`, `size_or`,
  `choice_or`, `table`, …) that report a wrong type or a missing key where
  they find it and go on; `TableR::finish` then reports every key that no
  reader asked for as `config::unknown_key`. So a single pass reports all
  the unknown keys, wrong types and missing keys of a file, not only the
  first (CFG-2a), which a `deny_unknown_fields` deserializer cannot do.
- **The key table.** `schema.rs` holds one static table, `TABLES`, of
  every table and key of the format, with each key's type, default, range
  and description. `schema::json_schema()` builds the JSON Schema that
  `pinout schema` prints (CFG-8), and `schema::reference_markdown()`
  builds the config reference that `cargo xtask gen-reference` prints
  and docs/CONFIG.md holds (NF-9), each table with an example; neither uses `schemars`. The table does not drive the
  validator: the validator's readers are code. A test
  (`crates/pinout-core/tests/schema.rs`) holds the two together in both
  directions: every key of the table is accepted by the validator, every
  key the validator reads is in the table, the schema is closed exactly
  where the validator is, and the schema accepts every example config.
- **`docschema`** builds the JSON Schemas of the status and describe
  documents (`pinout schema status|describe`, spec §12.5), by hand rather
  than from the `status` types, so that each member gets its fixed values
  and a description; the value sets come from the code where it has them
  (slot display states, tap phases, object kinds, ownership). Each schema
  has a published form, open to members added later in format version 1
  (X-4), and a strict form that refuses unlisted members. The tests
  validate every document they make against the strict form: the fixed
  documents of `observe.rs`, the 1.0 corpus (whose stored documents must
  also pass the published form), the documents of every random run of
  `core_props`, and those a running application prints over the control
  queue, the CLI and HTTP in the integration tests. A member added to
  `status.rs` without its schema fails all of them.
- **`model`** is the validated application. Names are interned into ids
  (`GroupId`, `StageId`, `ObjectId`), and templates and expressions are
  parsed. Numbers, durations and sizes are kept as fields that are either
  literal or a template (`IntField`, `DurField`, `SizeField`), each with
  its origin. A model is immutable, and it's shared as `Arc<model::App>`.
  A reload builds a new one (§9).
- **`plan`** renders model fields for one application, group or slot.
  Validation builds every plan in a dry run (CFG-10); the core builds the
  same plans for real at run time. One code path means a config that
  validates renders the same way when it runs.
- **Runtime** state (slots, pins, generations) lives in the supervisor
  core (§7).

### 5.2 Diagnostics

Validation never stops at the first error (CFG-2a). It pushes into a
`Diagnostics` collector:

```rust
pub struct Diag { pub severity: Severity, pub code: &'static str,   // e.g. "vars::cycle"
                  pub file: FileId, pub span: Option<Span>,
                  pub path: String,                                  // "process.writer.instances"
                  pub message: String, pub help: Option<String> }
```

There is one renderer, `render_plain`: the `file:line:col: path: message`
form (CFG-2), which is what `check` prints and what tests snapshot with
`insta`. Source-annotated snippets (and `miette`) were not built. Every
`code` is listed in one `const CODES` table with its severity, and a test
(`every_code_is_tested` in `tests/diagnostics.rs`) checks that each code
has a negative test (§15.1).

Validation runs the passes of §14.3 in order: `validate::read` (the tree
into the model), `validate::vars` (definitions, the global scope,
dependencies, levels, cycles, `per`), `validate::check` (the dry run and
the cross-checks). A pass whose input is broken is skipped for the
affected items only, not globally. That way, independent errors are still
reported.

### 5.3 Templates, expressions and values

```rust
pub struct Template { segs: Vec<Seg> }
pub enum Seg { Lit(String), Ref(Ref) }
pub struct Ref { pub path: RefPath, pub default: Option<String>, pub offset: usize }
pub struct RefPath { pub root: String, pub steps: Vec<Step> }   // .key, [i], trailing .length

pub enum Expr { Int(i64), Ref(RefPath), Neg(Box<Expr>), Bin(Op, Box<Expr>, Box<Expr>),
                Call(Func, Box<Expr>, Box<Expr>) }

pub enum Value { Str(String), Int(i64), Float(f64), Bool(bool),
                 List(Vec<Value>), Table(IndexMap<String, Value>) }
pub struct Tagged { pub value: Value, pub secret: bool, pub unknown: bool }   // P-11d
pub struct Rendered { pub text: String, pub secret: bool, pub unknown: bool }
```

- The parsers are hand-written recursive descent (grammars in §4.6 and
  §4.7). They are small, they give exact positions, and they don't add
  parser dependencies. Both are tested with `proptest` (NF-8b) and fuzzed
  with `cargo fuzz` (§15.1) for these properties: rendering a parsed
  literal-only template gives the input back; no input makes them panic;
  and `Expr` evaluation agrees with a reference evaluator on `i128` that
  checks for overflow.
- `unknown` exists for the dry run: a value that depends on a shell
  variable that was not run, or on a pid before spawn, is carried as
  unknown and rendered as `<unknown>`, so validation can still check
  everything around it.

### 5.4 The variable engine

**Scopes form a tree** in an arena:

```rust
pub struct Scopes { /* nodes: Vec<ScopeNode> */ }            // ScopeId = index
struct ScopeNode {
    kind: ScopeKind,                    // Global | Stage(id) | Group(id) | Instance { group, index }
    parent: Option<ScopeId>,
    pins: HashMap<PinKey, Tagged>,      // PinKey = (defining site, name) -> value (sec. 4.4)
    spawn_pins: HashMap<PinKey, Tagged>,   // values that depend on the pid; dropped at each launch
    overrides: IndexMap<String, Tagged>,   // instance only: start ... k=v (P-16)
    pid: Option<u32>,                   // bound while a process of the slot exists
}
```

Definitions stay in the model; a scope holds only what was evaluated in
it. A tool group's scope sits directly under the global scope.

**Static analysis** runs once per model (`validate::vars`):
- the dependencies of each variable, from its templates and expression;
- `level(v)` over the dependency graph (§4.3), with `Level::{Global,
  Stage, Group, Instance, InstanceSpawn}`;
- cycles reported with every variable in the cycle named (NS-7);
- `per` checked against the computed level (NS-7c);
- `instance+spawn` uses (NS-6a): `validate::check` checks every template
  against the level its field allows, so a pid used where no process
  exists yet is a validation error.

**Evaluation** is the `resolve` algorithm of §4.4, written as:

```rust
pub struct Evaluator<'a> {
    app: &'a model::App,
    scopes: &'a mut Scopes,
    draws: &'a Draws,          // counters and cycles (below)
    host: &'a dyn Host,        // shell variables, files, environment (sec. 5.6)
    mode: Mode,                // Real | DryRun { run_shell: bool }
    /* evaluation stack, secrets seen, errors */
}
impl Evaluator<'_> {
    pub fn resolve(&mut self, r: &Ref, at: ScopeId) -> Result<Tagged, EvalError>;
    pub fn render(&mut self, t: &Template, at: ScopeId) -> Result<Rendered, EvalError>;
}
```

- **Shell variables** run through `Host::run_shell`, a synchronous call
  with a timeout. `Core::new` evaluates the global, stage and group
  scopes for real, before the async runtime exists, which is fine because
  nothing else is running yet. (`pinout run` validates with shell
  variables *not* run and then builds the core, so each runs once.) At run
  time, a slot's instance scope that needs a shell or file variable is
  evaluated **off the supervisor**: the core hands the runtime an
  `EvalJob` holding a copy of the slot's scope chain
  (`Effect::EvalInstance`), the runtime runs it on the blocking pool, and
  the result comes back in `Event::SlotEvaluated` and is adopted into the
  core's scopes. Tests use `FakeHost`, a table-driven fake.
- **`Draws`** holds each counter's `next` and each cycle's index, keyed by
  `(defining site, name)`. It's the one piece of shared mutable state: a
  mutex behind an `Arc`, because an `EvalJob` runs in a task. Each draw is
  a short critical section with no I/O in it, so draws stay unique and
  never repeat (NS-3b) wherever evaluation runs. A dry run (CFG-10) uses
  `Draws::snapshot()`, a deep copy, so it consumes nothing. Across a
  reload the state is carried over by stage or group *name*
  (`Draws::for_app`), so a counter goes on where it was.
- **Fast path.** An instance scope whose variables need no shell command
  and no file (the usual case) is evaluated inline in the core, through
  the `Host` passed to `Core::handle`: only the environment, host name and
  pid are asked for, so nothing blocks. Which route a group takes is
  decided at validation, and stored as `InstanceEval::{Inline, Task}`.
- **Pins live with the slot.** The instance scope is freed when the slot
  is deleted (S-9), and kept across restarts (P-9c). After a reload that
  changed the group's definition, the slot's next launch renders a new
  plan against the new definition (`Slot::replan`) with its scope
  migrated: pins of unchanged definitions are kept.

**Secrets.** `Tagged::secret` propagates through `render` and expression
evaluation (P-11d). `Rendered { text, secret, .. }` carries the flag to
every consumer. The log (§12.1) also holds a `SecretSet`: the set of
known secret values of 4 bytes or more, each replaced by `***` wherever
it appears in a record. That is the second line of defence (§4.9). The
set is a plain ordered set searched value by value, not an automaton; it
grows when a launch plan with secret values is first seen.

### 5.5 Built-ins and the global scope

`validate::vars` implements §4.2 step by step: `[vars]` definitions, then
variable files in order, then command-line files and pairs, later wins,
and a value from a variable file or the command line is a **literal**
that replaces the definition entirely. Each definition records its source
(`VarSource`) for `check --show` and for error messages. Built-ins are a
fixed table (`vars::builtins::BUILTINS`, §4.8). `pinout.instance_pid` is
bound by the core when a generation spawns (`Scopes::bind_pid`), at level
`InstanceSpawn`.

Decisions taken here that the specification now records: a counter's
`start` defaults to 0; variable and object names match
`[A-Za-z_][A-Za-z0-9_]*`, and group, job, watch and fan-out names also
allow `-`; a physical object name is at most 255 bytes and must not start
with `pinout_`.

### 5.6 The `Host` trait

```rust
pub trait Host {
    fn env(&self, name: &str) -> Option<String>;
    fn env_all(&self) -> Vec<(String, String)>;
    fn hostname(&self) -> String;
    fn pid(&self) -> u32;
    fn read_file(&self, path: &str) -> Result<String, String>;
    fn is_file(&self, path: &str) -> bool;
    fn is_dir(&self, path: &str) -> bool;
    fn is_executable(&self, path: &str) -> bool;
    fn object(&self, physical: &str) -> ObjectProbe;     // Absent | Unverified | Present { kind }
    fn shm_free(&self) -> Option<u64>;
    fn run_shell(&self, shell: &str, command: &str, timeout: Duration)
        -> Result<ShellOutput, String>;
}
```

This is the one door from the core to the outside world, and the reason
the core needs neither `shr` nor the filesystem. `validate(input, &dyn
Host)`, `Core::new(app, &dyn Host)` and `Core::handle(now, event, &dyn
Host)` all take it. `pinout::host::RealHost` implements it with the real
filesystem and environment, `shr::name_exists` and `shr::kind_of` for
objects, `statvfs` for free space, and a blocking shell runner whose
command gets its own process group and is killed as a group on timeout.
`pinout_core::host::FakeHost` is the in-memory implementation for tests.

---

## 6. Runtime architecture

### 6.1 Tasks and threads

```
 control reader thread --+
 (1 per control queue)   | blocking send
                         v
 signals -------------> events: mpsc::Sender<Event>, capacity 4096
 timer task ---------->        |
 launch / ready / stop         v
   tasks ------------->  +-------------------------------------------+
 exit watchers ------->  | SUPERVISOR TASK                           |
 hooks, jobs, watch      | owns Core (pinout-core) and the Executor  |
   poller ------------>  | loop {                                    |
 blocking-pool work -->  |   fx = core.handle(now, event, &host);    |
                         |   for e in fx { executor.run(e) }         |
 HTTP connections        |   between events: answer HTTP document    |
   -- queries (mpsc) --> |   queries, pet the systemd watchdog       |
                         | }                                         |
                         +-------------------------------------------+
                                   | spawns tasks, hands over work
                                   v
 own threads:    log writer for child output, reply writer, notifier
 blocking pool:  object create/destroy, seeding, snapshots, instance
                 evaluation, config load for reload, status gathering
 children:       instances, shell commands, `pinout tee` (fan-outs, taps)
```

All of this runs on one tokio runtime, multi-threaded with 2 workers.

- **Supervisor task.** One loop (`exec::supervisor::run`). It receives an
  event, passes it to `Core::handle` with the current time, and hands the
  resulting effects to the `Executor`, which turns each into a spawned
  task or a call that cannot block. The loop is the only caller of
  `Core`. Between events it also answers document queries from the HTTP
  task (§12.3) and sends the systemd watchdog ping, so a stuck supervisor
  stops doing either.
- **Event channel.** Bounded at 4096 (`exec::EVENT_CAPACITY`). Producers
  that may block (the control reader threads, exit watchers) wait.
  Producers that mustn't block never put lines on it: output readers hand
  lines to the log writer through a channel of their own and count drops
  (§12.2). Tasks send at most a few events per operation, and the
  supervisor never sends into its own channel, so the bound can't
  deadlock.
- **Two worker threads** are enough. Everything heavy runs in the blocking
  pool, on a dedicated thread, or in child processes. A small runtime
  keeps pinout's own CPU and memory low (NF-4, NF-5a).

### 6.2 Events and effects

```rust
impl Core {
    pub fn new(app: Arc<model::App>, host: &dyn Host) -> Result<Self, Vec<FieldError>>;
    pub fn handle(&mut self, now: Time, event: Event, host: &dyn Host) -> Vec<Effect>;
}
pub struct Time(Duration);       // offset from an origin the runtime chooses
pub struct SlotId(pub u32);      // never reused
pub struct Gen(pub u64);         // global, only grows
pub struct SlotRef { pub slot: SlotId, pub generation: Gen }   // one launch of one slot
pub struct Epoch(pub u64);       // distinguishes the settings of one timer key
```

`Event` and `Effect` are `#[non_exhaustive]` enums in
`pinout_core::event`; the doc comments there are the contract between the
core and the runtime. After an event the core also runs its own enabled
actions (a stage becoming ready, a command being dispatched, a reload
step) until none is left, so one `handle` call returns every effect that
follows from the event.

**Events** (what the runtime tells the core):

| Event | Sent when |
|---|---|
| `Start` | Once, first: begin the run (spec §6.2 from step 5). |
| `HooksDone { point, required_failed }` | The hooks of `RunHooks` have all run. |
| `ObjectsCreated(Result)` | Answer to `CreateObjects`. On failure the runtime has already destroyed what it created. |
| `ObjectsDestroyed { failures }` | Answer to `DestroyObjects`. |
| `Command(Request)` | A control line arrived, already parsed (or rejected, keeping its reply target). |
| `Signal(Sig)` | SIGTERM, SIGINT or SIGHUP. |
| `SlotEvaluated(SlotRef, EvalDone)` | Answer to `EvalInstance`. |
| `Spawned(SlotRef, pid)` / `LaunchFailed(SlotRef, LaunchFailure)` | Answer to `Launch`: exactly one of the two, also after a `Cancel`. |
| `Readiness(SlotRef, CheckOutcome)` | First answer to `AwaitReady`. |
| `OnReady(SlotRef, ActionsOutcome)` | Second answer to `AwaitReady`, only after `Readiness(Ok)` and only if there are on-ready actions. |
| `Exited(SlotRef, ExitStatus)` | The process has exited and been reaped. Sent by the exit watcher for every process, whatever the core has done since. |
| `StopDetached(SlotRef)` | The process survived SIGKILL (P-10b). Its exit watcher keeps running. |
| `OnStopDone(SlotRef)` | Answer to `RunOnStop`. |
| `Timer(TimerKey, Epoch)` | A timer set by `SetTimer` is due. |
| `JobFinished { job, outcome }` | Answer to `RunJob`. |
| `WatchChanged(index)` | A poll of a watched path saw a difference. The core does the settling (H-6a). |
| `WatchQuiet { watch, epoch }` | Answer to `CheckWatch`: the path is as the last poll saw it, so the action runs. |
| `TaskPanicked(name)` | A runtime task panicked (§14.3). Leads to an orderly abort. |
| `ConfigLoaded { reload, result }` | Answer to `LoadConfig`. |
| `ObjectsAdded { reload, result }` | Answer to `AddObjects`. |
| `EventHookDone { hook }` | Answer to `RunEventHook`. |
| `StatusInput { request, input }` | Answer to `GatherStatus`. |
| `SnapshotDone { request, result }` | Answer to `Snapshot`. |
| `ManagedLine(SlotRef, line)` | One line arrived on a managed channel. Every line, in order, uninterpreted. |
| `ManagedClosed(SlotRef)` | A managed channel reached end-of-file or failed. Once. |
| `TapStarted { tap, result }` | Answer to `StartTap`. |
| `TapDrained { tap }` | Answer to `AwaitTapDrained`. |
| `TapStopped { tap }` | Answer to `StopTap`. Always sent. |
| `TeeDrops { tap, dropped }` | A tap's tee reported its total of dropped copies. |
| `OutputTapStarted { tap, result }` | Answer to `StartOutputTap`. |

**Effects** (what the core asks of the runtime) and what must come back:

| Effect | The runtime does | Answer |
|---|---|---|
| `RunHooks { point, hooks }` | Runs the hooks in order through the shell, each with its timeout. | `HooksDone` |
| `CreateObjects(ObjectSet)` | Writes the manifest, creates the objects in order, seeds maps; destroys what it created on a failure. | `ObjectsCreated` |
| `DestroyObjects` | Writes shutdown snapshots, destroys every object in reverse order, attempting each; removes the manifest. | `ObjectsDestroyed` |
| `EvalInstance { slot, job }` | Runs `EvalJob::run` off the supervisor. | `SlotEvaluated` |
| `Launch { slot, plan }` | Pre-check, spawn, exit watcher, output readers. | `Spawned` or `LaunchFailed`; later exactly one `Exited` per `Spawned` |
| `AwaitReady { slot, pid, settle, late }` | The ready check with retries, or the settle time; then the on-ready actions. | `Readiness`, then `OnReady` if due; nothing after a `Cancel` |
| `Cancel { slot }` | Abandons the `Launch` or `AwaitReady` task of this launch at its next step, killing any check command. The instance is not touched. | none (but `Launch` still answers) |
| `Stop { slot, pid, steps, grace, signal_group }` | The stop algorithm of spec §7.5. | `StopDetached` only if the process survives SIGKILL; the exit comes as `Exited` |
| `Kill { slot, pid, signal_group }` | SIGKILL now. | `StopDetached` if still alive 5 s later |
| `RunOnStop { slot, actions }` | The on-stop actions. | `OnStopDone` |
| `SetTimer { key, epoch, at }` | Sends the event at `at`; a later setting of the key replaces this one. | `Timer` |
| `Reply { to, reply }` | Writes one reply item; a failed write is logged and dropped. | none |
| `Log(LogRecord)` | Writes a log line (`audit` marks command audit lines). | none |
| `Notify(Notification)` | Publishes a lifecycle event to the notification queue. | none |
| `AppState(AppDisplay)` | Updates health, systemd and status. | none |
| `Manifest(ManifestChange)` | Updates the manifest's `proc` lines (coalesced). | none |
| `RunJob { job, plan }` | Runs one job now, with its timeout. | `JobFinished` |
| `StopJobs` | SIGTERM to every running job, SIGKILL after 5 s. | none |
| `StartWatches(plans)` / `StopWatches` | Polls each path; replaces an earlier list. | `WatchChanged` per differing poll |
| `CheckWatch { watch, epoch }` | Looks at the path now: the settle time is over. | `WatchChanged` or `WatchQuiet` |
| `LoadConfig { reload, job }` | Re-reads and validates the config, runs `LoadJob::load`, off the supervisor. | `ConfigLoaded` |
| `AddObjects { reload, objects }` | Creates and seeds the objects a reload adds; adds them to the manifest. | `ObjectsAdded` |
| `RemoveObjects(ObjectSet)` | Destroys the objects a reload removed; takes them out of the manifest. | none |
| `RunEventHook { hook, command, timeout }` | One run of an event hook. | `EventHookDone` |
| `SetLogLevel { level, group }` | Changes the level of pinout's log, or of one group's output lines. | none |
| `GatherStatus { request, kind }` | Collects what only the runtime knows into a `RuntimeInput`. | `StatusInput` |
| `Snapshot { request, app, object, physical, path }` | Scans the map, writes the document to a temporary file, renames it. | `SnapshotDone` |
| `ManagedSend { slot, line }` | Writes the line on the launch's managed channel. Never logs it. Drops it silently if the channel is closed. | none |
| `StartTap { tap, tap_queue, copy_queue, to }` | Records and creates both queues, runs the tee as a supervised child. | `TapStarted`; `TeeDrops` while it runs |
| `AwaitTapDrained { tap }` | Watches for the tap queue to be empty and the tee to have nothing in hand, both observed after the effect arrived. | `TapDrained` |
| `StopTap { tap }` | Stops the tee for good, destroys both queues. | `TapStopped`, within 20 s or the core gives the tap up |
| `StartOutputTap { tap, queue, slots }` | Creates the queue; copies every output line of the listed slots onto it without blocking. | `OutputTapStarted` |
| `StopOutputTap { tap }` | Stops copying, destroys the queue. | none |
| `Exit(code)` | Leaves the supervisor loop. Always the last effect. | none |

Each effect has exactly one arm in `Executor::run`. An effect the
executor does not know is logged as `unsupported effect: <name>` and never
dropped silently. **Runtime status of the last six rows:** see §10.6.

**The contract in one line.** For every `Spawned` there is exactly one
`Exited`, whatever was cancelled or stopped in between. The core's table
of live processes holds a process from `Spawned` to `Exited`, and
everything that guards against two live generations of a slot rests on
it (§7.5).

**Cancellation.** There are no cancellation ids. `Cancel { slot }` names a
launch; the executor keeps one `watch` switch per slot and generation,
and a task that sees the switch drops what it is doing. Dropping a task's
future kills a shell command it started, with its whole process group.

**Time.** The core never reads a clock. The supervisor passes
`Ctx::now()`, the offset of tokio's clock from the start of the run, with
each event. Timers are `SetTimer` effects with absolute times. One timer
task holds them in a map keyed by `TimerKey`; setting a key again
replaces its entry, and a timer is never cancelled: the core ignores an
epoch that is no longer current. Because the core is clock-free, tests
drive it with a virtual clock, and replay Quint traces (§15.3).

### 6.3 The core's state

```rust
pub struct Core {
    app: Arc<model::App>,                 // the configuration in force
    app_plan: AppPlan, objects: Arc<ObjectSet>,
    base: Scopes, draws: Draws,           // sec. 5.4
    state: AppState,                      // Init, StartHooks, Creating, Starting, Running,
                                          //   Stopping, ExitHooks, Destroying, Exited
    degraded: bool, exit_code: u8,
    stages: Vec<StageRt>,                 // counters per stage; the tool pseudo-stage is last
    groups: Vec<GroupRt>,                 // plan, counters, and the config each definition is from
    slots: BTreeMap<SlotId, Slot>,        // sec. 7.1
    procs: BTreeMap<(SlotId, Gen), Proc>, // live processes: Spawned and not yet Exited
    sched: Scheduler,                     // sec. 8.3
    reload: ReloadRt,                     // sec. 9
    mg: ManagedState,                     // managed messages, `set` commands, taps (sec. 10)
    /* parallelism permits and wait queue, timer epochs, jobs, watches,
       hook state, pending status and snapshot requests, ghost state */
}
```

`Degraded` is not a state of its own but `Running` with `degraded` set;
`AppDisplay` is what the outside sees (`starting`, `running`, `degraded`,
`stopping`, `exited`). Stages have no module of their own: `StageRt` and
the stage actions live in `app.rs`.

Slot ids are never reused, and a `SlotRef` carries the generation too,
and generations are global and only grow. A stale event for a deleted
slot is therefore always stale. The `ghost` fields record what only the
invariants need (§15.3).

---

## 7. Process instances

### 7.1 Slot state

```rust
struct Slot {
    id: SlotId, group: GroupId, index: u32, stage: usize,
    scope: Option<ScopeId>, overrides: IndexMap<String, Tagged>,
    plan: Option<Arc<LaunchPlan>>, late: Option<Arc<LatePlan>>,
    generation: Gen, launches: u64, pid: Option<u32>,
    state: SlotState,
    after: After,                          // what the current stop is followed by
    intent: Intent,                        // Run | StoppedByCommand | Removing
    history: VecDeque<Time>,               // failures within give_up_window (S-4a)
    task: Task,                            // which runtime answer is outstanding
    def_ver: u64, replan: bool,            // which group definition it runs (sec. 9)
    rolling: bool, reload_roll: bool,      // down on purpose for a rolling restart
    last_exit: Option<ExitStatus>, ever_launched: bool,
    managed: ManagedRt,                    // channel state and settings (sec. 10)
    /* permits, flags, timer epochs */
}

pub enum SlotState {
    Idle,                                  // created, never launched
    Queued,                                // waiting for a place under `parallel` (ST-4)
    Evaluating,                            // instance scope being built in a task
    Launching,                             // pre-check and spawn (one Effect::Launch)
    Starting,                              // the process runs; readiness pending
    OnReady,                               // on-ready actions running
    Ready,
    Stopping,                              // `after` says what follows
    Backoff { until: Time },
    Exited, Failed, Stopped,
    Detached,                              // unkillable (P-10b): watcher still running
}
pub enum After { Stopped, Launch, Backoff, Shutdown, Expired, Delete }
```

`SlotState` is the §7.1 diagram with the pre-check and the launch as one
state, `Launching` (both happen inside one `Effect::Launch`), plus two
states the specification describes in prose: `Queued` and `Evaluating`.
`after` is how several cases share one stop path:

- `Stopped`: a `stop` command;
- `Launch`: a restart (stop, then relaunch);
- `Backoff`: a failed start whose process is still running (§7.6 step 5):
  stop, then count the failure and back off;
- `Shutdown`: nothing follows, the application is stopping;
- `Expired`: `max_runtime` ran out; the exit is taken as a failure and
  the restart policy applies (BB-4);
- `Delete`: scale-down (stop, then delete).

`SlotState::display` maps the internal states to the displayed names
(O-5): `starting`, `ready`, `backoff`, `stopping`, `stopped`, `exited`,
`failed`, and `idle` before the first launch. These are also the state
names of `spec/lifecycle.qnt`.

**Transition rule.** All changes to a slot's state go through
`Core::set_state(slot, to, cx)`. It keeps the stage and group counters,
publishes the notification (§12.7), and schedules the review of
criticality, degradation and the finish condition (§7.8). Keeping those
in one place is what makes the invariants of `lifecycle.qnt` checkable in
one place (§15.3). Legal edges are not asserted in `set_state` itself;
the conformance invariants, checked after every event by the test
harness, are what catch an illegal one.

### 7.2 Launch plans

A `LaunchPlan` is everything needed to start one generation, fully
rendered by the core (or by the `EvalInstance` job) beforehand:

```rust
pub struct LaunchPlan {
    pub group: GroupId, pub group_name: String, pub stage: Option<String>, pub index: u32,
    pub argv: Vec<Rendered>, pub exe: Option<String>, pub cwd: Rendered,
    pub env: Vec<EnvVar>,                     // complete; inherit_env already applied
    pub stdin: StdinMode, pub output: OutputPlan,
    pub stdout_level: LogLevel, pub stderr_level: LogLevel,
    pub signal_group: bool, pub nice: Option<i32>, pub limits: LimitsPlan,
    pub death_signal: Option<Signal>,
    pub settings: Option<Vec<(String, Rendered)>>,   // Some = managed: give the child fd 3
    pub pre_check: Option<CheckPlan>,
    pub settle: Duration, pub max_runtime: Option<Duration>,
    pub secret_args: bool, pub complete: bool,
}
pub struct LatePlan {                         // rendered once the pid is known
    pub ready: Option<ReadyPlan>,
    pub on_ready: Vec<ActionPlan>, pub on_stop: Vec<ActionPlan>,
    pub stop: Vec<StepPlan>, pub restart: Option<Vec<StepPlan>>,
    pub complete: bool,
}
```

Templates that may use `pinout.instance_pid` (ready checks, on-ready and
on-stop actions, stop and restart steps) can't be rendered until the pid
exists. They form the `LatePlan`, which the core renders at `Spawned`,
with the pid bound in the slot's scope (or through a second `EvalInstance`
for a group on the task route), and hands to `AwaitReady` and `Stop`.

### 7.3 Launch and readiness tasks

One generation is started by two effects, each one task
(`exec::instance`):

```
Effect::Launch      -> launch(slot, plan, cancel):
    pre-check, with retries          -> if failed: send LaunchFailed(PreCheck); return
    if cancelled                     -> send LaunchFailed(Cancelled); return
    spawn (sec. 7.4)                     -> send Spawned(pid) | LaunchFailed(Spawn)
    start the exit watcher (sec. 7.5) and the output readers (sec. 12.2)

Effect::AwaitReady  -> await_ready(slot, pid, settle, late, cancel):
    ready.command attempts, or the settle time     -> send Readiness(Ok | Failed)
    if Ok and there are on-ready actions           -> send OnReady(outcome)
    stops silently when cancelled
```

For a managed group the core sits between the two: after `Spawned` it
runs the handshake and, with `ready.notify`, waits for the `ready`
message, and only then emits `AwaitReady` (§10.1). The runtime's
readiness task therefore handles only the check command and the settle
time.

The core emits `Cancel` when:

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
   stdio pipes and can pass extra descriptors to the child at fixed
   numbers, which is how a managed group's socket becomes fd 3 (MP-1).
2. Installs a `pre_exec` closure. The closure is `unsafe`, and it only
   makes async-signal-safe calls, through `libc`: `setpgid(0,0)`, reset
   the signal mask and dispositions, `setpriority`, `setrlimit` (soft
   limits), `dup2`/`fcntl` for the extra descriptors, and
   `prctl(PR_SET_PDEATHSIG)` followed by a `getppid()` check that the
   parent is still pinout (§7.2 step 6). Every value it needs is computed
   *before* the fork and moved into the closure: it allocates nothing.
3. Calls `spawn()`. std reports exec failures through its CLOEXEC pipe, so
   `ENOENT` or `EACCES` arrive as `LaunchFailed(Spawn)` with the real
   error.
4. Opens a pidfd for the child and hands it back as an
   `os::pidfd::Process`. `std::process::Child` doesn't reap on `Drop`, so
   the exit watcher alone decides when to reap.

**The death signal and threads.** `PR_SET_PDEATHSIG` fires when the
*thread* that created the child ends, not only when the whole of pinout
dies. So instances are spawned from a runtime worker thread, which lives
as long as pinout, and never from the blocking pool, whose threads are
retired when idle.

Shell commands (checks, steps, hooks, jobs, event hooks, shell variables)
go through `task::shell`: `sh -c <command>` in its own process group, a
timeout that kills the whole group, and output captured up to a bound and
read to the end beyond it, so the command never blocks on a full pipe.

### 7.5 Exit watcher

```
watch_exit(slot, process):
    wait until the pidfd is readable      # wakes within one reactor turn of exit (NF-3)
    waitid(P_PIDFD, WEXITED)              # reap now, exactly once
    send Exited(slot, status)
```

- `os::pidfd::Process` lets any number of tasks wait for the exit while
  exactly one `waitid` reaps it.
- **Signals to the group** (`kill(-pgid)`) are sent only while the child
  is known to be unreaped; `Process` refuses them afterwards (P-10a).
- **Individual signals** use `pidfd_send_signal`, which can't hit a
  recycled pid.
- An `Exited` event is the only way a slot leaves `Ready`, `Starting`,
  `Stopping` or `Detached` for a state without a process. That makes "no
  launch while the previous generation lives" (P-10c) a property of the
  core: it never issues `Launch` for a slot whose previous process has
  not been reported as exited. `lifecycle.qnt` checks this as
  `atMostOneLive`, and the harness checks it after every event.

### 7.6 The stop task

`Effect::Stop` runs §7.5's algorithm (`task::stop`): before each step,
wait up to the step's `wait` for the exit; run the step; a failed step is
logged and the next one runs (P-8c); then a grace period of
`max(2 x longest wait, grace_min)`, SIGKILL, and 5 s (`KILL_WAIT`) for
the reaping. A process still alive after that is logged as critical
"unkillable" and reported with `StopDetached`; its exit watcher keeps
running, and when the process finally exits the core moves the slot from
`Detached` to `Stopped`. The final SIGKILL honours `signal_group`. A
shell step runs to completion (or its timeout) even if the process exits
meanwhile. The executor keeps a handle on the stop task of each slot's
current launch, so that a newer stop replaces it.

### 7.7 Exit handling and restart decisions

The §7.6 decision is a pure function, `slot::restart::decide_exit`, of
`(application phase, state the slot exited from, intent, restart policy,
failure)`, tested over every combination. `Core::on_exited` applies it.
It produces:

- the log record and the `exited` notification;
- `RunOnStop`, and *after* `OnStopDone`, the restart decision. So on-stop
  actions always finish before any relaunch (P-7b), and they run after an
  exit from any state;
- `SetTimer(Backoff)`, or a transition to `Failed`, `Exited` or `Stopped`.

The restart history is a `VecDeque<Time>` pruned to `give_up_window` on
each event. The backoff is `min(backoff_max, backoff_initial x 2^(k-1))`,
saturating. A slot that has been `Ready` for `backoff_reset` has its
history cleared by a timer set at `Ready` (`TimerKey::ReadyReset`), so
nothing polls.

Where the specification's prose and `spec/lifecycle.qnt` differed, the
core follows the model (the specification has been brought into line):

- a failed start at run time is counted and backs off **whatever the
  restart policy**, including `never` (S-4c);
- an exit under `restart = "always"` counts toward give-up **even with
  exit status 0**;
- a `start` or `restart` operation is complete when the slot is ready,
  backing off or failed (and also when it has exited or is detached).

### 7.8 Criticality, degradation, finish

- `critical = true` is decided where a slot fails (`Core::mark_failed`):
  shutdown with exit code 2.
- The checks that depend on counts run in `Core::review`
  (`critical.rs`), which `set_state` schedules and `handle` runs once
  after the event. They read the group counters that `set_state` keeps,
  so nothing is recounted per event for a group that has no failure
  (NF-5).
- `min_ready = N` (`below_min_ready`): shutdown if a slot has failed and
  `ready + down on purpose < N`. Down on purpose means stopped by
  command, or down for a rolling restart or a reload's roll (S-5a,
  C-7h).
- `Degraded` if and only if a slot of a non-critical group is failed.
- `finish` (`board::finish::finished`, a pure function): every slot of
  the listed groups has ended and at least one was ever launched. The
  exit code is 2 if any ended `failed`.

---

## 8. Control

### 8.1 Readers

For each control queue (main and per-group, I-6) there is one thread
(`pinout::control::reader`):

```
loop {
    if stop requested { break }
    match queue.remove_timeout(&mut buf, 250ms) {       // NF-4
        Ok(Some(item)) => send Event::Command(parse(item, source)), blocking
        Ok(None)       => continue,
        Err(e)         => { log; sleep }                // a failing queue can't spin
    }
}
```

Parsing (§8.2) happens on the reader thread. It's pure code in
`pinout_core::control::parse`, and it gives a `Request` whose `command`
is `Ok(Command)` or `Err(Rejection)`; a rejected request keeps its reply
target, so the requester still gets an answer. Group queues set
`Source::Group(g)`, and the allow-list check runs in the core (I-6),
where the policy is.

### 8.2 Commands

```rust
pub enum Command {
    Shutdown, Abort(Option<String>),
    Stop(Selector), Start(Selector),
    StartNew { group: String, count: u32, overrides: Vec<(String, String)> },
    Restart(Selector), Scale { group: String, n: u32 }, Reload(Option<String>),
    Status, Describe { history: bool }, LogLevel { level: LogLevel, group: Option<String> },
    Set { selector: Selector, pairs: Vec<(String, String)> },
    Tap { object: String, unordered: bool }, Untap { object: String, unordered: bool },
    TapOutput(Selector), UntapOutput(u64), Snapshot { object: String, path: Option<String> },
    Approve(u64), Deny(u64),
}
pub struct Request { pub id: Option<u64>, pub reply: Option<String>, pub source: Source,
                     pub command: Result<Command, Rejection>, pub text: String }
pub enum Source { Cli(u32), Group(String), Queue, Watch(String), Other(String) }
```

`start <group> <digits>` always parses as `StartNew` (that many new
instances); a pid is not accepted in that position. The core executes
every command; `approve` and `deny` decide on held commands
(`control/held.rs`, I-7). `status`, `describe` and `loglevel` are
accepted in every application state.

### 8.3 The scheduler

```rust
pub struct Scheduler {
    per_slot: BTreeMap<SlotId, SlotOps>,     // current + FIFO pending (C-3a)
    runs: BTreeMap<u64, Run>,                // reply target, remaining ops, results
    rolling: Vec<Rolling>,                   // group restarts in progress, batch by batch
}
struct SlotOps { current: Option<Op>, pending: VecDeque<Op> }
struct Op { verb: Verb, run: u64 }           // Verb = Stop | Start | Restart | Remove
```

`dispatch`, `doOp` and `opDone` are the actions of `spec/lifecycle.qnt`
with the same names.

- **Dispatch** resolves the selector against current slots (§8.4), then
  creates one `Op` per slot. An `Op` with the same verb as the slot's
  `current`, or as its last `pending`, is dropped and logged (C-3b). The
  run's `remaining` counts only the `Op`s it really queued.
- **Running an `Op`** turns it into slot transitions and effects: a `stop`
  is a `Stop` effect plus `intent = StoppedByCommand`. An `Op` completes
  when the slot reaches a state its verb can end in. When `remaining`
  reaches 0, the command's `done` reply is sent.
- **Group restarts** become a `Rolling` run (§7.7 of the spec) that queues
  one batch's `Op`s at a time, so a `restart server` reply comes when the
  last batch is done. A slot that is gone or being removed when its batch
  comes up gets no `Op` (it would never run) and counts as failed.
- **Shutdown** clears every `pending`, logging each dropped command and
  replying that it was dropped. It cancels starts, and lets stops run
  (C-3c). A `restart` caught in its stop phase has its `After::Launch`
  rewritten to `Shutdown`.
- **Slotless commands** (`reload`, `status`, `set`, `tap`, `snapshot`, …)
  don't go through the per-slot queues. `reload` has the reload machine's
  own queue (§9); `set`, taps and output taps are in `managed` (§10);
  status and snapshot requests are numbered and answered when the
  runtime's part arrives.

### 8.4 Replies

`ReplyTo { queue: String, id: Option<u64> }`. Replies go through a
`ReplyWriter` (`pinout::control::reply`) with a thread of its own, so the
supervisor only hands a reply over. It keeps up to 32 reply queues open.
A failed write is logged and dropped (§8.3). `accepted` is sent when the
command is dispatched, and `done` when its run completes.

### 8.5 Signals

`tokio::signal::unix` streams for TERM, INT and HUP become
`Event::Signal`. SIGPIPE is ignored from startup (C-6). The §8.7 table is
one `match` in the core. A `shutdown` *command* during startup ends with
exit code 0; a *signal* during startup aborts it with exit code 2. An
escalation (second signal) sends `Kill` for everything left and waits up
to 5 s for the reaping before it destroys the objects.

---

## 9. Reload

```
request --> Loading --> Creating --> remove --> removing --> roll --> scale --> add --> destroy --> done
            LoadConfig  AddObjects   +------------- the phases of spec/reload.qnt ---------------+
```

`reload::machine` holds one reload in progress and at most one queued
request. `Loading` and `Creating` wait for the runtime; the model's
`beginReload` is the moment the added objects exist and the new
definitions of the kept groups are installed. From there every step is
one action of the model, under the model's name. `Core::handle` runs them
until none is enabled; the conformance tests run them one at a time with
`Core::step_reload`.

- **Load** is an effect: `LoadConfig` carries a `LoadJob`. The runtime
  re-reads and validates the files on the blocking pool, with the
  original command-line values, reusing the same `validate` pipeline as
  `run` (but without the owned-object existence check), then runs the
  job, which evaluates the new global, stage and group scopes. The result
  comes back as `ConfigLoaded`: a `Loaded` configuration, or the
  diagnostics as text.
- **Diff** (pure, `reload::diff`) compares two configurations by name:
  objects added, removed or changed; groups added, removed, changed or
  count-only. A reload is refused if an existing object's options or
  physical name changed, or the application id did (C-7d).
- **Fingerprint** (`reload::fingerprint`). A group's fingerprint is a
  128-bit FNV-1a hash, written out in the module to avoid a dependency,
  of the group's definition in a canonical text form: every field of the
  group except `instances`, the name of its stage, the application-level
  settings that go into a launch, and the definition of every variable it
  refers to, directly or through other variables. File positions are left
  out. **No template is rendered for it**: it is a function of the
  validated configuration alone. A value from a variable file or the
  command line is part of the variable's definition, so a new value
  counts as a change (C-7c); a shell variable changes a fingerprint when
  its command does, not when its output would. The hash only ever
  compares two configurations inside one process.
- **Installing definitions.** Each group carries the configuration its
  definition comes from (`GroupRt`), so installing a definition is
  replacing one group's entry: unchanged groups are not touched (C-7a),
  and `reload <group>` installs that group alone (C-7b). Each slot
  carries `def_ver`, so the rolling phase skips slots that relaunched
  under the new definition in the meantime (§9 item 5), and `replan`, so
  its next launch renders a new plan.
- **Objects.** `AddObjects` creates what the reload adds before the new
  definitions are installed. Removed objects are destroyed
  (`RemoveObjects`) only when no installed definition and no live process
  uses them. That is the guard that the model's `rl_two` counterexample
  led to (C-7g); the core tracks what each live process uses in
  `proc_uses`.
- **Batch size** is `max(1, min(batch, instances - min_ready))` (C-7h),
  computed in one function, `effective_batch`, the model's `effBatch`.
- **Queuing.** A reload request during a reload is queued, and further
  requests merge into it. When the reload is done, a queued request
  starts with a fresh load. Shutdown abandons the reload and drops the
  queued one (§9 item 5).
- **What a reload does not change.** Settings that are applied once at
  startup are not applied by a reload: `[app.logging]` (level, output,
  path, format), `[app.health]` (addresses and port), `[app.lock]`,
  `pid_file` and the control queue depth. A difference in any of them is
  logged as a warning saying that it takes effect at the next start.
- **Fan-outs are not reloaded either, and a change to them is refused.**
  The diff carries the fan-outs of both configurations by name
  (`reload::diff::FanoutImage`: the source, and each output with whether
  it blocks). A full reload in which one was added, removed or changed is
  rejected like a changed object, with the names in the reply: the tees
  are started once (§11), and going on under a config that no longer
  describes them could leave a tee running on a queue the reload
  destroys. `reload <group>` restricts the diff to its group and does not
  look at fan-outs.
- **A group moved to another stage.** The stage's name is part of the
  group's fingerprint, so the group counts as changed and goes through
  the rolling restart; the diff also lists it as moved, and the new stage
  order holds for later shutdowns.
- **A slot the new configuration no longer has.** A reload that shrinks a
  group installs the new count at once. A slot beyond it that is in
  backoff may see its timer fire before the scale step deletes it; the
  core does not relaunch it but deletes it, as the model does.

---

## 10. Managed processes

### 10.1 The channel

The work is split so that the runtime owns the socket and nothing else:

- **Runtime** (`pinout::exec::managed`). For a `Launch` whose plan has
  `settings` (the group is managed), it creates a stream socket pair,
  gives the child one end as fd 3 (the plan's environment already has
  `PINOUT_FD=3`), and keeps the other. From the moment `Spawned` has been
  sent, a reader task forwards every line as `Event::ManagedLine`, in
  order and uninterpreted, and end-of-file as `Event::ManagedClosed`,
  once. A line longer than 16 KiB (`managed::proto::MAX_LINE`) is skipped
  up to its newline and logged; bytes that are not UTF-8 are replaced.
  `Effect::ManagedSend` lines go through a bounded queue to a writer
  task, so a process that does not read cannot hold the supervisor up. A
  line is never logged: it may hold a secret setting in clear. The
  runtime sends nothing by itself, with one exception: a `request` step
  of a `Stop` writes `stop` (MP-7).
- **Core** (`pinout_core::managed`). The grammar (`proto`: `In` and
  `Out`, both directions parseable and renderable, parsing never fails:
  an unknown line is `In::Unknown` or `In::Malformed`, MP-2), the
  handshake, the rate limit and every decision:

```
Spawned --> await hello (10 s) --hello--> welcome, setting..., [hold], settings-end
                 |                             |
                 +- timeout or EOF:            +- ready.notify: await `ready` (notify_timeout)
                    the start fails            +- then Effect::AwaitReady, as for any instance
```

  A token bucket of 50 messages per second per instance drops and counts
  the excess (MP-6). Unknown verbs are logged once per instance. A
  channel that closes while the process lives leaves the instance
  unmanaged until its next launch, with one exception: if a queue tap has
  re-pointed its group, the core restarts the writer, since it could not
  be pointed back otherwise.

Timers are the core's: `TimerKey::{ManagedHello, ManagedReady,
ManagedAck, ManagedPing, ManagedPong}`, and `TapStop` for taps (§10.4).

### 10.2 Settings, hold and outstanding messages

All of this state lives in the core (`Slot::managed`, and `ManagedState`
for what spans slots: message ids, `set` commands, taps).

- A slot's **desired** settings are its plan's rendered values, with the
  values changed by `set` on top, and the tap queue's name on top of
  those for a setting a tap has switched (§10.4).
- **Sending** `set`, `hold` or `release` changes the desired value at
  once, records the message as outstanding with a 10 s timer
  (`ACK_TIMEOUT`), and emits `ManagedSend`.
- **`ack`** completes it. **`nack`**, or the timer firing while the
  generation is still live, reverts the desired value and fails the
  command.
- **Relaunch** sends the desired values (and `hold` if the slot is held)
  in the handshake, and completes every message that was outstanding to
  the previous process. This is the "relaunch delivers the desired
  values" rule. The tap model found that relaunching with the last
  *acknowledged* values breaks ordering and strands items, so the
  conformance tests replay `tap.qnt` traces that include restarts against
  this code (§15.3), and two mutants (`relaunch_acked_settings`,
  `dead_messages_outstanding`) check that the tests would notice.
- **A writer out of reach** holds the tap. When a writer's channel closes
  the process writes on, to wherever it was last pointed, until it
  exits; its outstanding messages are completed then, and its next launch
  gets the desired values. `allAcked` is therefore also false while any
  writer of the tap has a live process with a closed channel (the
  model's `reachable`), and the core restarts such a writer while a tap
  controls it: when the channel closes during a tap, or when a tap starts
  (the model's `loseChannel` and `relaunch`). `core_props` found the gap
  before the model had these actions; with `allAcked` as it was, the
  model finds it too (`noStranded`). The mutant
  `tap_ignores_closed_writer` checks that the conformance replay notices.
- A `request` step is left out of the steps handed to `Stop` when the
  process did not declare the `stop` capability or its channel is closed
  (§10.5).

### 10.3 Liveness

`[process.X.liveness]` sets `TimerKey::ManagedPing`. Each tick sends
`ping <id>` and sets `TimerKey::ManagedPong`. A `pong` makes the pending
deadline stale. A deadline that fires restarts the slot as a `restart`
command would, with the reason logged (MP-8).

### 10.4 Taps

A queue tap is a state machine in `managed::tap`. Its phases carry the
names of `spec/tap.qnt`:

```
tap:     creating --TapStarted--> tapping --all acks--> tapped
untap:   tapped --> holding --all acks--> draining --TapDrained--> switching
                --all acks--> releasing --all acks--> stopping --TapStopped--> gone
untap unordered:
         tapped --> switching --all acks--> draining_after --TapDrained--> stopping
```

- Checks (MP-9a): the object is a queue with a declared writer, every
  writer group (from `writes`, I-2) is managed, and, unless the tap is
  `unordered`, every running writer slot declared `hold`.
- **Which settings to switch** is decided from the configuration: a tap
  on `q` sends `set <id> <name> <T>` for each setting of a writer group
  whose template refers to `q`.
- **The tap's desired values** (`target_tap`, `held`) are the model's
  `desiredTarget` and `desiredHeld`. Every writer slot of the tap has the
  same ones, and a slot's handshake reads them from the tap
  (`Core::tap_overlay`, `Core::tap_holds`), which is how a writer that
  restarts during a tap or untap comes back pointing at the right queue
  and in the right hold state.
- **Run-time objects.** `StartTap` names T (the tap queue, `discard`
  off) and C (the copy queue, `discard` on); the runtime records both in
  the manifest before it creates them and removes them after it destroys
  them (SO-5).
- **Drain detection.** The first draft had the tee report `idle` and the
  core advance on that line. That is unsound: an `idle` line written
  *before* the core asked proves nothing, because the tee may have taken
  an item since. The core now asks explicitly with `AwaitTapDrained`,
  emitted only once no writer writes to T any more, and the runtime
  answers `TapDrained` when T is empty **and** the tee has nothing in
  hand, both observed after the effect arrived. The runtime
  (`pinout::exec::tap`) proves the second part by the tee's exit: once T
  is empty it stops the tee with SIGTERM, the tee forwards the item it
  holds before it exits, and T is looked at once more after it has gone.
- **Refusals**, which the model leaves out. A `nack` or timeout while
  *tapping* fails the tap, and the writers that switched are switched
  back by the steps of an unordered untap. A refusal during an *untap*
  suspends it: the desired values stay, the command is answered as
  failed, and the untap goes on when the writer restarts (its handshake
  delivers the desired values) or `untap` is sent again.
- **At shutdown** the core emits `StopTap` for every tap that is left and
  waits for every `TapStopped` before `DestroyObjects`.
- **Output taps** (I-4) are the same module's second half:
  `StartOutputTap` names a run-time queue and the slots; the runtime
  copies every output line of those slots, present and future launches,
  onto it without blocking, as the vector of spec §12.6.

- **A writer that arrives later.** A process of a writer group that says
  `hello` without the `hold` capability while an ordered tap is in place
  is rejected (MP-9a): it would write to the tap queue through the
  untap's drain and break the order the tap promises.
- **A bounded wait for the runtime.** If `TapStopped` has not come within
  `TAP_STOP_TIMEOUT` (20 s, `TimerKey::TapStop`), the core logs an error,
  forgets the tap and goes on: an `untap` is answered as failed, a
  shutdown proceeds to `DestroyObjects`, which must itself end whatever
  is left of a tap.

### 10.5 The tee

`pinout tee --from A [--to B]... [--copy C]... [--drain <dur>]` is a
separate mode of the binary (`tee.rs`). It's single-threaded, uses
blocking libshr calls only, and has no tokio:

```
loop {
    if SIGTERM seen { forward the item in hand; drain if --drain; break }
    item = from.remove_timeout(&mut buf, 250ms)                  // NF-4
    for q in to   { until q.forward_timeout(item, 250ms) { check SIGTERM } }   // back-pressure
    for q in copy { if q.forward(item) fails because full { drops[q] += 1 } }
    at most once a second, when a count changed: write "drops q=n ..." to stdout
    after two empty waits in a row with nothing in hand: write "idle"
}
```

An item is forwarded as it lies in the receive buffer (`Queue::forward`):
its type and vector layout are kept and nothing is copied on the heap.

**The tee is not an instance.** The first draft ran it as a hidden slot of
a built-in group. As built, a tee is a child that the runtime supervises
by itself: one task per fan-out (`exec::fanout`) or per tap
(`exec::tap`) spawns it, reads its stdout for `drops` lines, restarts it
after a backoff whenever it exits by itself, and stops it with SIGTERM,
then SIGKILL after 10 s. It has no slot, no stage and no restart history,
and selectors, `status` and the scheduler never see it. It does carry the
instance marker in its environment and a `proc` line in the manifest
under the group name `pinout.tee`, so `clean` and the emergency cleanup
find it like any instance. A tee that is killed loses at most the one
item it held and never duplicates one.

### 10.6 Status of the runtime side

The core side of §10 (channel state machine, settings, liveness, queue
taps, output taps) is complete and is what the tap conformance tests
exercise. The runtime side (`pinout::exec::managed`, `pinout::exec::tap`,
the output-tap sink in `observe::output`) is in the tree and wired into
`Executor::run`. Its integration tests are in
`crates/pinout/tests/it/m6.rs`: the managed channel (IT-24), a tap and
untap under load (IT-25), the unordered untap (IT-26), and scenarios for
output taps, tool groups and group control queues. The soak and chaos
runs (`tests/it/soak.rs`, `cargo xtask soak`) tap and untap for as long
as they run. See [PLAN.md](PLAN.md) for the current state.

---

## 11. Blackboard features

- **Seeding** (`pinout_core::board::seed`) converts TOML or JSON values
  to a `SeedValue` using the §11.1 table: a string, a vector of strings,
  raw bytes of a libshr type, or, for any other table or mixed array,
  compact JSON text with sorted keys, so the bytes are deterministic. An
  empty array is an empty vector. The libshr calls are in
  `pinout::board`: a single string is written with `putv` of one UTF-8
  field. Seeding runs inside `CreateObjects` (and `AddObjects`), right
  after each map is created, so a failure rolls back like any creation
  failure (exit 2).
- **Snapshots** (`pinout_core::board::snapshot` for the document,
  `pinout::board` for the I/O) run on the blocking pool. They use the key
  scan (`cfg(libshr_key_scan)`), write a temporary file in the target
  directory and rename it. Encoding: UTF-8 strings as JSON strings,
  vectors as arrays, anything else `{base64, type}`. Values are written
  exactly as stored. The shutdown snapshots are written inside
  `DestroyObjects`, before anything is destroyed; a failure there makes
  the exit code 2. The `snapshot` command is `Effect::Snapshot`.
- **`pinout map`** (`pinout::mapcli`) is synchronous CLI code with no
  tokio runtime and no supervisor involvement:
  1. resolve the target (§14.2);
  2. read the manifest;
  3. apply the access guard (§11.3) from `PINOUT_INSTANCE`, `PINOUT_GROUP`
     and the manifest's `access` lines;
  4. open the map and do one call.

  The guard is `pinout_core::board::access`, a pure function, written so
  that the MCP tools (`pinout::mcp`) share it. Exit codes: invalid
  UTF-8 in a value is a usage error (64); a full map with
  `when_full = "fail"` is a runtime failure (2).
- **`max_runtime`** is a slot timer (`TimerKey::MaxRuntime`) set at
  `Spawned`. When it fires on a running slot, the core issues a `Stop`
  with `After::Expired` (§11.4).
- **Finish** is §7.8.
- **Fan-outs** (`pinout::exec::fanout`) are tees (§10.5) with several
  `--to` and `--copy` outputs and `--drain 5s`. The runtime starts them
  once the objects exist and stops them after the last stage: SIGTERM,
  the tee forwards what is left in its source for at most 5 s, SIGKILL
  after 10 s. The core emits no effect for them; the runtime reads the
  fan-out list from the plan. Dropped copies are counted per output,
  logged, and shown in the status document (`RuntimeInput::fanout_drops`).
  A reload that changes the fan-outs is rejected (§9).
- **Eviction warning, `when_full`** are validation (`check` item 10) and an
  option on `MapKind` (`fail` maps to libshr's fail-when-full mode).

---

## 12. Observability

### 12.1 Logging

`pinout::observe::log` is a small purpose-built logger, not `tracing`:
pinout needs five fixed levels, four instance fields, one output and a
level that can be changed while running, and nothing else. A `Logger` is
a cheap handle that is passed to whatever needs to log. There is no
global state, so tests can each capture their own records.

- **Targets**, chosen by `[app.logging].output`: console (stderr), a
  rotating file (`observe::rotate`, by size, `keep` old files), syslog
  and journald (both spoken directly as datagrams to `/dev/log` and
  `/run/systemd/journal/socket`, with one reconnect when a send fails;
  journald gets the instance fields as `PINOUT_STAGE`, `PINOUT_GROUP`,
  `PINOUT_INDEX`, `PINOUT_PID`), or none. There is no `syslog`,
  `file-rotate` or `tracing-journald` dependency.
- **Formats**: the §12.1 text layout, or JSON records (O-1e). The
  integration tests follow a run by its JSON log.
- **Level changes** (`loglevel`, O-1f): `Logger::set_level(level, group)`
  changes pinout's own level, or, with a group, the level of that group's
  output lines only.
- **Redaction**: `Logger::set_secrets` installs the `SecretSet` (§5.4),
  and every record is scrubbed before it is written, whoever wrote it.
- **Instance fields** (O-1c): a record carries optional `Labels { stage,
  group, index, pid }`.

Writing a record takes a lock and writes to the output directly. That is
right for pinout's own, sparse, records. Child output, which can flood,
never does this from the task that reads the pipe (§12.2).

Timestamps are formatted by `observe::time`, without a calendar library.

### 12.2 Child output

```
child --pipe--> pump (one task per stream) --try_send--> bounded channel (4096 lines)
                  |                                           |
                  | never waits: a full channel drops         v
                  | the line and counts it (O-2c)       write_lines (own thread) --> Logger
                                                        or a FileSink for `output = <path>`
```

`LineAssembler` turns bytes into lines: a partial line is held until its
newline or the end of the stream, a line longer than 64 KiB is emitted in
pieces that end in a marker, and bytes that are not UTF-8 are replaced
(O-2b). The receiving end blocks on the log, so it runs on a thread of
its own, and emits the `dropped N lines` summary once it catches up.
`output = <path>` is the same pipe and pump with a rotating `FileSink`
as the receiver. Output taps (I-4) are a second, non-blocking hand-off
from the pump to the tap's writer thread (a channel of 1024 lines);
a line that finds it full is dropped and counted.

### 12.3 Status, describe, HTTP

- `Core::status(now, pid, &RuntimeInput)` and `Core::describe(now, pid,
  history, &RuntimeInput)` are pure and return a `StatusDoc` that renders
  as JSON or text. The core knows the lifecycle; the runtime knows what it
  measures, and hands that over as a `RuntimeInput` (object metrics,
  per-instance memory and CPU, dropped notifications, fan-out drops, and
  the lines each output tap has dropped, which the core puts into the
  tap's entry of `taps`).
  - For the `status` and `describe` **commands** the core emits
    `GatherStatus`, the runtime gathers on the blocking pool and answers
    `StatusInput`, and the core builds the document and replies.
  - For **HTTP** the connection's task gathers the runtime's part itself
    and sends a `Query` on a channel of its own to the supervisor, which
    calls `Core::document` between events and sends the JSON back on a
    oneshot. No effect and no event are involved.
- There is no `criterion` benchmark. The 500-instance performance test
  (§15.5) is what bounds the supervisor's work.
- **Object metrics** (I-3) come from a sampler task
  (`observe::metrics`), every `sample_interval`. It calls
  `DynKind::metrics` and keeps a ring of 60 samples per object. A status
  request takes a fresh sample as `latest` and the ring as `history`.
  Queue idle time has a resolution of whole seconds (libshr has no
  idle-time getter; `Queue::idle_time` probes it). Head-item age comes
  from `Queue::head_age` under `cfg(libshr_q_head)`. A map's sample has
  its entry count and its size, `Map::size`: the length of the map's
  file in `/dev/shm`, because libshr 0.20.0 has no call for a map's size
  or for the bytes in use.
- **HTTP** (`http.rs`, `httpreq.rs`) is a hand-written HTTP/1.1 responder
  over `tokio::net::TcpListener` (§12.4): one request per connection,
  headers capped at 8 KiB, a 5 s read timeout, no framework (G3). The
  request parser is pure text handling in a module of its own so that it
  can be fuzzed. `/status` and `/describe[?history]` are served on
  `detail_address` only (O-5b): if it equals `address`, on that listener;
  if `address` is the wildcard, on the same listener but only for
  connections that arrived at `detail_address`; otherwise on a second
  listener.

### 12.4 Notifications and event hooks

`Effect::Notify` goes two ways.

- **The queue** (`observe::notify`). The supervisor hands the
  notification to a notifier thread with `try_send` on a channel of
  1024. The thread writes the §12.7 vector with a non-blocking `addv`.
  Whatever cannot be handed over or written is dropped and counted; the
  count is logged and shown in status (O-7a). A field that does not
  apply is written as `-`, because libshr rejects empty fields.
- **Event hooks** are matched in the core (`pinout_core::notify`): at
  most one run of a hook is in flight (`RunEventHook`, answered by
  `EventHookDone`), and events that arrive meanwhile are counted and
  handed to the next run as `${event.coalesced}` (O-7b).

`exited` is notified for every exit, whatever state the slot was in.

---

## 13. Host integration

| Concern | Module | Notes |
|---|---|---|
| Real `Host` | `host` (`RealHost`) | Files, environment, shell, object probe (§5.6). Relative config and variable-file paths resolve against the directory pinout was started in. |
| Limits, env (H-3) | `host::limits` | `setrlimit` through `os::sys` (soft limits); `std::env::set_var` is `unsafe` in edition 2024, so `[app.env]` is applied **before** the tokio runtime and any thread start. |
| Hooks (H-4), jobs (H-5) | `exec::hooks` | Shell commands (§7.4) with their output in the log. `at_start` runs before `CreateObjects`. Job timing is the core's: `TimerKey::Job` and `RunJob`, with a tick that finds the previous run still going skipped (H-5a). |
| Watches (H-6) | `exec::supervisor` (poller), core (settle) | One task polls every path at its interval, compares `(inode, size, mtime, symlink target)` and sends `WatchChanged`; the core waits for the settle time (`TimerKey::WatchSettle`), has the path looked at once more (`CheckWatch`) and runs the action as a command with `Source::Watch`. |
| Daemon (H-7) | `host::daemon`, `host::pidfile` | Double fork through `os::sys`, **before** the tokio runtime is built (forking a multi-threaded process is unsafe). §6.2 step 3 is therefore ordered so that validation (single-threaded, no runtime) finishes first. |
| systemd (H-8) | `host::systemd` | The `sd_notify` protocol spoken directly as datagrams to `NOTIFY_SOCKET`; no `sd-notify` dependency. The watchdog ping is sent from the supervisor loop, so a wedged supervisor stops petting it. |
| Lock (H-1, P3) | built | `host/lock.rs`: `SingletonLock::acquire` in `run`, before the pid file; released when it is dropped, at every return of `run`. The link-count method of SPECIFICATION §13.7, with an `flock` around breaking a stale lock. The validator checks that `dir` exists (`path::lock_dir`). |
| MCP tools (BB-9, I-8, P3) | built | `pinout::mcp`: a synchronous loop over stdin lines, like `pinout map` with no tokio runtime. `Server::handle` takes one JSON-RPC message and returns at most one; `tools/list` and every `tools/call` read the manifest again, and use `mapcli`'s helpers and `board::access` for the guard, so the CLI and the tools cannot disagree. A failed call is a result with `isError`, not a JSON-RPC error, so that the model sees it. | The application tools are `mcp/app.rs`: each is one or two control commands sent through `ctl::exchange`, the round trip `pinout ctl` uses, numbering its reply queues per server. Outside the application they use the main control queue. Inside an instance they use the group's own queue, so the core applies `allow` and `approve` exactly as for the group's processes. The server only decides which tools to list, from the manifest's `allow` line, which the supervisor writes with the `access` lines (`set_access`). `output_tail` is a tap that the call creates, reads for a bounded time and always removes.
| Held commands (I-7, P3) | built | `control/held.rs`: `on_command` checks `allow`, then holds what a group with `approve = true` sends (not `status`, `describe` or the output taps, which only look: `Core::needs_approval`) in `Core::held`, a list of at most 64 with the parsed command, the text without its envelope, and the reply target. `approve` re-checks `allow` and passes the command to `execute`, the dispatcher that `on_command` also uses, so an approved command runs as one that has just arrived. `begin_shutdown` answers and drops the list. The status document's `held` lists it. |
| Read-only maps (BB-11, P3) | built | The plan puts a group's `read_only` in `PINOUT_READ_ONLY` and, for a managed group, appends the setting `read_only` (`plan::READ_ONLY_SETTING`). `GroupAccess::on` never gives write access to a read-only map, so the manifest's `access` lines, and the guard of `pinout map`, refuse it. The validator rules out a read-only map in `writes` or `rw` in `control.maps`, and a setting named `read_only`. Opening the map read-only is the process's part (`Map::open_read_only`). |
| Built-in ready checks (P-6d, P3) | built | `Ready` has `tcp`, `file` and `line` beside `command`; each is rendered late, like `command`, and `plan::ready_problem` judges the rendered address and pattern in the dry run, reported once per group. In `task/start.rs` the attempts loop takes a `Probe` (shell, TCP connect, path exists), so `tcp` and `file` share retries, interval and timeouts with commands. `line` uses `observe::output::ReadyLine`: the launch makes one when `LaunchPlan::ready_line` says so and hands it to the output `Source`; until the pattern arrives with the late plan it keeps up to 1000 lines, then the readers match each line against it and wake the check. The state is dropped once the check ends. `regex-lite` keeps the binary and its memory small. |
| Calendar schedules (H-5c, P3) | built | `cron.rs` in the core parses five-field cron and finds the next time in a `jiff` time zone, with no I/O. `Host::wall_clock` and `Host::time_zone` give the core the wall clock (the fake host's keeps pace with the harness's clock) and the zone (`TimeZone::try_system`). A scheduled job's timer is armed for its next run, or for 60 s if that is sooner, so a step of the wall clock is followed within a minute. |

**Startup ordering** (`main.rs`, `run.rs`). Order matters because of
`fork` and `set_var`:

```
main():
    parse CLI (clap)                                   # exit 64 on usage error
    install panic hook; ignore SIGPIPE
run():
    validate (pinout-core, RealHost; shell variables not run)      # exit 1; 3 if the only
                                                                   #   errors are taken names
    warn about, or clean (--clean-stale), dead instances of the same app id
    daemonize if --daemon
    build the Core: global, stage and group values pinned,         # exit 1
        shell variables run with blocking waits
    write the pid file; apply [app.limits], [app.env]              # still single-threaded
    build the tokio runtime (2 workers); run the supervisor
    if the supervisor is lost: emergency cleanup, exit 2
```

---

## 14. Errors, exit and cleanup

### 14.1 Error types

| Layer | Type | Notes |
|---|---|---|
| `shr` | `ShrError`, `MapError` | §4.3 |
| core | `EvalError`, `FieldError`, `Diag`, `Rejection` | values; never panics |
| runtime | small `thiserror` enums per module (for example `CreateError` in `pinout::objects`) | whether a failure is fatal is decided by the core from the event that reports it |
| CLI edge | `ExitCode` | every subcommand returns one |

There is no `anyhow` and no single `RuntimeError`. `ExitCode` is an enum
with the values of §15.1, and `main::dispatch` maps outcomes to it in one
place. A validation failure whose only errors are `objects::exists` (a
name that is already taken) exits 3, not 1. `ctl` exits 64 for a command
it cannot parse and 2 when no answer comes in time.

### 14.2 The shutdown path

`Core::begin_shutdown(code, reason)` is the only way into `Stopping`. It
is idempotent: a second call keeps the most severe exit code and changes
nothing else. Escalation (C-6a) is a separate entry point,
`Core::escalate`. Every exit route, including internal errors and task
panics, goes through one of these two. The supervisor loop exits only on
`Effect::Exit`, which the core emits after `ObjectsDestroyed`. So "objects
destroyed before exit" holds on every path the process survives (NF-7).

### 14.3 Panics and lints

- `main` installs a panic hook that writes a clear message to stderr and
  to the log. What happens next is decided where the panic is caught.
  Before the `CreateObjects` effect, there is nothing to clean up
  (NF-6a).
- **Lints** are set once, in `[workspace.lints]`, and every crate opts in
  with `lints.workspace = true`:

  | Lint | Level |
  |---|---|
  | `unsafe_code` (rustc) | deny; allowed with `#![allow(unsafe_code)]` in `libshr-sys`, `shr` and `pinout::os` only |
  | `missing_debug_implementations` (rustc) | warn |
  | `clippy::unwrap_used`, `expect_used`, `panic`, `indexing_slicing`, `arithmetic_side_effects`, `todo`, `dbg_macro` | deny |

  `clippy.toml` lets test code unwrap, expect, panic and index; test
  files that need more carry a module-level `allow` with a reason. The CI
  gate runs clippy with warnings as errors. Two things the first draft
  named are not configured: `clippy::undocumented_unsafe_blocks` (SAFETY
  comments are a convention checked in review) and `disallowed-methods`
  entries for the clock (the core's purity is kept by its dependencies
  and by review).
- The release profile keeps `panic = "unwind"`: the panic boundary needs
  unwinding.
- Tasks are spawned through `exec::spawn(name, ctx, fut)`. It wraps the
  future in a `CatchUnwind` and turns a panic into
  `Event::TaskPanicked(name)`, which the core turns into an orderly
  shutdown with exit code 2. `exec::spawn_blocking` does the same for
  work on the blocking pool. The supervisor task itself runs inside the
  same kind of wrapper, and a panic there leaves `run` with the `Core`
  lost. So `run` holds a copy of the manifest, shared with the executor
  behind a mutex, and runs the **emergency cleanup**
  (`pinout::emergency`): SIGKILL to the process group of every instance
  in the manifest's `proc` lines, destroy the manifest's objects, remove
  the manifest and the pid file, exit 2. That path needs no supervisor,
  no async runtime and no logger. Debug builds have a fault switch
  (`PINOUT_FAULT_SUPERVISOR_PANIC`) so that a test can take this path; a
  release binary has none.

### 14.4 The manifest as a recovery record

The manifest (§5.5) is written **before** the objects it names are
created, so nothing can exist that it does not list. Its header carries
the application id, pinout's pid and the start time of the pinout
process, which tells a live owner from an unrelated process that was
later given the same pid. It lists each object with its role (`owned`,
`exported`, `persist`, `imported`, `runtime`, `control`), each group's
map access (`access <group> <map> r|rw|w`), and each live instance
(`proc <group> <index> <pid>`, rewritten on spawn and reap, coalesced to
at most one write per 100 ms). Lines of an unknown type are skipped, so
an older `clean` can read a newer manifest. The `proc` lines serve the
emergency cleanup above. They also make `clean` cheaper than scanning
`/proc/*/environ`, which stays as the fallback for processes the manifest
missed.

`clean` decisions: a target that is not found exits 0 (cleaning twice is
harmless); `--force` on a live instance kills the owning pinout first.

---

## 15. Testing

[TESTING.md](TESTING.md) is the full plan. This section says how the
design makes the code testable, and what was built.

### 15.1 Unit and property tests (`pinout-core`, `shr`)

- Config golden tests, and one negative test per diagnostic `code`,
  enforced by a test that walks `CODES` (§5.2). Diagnostics and the
  status and describe documents are snapshotted with `insta`.
- The schema table is held against the validator in both directions, and
  the generated schema is checked with the `jsonschema` crate against
  every example config (§5.1).
- Variable table tests for every rule in §4.4, as listed in spec §16.
- `proptest` for templates and expressions (§5.3), seeds and snapshots
  (§11), the control-line parser (round trip of percent-encoding), the
  managed-line grammar (`tests/proto_props.rs`), and the core driven by
  random event sequences (`tests/core_props.rs`).
- `cargo fuzz` targets in `fuzz/`: `config`, `template`, `expr`,
  `control_line`, `core_events`, `manifest`, `seed_file`, `snapshot`,
  `http_request`, `managed_line`, `tee_items`. All but the last depend on
  `pinout-core` only; `tee_items` runs the tee on real queues and needs
  libshr.
- `shr` tests against real `/dev/shm`, with names
  `pinout_test_<pid>_<n>`, and a drop guard that destroys them
  (`shr::testing`, behind the `testing` feature).

### 15.2 Core state-machine tests

Because the core is pure (§1), most supervisor behaviour is tested without
processes, with `pinout_core::testing::Harness` (behind the `testing`
feature): a virtual clock, fake pids, and an automatic answer to every
effect, so a scenario scripts only the events it is about.

```rust
let mut h = Harness::new(CONFIG);
h.start();
h.command("restart server");
expect!(h, Effect::Stop { .. });
h.advance(Duration::from_secs(1));
h.expect_state("server", 0, "ready");
```

After every event the harness checks every invariant of §15.3, so every
scenario is also an invariant test. Most of the spec §16 scenarios run
here first, in milliseconds (`crates/pinout-core/tests/`: `lifecycle.rs`,
`reload.rs`, `managed.rs`, `tap.rs`, `board.rs`, `observe.rs`).

### 15.3 Conformance with the Quint models

The three models are not only design aids. They are also test oracles,
for all three: `lifecycle.qnt`, `reload.qnt` and `tap.qnt`.

1. **Invariants as Rust checks.** Every invariant of a model's `safety`
   has a Rust function with the same name, in `pinout_core::conform`
   (lifecycle), `conform::reload` and `conform::tap`:

   | Model | Invariants | Notes |
   |---|---|---|
   | `lifecycle.qnt` | 14 (`atMostOneLive`, `startupOrder`, `shutdownOrder`, `readyMeansChecked`, `giveUpBound`, `criticalShutsDown`, `canProgress`, …) | plus 3 invariants of the code that the model has no variables for: `noDuplicateOps`, `shutdownDropsOps`, `countersConsistent` |
   | `reload.qnt` | 11 (`objectsForLive`, `objectsForInstalled`, `batchBound`, `minReadyKept`, `slotsKept`, `converged`, …) | functions of the core alone |
   | `tap.qnt` | 8 (`noDuplicates`, `fifoPerWriter`, `copyOrdered`, `conservation`, `noStranded`, `cleanAfterUntap`, `copyFromTee`, `canProgress`) | functions of the core **and a simulated environment** |

   The tap model speaks mostly about things the core cannot see: queues,
   writers, the tee, a consumer. `conform::tap::Env` is the model's
   environment as data: writers that apply the messages pinout really
   sent, the tee, the consumer, and the queues as ideal FIFOs. The
   harness keeps one for the first queue tap of a run and lets a little
   traffic flow before every event. `fifoPerWriter` is not required after
   an unordered untap (MP-9c).

   Where the code has something a model lacks (tool groups, `scale`,
   unkillable processes, escalation), the function says how it treats
   it.
2. **Trace replay.** `cargo xtask replay` replays traces produced by
   `quint run --mbt --out-itf` against the core. The replay
   (`crates/pinout-core/tests/conformance/{lifecycle,reload,tap}.rs`,
   with the ITF reader in `itf.rs`) maps each model action to an event
   for the core, or to one of the core's own actions run one at a time
   (`Core::step_event`, `Core::step_internal`, `Core::step_reload`), and
   checks after each step that the projection of the core's state onto
   the model's variables equals the trace's state.

   | Model | Configurations | Fixed traces |
   |---|---|---|
   | lifecycle | `lc_one`, `lc_stages`, `lc_critical`, `lc_never`, `lc_wide` | 120 (24 each) |
   | reload | `rl_change`, `rl_two`, `rl_roll`, `rl_cmds`, `rl_full` | 120 (24 each), plus 4 pinned |
   | tap | `tap_hold`, `tap_nohold`, `tap_small`, `tap_restarts`, `tap_3w`, `tap_2w3i` | 144 (24 each) |

   The fixed traces are checked in under
   `crates/pinout-core/tests/conformance/traces/` and replayed by the
   ordinary test run. `cargo xtask replay --regen` rebuilds them with a
   fixed seed; `cargo xtask replay --fresh <n>` generates and replays
   `n` new traces per configuration with a fresh seed (the seed is
   printed, and `--seed` repeats a run).

   **Guided generation.** Plain random simulation of a model's `step`
   mostly ends in an early crash or shutdown, and such traces exercise
   little. So `xtask` generates a wrapper module per configuration that
   imports the model unchanged and defines a `guided` step: the same
   actions of the same model, chosen with a bias. For lifecycle, towards
   getting the application up and then towards commands and faults; for
   reload, towards reloads while running (and `destroyObj` only when no
   exit is waiting to be reported, because the core hears of a death only
   through `onExit`); for tap, traffic, protocol steps and restarts in
   proportions that get most runs through a whole tap and untap. Every
   guided trace is a trace of the model: the bias changes which traces
   are drawn, not which are possible. The wrappers are written to
   `target/itf`, never into `spec/`.

   `rl_cmds` is `rl_roll` with `MAX_CMDS = 2`. Every other reload
   configuration has `MAX_CMDS <= 1`, which leaves `startCmd` unreachable
   (a slot is stopped only by `stopCmd`, which uses up the one command).
   The 4 pinned traces (`traces/reload/pinned/`) take paths the guided
   generator reaches about once in a thousand runs, among them a backoff
   timer that fires on a slot beyond a shrunk group's new count.
3. **Mutation parity.** The mutants listed in `spec/README.md` are
   re-created as `cfg(mutant = "...")` switches in the core, 20 in all.
   `cargo xtask mutants` builds the core's tests with each switch on and
   requires that at least one test fails:

   | Model | Mutants | Must be caught |
   |---|---|---|
   | lifecycle | 8 | 7; `exit_in_shutdown_follows_policy` is harmless in the model too, and is reported, not required |
   | reload | 8 | 7; `roll_before_removed_exit` is harmless in the model too |
   | tap | 3 | 3 |

   A required mutant that survives means the conformance mapping lost
   coverage. `backoff_ignores_config` is the reason for the pinned
   traces: the fixed random set did not reach it.

This is what ties the implementation to the reasoning in the models, rather
than leaving the models as documentation.

### 15.4 Integration tests

`crates/pinout/tests/it/`, with `pinout-testproc` (`tests/testproc`), a
helper binary driven by flags that plays every kind of component. Each
test gets a unique app id, `/dev/shm` names, and a `tempfile` work dir. A
`Run` helper (`harness.rs`) starts `pinout run`, follows its JSON log to
wait for events (with timeouts, no fixed sleeps), and cleans up after
itself, so a failing test leaves nothing behind. The scenarios run in the
ordinary `cargo test`; only the performance tests, the soak and chaos
runs and the compile check for the static target are `#[ignore]`d. The
CI gate (`cargo xtask ci`) runs the performance tests in a release build
and the compile check, each by name; `cargo xtask soak` runs the soak and
chaos tests. `examples.rs` runs the example applications of `examples/`
as shipped. The workflow in `.github/workflows/ci.yml` runs the gate on
x86_64 and aarch64 runners (NF-8c).

### 15.5 Performance checks

`crates/pinout/tests/it/perf.rs`, `#[ignore]`d by default:

- 500 instances and 100 objects: less than 5 s to Running, and less than
  50 MB RSS for pinout (NF-5a). The RSS bound is asserted in release
  builds.
- Exit detection and command latency: under 50 ms at p99 (NF-3).
- Idle CPU: under 0.5 % (NF-4).

---

## 16. Module map

| Requirement area | Spec | Code |
|---|---|---|
| Config (CFG) | §3 | `pinout-core::{raw, validate::{read, vars, check}, model, plan, diag, schema, units}` |
| Variables (NS) | §4 | `pinout-core::vars::{scope, eval, draws, template, expr, value, builtins, secret}`; `pinout-core::slot::eval` |
| Outside world | §1.1 | `pinout-core::host` (`Host`, `FakeHost`); `pinout::host` (`RealHost`) |
| Objects (SO) | §5 | `shr::{queue, map, kind, options, buf, error}`; `pinout-core::objects`; `pinout::objects` (create, destroy), `pinout::objects::manifest`, `pinout::exec::objects` |
| Stages, lifecycle (ST, P) | §6, §7 | `pinout-core::{app, slot, event}`; `pinout::{os::spawn, os::pidfd, os::sys}`, `pinout::task::{start, stop, shell, action}`, `pinout::exec::instance` |
| Supervision (S) | §7.6 | `pinout-core::slot::restart`, `pinout-core::critical` |
| Control (C) | §8 | `pinout-core::control::{parse, select, sched}`; `pinout::control::{reader, reply}`, `pinout::ctl` |
| Reload (C-7) | §9 | `pinout-core::reload::{diff, fingerprint, machine}`; the load in `pinout::exec::supervisor` |
| Managed (MP) | §10 | `pinout-core::managed::{proto, tap}` and `managed` itself; `pinout::exec::{managed, tap}`; `pinout::tee` |
| Blackboard (BB) | §11 | `pinout-core::board::{seed, snapshot, access, finish}`; `pinout::{board, mapcli}`, `pinout::exec::fanout` |
| Observability (O, I) | §12 | `pinout::observe::{log, output, rotate, metrics, notify, time}`, `pinout::{http, httpreq}`; `pinout-core::{status, notify}` |
| Host (H) | §13 | `pinout::host::{limits, daemon, pidfile, systemd}`, `pinout::exec::hooks` |
| CLI | §14 | `pinout::{main, cli, run, check, ctl, discover, clean, mapcli, tee, exit}` |
| Robustness (NF) | §15 | `pinout::exec` (spawn wrapper, supervisor), `pinout::emergency`, lints in `Cargo.toml` `[workspace.lints]` |
| Model conformance | spec/ | `pinout-core::{conform, conform::reload, conform::tap, testing}`; `xtask` (`replay`, `mutants`) |

**Build order** followed the milestones (§17 of the spec). The core grew
first in each milestone, with harness tests, and the runtime was wired to
it after:

| Milestone | Core first | Then runtime |
|---|---|---|
| M1 | — | `libshr-sys`, `shr` |
| M2 | `raw`, `validate`, `vars`, `diag`, `plan` | `pinout check` |
| M3 | `app`, `slot`, `critical`, harness + lifecycle conformance | spawn, pidfd, launch/ready/stop tasks, logging, output |
| M4 | `control`, `sched` | readers, `ctl`, `list`, `clean`, signals, health, jobs, hooks, daemon |
| M5 | `reload`, `board`, `status`, `notify`, `schema`; reload conformance | replies, maps, snapshots, `pinout map`, notifications, systemd, fan-out, HTTP documents |
| M6 | `managed`, `managed::tap`; tap conformance | channel tasks, tap supervision, output taps (§10.6) |
| M7 | partly built | built: lock, calendar schedules, read-only maps, held commands, MCP tools, built-in ready checks, reload overlays; not built: affinity |

---

## 17. Changes made during implementation

The first draft of this document was written before the code. This
section lists where the code came out differently, and what the draft
named that was not built. The numbered sections above describe the code
as built; [PLAN.md](PLAN.md) tracks the open items.

### 17.1 Refinements the first draft made to the specification (kept)

1. **§1.1 workspace:** the `pinout-core` crate (pure core) and `xtask`.
2. **§1.4 `Queue`:** the remove buffer is a separate `RecvBuf`, with
   `ItemRef` for copy-free forwarding. `ObjectKind` has an object-safe
   twin `DynKind` and a `KINDS` registry (§4.4).
3. **§5.5 manifest:** `proc <group> <index> <pid>` lines for emergency
   cleanup and a faster `clean` (§14.4).
4. **§7.2 / §1.3:** children are spawned with `std::process` plus pidfds,
   never `tokio::process` (§7.4).
5. **§6.2 step 3:** daemonizing happens before the async runtime starts.
   Validation therefore runs single-threaded (§13).

### 17.2 Decisions that changed

| Topic | First draft | As built | Section |
|---|---|---|---|
| Core and libshr | `pinout-core` used `shr` for type names | The core does not depend on `shr`; a `Host` trait injects everything from outside | §2, §5.6 |
| Handles | `Send`, not `Sync`; one handle per thread | `Send + Sync`, because libshr 0.20.0 documents sharing; per-thread `RecvBuf` | §4.1 |
| Map errors | `SH_ERR_EXIST` for an existing key | `SH_ERR_CONFLICT` from `add` is `Exists`; meaning depends on operation and status | §4.3 |
| Config parsing | serde-derived structs with `deny_unknown_fields` and `Spanned` | A hand-written spanned tree over `toml_edit` with typed readers | §5.1 |
| Schema and reference | Derived with `schemars` from the config types | Generated from a static key table, held against the validator by a test | §5.1 |
| Diagnostics | `miette` snippets plus a plain renderer | The plain renderer only | §5.2 |
| Shell variables | A `ShellRunner` trait | `Host::run_shell` | §5.4 |
| Secret scrubbing | Aho-Corasick automaton | Ordered set, searched value by value | §5.4 |
| Time | `tokio::time::Instant` in an envelope | `Time`, an offset passed to `Core::handle`; timers in one task's map, not a `DelayQueue` | §6.2 |
| Events and effects | One `Start` effect and a start task; cancel ids | `Launch` and `AwaitReady`; `Cancel { slot }`; the full list is in §6.2 | §6.2, §7.3 |
| Slot states | `PreCheck` and `Launching` | One `Launching` state; `Queued` added; `After` in place of `AfterStop` | §7.1 |
| Restart decisions | The specification's prose | The model: a failed start backs off whatever the policy; exits under `always` count even with status 0 | §7.7 |
| Fingerprint | `blake3` over templates rendered at group level | 128-bit FNV-1a over the validated definition, nothing rendered | §9 |
| Managed channel | A channel task that parses and runs the handshake | The runtime forwards lines; grammar, handshake and rate limit are the core's | §10.1 |
| Drain detection | The tee's `idle` line | `AwaitTapDrained` / `TapDrained`, proved by the tee's exit | §10.4 |
| The tee's supervision | A hidden slot of a built-in group | A runtime-supervised child with a `proc` line under `pinout.tee` | §10.5 |
| Refusals in taps | Not covered | Tapping: fail and switch back. Untapping: suspend | §10.4 |
| Logging | `tracing`, `tracing-subscriber`, `syslog`, `file-rotate`, `tracing-journald` | A purpose-built logger; syslog and journald as datagrams | §12.1 |
| systemd | `sd-notify` | The protocol spoken directly | §13 |
| System calls | `rustix` | `libc`, in `pinout::os` | §7.4 |
| HTTP documents | `Event::Query` | A query channel beside the event channel | §12.3 |
| Errors at the CLI edge | `anyhow` | `ExitCode` and per-module error enums | §14.1 |
| Integration tests | `#[ignore]`d, run in CI | In the ordinary test run; only the performance, soak and chaos tests are ignored | §15.4 |
| Fan-outs and reload | Not covered | A full reload that changes the fan-outs is rejected | §9 |

### 17.3 Named in the first draft, not built

- `libshr-sys`: the `bindgen` feature and the job that diffs generated
  against hand-written declarations; `pkg-config` lookup; the
  git-describe version fallback (§3).
- The skiplist kind (§4.4). The `head-age`, `skiplist` and `journald`
  cargo features were declared, never used, and have been removed (§2).
- Source-annotated diagnostics (§5.2).
- `clippy::undocumented_unsafe_blocks` and the `disallowed-methods` list
  for the clock (§14.3).
- A `criterion` benchmark for the status documents (§12.3).
- The P3 items not built yet: affinity, skiplists.
- SO-1b in full: a new kind is one trait impl in `shr`, but the core and
  the binary each need a small addition too (§4.4).

## 18. Design risks

| Risk | Mitigation |
|---|---|
| `sh_vec_s` layout or memory-ordering differences on aarch64 | A layout test per target; the CI workflow runs the gate on a native aarch64 runner (NF-8c), where it passes. |
| Hand-written FFI declarations drift from the libshr headers | `libshr.rev` pins the revision; `build.rs` checks required symbols and detects optional ones. There is no automatic comparison with the headers (§3). |
| Conformance mapping drifts from the models | Mutation parity (§15.3) fails when the mapping loses power; pinned traces cover paths the random set misses. |
| Guided traces miss a region of a model | Fresh-seed runs (`cargo xtask replay --fresh`); every survivor among the mutants is investigated, which is how the pinned traces came about. |
| The schema table and the validator disagree | The two-way test of §5.1. |
| A kind known in two places (`shr` and the core) | Both tables are small; a kind the core lists and `shr` lacks is refused at validation (`available: false`) or at creation (`Unsupported`). |
| The supervisor becomes a bottleneck at 500 slots | Counters kept per transition (§7.8); the 500-instance test (§15.5); heavy work never on the supervisor. |
| `Draws` mutex as hidden shared state | Only counters and cycles; no I/O under the lock; the inline fast path avoids it for most groups (§5.4). |
| A shared handle keeps old mappings while a thread blocks | Threads that block for long open their own handle (§4.1). |
| libshr features arrive or change | Confined to `shr` behind `cfg`s detected by `build.rs` (§3); pinout code calls only `shr`. |
| Pre-exec code that allocates or deadlocks | Values computed before fork; only raw `libc` calls inside (§7.4). |
| `PR_SET_PDEATHSIG` tied to the spawning thread | Instances are spawned from runtime worker threads only (§7.4). |
| A killed tee loses the item it held | At most one item, never a duplicate; a tee stopped with SIGTERM loses nothing (§10.5). |
