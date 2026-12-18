# pinout — Architecture

Status: Draft 2 · 2026-12-17 (brought into line with the implementation)

This is the high-level view of pinout: what it is for, how it is meant to
be used, and how it is built. It is the place to start. The other documents
go deeper:

| Document | Answers |
|---|---|
| [REQUIREMENTS.md](REQUIREMENTS.md) | What pinout must do, with numbered, prioritised requirements |
| [SPECIFICATION.md](SPECIFICATION.md) | Exactly how it behaves: config, lifecycles, protocols, commands |
| [DESIGN.md](DESIGN.md) | How the Rust code is organised to behave that way |
| [../spec/](../spec/README.md) | Formal models of the concurrent protocols |

Features marked (P2) arrive by 1.0, and (P3) later. Unmarked features are in
the first usable version.

---

## 1. The idea: a breadboard for processes

An electronics breadboard lets you build a circuit out of separate
components joined by wires. You plug parts in, probe signals while the
circuit runs, swap a part, and move a jumper, all without soldering anything
or switching the circuit off. pinout brings that way of working to
applications made of processes.

| Breadboard | pinout | Where it lives |
|---|---|---|
| Component | A program, run as one or more **process instances** in a **group** | your executables |
| A part's pinout | What a process reads, writes and is configured with: `reads`, `writes`, `args`, `settings` | the group's config |
| Wire, bus | A libshr **queue** or **map** in `/dev/shm` | shared memory |
| Schematic | The **TOML config**: objects, groups, stages, variables | one file |
| The board and its power rail | **pinout**: creates the wires, powers components up in stage order, and down in reverse | the `pinout run` process |
| Probe | **Taps** on queues, **output taps**, object metrics, `status`, `describe` | control commands |
| Test instrument | A **tool group**: a process mounted on the board with limited control rights | the config, `tool = true` |
| Swapping a part | **Reload** a group with a new build, by rolling restart (P2) | `reload` |
| Moving a jumper | Re-pointing a **managed** process's input or output, live (P2) | `set`, `tap` |
| Signal splitter | A **fan-out** copying one queue to several (P2) | `[fanout.*]` |
| Scratch pad on the bench | A shared **map** used as a blackboard (P2) | `[objects.*] kind = "map"` |

Three properties make the analogy work, and they shape the whole
architecture:

1. **Components know only their wires.** A process is handed the names of
   the queues and maps it uses, through arguments, environment or
   settings. It never learns which processes sit on the other end. So any
   component can be replaced, multiplied or probed without its neighbours
   noticing.
2. **The wires belong to the board, not to the components.** pinout creates
   every shared object before any process starts, and destroys it after the
   last one has stopped. A queue therefore outlives every restart of its
   readers and writers, and the items in it survive a component swap,
   like a capacitor holding its charge while you change the part next to
   it.
3. **The board is not on the signal path.** Processes exchange data with
   each other directly, through shared memory, at libshr speed. pinout only
   supervises, configures and observes. Data passes through pinout's code
   only where you ask for it: a tap, a fan-out, or a notification.

---

## 2. System context

```
   operator / CI / scripts                   AI agents, tools (tool groups, P2)
     |  pinout check, run, ctl, map, ...       |  control queue, pinout map
     v                                         v
+------------------------------------------------------------------------------+
| host                                                                         |
|                                                                              |
|  +------------------------------------------------------------------------+  |
|  | pinout run (the board)                                                 |  |
|  |   supervisor, control readers, lifecycle tasks, HTTP                   |  |
|  +------------------------------------------------------------------------+  |
|     |                                        |                               |
|     | spawn, signal, pidfd,                  | create / destroy objects,     |
|     | fd 3 for managed (P2)                  | metrics, control queue        |
|     v                                        v                               |
|  +----------------------------+     +------------------------------------+   |
|  | processes                  |     | /dev/shm                           |   |
|  |   reader x4                |<--->|   query_q  output_q  token_q       |   |
|  |   server x32               |     |   board (map)                      |   |
|  |   writer x2                |     |   pinout_ctl_<app>_<pid> (control) |   |
|  +----------------------------+     +------------------------------------+   |
|        data path: processes read and write shared memory directly;           |
|        pinout is not involved                                                |
|                                                                              |
|  signals (TERM, HUP) --> pinout         pinout --> syslog / journald,        |
|                                                    systemd, :4409 /health    |
+------------------------------------------------------------------------------+
```

