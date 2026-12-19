// -*- mode: Bluespec; -*-
/**
 * Model of pinout's queue tap protocol.
 *
 * SPECIFICATION.md §10.7 and §10.8, REQUIREMENTS.md MP-9, MP-9a, MP-9b,
 * MP-4 (settings persist across restarts).
 *
 * Actors:
 *   - writers: managed processes that write items to the queue named by
 *     their `output` setting. Each applies messages from pinout between two
 *     items (set target, hold, release) and acknowledges them. A writer may
 *     be restarted at any point; its unread messages are lost, and the
 *     relaunched process gets pinout's *desired* settings (target and hold).
 *     A writer's channel to pinout may also close while the process runs
 *     on: it can no longer be told anything, and writes on to the queue it
 *     was last told to, until pinout relaunches it (which pinout does while
 *     a tap controls it).
 *   - tee: takes an item from the tap queue (one step), then forwards it to
 *     the original queue and, optionally, to the copy queue (another step),
 *     so an item can be "in hand" between the two.
 *   - consumer: removes items from the original queue.
 *   - pinout: runs tap, then untap, waiting for every writer's
 *     acknowledgement at each phase.
 *
 * Queues are ideal FIFOs; libshr's own models check the queue itself.
 *
 * USE_HOLD selects the untap procedure:
 *   true:  hold all writers → drain the tap queue → switch back → release
 *   false: switch back → drain the tap queue (expected to reorder items)
 */
module tap {
  const WRITERS: Set[str]
  const N_ITEMS: int        // items each writer produces
  const USE_HOLD: bool
  const MAX_RESTARTS: int   // total writer restarts and lost channels allowed in a run

  type Item = { w: str, seq: int }
  type Msg = { kind: str, dest: str }   // kind: "set" | "hold" | "release"

  type State = {
    orig: List[Item],             // the tapped queue
    tapQ: List[Item],             // T: run-time tap queue
    copyQ: List[Item],            // C: copy queue for the observer
    inHand: List[Item],           // item the tee has removed but not forwarded (0 or 1)
    delivered: List[Item],        // items removed by the consumer, in order
    teeRunning: bool,
    target: str -> str,           // writer process: queue it writes to ("orig" | "tap")
    held: str -> bool,            // writer process: holding output
    nextSeq: str -> int,          // writer: next item sequence number
    mailbox: str -> List[Msg],    // pinout → writer messages not yet applied
    pending: str -> int,          // pinout: messages sent and not yet acknowledged
    reachable: str -> bool,       // the writer's channel to pinout is open
    desiredTarget: str -> str,    // pinout's record of each writer's setting
    desiredHeld: str -> bool,     // pinout's record of hold
    phase: str,                   // pinout's tap/untap phase
    restarts: int,
    written: Set[Item],           // every item any writer has written
  }

  var s: State

  // ------------------------------------------------------------------ helpers

  pure def toSet(l: List[Item]): Set[Item] =
    l.foldl(Set(), (acc, x) => acc.union(Set(x)))

  // A writer out of reach gets nothing: its relaunch delivers the desired
  // settings.
  pure def sendAll(st: State, kind: str, dest: str): State = {
    ...st,
    mailbox: st.mailbox.keys().mapBy(w =>
      if (st.reachable.get(w)) st.mailbox.get(w).append({ kind: kind, dest: dest })
      else st.mailbox.get(w)),
    pending: st.pending.keys().mapBy(w =>
      if (st.reachable.get(w)) st.pending.get(w) + 1 else st.pending.get(w)),
  }

  pure def applyMsg(st: State, w: str, m: Msg): State =
    if (m.kind == "set") { ...st, target: st.target.set(w, m.dest) }
    else if (m.kind == "hold") { ...st, held: st.held.set(w, true) }
    else { ...st, held: st.held.set(w, false) }

