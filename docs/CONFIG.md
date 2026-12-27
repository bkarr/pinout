# pinout configuration reference

A config is one TOML file. A key that is not listed here is an error.

- Every string is a template: `${name}` is replaced by the value of a variable.
- `int*` is an integer, or a string template that resolves to one.
- `dur*` is a duration: integer seconds, or a string with a unit (`ms`, `s`, `m`, `h`).
- `size*` is a size: integer bytes, or a string with a unit (`KiB`, `MiB`, `GiB`).
- A signal name is written with or without `SIG`: `"SIGTERM"` or `"TERM"`.
- A control command is one of: shutdown, abort, stop, start, restart, scale, reload, status, describe, loglevel, set, tap, untap, tap-output, untap-output, snapshot, approve, deny.
- An event name is one of: started, ready, exited, backoff, failed, stopped, stage-started, stage-stopped, app-state, degraded, recovered.

## Contents

- [Top level](#top-level)
- [Variable definitions](#variable-definitions)
- [`[app]`](#app)
- [`[app.finish]`](#appfinish)
- [`[app.logging]`](#applogging)
- [`[app.health]`](#apphealth)
- [`[app.limits]` and `[process.<name>.limits]`](#applimits-and-processnamelimits)
- [`[app.hooks]`](#apphooks)
- [Hook (table form)](#hook-table-form)
- [`[app.supervise]` and `[process.<name>.supervise]`](#appsupervise-and-processnamesupervise)
- [`[app.control]`](#appcontrol)
- [`[app.lock]`](#applock)
- [`[[app.on_event]]`](#appon_event)
- [`[objects.<name>]`, kind `queue`](#objectsname-kind-queue)
- [`[objects.<name>]`, kind `map`](#objectsname-kind-map)
- [`[[stage]]`](#stage)
- [`[process.<name>]`](#processname)
- [`critical` (table form)](#critical-table-form)
- [`[process.<name>.control]`](#processnamecontrol)
- [`[process.<name>.pre_check]`](#processnamepre_check)
- [`[process.<name>.ready]`](#processnameready)
- [`[process.<name>.restart_seq]`](#processnamerestart_seq)
- [`[process.<name>.liveness]`](#processnameliveness)
- [Action: add an item to a queue](#action-add-an-item-to-a-queue)
- [Action: put an entry in a map](#action-put-an-entry-in-a-map)
- [Stop action: add an item to a queue](#stop-action-add-an-item-to-a-queue)
- [Stop action: put an entry in a map](#stop-action-put-an-entry-in-a-map)
- [Stop action: remove an entry from a map](#stop-action-remove-an-entry-from-a-map)
- [Step: `action = "shell"`](#step-action--shell)
- [Step: `action = "queue"`](#step-action--queue)
- [Step: `action = "signal"`](#step-action--signal)
- [Step: `action = "terminate"`, `"kill"` or `"request"`](#step-action--terminate-kill-or-request)
- [`[job.<name>]`](#jobname)
- [`[watch.<name>]`](#watchname)
- [`[fanout.<name>]`](#fanoutname)
- [Variable: `shell`](#variable-shell)
- [Variable: `counter`](#variable-counter)
- [Variable: `cycle`](#variable-cycle)
- [Variable: `map`](#variable-map)
- [Variable: `expr`](#variable-expr)
- [Variable: `file`](#variable-file)
- [Variable: `literal`](#variable-literal)
- [`counter` (the table)](#counter-the-table)

## Top level

The top level of a config file.

| Key | Type | Default | Description |
|---|---|---|---|
| `format` | `1` | `1` | Version of the config format. Optional, but recommended. (X-3) |
| `app` | table: `[app]` | required | Identity and application-wide settings. |
| `vars` | table of variable definitions | `{}` | Global variables. (NS-1) |
| `objects` | tables by name: `[objects.<name>]`, kind `queue` \| `[objects.<name>]`, kind `map` | `{}` | Shared objects, by logical name. The name is also a global variable. (SO-1, NS-5) |
| `stage` | [table: `[[stage]]`] | — | The stages, in start order. A config needs at least one. (ST-1) |
| `process` | tables by name: `[process.<name>]` | `{}` | Process groups, by name. (P-1) |
| `job` | tables by name: `[job.<name>]` | `{}` | Scheduled jobs, by name. |
| `watch` | tables by name: `[watch.<name>]` | `{}` | Change watches, by name. |
| `fanout` | tables by name: `[fanout.<name>]` | `{}` | Queue fan-outs, by name. |

```toml
format = 1

[app]
id = "quotes"

[vars]
port = 8080

[objects.requests]
kind = "queue"

[[stage]]
name = "main"
groups = ["web"]

[process.web]
instances = 2
working_dir = "/srv/quotes"
exec = "/srv/quotes/bin/web"
args = "--port ${port} --queue ${requests}"
writes = ["requests"]
```

## Variable definitions

An entry of a `vars` table is a literal (any TOML value; strings in it are templates), or a table with exactly one of the kind keys below. A table with none of them is a table literal.

Kind keys: `shell`, `counter`, `cycle`, `map`, `expr`, `file`, `literal`.

## `[app]`

Identity and application-wide settings.

| Key | Type | Default | Description |
|---|---|---|---|
| `id` | string | required | The application id: `[a-z0-9_-]+` after substitution. May use global variables. (CFG-4a) |
| `title` | string | — | A title, for people. |
| `description` | string | — | A description, for people. |
| `variable_files` | [string] | `[]` | Variable files, loaded in order. A path may use variables from the files before it and from the command line. (CFG-7) |
| `shell` | string | `"/bin/sh"` | The shell for every shell command: shell variables, checks, steps, hooks, jobs. |
| `notify` | string | — | Logical name of the notification queue. (O-7) |
| `pid_file` | string | — | Written after daemonizing, removed at exit. (H-7b) |
| `shm_warn_free` | size* | `"256MiB"` | Warn at startup below this free space in `/dev/shm`. (SO-7a) |
| `finish` | table: `[app.finish]` | — | Shut down when the named groups have finished. (BB-5) |
| `logging` | table: `[app.logging]` | — | pinout's own log. |
| `health` | table: `[app.health]` | — | The HTTP health endpoint. |
| `limits` | table: `[app.limits]` and `[process.<name>.limits]` | — | pinout's own resource limits. |
| `env` | table of strings | `{}` | Environment variables for pinout and every child. |
| `hooks` | table: `[app.hooks]` | — | Commands run at points of the application's life. |
| `supervise` | table: `[app.supervise]` and `[process.<name>.supervise]` | — | Supervision defaults for every group. |
| `control` | table: `[app.control]` | — | Control queue depth and parallelism. |
| `lock` | table: `[app.lock]` | — | Singleton lock. |
| `on_event` | [table: `[[app.on_event]]`] | `[]` | Event hooks. |

```toml
[app]
id = "quotes"
title = "Quotes"
description = "Serves price quotes."
shell = "/bin/bash"
pid_file = "/run/quotes.pid"
shm_warn_free = "1GiB"
env = { TZ = "UTC" }
```

## `[app.finish]`

Shuts the application down when a set of groups has finished.

| Key | Type | Default | Description |
|---|---|---|---|
| `groups` | [string] | required | The groups to wait for. None may have `restart = "always"`. (BB-5) |
| `when` | `"all-exited"` | `"all-exited"` | The condition. |

```toml
[app.finish]
groups = ["crawler"]

[[stage]]
name = "crawl"
groups = ["crawler"]

[process.crawler]
instances = 4
working_dir = "/srv/crawl"
exec = "/srv/crawl/bin/crawl"
restart = "on-failure"
```

## `[app.logging]`

Where and how pinout writes its log.

| Key | Type | Default | Description |
|---|---|---|---|
| `level` | `"debug"` \| `"info"` \| `"warning"` \| `"error"` \| `"critical"` | `"info"` | The lowest level written. |
| `output` | `"console"` \| `"file"` \| `"syslog"` \| `"journald"` \| `"null"` | `"console"` | Where the log goes. |
| `path` | string | — | The log file. Required when `output = "file"`. |
| `max_size` | size* | `"10MiB"` | File output: size at which the file is rotated. |
| `keep` | int* | `3` | File output: rotated files kept. Range: 0 to 1000. |
| `facility` | string | `"local0"` | Syslog output: the facility. |
| `ident` | string | — | Syslog and journald output: the identifier. |
| `format` | `"text"` \| `"json"` | `"text"` | The line format. |

```toml
[app.logging]
level = "info"
output = "file"
path = "/var/log/quotes/pinout.log"
max_size = "50MiB"
keep = 5
format = "json"
```

## `[app.health]`

The HTTP health endpoint.

| Key | Type | Default | Description |
|---|---|---|---|
| `address` | string | `"0.0.0.0"` | Address `/health` is served on. |
| `port` | int* | `0` | Port to listen on; 0 turns the endpoint off. Range: 0 to 65535. |
| `detail_address` | string | `"127.0.0.1"` | Address `/status` and `/describe` are served on. |
| `degraded_status` | int* | `503` | HTTP status of `/health` while the application is degraded. Range: 100 to 599. |

```toml
[app.health]
port = 8081
detail_address = "127.0.0.1"
degraded_status = 200
```

## `[app.limits]` and `[process.<name>.limits]`

Resource limits. Each is a size, or `"unlimited"`.

| Key | Type | Default | Description |
|---|---|---|---|
| `core` | size* \| `"unlimited"` | — | Core file size. (P-12) |
| `stack` | size* \| `"unlimited"` | — | Stack size. (P-12) |
| `nofile` | size* \| `"unlimited"` | — | Number of open files. (P-12) |

```toml
[app.limits]
nofile = 65536
core = "unlimited"

[process.web.limits]
stack = "16MiB"
```

## `[app.hooks]`

Commands run at points of the application's life. Each entry is a shell command, or a table.

| Key | Type | Default | Description |
|---|---|---|---|
| `at_start` | [string \| table: Hook (table form)] | `[]` | Run before the first stage starts. |
| `at_ready` | [string \| table: Hook (table form)] | `[]` | Run when the application is ready. |
| `at_exit` | [string \| table: Hook (table form)] | `[]` | Run after the last stage has stopped. |

```toml
[app.hooks]
at_start = ["mkdir -p /run/quotes"]
at_ready = ["logger quotes is up"]
at_exit = ["rm -rf /run/quotes"]
```

## Hook (table form)

One entry of `[app.hooks]`, when more than the command is given.

| Key | Type | Default | Description |
|---|---|---|---|
| `command` | string | required | The shell command. |
| `required` | bool | `false` | If true, a failure of the hook is a failure of the application. |
| `timeout` | dur* | `"60s"` | Time allowed. |

```toml
[app.hooks]
at_start = [
  { command = "/srv/quotes/bin/migrate", required = true, timeout = "5m" },
]
```

## `[app.supervise]` and `[process.<name>.supervise]`

Restart backoff and give-up. A group's table overrides the application's, key by key.

| Key | Type | Default | Description |
|---|---|---|---|
| `backoff_initial` | dur* | `"1s"` | First restart delay. (S-4) |
| `backoff_max` | dur* | `"60s"` | Longest restart delay. (S-4) |
| `backoff_reset` | dur* | `"5m"` | Time running after which the delay starts over. (S-4) |
| `give_up_after` | int* | `5` | Failures within the window after which the instance is failed; 0 = never. Range: 0 to 1000000. (S-4a) |
| `give_up_window` | dur* | `"5m"` | The window for `give_up_after`. (S-4a) |
| `grace_min` | dur* | `"5s"` | Least time a stop sequence is given. (P-10) |

```toml
[app.supervise]
backoff_initial = "500ms"
backoff_max = "30s"
give_up_after = 10

# The web servers never give up.
[process.web.supervise]
give_up_after = 0
```

## `[app.control]`

The control queue and the pace of control work.

| Key | Type | Default | Description |
|---|---|---|---|
| `depth` | int* | `1024` | Control queue depth. Range: 1 to 1048576. (SO-3b) |
| `parallel` | int* | `64` | Instances started or stopped at once. Range: 1 to 65535. (ST-4) |
| `stage_stop_timeout` | dur* | `"10m"` | Ceiling for one stage's shutdown. |
| `sample_interval` | dur* | `"10s"` | Object metric sampling interval. (I-3) |

```toml
[app.control]
depth = 4096
parallel = 16
stage_stop_timeout = "2m"
```

## `[app.lock]`

A lock that keeps a second copy of the application from starting, on this host or, with the directory on a shared filesystem such as NFS, on any host. A second copy exits 3 (conflict). A lock left by a pinout of this host that is no longer running is removed, with a warning.

| Key | Type | Default | Description |
|---|---|---|---|
| `dir` | string | required | Directory of the lock file. It must exist. pinout also leaves `<name>.lock.break` in it. (H-1) |
| `name` | string | the application id | Name of the lock file, without `.lock`. (H-1) |

```toml
[app.lock]
dir = "/run/lock"
name = "quotes"
```

## `[[app.on_event]]`

A command run when one of the listed events happens.

| Key | Type | Default | Description |
|---|---|---|---|
| `events` | [event name] | required | The events. |
| `command` | string | required | The shell command. |
| `timeout` | dur* | `"30s"` | Time allowed. |

```toml
[[app.on_event]]
events = ["failed", "degraded"]
command = "/srv/quotes/bin/page-oncall"
timeout = "10s"
```

## `[objects.<name>]`, kind `queue`

A shared queue. `<name>` is the logical name, which is also a global variable.

| Key | Type | Default | Description |
|---|---|---|---|
| `kind` | `"queue"` | `"queue"` | The kind of object. |
| `ownership` | `"owned"` \| `"exported"` \| `"imported"` | `"owned"` | Who creates and destroys the object. (SO-2) |
| `name` | string | owned: "<name>_${pinout.pid}"; exported: "<name>"; imported: required | Physical name template. (SO-2a) |
| `persist` | bool | `false` | Exported objects only: leave the object in place at exit. (SO-2b) |
| `max_depth` | int* | `0` | Maximum depth; 0 = unlimited. Range: 0 to 4294967295. (SO-6) |
| `discard` | bool | `false` | Drop, instead of delivering, front items that exceeded `time_limit` or that the `target_delay` algorithm selected. Not a drop-when-full switch. (SO-6a) |
| `limit_lifo` | bool | `false` | Adaptive LIFO. (SO-6a) |
| `target_delay` | dur* | — | Delay target. (SO-6a) |
| `time_limit` | dur* | — | Item age at which a time-limit event fires. (SO-6a) |
| `level` | int* | — | Depth at which a level event fires. Range: 0 to 4294967295. (SO-6a) |

```toml
[objects.requests]
kind = "queue"
max_depth = 10000
level = 8000
target_delay = "200ms"
discard = true
```

## `[objects.<name>]`, kind `map`

A shared map. `<name>` is the logical name, which is also a global variable.

| Key | Type | Default | Description |
|---|---|---|---|
| `kind` | `"map"` | required | The kind of object. |
| `ownership` | `"owned"` \| `"exported"` \| `"imported"` | `"owned"` | Who creates and destroys the object. (SO-2) |
| `name` | string | owned: "<name>_${pinout.pid}"; exported: "<name>"; imported: required | Physical name template. (SO-2a) |
| `persist` | bool | `false` | Exported objects only: leave the object in place at exit. (SO-2b) |
| `max_size` | size* | `0` | Maximum size; 0 = unlimited. (SO-6b) |
| `seed` | table | — | Entries written at creation. A value is any TOML value, or `{ base64 = "…", type = "…" }` for raw bytes. (BB-1) |
| `seed_file` | string | — | A file of entries written at creation. (BB-1) |
| `snapshot` | string | — | Path template the map is written to at shutdown. (BB-2) |
| `when_full` | `"evict"` \| `"fail"` | `"evict"` | What a write to a full map does. (BB-8) |

```toml
[objects.prices]
kind = "map"
ownership = "exported"
name = "quotes_prices"
max_size = "64MiB"
seed = { eur_usd = 1.08, market = "open" }
snapshot = "/var/lib/quotes/prices.json"
when_full = "fail"
```

## `[[stage]]`

One stage. Stages start in file order and stop in reverse. Every group but a tool group is in exactly one stage.

| Key | Type | Default | Description |
|---|---|---|---|
| `name` | string | required | The stage's name, unique among stages. (CFG-5) |
| `groups` | [string] | required | The groups of the stage, each a `[process.<name>]`. (ST-1) |
| `vars` | table of variable definitions | `{}` | Stage variables. (NS-1b) |

```toml
[[stage]]
name = "storage"
groups = ["db"]
vars = { data_dir = "/var/lib/quotes" }

[process.db]
instances = 1
working_dir = "${data_dir}"
exec = "/usr/bin/quotes-db"
```

## `[process.<name>]`

A process group: a number of instances of one program.

| Key | Type | Default | Description |
|---|---|---|---|
| `instances` | int* | required; in a tool group: 0 | Number of instances at startup. Range: 0 to 65535. (P-1, P-1b, I-5) |
| `working_dir` | string | required | Working directory (`~` is expanded). (P-1) |
| `exec` | string | required | The program. (P-1, P-2) |
| `args` | string | `""` | Its arguments. (P-1) |
| `prefix` | string | `""` | Words put before the program. (P-1) |
| `shell` | bool | `false` | Run the command line through the shell. (P-1a) |
| `env` | table of strings | `{}` | Environment variables. (P-11) |
| `inherit_env` | `"all"` \| `"none"` \| [string] | `"all"` | What of pinout's environment the instances get: all, none, or the listed variables. (P-11a) |
| `allow_secret_args` | bool | `false` | Allow secret variables on the command line. (P-11f) |
| `nice` | int* | — | Scheduling priority. Range: -20 to 19. (P-12) |
| `limits` | table: `[app.limits]` and `[process.<name>.limits]` | — | Resource limits. (P-12) |
| `stdin` | `"pipe"` \| `"null"` | `"pipe"` | What standard input is connected to. (P-13) |
| `signal_group` | bool | `true` | Signal the instance's process group, not only the process. (P-14) |
| `death_signal` | signal name | — | Signal the kernel sends each instance if pinout dies. (P-15) |
| `restart` | `"always"` \| `"on-failure"` \| `"never"` | `"always"` | When an exited instance is restarted. (S-2) |
| `critical` | bool \| table: `critical` (table form) | `false` | Whether the application fails when the group does. (S-5, S-5a) |
| `max_instances` | int* | — | Ceiling for scale and start requests. Range: 0 to 65535. (S-9a, BB-6) |
| `max_runtime` | dur* | — | Time after launch at which an instance is stopped, as a failed exit. (BB-4) |
| `read_only` | [string] | `[]` | Maps the group may only read; each must also be in `reads`, and not in `writes` or `rw` in `control.maps`. The instances are told in `PINOUT_READ_ONLY` (`facts,plan`), and a managed group's also in the setting `read_only`, so that they open the maps read-only. `pinout map` run by an instance refuses to write them. (BB-11) |
| `stop` | [Step: `action = "shell"` \| Step: `action = "queue"` \| Step: `action = "signal"` \| Step: `action = "terminate"`, `"kill"` or `"request"`] | `[{action="terminate"},{action="kill",wait=10}]` | The stop sequence. (P-8, P-8b) |
| `settle` | dur* | `"1s"` | A group with no ready check is ready once an instance has stayed running this long. (P-6c) |
| `stdout_level` | `"debug"` \| `"info"` \| `"warning"` \| `"error"` \| `"critical"` | `"info"` | Log level of lines from standard output. (O-2) |
| `stderr_level` | `"debug"` \| `"info"` \| `"warning"` \| `"error"` \| `"critical"` | `"error"` | Log level of lines from standard error. (O-2a) |
| `output` | string | `"log"` | Where output goes: `"log"`, `"null"`, `"inherit"`, or a path template. A path has a `/` in it: `"./web.log"`. (O-3) |
| `reads` | [string] | `[]` | Objects the group reads. (I-2) |
| `writes` | [string] | `[]` | Objects the group writes. (I-2) |
| `tool` | bool | `false` | A tool group: in no stage, started on request. (I-5) |
| `control` | table: `[process.<name>.control]` | — | What the group's instances may ask of pinout. (I-6, I-7, BB-9) |
| `managed` | bool | `false` | A managed group. (MP-1) |
| `settings` | table of strings, numbers or booleans | `{}` | Settings sent to managed instances. (MP-3) |
| `vars` | table of variable definitions | `{}` | Group variables. (NS-1) |
| `pre_check` | table: `[process.<name>.pre_check]` | — | A check run before an instance is launched. (P-5) |
| `ready` | table: `[process.<name>.ready]` | — | How an instance is known to be ready. (P-6, MP-5) |
| `on_ready` | [Action: add an item to a queue \| Action: put an entry in a map] | `[]` | Actions done when an instance is ready. (P-7, P-7a, P-7d) |
| `on_stop` | [Stop action: add an item to a queue \| Stop action: put an entry in a map \| Stop action: remove an entry from a map] | `[]` | Actions done when an instance has stopped. (P-7b) |
| `restart_seq` | table: `[process.<name>.restart_seq]` | — | How a rolling restart proceeds. (P-9) |
| `supervise` | table: `[app.supervise]` and `[process.<name>.supervise]` | — | Overrides of `[app.supervise]`. |
| `liveness` | table: `[process.<name>.liveness]` | — | Managed groups only: liveness probing. (MP-8) |

```toml
[process.web]
instances = 4
working_dir = "/srv/quotes"
exec = "/srv/quotes/bin/web"
args = "--port ${port}"
env = { RUST_LOG = "info" }
restart = "on-failure"
max_instances = 16
stderr_level = "warning"
vars = { port = { counter = { start = 8000 } } }
```

## `critical` (table form)

A group that is critical only below a number of ready instances.

| Key | Type | Default | Description |
|---|---|---|---|
| `min_ready` | int* | required | The application fails when fewer instances are ready. Range: 0 to 65535. (S-5a) |

```toml
# The application fails if fewer than two web servers are ready.
[process.web]
critical = { min_ready = 2 }
```

## `[process.<name>.control]`

What the group's instances may ask of pinout.

| Key | Type | Default | Description |
|---|---|---|---|
| `allow` | [control command] | `[]` | Control commands the group may send, on a control queue of its own. (I-6) |
| `approve` | bool | `false` | Hold the commands that `allow` admits, except `status`, `describe`, `tap-output` and `untap-output`, until an operator runs `pinout ctl <target> approve <id>` or `deny <id>`. Held commands are logged with their id and listed by `pinout status`. (I-7) |
| `maps` | table of `"r"` \| `"rw"` | `{}` | Maps the instances may reach through control, by logical name: read, or read and write. (BB-9) |

```toml
[objects.prices]
kind = "map"

[process.web.control]
allow = ["scale", "status"]
maps = { prices = "r" }
```

## `[process.<name>.pre_check]`

A shell check run before an instance is launched.

| Key | Type | Default | Description |
|---|---|---|---|
| `command` | string | required | The shell command. (P-5) |
| `expect_exit` | int* | `0` | The exit status that passes. Range: 0 to 255. |
| `retries` | int* | `0` | Extra attempts. Range: 0 to 1000000. (P-5b) |
| `interval` | dur* | `"2s"` | Time between attempts. |
| `timeout` | dur* | `"30s"` | Time allowed per attempt. |

```toml
[process.web.pre_check]
command = "pg_isready -h db"
retries = 10
interval = "1s"
```

## `[process.<name>.ready]`

How an instance is known to be ready: a shell check, a built-in check (a TCP port, a file, an output line), or on a managed group a `ready` message. A check has one of `command`, `tcp`, `file` and `line`; one is required unless `notify = true`.

| Key | Type | Default | Description |
|---|---|---|---|
| `command` | string | — | The shell ready-check. (P-6) |
| `tcp` | string | — | Ready when a TCP connection to this address succeeds: `port` (on 127.0.0.1) or `host:port`, an IPv6 host in brackets. (P-6d) |
| `file` | string | — | Ready when this path exists; relative to the group's `working_dir`. (P-6d) |
| `line` | string | — | Ready when a line of the instance's output (stdout or stderr) matches this regular expression, within `timeout`. The lines written before the check starts count, up to 1000. Needs `output` to be `log` or a file. (P-6d) |
| `expect_exit` | int* | `0` | The exit status that passes (`command`). Range: 0 to 255. |
| `retries` | int* | `20` | Extra attempts (`command`, `tcp`, `file`). Range: 0 to 1000000. |
| `interval` | dur* | `"5s"` | Time between attempts. |
| `timeout` | dur* | `"30s"` | Time allowed per attempt; for `line`, the whole wait. (P-6b) |
| `notify` | bool | `false` | Managed groups only: wait for the instance's `ready` message. (MP-5) |
| `notify_timeout` | dur* | `"60s"` | Time allowed for the `ready` message. (MP-5) |

```toml
[process.web.ready]
command = "curl -fsS http://localhost:8080/health"
retries = 30
interval = "1s"
timeout = "2s"
```

## `[process.<name>.restart_seq]`

How a rolling restart proceeds.

| Key | Type | Default | Description |
|---|---|---|---|
| `steps` | [Step: `action = "shell"` \| Step: `action = "queue"` \| Step: `action = "signal"` \| Step: `action = "terminate"`, `"kill"` or `"request"`] | the `stop` sequence | The steps that stop an instance. (P-9) |
| `batch` | int* | all instances | Instances restarted at once. Range: 1 to 65535. (P-9a, P-9b) |

```toml
[process.web.restart_seq]
batch = 1
steps = [
  { action = "signal", signal = "HUP" },
  { action = "terminate", wait = "30s" },
  { action = "kill", wait = "5s" },
]
```

## `[process.<name>.liveness]`

Managed groups only: liveness probing.

| Key | Type | Default | Description |
|---|---|---|---|
| `interval` | dur* | `"10s"` | Time between probes. (MP-8) |
| `timeout` | dur* | `"5s"` | Time allowed for the answer. (MP-8) |

```toml
[process.web]
managed = true

[process.web.liveness]
interval = "5s"
timeout = "2s"
```

## Action: add an item to a queue

An entry of `on_ready`.

| Key | Type | Default | Description |
|---|---|---|---|
| `queue` | string | required | Physical queue name template. (P-7) |
| `fields` | [string] | required | The fields of the item. (P-7) |
| `required` | bool | `false` | If true, a failure of the action is a failed start of the instance. (P-7d) |

```toml
[objects.registry]
kind = "queue"

[[process.web.on_ready]]
queue = "${registry}"
fields = ["up", "${pinout.group}", "${pinout.instance}"]
```

## Action: put an entry in a map

An entry of `on_ready`.

| Key | Type | Default | Description |
|---|---|---|---|
| `map` | string | required | Physical map name template. (P-7a) |
| `key` | string | required | The key. (P-7a) |
| `value` | string | required | The value. (P-7a) |
| `required` | bool | `false` | If true, a failure of the action is a failed start of the instance. (P-7d) |

```toml
[objects.members]
kind = "map"

[[process.web.on_ready]]
map = "${members}"
key = "web-${pinout.instance}"
value = "${pinout.instance_pid}"
required = true
```

## Stop action: add an item to a queue

An entry of `on_stop`. A failure is logged and never fails the stop.

| Key | Type | Default | Description |
|---|---|---|---|
| `queue` | string | required | Physical queue name template. (P-7b) |
| `fields` | [string] | required | The fields of the item. (P-7b) |

```toml
[objects.registry]
kind = "queue"

[[process.web.on_stop]]
queue = "${registry}"
fields = ["down", "${pinout.group}", "${pinout.instance}"]
```

## Stop action: put an entry in a map

An entry of `on_stop`. A failure is logged and never fails the stop.

| Key | Type | Default | Description |
|---|---|---|---|
| `map` | string | required | Physical map name template. (P-7b) |
| `key` | string | required | The key. (P-7b) |
| `value` | string | required | The value. (P-7b) |

```toml
[objects.members]
kind = "map"

[[process.web.on_stop]]
map = "${members}"
key = "web-${pinout.instance}"
value = "down"
```

## Stop action: remove an entry from a map

An entry of `on_stop`. A failure is logged and never fails the stop.

| Key | Type | Default | Description |
|---|---|---|---|
| `map` | string | required | Physical map name template. (P-7b) |
| `remove` | string | required | The key to remove. (P-7b) |

```toml
[objects.members]
kind = "map"

[[process.web.on_stop]]
map = "${members}"
remove = "web-${pinout.instance}"
```

## Step: `action = "shell"`

Runs a shell command.

| Key | Type | Default | Description |
|---|---|---|---|
| `action` | `"shell"` | required | What the step does. (P-8) |
| `command` | string | required | The shell command. |
| `timeout` | dur* | `"60s"` | Time allowed. (P-8d) |
| `wait` | dur* | — | Time to wait for exit before the step runs. (P-8a) |

```toml
[[process.web.stop]]
action = "shell"
command = "curl -fsS -X POST http://localhost:8080/drain"
timeout = "20s"

[[process.web.stop]]
action = "terminate"
wait = "30s"
```

## Step: `action = "queue"`

Adds `command` as one item to `queue`.

| Key | Type | Default | Description |
|---|---|---|---|
| `action` | `"queue"` | required | What the step does. (P-8) |
| `queue` | string | required | Physical queue name template. |
| `command` | string | required | The item. |
| `wait` | dur* | — | Time to wait for exit before the step runs. (P-8a) |

```toml
[objects.commands]
kind = "queue"

[[process.web.stop]]
action = "queue"
queue = "${commands}"
command = "drain"

[[process.web.stop]]
action = "kill"
wait = "20s"
```

## Step: `action = "signal"`

Sends the named signal.

| Key | Type | Default | Description |
|---|---|---|---|
| `action` | `"signal"` | required | What the step does. (P-8) |
| `signal` | signal name | required | The signal. |
| `wait` | dur* | — | Time to wait for exit before the step runs. (P-8a) |

```toml
[[process.web.stop]]
action = "signal"
signal = "QUIT"

[[process.web.stop]]
action = "kill"
wait = "10s"
```

## Step: `action = "terminate"`, `"kill"` or `"request"`

Sends SIGTERM, sends SIGKILL, or (managed groups only) sends `stop` on the channel.

| Key | Type | Default | Description |
|---|---|---|---|
| `action` | `"terminate"` \| `"kill"` \| `"request"` | required | What the step does. (P-8, MP-7) |
| `wait` | dur* | — | Time to wait for exit before the step runs. (P-8a) |

```toml
[process.web]
managed = true
stop = [
  { action = "request" },
  { action = "terminate", wait = "20s" },
  { action = "kill", wait = "5s" },
]
```

## `[job.<name>]`

A shell command run every `interval`, or at the times of `schedule`; a job has one of the two. Runs begin once the application is running and end when it shuts down; a run that would start while the last is still going is skipped.

| Key | Type | Default | Description |
|---|---|---|---|
| `interval` | dur* | — | Time between runs. |
| `schedule` | string | — | A calendar schedule in place of `interval`, in the host's local time: five cron fields, `minute hour day-of-month month day-of-week` (`"30 2 * * *"` is 02:30 every day), or `@hourly`, `@daily`, `@weekly`, `@monthly`, `@yearly`. A time that summer time skips runs at the change; one it repeats runs once. (H-5c) |
| `working_dir` | string | required | Working directory. |
| `command` | string | required | The shell command. |
| `timeout` | dur* | `"60s"` | Time allowed. |

```toml
[job.compact]
schedule = "30 2 * * *"      # 02:30 every day, local time
working_dir = "/srv/quotes"
command = "bin/compact --older-than 7d"
timeout = "30m"

[job.push_metrics]
interval = "1m"
working_dir = "/srv/quotes"
command = "bin/push-metrics"
```

## `[watch.<name>]`

Does something when a file or directory changes.

| Key | Type | Default | Description |
|---|---|---|---|
| `path` | string | required | What to watch. |
| `action` | string | required | What to do: `shutdown`, `restart <selector>` or `reload [<group>]`. |
| `settle` | dur* | `"5s"` | Time without changes before the action runs. |
| `poll` | dur* | `"2s"` | Time between looks at the path. |

```toml
[watch.deploy]
path = "/srv/quotes/current"
action = "restart web"
settle = "10s"
```

## `[fanout.<name>]`

Copies every item of one queue to several.

| Key | Type | Default | Description |
|---|---|---|---|
| `from` | string | required | Logical name of the input queue. |
| `to` | [string] | required | Logical names of the output queues. |
| `blocking` | [string] | `[]` | Outputs, among those of `to`, that apply back-pressure: a full one is waited for. |

```toml
[objects.ticks]
kind = "queue"

[objects.ticks_audit]
kind = "queue"

[objects.ticks_live]
kind = "queue"

[fanout.ticks]
from = "ticks"
to = ["ticks_audit", "ticks_live"]
blocking = ["ticks_audit"]
```

## Variable: `shell`

The output of a shell command.

| Key | Type | Default | Description |
|---|---|---|---|
| `shell` | string | required | The shell command. |
| `type` | `"string"` \| `"integer"` \| `"lines"` | `"string"` | How the output is read. |
| `timeout` | dur* | `"30s"` | Time allowed. A literal duration, not a template. |
| `per` | `"instance"` \| `"group"` \| `"stage"` \| `"global"` | — | The level at which the variable is evaluated and pinned. (NS-7c) |
| `secret` | bool | `false` | Keep the value out of logs, status and command lines. (P-11d) |

```toml
[vars]
revision = { shell = "git -C /srv/quotes rev-parse --short HEAD" }
cores = { shell = "nproc", type = "integer" }

[process.web]
env = { REVISION = "${revision}", WORKERS = "${cores}" }
```

## Variable: `counter`

A number that steps at every draw.

| Key | Type | Default | Description |
|---|---|---|---|
| `counter` | table: `counter` (the table) | required | Start and step. |
| `per` | `"instance"` \| `"group"` \| `"stage"` \| `"global"` | — | The level at which the variable is evaluated and pinned. (NS-7c) |
| `secret` | bool | `false` | Keep the value out of logs, status and command lines. (P-11d) |

```toml
[process.web]
args = "--port ${port}"
vars = { port = { counter = { start = 8000 } } }
```

## Variable: `cycle`

The items of a list, in turn.

| Key | Type | Default | Description |
|---|---|---|---|
| `cycle` | [any] \| string | required | The list, or one reference to a list such as `"${hubs}"`. |
| `per` | `"instance"` \| `"group"` \| `"stage"` \| `"global"` | — | The level at which the variable is evaluated and pinned. (NS-7c) |
| `secret` | bool | `false` | Keep the value out of logs, status and command lines. (P-11d) |

```toml
[vars]
hubs = ["hub-a:9000", "hub-b:9000"]

[process.web]
args = "--hub ${hub}"
vars = { hub = { cycle = "${hubs}" } }
```

## Variable: `map`

A lookup of a key in a table of pairs.

| Key | Type | Default | Description |
|---|---|---|---|
| `map` | string | required | The key to look up, a template. |
| `pairs` | table \| string | required | The table, or one reference to a table such as `"${ports}"`. |
| `default` | any | — | The value when the key is not found. |
| `per` | `"instance"` \| `"group"` \| `"stage"` \| `"global"` | — | The level at which the variable is evaluated and pinned. (NS-7c) |
| `secret` | bool | `false` | Keep the value out of logs, status and command lines. (P-11d) |

```toml
[vars]
region = "eu1"
ports = { eu1 = 8100, us2 = 8200 }
base_port = { map = "${region}", pairs = "${ports}", default = 8000 }

[process.web]
args = "--port ${base_port}"
```

## Variable: `expr`

The value of an expression.

| Key | Type | Default | Description |
|---|---|---|---|
| `expr` | string | required | The expression. |
| `per` | `"instance"` \| `"group"` \| `"stage"` \| `"global"` | — | The level at which the variable is evaluated and pinned. (NS-7c) |
| `secret` | bool | `false` | Keep the value out of logs, status and command lines. (P-11d) |

```toml
[vars]
servers = 8
batch = { expr = "max(1, ${servers} / 4)" }

[process.web]
instances = "${servers}"
restart_seq = { batch = "${batch}" }
```

## Variable: `file`

The contents of a file.

| Key | Type | Default | Description |
|---|---|---|---|
| `file` | string | required | Path template. |
| `per` | `"instance"` \| `"group"` \| `"stage"` \| `"global"` | — | The level at which the variable is evaluated and pinned. (NS-7c) |
| `secret` | bool | `false` | Keep the value out of logs, status and command lines. (P-11d) |

```toml
[vars]
db_password = { file = "/run/secrets/db_password", secret = true }

[process.web]
env = { DB_PASSWORD = "${db_password}" }
```

## Variable: `literal`

A literal, written out in full. Needed for a table literal that has the name of a kind among its keys, and to give a literal `per` or `secret`.

| Key | Type | Default | Description |
|---|---|---|---|
| `literal` | any | required | The value. Strings in it are templates. |
| `per` | `"instance"` \| `"group"` \| `"stage"` \| `"global"` | — | The level at which the variable is evaluated and pinned. (NS-7c) |
| `secret` | bool | `false` | Keep the value out of logs, status and command lines. (P-11d) |

```toml
[vars]
# A table whose keys are names of kinds.
sources = { literal = { file = "/etc/quotes/a.csv", shell = "/bin/sh" } }
greeting = { literal = "hello", per = "global" }

[process.web]
args = "--source ${sources.file} --greeting ${greeting}"
```

## `counter` (the table)

Start and step of a counter variable.

| Key | Type | Default | Description |
|---|---|---|---|
| `start` | int* | `0` | The first value. |
| `step` | int* | `1` | Added at every draw; not 0. |

```toml
[process.web]
args = "--port ${port}"
vars = { port = { counter = { start = 9000, step = 2 } } }
```
