# Changelog

Changes to pinout's public interfaces (REQUIREMENTS §4, X-1) are recorded
here from the first usable version on.

## Unreleased

## 0.5.1 (2026-12-29)

This version is built on libshr 0.21.6, which fixes faults in queues. With
one of them, a single call by another program could make pinout use a whole
processor until it was stopped. pinout's own interfaces are those of 0.5.0,
and programs built for 0.4.0 or later still work.

- **libshr 0.21.6 is built in.** The memory layout is still that of 0.21.0,
  so programs built with 0.21.0 or later still work with an application's
  queues and maps. Rebuild programs that use a queue with libshr 0.21.6: they
  get its fixes only then.
- **Fixed** (in libshr): with very unlucky timing, a queue could stop working,
  after which adds or removes never return. Neither of the two causes has been
  seen outside a test. One is gone from queues that this version creates, so
  stop and start running applications. The other is in the programs that use a
  queue, on aarch64 before ARMv8.4 (Graviton2, for example).
- **Fixed** (in libshr): after one `shr_q_prod` on a queue, by any program,
  nothing waited on that queue any more. On its control queue that made pinout
  use a whole processor from then on.
- **Fixed** (in libshr): a queue could for a moment report itself empty while
  it held an item. No item was lost.

## 0.5.0 (2026-12-27)

The public interfaces have been reviewed before 1.0
(docs/INTERFACES-1.0.md), and this version makes the changes that would
break someone afterwards. **Configs, scripts and programs may need these
changes.** libshr is still 0.21.3, and managed processes and programs built
for 0.4.0 or later still work.

- **`output` of a group must be `log`, `null`, `inherit` or a path with a
  `/` in it.** Write `"./server.log"` for `"server.log"`. Before, a misspelt
  word such as `"nul"` silently made a file of that name.
- **`pinout list --json`** prints `{"v": 1, "instances": [...]}` in place of
  the bare list, and `uptime_seconds` is now `uptime_s`. `pinout schema
  list` prints its schema.
- **Status and describe documents**: what pinout measures of a process has
  moved from `metrics` to `resources`: `cpu_ms`, and `rss_bytes` (in bytes)
  in place of `rss_kb`. `metrics` holds only what the process itself
  reports, which pinout's values could overwrite before. The count
  `pinout.managed_dropped` is now the member `messages_dropped`.
- **Taps**: `phase` in the documents is `starting`, `active` or `ending`,
  no longer a step of the protocol. The `of` of an output tap is
  `server#3`, and was `server #3`. The replies to `tap` and `tap-output`
  use the names of the status document: `id` for `tap`, `of` for `object`,
  `queue` for `copy`, and `kind`.
- **`required` in an `on_stop` action** is an error. It never had an
  effect.
- **A group cannot be called `no-overlay`**: `reload no-overlay` removes
  the overlay.

Other changes:

- **Added: `server#2` names one instance**, wherever a selector is allowed.
  Use it in place of `server '#2'`: it needs no quotes, and it is what the
  log prints. Without the quotes, `restart server #2` restarts the whole
  group, because a shell takes `#2` for a comment. The two-word form still
  works, and `status` now shows `server#2` too.
- **Added**: `examples/webquote/` in the repository, a web service in Python
  on pyshr, whose processes are managed and follow the number of CPUs.
- **Added**: the release archive has the schema of `pinout list --json`,
  `schemas/list.schema.json`.
- **Changed**: `pinout map ... --json` has `"v": 1` in the documents of
  `get`, `add`, `put` and `update`.
- **Compatibility from 1.0 on**: REQUIREMENTS §4 now says what is covered,
  what a 1.x release may add, and what is not public. The memory layout of
  libshr's queues and maps is covered: no 1.x release will require
  programs to be rebuilt.

## 0.4.3 (2026-12-26)

This version fixes faults in restarts and reloads that are in 0.4.2 too:
one of them could leave a `restart` in batches, and reloads after it,
waiting without end. pinout's own interfaces are those of 0.4.2, libshr is
still 0.21.3, and programs built for 0.4.0 or later still work.

