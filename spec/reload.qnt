// -*- mode: Bluespec; -*-
/**
 * Model of pinout's live reload: applying a new configuration to a running
 * application.
 *
 * SPECIFICATION.md §9 (with §7.7 rolling restart and scaling, §6.3
 * shutdown). REQUIREMENTS.md C-7, C-7a, C-7c, C-7d, P-9a, P-9c, S-5a, S-9.
 *
 * A reload walks through its steps as supervisor actions:
 *   begin   create added objects; install the new definitions of kept groups
 *   remove  stop removed groups, wait until they've exited
 *   roll    rolling restart of slots still running an old definition, in
 *           batches; each batch ready (or backed off) before the next
 *   scale   create or delete slots of kept groups to the new counts
 *   add     install and start added groups
 *   destroy destroy removed objects once nothing uses them
 * Meanwhile processes crash and are relaunched (always with the installed
 * definition), the operator stops and starts slots, asks for more reloads
 * (queued: one reload at a time) and may shut down.
 *
 * Each configuration's group definitions are abstracted to a version
 * number, the set of objects its processes use, and an instance count.
 * Stages and stage order are not modelled (see README).
 */
module reload {
  type Def = { ver: int, uses: Set[str], count: int }
  type Cfg = { objs: Set[str], groups: Set[str], defs: str -> Def }
  type Slot = (str, int)
  type Proc = { g: str, i: int, gen: int, uses: Set[str] }

  const GROUPS: Set[str]
  const MAXC: int              // slots per group: indices 0 .. MAXC-1
  const CFGS: List[Cfg]        // CFGS[0] at startup; each reload applies the next
  const BATCH: int             // rolling restart batch size (P-9a)
  const MIN_READY: int         // critical = { min_ready } of every group (S-5a)
  const MAX_FAULTS: int
  const MAX_CMDS: int

  val SLOTS: Set[Slot] = tuples(GROUPS, 0.to(MAXC - 1))

  type V = {
    app: str,                  // starting | running | stopping | exited
    objs: Set[str],            // objects that exist
    instGroups: Set[str],      // groups installed
    inst: str -> Def,          // installed definition (meaningful for instGroups)
    cfgIx: int,                // configuration applied, or being applied
    phase: str,                // none | remove | removing | roll | scale | add | destroy
    pending: bool,             // another reload is queued
    st: Slot -> str,           // absent starting ready stopping stopped backoff
    after: Slot -> str,        // while stopping: stopped | launch | delete
    ver: Slot -> int,          // version of the definition the slot was launched with
    gen: Slot -> int,
    inRoll: Set[Slot],         // slots of the current rolling batches
    alive: Set[Proc],
    exits: Set[(str, int, int)],
    faults: int,
    cmds: int,
    // ghost state, for the invariants only
    launchWhileStopping: bool,
    deletedKept: bool,         // a slot that the new config keeps was deleted
    unexpectedExit: bool,
  }

  var v: V

  // ------------------------------------------------------------------ helpers

  pure def imin(a: int, b: int): int = if (a < b) a else b
  pure def imax(a: int, b: int): int = if (a > b) a else b

  pure def slotsOf(g: str): Set[Slot] = SLOTS.filter(sl => sl._1 == g)

  pure def cfg(x: V): Cfg = CFGS[x.cfgIx]

  pure def setSt(x: V, sl: Slot, s: str): V = { ...x, st: x.st.set(sl, s) }

  pure def curAlive(x: V, sl: Slot): bool =
    x.alive.exists(p => p.g == sl._1 and p.i == sl._2 and p.gen == x.gen.get(sl))

  // Launch with the installed definition of the slot's group.
  pure def launch(x: V, sl: Slot): V = {
    val g = sl._1
    val n = x.gen.get(sl) + 1
    {
      ...x,
      gen: x.gen.set(sl, n),
      ver: x.ver.set(sl, x.inst.get(g).ver),
      alive: x.alive.union(Set({ g: g, i: sl._2, gen: n, uses: x.inst.get(g).uses })),
      st: x.st.set(sl, "starting"),
      launchWhileStopping: x.launchWhileStopping or x.app != "running" and x.app != "starting",
    }
  }

