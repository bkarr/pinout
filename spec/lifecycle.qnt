// -*- mode: Bluespec; -*-
/**
 * Model of pinout's application, stage and slot lifecycles and its
 * per-slot command scheduling.
 *
 * SPECIFICATION.md §6 (application lifecycle), §7.1 and §7.3 to §7.6
 * (instances, checks, stop, exits, backoff, give-up, criticality) and §8.6
 * (scheduling). REQUIREMENTS.md ST-2, ST-3, SO-4, P-6a, P-9c, P-10c, S-2,
 * S-4, S-4a, S-4b, S-5, S-6, C-2b, C-3, C-3a, C-3b, C-3c.
 *
 * Actors:
 *   - the supervisor: every action that changes slot or application state
 *     (dispatching commands, handling exit and readiness messages, starting
 *     and stopping stages, backoff timers);
 *   - the OS: a process crashes on its own, or dies after pinout stops it;
 *   - readiness checks: run asynchronously and report a result tagged with
 *     the generation they checked;
 *   - the operator: sends commands and shutdown.
 *
 * Exit and readiness messages reach the supervisor in any order.
 * Time is abstract: backoff, settle and timeouts are just "eventually".
 */
module lifecycle {
  const SLOTS: Set[int]
  const STAGE_OF: int -> int   // slot → stage index
  const NSTAGES: int
  const CRITICAL: Set[int]     // slots whose group is critical (S-5)
  const POLICY: str            // restart policy: "always" | "never"
  const GIVE_UP: int           // failures that make a slot failed (S-4a)
  const MAX_FAULTS: int        // crashes + failed readiness checks in a run
  const MAX_CMDS: int          // operator commands in a run

  type V = {
    app: str,                  // init | starting | running | stopping | exited
    stage: int,                // stage being started or stopped
    objects: bool,             // shared objects exist
    st: int -> str,            // idle starting ready stopping stopped backoff exited failed
    gen: int -> int,           // current generation of each slot
    after: int -> str,         // while stopping: stopped | launch | backoff | shutdown
    fails: int -> int,         // failures in the give-up window
    cur: int -> str,           // current command: none | stop | start | restart
    fifo: int -> List[str],    // pending commands per slot
    alive: Set[(int, int)],    // live OS processes (slot, generation)
    exits: Set[(int, int)],    // exits not yet handled by the supervisor
    readyMsgs: Set[(int, int, bool)],   // readiness results (slot, generation, ok)
    faults: int,
    cmds: int,
    // ghost state, for the invariants only; the supervisor never reads it
    intent: int -> str,        // run | stop: set by the last dispatched command
    checkedOk: Set[(int, int)],
    everReady: Set[int],       // slots that have been ready at least once
    launchAgainstIntent: bool,
    launchWhileStopping: bool,
    unexpectedExit: bool,
  }

  var v: V

  // ------------------------------------------------------------------ helpers

  pure def slotsOfStage(i: int): Set[int] = SLOTS.filter(s => STAGE_OF.get(s) == i)

  pure def setSt(x: V, s: int, state: str): V = { ...x, st: x.st.set(s, state) }

  // Launch a new generation of slot s (§7.2).
  pure def launch(x: V, s: int): V = {
    val g = x.gen.get(s) + 1
    {
      ...x,
      gen: x.gen.set(s, g),
      alive: x.alive.union(Set((s, g))),
      st: x.st.set(s, "starting"),
      launchAgainstIntent: x.launchAgainstIntent or x.intent.get(s) == "stop",
      launchWhileStopping: x.launchWhileStopping or x.app == "stopping" or x.app == "exited",
    }
  }

  pure def launchStage(x: V, i: int): V = slotsOfStage(i).fold(x, (acc, s) => launch(acc, s))

  // Orderly shutdown or abort (§6.3, C-3c): drop pending commands, abandon
  // current ones, and make every stop in progress final (no relaunch).
  pure def beginShutdown(x: V): V = {
    ...x,
    app: "stopping",
    stage: NSTAGES - 1,
    fifo: SLOTS.mapBy(_ => []),
    cur: SLOTS.mapBy(_ => "none"),
    after: SLOTS.mapBy(s => if (x.st.get(s) == "stopping") "shutdown" else x.after.get(s)),
  }