  // Every message acknowledged, and no writer out of reach: one that is
  // still writes where it was last told to, whatever pinout desires.
  val allAcked: bool = WRITERS.forall(w => s.pending.get(w) == 0 and s.reachable.get(w))
  val tapEmpty: bool = s.tapQ.length() == 0 and s.inHand.length() == 0

  // --------------------------------------------------------------------- init

  action init = s' = {
    orig: [], tapQ: [], copyQ: [], inHand: [], delivered: [],
    teeRunning: false,
    target: WRITERS.mapBy(_ => "orig"),
    held: WRITERS.mapBy(_ => false),
    nextSeq: WRITERS.mapBy(_ => 0),
    mailbox: WRITERS.mapBy(_ => []),
    pending: WRITERS.mapBy(_ => 0),
    reachable: WRITERS.mapBy(_ => true),
    desiredTarget: WRITERS.mapBy(_ => "orig"),
    desiredHeld: WRITERS.mapBy(_ => false),
    phase: "idle",
    restarts: 0,
    written: Set(),
  }

  // ------------------------------------------------------------------ writers

  // Write one item to the queue the writer currently targets.
  action write(w: str): bool = all {
    not(s.held.get(w)),
    s.nextSeq.get(w) < N_ITEMS,
    val it = { w: w, seq: s.nextSeq.get(w) }
    val st = { ...s, nextSeq: s.nextSeq.set(w, s.nextSeq.get(w) + 1), written: s.written.union(Set(it)) }
    s' = if (s.target.get(w) == "orig") { ...st, orig: s.orig.append(it) }
         else { ...st, tapQ: s.tapQ.append(it) },
  }

  // Apply the oldest message from pinout and acknowledge it (between items).
  action handle(w: str): bool = all {
    s.mailbox.get(w).length() > 0,
    s' = {
      ...applyMsg(s, w, s.mailbox.get(w).head()),
      mailbox: s.mailbox.set(w, s.mailbox.get(w).tail()),
      pending: s.pending.set(w, s.pending.get(w) - 1),
    },
  }

  // Crash and relaunch: unread messages are lost; the new process starts with
  // pinout's desired settings, which completes the outstanding messages.
  action restart(w: str): bool = all {
    s.restarts < MAX_RESTARTS,
    s' = {
      ...s,
      restarts: s.restarts + 1,
      mailbox: s.mailbox.set(w, []),
      pending: s.pending.set(w, 0),
      reachable: s.reachable.set(w, true),
      target: s.target.set(w, s.desiredTarget.get(w)),
      held: s.held.set(w, s.desiredHeld.get(w)),
    },
  }

  // The writer's channel closes; the process runs on. Its unread messages
  // are lost; pinout counts them outstanding until the relaunch, which
  // delivers the desired settings. Its target and hold stay as they were.
  action loseChannel(w: str): bool = all {
    s.reachable.get(w),
    s.restarts < MAX_RESTARTS,
    s' = {
      ...s,
      restarts: s.restarts + 1,
      reachable: s.reachable.set(w, false),
      mailbox: s.mailbox.set(w, []),
    },
  }

  // pinout relaunches a writer out of reach while a tap controls it: when
  // its channel closes during a tap, or at startTap if it closed before.
  // The new process starts with the desired settings, as after restart.
  action relaunch(w: str): bool = all {
    not(s.reachable.get(w)),
    s.phase != "idle",
    s.phase != "done",
    s' = {
      ...s,
      reachable: s.reachable.set(w, true),
      pending: s.pending.set(w, 0),
      target: s.target.set(w, s.desiredTarget.get(w)),
      held: s.held.set(w, s.desiredHeld.get(w)),
    },
  }

  // --------------------------------------------------------------------- tee

  action teeTake = all {
    s.teeRunning,
    s.inHand.length() == 0,
    s.tapQ.length() > 0,
    s' = { ...s, inHand: [s.tapQ.head()], tapQ: s.tapQ.tail() },
  }

  // Forward to the original queue (blocking add in the real tee); the copy is
  // a non-blocking add to a discarding queue, so it may be dropped.
  action teeForward(keep: bool): bool = all {
    s.teeRunning,
    s.inHand.length() > 0,
    s' = {
      ...s,
      orig: s.orig.append(s.inHand.head()),
      copyQ: if (keep) s.copyQ.append(s.inHand.head()) else s.copyQ,
      inHand: [],
    },
  }

  // ---------------------------------------------------------------- consumer

  action consume = all {
    s.orig.length() > 0,
    s' = { ...s, delivered: s.delivered.append(s.orig.head()), orig: s.orig.tail() },
  }

  // ------------------------------------------------------------------ pinout

  // tap: create T and C, start the tee, point every writer at T.
  action startTap = all {
    s.phase == "idle",
    s' = {
      ...sendAll(s, "set", "tap"),
      teeRunning: true,
      desiredTarget: WRITERS.mapBy(_ => "tap"),
      phase: "tapping",
    },
  }

  action tapComplete = all {
    s.phase == "tapping",
    allAcked,
    s' = { ...s, phase: "tapped" },
  }

  action startUntap = all {
    s.phase == "tapped",
    s' = if (USE_HOLD) {
           ...sendAll(s, "hold", ""),
           desiredHeld: WRITERS.mapBy(_ => true),
           phase: "holding",
         } else {
           ...sendAll(s, "set", "orig"),
           desiredTarget: WRITERS.mapBy(_ => "orig"),
           phase: "switching",
         },
  }

  // USE_HOLD: all writers held → wait for the tap queue to drain.
  action holdComplete = all {
    s.phase == "holding",
    allAcked,
    s' = { ...s, phase: "draining" },
  }

  // USE_HOLD: drained → switch writers back to the original queue.
  action drainComplete = all {
    s.phase == "draining",
    tapEmpty,
    s' = {
      ...sendAll(s, "set", "orig"),
      desiredTarget: WRITERS.mapBy(_ => "orig"),
      phase: "switching",
    },
  }

  action switchComplete = all {
    s.phase == "switching",
    allAcked,
    s' = if (USE_HOLD) {
           ...sendAll(s, "release", ""),
           desiredHeld: WRITERS.mapBy(_ => false),
           phase: "releasing",
         } else {
           ...s, phase: "draining_after",
         },
  }

  // USE_HOLD: writers released → stop the tee, destroy T and C.
  action releaseComplete = all {
    s.phase == "releasing",
    allAcked,
    tapEmpty,
    s' = { ...s, teeRunning: false, phase: "done" },
  }

  // Without hold: writers switched back → drain T, then stop the tee.
  action drainAfterSwitch = all {
    s.phase == "draining_after",
    tapEmpty,
    s' = { ...s, teeRunning: false, phase: "done" },
  }

  // Run complete: nothing left to do. Lets the checker tell finished runs
  // from deadlocks.
  val finished: bool = all {
    s.phase == "done",
    WRITERS.forall(w => s.nextSeq.get(w) == N_ITEMS),
    s.orig.length() == 0,
    tapEmpty,
  }

  action stutter = all { finished, s' = s }

  // Some action other than a restart is enabled, or the run is finished.
  // Restarts are excluded so they can't mask a stall, e.g. pinout waiting
  // forever for an acknowledgement. (The guards mirror the actions above.)
  val canProgress: bool = or {
    finished,
    WRITERS.exists(w => not(s.held.get(w)) and s.nextSeq.get(w) < N_ITEMS),
    WRITERS.exists(w => s.mailbox.get(w).length() > 0),
    WRITERS.exists(w => not(s.reachable.get(w))) and s.phase != "idle" and s.phase != "done",
    s.teeRunning and s.inHand.length() == 0 and s.tapQ.length() > 0,
    s.teeRunning and s.inHand.length() > 0,
    s.orig.length() > 0,
    s.phase == "idle",
    s.phase == "tapping" and allAcked,
    s.phase == "tapped",
    s.phase == "holding" and allAcked,
    s.phase == "draining" and tapEmpty,
    s.phase == "switching" and allAcked,
    s.phase == "releasing" and allAcked and tapEmpty,
    s.phase == "draining_after" and tapEmpty,
  }

  action step = any {
    nondet w = WRITERS.oneOf()
    any { write(w), handle(w), restart(w), loseChannel(w), relaunch(w) },
    teeTake,
    nondet keep = Set(true, false).oneOf()
    teeForward(keep),
    consume,
    startTap, tapComplete, startUntap, holdComplete, drainComplete,
    switchComplete, releaseComplete, drainAfterSwitch,
    stutter,
  }

  // -------------------------------------------------------------- invariants

  // No item reaches the consumer twice.
  val noDuplicates: bool = s.delivered.length() == toSet(s.delivered).size()

  pure def perWriterOrdered(l: List[Item]): bool =
    l.indices().forall(i => l.indices().forall(j =>
      (i < j and l[i].w == l[j].w) implies l[i].seq < l[j].seq))

  // MP-9: each writer's items reach the original consumers in the order written.
  val fifoPerWriter: bool = perWriterOrdered(s.delivered) and perWriterOrdered(s.orig)

  // The observer sees each writer's items in order too.
  val copyOrdered: bool = perWriterOrdered(s.copyQ)

  // Every item written is in exactly one place: delivered, the original queue,
  // the tap queue, or the tee's hand. Nothing lost, nothing duplicated.
  val conservation: bool = all {
    toSet(s.delivered).union(toSet(s.orig)).union(toSet(s.tapQ)).union(toSet(s.inHand)) == s.written,
    s.delivered.length() + s.orig.length() + s.tapQ.length() + s.inHand.length() == s.written.size(),
  }

  // Items never sit in the tap queue with no tee to forward them.
  val noStranded: bool = (not(tapEmpty)) implies s.teeRunning

  // After untap: tap queue gone, every writer back on the original, none held.
  val cleanAfterUntap: bool = s.phase == "done" implies all {
    tapEmpty,
    WRITERS.forall(w => s.target.get(w) == "orig" and not(s.held.get(w))),
    WRITERS.forall(w => s.desiredTarget.get(w) == "orig" and not(s.desiredHeld.get(w))),
  }

  // Copies are only of items that went through the tee.
  val copyFromTee: bool = toSet(s.copyQ).subseteq(toSet(s.delivered).union(toSet(s.orig)))

  val safety: bool = all {
    noDuplicates, fifoPerWriter, copyOrdered, conservation,
    noStranded, cleanAfterUntap, copyFromTee, canProgress,
  }
}