  // Stop a slot; `aft` says what happens once it has exited.
  pure def stopSlot(x: V, sl: Slot, aft: str): V = {
    val s = x.st.get(sl)
    val y = if (aft == "delete" and sl._2 < (if (cfg(x).groups.contains(sl._1)) cfg(x).defs.get(sl._1).count else 0))
              { ...x, deletedKept: true } else x
    if (s == "starting" or s == "ready" or s == "stopping")
      { ...setSt(y, sl, "stopping"), after: y.after.set(sl, aft) }
    else if (s == "absent") y
    else setSt(y, sl, if (aft == "delete") "absent" else "stopped")   // backoff, stopped
  }

  // Slots running a definition older than the installed one (to be rolled).
  pure def stale(x: V, g: str): Set[Slot] = slotsOf(g).filter(sl =>
    Set("starting", "ready").contains(x.st.get(sl)) and x.ver.get(sl) != x.inst.get(g).ver)

  pure def activeRoll(x: V, g: str): Set[Slot] =
    x.inRoll.filter(sl => sl._1 == g and Set("stopping", "starting").contains(x.st.get(sl)))

  pure def existing(x: V, g: str): Set[Slot] = slotsOf(g).filter(sl => x.st.get(sl) != "absent")

  pure def readyCount(x: V, g: str): int = slotsOf(g).filter(sl => x.st.get(sl) == "ready").size()

  // Batch size, capped so a rolling restart keeps min_ready instances up.
  pure def effBatch(x: V, g: str): int =
    imax(1, imin(BATCH, existing(x, g).size() - MIN_READY))

  // Objects of the current config that nothing uses any more.
  pure def destroyable(x: V): Set[str] = x.objs.exclude(cfg(x).objs).filter(o => and {
    not(x.alive.exists(p => p.uses.contains(o))),
    not(x.instGroups.exists(g => x.inst.get(g).uses.contains(o))),
  })

  // Begin applying CFGS[cfgIx + 1]: create added objects, install kept groups.
  pure def beginReload(x: V): V = {
    val n = x.cfgIx + 1
    val c = CFGS[n]
    val kept = x.instGroups.intersect(c.groups)
    {
      ...x,
      cfgIx: n,
      objs: x.objs.union(c.objs),
      inst: GROUPS.mapBy(g => if (kept.contains(g)) c.defs.get(g) else x.inst.get(g)),
      phase: "remove",
      inRoll: Set(),
    }
  }

  // ------------------------------------------------------------------ guards

  pure def canReady(x: V, sl: Slot): bool = x.st.get(sl) == "starting" and curAlive(x, sl)
  pure def canDie(x: V, sl: Slot): bool = x.st.get(sl) == "stopping" and curAlive(x, sl)
  pure def canFire(x: V, sl: Slot): bool = x.st.get(sl) == "backoff" and x.app == "running"

  pure def canStartupDone(x: V): bool = x.app == "starting" and
    x.instGroups.forall(g => slotsOf(g).forall(sl =>
      sl._2 < x.inst.get(g).count implies x.st.get(sl) == "ready"))

  pure def canRemoveDone(x: V): bool = x.phase == "removing" and
    SLOTS.forall(sl => x.instGroups.contains(sl._1) or x.st.get(sl) == "absent")

  pure def canRollStep(x: V, g: str): bool = all {
    x.phase == "roll",
    x.instGroups.contains(g),
    activeRoll(x, g).size() == 0,
    stale(x, g).filter(sl => x.st.get(sl) == "ready").size() > 0,
  }

  pure def canRollDone(x: V): bool = x.phase == "roll" and
    x.instGroups.forall(g => stale(x, g).size() == 0 and activeRoll(x, g).size() == 0)

  // A reload completes only once removed objects are gone and every slot it
  // started or restarted has come up (or backed off): a queued reload, and
  // the reply to the operator, see the result, not a half-started group.
  pure def canDestroyDone(x: V): bool = x.phase == "destroy" and x.objs == cfg(x).objs and
    SLOTS.forall(sl => x.st.get(sl) != "starting" and
      not(x.st.get(sl) == "stopping" and x.after.get(sl) == "launch"))

  pure def canFinish(x: V): bool = x.app == "stopping" and x.alive.size() == 0 and
    SLOTS.forall(sl => Set("stopped", "absent").contains(x.st.get(sl)))

  // ------------------------------------------------------------------- init

