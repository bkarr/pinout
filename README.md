# pinout

**A breadboard for processes.** pinout is a process orchestrator for Linux.
It assembles an application from independent processes that run
asynchronously and talk to each other through lock-free shared-memory
queues and maps from [libshr](https://github.com/bkarr/libshr). One TOML
file describes the whole application: the shared objects it needs, the
processes that use them, how many instances of each to run, and how to
start, check, stop and restart them.

> **Status: design.** The requirements, specification and formal models are
> written; the Rust implementation has not started. Nothing below is runnable
> yet. See [Roadmap](#roadmap).

## The idea

pinout treats an application the way an electronics breadboard treats a
circuit:

| Breadboard | pinout |
|---|---|
| components | processes, each knowing nothing of the others |
| a part's pinout | what a process reads, writes and is configured with |
| wires and buses | libshr queues and maps in `/dev/shm` |
| schematic | the TOML config |
| the board | pinout: powers components up in order and down in reverse |
| probes | taps on queues, output taps, `describe`, object metrics |
| swapping a part | reload a group with a new build, while the rest keeps running |
| moving a jumper | re-point a managed process's output, live |

The circuit stays live while you work on it. You can add a probe, swap in a
debug build, or rewire a component without tearing the application down,
and without losing what's in its queues.

## What it does

- **Shared objects:** creates queues (and later maps and skiplists) before
  anything starts, and destroys them after everything has stopped. Names are
  unique per pinout instance, so many instances of one application can run on
  one host.
- **Stages:** you define ordered stages of process groups. They start top-down,
  each waiting for the one before to be ready, and stop bottom-up.
- **Variables:** templates, counters, cycles, lookups, shell results and a
  small integer expression language. Values are pinned per instance, e.g. each
  server instance gets its own port and keeps it across restarts. Values from
  the command line override those in the config.
- **Supervision:** exits are detected by events (pidfd), not polling. Restart
  policies, exponential backoff, give-up limits, critical groups, readiness
  checks, and stop sequences with escalation to SIGKILL.
- **Control:** the same text commands (`stop`, `start`, `restart`, `scale`,
  `reload`, `status`, …) come from the CLI, from a shared-memory control queue
  that processes can write to, or from signals.
- **Live rewiring:** reload applies a changed config group by group, with
  rolling restarts that respect `min_ready`.
- **Managed processes** (opt-in): a simple line protocol on fd 3 lets
  processes take settings that change live, which enables tapping a queue
  without restarting anything.
- **Agents and blackboards:** seed and snapshot shared maps, read and write
  them from the shell (`pinout map …`) with compare-and-swap, bound agent
  runtime and spawning, fan out events, and finish when the work is done.
- **Operations:** logging to file, syslog or journald; a health endpoint;
  status and describe documents; notifications; scheduled jobs; systemd
  integration; and `clean` to recover after a crash.

## A taste of the config

```toml
format = 1

[app]
id = "quotes_${region}"

[objects]
query_q  = { max_depth = 1024 }
output_q = { max_depth = 1024 }

[[stage]]
name   = "sinks"
groups = ["writer"]

[[stage]]
name   = "workers"
groups = ["server"]

[process.writer]
instances   = 2
working_dir = "/opt/quotes"
exec        = "./writer"
args        = "${output_q}"
reads       = ["output_q"]

[process.server]
instances   = "${server_count}"
working_dir = "/opt/quotes"
exec        = "./server"
args        = "--port ${port} ${query_q} ${output_q}"
reads       = ["query_q"]
writes      = ["output_q"]
vars        = { port = { counter = { start = 29000 } } }

[process.server.ready]
command  = "nc -z localhost ${port}"
retries  = 20
interval = "1s"
```

```sh
pinout check quotes.toml region=eu1 server_count=8   # validate, no side effects
pinout run   quotes.toml region=eu1 server_count=8
pinout ctl   quotes_eu1 restart server               # rolling restart
pinout list                                          # running instances
```

A larger example is in [SPECIFICATION.md §3.8](docs/SPECIFICATION.md).

## Documents

| | |
|---|---|
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Start here: the breadboard model and how to build, debug, rewire and run applications with it; layers, components and the threading model |
| [docs/REQUIREMENTS.md](docs/REQUIREMENTS.md) | What pinout must do: goals, non-goals, and numbered requirements with priorities (P1 first usable version, P2 1.0, P3 later) |
| [docs/SPECIFICATION.md](docs/SPECIFICATION.md) | How: Rust architecture, config format, variable model, lifecycles, control and managed protocols, CLI, milestones, open questions |
| [docs/DESIGN.md](docs/DESIGN.md) | The Rust implementation: crates, the pure state-machine core and its runtime, tasks and threads, how each specified algorithm maps to code, and testing against the Quint models |
| [docs/TESTING.md](docs/TESTING.md) | Testing and verification plan: spec-driven unit tests, property tests, fuzzing, model conformance, integration, soak, chaos and performance tests, CI |
| [docs/PLAN.md](docs/PLAN.md) | Implementation plan: work packages for each milestone, their order and dependencies, exit criteria, what is needed from libshr, and open decisions |
| [spec/](spec/README.md) | [Quint](https://quint-lang.org) models of the concurrent parts, checked with TLC |

### Formal models

The protocols where bugs hide in rare interleavings are modelled and checked
exhaustively before any code is written:

- [`tap.qnt`](spec/tap.qnt): tapping and untapping a queue with live
  writers, a tee, and restarts. No loss, no duplicates, per-writer order.
- [`lifecycle.qnt`](spec/lifecycle.qnt): application, stage and instance
  lifecycles with crashes, readiness checks, commands and shutdown.
- [`reload.qnt`](spec/reload.qnt): live reload with rolling restart,
  scaling, object creation and destruction, and queued reloads.

Each found at least one gap in the design, since fixed in the
specification; [spec/README.md](spec/README.md) lists them along with the
mutation checks that show the invariants are not vacuous.

## Requirements

- Linux on x86_64 or aarch64, kernel 5.3 or later.
- libshr, linked statically.
- Rust (stable, 2024 edition) to build.

## Roadmap

| Milestone | Content |
|---|---|
| M1 | libshr bindings |
| M2 | Config, variables, `check` |
| M3 | Objects, stages, supervision |
| M4 | Control, CLI, jobs, hooks: **first usable version** (all P1) |
| M5 | Maps, reload, status, notifications, systemd, blackboard features |
| M6 | Managed processes, taps, tool groups: **1.0** (all P2) |
| M7 | MCP server, overlays, and other P3 items |

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or
  <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or
  <https://opensource.org/licenses/MIT>)

at your option.

pinout binaries link [libshr](https://github.com/bkarr/libshr) statically.
libshr is MIT-licensed, and its copyright notice is included in binary
distributions.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