// ------------------------------------------------------------ configurations

// Untap with hold, 2 writers x 2 items, one restart or lost channel anywhere.
module tap_hold {
  import tap(WRITERS = Set("a", "b"), N_ITEMS = 2, USE_HOLD = true, MAX_RESTARTS = 1).*
}

// Same, without hold: expected to violate fifoPerWriter.
module tap_nohold {
  import tap(WRITERS = Set("a", "b"), N_ITEMS = 2, USE_HOLD = false, MAX_RESTARTS = 1).*
}

// Smallest instance: 1 writer x 2 items, no restarts.
module tap_small {
  import tap(WRITERS = Set("a"), N_ITEMS = 2, USE_HOLD = true, MAX_RESTARTS = 0).*
}

// Restarts stressed: 1 writer x 3 items, two restarts.
module tap_restarts {
  import tap(WRITERS = Set("a"), N_ITEMS = 3, USE_HOLD = true, MAX_RESTARTS = 2).*
}

// Wider: 3 writers x 1 item, one restart.
module tap_3w {
  import tap(WRITERS = Set("a", "b", "c"), N_ITEMS = 1, USE_HOLD = true, MAX_RESTARTS = 1).*
}

// Longer: 2 writers x 3 items, two restarts. Larger state space.
module tap_2w3i {
  import tap(WRITERS = Set("a", "b"), N_ITEMS = 3, USE_HOLD = true, MAX_RESTARTS = 2).*
}