  action init = {
    val c = CFGS[0]
    val x0: V = {
      app: "starting",
      objs: c.objs,
      instGroups: c.groups,
      inst: c.defs,
      cfgIx: 0,
      phase: "none",
      pending: false,
      st: SLOTS.mapBy(_ => "absent"),
      after: SLOTS.mapBy(_ => "stopped"),
      ver: SLOTS.mapBy(_ => -1),
      gen: SLOTS.mapBy(_ => 0),
      inRoll: Set(),
      alive: Set(),
      exits: Set(),
      faults: 0,
      cmds: 0,
      launchWhileStopping: false,
      deletedKept: false,
      unexpectedExit: false,
    }
    v' = SLOTS.filter(sl => c.groups.contains(sl._1) and sl._2 < c.defs.get(sl._1).count)
              .fold(x0, (acc, sl) => launch(acc, sl))
  }

  action startupDone = all { canStartupDone(v), v' = { ...v, app: "running" } }

  // ---------------------------------------------------------- slot lifecycle

  action ready(sl: Slot): bool = all { canReady(v, sl), v' = setSt(v, sl, "ready") }

  action crash(sl: Slot): bool = all {
    v.app == "running",
    v.faults < MAX_FAULTS,
    curAlive(v, sl),
    v.st.get(sl) != "stopping",
    val p = { g: sl._1, i: sl._2, gen: v.gen.get(sl), uses: v.alive.filter(q =>
              q.g == sl._1 and q.i == sl._2 and q.gen == v.gen.get(sl)).fold(Set(), (a, q) => q.uses) }
    v' = { ...v, alive: v.alive.exclude(Set(p)), exits: v.exits.union(Set((sl._1, sl._2, p.gen))),
           faults: v.faults + 1 },
  }

  action die(sl: Slot): bool = all {
    canDie(v, sl),
    val ps = v.alive.filter(q => q.g == sl._1 and q.i == sl._2 and q.gen == v.gen.get(sl))
    v' = { ...v, alive: v.alive.exclude(ps), exits: v.exits.union(Set((sl._1, sl._2, v.gen.get(sl)))) },
  }

  action onExit = all {
    v.exits.size() > 0,
    nondet m = v.exits.oneOf()
    val sl = (m._1, m._2)
    val x = { ...v, exits: v.exits.exclude(Set(m)) }
    val s = x.st.get(sl)
    v' = if (m._3 != x.gen.get(sl)) x
         else if (s == "stopping") {
           val a = x.after.get(sl)
           if (a == "launch" and x.app == "running" and x.instGroups.contains(sl._1)) launch(x, sl)
           else if (a == "delete") setSt(x, sl, "absent")
           else setSt(x, sl, "stopped")
         }
         else if (s == "starting" or s == "ready")
           setSt(x, sl, if (x.app == "running") "backoff" else "stopped")
         else { ...x, unexpectedExit: true },
  }

  // Backoff over: relaunch, unless the slot no longer belongs to the config.
  action backoffFire(sl: Slot): bool = all {
    canFire(v, sl),
    v' = if (v.instGroups.contains(sl._1) and sl._2 < v.inst.get(sl._1).count) launch(v, sl)
         else setSt(v, sl, "absent"),
  }

  // ---------------------------------------------------------------- operator

  action stopCmd(sl: Slot): bool = all {
    v.app == "running",
    v.cmds < MAX_CMDS,
    Set("starting", "ready", "backoff").contains(v.st.get(sl)) or
      (v.st.get(sl) == "stopping" and v.after.get(sl) == "launch"),
    v' = { ...stopSlot(v, sl, "stopped"), cmds: v.cmds + 1 },
  }

  action startCmd(sl: Slot): bool = all {
    v.app == "running",
    v.cmds < MAX_CMDS,
    v.st.get(sl) == "stopped",
    v.instGroups.contains(sl._1),
    sl._2 < v.inst.get(sl._1).count,
    v' = { ...launch(v, sl), cmds: v.cmds + 1 },
  }

  // One reload at a time; requests during a reload are merged into one.
  action reloadCmd = all {
    v.app == "running",
    v.cfgIx + 1 < CFGS.length(),
    not(v.pending),
    v' = if (v.phase == "none") beginReload(v) else { ...v, pending: true },
  }

  action shutdown = all {
    v.app == "running",
    v' = { ...SLOTS.fold(v, (acc, sl) => stopSlot(acc, sl, "stopped")),
           app: "stopping", phase: "none", pending: false, inRoll: Set() },
  }

  action finishShutdown = all {
    canFinish(v),
    v' = { ...v, app: "exited", objs: Set() },
  }

