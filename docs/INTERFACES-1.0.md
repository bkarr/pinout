# Interface review before 1.0

From 1.0 on, pinout's public interfaces may only change in ways that keep
existing configs, scripts and processes working, until 2.0 (X-1, X-2 in
[REQUIREMENTS.md](REQUIREMENTS.md)). This review lists what should change
first, and what the promise should say. It covers pinout 0.4.3
(2026-12-26).

**Status:** all four recommendations were accepted on 2026-12-26. The
changes of §2, the corrections of §5 and the promise of §3 are made, for
0.5.0. Steps 4 and 5 of §6 are open, and so is the condition in §3.1.
Sections 2 to 5 describe pinout as it was reviewed, before the changes.

Findings marked *seen* were reproduced on the published 0.4.3 binary. The
others were read in the code or the documents.

## 1. Result

The interfaces are in good shape. The config format, the control commands,
the managed-process protocol and the exit codes can be frozen nearly as
they are. Before that:

- **six small changes** should come first (§2); five of them would break
  someone after 1.0;
- **the promise itself has gaps** (§3): it leaves out interfaces that
  programs already depend on, above all libshr's memory layout, and does
  not say what may still be added in a 1.x release;
- **a few documents are wrong or silent** (§5), which matters once they
  describe something frozen.

### Decisions

Each recommendation was accepted.

| | Question | Recommendation |
|---|---|---|
| D1 | May a 1.x release change libshr's memory layout? | No: only a new major version may (§3.1) |
| D2 | Add `worker#2` as a way to name one instance? | Yes, and document it as the normal form (§2.1) |
| D3 | Make the five other breaking changes of §2? | Yes, all in one release, 0.5.0 |
| D4 | Adopt the rules for what 1.x may add? | Yes, as written in §3.3 |

## 2. Changes to make before 1.0

In order of importance. Each would break a user if it came after 1.0,
except 2.1, which is here because of the harm it prevents.

### 2.1 `restart worker #2` in a shell restarts the whole group (*seen*)

A shell takes `#2` for a comment. So

```sh
pinout ctl demo restart worker #2
```

sends `restart worker`. With three instances it restarted all three, said
`restart: 3 done` and exited 0. `stop worker #2` would stop the group.
The guide says that `#` needs quoting, but forgetting it gives no error,
and pinout cannot notice: the shell has removed the word.

pinout's own output invites the mistake. The status text shows `#2`, and
the log shows `serve/worker#2`, but `worker#2` is refused:
``no group `worker#2` ``.

**Recommendation.** Accept `worker#2` as one word wherever a selector is
allowed. A `#` inside a word is not a comment, so it needs no quotes in sh
or bash, and it is what the log prints. Group names cannot contain `#`, so
it cannot mean anything else. Use it in the help, the guide and the status
text. Keep accepting `worker #2` as two words, since processes, watches
and existing scripts send it.

### 2.2 `pinout list --json` cannot carry a version (*seen*)

It prints a bare array: `[{"id":…,"pid":…,"alive":…,"uptime_seconds":…}]`.
Every other document has room for a version field and can gain members; an
array cannot. It also says `uptime_seconds` where status says `uptime_s`.

**Recommendation.** Print `{"v": 1, "instances": [{"id", "pid", "alive",
"uptime_s"}]}`, and add `pinout schema list`. Add `"v": 1` to the document
of `pinout map … get --json` too.

### 2.3 pinout's measurements overwrite a process's own metrics (*seen*)

`metrics` in the status document mixes what a managed process reports with
what pinout measures (`cpu_ms`, `rss_kb`). A process that reported
`cpu_ms=777777` was shown with pinout's `cpu_ms` of 20, and nothing said
that its value was dropped. After 1.0, every measurement pinout adds could
hide a metric that somebody's process already reports. The two names are
also not documented anywhere.

**Recommendation.** Give the measurements a member of their own,
`"resources": {"cpu_ms": 20, "rss_bytes": 11653120}`, and leave `metrics` to
the process. (`rss_bytes`, because the document already has `size_bytes`.)

### 2.4 A tap's `phase` exposes the inner steps of the protocol

