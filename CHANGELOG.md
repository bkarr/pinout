# Changelog

Changes to pinout's public interfaces (REQUIREMENTS §4, X-1) are recorded
here from the first usable version on.

## Unreleased

Nothing has been released yet. The interfaces below exist and are not
frozen; they may change before 1.0.

- Workspace created; libshr pinned at 0.20.1 (`libshr.rev`), which builds against musl.
- **Tap**: no step of a tap or untap completes while a writer's process
  runs with a closed managed channel; such a writer is restarted when a tap
  starts or its channel closes during one, so no item is left in a tap
  queue that nothing reads.
- **Config** (`format = 1`): `[app]` and its tables, `[vars]`,
  `[objects.<name>]` (queues and maps), `[[stage]]`, `[process.<name>]`,
  `[job.<name>]`, `[watch.<name>]`, `[fanout.<name>]`; variables with
  templates, counters, cycles, lookups, shell results and integer
  expressions. `pinout schema` prints its JSON Schema.
- **CLI**: `run`, `check`, `ctl`, `list`, `clean`, `status`, `describe`,
  `schema`, `map`, and the internal `tee`. Exit codes 0, 1, 2, 3, 4, 5
  and 64 as in SPECIFICATION §15.1.
- **Supervision**: stages started in order and stopped in reverse;
  readiness checks; restart policies with backoff and give-up; critical
  groups and `min_ready`; stop sequences with escalation; exits detected
  through pidfds; a manifest of everything created, and `clean` to
  recover from it.
- **Control**: text commands on a shared-memory control queue, from the
  CLI, from processes and from signals, with accepted/done replies:
  `start`, `stop`, `restart`, `scale`, `reload`, `set`, `status`,
  `describe`, `loglevel`, `snapshot`, `tap`, `untap`, `tap-output`,
  `shutdown`, `abort`. Per-group control queues with allow-lists.
- **Reload**: a changed config is applied group by group with rolling
  restarts; objects are created and destroyed as the config asks.
- **Maps and blackboards**: seeding, snapshots, `pinout map` with
  compare-and-swap and an access guard, `max_runtime`, `max_instances`,
  finish conditions, fan-out.
- **Observability**: log to console, file (with rotation), syslog or
  journald; child output with labels; status and describe documents, text
  and JSON; object metrics with history; the HTTP endpoint; notifications
  on a queue; `on_event` hooks.
- **Host**: daemon mode, pid file, systemd notification and watchdog,
  jobs, watches, start/ready/exit hooks, rlimits.
- **Managed processes** (line protocol version 1 on fd 3): handshake,
  live settings, self-reported readiness, liveness, requested stop,
  status and metrics; queue taps and output taps.
- **Validation**: a map `max_size` that is not 0 or a multiple of 4096
  bytes is an error of `check` (it used to fail when the map was
  created). New warnings: `group::on_stop_required` for `required =
  true` on an on_stop action, which has no effect, and
  `config::not_implemented` for keys that are read and not implemented
  in this version (`[app.lock]`, a job's `schedule`, `read_only`,
  `control.approve = true`). With `check --strict` they fail the check.
- **Reload**: a full reload whose config adds, removes or changes a
  fan-out is rejected with the reason; it used to be applied without the
  fan-out change. `reload <group>` is not affected.
- **Status and describe documents**: a map has `size_bytes`, the extent
  of its shared memory; an output tap's entry in `taps` has `dropped`,
  the lines it could not add to its queue, and its `of` is the selector
  alone; the text form lists the taps.
- **CLI**: `pinout --version` prints pinout's version and the libshr
  version it was built against, as `pinout 0.1.0 (libshr 0.20.1)`.
- **Exit status text** (the log, `last_exit` in the status and describe
  documents, and notifications): a death by signal gives the signal's
  name after its number, `signal 15 (SIGTERM)` and
  `signal 11 (SIGSEGV, core dumped)`; it used to be `signal 15` and
  `signal 11 (core dumped)`. A real-time signal keeps its number alone.
- **Held commands**: with `control.approve = true`, what a group's queue
  sends is held until `pinout ctl <target> approve <id>` runs it or
  `deny <id>` drops it (they were refused as "not supported yet", and the
  key was accepted with a warning). Held commands are logged with their
  id and listed by `status` (`held`, a new member of the status
  document). The warning `config::not_implemented` is gone: every key now
  has its effect.
- **Read-only maps**: a group's `read_only` maps are passed to a managed
  group's instances as the setting `read_only` too, besides
  `PINOUT_READ_ONLY`, and `pinout map` never writes them from inside the
  group (the key was accepted with a warning that nothing enforced it).
  A read-only map in `writes`, or `rw` in `control.maps`, is an error, and
  so is a setting the group itself names `read_only`.
- **Calendar schedules**: a job's `schedule` runs it at the times of five
  cron fields (`"30 2 * * *"`) or a shorthand (`@daily`), in the host's
  local time zone (it was accepted with a warning and the job never ran).
  Summer-time changes run a skipped or repeated time once; a jump of the
  clock is followed within a minute. A schedule that does not parse or
  never matches is an error (`job::schedule`).
- **Singleton lock**: `[app.lock]` is taken at startup (it was accepted
  with a warning and did nothing). A second pinout of the application
  exits 3 and names the holder; a lock left by a pinout of the same host
  that has died is broken with a warning. It works with the lock
  directory on NFS (SPECIFICATION §13.7). A lock directory that does not
  exist is a validation error (`path::lock_dir`).
- **Configuration reference** (docs/CONFIG.md): every table and key of
  the config, its type, default and meaning, and an example of each
  table, generated from the validator's key table. Keys that are
  accepted but not implemented (`[app.lock]`, `control.approve`,
  `read_only`, a job's `schedule`) say so.
- **Releases** (docs/RELEASING.md): a tag `v<version>` publishes a GitHub
  release with a static (musl) archive for x86_64 and one for aarch64,
  each with the licences of everything compiled in, the JSON Schemas, the
  guide and the example systemd units, and its SHA-256 sum.
- **CLI**: `pinout schema status` and `pinout schema describe` print the
  JSON Schemas of the status and describe documents; `pinout schema`
  alone, or `pinout schema config`, prints the config's as before.
- **Config**: a managed group's `settings` take numbers and booleans as
  well as strings (`batch = 50`), sent as the text they read as; they
  used to be refused. `pinout schema` says so.
- **Build**: the cargo features `journald`, `head-age` and `skiplist` of
  the `pinout` crate are gone; they never had an effect. `p2` is the
  only feature.
- Not built yet: skiplist objects, the singleton lock, calendar
  schedules, approval of commands, reload overlays, the MCP server, a
  static musl binary.