  // The slot gives up (S-4a, S-5).
  pure def toFailed(x: V, s: int): V = {
    val y = setSt(x, s, "failed")
    if (CRITICAL.contains(s) and y.app == "running") beginShutdown(y) else y
  }

  // A failure: backoff, or give up (S-4, S-4a, S-4c).
  pure def countFailure(x: V, s: int): V = {
    val n = x.fails.get(s) + 1
    val y = { ...x, fails: x.fails.set(s, n) }
    if (n >= GIVE_UP) toFailed(y, s) else setSt(y, s, "backoff")
  }

  // A failed start whose process is still running: stop it first, then
  // count the failure (P-10c). During startup it aborts (S-6).
  pure def failStart(x: V, s: int): V = {
    val y = { ...setSt(x, s, "stopping"), after: x.after.set(s, "backoff") }
    if (x.app == "starting") beginShutdown(y)
    else if (x.app == "stopping") { ...y, after: y.after.set(s, "shutdown") }
    else y
  }

  // The current generation of slot s has exited (§7.6).
  pure def exitCurrent(x: V, s: int): V = {
    val state = x.st.get(s)
    if (state == "stopping") {
      if (x.after.get(s) == "launch") launch(x, s)               // restart (P-9c)
      else if (x.after.get(s) == "backoff") countFailure(x, s)   // failed start
      else setSt(x, s, "stopped")                                // stop, shutdown
    } else if (state == "starting" or state == "ready") {
      if (x.app == "starting") beginShutdown(setSt(x, s, "exited"))   // S-6
      else if (x.app == "stopping") setSt(x, s, "stopped")            // no relaunch while stopping
      else if (POLICY == "never") toFailed(x, s)
      else countFailure(x, s)
    } else { ...x, unexpectedExit: true }
  }

  // A stage being stopped: stop every slot in it (§6.3 step 2).
  pure def stopSlot(x: V, s: int): V = {
    val state = x.st.get(s)
    if (state == "ready" or state == "starting")
      { ...setSt(x, s, "stopping"), after: x.after.set(s, "shutdown") }
    else if (state == "stopping") { ...x, after: x.after.set(s, "shutdown") }
    else setSt(x, s, "stopped")   // idle, backoff (timer cancelled), exited, failed
  }

  // Run a dispatched command (§8.5, §8.6).
  pure def doOp(x: V, s: int, op: str): V = {
    val state = x.st.get(s)
    if (op == "stop") {
      if (state == "ready" or state == "starting")
        { ...setSt(x, s, "stopping"), after: x.after.set(s, "stopped"), cur: x.cur.set(s, "stop") }
      else if (state == "stopping")
        { ...x, after: x.after.set(s, "stopped"), cur: x.cur.set(s, "stop") }
      else setSt(x, s, "stopped")                // backoff cancelled; already done
    } else if (op == "start") {
      if (state == "stopped" or state == "exited" or state == "failed") {
        val y = launch(x, s)
        { ...y, cur: y.cur.set(s, "start") }
      } else x                                   // already running or restarting
    } else {                                     // restart: bypasses backoff (S-4b)
      val y = { ...x, fails: x.fails.set(s, 0), cur: x.cur.set(s, "restart") }
      if (state == "ready" or state == "starting" or state == "stopping")
        { ...setSt(y, s, "stopping"), after: y.after.set(s, "launch") }
      else launch(y, s)
    }
  }

  // ------------------------------------------------------------------ guards

  pure def curAlive(x: V, s: int): bool = x.alive.contains((s, x.gen.get(s)))

  pure def canCheck(x: V, s: int): bool = all {
    x.st.get(s) == "starting",
    curAlive(x, s),
    not(x.readyMsgs.exists(m => m._1 == s and m._2 == x.gen.get(s))),
  }

  pure def canDie(x: V, s: int): bool = x.st.get(s) == "stopping" and curAlive(x, s)

  pure def canFire(x: V, s: int): bool = x.st.get(s) == "backoff" and x.app == "running"

  pure def canDispatch(x: V, s: int): bool = all {
    x.app == "running",
    x.cur.get(s) == "none",
    x.fifo.get(s).length() > 0,
  }