- **Fixed**: a command that waits for an answer (`ctl`, `status`,
  `describe`, a tool of `pinout mcp`) and is interrupted, with Ctrl-C for
  example, no longer leaves a file `pinout_reply_*` in `/dev/shm`. It still
  ends by the signal.
- **Changed**: `pinout clean <app_id>` also removes such files where the
  command that made them is gone: those of commands that were killed with
  SIGKILL, and those left by earlier versions.
- **Fixed**: a `restart` of a group in batches never ended if instances
  were scaled away before their batch came up, and a later `reload` that
  changed the group then never ended either. Such instances now count as
  failed in the reply.
- **Fixed**: `restart` and `stop` no longer keep an instance that a
  `reload` is removing. It is removed, and the command counts it as failed.

## 0.4.2 (2026-12-25)

This version is built on libshr 0.21.3, which fixes a fault on aarch64 in
programs built from source on some systems. **The published binaries of
pinout never had it.** pinout's own interfaces are those of 0.4.1, and
programs built for 0.4.0 or 0.4.1 still work.

- **libshr 0.21.3 is built in, and libatomic is no longer needed.** The
  memory layout is that of 0.21.0, so programs built with 0.21.0 or later
  still work with an application's queues and maps.
- **Fixed** (in libshr): on aarch64, programs could lose updates of a queue
  or map, or hang, if they were linked with a libatomic that takes a lock
  other processes do not see: that of GCC 12 and earlier (Ubuntu 22.04,
  Debian 12, the static one of Amazon Linux 2023), and on some processors
  that of GCC 13. Rebuild your own programs, and a pinout you built from
  source, with this version.
- **Changed**: the build refuses a libshr that calls libatomic (before
  0.21.2, on aarch64), and `LIBATOMIC_DIR` no longer has a meaning.

## 0.4.1 (2026-12-24)

This version is built on libshr 0.21.1, which fixes faults in queues and
maps, one of them new in 0.21.0, and a watch no longer acts on a path that
is still changing. pinout's own interfaces are those of 0.4.0, and programs
built for 0.4.0 still work; rebuild them with libshr 0.21.1 to have its
fixes in them too.

- **libshr 0.21.1 is built in.** The memory layout is that of 0.21.0, so
  programs built with 0.21.0 still work with an application's queues and
  maps, but they get its fixes only when they are rebuilt.
- **Changed** (in libshr): the queues and maps of an application are created
  readable and writable by their owner only (mode 0600, was 0644). Other
  users could read the files, though not open the objects.
- **Fixed** (in libshr): a process killed in the middle of adding to a map
  could make the map report itself empty, with its keys still in it.
- **Fixed** (in libshr): a queue or map could be opened before it was
  complete. It now gets its name last. A pinout killed at that moment can
  leave a small file `/dev/shm/.shr_new_*`, which can be deleted.
- **Fixed** (in libshr): when two processes added to an empty queue at the
  same moment, a listener (`shr_q_listen`) might not be told. New in 0.21.0.
- **Fixed**: a watch (`[watch.<name>]`) could act while its path was still
  changing: a change made after the last poll and before the end of `settle`
  was not seen. The path is now looked at once more when `settle` is over,
  and a change found then has to settle too.
- **Fixed**: a `tcp` ready check of a local port from 32768 on could, very
  rarely, pass with nothing listening: the kernel can connect a socket to
  itself. Such a connection no longer counts.

## 0.4.0 (2026-12-23)

**Programs that use an application's queues must be rebuilt** with libshr
0.21.0, which this version is built on, and applications stopped with the
pinout that runs them before they are started with this one. In return, a
process killed in the middle of a queue call no longer damages the queue.
`clean` no longer takes a running application for an ended one when its
pinout executable has another name.

- **libshr 0.21.0 is built in, and its queues have a new memory layout.**
  Every program that uses a queue of an application must be rebuilt with
  libshr 0.21.0: one built with an earlier version is refused the queue.
  Maps are not affected. In the same way `pinout ctl` of this version
  cannot reach an application that pinout 0.3.0 or earlier runs: stop it
  with a signal, or with the `pinout` it was started with.
