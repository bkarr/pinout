# pinout — Requirements

Status: Draft 3 · 2026-12-17
Companion document: [SPECIFICATION.md](SPECIFICATION.md)

## 1. Purpose

pinout is a process orchestrator for Linux. It assembles an *application*
from independent processes that run asynchronously and communicate through
shared-memory data structures from **libshr**: queues (`shared_q`), maps
(`shared_map`) and, as libshr adds them, further types such as skiplists. One
declarative TOML file describes the whole application: the shared objects it
needs, the processes that use them, how many instances of each to run, and
how to start, check, stop and restart them.

pinout creates the shared objects, then starts the processes **stage by
stage, in the order the file lists the stages**. It supervises the processes,
restarts them when they fail, and shuts the application down **stage by stage
in reverse order**, destroying the shared objects last.

**Design idea: a breadboard for processes.** pinout treats an application
the way an electronics breadboard treats a circuit. Processes are the
components, each with a *pinout*: the objects it reads and writes, and the
settings that connect it. libshr objects are the wires. The TOML file is the
schematic, and pinout is the board, which powers components up in order and
down in reverse. As on a breadboard, the circuit stays live while you work on
it. You can clip a probe onto a wire (tap a queue, watch a process's output),
swap a component for a debug build (reload a group), or move a jumper
(re-point a managed process's output) without tearing the circuit down. Goal
G8 makes this a requirement; reload (C-7), introspection (§2.10) and managed
processes (§2.11) carry it out.

### 1.1 Goals

- **G1. Composable applications.** An application is a set of shared objects
  (queues, maps and later skiplists) and a set of processes, arranged in
  ordered stages. Variables let one definition produce many instances that
  differ in port, id or other parameters.
- **G2. Declarative, checked configuration.** The application is described
  in TOML. It is validated by typed deserialization before anything runs,
  and errors name the file, line and key.
- **G3. Self-contained deployment.** pinout is a single binary with no
  interpreter runtime, linked to libshr.
- **G4. Correct, low-latency supervision.** Failures are detected by events,
  not by polling. A process is never confused with another that later reuses
  its pid, and restart loops are bounded.
- **G5. Extensible to new libshr types.** A new shared-object type can be
  added without changing how stages, processes or control work.
- **G6. Operable.** Running applications can be controlled and inspected
  from the command line and over shared-memory control queues, and pinout
  fits under systemd.
- **G7. Many instances per host.** Several instances of the same
  application, or of different applications, can run on one host at the same
  time without colliding. pinout makes the names of the shared objects it
  creates unique to each instance, by default with its own pid. Host
  resources that pinout cannot make unique, such as TCP ports, are supplied
  through variables, from the config or the command line.
- **G8. Live rewiring.** The breadboard idea above: a running application
  can be changed piece by piece. A process group can be restarted with a new
  definition (executable, arguments, environment, instance count), groups
  can be added or removed, queues can be tapped, and managed processes
  re-pointed, while the rest keeps running and the shared objects, with
  their contents, stay in place.

### 1.2 Non-goals

- **Multi-host orchestration.** pinout manages processes on one host. It
  does not coordinate across hosts.
- **Container or cgroup isolation, and image management.**
- **Replacing an init system.** pinout runs *under* systemd (or another
  init) as one service per application instance.
- **Application payload formats.** pinout does not define or inspect what
  applications put in their queues, maps or skiplists. It only reads its own
  control queues and the channels of managed processes (§2.11).
- **Multiple users.** All processes of an application run as the same user as pinout. pinout does not set ownership or permissions on the objects it creates.
- **Data persistence.** pinout does not save or restore the contents of
  shared objects across restarts of the application. An object lives as long
  as the application that created it, unless the application marks it to
  persist.

### 1.3 Terms

| Term | Meaning |
|---|---|
| Application | What one pinout config file describes. |
| Application instance | One running pinout process and everything it manages. Identified by application id plus pinout's pid. |
| Shared object | A libshr data structure in `/dev/shm` that pinout creates, imports or destroys: a queue (`shared_q`), a map (`shared_map`), and later a skiplist. |
| Object kind | The libshr type of a shared object: `queue`, `map` or `skiplist`. |
| Logical name | The name a shared object has in the config (e.g. `output_q`). Processes refer to it through the variable of the same name. |
| Physical name | The name of the object in `/dev/shm` (e.g. `output_q_48121`), made unique to the application instance. |
| Stage | A named, ordered group of process groups. Stages start in the order they're listed and stop in reverse order. |
| Process group | One named process definition, run as N process instances. It belongs to exactly one stage, except tool groups (I-5), which belong to none. |
| Process instance | One OS process of a process group. |
| Namespace | A scope of variables used for `${...}` substitution. |
| Control queue | The queue pinout reads commands from, sent by operators (through the CLI) or by the application's own processes. |

Requirement keywords **MUST**, **SHOULD** and **MAY** are used as in
RFC 2119. Each requirement also has a priority:

- **P1**: needed for the first usable version, one that can run a real
  application.
- **P2**: planned for the 1.0 release.
- **P3**: later, or only if a need appears.

---

## 2. Functional requirements

### 2.1 Configuration (CFG)

| ID | Pri | Requirement |
|---|---|---|
| CFG-1 | P1 | An application MUST be described by one primary TOML config file, named on the command line. |
| CFG-2 | P1 | Loading MUST reject unknown keys, values of the wrong type and missing required keys. Each error MUST name the file, line, column and key path (e.g. `app.toml:42:7: process.writer.instances: expected integer`). |
| CFG-2a | P2 | Semantic validation (undefined variables, missing executables, name clashes and so on) SHOULD report every error it finds in one run, not stop at the first. |
| CFG-3 | P1 | Every string value in the config MUST support `${name}` substitution from the namespace. `$$` MUST produce a literal `$`. A `$` that isn't followed by `{` or `$` MUST be left as is, so shell text such as `$HOME` or `$1` in shell commands passes through unchanged. |
| CFG-3a | P1 | Every numeric field (instance counts, sizes, delays and so on) MUST accept either a literal number or a string that resolves to a number, e.g. `instances = "${server_count}"`. A value that doesn't resolve to a number of the right range MUST be a validation error. |
| CFG-3b | P2 | Time values SHOULD accept a number of seconds or a string with a unit (`"500ms"`, `"5s"`, `"2m"`). |
| CFG-4 | P1 | A config MUST be able to describe: application identity: id, title, description (§2.1); variables (§2.2); shared objects: queues, maps and later skiplists (§2.3); **stages**, each an ordered list of process groups, with stage order taken from the order in the file (§2.4); supervision and failure policies (§2.5); logging and health reporting (§2.7); introspection and tool groups (§2.10); managed processes and their settings (§2.11); host settings: environment, resource limits, start and exit commands, scheduled jobs, change watch, optional singleton lock (§2.8). |
| CFG-4a | P1 | A config MUST give the application an **id** (`[a-z0-9_-]+`, which MAY use variables, e.g. `"demo_${region}"`). The id is used to find and address running application instances and to name control objects. A title and description MAY be given. |
| CFG-5 | P1 | Names MUST be unique within their kind: stage names; process group names **across all stages**; shared object logical names (across all object kinds); scheduled job names. Duplicates MUST be a validation error. |
| CFG-5a | P1 | A shared object's logical name is also a global variable, so it MUST NOT clash with a variable defined in the config. A clash with a variable supplied on the command line MUST be an error too, rather than either one silently winning. |
| CFG-6 | P1 | Variables MUST also be suppliable at start time, on the command line, as **variable files** and as **`name=value` pairs**, in any order and mixed. They are added to the global namespace. |
| CFG-7 | P1 | The primary config MUST be able to list variable files to load. Their paths MAY use variables supplied earlier. |
| CFG-7a | P1 | A variable file MUST be a TOML file of name/value pairs. Values may be strings, numbers, booleans, arrays or tables. JSON variable files SHOULD also be accepted. |
| CFG-7b | P1 | **Precedence**, lowest to highest: the config's own variable definitions, then variable files listed in the config, then command-line files and pairs in the order given. Later wins: the config holds defaults, and the command line overrides them. |
| CFG-7c | P1 | A missing variable file, or a command-line argument that is neither an existing file nor `name=value`, MUST be an error. |
| CFG-8 | P2 | `pinout schema` SHOULD print a JSON Schema of the config format, so editors with a TOML language server (e.g. taplo, in VS Code or Neovim) can validate and complete configs as they're typed. |
| CFG-10 | P1 | A reference to an undefined variable MUST be a validation error, reported before anything is created or started. Every template in the config MUST be checked, including those used only later, e.g. in stop steps or on restart. |

### 2.2 Namespaces and variables (NS)

| ID | Pri | Requirement |
|---|---|---|
| NS-1 | P1 | Variables MUST be resolved through nested scopes: **process instance → process group → stage → global**. A name not found in a scope is looked up in its parent. A name defined in an inner scope hides the same name in an outer one. |
| NS-1a | P1 | The global scope MUST be built by merging, in the precedence order of CFG-7b: config definitions, then config-listed variable files, then command-line files and pairs. |
| NS-1b | P2 | A stage MAY define variables shared by all process groups in that stage. |
| NS-2 | P1 | Variables MUST support these kinds: **literal** (string, integer, float, boolean, array or table); **shell** (the output of a shell command, run when its scope is built, typed as a string, integer or list of lines); **counter** (an integer sequence with a start and a step, both of which may be variables); **cycle** (round-robin over a list, literal or a list variable); **map** (looks up a key, usually a variable, in a table, with an optional default for a missing key); **expr** (an integer arithmetic expression over literals and variables); and, at P2, **file** (the contents of a file, see P-11c). |
| NS-2a | P1 | A shell variable whose command fails (non-zero exit, timeout, or output that can't be parsed as the declared type) MUST be an error. |
| NS-2b | P1 | An expression MUST support: integer literals; variable references written `${name}`; the operators `+ - * / %` with the usual precedence; unary minus; and parentheses. Arithmetic is 64-bit signed. `/` truncates toward zero. Division or remainder by zero, overflow, and a variable that isn't an integer MUST be errors. Example: `node = { expr = "${counter} % ${nodes}" }`. |
| NS-2c | P2 | Expressions SHOULD also support the functions `min(a, b)` and `max(a, b)`. Example: `batch = { expr = "max(1, ${server_count} / 8)" }`. |
| NS-2d | P1 | An expression that references a stateful variable is evaluated per process instance, using that instance's pinned values (see NS-3). |
| NS-3 | P1 | A stateful variable (counter or cycle) MUST draw **one value per process instance** by default, wherever it is defined. The value is pinned for the instance's lifetime, restarts included. Every reference in that instance, including inside expressions, sees the same value. |
| NS-3a | P1 | A stateful variable MAY declare `per = "group"` or `per = "stage"` (NS-7c) to draw once per process group or per stage instead, with all instances below sharing the value. |
| NS-3b | P1 | Counters MUST never hand out a value twice in one application instance. An instance created later (e.g. by a `start` command) gets the next value, even if an earlier instance has stopped. |
| NS-4 | P1 | `${name.length}` MUST give the number of elements of a list variable (or of keys of a table variable). |
| NS-4a | P1 | A list substituted into a string MUST be rendered as its elements joined by single spaces, e.g. `args = "${hosts}"` becomes `h1 h2 h3`. |
| NS-4b | P1 | `${name.key}` MUST give the value under `key` in a table variable. A key that doesn't exist MUST be an error. Variable names therefore cannot contain `.`. |
| NS-4d | P2 | `${name[i]}` SHOULD give element `i` (0-based) of a list variable. An index out of range MUST be an error. |
| NS-4c | P1 | Substituting a table directly into a string MUST be an error. |
| NS-5 | P1 | Every shared object's logical name MUST be a global variable whose value is the object's physical name, for every object kind. So `args = "${output_q} ${token_map}"` passes the real `/dev/shm` names to the process, and the process never needs to know how pinout makes names unique. |
| NS-6 | P1 | pinout MUST provide built-in variables under the reserved name `pinout`, which MUST NOT be defined by the config or on the command line: `${pinout.app_id}` (application id), `${pinout.pid}` (pinout's own pid), `${pinout.host}` (short hostname), `${pinout.control_q}` (physical name of the control queue), `${pinout.env.NAME}` (pinout's environment, P-11b) — available everywhere; `${pinout.stage}` — stage scope and below; `${pinout.group}` — group scope and below; `${pinout.instance}` (0-based index of the process instance within its group) — instance scope; `${pinout.instance_pid}` (OS pid of the process instance) — after spawn only: ready checks, on-ready messages, stop and restart steps. |
| NS-6a | P1 | Using a built-in where it isn't available (e.g. `${pinout.instance_pid}` in `args`) MUST be a validation error. |
| NS-7 | P1 | Within a scope, variables MUST be evaluated in dependency order, whatever order they're written in. A dependency cycle MUST be a validation error that names the variables in the cycle. |
| NS-7a | P1 | When a command-line value overrides a config variable (CFG-7b), every variable that depends on it MUST see the overriding value. E.g. config `port_base = 29000`, `admin_port = { expr = "${port_base} + 1000" }`, with `port_base=31000` on the command line, gives `admin_port` 32000. |
| NS-7b | P1 | Each variable is evaluated at an **evaluation level**: global, stage, group or instance. By default this is the most specific level of anything it references. A variable that references a per-instance value (a counter or cycle, a built-in like `${pinout.instance}`, or another per-instance variable) is therefore itself evaluated per instance. E.g. `port_free = { shell = "check_port ${port}" }`, with `port` a counter, runs once per instance. |
| NS-7c | P1 | Any variable MAY set `per = "instance" \| "group" \| "stage" \| "global"` to choose a more specific level than its default (counters and cycles default to `instance`, NS-3). E.g. `slot = { shell = "allocate_slot", per = "instance" }` runs the command once for each instance even though it references nothing per-instance. Choosing a *less* specific level than its dependencies allow MUST be a validation error. |
| NS-7d | P1 | A shell variable's command MUST run once per evaluation (once per instance for a per-instance variable, once per group for a per-group one, and so on), and only after the variables it references are resolved. The result is pinned for the life of that instance, group or stage, restarts included. |

### 2.3 Shared objects (SO)

| ID | Pri | Requirement |
|---|---|---|
| SO-1 | P1 | pinout MUST manage shared objects of these kinds: **queue** (`shared_q`) at P1, **map** (`shared_map`) at P2, **skiplist** at P3. libshr provides the skiplist as of 0.20.0; pinout does not manage it yet. |
| SO-1a | P1 | Every shared object, whatever its kind, MUST have: a logical name; a kind; an **ownership** (see SO-2); a physical name; and options specific to its kind (e.g. max depth for a queue, size limit for a map). |
| SO-1b | P1 | Validation, creation, destruction, naming, ownership and cleanup MUST work the same for every kind. A new kind MUST need only: its creation options, and how to create, open, check existence of, and destroy it (G5). |
| SO-2 | P1 | Each shared object MUST have one of three ownerships: **owned** (the default): created by this application instance and private to it; its physical name is unique to the instance, by default `<logical>_<pinout pid>`; destroyed at shutdown. **exported**: created by this application instance under a **stable** physical name, by default the logical name, so that other applications can import it; destroyed at shutdown unless marked `persist`. **imported**: created by someone else; MUST already exist when the application is validated; pinout only checks that it exists and makes its name available, and never destroys it. |
| SO-2a | P1 | The physical name MUST be overridable with a template for owned and exported objects, e.g. `name = "demo_out_${region}"`, and MUST be given for imported objects. |
| SO-2b | P1 | An owned or exported object whose physical name already exists at startup MUST be a validation error (another instance holds it, or a crashed one left it behind). The exception is an exported object marked `persist`, which is reused as is. |
| SO-3 | P1 | pinout MUST create its control queue before any other shared object, and destroy it after all others. |
| SO-3a | P1 | The control queue's physical name MUST contain both the application id and pinout's pid, e.g. `pinout_ctl_<app_id>_<pid>`, so the CLI can find every running instance of an application from `/dev/shm` alone, with no pid files or other state, and several instances of one application don't collide (G7). |
| SO-3b | P2 | The control queue's maximum depth SHOULD be configurable, with a bounded default (e.g. 1024), so a runaway writer can't grow it without limit. |
| SO-4 | P1 | All owned and exported objects MUST be created after validation and before the first stage starts. They MUST be destroyed after the last stage has stopped, in reverse order of creation. |
| SO-4a | P1 | If creating any object fails, pinout MUST destroy the objects it has already created, then exit with an error. No process is started. |
| SO-4b | P1 | Destroying an object MUST be attempted even if destroying an earlier one failed. Every failure is logged. |
| SO-5 | P2 | pinout itself MUST be able to create owned objects while the application runs, for its own features (taps, MP-9). They are named like other owned objects (SO-2) and destroyed when no longer needed or at shutdown. Arbitrary run-time creation by command is not offered. |
| SO-6 | P1 | **Queue**: maximum depth (0 = unlimited). |
| SO-6a | P2 | **Queue**, further settings applied right after creation: `discard` (drop, instead of delivering, items that have exceeded `time_limit` or that the `target_delay` algorithm selects; this is libshr's meaning of the setting, and it does not make a full queue drop new items), `limit_lifo` (adaptive LIFO under load), `target_delay` (CoDel-style delay target), `level` (depth at which a level event fires), `time_limit` (item age at which a time-limit event fires). |
| SO-6b | P2 | **Map**: maximum size in bytes (0 = unlimited). When the limit is reached, the map evicts least-recently-written entries. |
| SO-6c | P3 | **Skiplist**: options to be defined when libshr provides it. |
| SO-6d | P1 | Kind-specific options MUST accept variables (CFG-3a), e.g. `max_depth = "${server_count}"`. An option that doesn't apply to the object's kind MUST be a validation error. |
| SO-7 | P2 | Before creating any object, pinout MUST check that it can create files in `/dev/shm`, and report a clear error if not. A bare libshr `SH_ERR_ACCESS` or `SH_ERR_PATH` is not clear enough. |
| SO-7a | P2 | pinout SHOULD log a warning at startup if free space in `/dev/shm` is below a configurable threshold. Maps and queues grow on demand, so running out shows up later as allocation failures in the processes, which are hard to diagnose. |

### 2.4 Stages and process lifecycle (ST, P)

| ID | Pri | Requirement |
|---|---|---|
| ST-1 | P1 | A config MUST define one or more **stages**. Each has a name and one or more process groups. Stage order is the order in which the stages appear in the file. Every group except a tool group (I-5) MUST belong to exactly one stage. |
| ST-2 | P1 | **Startup**: once shared objects are created, stages MUST be started in order. A stage has started when every instance of every group in it is ready (ready checks passed, P-6). Only then does the next stage begin. |
| ST-2a | P1 | Within a stage, all groups and instances MUST be started concurrently. |
| ST-3 | P1 | **Shutdown**: stages MUST be stopped in reverse order, each one fully stopped before the one listed above it begins stopping. Within a stage, groups and instances stop concurrently. |
| ST-4 | P2 | The number of instances being started or stopped at once SHOULD be limitable (default e.g. 64), to avoid a thundering herd of ready checks on a large application. |
| P-1 | P1 | A process group MUST define: a working directory; an executable; optional `prefix` and `args` strings; and an instance count. The command line is `prefix`, then `executable`, then `args`, split into words by shell quoting rules (quotes and backslashes are honoured) **without** running a shell. |
| P-1a | P2 | A group MAY set `shell = true` to run its command line through `/bin/sh -c "exec …"` instead, so redirections, pipes and `$VARS` work. The `exec` keeps the process's pid the same as the shell's, so supervision is unaffected. |
| P-1b | P1 | The instance count MAY be 0. The group is then defined but starts no instances until a control command starts some. |
| P-2 | P1 | Validation MUST check that the working directory exists, and that the executable exists and is executable. A relative executable is resolved against the working directory, and a bare name with no `/` is looked up on `PATH`. |
| P-5 | P1 | A group MAY define a **pre-check**: a shell command run before each instance is launched. If its exit status differs from the expected one (default 0, configurable, e.g. 1 for "this grep found nothing"), the launch doesn't happen and counts as a failed start (see §2.5). |
| P-5a | P1 | The pre-check MUST run before **every** launch, restarts included, not only the first. |
| P-5b | P2 | The pre-check MAY retry, with a number of attempts and an interval, before the start is counted as failed. |
| P-6 | P1 | A group MAY define a **ready-check**: a shell command run after an instance is launched, retried up to N times with an interval between attempts, until it returns the expected exit status (default 0). Until then the instance is *starting*. When it succeeds, the instance is *ready*. If the attempts run out, the start has failed (see §2.5). |
| P-6a | P1 | If the instance exits while its ready-check is still running, the start MUST fail at once, without waiting for the remaining attempts. |
| P-6b | P1 | Each ready-check attempt MUST have a timeout (default e.g. 30 s), so a hanging check command can't stall startup. |
| P-6c | P1 | A group with no ready-check is *ready* once it has stayed running for a short settle time (default e.g. 1 s, configurable, may be 0). |
| P-6d | P3 | Built-in ready checks MAY be offered as alternatives to a shell command: TCP port accepting connections, a file appearing, a line matching a pattern on stdout. |
| P-7 | P1 | A group MAY define **on-ready actions**, run each time an instance becomes ready, restarts included. One action kind is: add a message to a queue. The message has one or more fields (a libshr vector), each a template, e.g. `fields = ["${port}", "server${id}"]`. |
| P-7a | P2 | A further on-ready action kind: put a key/value pair into a map. Key and value fields are templates, e.g. register `server${id}` → `${pinout.host}:${port}`. |
| P-7b | P2 | A group MAY define **on-stop actions**, of the same kinds plus *remove a key from a map*. They are run each time an instance stops or exits for any reason, crashes included, before any restart. |
| P-7c | P1 | By default, a failed action (queue full, map limit reached, object missing) MUST be logged and MUST NOT fail the start or stop. |
| P-7d | P1 | An on-ready action MAY be marked `required = true`. If it fails, the instance's start has failed, and is handled like a failed pre-check or ready-check (§2.5). |
| P-8 | P1 | A group MAY define a **stop sequence**: an ordered list of steps run to stop an instance. Step kinds: **shell** (run a shell command, e.g. `echo quit. \| nc 127.0.0.1 ${port}`); **queue** (add a message to a queue, e.g. a quit command on the process's own input queue); **terminate** (send SIGTERM); **kill** (send SIGKILL); **signal** (send a named signal, e.g. SIGUSR1 or SIGINT). |
| P-8a | P1 | Each step MAY have a `wait`: before running the step, pinout waits up to that long for the instance to exit. If it exits during the wait, the sequence ends there. The sequence also ends as soon as the instance has exited between steps. |
| P-8b | P1 | A group with no stop sequence MUST use the default: terminate, then kill after 10 s. |
| P-8c | P1 | A step that fails (shell command errors, queue missing) MUST be logged, and the sequence MUST continue with the next step. |
| P-8d | P1 | A shell step MUST have a timeout (default e.g. 60 s). |
| P-9 | P2 | A group MAY define a separate **restart sequence**, with the same step kinds as P-8, used to stop an instance that's about to be restarted. Without one, the stop sequence is used. |
| P-9a | P2 | Restarting a whole group MUST be **rolling**: instances are restarted in batches of a configurable size (default: all at once). Each batch must be ready again (or have failed) before the next begins. |
| P-9b | P2 | The batch size MAY be a variable or expression, e.g. `batch = { expr = "max(1, ${server_count} / 8)" }`. |
| P-9c | P1 | A restarted instance MUST keep its pinned variables (same port, same id: NS-3) and go through the full start path again: pre-check, launch, ready-check, on-ready actions. |
| P-10 | P1 | After a stop sequence, pinout MUST make sure the instance has exited. If it is still alive after the last step plus a grace period (default: twice the longest `wait` in the sequence, at least 5 s), pinout MUST send SIGKILL. |
| P-10a | P1 | pinout MUST signal only the process it started, never a different process that has since been given the same pid. On Linux this means signalling through a pidfd. |
| P-10b | P1 | A process that survives SIGKILL (e.g. stuck in uninterruptible I/O) MUST be logged as critical. pinout keeps waiting for it in the background and does not block shutdown on it indefinitely. |
| P-10c | P1 | A process instance MUST NOT be relaunched (e.g. on restart) until its previous process has actually exited, so the two never hold the same port or pinned resources at once. |
| P-11 | P1 | A group MAY define environment variables, with templates, which are set for each of its instances. |
| P-11a | P1 | A group MUST be able to choose what it inherits from pinout's own environment: `inherit_env = "all"` (default), `"none"` (only a minimal set: `PATH`, `HOME`, `USER`, `LANG`, `TZ`), or a list of names and prefixes, e.g. `["DB_PASSWORD", "TLS_*"]`. So a secret given to pinout reaches only the groups that list it. |
| P-11b | P1 | Templates MUST be able to read pinout's environment as `${pinout.env.NAME}`, so a secret can be renamed or combined for a process, e.g. `env = { PGPASSWORD = "${pinout.env.DEMO_DB_PW}" }`. A missing variable is an error, unless a default is given. |
| P-11c | P2 | A variable kind **file** MUST read a value from a file, trimmed, e.g. `db_pw = { file = "${pinout.env.CREDENTIALS_DIRECTORY}/db_pw" }`. This supports systemd credentials and mounted secret files, which avoid secrets in environments altogether. |
| P-11d | P1 | A variable MAY be marked `secret = true`. Every value read with `${pinout.env.…}` or from a `file` variable is secret by default. Anything that depends on a secret is also secret. |
| P-11e | P1 | A secret value MUST NOT appear in pinout's logs, error messages, status output or `check` output. It is shown as `***`. |
| P-11f | P1 | Substituting a secret into `args` or `prefix` MUST be a validation warning, because command lines are readable by any user via `ps` and `/proc`. The warning can be silenced per group with `allow_secret_args = true`. Environment variables and files are the safe channels. |
| P-12 | P1 | A group MAY set a `nice` priority (−20..19) and resource limits: stack size, core dump size and open-file count. These MUST be applied in the child before `exec`, so the program never runs without them. |
| P-12a | P3 | A group MAY set CPU affinity and NUMA memory policy directly, as an alternative to a `numactl` prefix. |
| P-13 | P1 | By default each instance's stdin MUST be a pipe that pinout holds open, so a process can detect pinout's death as end-of-file on stdin. A group MAY set `stdin = "null"` instead. |
| P-14 | P1 | Each instance MUST run in its own process group. By default, `terminate`, `kill` and `signal` steps MUST signal the whole process group, so anything the instance started (including `numactl` or shell wrappers) is stopped with it. A group MAY set `signal_group = false` to signal only the main process. |
| P-15 | P2 | A group MAY set a death signal (e.g. SIGTERM), which the kernel sends to each instance when pinout dies, whether or not the instance is watching stdin. |
| P-15a | P2 | Each instance MUST carry an environment marker identifying its application instance (e.g. `PINOUT_INSTANCE=<app_id>_<pinout pid>`), so that `pinout clean`, after pinout has died, can find and stop its surviving processes as well as destroy its objects. |
| P-16 | P2 | A command that starts new instances of a group MAY give variable overrides, e.g. `pinout ctl demo start writer 2 hub=mq3 debug=1`. They are set in the new instances' own scope, so they take precedence over every other source, but only for those instances. |
| P-16a | P2 | Overrides MUST NOT redefine built-ins (`pinout.*`) or shared object names. Templates are re-checked with the overrides in place before anything is launched. An error rejects the command, and nothing starts. |

### 2.5 Supervision and failure handling (S)

| ID | Pri | Requirement |
|---|---|---|
| S-1 | P1 | When an instance exits without pinout having stopped it, pinout MUST detect this at once (event-driven, not polled) and log the exit status, or the signal and whether it dumped core. |
| S-2 | P1 | Each group MUST have a restart policy for such exits: `restart = "always"` (the default), `"on-failure"` (restart only after a non-zero exit or a signal; a clean exit 0 leaves the instance stopped), or `"never"`. |
| S-2a | P1 | A restart MUST follow P-9c: same pinned variables, full start path. |
| S-2b | P1 | An instance left stopped by its policy is reported as *exited* (with its status), not as failed, unless S-4 or the criticality rules say otherwise. |
| S-4 | P1 | Automatic restarts of an instance MUST be delayed with exponential backoff: from an initial delay (default 1 s), doubling after each restart, up to a maximum (default 60 s). Once an instance has stayed ready for a configurable time (default 5 min), its backoff resets. |
| S-4a | P1 | An instance MUST **give up** after a configurable number of automatic restarts within a time window (default 5 within 5 min; 0 means never give up). An instance that has given up is *failed* and is not restarted automatically again. What a failure does to the application is set by the criticality rules (S-5). |
| S-4b | P1 | A restart requested by an operator or by a process (a control command) MUST NOT be delayed by backoff. It MUST clear an instance's *failed* state and its restart history, so a human or a monitor can always retry. |
| S-4c | P1 | Failed start attempts (pre-check, launch, ready-check or required action failing) count as restarts for S-4 and S-4a. A process that can never start therefore gives up too, rather than looping. |
| S-5 | P1 | A group MAY be marked `critical = true`. If any instance of a critical group **fails**, pinout MUST shut the application down in order (stages in reverse, then objects) and exit non-zero. An instance fails when it gives up (S-4a), or when it exits with a failure and its restart policy is `never`. A clean exit allowed by the policy is not a failure. |
| S-5a | P2 | Instead of `true`, a group MAY give a threshold, `critical = { min_ready = N }`. The application then shuts down only if the group's ready instances drop below N because of failures. Example: 64 servers that can lose a few but not half. |
| S-5b | P1 | When an instance of a **non-critical** group fails, it MUST stay failed and be logged at critical level, and the application MUST be reported as *degraded* (in health and status, §2.7). The rest of the application keeps running. |
| S-6 | P1 | **During startup**, a failed start in any group, critical or not, MUST abort startup: stop the stages already started, in reverse order, destroy the objects, and exit non-zero. Startup does not use backoff or retries beyond each group's own pre-check and ready-check retries. |
| S-9 | P2 | A control command MUST be able to set a group's instance count while the application runs. Raising it starts new instances, which draw new counter values (NS-3b). Lowering it stops the highest-numbered instances first. |
| S-9a | P2 | A group MAY set `max_instances`. A scale request (S-9), or a `start <group> <count>` (C-2d), that would take the group above it MUST be rejected. This bounds how many instances a controlling process can spawn (BB-6). |

### 2.6 Control interface (C)

| ID | Pri | Requirement |
|---|---|---|
| C-1 | P1 | Commands MUST be accepted from operators (through the CLI) and from the application's own processes, which write to the control queue named by `${pinout.control_q}`. Both kinds of sender MUST have the same command set. |
| C-1a | P1 | A command MUST be one queue item containing one line of UTF-8 text: a command word followed by space-separated arguments. Any program, in any language, or `sharedq add` from a shell, can then send one without a client library. |
| C-1b | P1 | Commands that act on instances MUST accept an **instance selector**: a group name alone (all its instances), a pid, an instance index (`server#3`, one word), or a pinned variable value (`port=29001`). Example: `restart sicstus port=29001`. A selector that matches nothing MUST be logged and ignored. |
| C-1c | P1 | Every command received MUST be logged with its source where known (CLI or process), and every rejected or malformed command MUST be logged with the reason. |
| C-2 | P1 | `shutdown`: shut the application down in order (stages in reverse, then objects) and exit 0. |
| C-2a | P1 | `abort`: the same orderly shutdown, but logged at critical level and exiting non-zero. For a process that has detected the application is broken. |
| C-2b | P1 | `stop <selector>`: stop the selected instances with their stop sequence. They stay stopped, and are not restarted by their restart policy, until started again. Stopping an instance on purpose is never a failure, even in a critical group. |
| C-2c | P1 | `start <selector>`: start selected instances that are stopped, exited or failed. |
| C-2d | P2 | `start <group> <count> [name=value …]`: start `count` new instances of a group, with optional variable overrides (P-16). |
| C-2e | P1 | `restart <selector>`: restart the selected instances using the restart sequence. A whole group restarts in batches (P-9a). It bypasses backoff and clears failed state (S-4b). |
| C-2f | P2 | `scale <group> <n>`: set a group's instance count (S-9). |
| C-2g | P2 | `reload [<group>]`: re-read the config and apply changes (C-7). |
| C-2h | P2 | `status`: report the state of the application (§2.7). |
| C-3 | P1 | Commands that touch **different** instances MUST be able to proceed at the same time. A long stop of one group MUST NOT delay a restart of another. |
| C-3a | P1 | Commands that touch the **same** instance MUST take effect in the order received. |
| C-3b | P1 | A request that an instance is already carrying out MUST be merged with it, not queued again. E.g. a second `restart sicstus port=29001` that arrives while that instance is restarting is logged and dropped, so a monitor that reports a hang repeatedly causes one restart, not a chain of them. |
| C-3c | P1 | `shutdown` and `abort` MUST take precedence: commands not yet started are dropped (and logged), and commands in progress are allowed to finish or are overtaken by the shutdown. |
| C-6 | P1 | SIGTERM and SIGINT MUST start an orderly shutdown (`shutdown`). If they arrive during startup, they MUST abort startup: stop the stages started so far in reverse order, destroy the objects, and exit non-zero. |
| C-6a | P1 | A second SIGTERM or SIGINT during shutdown MUST escalate: SIGKILL every remaining instance, destroy the objects, release the lock and exit non-zero. |
| C-6b | P2 | SIGHUP MUST trigger `reload` (C-7). Until reload is implemented, SIGHUP MUST be logged and ignored, not left at its default, which would kill pinout. |
| C-6c | P1 | No work beyond recording that the signal arrived may be done inside a signal handler. The actual shutdown runs on pinout's normal control path. |
| C-7 | P2 | `reload` MUST re-read the config and its variable files, re-apply the original command-line values, and validate the result. If validation fails, nothing changes and the errors are logged and reported to the sender. |
| C-7a | P2 | Changes MUST be applied group by group: new groups are started; removed groups are stopped; a group whose definition changed (executable, arguments, environment, checks, steps…) gets a rolling restart with the new definition (P-9a); a group whose only change is its instance count is scaled (S-9). Unchanged groups are not touched. |
| C-7b | P2 | `reload <group>` MUST apply only that group's changes and leave everything else as it is, even if other parts of the file changed: edit one group's definition, reload it, observe, put it back. |
| C-7c | P2 | A change to a variable counts as a change to every group that uses it. Instances that survive keep their pinned values. Counters continue from where they were, so new instances get new values. |
| C-7d | P2 | New shared objects MUST be created before any group that uses them starts. Removed objects MUST be destroyed only after every group using them has stopped. A changed option on an existing object (e.g. queue depth) can't be applied in place: the reload MUST be rejected with an explanation, because recreating the object would lose its contents. |
| C-7e | P2 | New stages MUST take their place in the stage order for later shutdown. Their groups are started when reloaded, without waiting for stages after them. |
| C-7f | P3 | `reload` MAY take an **overlay** file that redefines some groups temporarily, e.g. a debug build of `valve`, without editing the main config. The overlay stays applied across later reloads (including SIGHUP and watches) until it is removed explicitly, which puts things back. While one is applied, it MUST be visible in status and in the log of each reload. |
| C-7g | P2 | Only one reload MUST be applied at a time; requests arriving during a reload are queued and merged. A reload MUST count as complete, and be reported done, only when every instance it started or restarted is ready, backing off or failed. |
| C-7h | P2 | A rolling restart MUST NOT, by itself, take a group with `min_ready = N` below N ready instances: the batch is capped at the instance count minus N (at least 1). |

### 2.7 Observability (O)

| ID | Pri | Requirement |
|---|---|---|
| O-1 | P1 | pinout MUST log at the levels `critical`, `error`, `warning`, `info` and `debug`, to one configurable output: `console` (stderr), `file`, `syslog` or `null`. |
| O-1a | P1 | File output MUST rotate by size, keeping a configurable number of old files (default 10 MiB × 3). |
| O-1b | P1 | Syslog output MUST let the facility and ident be configured (default `LOCAL0` and the application id). |
| O-1c | P1 | Every log record about a process instance MUST identify its stage, group, instance index and pid. |
| O-1d | P2 | A `journald` output SHOULD be offered, with the fields of O-1c as structured journal fields, so `journalctl PINOUT_GROUP=valve` works. |
| O-1e | P2 | A JSON line format SHOULD be offered for file and console output, for log shippers. |
| O-1f | P2 | The log level SHOULD be changeable while running, with a control command (`loglevel debug`), and optionally for one group only. |
| O-2 | P1 | By default, each line a process writes to stdout MUST be logged at `info` and each line on stderr at `error`, tagged as in O-1c. |
| O-2a | P2 | A group MAY set the levels used for its stdout and stderr, e.g. `stderr_level = "info"` for programs that write normal logging to stderr. |
| O-2b | P1 | Partial lines MUST be held until their newline or until the stream closes. A line longer than a limit (default 64 KiB) MUST be split, with a marker. Bytes that aren't valid UTF-8 MUST be replaced, not dropped. |
| O-2c | P1 | pinout MUST keep reading every process's output, even when its own log output is slow or blocked. If it can't keep up, it MUST drop lines rather than let a process block on a full pipe, and log how many it dropped. |
| O-3 | P2 | A group MAY route its output somewhere other than pinout's log: `null` (discard), `inherit` (pinout's own stdout and stderr), or a file path template, e.g. `"/var/log/demo/${pinout.group}_${pinout.instance}.log"`, which contains a `/`, with the same size rotation as O-1a. |
| O-4 | P1 | pinout MAY serve an HTTP health endpoint on a configured address and port. `GET /health` MUST return `200` while the application is running normally, and `503` while it is starting, shutting down or degraded (S-5b). |
| O-4a | P2 | Whether *degraded* returns `503` or `200` SHOULD be configurable, so a load balancer can either drain a degraded node or keep using it. |
| O-5 | P2 | pinout MUST be able to report its **status**: application id, pid, state and uptime. For each stage, group and instance: state (starting, ready, backing off, stopping, stopped, exited, failed), pid, index, pinned variables (secrets redacted, P-11e), uptime, restart count and last exit status. For each shared object: kind, physical name, ownership and current item count. |
| O-5a | P2 | Status MUST be available from the CLI (`pinout status <app>`) and as JSON from `GET /status` on the health endpoint. Both MUST report the same content. |
| O-5b | P2 | `/status` exposes internal detail, so it MUST be served only on the loopback interface unless explicitly enabled for other addresses. `/health` may be served anywhere. |
| O-7 | P2 | A config MAY name one of its queues as the **notification queue**. pinout then adds a message to it for each lifecycle event: an instance started, became ready, exited (with status), is backing off, failed; a stage started or stopped; the application changed state, became degraded or recovered. Each message is a vector whose fields are event, stage, group, instance index, pid and detail, so a consumer can read it without parsing text. |
| O-7a | P2 | Writing a notification MUST NOT block pinout. If the queue is full, the notification is dropped and counted, and the count is logged and shown in status. |
| O-7b | P2 | A config MAY attach a shell command to chosen events, e.g. run an alert script when an instance fails or the application becomes degraded. Event details are available to the command as variables, and the command runs with a timeout. |

### 2.8 Host integration (H)

| ID | Pri | Requirement |
|---|---|---|
| H-1 | P3 | A config MAY request a **singleton lock**: a lock directory and a name. pinout MUST acquire it before creating anything, and exit with a distinct status if another instance holds it. The method MUST work on a shared network filesystem (NFS), not only locally. The lock is released at exit. |
| H-1a | P3 | A lock left by an instance that has died MUST be detected and broken, with a warning, where that can be determined: the same host, and the holder's pid is not running. A lock held from another host can only be broken by hand. |
| H-3 | P1 | A config MAY set resource limits for pinout itself (core dump size, stack size, open files) and environment variables for pinout. Processes inherit them unless their group overrides them (P-11, P-12). |
| H-4 | P1 | A config MAY list shell commands to run at three points: **at start** (after validation, before any object is created), **at ready** (after the last stage is ready; P2) and **at exit** (after the last stage has stopped, but *before* objects are destroyed). |
| H-4a | P1 | By default, a failed start or exit command MUST be logged, and startup or shutdown continues. A command MAY be marked `required = true`: then a failure at start aborts startup, as in S-6. |
| H-4b | P1 | Each command MUST have a timeout (default e.g. 60 s). |
| H-5 | P1 | A config MAY define **scheduled jobs**: named shell commands run every given interval, with variables available, from a working directory. The first run is one interval after the application becomes ready. Jobs stop when shutdown begins. Typical use: pushing application metrics to an external monitoring service with its command-line tools. |
| H-5a | P1 | A job MUST have a timeout. A run MUST be skipped (and logged) if the previous run is still going. |
| H-5b | P1 | A job's output MUST be handled like a process's (O-2, O-3) rather than discarded. A non-zero exit MUST be logged as a warning. |
| H-5c | P3 | A job MAY use a calendar schedule (cron-style, e.g. "02:00 daily") instead of an interval. |
| H-6 | P2 | A config MAY watch paths, e.g. a deployment symlink or a group's executable. When one changes (its target, inode or modification time), pinout runs the configured action: `shutdown`, `restart <selector>`, or `reload [<group>]`. |
| H-6a | P2 | A change MUST be confirmed as stable before acting: no further change for a settle time (default e.g. 5 s). A deploy that writes several files then triggers one action, not several, and never acts on a half-copied file. |
| H-7 | P1 | pinout MUST run in the foreground by default, which suits systemd, containers and interactive use. |
| H-7a | P1 | With `--daemon`, pinout MUST detach from its terminal and session, redirect its standard streams to `/dev/null`, and carry on in the background. |
| H-7b | P2 | pinout MAY write a pid file at a configured path, for init scripts that expect one, and remove it at exit. |
| H-8 | P2 | Under systemd (`Type=notify`), pinout SHOULD report *ready* only once the last stage is ready, *stopping* when shutdown begins, and a one-line status (e.g. "running, 2 groups degraded"). It SHOULD support the systemd watchdog. |
| H-8a | P2 | The documentation SHOULD include an example systemd unit, including running several instances of one application from a template unit (`demo@region.service`), which fits G7. |

### 2.9 CLI (CLI)

| ID | Pri | Requirement |
|---|---|---|
| CLI-1 | P1 | `pinout run <config> [vars…] [--daemon]`: start an application instance. `vars` are variable files and `name=value` pairs (CFG-6). |
| CLI-1a | P1 | `pinout check <config> [vars…]`: validate without running anything (CLI-2). |
| CLI-1b | P1 | `pinout ctl <target> <command> [args…]`: send any control command (§2.6) to a running instance. |
| CLI-1c | P1 | `pinout list`: show every application instance on the host, found from `/dev/shm` (SO-3a), with its id, pid, whether it's alive, and its uptime. |
| CLI-1d | P1 | `pinout clean <target>`: for an instance whose pinout has died, stop its surviving processes (P-15a) and destroy its objects. It MUST refuse a live instance, unless `--force` is given. |
| CLI-1e | P2 | `pinout status <target> [--json]`: show status (O-5). |
| CLI-1f | P2 | `pinout schema`: print the config JSON Schema (CFG-8), and with `status`, `describe` or `list` the JSON Schema of that document (O-5, CLI-1c). |
| CLI-1g | P1 | A **target** is an application id. If several instances of that application are running, the CLI MUST list them and require `<app_id>:<pid>` instead of guessing. |
| CLI-1h | P2 | `ctl` MUST wait for the command's outcome and print it (e.g. "restarted sicstus #3, pid 48211 → 48390"), with `--no-wait` to return at once. Its exit status MUST reflect success or failure. |
| CLI-2 | P1 | `check` MUST run every validation that needs no side effects: syntax and types, names, undefined variables, dependency cycles, values in range, working directories and executables, imported objects existing and exported objects not existing. It MUST NOT create objects, start processes or run shell commands. |
| CLI-2a | P1 | Values from shell variables are unknown to `check`. Templates that use them are checked for syntax and for undefined names only. `--run-shell` MAY run shell variables to check everything, for configs whose shell commands are safe to run. |
| CLI-2b | P2 | `--preflight` SHOULD also run every startup instance's pre-check and report the results, without acting on them. |
| CLI-2c | P2 | `--show` SHOULD print the resolved application: for each stage, group and startup instance, its command line, working directory and environment (secrets redacted), plus the physical names of the objects. |
| CLI-2d | P1 | `check` MUST exit 0 if there are no errors. Warnings (e.g. P-11f) are printed but don't fail the check, unless `--strict` is given. |
| CLI-3 | P1 | pinout MUST use distinct exit codes that scripts can rely on: **0** success (for `run`, a clean shutdown); **1** configuration or validation error, nothing started; **2** runtime failure (startup aborted, a critical group failed, an `abort` command, or a shutdown escalated by a second signal); **3** conflict (the singleton lock is held, or an object to be created already exists); **4** target not found or ambiguous (`ctl`, `status`, `clean`); **5** a control command was delivered but failed (CLI-1h); **64** command-line usage error. |

### 2.10 Introspection and tooling (I)

| ID | Pri | Requirement |
|---|---|---|
| I-1 | P2 | pinout MUST be able to **describe** the running application as resolved: stages, groups and instances (resolved command line, environment with secrets redacted, pinned variables, current settings for managed processes, pid), and shared objects (kind, physical name, ownership, options). Available by control command, from the CLI (`pinout describe <target> [--json]`) and over HTTP (`GET /describe`, loopback only as in O-5b). |
| I-2 | P2 | A group MAY declare which objects it `reads` and `writes`. pinout MUST also infer which objects each group *uses* (from the object variables in its templates). `describe` MUST include the resulting data-flow graph: producer → object → consumer. |
| I-3 | P2 | Status MUST include per-object metrics: queue depth, idle time and the age of the head item (libshr provides it as of 0.20.0); map entry count and size. pinout SHOULD sample them periodically and keep a short history, so trends are visible, not just snapshots. |
| I-4 | P2 | A control command MUST be able to **tap the output** of selected instances onto a named queue: each line pinout reads from their stdout and stderr (O-2) is also added to that queue, until the tap is removed. A tool can then follow a process's output live without access to log files. |
| I-5 | P2 | A group MAY be marked as a **tool** (e.g. a debugging or analysis agent): it has 0 instances by default and is started on demand; it is never critical, never counted as degraded, has restart policy `never` by default, and is outside the stage start and stop ordering (stopped first at shutdown). |
| I-6 | P2 | A group MAY be given its **own control queue**, which is what `${pinout.control_q}` resolves to for it, with an allow-list of commands (e.g. only `status` and `describe`, or those plus `restart`). Commands outside the list MUST be rejected and logged. Every command is audited with its source (C-1c). Because all processes run as one user (§1.2), this is a policy against mistakes, not a security boundary. |
| I-7 | P3 | Commands from a restricted control queue MAY be held for operator approval (`pinout ctl <target> approve <id>` / `deny <id>`) instead of being run at once. |
| I-8 | P3 | `pinout mcp <target>` MAY run an MCP server over stdio exposing describe, status, object metrics, output taps and (allow-listed) control as tools, so any MCP-capable agent can attach to a running application. |

**Dependency on libshr** (not a pinout requirement; provided as of libshr 0.20.0): a non-destructive **peek** at a queue's head item and a query of the **head item's age**. Non-destructive iteration over a whole queue is not expected; live observation of queue contents uses taps (MP-9).

### 2.11 Managed processes (MP)

A *managed* process knows it runs under pinout and talks to it over a dedicated channel. Unmanaged processes keep working exactly as described above; everything here is opt-in.

| ID | Pri | Requirement |
|---|---|---|
| MP-1 | P2 | A group MAY be marked `managed = true`. Each of its instances MUST get a two-way channel to pinout on a fixed file descriptor (e.g. fd 3), announced in the environment (`PINOUT_FD=3`). Messages are lines of UTF-8 text, so any language can take part without a library. The channel reaches end-of-file when pinout dies (like stdin, P-13). |
| MP-2 | P2 | The protocol MUST be versioned: a managed process starts by sending `hello <version>`, and pinout answers with the version it will use or rejects the instance. |
| MP-3 | P2 | A managed group MAY declare **named settings** as templates, e.g. `settings = { output = "${output_q}", log_level = "info", batch = 50 }`, resolved per instance like environment variables. pinout MUST send the full set right after `hello`. |
| MP-4 | P2 | A control command (`set <selector> name=value …`) MUST change settings of running managed instances. pinout sends the change, and the process answers `ack` or `nack <reason>`; `ctl` reports the outcome (CLI-1h). A changed setting MUST persist across that instance's restarts until it is changed again or the group is reloaded. Current values appear in `describe` (I-1). |
| MP-5 | P2 | A managed group MAY use **self-reported readiness**: the instance is ready when it sends `ready`, within a timeout. This MAY replace or be combined with a ready-check (P-6). |
| MP-6 | P2 | A managed process MAY send `status <text>` and `metric name=value …`. pinout MUST keep the latest of each per instance and show them in status and `describe`. Message rates MUST be limited so a chatty process can't overload pinout. |
| MP-7 | P2 | A stop sequence MAY include a **request** step: send `stop` on the channel, then wait as usual (P-8a). |
| MP-8 | P2 | A managed group MAY enable a **liveness ping**: pinout sends `ping` at an interval, and an instance that doesn't answer within a timeout is treated as hung and restarted, as if a restart had been requested for it. |
| MP-9 | P2 | `tap <object>` MUST insert an observer on a queue without restarting anything: pinout creates a tap queue (SO-5), starts a tee that reads the tap queue and forwards each item to the original queue and to a copy queue for the observer, then sets every managed **writer** of the object (I-2) to write to the tap queue, waiting for all acknowledgements. `untap` reverses it, letting the tee drain before it stops. Item order to the original consumers MUST be preserved. |
| MP-9a | P2 | `tap` MUST be refused, with an explanation, if any writer of the object is unmanaged or if writers are not declared (I-2). Such writers can only be re-pointed by reload with a restart (G8). If a writer doesn't support holding, `tap` MUST be refused unless the tap is declared unordered (MP-9c). |
| MP-9b | P2 | The tee MUST be provided by pinout itself (e.g. `pinout tee`), so taps work with no extra software. |
| MP-9c | P2 | `untap` MAY be asked to skip holding the writers (`untap <object> unordered`), for consumers that tolerate reordering. Items MUST still be neither lost nor duplicated, but a writer's items may then reach the consumer out of order. With this option, writers that don't support holding can be tapped too. |

### 2.12 Blackboard and agent workloads (BB)

One intended use of pinout is running several AI agents that collaborate
through a **blackboard**: a shared map that holds the problem, open tasks,
claims, partial results and conclusions. The agents are the knowledge
sources: process groups by role, with instances as workers. A controlling
agent may start and stop others.

Much of this is already covered:
- the board is a map object (SO-1). Claims are atomic, because a map add
  succeeds only if the key is absent. Every item carries a token, so update
  and delete can be compare-and-swap, and agents never silently overwrite
  each other;
- API keys reach only the groups that need them, and are redacted (P-11d,
  P-11e);
- a controlling tool group can start and stop agents with overrides, within
  an allow-list (I-5, I-6, C-2d);
- one-shot agents use `restart = "on-failure"`, and a clean exit is not a
  failure (S-2b);
- managed agents can be re-pointed or re-roled live, and report progress
  and usage (MP-4, MP-6);
- on-stop actions release an agent's claims on any exit, including crashes
  (P-7b);
- any agent can end the run with `shutdown` (C-2);
- an agent can be swapped for a new prompt or model mid-run by reload (G8).

The requirements below fill the remaining gaps.

| ID | Pri | Requirement |
|---|---|---|
| BB-1 | P2 | A map MAY be **seeded**: entries given inline in the config or in a TOML or JSON file, written after the map is created and before the first stage starts. A seed that fails to write MUST abort startup (exit 2). Seed keys and values are templates. Strings and string arrays are stored as UTF-8 items and vectors; a TOML table (or an array that isn't all strings) MAY be given and is stored as compact JSON text with sorted keys, purely as a convenience when writing seeds. pinout never parses board values. Snapshots (BB-2) MUST write values back exactly as stored, so a snapshot reseeds byte for byte. |
| BB-2 | P2 | A map MAY be **snapshotted** to a file: at shutdown, after every process has stopped and before the map is destroyed (`snapshot = "<path template>"`), and on demand with a control command (`snapshot <object> [path]`). The snapshot format MUST be readable as a seed file (BB-1), so a run can resume from where another stopped. Needs a key scan from libshr (see below). |
| BB-3 | P2 | `pinout map <target> <object> get \| add \| put \| update \| delete \| dump …` MUST give shell access to a running application's maps, so agents and scripts in any language can use the board without libshr bindings. `get` prints the value and its token, and `update` and `delete` take a token (compare-and-swap). `dump` prints every entry, or those under a key prefix; it needs a key scan from libshr. Output MAY be JSON (`--json`). |
| BB-3a | P2 | When `pinout map` (or an MCP map tool, BB-9) is used from inside an instance of the application, it MUST apply that instance's group's map access: explicit `r`/`rw` per map from the group's control settings, otherwise read for its declared `reads` and write for its `writes` (I-2), and nothing else. Outside the application there is no restriction. This guards against mistakes; it is not a security boundary (BB-10). |
| BB-4 | P2 | A group MAY set `max_runtime` (a duration). An instance still running after it MUST be stopped with its stop sequence, and the timeout logged. It counts as a failed exit for the restart policy (S-2). This bounds agents that loop, stall or keep spending. |
| BB-5 | P2 | The application MAY declare a **finish condition**: when every instance of the named groups has exited (`finish = { groups = [...], when = "all-exited" }`), pinout MUST shut down in order. It exits 0 if all of them exited successfully, and 2 otherwise. Without one, pinout keeps running as a service. |
| BB-6 | P2 | Spawning MUST be boundable: `max_instances` (S-9a) applies to every way of adding instances, including `start <group> <count>` from a controlling process. |
| BB-7 | P2 | pinout MUST provide a **fan-out**, configured as part of the application: every item from one queue copied to several queues, one per subscriber (e.g. per agent group). It is run and supervised by pinout, like the tee (MP-9b). A full output queue MUST NOT block the others: its copy is dropped and counted, unless that output is declared `blocking = true`. This gives broadcast on top of queues, whose items each reach only one consumer: e.g. writers post changed board keys to an events queue, and every agent gets every change. |
| BB-8 | P2 | `check` MUST warn when a map with declared readers or writers (I-2) has a size limit (SO-6b): eviction silently discards board entries. A map MAY instead refuse writes when full (`when_full = "fail"`), and the warning MUST suggest it. |
| BB-9 | P3 | `pinout mcp` (I-8) MAY expose map tools (get, add, put, update, delete, and scan by prefix) for maps on the calling group's allow-list (I-6), so MCP-capable agents use the board directly. This MAY be brought forward ahead of the rest of I-8. |
| BB-10 | P2 | The documentation MUST state that agents are not isolated: they run as the same user as pinout and can reach every object. The control allow-list (I-6) is a policy, not a security boundary. Agents that execute generated code need their own sandbox (containers remain a non-goal). |
| BB-11 | P3 | A group MAY be given **read-only** access to a map, using libshr's read-only open. pinout passes the mode to the group (e.g. as a setting), and the group opens the map with it. |

**Dependencies on libshr** (not pinout requirements; all are provided as of
libshr 0.20.0):
- **Map change notification.** A way to wait for changes to a map,
  preferably carrying the changed key, like `subscribe`/`listen` on queues.
  Agents wait on it instead of polling. Fan-out (BB-7) remains the way to
  broadcast other events, e.g. task announcements, to every agent.
- **Key scan.** A non-destructive scan of a map's keys, ideally by prefix.
  Needed by snapshot (BB-2), `dump` (BB-3) and MCP scan (BB-9), and lets
  agents find open tasks without a shared index key.
- **Fail-when-full mode** for maps with a size limit, as an alternative to
  LRU eviction (BB-8).
- **Read-only open** for maps (BB-11).

---

## 3. Non-functional requirements

| ID | Pri | Requirement |
|---|---|---|
| NF-1 | P1 | pinout MUST run on Linux, on x86_64 and aarch64 (e.g. AWS Graviton), the platforms libshr supports. The minimum kernel is 5.3, for pidfds (P-10a). |
| NF-1a | P2 | A fully static build (musl) SHOULD be offered, so one binary runs on older distributions without matching their glibc (G3). |
| NF-2 | P1 | pinout MUST be written in stable Rust, edition 2024, with a declared minimum Rust version. `unsafe` code MUST be confined to the libshr binding crate and a small, documented set of OS calls (process setup before `exec`, signals, limits). |
| NF-2a | P1 | libshr MUST be linked statically by default, against a known libshr version, so a pinout binary doesn't depend on what's installed on the host. |
| NF-3 | P1 | pinout MUST notice a process exit within 50 ms, and act on a control command within 50 ms when it isn't busy with other work. |
| NF-4 | P1 | An idle pinout MUST use effectively no CPU: no busy polling. Where libshr only offers blocking waits, timed waits of at most 250 ms are allowed, so that pinout can notice shutdown. |
| NF-5 | P1 | One application instance MUST support at least 500 process instances and 100 shared objects. |
| NF-5a | P2 | pinout's own overhead in starting 500 instances that have no checks SHOULD be under 5 s. Its resident memory SHOULD stay under 50 MB at that scale, not counting process output buffered for logging. |
| NF-6 | P1 | pinout MUST NOT crash on bad input or failed operations. An unexpected internal error MUST be logged and turned into an orderly abort (exit code 2) that still stops the processes and destroys the objects. |
| NF-6a | P1 | A panic (an abrupt, unrecoverable stop) is allowed **only during initialization**: before the first shared object is created or the first process started, e.g. when the OS can't provide a needed resource, or the environment or configuration makes pinout itself unable to run. It MUST still print a clear message and exit non-zero. Once initialization is past and pinout begins creating the application, every error MUST be handled as in NF-6, with no panics. |
| NF-7 | P1 | Cleanup MUST happen on every exit path except an uncatchable kill of pinout itself (SIGKILL, or the OOM killer): processes stopped, owned and non-persistent exported objects destroyed, lock and pid file removed. |
| NF-7a | P1 | After pinout has been killed uncatchably, `pinout clean` MUST be able to recover fully (CLI-1d). |
| NF-7b | P2 | When `run` starts, it SHOULD warn about dead instances of the same application that left objects or processes behind, and `--clean-stale` SHOULD clean them up before starting. |
| NF-8 | P1 | Unit tests MUST cover config loading, variable resolution (scopes, evaluation levels, pinning), expressions and templates. |
| NF-8a | P1 | Integration tests MUST run against real libshr objects and a scriptable test process that can: crash, hang, ignore SIGTERM, become ready slowly, flood its output, and send control commands. Scenarios MUST include: stage order on startup and shutdown; crash restart with backoff and give-up; critical-group shutdown; rolling restart; stop-step escalation; startup abort cleanup; orphan prevention; and recovery with `clean` after pinout is SIGKILLed. |
| NF-8b | P2 | Template and expression parsing SHOULD also be tested with generated inputs (property tests). |
| NF-8c | P1 | CI MUST build and run all tests on **both x86_64 and aarch64** (native ARM runners, e.g. Graviton, not emulation). Lock-free shared-memory code can behave differently under ARM's weaker memory ordering, and emulation doesn't reproduce that faithfully. |
| NF-9 | P2 | Documentation SHOULD include: a config reference generated from the same source as the schema (CFG-8); a guide built around a small example application with several stages, a queue and a map; and `--help` for every subcommand. |

---

## 4. External interfaces and stability

| ID | Pri | Requirement |
|---|---|---|
| X-1 | P1 | These are pinout's **public interfaces**: the config format; the control command grammar (C-1a, C-1b, §2.6), the replies to commands (O-5a) and the control queue naming that `list` and `clean` rely on (SO-3a); the notification message format (O-7), the items of an output tap (I-4) and the `${event.…}` variables of event hooks (O-7b); the environment variables an instance gets (`PINOUT_INSTANCE`, P-15a, `PINOUT_APP`, `PINOUT_GROUP`, `PINOUT_INDEX`, `PINOUT_FD`, `PINOUT_READ_ONLY`); the built-in variable names (NS-6); the CLI subcommands, options and exit codes (§2.9) and the JSON that `list` and `map` print; the status JSON (O-5) and the `describe` JSON (I-1), and the paths and status codes they and `/health` are served with (O-4); the JSON log format (O-1e); the seed and snapshot files of a map (BB-1, BB-2); the managed-process protocol and its file descriptor convention (§2.11); the names, arguments and results of the MCP tools (BB-9, I-8); and **the memory layout of libshr's queues and maps**, which every process of an application shares with pinout. §4.1 says what is not public. |
| X-2 | P1 | From release 1.0, changes to public interfaces MUST be backward compatible within a major version. Configs, scripts and processes written against 1.x keep working on any later 1.x, as they are: a program built with the libshr of any 1.x release works with the queues and maps of every later 1.x release without being rebuilt. A new memory layout therefore needs a new major version. §4.1 says what may be added. |
| X-3 | P2 | A config SHOULD declare the format version it's written for (e.g. `format = 1`). pinout MUST reject a config with a newer format than it supports, with a clear message, rather than misreading it. |
| X-4 | P2 | The JSON documents (status, `describe`, `list`, `map`, replies) and the notification messages SHOULD carry a version field, so consumers can detect changes. |

### 4.1 What a 1.x release may change (X-2)

A later 1.x release may add things, by these rules. Those who write
configs, scripts and processes can rely on them, and need to allow for
them.

1. **Config.** New optional keys, commands and `pinout.…` variables may
   appear. The default of a key does not change. A config without `format`
   is format 1, and every 1.x reads format 1.
2. **Variable kinds.** A new kind (`{ shell = … }`, `{ expr = … }`) needs a
   new format number. In format 1, a table with none of today's kind keys
   is a plain table, and stays one.
3. **JSON documents** may gain members. A reader MUST ignore members it
   does not know.
4. **Lists of values.** The states of the application, of a stage and of
   an instance are fixed. Event names, object kinds and the phases of a
   tap may grow, and a reader MUST tolerate a new one.
5. **Messages read by position** (notifications, output taps) may gain
   fields at the end. A reader MUST NOT insist on the number of fields.
6. **Managed protocol.** Each side ignores messages it does not know. A
   new message that needs an answer is sent only to a process that
   declared the capability for it.
7. **Checking.** New warnings may appear, so `check --strict` may fail
   after an upgrade. A new error is allowed only for a config that could
   not have worked.
8. **Removal.** What is to go is first deprecated, with a warning from
   `check` where that is possible, and goes in 2.0 at the earliest.

These are **not public** and may change in any release: the wording of
messages and of `--help`; the text forms of status, `describe` and
`check --show`; the text log format; the manifest; `pinout tee`; the names
of reply and run-time queues; the codes of diagnostics (`config::value`),
which pinout does not print; and the Rust crates, which are not published.
Even so, a pinout of 1.x lists, controls and cleans up an application run
by any other 1.x, as far as both know the command.