  pure def canOpDone(x: V, s: int): bool = {
    val c = x.cur.get(s)
    val state = x.st.get(s)
    or {
      c == "stop" and state == "stopped",
      (c == "start" or c == "restart") and Set("ready", "backoff", "failed").contains(state),
    }
  }

  pure def canStageReady(x: V): bool =
    x.app == "starting" and slotsOfStage(x.stage).forall(s => x.st.get(s) == "ready")

  pure def needsStop(x: V, s: int): bool =
    not(x.st.get(s) == "stopped" or (x.st.get(s) == "stopping" and x.after.get(s) == "shutdown"))

  pure def canStopStage(x: V): bool =
    x.app == "stopping" and slotsOfStage(x.stage).exists(s => needsStop(x, s))

  pure def canStageStopped(x: V): bool =
    x.app == "stopping" and slotsOfStage(x.stage).forall(s => x.st.get(s) == "stopped")

  // ------------------------------------------------------------------- init

  action init = v' = {
    app: "init", stage: 0, objects: false,
    st: SLOTS.mapBy(_ => "idle"),
    gen: SLOTS.mapBy(_ => 0),
    after: SLOTS.mapBy(_ => "stopped"),
    fails: SLOTS.mapBy(_ => 0),
    cur: SLOTS.mapBy(_ => "none"),
    fifo: SLOTS.mapBy(_ => []),
    alive: Set(), exits: Set(), readyMsgs: Set(),
    faults: 0, cmds: 0,
    intent: SLOTS.mapBy(_ => "run"),
    checkedOk: Set(),
    everReady: Set(),
    launchAgainstIntent: false, launchWhileStopping: false, unexpectedExit: false,
  }

  // ------------------------------------------------------- application level

  // Create objects (SO-4), then launch the first stage (ST-2).
  action createObjects = all {
    v.app == "init",
    v' = launchStage({ ...v, objects: true, app: "starting", stage: 0 }, 0),
  }

  // Stage ready: launch the next one, or the application is running.
  action stageReady = all {
    canStageReady(v),
    v' = if (v.stage + 1 == NSTAGES) { ...v, app: "running" }
         else launchStage({ ...v, stage: v.stage + 1 }, v.stage + 1),
  }

  action stopStage = all {
    canStopStage(v),
    v' = slotsOfStage(v.stage).fold(v, (acc, s) => stopSlot(acc, s)),
  }

  // Stage stopped: stop the one below, or destroy objects and exit (ST-3, SO-4).
  action stageStopped = all {
    canStageStopped(v),
    v' = if (v.stage == 0) { ...v, app: "exited", objects: false }
         else { ...v, stage: v.stage - 1 },
  }

  // ------------------------------------------------------------- slot level

  action onExit = all {
    v.exits.size() > 0,
    nondet m = v.exits.oneOf()
    val x = { ...v, exits: v.exits.exclude(Set(m)) }
    v' = if (m._2 == v.gen.get(m._1)) exitCurrent(x, m._1) else x,   // stale: ignore
  }

  action onReady = all {
    v.readyMsgs.size() > 0,
    nondet m = v.readyMsgs.oneOf()
    val s = m._1
    val x = { ...v, readyMsgs: v.readyMsgs.exclude(Set(m)) }
    v' = if (m._2 == x.gen.get(s) and x.st.get(s) == "starting")
           (if (m._3) { ...setSt(x, s, "ready"), everReady: x.everReady.union(Set(s)) }
            else failStart(x, s))
         else x,                                                     // stale: ignore
  }

  action backoffFire(s: int): bool = all { canFire(v, s), v' = launch(v, s) }

  action dispatch(s: int): bool = all {
    canDispatch(v, s),
    val op = v.fifo.get(s).head()
    val x = {
      ...v,
      fifo: v.fifo.set(s, v.fifo.get(s).tail()),
      intent: v.intent.set(s, if (op == "stop") "stop" else "run"),
    }
    v' = doOp(x, s, op),
  }

  action opDone(s: int): bool = all { canOpDone(v, s), v' = { ...v, cur: v.cur.set(s, "none") } }

  // --------------------------------------------------------- the environment

  action check(s: int, ok: bool): bool = all {
    canCheck(v, s),
    ok or v.faults < MAX_FAULTS,
    val g = v.gen.get(s)
    v' = {
      ...v,
      readyMsgs: v.readyMsgs.union(Set((s, g, ok))),
      checkedOk: if (ok) v.checkedOk.union(Set((s, g))) else v.checkedOk,
      faults: if (ok) v.faults else v.faults + 1,
    },
  }

  action crash(s: int): bool = all {
    v.faults < MAX_FAULTS,
    curAlive(v, s),
    v.st.get(s) != "stopping",
    val p = (s, v.gen.get(s))
    v' = { ...v, alive: v.alive.exclude(Set(p)), exits: v.exits.union(Set(p)), faults: v.faults + 1 },
  }

  action die(s: int): bool = all {
    canDie(v, s),
    val p = (s, v.gen.get(s))
    v' = { ...v, alive: v.alive.exclude(Set(p)), exits: v.exits.union(Set(p)) },
  }

  // Merging (C-3b): drop a command equal to the current one or the last pending.
  action command(s: int, op: str): bool = all {
    v.app == "running",
    v.cmds < MAX_CMDS,
    val l = v.fifo.get(s)
    val dup = op == v.cur.get(s) or (l.length() > 0 and l[l.length() - 1] == op)
    v' = { ...v, cmds: v.cmds + 1, fifo: if (dup) v.fifo else v.fifo.set(s, l.append(op)) },
  }

  action shutdown = all {
    v.app == "running" or v.app == "starting",
    v' = beginShutdown(v),
  }

  action stutter = all { v.app == "exited", v' = v }

  action step = any {
    createObjects, stageReady, stopStage, stageStopped,
    onExit, onReady, shutdown, stutter,
    nondet s = SLOTS.oneOf()
    any {
      backoffFire(s), dispatch(s), opDone(s), crash(s), die(s),
      check(s, true), check(s, false),
      nondet op = Set("stop", "start", "restart").oneOf()
      command(s, op),
    },
  }

  // -------------------------------------------------------------- invariants

  // P-10c: never two live processes of one slot.
  val atMostOneLive: bool =
    SLOTS.forall(s => v.alive.filter(p => p._1 == s).size() <= 1)

  // SO-4: objects exist whenever any process of the application runs.
  val objectsWhileAlive: bool = v.alive.size() > 0 implies v.objects

  // ST-2: a slot is launched only after every slot of every earlier stage has
  // been ready; and the application runs only once every slot has been ready.
  val startupOrder: bool = all {
    SLOTS.forall(s => v.gen.get(s) > 0 implies
      SLOTS.forall(t => STAGE_OF.get(t) < STAGE_OF.get(s) implies v.everReady.contains(t))),
    v.app == "running" implies v.everReady == SLOTS,
  }

  // ST-3: a stage stops only after every stage above it has fully stopped.
  val shutdownOrder: bool = v.app == "stopping" implies
    SLOTS.forall(s => STAGE_OF.get(s) > v.stage implies
      (v.st.get(s) == "stopped" and not(v.alive.exists(p => p._1 == s))))

  // C-2b: a slot whose last command was stop is never launched by policy.
  val noLaunchAgainstIntent: bool = not(v.launchAgainstIntent)

  // C-3c, §6.3: nothing is launched once shutdown has begun.
  val noLaunchWhileStopping: bool = not(v.launchWhileStopping)

  // Every exit of the current generation arrives in a state that expects it.
  val noUnexpectedExit: bool = not(v.unexpectedExit)

  // Generations: a slot is ready only if a check of *this* generation passed.
  val readyMeansChecked: bool =
    SLOTS.forall(s => v.st.get(s) == "ready" implies v.checkedOk.contains((s, v.gen.get(s))))

  // A ready or starting slot's process is alive, or its exit is on the way.
  val runningIsReal: bool = SLOTS.forall(s =>
    Set("ready", "starting", "stopping").contains(v.st.get(s)) implies
      (curAlive(v, s) or v.exits.contains((s, v.gen.get(s)))))

  // A slot with no running state has no process.
  val idleIsDead: bool = SLOTS.forall(s =>
    Set("idle", "stopped", "backoff", "exited", "failed").contains(v.st.get(s)) implies
      not(v.alive.exists(p => p._1 == s)))

  // S-4a: a slot in backoff hasn't reached the give-up count.
  val giveUpBound: bool = SLOTS.forall(s => v.st.get(s) == "backoff" implies v.fails.get(s) < GIVE_UP)

  // S-5: a failed critical slot means the application is shutting down.
  val criticalShutsDown: bool =
    CRITICAL.exists(s => v.st.get(s) == "failed") implies v.app != "running"

  // After exit: no processes, no objects, every slot stopped.
  val exitedClean: bool = v.app == "exited" implies all {
    v.alive.size() == 0,
    not(v.objects),
    SLOTS.forall(s => v.st.get(s) == "stopped"),
  }

  // Running with nothing to do: waiting for the operator or a crash.
  val quiescent: bool = all {
    v.app == "running",
    v.exits.size() == 0,
    v.readyMsgs.size() == 0,
    SLOTS.forall(s => all {
      Set("ready", "stopped", "exited", "failed").contains(v.st.get(s)),
      v.cur.get(s) == "none",
      v.fifo.get(s).length() == 0,
    }),
  }

  // No stall: the run is over, idle by design, or the supervisor, the OS or a
  // check can still act. Operator actions and crashes are excluded, so they
  // can't mask a stall (e.g. a stop waiting for an exit that never comes).
  val canProgress: bool = or {
    v.app == "exited",
    quiescent,
    v.app == "init",
    canStageReady(v), canStopStage(v), canStageStopped(v),
    v.exits.size() > 0,
    v.readyMsgs.size() > 0,
    SLOTS.exists(s => or {
      canCheck(v, s), canDie(v, s), canFire(v, s), canDispatch(v, s), canOpDone(v, s),
    }),
  }

  val safety: bool = all {
    atMostOneLive, objectsWhileAlive, startupOrder, shutdownOrder,
    noLaunchAgainstIntent, noLaunchWhileStopping, noUnexpectedExit,
    readyMeansChecked, runningIsReal, idleIsDead, giveUpBound,
    criticalShutsDown, exitedClean, canProgress,
  }
}

// ------------------------------------------------------------ configurations

// One slot, one stage: commands, crashes and checks interleaving.
module lc_one {
  import lifecycle(
    SLOTS = Set(0), STAGE_OF = Map(0 -> 0), NSTAGES = 1, CRITICAL = Set(),
    POLICY = "always", GIVE_UP = 2, MAX_FAULTS = 2, MAX_CMDS = 3,
  ).*
}

// Two stages of one slot each.
module lc_stages {
  import lifecycle(
    SLOTS = Set(0, 1), STAGE_OF = Map(0 -> 0, 1 -> 1), NSTAGES = 2, CRITICAL = Set(),
    POLICY = "always", GIVE_UP = 2, MAX_FAULTS = 2, MAX_CMDS = 2,
  ).*
}

// A critical slot that gives up on its first failure.
module lc_critical {
  import lifecycle(
    SLOTS = Set(0, 1), STAGE_OF = Map(0 -> 0, 1 -> 1), NSTAGES = 2, CRITICAL = Set(0),
    POLICY = "always", GIVE_UP = 1, MAX_FAULTS = 2, MAX_CMDS = 2,
  ).*
}

// Restart policy never.
module lc_never {
  import lifecycle(
    SLOTS = Set(0, 1), STAGE_OF = Map(0 -> 0, 1 -> 1), NSTAGES = 2, CRITICAL = Set(1),
    POLICY = "never", GIVE_UP = 2, MAX_FAULTS = 2, MAX_CMDS = 2,
  ).*
}

// Two slots in the upper stage. Larger state space.
module lc_wide {
  import lifecycle(
    SLOTS = Set(0, 1, 2), STAGE_OF = Map(0 -> 0, 1 -> 1, 2 -> 1), NSTAGES = 2, CRITICAL = Set(),
    POLICY = "always", GIVE_UP = 2, MAX_FAULTS = 2, MAX_CMDS = 2,
  ).*
}