- **Fixed** (in libshr): a process killed in the middle of a queue call
  could leave an item that nothing could take, a wrong count, or room
  that was lost for good. The queue now stays intact; only an item the
  process had already taken is lost with it.
- **Fixed**: an application whose pinout runs from an executable with
  another name than `pinout` (`pinout-0.3.0`, say, also through a symbolic
  link) was taken for an ended one by another pinout executable: `list`
  showed it as dead, `ctl` refused it, and `clean` stopped its processes
  and removed its objects. The start recorded in the manifest now decides,
  whatever the name.

## 0.3.0 (2026-12-22)

A running application can take an overlay: a second config file, for a
debug build of one group say, applied and removed without editing the
main one. Readiness can be checked without a command of your own. Three
faults are fixed; the one in `untap` could lose an item of a tapped queue.

- **Built-in ready checks**: `[process.<name>.ready]` takes `tcp` (a port
  or `host:port` accepting connections), `file` (a path existing) or
  `line` (a regular expression that a line of the instance's output
  matches) in place of `command`. A check has one of the four. `line`
  needs the output read by pinout (`output = "log"` or a file), and sees
  the lines written before the check starts.
- **Reload overlays**: `pinout ctl <app> reload overlay=<file>` applies
  an overlay to the running application, a second TOML file that
  redefines some groups and adds tool groups, variables and objects
  (SPECIFICATION §9 step 6), and `reload no-overlay` removes it. The
  overlay stays applied across later reloads, SIGHUP and watches, which
  read it again and log a warning that it is still applied. Status shows
  it (`app.overlay` in the document, an `overlay … since …` line in the
  text). `ctl` makes a relative path absolute from where it runs.
  `pinout check --overlay <file>` validates the config with the overlay
  merged in; what an overlay may not change is reported as
  `overlay::table`, and every error at its place in the overlay.
- **Fixed: a reload that brings a group's earlier definition back**
  (reverting a change, or removing an overlay) no longer restarts the
  instances still running that definition: a group's definition is now
  told apart by its fingerprint, not by how many times it was installed.