- **Inputs** are one config file, variable files, and command-line
  variables. A **command** may come from the CLI, from any process writing
  to the control queue, from a signal, from a file watch or from a job.
- **Outputs** are the running application, logs, a health endpoint, status
  documents, notifications on a queue (P2), and systemd notifications.
- **Many boards per host.** Each `pinout run` is one *application
  instance*. Object names include pinout's pid by default, so several
  instances of the same application run side by side without clashing
  (G7). `pinout list` finds them, and `pinout ctl <app>:<pid>` addresses
  one.

---

## 3. Working on the board

### 3.1 Build: draw the schematic, then check it

You build an application as you would lay out a circuit: decide the
components, the wires between them, and the order in which they must be
powered.

**1. Components and wires.** Each program becomes a `[process.<name>]`
group. Each channel between programs becomes an `[objects.<name>]` queue
or map. The object's logical name is also a variable, so a group's
command line refers to it as `${query_q}`, and pinout substitutes the
physical name of this instance's queue. Declaring `reads` and `writes`
documents the pinout of each part: pinout checks the names, draws the
graph in `describe` (P2), and uses it to decide who to re-point during a
tap.

**2. Power order.** Stages are listed in start order. Put the consumers
first, so they are ready before anything produces work for them: sinks,
then workers, then sources. pinout starts each stage only when the one
before is ready, and stops them in reverse, so producers stop before the
consumers that drain their queues.

```
start -->  sinks (writer)  -->  workers (server x N)  -->  sources (reader)
stop  <--  sinks           <--  workers                <--  sources
```

**3. Per-part values.** Variables give each instance what makes it
distinct: a port from a counter, a NUMA node from an expression, an
upstream hub from a cycle. Values are pinned per instance, so a restarted
server keeps its port. Values given on the command line override the
file, so one schematic serves every environment:
`pinout run quotes.toml region=eu1 server_count=32`.

**4. Readiness, the part's power-good signal.** A ready check (a command,
or a managed process's own `ready` message) tells pinout when an instance
can take work. The next stage waits for it. An optional pre-check tests the
socket before power is applied, for example that a port is free.

**5. Check before powering up.** `pinout check` validates the whole
schematic without side effects:

| Command | What it shows |
|---|---|
| `pinout check app.toml vars…` | Every error at once, with file, line and column |
| `… --show` | The fully resolved application: every instance's argv, environment and values, with secrets redacted |
| `… --run-shell` | Also evaluates shell variables |
| `… --preflight` | Also runs every pre-check, like testing each socket |
| `… --strict` | Treats warnings as errors, for CI |

**6. Power up on the bench.** Because names are unique per pinout
instance, a developer can run a full copy of the application on a
workstation next to a colleague's, or run the same schematic twice with
different variables to compare builds.

### 3.2 Debug: probe while it runs

Debugging on a breadboard means measuring a live circuit without
disturbing it. pinout's probes all work on a running application:

| Question | Probe |
|---|---|
| Which parts are up, which restarted, why did one exit? | `pinout status`, the log (each line carries stage, group, index and pid) |
| How is it wired, with what values? | `pinout describe` (P2): resolved argv, env, settings, and the read/write graph |
| Is a wire backing up? | Object metrics: queue depth, idle time, and head-item age, sampled every 10 s |
| What is flowing on this wire? | `pinout ctl app tap output_q` (P2): every item is copied to a probe queue that a tool reads; the data path keeps flowing |
| What is this part printing? | `tap-output server#3` (P2): its output lines, copied to a queue |
| What is on the blackboard? | `pinout map app board dump` (P2) |
| When did state change? | Notifications on a queue, or `on_event` hooks (P2) |

**Isolating a part.** `stop server#3` powers off one instance and leaves
it off. Its wires stay in place, so work queued for it waits instead of
being lost, and the rest of the group carries on. `start server#3` brings it
back with the same pinned values.

**Swapping in a debug build.** Change the group's `exec` or `args` (or,
in P3, apply an overlay file without editing the config) and `reload
server`. pinout restarts the group in batches that never take it below
its `min_ready`, and the queues keep their contents across the swap.

