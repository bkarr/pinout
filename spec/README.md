# Quint models of pinout protocols

Small [Quint](https://quint-lang.org) models of the parts of pinout where
several actors interleave and bugs show up only in rare orderings.
Sequential logic (variables, templates, config validation) is covered by
unit and property tests instead.

## Running

Needs `quint` (`npm i -g @informalsystems/quint`) and Java 21 or later for the
model checker.

```bash
# random simulation (fast, not exhaustive)
quint run tap.qnt --main tap_hold --invariant safety --max-steps 60 --max-samples 20000

# exhaustive, explicit-state check with TLC
quint verify tap.qnt --main tap_hold --backend tlc --invariant safety

# the variant without hold: expected to fail fifoPerWriter
quint run tap.qnt --main tap_nohold --invariant fifoPerWriter --max-steps 60
```

`cargo xtask models`, from the repository root, checks every
configuration in the tables below with TLC and `tap_nohold` by
simulation, in about four minutes; the nightly workflow runs it.

## Queue tap (`tap.qnt`)

The tap/untap protocol of SPECIFICATION.md §10.7, §10.8 and §10.3
(REQUIREMENTS MP-9, MP-4): managed writers, the tee, the original consumer
and pinout's controller. Writers may be restarted at any point, losing
unread messages, and may lose their channel to pinout while the process
runs on (`loseChannel`): such a writer cannot be told anything until pinout
relaunches it (`relaunch`), which pinout does while a tap controls it. The
budget `restarts` counts both faults. Queues are ideal FIFOs; libshr's own
models check those.

### Configurations

| module         | writers x items | restarts and lost channels | hold | distinct states | result |
|----------------|-----------------|----------|------|-----------------|--------|
| `tap_small`    | 1 x 2           | 0        | yes  | 242             | ok |
| `tap_restarts` | 1 x 3           | 2        | yes  | 4,008           | ok |
| `tap_3w`       | 3 x 1           | 1        | yes  | 70,818          | ok |
| `tap_hold`     | 2 x 2           | 1        | yes  | 83,250          | ok |
| `tap_2w3i`     | 2 x 3           | 2        | yes  | 3,636,555       | ok (≈40 s) |
| `tap_nohold`   | 2 x 2           | 1        | no   | —               | **fifoPerWriter violated** |

### Properties

| invariant         | meaning |
|-------------------|---------|
| `noDuplicates`    | no item reaches the consumer twice |
| `fifoPerWriter`   | each writer's items reach the original queue's consumer in the order written (MP-9) |
| `copyOrdered`     | the observer's copy queue is in per-writer order too |
| `conservation`    | every item written is in exactly one place: delivered, original queue, tap queue, or the tee's hand |
| `noStranded`      | items never sit in the tap queue without a running tee |
| `cleanAfterUntap` | after untap: tap queue empty, every writer back on the original queue and not held |
| `copyFromTee`     | copies are only of items that went through the tee |
| `canProgress`     | some non-restart action is enabled (pinout's `relaunch` counts), or the run is finished: no stall, e.g. pinout waiting forever for an acknowledgement |

`safety` bundles them all.

### What the model established

- **Untap needs `hold`.** Without it, a writer switched back to the original
  queue can have a later item consumed before an earlier one still in the
  tap queue. Nothing is lost or duplicated; only order breaks.
- **A relaunch must deliver pinout's *desired* settings and hold state, and
  count as acknowledging outstanding messages.** Checked by mutation:
  relaunching with the last *acknowledged* values violates `fifoPerWriter`,
  `noStranded`, `cleanAfterUntap` and `canProgress`. Leaving messages to a
  dead process outstanding violates `canProgress`. SPECIFICATION §10.3
  states the rule.
- **No step completes while a writer is out of reach.** A writer whose
  channel has closed writes on to wherever it was last told to, so
  `allAcked` requires every writer to be reachable. Without that, an untap
  reaches `done` while the writer still writes to the tap queue
  (`noStranded`, `cleanAfterUntap`; found within seconds in `tap_hold`,
  `tap_3w` and `tap_2w3i`). The core's property tests found this first;
  the model had only an atomic `restart` and could not show it.
  SPECIFICATION §10.7 states the rule.

### Not modelled

- Bounded queues and back-pressure (the tee's blocking add to the original
  queue). Ordering doesn't depend on them, but liveness under a full queue
  would.
- `nack` and acknowledgement timeouts (reverting a partial tap).
- Several taps at once, or tapping a queue whose writers are also being
  reloaded.

## Lifecycle and scheduling (`lifecycle.qnt`)

The application, stage and slot lifecycles and per-slot command scheduling
of SPECIFICATION.md §6, §7 and §8.6. The supervisor, the OS (crashes, and
deaths after a stop), asynchronous readiness checks and the operator
(`stop`, `start`, `restart`, `shutdown`) all interleave. Exit and readiness
messages reach the supervisor in any order. Time is abstract.

```bash
quint verify lifecycle.qnt --main lc_stages --backend tlc --invariant safety
```

### Configurations

| module        | slots (stage) | critical | policy | distinct states | result |
|---------------|---------------|----------|--------|-----------------|--------|
| `lc_one`      | 1 (0)         | —        | always | 27,966          | ok |
| `lc_stages`   | 2 (0, 1)      | —        | always | 103,852         | ok |
| `lc_critical` | 2 (0, 1)      | slot 0, gives up at 1 failure | always | 13,853 | ok |
| `lc_never`    | 2 (0, 1)      | slot 1   | never  | 17,045          | ok |
| `lc_wide`     | 3 (0, 1, 1)   | —        | always | 571,752         | ok (≈7 s) |

Each allows 2 faults (crashes or failed readiness checks) and 2–3 operator
commands per run.

### Properties

| invariant               | meaning |
|-------------------------|---------|
| `atMostOneLive`         | never two live processes of one slot (P-10c) |
| `objectsWhileAlive`     | shared objects exist whenever a process runs (SO-4) |
| `startupOrder`          | a slot launches only after every slot of earlier stages has been ready; running means all have been ready (ST-2) |
| `shutdownOrder`         | a stage stops only after every stage above it has fully stopped (ST-3) |
| `noLaunchAgainstIntent` | a slot whose last command was `stop` is never relaunched by policy (C-2b) |
| `noLaunchWhileStopping` | nothing launches once shutdown has begun (C-3c, §6.3) |
| `noUnexpectedExit`      | every exit arrives in a state that expects one |
| `readyMeansChecked`     | a slot is ready only if a check of its *current* generation passed |
| `runningIsReal`, `idleIsDead` | slot states agree with the live processes |
| `giveUpBound`           | a slot in backoff hasn't reached the give-up count (S-4a) |
| `criticalShutsDown`     | a failed critical slot means the application is shutting down (S-5) |
| `exitedClean`           | at exit: no processes, no objects, every slot stopped |
| `canProgress`           | no stall: finished, idle by design, or the supervisor, OS or a check can act |

### Mutation checks

Each rule the model relies on was removed in turn, to confirm an invariant
catches it:

| mutant | caught by |
|--------|-----------|
| shutdown lets an in-progress `restart` relaunch | `noLaunchWhileStopping` |
| `stop` doesn't cancel a backoff timer | `noLaunchAgainstIntent`, `canProgress` |
| readiness results not checked against the generation | `readyMeansChecked` |
| backoff timers still fire during shutdown | `noLaunchWhileStopping` |
| a failed start goes to backoff without stopping its process | `atMostOneLive`, `objectsWhileAlive`, `shutdownOrder`, `idleIsDead`, `exitedClean`, `noUnexpectedExit` |
| a stage counts as started before its slots are ready | `startupOrder` |
| a failed critical slot doesn't shut down | `criticalShutsDown` |
| an exit during shutdown follows the restart policy | nothing: harmless, because backoff can't fire during shutdown. The two rules back each other up. |

### What the model established

- **A failed start must stop its process before backoff.** A failed
  ready-check or required on-ready action leaves the process running. Going
  straight to backoff lets the relaunch overlap it, and at shutdown leaves a
  live process after the objects are destroyed. SPECIFICATION §7.6 now says
  so.
- **Nothing launches once shutdown begins.** A `restart` in its stop phase
  must not relaunch, and backoff timers must not fire (§6.3, §8.6).
- **`stop` cancels a pending backoff** (§8.6).
- **Generation tags on readiness results are necessary**: a check that
  passed for a process since replaced would otherwise mark its successor
  ready (§8.6).

### Not modelled

- `min_ready` criticality, scaling, rolling restart batches and reload.
- Timing: backoff durations, the give-up window and its reset, step waits.
- Unkillable processes (P-10b) and the escalation on a second signal.
- Pre-checks (they behave like a readiness check that runs before launch).

## Reload (`reload.qnt`)

Live reload, SPECIFICATION.md §9, with rolling restart and scaling (§7.7).
A reload walks through its steps (create objects and install definitions,
stop removed groups, roll changed ones in batches, scale, add groups,
destroy removed objects) while processes crash and relaunch, the operator
stops and starts slots, more reloads are requested, and shutdown may
arrive. Group definitions are abstracted to a version, the objects their
processes use, and an instance count.

```bash
quint verify reload.qnt --main rl_full --backend tlc --invariant safety
```

### Configurations

| module      | change | faults / commands | distinct states | result |
|-------------|--------|-------------------|-----------------|--------|
| `rl_roll`   | 3 slots, new version, batch 1, `min_ready = 2` | 1 / 1 | 9,133 | ok |
| `rl_cmds`   | as `rl_roll`, with two operator commands | 1 / 2 | 31,991 | ok |
| `rl_change` | `a` changes and moves from `q2` to `q3`; `b` removed; `c` added; `q2` removed, `q3` added | 1 / 1 | 7,065 | ok |
| `rl_two`    | the change above, then a count-only reload (`a` 2 → 1, `c` 1 → 2), possibly queued during the first | 1 / 0 | 3,681 | ok |
| `rl_full`   | as `rl_two` | 2 / 1 | 112,358 | ok |
| `rl_overlay` | an overlay applied, reverted and applied again (C-7f): `a` gets a new version that also uses `q2`, and `d` on `q2` is added; the revert rolls `a` back, removes `d` and destroys `q2`; the second apply creates them again | 1 / 1 | 25,195 | ok |

`rl_cmds` exists because of `startCmd`: the operator can start only a slot
that is `stopped`, and a slot gets there only through `stopCmd`, which
uses up one command. In every configuration with at most one command,
`startCmd` can therefore never fire. `rl_cmds` allows two. Besides the TLC
run in the table, `quint run reload.qnt --main rl_cmds --invariant safety
--max-samples 2000` finds no violation.

### Properties

| invariant               | meaning |
|-------------------------|---------|
| `objectsForLive`        | every live process's objects exist (C-7d) |
| `objectsForInstalled`   | every installed definition's objects exist, so any launch is safe (C-7d) |
| `removedGroupsStopping` | a process of a removed group is being stopped |
| `batchBound`            | at most one batch of a group restarts at a time (P-9a) |
| `minReadyKept`          | without failures, a rolling restart keeps `min_ready` instances ready (S-5a, C-7h) |
| `slotsKept`             | slots the new config keeps are restarted in place, never deleted (P-9c) |
| `noLaunchWhileStopping` | nothing launches once shutdown has begun |
| `noUnexpectedExit`      | exits arrive in states that expect them |
| `converged`             | once settled, the application is exactly the configuration: objects, groups, counts, versions |
| `exitedClean`           | at exit: no processes, no objects |
| `canProgress`           | no stall |

### Mutation checks

The situations below are reachable (checked with witness invariants),
including a process still using a removed queue during the destroy step, a
crash mid-roll, a queued reload, shutdown mid-reload, and a backoff timer
firing for a slot the new configuration no longer has. For `rl_overlay`,
TLC shows that the revert and the second apply both settle (so
`converged` judges them), that a slot running the overlay's version is
rolled back to the base one, that the revert can be queued during the
apply, that the revert's destroy step waits while a process still uses
`q2`, and that `q2` exists again after the revert destroyed it. Its
traces are replayed against the core with a real overlay file
(TESTING §5.2); they found that the core told a group's definitions apart
by how many it had installed, so a revert restarted instances already
running the reinstated definition. It now tells them apart by fingerprint,
as the model does by `ver`.

| mutant | caught by |
|--------|-----------|
| removed objects destroyed once no *definition* uses them | `objectsForLive` |
| added objects created after the new definitions are installed | `objectsForLive`, `objectsForInstalled`, `canProgress` |
| rolling batch not capped by `min_ready` | `minReadyKept` |
| shutdown doesn't abandon the reload in progress | `objectsForLive`, `minReadyKept`, `noLaunchWhileStopping`, `exitedClean`, `canProgress` |
| rolling restart deletes and recreates slots | `minReadyKept`, `slotsKept` |
| a reload completes before its slots are up | `minReadyKept` |
| rolling starts before removed groups have exited | nothing: the destroy guard checks live processes, and removed groups are never relaunched, so this ordering is not needed for these properties (it still keeps old and new writers from overlapping) |
| a backoff relaunches slots no longer in the config | reachable, though rarely: see below |

**The backoff of a slot that has left the configuration.** An earlier
version of this table called that mutant unreachable. It is reachable: a
reload that shrinks a group installs the new instance count at `reloadCmd`;
a slot beyond that count may be in backoff at that moment; and its timer
can fire before `reloadScale` deletes it. `backoffFire` then finds that the
slot no longer belongs to the configuration, and makes it `absent` instead
of launching it. Random simulation takes this path in about one guided
trace in a thousand, which is why it was missed. The code follows the
model (the slot is deleted, not relaunched), and two traces that take the
path are pinned in the fixed trace set, so the corresponding mutant in the
code is caught (see "How the models are tied to the code").

### What the model established

- **A reload must settle before it counts as complete** (C-7g). The first
  version let a queued reload start while a group added by the previous one
  was still starting. The second reload then rolled a group that had never
  come up (`minReadyKept` failed in `rl_two`). Completion now waits until
  every slot the reload started or restarted is ready, backing off or failed.
- **Removed objects wait for live processes, not just definitions** (C-7d).
  A slot still running an old definition, e.g. one the operator is stopping,
  keeps the removed object in use after every *definition* has moved on.
  SPECIFICATION §9 step 6 said "no remaining group's definition"; it now
  says "and no live process".
- **Rolling batches are capped by `min_ready`** (C-7h), or a reload alone
  can take a critical group below its threshold.
- **New definitions are installed at the start**, right after the added
  objects are created, so a crash relaunch mid-reload is both safe and
  final (not rolled again).

### Not modelled

- Stages: the order removed groups stop and added groups start in, and the
  new stage order installed for shutdown (C-7e).
- `reload <group>` (C-7b), overlays (C-7f), rejected reloads (validation).
- Give-up and criticality firing during a reload; timing.

## How the models are tied to the code

The models are not only documents. `pinout-core`, the crate that holds
every decision pinout makes, is checked against them in three ways. The
details are in DESIGN.md §15.3 and TESTING.md §5.

- **Invariants.** Each invariant in the tables above is also a Rust check
  over the core's state (`crates/pinout-core/src/conform.rs` for the
  lifecycle model, `conform/reload.rs` and `conform/tap.rs` for the other
  two). The core's test harness runs them after every event.
- **Trace replay.** Traces of the models, written by
  `quint run --mbt --out-itf`, are replayed against the core: each model
  action becomes the events it stands for, and after each step the core's
  state, reduced to the model's variables, must equal the model's. A fixed
  set of traces is kept in the repository and replayed by `cargo test`:

  ```
  crates/pinout-core/tests/conformance/traces/          lc_*   5 configurations x 24
  crates/pinout-core/tests/conformance/traces/reload/   rl_*   5 configurations x 24
  crates/pinout-core/tests/conformance/traces/reload/pinned/   4 traces kept for the paths they take
  crates/pinout-core/tests/conformance/traces/tap/      tap_*  6 configurations x 24
  ```

  `cargo xtask replay` replays the fixed set. `cargo xtask replay --fresh
  <n>` draws `n` new traces per configuration and replays those, and
  `cargo xtask replay --regen` rebuilds the fixed set; both need `quint`.
  The configurations are repeated in `xtask/src/conformance.rs` and must be
  kept in step with the modules at the end of each model file.
- **Guided traces.** Plain random simulation of a model's `step` mostly
  ends in an early crash or shutdown, and seldom reaches a reload or an
  untap. The traces are therefore drawn from a *guided* step, written next
  to a copy of the model by `xtask`: the same actions of the same model,
  chosen with a bias towards bringing the application up and then
  exercising commands, faults and reloads. Every guided trace is a trace of
  the model.
- **Mutants.** Each mutant in the tables above, and four for the tap
  model (relaunching with the acknowledged settings, leaving messages to a
  dead process outstanding, an untap without `hold`, a tap step completing
  while a writer is out of reach), exists in the core as a
  `cfg(mutant = "<name>")` switch: 20 in all. `cargo xtask mutants` builds
  the core with each one switched on and runs the invariant and replay
  tests. A mutant an invariant catches in the model must fail them; the two
  that are harmless in the model (an exit during shutdown following the
  restart policy; rolling before removed groups have exited) must pass.