The published values are `idle`, `tapping`, `tapped`, `holding`,
`draining`, `switching`, `releasing`, `draining_after`, `done`, `starting`
and `active`. The first nine are the steps of the formal model
`spec/tap.qnt`. Freezing them would freeze how a tap works inside. The
two kinds of tap also use different words for the same thing: a working
queue tap is `tapped`, a working output tap `active`.

**Recommendation.** Show `starting`, `active` and `ending` for both kinds.
The exact step can go to the debug log.

In the same change, align the replies to the tap commands. `tap` answers
`{tap, object, copy, tap_queue, unordered}`, `tap-output` answers
`{tap, queue}`, and status calls the same things `id`, `of` and `queue`.
Use status's names in all three, and document the replies, which the
specification does not.

### 2.5 A misspelt `output` becomes a file name (*seen*)

A group's `output` is `"log"`, `"null"`, `"inherit"` or a path. So
`output = "nul"` passed `pinout check` without a warning, and `run` wrote
the output of both instances to one file called `nul`. After 1.0 it would
also stop pinout from ever adding a fourth word, since that word might be
somebody's file name.

**Recommendation.** Require a `/` in a path, and refuse any other word. A
file beside the config is then `"./server.log"`.

### 2.6 Two names that do nothing useful

- **`required` in an `on_stop` action** has no effect; `check` warns about
  it. Remove the key there, so that it is an error like any other key that
  does not apply.
- **A group called `no-overlay`** is allowed, but `reload no-overlay`
  always means "remove the overlay", so that group cannot be reloaded by
  itself (*seen*). Refuse the name.

## 3. The promise

### 3.1 libshr's memory layout is missing (D1)

Every process of an application opens pinout's queues and maps with its
own copy of libshr. If the layout changes, each of those programs must be
rebuilt before it works with the new pinout. That happened in libshr
0.21.0, for queues: older queues are refused.

X-2 says that processes written against 1.x keep working on any later 1.x.
X-1 does not list the layout, so the promise is unclear on the point that
would hurt the most. libshr's README also still says that the map's
"memory layout may still change".

**Recommendation.** Add to X-1: *a program built with the libshr version of
any 1.x release works with the queues and maps of every later 1.x release.*
A new layout then needs pinout 2.0. This only works if libshr is ready to
promise the same for queues and maps, so **that is the one condition for
1.0 that lies outside this repository**. If the map's layout still has to
change, that should happen first.

The alternative is to allow layout changes in 1.x with a clear notice. It
is honest, but an upgrade within 1.x could then stop an application until
all its programs are rebuilt.

### 3.2 What the promise covers

X-1 already lists the config format, the control commands, the
notification messages, the control queue names, the environment marker,
the built-in variables, the command line with its exit codes, the status
and describe documents and the managed protocol. **Add** these, which
programs also depend on:

| Interface | Why |
|---|---|
| libshr's memory layout | §3.1 |
| Reply messages (`@reply`, §8.3) and the data of tap replies | A process that sends commands reads them |
| Seed and snapshot files | Written in one version, read in a later one |
| Items of an output tap | An observer decodes them by position |
| `${event.…}` in event hooks | Used in configs |
| `PINOUT_APP`, `PINOUT_GROUP`, `PINOUT_INDEX`, `PINOUT_FD`, `PINOUT_READ_ONLY` | X-1 names only the marker, `PINOUT_INSTANCE` |
| `list --json` and `map … --json` | Scripts read them |
| The JSON log format (`ts`, `level`, `stage`, `group`, `index`, `pid`, `msg`) | Log collectors parse it |
| MCP tools: names, arguments, members of results | Agents are configured with them |
| `/health`, `/status`, `/describe`: paths and status codes | Load balancers and monitors use them |

**Say that these are not covered:** the wording of messages, of `--help`
and of the text forms of status and describe; the text log format; the
manifest; `pinout tee`; the reply and run-time queue names; the
identifiers of diagnostics such as `config::value`, which pinout does not
print; and the Rust crates, which are not published.

Not covered does not mean free to break: a newer `pinout` must still list,
control and clean up an application run by an older 1.x, and the nightly
cross-version tests check that.

### 3.3 What a 1.x release may add (D4)

X-2 says what must not break, but not what users must expect. Proposed
rules:

1. **Config.** New optional keys, commands and `pinout.…` variables may
   appear. Defaults do not change. A config without `format` always means
   format 1, and every 1.x reads format 1.