**Instruments with limited rights.** A tool group (P2) is a process that
isn't part of any stage: a profiler, an analyser or an AI agent that
inspects the application. It gets its own control queue, restricted to the
commands its `control.allow` lists, for example `status`, `describe` and
`tap`. So an instrument can probe the board but can't, say, shut it down.

**Taps don't disturb order.** Tapping a queue re-points its writers to a
tap queue, and a tee forwards each item to the original queue and to the
probe. Untapping holds the writers, drains the tee, and switches them back,
so each writer's items stay in order and none is lost or duplicated. This
sequence is the most delicate in pinout, and it is model-checked
(`spec/tap.qnt`). Consumers that don't need strict order can use the
faster `unordered` untap.

### 3.3 Rewire: change the circuit without switching it off

| Bench operation | Command | Effect |
|---|---|---|
| Swap a part | `reload [group]` (P2) | Re-reads the config, diffs it, and applies the difference: new objects created, removed groups stopped, changed groups rolled, counts scaled, new groups started, unused objects destroyed |
| Add parallel parts | `scale server 48` (P2) | New instances get fresh counter values; removed ones give theirs up for good |
| Add a part with special values | `start server 1 port=29999` (P2) | One extra instance with overrides |
| Move a jumper | `set handler#2 output=…` (P2) | A managed process switches its setting live, and acknowledges it |
| Clip on a probe | `tap` / `untap` (P2) | §3.2 |
| Split a signal | `[fanout.events]` (P2) | One queue copied to several, each blocking or lossy as chosen. Fan-outs are wired at startup: a reload that changes them is refused |
| Power-cycle a part | `restart server` | Rolling restart in batches, with the group's restart sequence |

Reload has rules that make it safe to use on production: one reload runs at
a time, and later requests queue and merge. Objects in use are never
destroyed. A reload reports `done` only once every instance it touched is
ready or has failed. These were found and checked with `spec/reload.qnt`.

### 3.4 Run: leave it powered in production

The same schematic that ran on the bench runs in production. Only the
variables change.

- **Supervision.** Exits are seen within milliseconds, through pidfds.
  Restart policies, exponential backoff and give-up limits apply per
  instance. A *critical* group (or one that drops below `min_ready`) shuts
  the application down cleanly. A failure elsewhere marks it *degraded*,
  and `/health` reports that to a load balancer.
- **Clean power-down.** On `shutdown`, SIGTERM or a critical failure,
  pinout stops stages in reverse, each instance with its own stop sequence,
  for example "ask it to quit, then SIGTERM, then SIGKILL". Then it runs the
  at_exit hooks, writes map snapshots, and destroys the objects. A second
  SIGTERM escalates to SIGKILL.
- **Host integration.** systemd notifications and watchdog, a template unit,
  syslog or journald, a pid file, daemon mode, scheduled jobs, and file
  watches that trigger a reload when a deployment link changes.
- **Recovery.** If pinout itself is killed with SIGKILL, `pinout clean`
  finds what it left behind, both processes and objects, and removes it.
  `run --clean-stale` does that automatically before starting (P2).

### 3.5 A board for agents (P2)

The same pieces support agents that collaborate through a shared map, the
blackboard architecture:

```
        +---------------- board (map) ----------------+
        | problem, task/1, task/2, facts/...          |<-- seeded at start,
        +---------------------------------------------+    snapshotted at end
             ^              ^              ^
             | get / CAS    |              |
        +---------+   +------------+   +--------+
        | planner |   | worker x N |   | critic |  <-- each a group; max_runtime
        +---------+   +------------+   +--------+      bounds each run
             ^              ^              ^
             +--------------+--------------+
                     events fan-out                <-- finish when all have exited
```

- The board is **seeded** from the config or a file, and **snapshotted**
  at shutdown, so a run can be resumed by seeding from its snapshot.
- Agents read and write it with `pinout map` from any language or shell,
  using compare-and-swap tokens to claim tasks safely. Inside the
  application, a group's declared access is applied as a guard against
  mistakes (not a security boundary).
- `max_runtime` bounds each agent run. `max_instances` bounds spawning. A
  `finish` condition shuts the application down when the agents are done,
  with an exit code that says whether any failed.
- A fan-out broadcasts events to every agent's own queue.

