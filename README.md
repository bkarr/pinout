# pinout

**A breadboard for processes.** pinout is a process orchestrator for Linux.
It assembles an application from independent processes that run
asynchronously and talk to each other through lock-free shared-memory
queues and maps from [libshr](https://github.com/bkarr/libshr). One TOML
file describes the whole application: the shared objects it needs, the
processes that use them, how many instances of each to run, and how to
start, check, stop and restart them.

> **Status: released, before 1.0.** The latest release is 0.4.3; until 1.0,
> interfaces may still change ([CHANGELOG.md](CHANGELOG.md) says which).
> Everything needed for a first usable version is built (all P1
> requirements), and so is what 1.0 needs
> (P2): maps, reload, status, notifications, the blackboard features,
> managed processes and taps, all tested end to end. CI runs the gate on
> x86_64 and aarch64 with Rust stable and 1.85, and builds and tests a
> static musl binary. See [Roadmap](#roadmap),
> and the list of known deviations and open items in
> [docs/PLAN.md](docs/PLAN.md).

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

- **Shared objects:** creates queues and maps (skiplists later) before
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

A larger example is in [SPECIFICATION.md §3.8](docs/SPECIFICATION.md), and
`examples/` has applications that run as they are.

## Install

Each release has a static binary for x86_64 and for aarch64 Linux: download
the archive for your machine from the
[releases](https://github.com/bkarr/pinout/releases), check it and unpack
it.

```sh
sha256sum -c pinout-<version>-x86_64-unknown-linux-musl.tar.gz.sha256
tar -xzf pinout-<version>-x86_64-unknown-linux-musl.tar.gz
```

The binary needs Linux 5.3 or later and nothing else: no particular glibc,
and no libshr installed. The archive also has the guide, the JSON Schemas
and the example systemd units. [docs/RELEASING.md](docs/RELEASING.md) says
how releases are made.

## Build and try

pinout needs Linux (kernel 5.3 or later), a stable Rust toolchain (1.85 or
later) and a built libshr 0.21.3. The build looks for libshr in `../libshr`,
next to this repository, or wherever `LIBSHR_DIR` points; `cargo xtask
libshr` fetches and builds the pinned revision (`libshr.rev`) under
`target/libshr` and prints the `LIBSHR_DIR` to use.

```sh
cargo build --release          # builds pinout and pinout-testproc
bin=$PWD/target/release
```

`examples/quotes/app.toml` is a small pipeline: a reader feeds a queue, two
servers answer, a writer stores the answers. Its processes are played by
`pinout-testproc`, the helper the tests use, so it runs without anything
else installed. The config takes the paths of the two binaries and a work
directory as variables:

```sh
mkdir -p /tmp/quotes
vars="base=/tmp/quotes pinout_bin=$bin/pinout testproc_bin=$bin/pinout-testproc"

$bin/pinout check examples/quotes/app.toml $vars     # validate, start nothing
$bin/pinout run   examples/quotes/app.toml $vars     # runs until shut down
```

From a second terminal, with `bin` set as above:

```sh
$bin/pinout list                            # instances on this host
$bin/pinout status quotes                   # stages, groups, instances, objects
$bin/pinout ctl quotes scale server 4       # two more servers
$bin/pinout map quotes registry dump        # the map the servers register in
$bin/pinout ctl quotes restart server       # rolling restart
$bin/pinout ctl quotes shutdown             # stop in reverse order, exit 0
```

The answers are in `/tmp/quotes/quotes.out`. If pinout itself is killed
with `kill -9`, `pinout clean quotes` stops what it left running and
removes its shared objects. `examples/board/` is a blackboard application
with a seeded map and shell-script agents,
[`examples/webquote/`](examples/webquote/README.md) is a web service in
Python whose processes follow the number of CPUs, and `examples/systemd/`
has unit files. `pinout --help` and `pinout <command> --help` describe every
command, and `pinout schema` prints the JSON Schema of the config
(`pinout schema status` and `pinout schema describe`: of the status and
describe documents).

To run the tests: `cargo test --workspace` (they use real processes and
`/dev/shm`, and need `quint` only for regenerating model traces).
`cargo xtask ci` is the whole gate: format, clippy, documentation, the
tests, the replay of the model traces, the P1-only build, the
performance measurements and the requirement trace. `cargo xtask soak
[seconds]` runs the soak and chaos tests.

## Documents

| | |
|---|---|
| [docs/CONFIG.md](docs/CONFIG.md) | Configuration reference: every table and key, its type, default and meaning, with an example of each table; generated from the validator's key table |
| [docs/GUIDE.md](docs/GUIDE.md) | User guide: writing, checking, running and changing applications, around the `examples/quotes` application; managed processes, taps, agents, production |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Start here: the breadboard model and how to build, debug, rewire and run applications with it; layers, components and the threading model |
| [docs/REQUIREMENTS.md](docs/REQUIREMENTS.md) | What pinout must do: goals, non-goals, and numbered requirements with priorities (P1 first usable version, P2 1.0, P3 later) |
| [docs/SPECIFICATION.md](docs/SPECIFICATION.md) | How: Rust architecture, config format, variable model, lifecycles, control and managed protocols, CLI, milestones, open questions |
| [docs/DESIGN.md](docs/DESIGN.md) | The Rust implementation: crates, the pure state-machine core and its runtime, tasks and threads, how each specified algorithm maps to code, and testing against the Quint models |
| [docs/TESTING.md](docs/TESTING.md) | Testing and verification plan: spec-driven unit tests, property tests, fuzzing, model conformance, integration, soak, chaos and performance tests, CI |
| [docs/PLAN.md](docs/PLAN.md) | Implementation plan: work packages for each milestone, their order and dependencies, exit criteria, what is needed from libshr, and open decisions |
| [docs/INTERFACES-1.0.md](docs/INTERFACES-1.0.md) | Review of the public interfaces before 1.0: what changed first, and the reasons for the compatibility promise |
| [docs/RELEASING.md](docs/RELEASING.md) | How a release is made, what its archives hold, and how to check one |
| [spec/](spec/README.md) | [Quint](https://quint-lang.org) models of the concurrent parts, checked with TLC |

### Formal models

The protocols where bugs hide in rare interleavings were modelled and
checked exhaustively before the code was written:

- [`tap.qnt`](spec/tap.qnt): tapping and untapping a queue with live
  writers, a tee, and restarts. No loss, no duplicates, per-writer order.
- [`lifecycle.qnt`](spec/lifecycle.qnt): application, stage and instance
  lifecycles with crashes, readiness checks, commands and shutdown.
- [`reload.qnt`](spec/reload.qnt): live reload with rolling restart,
  scaling, object creation and destruction, and queued reloads.

Each found at least one gap in the design, since fixed in the
specification; [spec/README.md](spec/README.md) lists them along with the
mutation checks that show the invariants are not vacuous. The code is held
to the models: their invariants are checked after every step of the core's
tests, and traces drawn from the models are replayed against it.

## Requirements

- Linux on x86_64 or aarch64, kernel 5.3 or later.
- libshr 0.21.3, linked statically (`pinout --version` prints the
  version it was built against). The
  published binaries are fully static, built against musl
  ([docs/RELEASING.md](docs/RELEASING.md)).
- Rust 1.85 or later (stable, 2024 edition) to build.

## Roadmap

| Milestone | Content | Status |
|---|---|---|
| M1 | libshr bindings | Built (queue and map; skiplist not bound) |
| M2 | Config, variables, `check` | Built |
| M3 | Objects, stages, supervision | Built |
| M4 | Control, CLI, jobs, hooks: **first usable version** (all P1) | Built |
| M5 | Maps, reload, status, notifications, systemd, blackboard features | Built |
| M6 | Managed processes, taps, tool groups: **1.0** (all P2) | Built and tested end to end, with soak and chaos runs |
| M7 | MCP server, overlays, and other P3 items | Partly built: the singleton lock, calendar schedules, read-only maps, held commands, the MCP server, built-in ready checks, and reload overlays |

Every P1 and P2 requirement has a tagged test, and the gate passes in CI
on x86_64 and aarch64. The latest release is 0.4.3. [docs/PLAN.md](docs/PLAN.md) has the status
of every work package and, in its §16, what is still open.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or
  <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or
  <https://opensource.org/licenses/MIT>)

at your option.

pinout binaries link [libshr](https://github.com/bkarr/libshr) statically.
libshr is MIT-licensed, and its copyright notice is included in binary
distributions, with the licences of the Rust packages compiled in
(`THIRD-PARTY-LICENSES.md` in each release archive).

### Contribution

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