- **Fixed: an untap that never ended, or lost an item.** A writer of a
  tapped queue (or the tap's tee) killed in the middle of a queue call
  can leave libshr's count of the tap queue wrong for good. The untap,
  which waited for a count of 0, then waited for ever, or finished with an
  item left behind. It no longer uses the count (SPECIFICATION §10.7).
- **Fixed: a running instance taken for a dead one.** When the system's
  wall clock was stepped, as a virtual machine's clock is every few
  seconds, `ctl`, `status`, `describe`, `map` and `list` could say that a
  running pinout was "not running", and `clean` could take it for an
  ended one and remove its objects. The manifest now records
  pinout's start in clock ticks since boot (a `start` line), which no
  clock change moves, and that is what is compared. Instances started by
  0.2.0 and earlier are still told apart by their start time.

## 0.2.0 (2026-12-20)

`pinout mcp` is now a full Model Context Protocol server: agents that
speak MCP can read and write the application's maps, look at its status,
metrics and output, and send it control commands, within the access the
configuration gives them.

- **MCP map tools**: `pinout mcp <target>` is a Model Context Protocol
  server on stdio (it answered "not implemented yet"). Its tools read and
  write the application's maps: `map_get`, `map_scan`, `map_add`,
  `map_put`, `map_update` and `map_delete`, with compare-and-swap tokens.
  Started inside an instance of the application, it offers only what the
  group's map access allows, as `pinout map` does.
- **MCP application tools**: `pinout mcp` also offers `status`,
  `describe`, `object_metrics`, `output_tail` (listen to some instances'
  output for a few seconds) and `control` (send a control command).
  Inside an instance, a group gets the tools its `control.allow` admits,
  its commands go through its own control queue, and with
  `control.approve` the `control` tool says that a command is waiting for
  an operator. The manifest has a new line, `allow <group> <commands>
  [approve]`, which older versions skip.
- **Held commands**: with `control.approve`, `tap-output` and
  `untap-output` are now answered at once, like `status` and `describe`,
  instead of waiting for an operator.

## 0.1.0 (2026-12-20)

The first release of pinout: a supervisor that starts, watches and stops
the processes of an application, and creates the libshr shared-memory
queues and maps that they talk through. One static binary, for x86_64
and aarch64 Linux (5.3 or later), with libshr 0.20.1 built in.

The interfaces below (the config format, the CLI and its exit codes, the
control commands, the managed protocol, and the status and describe
documents) are not frozen: they may change before 1.0, and this file will
say how.

### Configuration

- One TOML file, `format = 1`: `[app]` and its tables, `[vars]`,
  `[objects.<name>]` (queues and maps), `[[stage]]`, `[process.<name>]`,
  `[job.<name>]`, `[watch.<name>]` and `[fanout.<name>]`.
- Variables with templates, counters, cycles, lookups, shell results
  and integer expressions, from the file, variable files and the command
  line.
- `pinout check` validates a config without starting anything; warnings
  fail it only with `--strict`, and `--preflight` runs the pre-checks.
  `pinout schema` prints the JSON Schema of the config.
- docs/CONFIG.md describes every table and key, with a checked example
  of each table.

### Supervision

- Stages started in order, each when the one before is ready, and
  stopped in reverse.
- Readiness checks; restart policies with backoff and give-up; critical
  groups and `min_ready`; stop sequences that escalate to SIGKILL; exits
  seen through pidfds; rolling restarts in batches; scaling.
- A manifest of everything pinout created, and `pinout clean` to remove
  what a pinout that was killed left behind.
- `[app.lock]`: one pinout per application, also with the lock directory
  on NFS; a lock left by a dead pinout of the same host is broken.
- Exit codes 0, 1, 2, 3, 4, 5 and 64, as in SPECIFICATION §15.1. An
  instance that dies of a signal is reported as `signal 15 (SIGTERM)`.

### Control

- Text commands on a shared-memory control queue, from `pinout ctl`,
  from processes and from signals, with accepted and done replies:
  `start`, `stop`, `restart`, `scale`, `reload`, `set`, `status`,
  `describe`, `loglevel`, `snapshot`, `tap`, `untap`, `tap-output`,
  `untap-output`, `shutdown`, `abort`, `approve`, `deny`.
- A group can have a control queue of its own, limited to the commands
  of its `allow` list. With `approve = true`, what it sends waits until
  an operator runs `pinout ctl <target> approve <id>` or `deny <id>`.
- `reload` applies a changed config group by group, with rolling
  restarts, and creates and destroys objects as the config asks.

### Shared objects and agents

- Queues and maps, owned by the application, exported for others, or
  imported from them; maps seeded from the config and saved as
  snapshots.
- `pinout map` reads and writes a map, with compare-and-swap tokens. Run
  inside the application, it keeps to the group's access: what it
  `reads` and `writes`, `control.maps`, and its `read_only` maps.
- `read_only` maps are named to the instances in `PINOUT_READ_ONLY`
  and, for managed groups, a setting, to open read-only.
- Tool groups started on demand, `max_runtime`, `max_instances`, finish
  conditions, and fan-out of one queue to several.

### Managed processes

- A line protocol (version 1) on fd 3: handshake, settings that can be
  changed while the process runs (`set`), readiness and liveness reported
  by the process, stop on request, status and metrics.
- Queue taps and output taps, to watch traffic without stopping it.

### Observability

- pinout's log to the console, a file (with rotation), syslog or
  journald; children's output labelled by instance.
- Status and describe documents, as text and JSON, with object metrics
  and their history; `pinout schema status` and `pinout schema
  describe` print their JSON Schemas.
- An HTTP endpoint for status, notifications on a queue, and `on_event`
  hooks.

### Host

- Daemon mode, pid file, systemd notification and watchdog, and example
  units.
- Jobs every `interval`, or at the times of a cron `schedule` in the
  host's local time zone, through summer-time changes.
- Watches that reload, restart or shut down when a file changes; start,
  ready and exit hooks; resource limits.

### Not in this release

Skiplist objects (recognised, and refused), reload overlays, the MCP
server (`pinout mcp` says it is not implemented), CPU affinity and NUMA
policy, and built-in ready checks. The archives are not signed; their
SHA-256 sums guard against a damaged download only.