---

## 4. How pinout is built

### 4.1 Layers

```
+----------------------------------------------------------------------+
| pinout (binary)                                                      |
|   CLI: run, check, ctl, list, clean, status, describe, map, tee      |
|   runtime: supervisor loop, effect executor, tasks, OS calls, I/O    |
+-------------------------------------+--------------------------------+
| pinout-core (pure)                  | shr: safe Queue, Map,          |
|   config -> validated model         |   ObjectKind registry          |
|   variables, templates, expressions +--------------------------------+
|   state machines: app, stage, slot, | libshr-sys: FFI, static link   |
|   scheduler, reload, managed, tap   +--------------------------------+
|   (event, now) -> (new state,       | libshr: C, lock-free,          |
|                    [effect])        |   /dev/shm                     |
+-------------------------------------+--------------------------------+
```

The binary stands on two things side by side. `pinout-core` does not use
libshr at all: what it needs to know about the outside world (does this
object exist, what does this shell command print, what is in this file) it
asks through a `Host` trait that the binary implements.

The central decision is the split between **`pinout-core`** and the
**runtime**:

- The core holds every decision pinout makes, as a synchronous state
  machine. It is given an event (a command arrived, process 3 of `server`
  exited, a timer fired) and the time, and it returns the new state and a
  list of effects (start this instance, send that reply, set this timer). It
  does no I/O, starts no threads and reads no clock.
- The runtime performs the effects, and turns their results into new
  events.

This makes the logic deterministic and fast to test, without processes or
sleeps. It also lets the Quint models' traces be replayed against the real
code (§4.7). It is the classic "functional core, imperative shell", and
the compiler enforces it, because the core is a crate that doesn't depend
on tokio, on libshr or on the OS.

### 4.2 Runtime components

| Component | Responsibility |
|---|---|
| **Supervisor** | The one task that owns the core. It receives events, calls the core, and passes the effects on. |
| **Executor** | Turns each effect into a spawned task or a quick call. |
| **Launch and readiness tasks** | Per launch: pre-check → spawn, then readiness → on-ready actions. Cancelled by dropping the task. |
| **Exit watcher** | Per launch: waits on the pidfd, reaps the process, and reports the exit. |
| **Stop task** | Runs a stop sequence: steps, waits, grace period, SIGKILL. |
| **Control reader** | Per control queue: a thread that takes commands from libshr and parses them. |
| **Reply writer** | Writes accepted/done replies to callers' reply queues. |
| **Managed channel** | Per managed launch: reads lines from fd 3's socket and hands them to the core, writes the lines the core sends. The protocol itself (handshake, settings, acks, rate limit) is decided in the core (P2). |
| **Output pipeline** | Reads child stdout and stderr, splits lines, and logs them with labels. Never blocks a child. |
| **Logger** | pinout's own log: a small purpose-built logger with five levels and the instance fields, writing to the console, a rotating file, syslog or journald. |
| **Observers** | HTTP endpoint, metric sampler, notifier, event hooks. |
| **Host services** | Jobs, watches, hooks, systemd, pid file, daemon mode. |
| **Tee** | A separate `pinout tee` process per tap or fan-out. It is a child that the runtime starts, restarts and stops on its own account; it is not an instance and the core's lifecycle knows nothing of it. |

### 4.3 Threading model

```
+----------------------------------------------------------------------+
| tokio runtime (2 worker threads)                                     |
|                                                                      |
|   +--------------------------------------------------------------+   |
|   | SUPERVISOR task (owns the core)                              |   |
|   |                                                              |   |
|   |    event --> core.handle(now, event) --> effects             |   |
|   +--------------------------------------------------------------+   |
|          ^                                     |                     |
|          | events (bounded mpsc, 4096)         | effects             |
|          |                                     v                     |
|   +--------------------------------------------------------------+   |
|   | async tasks                                                  |   |
|   |   launch / readiness / stop tasks   exit watchers (pidfd)    |   |
|   |   managed channels                  output readers           |   |
|   |   timers, signals                   HTTP, jobs, watches      |   |
|   |   tee supervisors (taps, fan-outs)  sampler, manifest writer |   |
|   +--------------------------------------------------------------+   |
|          ^                                     |                     |
+----------------------------------------------------------------------+
           | events                              | spawn, signal
           |                                     v
+-----------------------------+   +------------------------------------+
| OS threads                  |   | child processes                    |
|   1 control reader per      |   |   instances, checks, hooks,        |
|   control queue (timed      |   |   jobs, tee processes              |
|   remove, at most 250 ms)   |   |   std::process + pidfd,            |
|   reply writer, notifier,   |   |   each in its own process group    |
|   output log writer         |   |                                    |
+-----------------------------+   +------------------------------------+

+----------------------------------------------------------------------+
| blocking pool (tokio spawn_blocking)                                 |
|   object create/destroy, seeding, snapshots, manifest,               |
|   reload: read + validate config            results return as events |
+----------------------------------------------------------------------+
```