  // ------------------------------------------------------------ reload steps

  action reloadRemove = all {
    v.phase == "remove",
    val removed = v.instGroups.exclude(cfg(v).groups)
    val x = SLOTS.filter(sl => removed.contains(sl._1)).fold(v, (acc, sl) => stopSlot(acc, sl, "delete"))
    v' = { ...x, instGroups: v.instGroups.intersect(cfg(v).groups), phase: "removing" },
  }

  action removeDone = all { canRemoveDone(v), v' = { ...v, phase: "roll" } }

  action rollStep(g: str): bool = all {
    canRollStep(v, g),
    val cand = stale(v, g).filter(sl => v.st.get(sl) == "ready")
    val k = imin(effBatch(v, g), cand.size())
    nondet batch = cand.powerset().filter(b => b.size() == k).oneOf()
    val x = batch.fold(v, (acc, sl) => stopSlot(acc, sl, "launch"))
    v' = { ...x, inRoll: v.inRoll.filter(sl => sl._1 != g).union(batch) },
  }

  action rollDone = all { canRollDone(v), v' = { ...v, phase: "scale", inRoll: Set() } }

  // Scale kept groups: start missing slots, delete surplus ones (S-9).
  action reloadScale = all {
    v.phase == "scale",
    val x = SLOTS.filter(sl => v.instGroups.contains(sl._1)).fold(v, (acc, sl) =>
      if (sl._2 < acc.inst.get(sl._1).count)
        (if (acc.st.get(sl) == "absent") launch(acc, sl) else acc)
      else stopSlot(acc, sl, "delete"))
    v' = { ...x, phase: "add" },
  }

  action reloadAdd = all {
    v.phase == "add",
    val added = cfg(v).groups.exclude(v.instGroups)
    val x = {
      ...v,
      instGroups: v.instGroups.union(added),
      inst: GROUPS.mapBy(g => if (added.contains(g)) cfg(v).defs.get(g) else v.inst.get(g)),
    }
    val y = SLOTS.filter(sl => added.contains(sl._1) and sl._2 < x.inst.get(sl._1).count)
                 .fold(x, (acc, sl) => launch(acc, sl))
    v' = { ...y, phase: "destroy" },
  }

  action destroyObj = all {
    v.phase == "destroy",
    destroyable(v).size() > 0,
    nondet o = destroyable(v).oneOf()
    v' = { ...v, objs: v.objs.exclude(Set(o)) },
  }

  // Reload complete; start the queued one, if any.
  action destroyDone = all {
    canDestroyDone(v),
    v' = if (v.pending and v.cfgIx + 1 < CFGS.length()) { ...beginReload(v), pending: false }
         else { ...v, phase: "none", pending: false },
  }

  action stutter = all { v.app == "exited", v' = v }

  action step = any {
    startupDone, onExit, reloadCmd, shutdown, finishShutdown,
    reloadRemove, removeDone, rollDone, reloadScale, reloadAdd, destroyObj, destroyDone,
    stutter,
    nondet g = GROUPS.oneOf()
    rollStep(g),
    nondet sl = SLOTS.oneOf()
    any { ready(sl), crash(sl), die(sl), backoffFire(sl), stopCmd(sl), startCmd(sl) },
  }

  // -------------------------------------------------------------- invariants

  // C-7d: every live process's objects exist.
  val objectsForLive: bool = v.alive.forall(p => p.uses.subseteq(v.objs))

  // C-7d: whatever is installed can be launched: its objects exist.
  val objectsForInstalled: bool = v.app != "exited" implies
    v.instGroups.forall(g => v.inst.get(g).uses.subseteq(v.objs))

  // A process of a group that's no longer installed is on its way out.
  val removedGroupsStopping: bool =
    v.alive.forall(p => v.instGroups.contains(p.g) or v.st.get((p.g, p.i)) == "stopping")

  // P-9a: no more than one batch of a group is being restarted at a time.
  val batchBound: bool = v.instGroups.forall(g => activeRoll(v, g).size() <= effBatch(v, g))

  // S-5a: without failures or operator stops, a rolling restart keeps at
  // least min_ready instances of every group ready.
  val minReadyKept: bool = (v.phase == "roll" and v.faults == 0 and v.cmds == 0) implies
    v.instGroups.forall(g => readyCount(v, g) >= imin(MIN_READY, existing(v, g).size()))

  // P-9c: slots the new configuration keeps are restarted in place, never deleted.
  val slotsKept: bool = not(v.deletedKept)

  val noLaunchWhileStopping: bool = not(v.launchWhileStopping)

  val noUnexpectedExit: bool = not(v.unexpectedExit)

  // Settled: running, no reload in progress, nothing in transition.
  val settled: bool = all {
    v.app == "running",
    v.phase == "none",
    v.exits.size() == 0,
    SLOTS.forall(sl => Set("absent", "ready", "stopped").contains(v.st.get(sl))),
  }

  // Once settled (and without operator stops), the application is exactly
  // the configuration: its objects, its groups, their counts and versions.
  val converged: bool = (settled and v.cmds == 0) implies all {
    v.objs == cfg(v).objs,
    v.instGroups == cfg(v).groups,
    SLOTS.forall(sl => {
      val want = cfg(v).groups.contains(sl._1) and sl._2 < cfg(v).defs.get(sl._1).count
      if (want) v.st.get(sl) == "ready" and v.ver.get(sl) == cfg(v).defs.get(sl._1).ver
      else v.st.get(sl) == "absent"
    }),
  }

  val exitedClean: bool = v.app == "exited" implies (v.alive.size() == 0 and v.objs == Set())

  // No stall: the run is over, settled, or the supervisor or the OS can act
  // (operator actions and crashes excluded).
  val canProgress: bool = or {
    v.app == "exited",
    settled,
    canStartupDone(v), canRemoveDone(v), canRollDone(v), canDestroyDone(v), canFinish(v),
    v.phase == "remove", v.phase == "scale", v.phase == "add",
    v.phase == "destroy" and destroyable(v).size() > 0,
    GROUPS.exists(g => canRollStep(v, g)),
    v.exits.size() > 0,
    SLOTS.exists(sl => canReady(v, sl) or canDie(v, sl) or canFire(v, sl)),
  }

  val safety: bool = all {
    objectsForLive, objectsForInstalled, removedGroupsStopping, batchBound,
    minReadyKept, slotsKept, noLaunchWhileStopping, noUnexpectedExit,
    converged, exitedClean, canProgress,
  }
}

// ------------------------------------------------------------ configurations

// Group a changes and moves from q2 to q3; b (on q2) is removed; c (on q3) is
// added; q2 is removed and q3 added.
module rl_change {
  import reload(
    GROUPS = Set("a", "b", "c"),
    MAXC = 2,
    CFGS = [
      { objs: Set("q1", "q2"), groups: Set("a", "b"), defs: Map(
          "a" -> { ver: 0, uses: Set("q1", "q2"), count: 2 },
          "b" -> { ver: 0, uses: Set("q2"), count: 1 },
          "c" -> { ver: 0, uses: Set(), count: 0 }) },
      { objs: Set("q1", "q3"), groups: Set("a", "c"), defs: Map(
          "a" -> { ver: 1, uses: Set("q1", "q3"), count: 2 },
          "b" -> { ver: 0, uses: Set(), count: 0 },
          "c" -> { ver: 0, uses: Set("q3"), count: 1 }) },
    ],
    BATCH = 2, MIN_READY = 1, MAX_FAULTS = 1, MAX_CMDS = 1,
  ).*
}

// Two reloads: the change above, then a count-only change (a: 2 → 1, c: 1 → 2).
// The second may be requested while the first is in progress.
module rl_two {
  import reload(
    GROUPS = Set("a", "b", "c"),
    MAXC = 2,
    CFGS = [
      { objs: Set("q1", "q2"), groups: Set("a", "b"), defs: Map(
          "a" -> { ver: 0, uses: Set("q1", "q2"), count: 2 },
          "b" -> { ver: 0, uses: Set("q2"), count: 1 },
          "c" -> { ver: 0, uses: Set(), count: 0 }) },
      { objs: Set("q1", "q3"), groups: Set("a", "c"), defs: Map(
          "a" -> { ver: 1, uses: Set("q1", "q3"), count: 2 },
          "b" -> { ver: 0, uses: Set(), count: 0 },
          "c" -> { ver: 0, uses: Set("q3"), count: 1 }) },
      { objs: Set("q1", "q3"), groups: Set("a", "c"), defs: Map(
          "a" -> { ver: 1, uses: Set("q1", "q3"), count: 1 },
          "b" -> { ver: 0, uses: Set(), count: 0 },
          "c" -> { ver: 0, uses: Set("q3"), count: 2 }) },
    ],
    BATCH = 2, MIN_READY = 1, MAX_FAULTS = 1, MAX_CMDS = 0,
  ).*
}

// Rolling restart of a 3-slot group, batch 1, with a crash and an operator stop.
module rl_roll {
  import reload(
    GROUPS = Set("a"),
    MAXC = 3,
    CFGS = [
      { objs: Set("q1"), groups: Set("a"), defs: Map("a" -> { ver: 0, uses: Set("q1"), count: 3 }) },
      { objs: Set("q1"), groups: Set("a"), defs: Map("a" -> { ver: 1, uses: Set("q1"), count: 3 }) },
    ],
    BATCH = 1, MIN_READY = 2, MAX_FAULTS = 1, MAX_CMDS = 1,
  ).*
}

// rl_roll with two operator commands. Every other configuration has
// MAX_CMDS <= 1, and startCmd needs a slot that a stopCmd has already
// stopped, so this is the only one in which startCmd can fire.
module rl_cmds {
  import reload(
    GROUPS = Set("a"),
    MAXC = 3,
    CFGS = [
      { objs: Set("q1"), groups: Set("a"), defs: Map("a" -> { ver: 0, uses: Set("q1"), count: 3 }) },
      { objs: Set("q1"), groups: Set("a"), defs: Map("a" -> { ver: 1, uses: Set("q1"), count: 3 }) },
    ],
    BATCH = 1, MIN_READY = 2, MAX_FAULTS = 1, MAX_CMDS = 2,
  ).*
}

// rl_two with two faults and an operator command. Larger state space.
module rl_full {
  import reload(
    GROUPS = Set("a", "b", "c"),
    MAXC = 2,
    CFGS = [
      { objs: Set("q1", "q2"), groups: Set("a", "b"), defs: Map(
          "a" -> { ver: 0, uses: Set("q1", "q2"), count: 2 },
          "b" -> { ver: 0, uses: Set("q2"), count: 1 },
          "c" -> { ver: 0, uses: Set(), count: 0 }) },
      { objs: Set("q1", "q3"), groups: Set("a", "c"), defs: Map(
          "a" -> { ver: 1, uses: Set("q1", "q3"), count: 2 },
          "b" -> { ver: 0, uses: Set(), count: 0 },
          "c" -> { ver: 0, uses: Set("q3"), count: 1 }) },
      { objs: Set("q1", "q3"), groups: Set("a", "c"), defs: Map(
          "a" -> { ver: 1, uses: Set("q1", "q3"), count: 1 },
          "b" -> { ver: 0, uses: Set(), count: 0 },
          "c" -> { ver: 0, uses: Set("q3"), count: 2 }) },
    ],
    BATCH = 2, MIN_READY = 1, MAX_FAULTS = 2, MAX_CMDS = 1,
  ).*
}

// An overlay applied, reverted and applied again (C-7f): A → A' → A → A'.
// The overlay gives `a` a new version that also uses q2, and adds `d` on
// q2. The revert rolls `a` back to a version installed before, removes
// `d` and destroys q2; the second apply creates q2 again and adds `d`
// again. Any of the three may be requested while the one before is in
// progress.
module rl_overlay {
  import reload(
    GROUPS = Set("a", "d"),
    MAXC = 2,
    CFGS = [
      { objs: Set("q1"), groups: Set("a"), defs: Map(
          "a" -> { ver: 0, uses: Set("q1"), count: 2 },
          "d" -> { ver: 0, uses: Set(), count: 0 }) },
      { objs: Set("q1", "q2"), groups: Set("a", "d"), defs: Map(
          "a" -> { ver: 1, uses: Set("q1", "q2"), count: 2 },
          "d" -> { ver: 0, uses: Set("q2"), count: 1 }) },
      { objs: Set("q1"), groups: Set("a"), defs: Map(
          "a" -> { ver: 0, uses: Set("q1"), count: 2 },
          "d" -> { ver: 0, uses: Set(), count: 0 }) },
      { objs: Set("q1", "q2"), groups: Set("a", "d"), defs: Map(
          "a" -> { ver: 1, uses: Set("q1", "q2"), count: 2 },
          "d" -> { ver: 0, uses: Set("q2"), count: 1 }) },
    ],
    BATCH = 1, MIN_READY = 1, MAX_FAULTS = 1, MAX_CMDS = 1,
  ).*
}