2. **New kinds of variable need a new format number.** Today
   `t = { env = "HOME" }` is an ordinary table. If a later release added a
   kind called `env`, the same line would silently mean something else.
3. **Documents** (status, describe, replies and so on) may gain members.
   Readers must ignore those they don't know.
4. **Lists of values.** The states of the application, a stage and an
   instance are fixed. Event names, object kinds and tap phases may grow,
   and readers must tolerate a new one.
5. **Positional messages** (notifications, output taps) may gain fields at
   the end only. Readers must not check the exact number.
6. **Managed protocol.** Both sides ignore messages they don't know, and a
   message that needs an answer is only sent to a process that declared
   the capability for it.
7. **Checking.** New warnings may appear, so `check --strict` may fail
   after an upgrade. A new error is allowed only for a config that could
   not have worked.
8. **Removal.** Something is first marked as deprecated, with a warning
   from `check` where that is possible, and goes in 2.0 at the earliest.

## 4. Reviewed and fine as it is

| Interface | Note |
|---|---|
| The `@id=`, `@reply=`, `@from=` prefixes | Keep. No command can start with `@`. This closes open question 3 of SPECIFICATION §18 |
| The manifest as a text file | Keep; not public. Unknown lines are skipped, so it can grow. Closes open question 4 |
| Exit codes | Keep. `run` gives 3 where `check` gives 1 for a name that is taken; both are documented |
| `queue = "${q}"` in actions, but `reads = ["q"]` in groups | Physical name in one, logical in the other. Mixing them up is caught by `check` with a hint (*seen*) |
| A bare number is a pid in `stop worker 3`, a count in `start worker 3` | Odd, but `stop worker 3` fails with "matches no instance" (*seen*), and `worker#3` removes most of the temptation |
| `/health` listens on all addresses by default | Only once `port` is set, and it says only the state. Containers need it. The detailed pages stay on 127.0.0.1 |
| Config units (`"30s"`, `"64MiB"`, plain integers) | Consistent throughout |
| `finish.when` with a single value | Leaves room for other conditions |
| The managed protocol | Version negotiation and unknown messages are handled and tested |

Not needed for 1.0, because they only add something: the skiplist kind
(SO-6c), CPU and NUMA placement (P-12a), more fields for `last_exit`, and
a map value that starts with `-` without `--` in front.

## 5. Errors in the documents

1. `pinout ctl --help` does not list `approve` and `deny`.
2. `set` does not take every selector. `set worker port=9001 batch=9`
   changes both settings on the whole group; it does not pick the instance
   with port 9001 (*seen*). The grammar cannot tell the two apart, so
   SPECIFICATION §8.5, the help and the guide should say that `set` takes
   a group, an index, a pid or `*`.
3. `pinout ctl <app> status` prints JSON, and `pinout status <app>` prints
   text (*seen*). The help does not say so, and SPECIFICATION §14.4 says
   that `ctl` prints the message, while it prints the data if there is
   any.
4. `pinout mcp` is described in `--help` as "tools for the maps"; it has
   served the application tools as well since 0.2.0.
5. `run --help` and the guide's table give one reason for exit 3, an
   object that exists. The other is a lock that is held.
6. CONFIG.md says that `required` on an `on_stop` action makes the start
   fail. It has no effect (§2.6).
7. A variable called `event` cannot be read in an event hook, where
   `${event.…}` is the event (*seen*). Not documented.
8. The rule that a managed process ignores unknown messages is in the
   guide, but not in SPECIFICATION §10.2.

## 6. Order of work

1. **Decide** D1 to D4.
2. **Release 0.5.0** with the changes of §2 and the corrections of §5. The
   changelog says what each user has to change. The nightly comparison
   with 0.4.3 will report the removed values; they are listed as
   deliberate.
3. **Write the promise** of §3 into REQUIREMENTS X-1 to X-4, and a short
   version into the guide.
4. **Complete the 1.0 corpus** (TESTING §14). `tests/compat/1.0/` holds
   configs, control lines, managed messages, notifications and the two
   documents. Missing are replies, seed and snapshot files, output-tap
   items, event variables, `list` and `map` JSON, the JSON log and the MCP
   tool list.
5. **Use 0.5.x for a while**, without interface changes, before 1.0.