**Rules**

1. **One owner.** Only the supervisor touches application state. Other
   tasks report through events, so there are no locks around state, and no
   ordering puzzles between tasks. (The single exception is a small mutex
   around counter draws, so that variable evaluation can run in a task.)
2. **The supervisor never waits.** Spawning, checks, stop sequences, shell
   commands, file I/O and libshr calls that may block all run elsewhere.
   A 90-second stop of one group doesn't delay a command for another.
3. **libshr waits get their own threads.** libshr offers blocking waits, not
   async ones. So each control queue gets a dedicated thread, which waits at
   most 250 ms at a time and checks a shutdown flag, so an idle pinout uses
   no CPU and still stops promptly. The reply writer, the notifier and
   the writer of child output to the log are threads too, because they
   block on a queue or on the log. Other libshr calls run on the blocking
   pool. A libshr handle may be shared between threads (libshr 0.20.0
   supports any number of threads on one handle, each with its own receive
   buffer), so sharing is a choice, not a hazard; pinout's long-lived
   writers still hold a handle each, which is cheap.
4. **Generations make late news harmless.** Every launch of an instance has
   a new generation number, and every event about a process carries it. An
   event from a previous generation, such as a ready check that passed
   just before a crash, is ignored. Timers carry an epoch for the same
   reason.
5. **No unbounded queues, and nothing important is dropped.** The event
   channel is bounded, and its producers wait. Child output, notifications,
   probe copies and fan-out copies to lossy outputs are the only things
   ever dropped, always counted and reported. None of them can block a
   child process or the data path.
6. **Fork happens before threads.** Validation, daemonizing and applying
   the environment happen before the runtime starts. Forking or changing
   the environment of a multi-threaded process is unsafe.
7. **Children are spawned from threads that live as long as pinout.** The
   kernel's parent-death signal fires when the *thread* that spawned a
   child ends, so instances are spawned from the runtime's worker threads,
   never from the blocking pool.

**Latency paths**

| Event | Path | Target |
|---|---|---|
| A process exits | pidfd readable → exit watcher reaps → event → supervisor decides | < 50 ms (NF-3) |
| A control command | libshr queue → reader thread (wakes at once) → parse → event → supervisor | < 50 ms when idle (NF-3) |
| Shutdown noticed by a reader | shutdown flag checked between timed waits | ≤ 250 ms (NF-4) |

**Scale.** One supervisor handles 500 instances and 100 objects (NF-5).
Each state change updates group counters in constant time, and nothing
scans all instances per event. Two worker threads are enough, because the
heavy work happens in child processes and on the blocking pool.

### 4.4 Control path and data path

```
 data path (hot):     writer --addv--> [ queue ] --remove--> reader
                      (pinout not involved)

 tapped data path:    writer --> [ T ] --> tee --> [ queue ] --> reader
                                            |
                                            +--> [ C ] --> probe (lossy, never blocks)
                      (one extra hop while tapped)

 control path:        CLI or process --> [ control q ] --> pinout --> [ reply q ] --> CLI

 supervision path:    pinout --spawn, signal, pidfd--> processes
                      (plus the fd 3 line protocol for managed ones)
```

pinout's own performance therefore never limits the application's
throughput. Only probes and fan-outs add a hop, and only while they exist.

### 4.5 Lifecycles

**Application.** `Validating → Creating objects → Starting (stage by
stage) → Running ⇄ Degraded → Stopping (reverse stages) → Destroying →
exit`. Any startup failure aborts through the same orderly stopping path,
covering only the stages already started.

