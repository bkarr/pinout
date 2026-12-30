# pinout — User Guide

This guide shows how to build, run and operate applications with pinout.
It is built around `examples/quotes/app.toml`, a small application with
three stages, three queues and a map. That example runs as shipped, so you
can follow along. Later sections cover managed processes, agent
blackboards and running in production.

The guide teaches by example and leaves details out. Every key of the
config, with its type, default and an example, is in
[CONFIG.md](CONFIG.md), the configuration reference. The full rules are
in [SPECIFICATION.md](SPECIFICATION.md), and section numbers like §7.6
point to it. `pinout schema` prints the JSON Schema of the config,
`pinout schema status` and `pinout schema describe` those of the
documents `status --json` and `describe --json` print, and
`pinout <command> --help` describes each command.

**Contents**

1. [Before you start](#1-before-you-start)
2. [The model in five minutes](#2-the-model-in-five-minutes)
3. [A tour of the quotes example](#3-a-tour-of-the-quotes-example)
4. [Writing a config](#4-writing-a-config)
5. [Checking a config](#5-checking-a-config)
6. [Variables](#6-variables)
7. [Supervision: restarts, failures, stopping](#7-supervision-restarts-failures-stopping)
8. [Operating a running application](#8-operating-a-running-application)
9. [Changing a running application](#9-changing-a-running-application)
10. [Managed processes and taps](#10-managed-processes-and-taps)
11. [Agents and blackboards](#11-agents-and-blackboards)
12. [Running in production](#12-running-in-production)
13. [Troubleshooting](#13-troubleshooting)

---

## 1. Before you start

You need:

- Linux, kernel 5.3 or later, with `/dev/shm` writable;
- Rust 1.85 or later, to build;
- libshr 0.21.6. The build looks for it in `../libshr`, or wherever
  `LIBSHR_DIR` points. `cargo xtask libshr` fetches and builds the pinned
  revision and prints the `LIBSHR_DIR` to use.

Build pinout and the test helper the examples use:

```sh
cargo build --release
bin=$PWD/target/release
$bin/pinout --version          # pinout 0.5.1 (libshr 0.21.6)
```

`pinout-testproc` is a small program that the tests and examples use to
play the role of real processes: it can produce items on a queue, relay
them, store them in a file, or speak the managed protocol. With it, the
examples run without anything else installed.

## 2. The model in five minutes

pinout treats an application like a circuit on a breadboard. Processes
are the components, shared-memory objects are the wires, and one TOML file
is the schematic. [ARCHITECTURE.md §1](ARCHITECTURE.md) explains the idea.
These are the words the rest of this guide uses:

| Term | Meaning |
|---|---|
| **application** | Everything one config describes, run by one `pinout run`. It has an **id**, such as `quotes`. |
| **object** | A libshr queue or map in `/dev/shm`. pinout creates it before anything starts and destroys it after everything has stopped. |
| **group** | A `[process.<name>]` table: one program, run as one or more **instances**. |
| **instance** (slot) | One running copy of a group's program, numbered `#0`, `#1`, … A slot keeps its number, and its variable values, across restarts. |
| **stage** | An ordered list of groups. Stages start top to bottom, each waiting until the one before is ready, and stop bottom to top. |
| **variable** | A value used in templates (`${name}`). It may be fixed, or drawn per instance from a counter, a cycle or a shell command. |
| **control queue** | A queue pinout reads commands from. The CLI uses it, and so can your processes. |

Processes don't know about pinout, and they don't know about each other.
A process is given the names of the objects it uses, usually on its
command line, and opens them with libshr. The one exception is a
**managed** process, which also talks to pinout over a socket (§10).

**One pinout runs one application.** Many applications, or many instances
of one application, can run on one host. Owned objects get pinout's pid in
their names, so instances never collide.

## 3. A tour of the quotes example

`examples/quotes/app.toml` is a pipeline:

```
reader ──► requests_q ──► server × N ──► replies_q ──► writer ──► quotes.out
                              │
                              └─► registry (a map: who serves on which port)

ticker × 2 ──► ticks_q ──► auditor ──► ticks.result      (managed processes)
```

The reader puts 100 requests on a queue. The servers answer them, and the
writer stores the answers in a file. Each server registers itself in a map
when it is ready, and removes itself when it stops. Next to the pipeline,
two tickers write numbered items to a queue, and an auditor checks that
none is lost, doubled or out of order.

### Check it, then run it

The config takes a work directory and the paths of the two binaries as
variables:

```sh
mkdir -p /tmp/quotes
vars="base=/tmp/quotes pinout_bin=$bin/pinout testproc_bin=$bin/pinout-testproc"

$bin/pinout check examples/quotes/app.toml $vars
```

```
examples/quotes/app.toml: ok: 0 error(s), 0 warning(s)
```

`check` validates everything it can without starting anything: the
syntax, names, variables, every template, paths and executables, and
objects. Then run it:

```sh
$bin/pinout run examples/quotes/app.toml $vars
```

pinout logs to stderr by default. Each stage starts only once the stage
before it is ready:

```
INFO  pinout 0.5.1 starting application quotes (pid 48121)
INFO  store/writer#0[48129] started
INFO  store/auditor#0[48130] started
INFO  store/writer#0[48129] ready
INFO  store/auditor#0[48130] ready
INFO  stage-started (stage=store)
INFO  serve/server#0[48131] started
INFO  serve/server#1[48132] started
...
INFO  stage-started (stage=feed)
INFO  application is running
```

Each line about an instance reads `stage/group#index[pid]`.

### Look at it

Leave it running and use a second terminal (set `bin` there too):

```sh
$bin/pinout list
```

```
ID          PID  STATE  UPTIME
quotes    48121  alive  3s
```

```sh
$bin/pinout status quotes
```

```
quotes (pid 48121): running, up 3s
stage store: started
  writer: 1/1 ready, critical
    writer#0 ready pid 48129 up 3s
  auditor: 1/1 ready
    auditor#0 ready pid 48130 up 3s
stage serve: started
  server: 2/2 ready, min_ready 1
    server#0 ready pid 48131 up 2s
      vars: port=29100
    server#1 ready pid 48132 up 2s
      vars: port=29101
stage feed: started
  reader: 1/1 ready
    reader#0 ready pid 48133 up 2s
  ticker: 2/2 ready
    ticker#0 ready pid 48134 up 2s status: ticking
    ticker#1 ready pid 48135 up 2s status: ticking
objects:
  requests_q (queue requests_q_48121, owned) count=0 idle_ms=2000
  replies_q (queue replies_q_48121, owned) count=0 idle_ms=2000
  ticks_q (queue ticks_q_48121, owned) count=0 idle_ms=0
  registry (map registry_48121, owned) count=2 size_bytes=4096
```

Each server got its own port from a counter. The objects' physical names
end in pinout's pid. `describe quotes` shows more: each instance's full
command line, working directory, environment and settings.

The map the servers register in:

```sh
$bin/pinout map quotes registry dump
```

```
server/0	myhost:29100
server/1	myhost:29101
```

### Change it while it runs

```sh
$bin/pinout ctl quotes scale server 4       # scale: 2 done
$bin/pinout ctl quotes restart server       # restart: 4 done
```

`scale` adds two servers. They draw the next ports, 29102 and 29103, and
register themselves. `restart` restarts the servers one at a time,
because the config sets `batch = 1`, so the stage keeps serving
throughout. Each `ctl` command waits until the work is done, then prints
the result and exits 0, or 5 if pinout refused the command.

### Stop it

```sh
$bin/pinout ctl quotes shutdown
```

pinout stops the stages in reverse order: first the feed, then the
servers, then the store. That way nothing is produced after its consumer
has gone. Then it writes a snapshot of the registry map to
`/tmp/quotes/registry.json`, destroys the objects, and exits 0. Ctrl-C,
or SIGTERM, on `pinout run` does the same.

The answers are in `/tmp/quotes/quotes.out`, 100 lines.

## 4. Writing a config

This section builds up the quotes config piece by piece. Open
`examples/quotes/app.toml` next to it. Each table it uses, and those it
does not, is listed key by key in [CONFIG.md](CONFIG.md).

### The application

```toml
format = 1

[app]
id    = "quotes${run}"
title = "quote pipeline"
```

`format = 1` names the version of the config format. It is optional, but
recommended. `id` names the application on the host. The CLI addresses it
by id, and the control queue is named after it. It must match
`[a-z0-9_-]+` after substitution. The `${run}` suffix (empty by default)
lets the tests run several copies side by side. A config used for one
instance per region might say `id = "quotes_${region}"`.

### Global variables

```toml
[vars]
run          = ""
base         = "."
pinout_bin   = "pinout"
testproc_bin = "pinout-testproc"
servers      = 2
requests     = 100
```

These are defaults. A `name=value` on the command line, or a variable file,
replaces them (§6).

### Objects

```toml
[objects.requests_q]
max_depth = 1024

[objects.registry]
kind     = "map"
snapshot = "${base}/registry.json"
```

`kind` is `queue` (the default) or `map`. The logical name,
`requests_q`, is also a variable: `${requests_q}` gives the physical
name, `requests_q_<pid>`, which is what a process passes to libshr. Pass
`${requests_q}` to your processes rather than writing the name out.

Objects are `owned` by default: created at start, destroyed at exit,
named after the pid. Use `ownership = "exported"` for an object that
other applications import, with a fixed name (add `persist = true` to keep
it after exit). Use `ownership = "imported"`, with `name`, for an object
another application owns. pinout checks that it exists and never
destroys it.

Queue options: `max_depth`, `discard`, `limit_lifo`, `target_delay`,
`time_limit`, `level`. Map options: `max_size`, `when_full`, `seed`,
`seed_file`, `snapshot`. A key that doesn't fit the kind is an error.

### Stages

```toml
[[stage]]
name   = "store"
groups = ["writer", "auditor"]

[[stage]]
name   = "serve"
groups = ["server"]

[[stage]]
name   = "feed"
groups = ["reader", "ticker"]
```

Stages start in file order and stop in reverse. **Put consumers first.**
The writer must be ready before the servers send it answers, and the
servers before the reader sends requests. On shutdown, the reader stops
first, so no request is left half-way. Every group belongs to exactly one
stage (tool groups excepted, §8).

Groups in one stage start at the same time. A stage is started once every
instance of every group in it is ready.

### Process groups

```toml
[process.writer]
instances   = 1
critical    = true
working_dir = "${base}"
exec        = "${testproc_bin}"
args        = "--sink ${replies_q} ${base}/quotes.out"
reads       = ["replies_q"]
settle      = "100ms"
```

- `instances` is how many copies to run. It can come from a variable
  (`"${servers}"`).
- `working_dir`, `exec` and `args` make up the command. `args` is split
  into words by shell quoting rules, but nothing is expanded: no `$HOME`,
  no globs. For that, set `shell = true`. An `exec` containing `/` is
  resolved against `working_dir`; a bare name is looked up on `PATH`.
- `reads` and `writes` declare which objects the group uses. pinout
  doesn't enforce them for queues, but `describe` draws the wiring graph
  from them, taps rely on them, and `pinout map` uses them as an access
  guard (§11).
- `settle` is how readiness works when there is no ready-check: a process
  that is still alive after `settle` (default `1s`) is ready.

Each process gets these environment variables, on top of what it
inherits (`inherit_env`, default all) and its group's `env`:

| Variable | Value |
|---|---|
| `PINOUT_INSTANCE` | `<app_id>_<pinout pid>`: marks every process of this run |
| `PINOUT_APP` | the application id |
| `PINOUT_GROUP`, `PINOUT_INDEX` | the group name and the slot index |
| `PINOUT_FD` | `3`, for managed groups only |

### Per-instance values

```toml
[process.server]
instances     = "${servers}"
max_instances = 8
critical      = { min_ready = 1 }
working_dir   = "${base}"
exec          = "${testproc_bin}"
args          = "--relay ${requests_q} ${replies_q} s${pinout.instance}"
env           = { QUOTES_PORT = "${port}" }
reads         = ["requests_q"]
writes        = ["replies_q", "registry"]

[process.server.vars]
port = { counter = { start = 29100, step = 1 } }
```

`port` is a counter, so each instance draws its own value: 29100, 29101,
and so on. The value is **pinned** to the slot. A restarted server keeps
its port. A server added by `scale` draws the next unused one. A value is
never handed out twice while the application runs. `${pinout.instance}`
is the slot index.

### Readiness

The servers in the example use `settle`. A real server would be checked:

```toml
[process.server.ready]
command  = "nc -z localhost ${port}"   # ready when this exits 0
retries  = 20
interval = "1s"
timeout  = "5s"                        # per attempt
```

Three common checks are built in, so they need no shell or `nc`. Use
one of them in place of `command`:

```toml
tcp  = "${port}"                     # a connection to 127.0.0.1:<port> succeeds
tcp  = "db.internal:5432"            # or to host:port
file = "run/server.${pinout.instance}.sock"   # the path exists (from working_dir)
line = 'listening on .*:${port}$'    # a line of its output matches this regex
```

`tcp` and `file` are tried like a command: `retries` more times,
`interval` apart, `timeout` each. `line` waits once, for `timeout` in all,
and sees stdout and stderr. A line the server writes at once still counts,
even if it comes before the check starts. pinout has to read the output
for `line`, so it can't be used with `output = "null"` or `"inherit"`.
`pinout check` catches a malformed address or pattern.

A `pre_check` runs before every launch. It is often used to make sure a
port is free:

```toml
[process.server.pre_check]
command     = "ss -ltn | grep -q ':${port} '"
expect_exit = 1
retries     = 5
interval    = "2s"
```

### Actions when an instance is ready, and when it stops

```toml
[[process.server.on_ready]]
map   = "${registry}"
key   = "server/${pinout.instance}"
value = "${pinout.host}:${port}"

[[process.server.on_stop]]
map    = "${registry}"
remove = "server/${pinout.instance}"
```

An `on_ready` action writes to a map (`map`, `key`, `value`) or puts a
message on a queue (`queue`, `fields`). Add `required = true` to treat a
failed write as a failed start. An `on_stop` action runs once the process
has exited, for whatever reason, so the registry never lists a dead
server.

### Restart sequences

```toml
[process.server.restart_seq]
batch = 1
```

`restart server` restarts slots in batches of `batch` (default: all at
once), each batch ready before the next begins. `restart_seq.steps` can
give a different stop sequence for restarts than for shutdown (§7).

### Jobs

```toml
[job.census]
interval    = "1s"
working_dir = "${base}"
command     = "${pinout_bin} map ${target} registry dump > census.tmp && mv census.tmp census.txt"
timeout     = "10s"
```

A job is a shell command that runs on a fixed schedule while the
application is running. Its output goes to pinout's log under
`job:census`. A tick that finds the previous run still going is
skipped.

Instead of `interval`, a job can have a calendar `schedule`, in cron's
five fields and the host's local time:

```toml
[job.compact]
schedule    = "30 2 * * *"     # 02:30 every day; "@daily" is midnight
working_dir = "/srv/quotes"
command     = "bin/compact --older-than 7d"
```

pinout logs the first run it plans (``job `compact`: next run at
2027-03-28 03:00 +02:00``). On the night summer time starts, 02:30 does
not exist, and the job runs at 03:00; on the night it ends, 02:30 comes
twice, and the job runs once. The fields and shorthands are in
[CONFIG.md](CONFIG.md#jobname).

## 5. Checking a config

Run `pinout check` before every `run`. It reports every error it can
find, not just the first, each with its file position:

```
app.toml:7:12: objects.work_q.max_dept: unknown key `max_dept`
app.toml:17:16: process.consumer.reads[0]: `jobs_q` is not a defined object
app.toml: failed: 2 error(s), 0 warning(s)
```

It exits 0 if the config is valid, and 1 if not. Options:

| Option | Effect |
|---|---|
| `--run-shell` | Run shell variables, so the templates that depend on them can be checked. Without it, their values count as unknown. |
| `--show` | Print the resolved application: every instance's command line, environment and settings, with secrets as `***`. |
| `--preflight` | Also run each instance's `pre_check`, and report the results. |
| `--strict` | Fail on warnings too. |

`pinout run` makes the same checks, plus one more: none of the owned
objects may exist yet. Nothing is created until the whole config has
passed.

## 6. Variables

Every string in the config is a template. `${name}` inserts a variable;
`$$` writes a literal `$`. A lone `$`, as in `$HOME`, passes through
unchanged, so the shell still sees it.

### Where values come from

Global values are merged from three layers. A later layer wins:

1. `[vars]` in the config: the definitions;
2. the files in `[app].variable_files`, in order;
3. the command line, in order: `name=value` pairs, and `.toml` or `.json`
   files.

```sh
pinout run app.toml region=eu1 /etc/quotes/eu1.toml servers=16
```

A value from a file or the command line is always a plain value. It
replaces the definition in `[vars]` entirely, even if that was a counter or
a shell command.

`variable_files` paths are templates too, so one config can serve many
deployments:

```toml
[app]
id             = "quotes_${region}"
variable_files = ["/etc/quotes/${region}.toml"]
```

### Scopes

A variable can be defined in `[vars]` (global), in a stage's `vars`, in a
group's `vars`, or by `start <group> <n> name=value` (instance). The
innermost definition wins.

### Kinds

| Kind | Example | Notes |
|---|---|---|
| literal | `servers = 8` | Strings are templates. |
| counter | `port = { counter = { start = 29000, step = 1 } }` | One value per instance, never repeated. |
| cycle | `hub = { cycle = ["mq1", "mq2"] }` | Round-robin, one per instance. |
| expr | `batch = { expr = "max(1, ${servers} / 8)" }` | Integer arithmetic: `+ - * / %`, `min`, `max`. |
| shell | `nodes = { shell = "nproc", type = "integer" }` | Runs once, at startup. `type` is `string`, `integer` or `lines`. |
| map | `{ map = "${region}", pairs = { eu1 = "a", us2 = "b" }, default = "c" }` | A lookup. |
| file | `{ file = "/etc/quotes/token" }` | The file's content. |

A variable's **level** is the most specific scope it depends on. A global
`port` counter is still drawn once per instance. A value computed from
`${port}` is per instance too. Add `per = "group"` (or another level) to
compute a value less often than its kind would, for example to draw one
counter value per group.

### Built-in variables

| Name | Value |
|---|---|
| `pinout.app_id` | the application id |
| `pinout.pid` | pinout's pid |
| `pinout.host` | the host name, up to the first `.` |
| `pinout.control_q` | the control queue (the group's own, for groups that have one) |
| `pinout.env.NAME` | pinout's environment variable `NAME`; `${pinout.env.NAME\|default}` gives a default |
| `pinout.stage`, `pinout.group` | names of the current stage and group |
| `pinout.instance` | the slot index |
| `pinout.instance_pid` | the process's pid; only in ready-checks, actions, steps and liveness |

### Lists and tables

`${hubs.length}` is a list's length. `${hubs[0]}` is its first element,
and `${limits.cpu}` is a key of a table. A list used in a template is
joined with single spaces.

### Secrets

Values from `pinout.env.*` are secret, and so is any variable marked
`secret = true`. A value made from a secret is secret too. Secrets are
shown as `***` in logs, `status`, `describe` and `check --show`. Pass them
to processes through `env`:

```toml
[process.reader]
env         = { MQ_PASSWORD = "${pinout.env.QUOTES_MQ_PW}" }
inherit_env = "none"      # and don't pass pinout's whole environment on
```

Putting a secret in `args` gives a warning, because any user can read
command lines in `/proc`. Set `allow_secret_args = true` to accept that.

## 7. Supervision: restarts, failures, stopping

### When a process exits

`restart` decides what happens next:

| `restart` | Exit 0 | Failure |
|---|---|---|
| `always` (default) | restart | restart |
| `on-failure` | `exited`, stays down | restart |
| `never` | `exited` | `failed` |

Restarts back off exponentially: 1 s, 2 s, 4 s … up to 60 s. A slot that
stays ready for 5 minutes starts over at 1 s. A slot that has to restart
`give_up_after` times (5) within `give_up_window` (5 min) is `failed`.
Change these in `[app.supervise]`, or per group in
`[process.<name>.supervise]`.

Under `always`, an exit with status 0 counts too. A process that keeps
exiting cleanly isn't staying up, so it backs off and can give up like any
other.

A failed start (a pre-check, a ready-check, or a required on-ready action
that fails) is retried with backoff, whatever `restart` says.

**During startup, any failure aborts.** If an instance fails to start, or
exits, before the application is running, pinout stops what it started,
destroys the objects and exits 2. A process that is meant to finish early,
such as the board example's planner, needs `settle = "0s"`, a stage of
its own at the end, and to wait until `pinout status` says the application
is running before it exits. Without that wait, a process that finishes
before pinout has seen it start aborts the startup.

### Failed instances and critical groups

When a slot becomes `failed`:

- `critical = true`: pinout shuts the application down and exits 2.
- `critical = { min_ready = N }`: pinout shuts down if fewer than N slots
  of the group are ready.
- otherwise, the application is **degraded**. It keeps running, and
  `status`, systemd and the health endpoint say so. `ctl <app> start
  <group>` or `restart` brings the slot back.

### Stopping a process

The default stop sequence is SIGTERM, then SIGKILL after 10 s. Write your
own with `stop`:

```toml
[process.server]
stop = [
  { action = "shell", command = "echo quit | nc -w 60 localhost ${port}" },
  { action = "terminate", wait = "60s" },
  { action = "kill", wait = "90s" },
]
```

`wait` is how long to wait for the process to exit **before** the step
runs. If it exits, the rest is skipped. The actions are `terminate`,
`kill`, `signal` (with `signal = "SIGUSR1"`), `shell`, `queue` (put
`command` on `queue`) and `request` (for managed processes). If the
process is still running after the last step, pinout sends SIGKILL.

Signals go to the whole process group by default (`signal_group = true`),
so children of a shell script are stopped too.

## 8. Operating a running application

### Finding it

```sh
pinout list                     # every instance on the host: id, pid, alive or dead
pinout status quotes            # by id, if only one instance has it
pinout status quotes:48121      # by id and pid
```

### Status and describe

`status` shows every stage, group and slot: its state, pid, uptime,
restarts, last exit and pinned variables, and the objects with their
counts. `describe` adds every slot's command line, working directory,
environment and settings. Both take `--json`. `describe --history` also
gives the last 60 samples of each object's metrics.

A slot's state is one of `idle`, `starting`, `ready`, `backoff`,
`stopping`, `stopped`, `exited` or `failed`.

### Commands

`pinout ctl <target> <command>` sends a command and waits for the result.

| Command | Effect |
|---|---|
| `shutdown` | Stop in reverse stage order, exit 0. |
| `abort [reason]` | The same, logged as critical, exit 2. |
| `stop <selector>` | Stop slots. They stay stopped. |
| `start <selector>` | Start slots that are stopped, exited or failed. |
| `start <group> <n> [name=value…]` | Add `n` slots, with variable overrides. |
| `restart <selector>` | Restart, a group in batches. Clears backoff and failure. |
| `scale <group> <n>` | Set the number of slots. |
| `reload [<group>]` | Apply the config file again (§9). |
| `reload overlay=<file>` / `reload no-overlay` | Apply or remove an overlay (§9). |
| `loglevel <level> [<group>]` | Change the log level of pinout, or of one group's output. |
| `set <instances> name=value…` | Change settings of managed processes (§10). The instances are `*`, a group, `group#index` or a group and a pid; every `name=value` is a setting. |
| `tap <queue>`, `untap <queue>` | Tap a queue (§10). |
| `tap-output <selector>`, `untap-output <id>` | Copy a slot's output to a queue. |
| `snapshot <map> [path]` | Write a map snapshot now. |

A **selector** picks slots: `server` (the whole group), `server#1` (slot
1, as the log and `status` write it), `server 48131` (by pid), `server
port=29101` (by a pinned variable), or `*` (every group; quote it in a
shell). For example, `pinout ctl quotes stop server#1`.

Write `server#1` as **one word**. With a space, `server #1`, the shell
takes `#1` for a comment, and the command acts on the whole group.

`ctl` exits 0 on success, 5 if the command was refused or failed, 4 if
the target was not found, and 2 if no answer came in time (`--timeout`;
the default is 10 min for `restart` and `reload`, 30 s for the rest).
`--no-wait` only sends the command.

### Commands from processes

A process can send the same commands by adding a line of text to the
control queue, `${pinout.control_q}`:

```toml
[process.token_monitor]
args = "300 ${token_q} ${pinout.control_q}"
```

A process might send `restart server port=29001` when it finds that server
unhealthy. The CLI is the easiest way to send a command from a script.

### Tool groups

A group with `tool = true` is in no stage and starts with 0 instances.
Start one on demand with `ctl <app> start agent 1`. With
`control = { allow = [...] }`, a group gets a control queue of its own,
which accepts only the commands listed. That suits a debugging or analysis
agent that should look but not change anything:

```toml
[process.agent]
tool        = true
working_dir = "/opt/agent"
exec        = "./analyze"
args        = "--app ${pinout.app_id} --control ${pinout.control_q}"
control     = { allow = ["status", "describe", "tap", "untap", "tap-output"] }
```

An agent that may change things, but not unsupervised, gets
`approve = true`. What it sends waits for you:

```toml
[process.fixer]
tool    = true
# ...
control = { allow = ["restart", "scale"], approve = true }
```

```
WARN  command 3 from group:fixer held for approval: restart worker (`pinout ctl demo approve 3` or `deny 3`)
```

`pinout status` lists what is waiting (`held 3 from group fixer for
2m: restart worker`). `pinout ctl demo approve 3` carries it out, and
`pinout ctl demo deny 3` drops it; the agent gets the command's replies,
or `ok: false`. `status`, `describe` and output taps (`tap-output`,
`untap-output`) are answered without waiting.
Commands still waiting at shutdown are refused.

### Signals

| Signal to `pinout run` | Effect |
|---|---|
| SIGTERM, SIGINT | Shutdown. During startup: abort, exit 2. A second one while stopping kills what is left. |
| SIGHUP | Reload. |

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Clean shutdown. |
| 1 | The config is invalid; nothing was started. |
| 2 | Runtime failure: an aborted startup, a failed critical group, `abort`, a failed snapshot. |
| 3 | An object to be created already exists, or another instance holds the lock of `[app.lock]`. |
| 4 | Target not found, or more than one matches. |
| 5 | A control command was refused or failed. |
| 64 | Usage error. |

## 9. Changing a running application

pinout's central idea is that you can change an application while it
runs, without losing what's in its queues.

**Scale and restart** act on one group: `scale server 6`, `restart server`.

**Reload** applies a changed config. Edit the file and run
`pinout ctl quotes reload`, or send SIGHUP:

```
done: groups: 1 scaled            # only `instances` changed
done: groups: 1 changed           # a definition changed: rolling restart
```

pinout re-reads the config and variable files, applies the original
command-line variables again, and validates the result. If it has an
error, nothing changes. Otherwise it compares the new config with the old
one, group by group:

- an **added** group starts, and a **removed** one stops;
- a group whose **count** changed is scaled;
- a group whose **definition** changed, including any variable it uses,
  gets a rolling restart with the new definition. Slots keep their
  numbers and pinned values. A group with `min_ready` never goes below it;
- added objects are created, and removed ones are destroyed once nothing
  uses them.

`reload server` applies the changes to one group only.

Some changes are refused, because they would lose data or can't be made
while running: changing an existing object's kind, options or name;
changing the application id; and adding, removing or changing a fan-out.
`[app.logging]`, `[app.health]`, `pid_file` and the control queue depth
take effect at the next start; a reload that changes them says so.

To swap in a new build of one program, point `exec` at it, or keep a
symlink that you switch, and reload. A **watch** can do this for you:

```toml
[watch.deploy]
path   = "/opt/quotes/active"     # a symlink to the current release
action = "reload server"
settle = "5s"
```

### Overlays

An **overlay** changes some groups for a while without editing the
config: a debug build, more logging, an extra tracing tool. It is a
second TOML file:

```toml
# debug.toml
[process.server]
exec = "/opt/quotes/debug/server"     # replaces the config's
env  = { RUST_LOG = "debug" }         # merged into the config's env

[process.tracer]                      # a new group must be a tool group
tool = true
exec = "/opt/quotes/bin/tracer"
```

Check it, then apply it:

```
pinout check quotes.toml --overlay debug.toml
pinout ctl quotes reload overlay=debug.toml
```

The application is then the config with the overlay edited into it, and
the reload goes as any other: here `server` gets a rolling restart, and
`tracer` is there to `start`. An overlay may have `[process.<name>]`
tables, `[vars]`, new `[objects]` and `format`; tables merge key by key,
and anything else replaces the config's value. It cannot change
`[app]`, the stages, fan-outs, jobs or watches.

The overlay stays applied: a later `reload`, SIGHUP or watch reads both
files again, and logs a warning that the overlay is still applied.
`pinout status` shows it (`overlay /home/me/debug.toml since 12m:
server, tracer`). `reload no-overlay` puts the config back; `reload
overlay=<other>` replaces it. A reload whose overlay has an error, or is
not there, changes nothing. A new `pinout run` starts without it.

## 10. Managed processes and taps

A managed process talks to pinout over a socket on fd 3, in lines of text.
It is opt-in (`managed = true`) and gives you:

- **settings** that you can change while the process runs (`set`);
- readiness that the process reports itself;
- liveness checks (`ping`);
- a clean stop on request;
- a status line and metrics in `status`;
- **taps**: watch a queue's traffic without restarting anything.

### The protocol

| Direction | Message | |
|---|---|---|
| process → pinout | `hello 1 <capabilities>` | First, within 10 s. Capabilities: `ready`, `hold`, `ping`, `stop`. |
| pinout → process | `welcome 1` | Or `reject <reason>`. |
| pinout → process | `setting <name> <value>` … `settings-end` | Every setting, on every launch. |
| process → pinout | `ready` | With `ready.notify = true`. |
| pinout → process | `set <id> <name> <value>` | Change a setting. Answer `ack <id>` or `nack <id> <reason>`. |
| pinout → process | `ping <id>` | Answer `pong <id>`. |
| pinout → process | `hold <id>`, `release <id>` | Stop and resume writing (for taps). Answer `ack <id>`. |
| pinout → process | `stop` | Exit cleanly. |
| process → pinout | `status <text>`, `metric <name>=<number> …` | Shown in `status`. |

A process that never sends `hello` fails to start. A process should ignore
messages it doesn't know.

### A managed process in Python

```python
#!/usr/bin/env python3
# A managed process: speaks pinout's line protocol on fd 3.
import os, socket, sys, selectors

sock = socket.socket(fileno=int(os.environ["PINOUT_FD"]))
chan = sock.makefile("r", encoding="utf-8")

def send(line):
    sock.sendall((line + "\n").encode())

send("hello 1 ready ping stop")
settings = {}
for line in chan:                       # welcome, then the full settings
    word, _, rest = line.rstrip("\n").partition(" ")
    if word == "reject":
        sys.exit(f"refused: {rest}")
    if word == "setting":
        name, _, value = rest.partition(" ")
        settings[name] = value
    if word == "settings-end":
        break

send("ready")
sel = selectors.DefaultSelector()
sel.register(sock, selectors.EVENT_READ)
n = 0
while True:
    for _ in sel.select(timeout=float(settings.get("interval", "1"))):
        line = chan.readline()
        if not line or line.startswith("stop"):
            sys.exit(0)
        word, _, rest = line.rstrip("\n").partition(" ")
        if word == "ping":
            send(f"pong {rest}")
        elif word == "set":
            msg_id, _, kv = rest.partition(" ")
            name, _, value = kv.partition(" ")
            settings[name] = value
            send(f"ack {msg_id}")
    n += 1
    print(f"{settings.get('label', 'count')} {n}", flush=True)
    send(f"status {n} so far")
    send(f"metric count={n}")
```

```toml
format = 1

[app]
id = "counter"

[[stage]]
name   = "main"
groups = ["counter"]

[process.counter]
instances   = 1
working_dir = "."
exec        = "./counter.py"
managed     = true
settings    = { interval = "0.5", label = "tick" }
stop        = [{ action = "request" }, { action = "terminate", wait = "5s" }]

[process.counter.ready]
notify = true

[process.counter.liveness]
interval = "2s"
timeout  = "2s"
```

```sh
pinout ctl counter set counter label=tock     # set: 1 applied
pinout status counter
```

```
counter (pid 48200): running, up 5s
stage main: started
  counter: 1/1 ready
    counter#0 ready pid 48208 up 5s status: 10 so far
```

Settings are templates, so write their values as strings
(`interval = "0.5"`). A changed setting outlives restarts of the slot.
A reload that changes the group's `settings` replaces it.

A larger example is [`examples/webquote/`](../examples/webquote/README.md),
a web service of three managed Python programs, which waits for HTTP clients
and a queue in one epoll loop, and starts as many processes as there are
CPUs.

### Tapping a queue

A tap shows you the items flowing through a queue, while the application
runs, without losing, duplicating or reordering any. Every group that
writes to the queue must be managed, and must get the queue's name from a
setting. Then pinout can point the writers somewhere else. In the quotes
example:

```toml
[process.ticker]
managed  = true
settings = { output = "${ticks_q}", pace = "steady" }
writes   = ["ticks_q"]
```

```sh
pinout ctl quotes tap ticks_q
```

```json
{
  "id": 1,
  "kind": "queue",
  "of": "ticks_q",
  "queue": "pinout_rt_quotes_48121_2",
  "tap_queue": "pinout_rt_quotes_48121_1",
  "unordered": false
}
```

pinout creates a tap queue and a copy queue, starts a small forwarder (the
**tee**) from the tap queue to `ticks_q`, and switches the writers to the
tap queue. The auditor still gets every item, in order. Read the copies
from the queue named in `queue`, using any libshr reader. If the reader
falls behind, copies are dropped and counted; the data path never waits
for it.

```sh
pinout ctl quotes untap ticks_q        # untap of `ticks_q`: done
```

By default, untapping asks the writers to `hold` while the tap queue
drains, so their items stay in order. Writers that can't hold need the
`unordered` form (`tap ticks_q unordered`). Nothing is lost then either,
but items can be reordered at the moment of the switch back.

### Tapping output

`tap-output <selector>` copies every line a slot writes to stdout and
stderr onto a new queue, as `[stage, group, index, pid, out|err, line]`.
It works for any process, managed or not:

```sh
pinout ctl quotes tap-output server#0   # reply names the queue
pinout ctl quotes untap-output 1
```

## 11. Agents and blackboards

pinout can host agents that work together through a shared map, the
**board**. `examples/board/` is such an application. Its agents are shell
scripts, where real ones would call a model.

```sh
mkdir -p /tmp/board
pinout run examples/board/app.toml here=$PWD/examples/board base=/tmp/board \
    pinout_bin=$bin/pinout testproc_bin=$bin/pinout-testproc
```

In a second terminal:

```sh
pinout map board board dump task/      # task/1  open …
pinout map board board put go 1        # the workers start claiming tasks
```

The workers claim tasks, write results, and exit when no open task is
left. Then the application shuts down by itself and writes the board to
`/tmp/board/board.json`.

### Seeding and snapshots

```toml
[objects.board]
kind      = "map"
seed_file = "${resume}"                       # TOML or JSON
seed      = { problem = "sort the backlog" }  # inline entries win
snapshot  = "${base}/board.json"              # written at shutdown
```

A seed file is TOML with an `[entries]` table, or a snapshot. Because a
snapshot can be used as a seed, `resume=/tmp/board/board.json` carries
on from where a run ended. `ctl <app> snapshot board` writes one at any
time.

Values are stored as they are written, and pinout never interprets them.
A table in a seed is stored as compact JSON text.

### `pinout map`

```sh
pinout map <target> <map> get    <key>                  [--json]
pinout map <target> <map> add    <key> <value…>          # only if absent
pinout map <target> <map> put    <key> <value…>
pinout map <target> <map> update <key> <token> <value…>  # compare-and-swap
pinout map <target> <map> delete <key> [<token>]
pinout map <target> <map> dump   [<prefix>]              [--json]
```

The CLI opens the map directly, so it is fast enough to call from a shell
loop. `get`, `add`, `put` and `update` print the entry's **token** on
stderr, or in the JSON with `--json`. `update` and `delete` with a token
succeed only if nobody has changed the entry since. That is how the
board's workers claim a task, and why no task is done twice:

```sh
doc=$(pinout map "$target" board get "$key" --json)
token=$(printf '%s' "$doc" | sed -n 's/.*"token":\([0-9]*\).*/\1/p')
if pinout map "$target" board update "$key" "$token" "claimed by $me"; then
    : # this worker owns the task
fi
```

Exit codes: 0 success; 4 target or map not found; 5 key missing or present
(`add`), token mismatch, or access denied; 2 the map itself failed.

When `pinout map` runs inside one of the application's processes, it
enforces the group's access: a group may read the maps in its `reads` and
write those in its `writes`. `control = { maps = { board = "rw" } }` sets
it explicitly.

A group that must never change a map lists it in `read_only` as well as
in `reads`:

```toml
[process.critic]
reads     = ["board", "facts"]
read_only = ["facts"]
```

Its instances find `PINOUT_READ_ONLY=facts` in their environment, and a
managed group's also get the setting `read_only facts`. A process that
opens those maps with libshr's read-only open (`Map::open_read_only` in
Rust) cannot write them, and `pinout map` refuses to write them from
inside its instances.

### Ending and bounding runs

```toml
[app]
finish = { groups = ["worker"], when = "all-exited" }   # shut down when these are done

[process.worker]
restart       = "never"
max_runtime   = "30m"    # stop an agent that runs too long; counts as a failure
max_instances = 8        # a limit for `scale` and `start worker <n>`
```

The application exits 0 if every listed slot exited cleanly, or 2 if any
failed.

### Fan-out

To give several readers each a copy of every item, fan a queue out:

```toml
[fanout.events]
from     = "events_q"
to       = ["ev_audit", "ev_live"]
blocking = ["ev_audit"]       # must not miss one: the fan-out waits for room
```

Outputs not in `blocking` drop items when they are full, and count the
drops. `status` shows the counts.

### Agents that speak MCP

`pinout mcp <app>` is an MCP server, on standard input and output, with
tools for the application's maps: `map_get`, `map_scan`, `map_add`,
`map_put`, `map_update` and `map_delete`. It also has tools for the
application itself: `status`, `describe`, `object_metrics`,
`output_tail`, which listens to some instances' output for a few seconds,
and `control`, which sends a command such as `restart worker#2`. An agent that can use MCP
servers starts it as one, for example in an `.mcp.json`:

```json
{ "mcpServers": { "board": { "command": "pinout", "args": ["mcp", "board_r1"] } } }
```

Started from inside the application, by one of its instances, the server
offers only what that group may do with `pinout map`: a group that only
`reads = ["board"]` gets `map_get` and `map_scan` on `board`, and nothing
else. From an operator's shell every map and tool is offered.

The application tools follow the group's `control.allow` the same way. An
agent group with

```toml
control = { allow = ["status", "describe", "tap-output", "untap-output", "restart"], approve = true }
```

gets `status`, `object_metrics`, `describe`, `output_tail` and
`control`, and `control` may only send those commands. Its commands go through its own control queue,
so pinout checks them as for any of its processes. With `approve`, a
restart waits for you, though looking (status, describe, output) does not: `control` answers after 10 s that the command is
waiting for approval, and `pinout ctl <app> approve <id>` runs it (the
id is in `pinout ctl <app> status`, under `held`). A group without
`control.allow` gets only the map tools.

The tools give tokens as `pinout map` does: read an entry with `map_get`,
change it with `map_update` and the token, and on a token mismatch read it
again. A failed call says why, with the current token where there is one,
so the agent can retry.

### Isolation: what pinout does not protect

Every process runs as pinout's user, and can open every object in
`/dev/shm` that this user can. The access rules of `pinout map`,
`control.allow` and `control.maps` guard against mistakes, such as an
agent writing the wrong map. They are not a security boundary: a process
can unset the environment variables they rely on, or open the map with
libshr directly. **Agents that run generated code need a sandbox of their
own**, such as a container, a separate user, or a VM.

## 12. Running in production

### One copy at a time

To make sure only one copy of an application runs, give it a lock:

```toml
[app.lock]
dir = "/run/lock"     # must exist; on NFS, it covers every host that mounts it
```

A second `pinout run` then exits 3 with
`the lock /run/lock/quotes.lock is held by pid 48121 on web1`. If the
holder was killed, the next start on the same host notices that the pid
is gone, removes the lock with a warning, and runs. A lock held from
another host is never removed automatically: if that machine is gone,
delete the file by hand. The lock file is named after the application id
unless `name` is given ([CONFIG.md](CONFIG.md#applock)).

### Logging

```toml
[app.logging]
output = "journald"     # console (default), file, syslog, journald, null
level  = "info"
format = "text"         # or json
# for file output: path, max_size = "10MiB", keep = 3
```

Process output goes to pinout's log, stdout at `info` and stderr at
`error`, tagged with stage, group, index and pid. Per group,
`output = "null" | "inherit" | "<path>"` sends it elsewhere. A path has a
`/` in it: `"./server.log"`.
`ctl <app> loglevel debug` changes the level while running.

### Health endpoint

```toml
[app.health]
port = 4409
```

`GET /health` answers 200 when running, 503 when starting, stopping or
degraded. `GET /status` and `GET /describe` serve the JSON documents,
by default only on connections to `127.0.0.1`.

### Notifications and event hooks

```toml
[app]
notify = "events_q"            # pinout puts an item on this queue for each event

[[app.on_event]]
events  = ["failed", "degraded"]
command = "page-oncall '${event.group}#${event.index}: ${event.detail}'"
```

In the command, `event` is always the event, so a variable of your own
called `event` cannot be read there.

Events: `started`, `ready`, `exited`, `backoff`, `failed`, `stopped`,
`stage-started`, `stage-stopped`, `app-state`, `degraded`, `recovered`.

### Hooks

```toml
[app.hooks]
at_start = [{ command = "prepare-dirs", required = true }]   # before objects exist
at_ready = ["register-lb ${pinout.host}"]                    # once running
at_exit  = ["deregister-lb ${pinout.host}"]                  # before objects are destroyed
```

### systemd

`examples/systemd/` has two units. `app.service` runs one application.
`app@.service` is a template unit for several instances of one
application, `systemctl enable --now quotes@eu1 quotes@us2`, which passes
the instance name as the variable `region`. pinout supports
`Type=notify`: it reports `READY=1` once running, its state in `STATUS=`,
and pings the watchdog. Each unit explains its directives in comments.

Without systemd, `pinout run --daemon` detaches, and `[app].pid_file`
records its pid.

### After a crash

If pinout itself is killed (`kill -9`, the OOM killer), its processes and
objects are left behind. `list` shows the instance as `dead`, and `clean`
removes what it left:

```sh
pinout clean quotes
```

```
quotes:48121: stopped processes: 48130 48131 48132 48133 48134 48135
quotes:48121: removed registry_48121
quotes:48121: removed ticks_q_48121
quotes:48121: removed replies_q_48121
quotes:48121: removed requests_q_48121
quotes:48121: removed pinout_ctl_quotes_48121
quotes:48121: removed pinout_ctl_quotes_48121.manifest
```

pinout keeps a manifest of everything it creates, so `clean` removes
exactly that. It finds processes by the `PINOUT_INSTANCE` variable, so a
pid that has since been reused is left alone. `pinout run --clean-stale`
cleans up after dead instances of the same application before it starts;
the systemd units use it.

## 13. Troubleshooting

**`run` exits 3: an object already exists.** An exported object with a
fixed name is still there from an earlier run. Run `pinout list` and
`pinout clean`, or give the object `persist = true` if it is meant to
outlive the application.

**Startup aborts with "exited during startup".** An instance exited, or
failed its ready-check, before the application was running. The log line
before it shows the process's own error output. Fix it, or, if the
process is meant to exit, see "During startup, any failure aborts" (§7).

**A group keeps restarting, then fails.** Look at `last_exit` and
`restarts` in `status`. Remember that under `restart = "always"` a clean
exit counts too. A program that runs to completion wants `on-failure` or
`never`.

**A template renders wrong.** `pinout check --show` prints every
instance's command line, environment and settings as they will be.
`--run-shell` includes the values of shell variables.

**`ctl` says "the application is still starting".** Only `shutdown`,
`abort`, `status`, `describe` and `loglevel` are accepted until every
stage is ready.

**`tap` is refused.** Every writer of the queue must be managed, must
declare the queue in `writes`, and must get its name from a setting. An
ordered tap also needs every writer to support `hold`. The reply says
which condition failed.

**`/dev/shm` is full.** pinout warns at startup when less than 256 MiB is
free (`[app].shm_warn_free`). Queues with `max_depth = 0` and maps with
`max_size = 0` have no limit.