**Instance (slot).** A *slot* is an instance's lasting identity: group,
index and pinned values. Each launch of it is a new generation:

```
 Idle -> Queued -> Evaluating -> Launching -> Starting -> OnReady -> Ready --exit--> restart policy
                                                                     |               +-- Backoff -> Queued
                                                                     |               +-- Exited (clean, no restart)
                                                                     |               +-- Failed (gave up) -> criticality check
                                                                     +--stop--> Stopping -> Stopped
```

`Launching` is the pre-check and the spawn together. A start that fails at
any point is counted like a crash: backoff, or give up.

A slot is never launched while its previous generation is still alive.
Once shutdown begins, nothing is launched at all. Both rules are checked
in `spec/lifecycle.qnt`.

**Objects.** Created in config order before any process, and destroyed in
reverse after every process has stopped. Imported and persistent exported
objects are never destroyed. Probe queues are created on demand and live
only as long as their tap. Every object pinout creates is recorded in a
manifest, so a crash can always be cleaned up.

### 4.6 Failure and recovery

| Failure | Containment |
|---|---|
| Bad config | Nothing starts. Every error is reported at once (exit 1). |
| Object creation fails | Everything created so far is destroyed (exit 2 or 3). |
| An instance crashes | Restart policy, backoff, give-up, criticality. Its queues keep their contents. |
| An instance won't stop | Stop steps, then SIGKILL to its process group. If still alive, it is reported as detached and still watched. |
| A child floods its output | Lines are dropped and counted. The child never blocks on pinout. |
| A command is malformed or not allowed | Rejected, logged, and replied to. Nothing changes. |
| An internal error, or a panicking task | Orderly abort: processes stopped, objects destroyed (exit 2). |
| The supervisor panics | Emergency cleanup from the manifest: kill process groups, destroy objects. |
| pinout is SIGKILLed | `pinout clean`, using the manifest, plus a scan for processes tagged with this instance. |

Panics are allowed only during initialization, before anything exists to
clean up. After that, every error is a value, and the lints that forbid
panicking calls are enforced.

### 4.7 How correctness is established

| Layer | Method |
|---|---|
| Concurrent protocols | Quint models (`tap`, `lifecycle`, `reload`), exhaustively checked with TLC, with mutation tests that show each invariant can fail |
| Core logic | State-machine tests with a virtual clock. The model invariants are re-implemented as Rust checks, run after every event. |
| Model ↔ code | Traces drawn from the models are replayed against the core, which must match the model's state at every step. The models' mutants are re-created in the core, and each must be caught. |
| Parsers | Property tests and fuzz targets for templates, expressions, control lines, the managed protocol, seeds, snapshots and the manifest |
| Whole system | Integration scenarios with a scriptable test process, against real `/dev/shm`; soak and chaos runs of the example applications under random operator actions and faults. CI is set up for native x86_64 and aarch64; so far the tests have run on x86_64 only |

---

## 5. Quality attributes

| Attribute | How the architecture provides it |
|---|---|
| Low-latency supervision | pidfd events, not polling; a non-blocking supervisor (§4.3) |
| Idle efficiency | No busy loops; only bounded timed waits where libshr offers nothing else |
| Throughput | pinout is off the data path (§4.4) |
| Robustness | One owner of state; generations; explicit cleanup on every path; manifest-based recovery (§4.6) |
| Changeability of applications | Components coupled only by wires; reload, set, tap, scale (§3.3) |
| Extensibility to new libshr types | One `ObjectKind` implementation per kind, registered in one table |
| Self-contained deployment | One binary with libshr linked in statically; `pinout --version` names the libshr version. A fully static musl build is planned and so far only compile-checked |
| Many instances per host | Pid-qualified object names; `list` and `<app>:<pid>` targets |
| Testability | Pure core with virtual time; model conformance (§4.7) |

---

## 6. Where to go next

- To write a config: [SPECIFICATION.md §3](SPECIFICATION.md) and the
  example in §3.8.
- To understand a command's exact behaviour: [SPECIFICATION.md
  §8.5](SPECIFICATION.md).
- To work on the code: [DESIGN.md](DESIGN.md), starting with §1 (principles)
  and §6 (runtime).
- To understand a concurrency rule and why it is that way:
  [spec/README.md](../spec/README.md).
