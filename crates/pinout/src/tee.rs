//! The tee (spec §10.8, §11.5; DESIGN §10.5): copies every item of one
//! queue to several others. It is the forwarding loop of a fan-out (BB-7)
//! and of a queue tap, and runs as `pinout tee`, a single-threaded mode of
//! the binary with blocking libshr calls only.
//!
//! ```text
//!            ┌─► --to queues:   wait for room (back-pressure), in timed attempts
//! --from ──► │
//!            └─► --copy queues: no waiting; a full queue drops that copy, counted
//! stdout:   "drops <queue>=<n> …" (at most once a second, when a count changed)
//!           "idle"                (two empty waits in a row with nothing in hand)
//!           "fence"               (a tap: the --fence item was taken; what was
//!                                 before it has been forwarded)
//! ```
//!
//! An item is forwarded as it lies in the receive buffer
//! ([`shr::Queue::forward`]): its type and vector layout are kept, and
//! nothing is copied on the heap. Each output sees the items in the
//! source's order.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use shr::{ItemRef, Mode, Queue, RecvBuf, ShrError};

use crate::exit::ExitCode;
use crate::os::sys;

/// The longest single wait, so that a stop request is noticed (NF-4).
pub const WAIT: Duration = Duration::from_millis(250);
/// The least time between two `drops` lines.
pub const REPORT_EVERY: Duration = Duration::from_secs(1);

/// One output queue.
#[derive(Debug)]
pub struct Output {
    /// Physical name.
    pub name: String,
    queue: Queue,
    /// True for `--to`: wait for room.
    pub blocking: bool,
    /// Copies that could not be written.
    pub drops: u64,
}

/// What one step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// An item was taken and offered to every output.
    Forwarded,
    /// A fence was taken (see [`Tee::set_fence`]).
    Fence,
    /// The source stayed empty for the whole wait.
    Empty,
}

/// The loop's state.
#[derive(Debug)]
pub struct Tee {
    from: Queue,
    outputs: Vec<Output>,
    buf: RecvBuf,
    /// See [`Tee::set_fence`].
    fence: Option<Vec<u8>>,
}

/// Offers one item to one output. Returns false if the copy was dropped.
fn offer(out: &Output, item: &ItemRef<'_>, give_up: &mut dyn FnMut() -> bool) -> bool {
    if !out.blocking {
        return out.queue.forward(item).is_ok();
    }
    loop {
        match out.queue.forward_timeout(item, WAIT) {
            Ok(true) => return true,
            Ok(false) if give_up() => return false,
            Ok(false) => {}
            // A queue that is gone or refuses the item will not take it
            // later either.
            Err(_) => return false,
        }
    }
}

impl Tee {
    /// Opens the source for reading and the outputs for writing.
    ///
    /// # Errors
    ///
    /// The first queue that cannot be opened.
    pub fn open(from: &str, to: &[String], copy: &[String]) -> Result<Self, ShrError> {
        let source = Queue::open(from, Mode::Read)?;
        let mut outputs = Vec::new();
        for (names, blocking) in [(to, true), (copy, false)] {
            for name in names {
                outputs.push(Output {
                    name: name.clone(),
                    queue: Queue::open(name, Mode::Write)?,
                    blocking,
                    drops: 0,
                });
            }
        }
        Ok(Self {
            from: source,
            outputs,
            buf: RecvBuf::new(),
            fence: None,
        })
    }

    /// An item equal to `fence` is not forwarded but reported: everything
    /// that was in the source before it has been (spec §10.7).
    pub fn set_fence(&mut self, fence: Option<&str>) {
        self.fence = fence.map(|f| f.as_bytes().to_vec());
    }

    /// Waits up to `wait` for an item and forwards it: to every blocking
    /// output first, waiting for room in timed attempts until `give_up`
    /// says to stop, then to the others without waiting.
    ///
    /// # Errors
    ///
    /// The source cannot be read.
    pub fn step(
        &mut self,
        wait: Duration,
        give_up: &mut dyn FnMut() -> bool,
    ) -> Result<Step, ShrError> {
        let Some(item) = self.from.remove_timeout(&mut self.buf, wait)? else {
            return Ok(Step::Empty);
        };
        if let Some(fence) = &self.fence {
            if item.fields.len() == 1 && item.bytes() == fence.as_slice() {
                return Ok(Step::Fence);
            }
        }
        for out in &mut self.outputs {
            if !offer(out, &item, give_up) {
                out.drops = out.drops.saturating_add(1);
            }
        }
        Ok(Step::Forwarded)
    }

    /// The `drops` line for the lossy outputs: `drops a=1 b=0`. `None`
    /// without lossy outputs.
    #[must_use]
    pub fn drops_line(&self) -> Option<String> {
        let counts: Vec<String> = self
            .outputs
            .iter()
            .filter(|o| !o.blocking || o.drops > 0)
            .map(|o| format!("{}={}", o.name, o.drops))
            .collect();
        (!counts.is_empty()).then(|| format!("drops {}", counts.join(" ")))
    }

    fn total_drops(&self) -> u64 {
        self.outputs
            .iter()
            .fold(0u64, |n, o| n.saturating_add(o.drops))
    }
}

/// Runs the loop until `stop` is set. Then, with `drain`, it goes on
/// forwarding what is left in the source for at most that long (the end
/// of a fan-out, spec §11.5); without, it ends once the item in hand has
/// been forwarded (a tap), however long a blocking output makes it
/// wait: an untap counts on the tee's exit to mean that nothing was in
/// hand any more. Reports go to `report` as lines.
///
/// # Errors
///
/// The source cannot be read.
pub fn run(
    tee: &mut Tee,
    stop: &AtomicBool,
    drain: Option<Duration>,
    report: &mut dyn Write,
) -> Result<(), ShrError> {
    let mut reported = (0u64, Instant::now());
    let mut empties = 0u32;
    let mut idle_said = false;
    // Set when the stop request is first seen.
    let mut stopped_at: Option<Instant> = None;
    loop {
        let stopping = stop.load(Ordering::Acquire);
        if stopping && stopped_at.is_none() {
            stopped_at = Some(Instant::now());
        }
        let deadline = drain.and_then(|d| stopped_at.and_then(|t| t.checked_add(d)));
        // Without a drain time (a tap) the item in hand is offered to a
        // blocking output until it is taken, also after a stop request:
        // the tee never drops it (spec §10.8), and whoever stops the tee
        // kills it if that takes too long. With a drain time (a fan-out)
        // the offer ends with the drain.
        let mut give_up = || {
            drain.is_some()
                && stop.load(Ordering::Acquire)
                && deadline
                    .or_else(|| drain.and_then(|d| Instant::now().checked_add(d)))
                    .is_some_and(|d| Instant::now() >= d)
        };
        let step = if stopping {
            match (drain, deadline) {
                (Some(_), Some(d)) if Instant::now() < d => {
                    // Draining: no waiting for more.
                    tee.step(Duration::ZERO, &mut give_up)?
                }
                _ => break,
            }
        } else {
            tee.step(WAIT, &mut give_up)?
        };
        match step {
            Step::Forwarded => {
                empties = 0;
                idle_said = false;
            }
            Step::Fence => {
                empties = 0;
                let _ = writeln!(report, "fence");
                let _ = report.flush();
            }
            Step::Empty if stopping => break,
            Step::Empty => empties = empties.saturating_add(1),
        }
        let total = tee.total_drops();
        if total != reported.0 && reported.1.elapsed() >= REPORT_EVERY {
            if let Some(line) = tee.drops_line() {
                let _ = writeln!(report, "{line}");
            }
            reported = (total, Instant::now());
        }
        if empties >= 2 && !idle_said {
            let _ = writeln!(report, "idle");
            let _ = report.flush();
            // Of a tap, the runtime asks how things stand *now*: said again
            // for as long as it holds.
            idle_said = tee.fence.is_none();
            empties = 0;
        }
    }
    if tee.total_drops() != reported.0 {
        if let Some(line) = tee.drops_line() {
            let _ = writeln!(report, "{line}");
        }
    }
    let _ = report.flush();
    Ok(())
}

/// `pinout tee --from <q> [--to <q>]… [--copy <q>]… [--drain <dur>]
/// [--fence <text>]`.
pub fn main(
    from: &str,
    to: &[String],
    copy: &[String],
    drain: Option<&str>,
    fence: Option<&str>,
) -> ExitCode {
    let drain = match drain.map(pinout_core::units::parse_duration) {
        None => None,
        Some(Ok(d)) => Some(d),
        Some(Err(e)) => {
            eprintln!("pinout tee: --drain: {e}");
            return ExitCode::Usage;
        }
    };
    if to.is_empty() && copy.is_empty() {
        eprintln!("pinout tee: at least one --to or --copy queue is needed");
        return ExitCode::Usage;
    }
    let stop = sys::watch_termination();
    let mut tee = match Tee::open(from, to, copy) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("pinout tee: {e}");
            return ExitCode::Runtime;
        }
    };
    tee.set_fence(fence);
    match run(&mut tee, stop, drain, &mut std::io::stdout().lock()) {
        Ok(()) => ExitCode::Ok,
        Err(e) => {
            eprintln!("pinout tee: {e}");
            ExitCode::Runtime
        }
    }
}

/// A `drops` line, parsed: each output's physical name and its count.
/// `None` for any other line.
#[must_use]
pub fn parse_drops(line: &str) -> Option<Vec<(String, u64)>> {
    let rest = line.strip_prefix("drops ")?;
    rest.split_whitespace()
        .map(|pair| {
            let (name, n) = pair.rsplit_once('=')?;
            Some((name.to_owned(), n.parse().ok()?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use shr::Type;
    use shr::testing::ShmGuard;

    use super::*;

    fn drain_all(q: &Queue) -> Vec<Vec<Vec<u8>>> {
        let mut buf = RecvBuf::new();
        let mut out = Vec::new();
        while let Some(item) = q.remove(&mut buf).unwrap() {
            out.push(item.fields.iter().map(|(_, b)| b.to_vec()).collect());
        }
        out
    }

    /// verifies: BB-7, MP-9b; spec: §11.5, §10.8
    ///
    /// Every item reaches every output whole and in order; a full lossy
    /// output drops and counts, a blocking one makes the loop wait; at the
    /// end the source is drained.
    #[test]
    fn items_are_copied_in_order_with_drops_counted() {
        let (s, a, b) = (ShmGuard::new(), ShmGuard::new(), ShmGuard::new());
        let source = Queue::create(s.name(), 0, Mode::ReadWrite).unwrap();
        let wait_q = Queue::create(a.name(), 0, Mode::ReadWrite).unwrap();
        let lossy = Queue::create(b.name(), 3, Mode::ReadWrite).unwrap();
        for i in 0..10u8 {
            if i % 2 == 0 {
                source.add(&[b'p', b'0' + i]).unwrap();
            } else {
                source
                    .addv(
                        &[(Type::Utf8, b"v"), (Type::Utf8, &[b'0' + i])],
                        Type::Tuple,
                    )
                    .unwrap();
            }
        }
        let mut tee = Tee::open(s.name(), &[a.name().to_owned()], &[b.name().to_owned()]).unwrap();
        let stop = AtomicBool::new(true);
        let mut report = Vec::new();
        run(&mut tee, &stop, Some(Duration::from_secs(5)), &mut report).unwrap();

        let all = drain_all(&wait_q);
        assert_eq!(all.len(), 10);
        assert_eq!(all[0], vec![b"p0".to_vec()]);
        assert_eq!(
            all[1],
            vec![b"v".to_vec(), b"1".to_vec()],
            "vector layout kept"
        );
        let kept = drain_all(&lossy);
        assert_eq!(kept, all[..3].to_vec(), "the first three, in order");
        let report = String::from_utf8(report).unwrap();
        assert_eq!(report.trim(), format!("drops {}=7", b.name()));
        assert_eq!(
            parse_drops(report.trim()),
            Some(vec![(b.name().to_owned(), 7)])
        );
        assert_eq!(parse_drops("idle"), None);
        assert_eq!(source.count(), 0);
    }

    /// verifies: MP-9; spec: §10.7, §10.8
    ///
    /// A fence is reported after the items before it and goes to no
    /// output; an item that only looks like one is forwarded.
    #[test]
    fn a_fence_is_reported_and_not_forwarded() {
        let (s, a, b) = (ShmGuard::new(), ShmGuard::new(), ShmGuard::new());
        let source = Queue::create(s.name(), 0, Mode::ReadWrite).unwrap();
        let to = Queue::create(a.name(), 0, Mode::ReadWrite).unwrap();
        let copy = Queue::create(b.name(), 0, Mode::ReadWrite).unwrap();
        for item in ["one", "f:1", "f:12", "two"] {
            source.add(item.as_bytes()).unwrap();
        }
        let mut tee = Tee::open(s.name(), &[a.name().to_owned()], &[b.name().to_owned()]).unwrap();
        tee.set_fence(Some("f:1"));
        let mut report = Vec::new();
        let stop = AtomicBool::new(true);
        run(&mut tee, &stop, Some(Duration::from_secs(5)), &mut report).unwrap();
        let want: Vec<Vec<Vec<u8>>> = ["one", "f:12", "two"]
            .iter()
            .map(|i| vec![i.as_bytes().to_vec()])
            .collect();
        assert_eq!(drain_all(&to), want);
        assert_eq!(drain_all(&copy), want);
        assert_eq!(String::from_utf8(report).unwrap(), "fence\n");
    }

    /// verifies: BB-7, NF-4; spec: §11.5, §10.8
    ///
    /// A blocking output that stays full holds the loop back without
    /// losing the item; a stop request is noticed within the timed wait.
    #[test]
    fn a_blocking_output_applies_back_pressure() {
        let (s, a) = (ShmGuard::new(), ShmGuard::new());
        let source = Queue::create(s.name(), 0, Mode::ReadWrite).unwrap();
        let out = Queue::create(a.name(), 1, Mode::ReadWrite).unwrap();
        for i in 0..3u8 {
            source.add(&[b'0' + i]).unwrap();
        }
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let theirs = std::sync::Arc::clone(&stop);
        let (from, to) = (s.name().to_owned(), a.name().to_owned());
        let thread = std::thread::spawn(move || {
            let mut tee = Tee::open(&from, &[to], &[]).unwrap();
            let mut report = Vec::new();
            run(&mut tee, &theirs, None, &mut report).unwrap();
            (tee.total_drops(), String::from_utf8(report).unwrap())
        });
        // A slow reader: every item arrives, in order.
        let mut buf = RecvBuf::new();
        for i in 0..3u8 {
            std::thread::sleep(Duration::from_millis(100));
            let item = out
                .remove_timeout(&mut buf, Duration::from_secs(10))
                .unwrap()
                .unwrap();
            assert_eq!(item.bytes(), [b'0' + i]);
        }
        std::thread::sleep(WAIT * 3);
        let asked = Instant::now();
        stop.store(true, Ordering::Release);
        let (drops, report) = thread.join().unwrap();
        assert!(asked.elapsed() < Duration::from_secs(2));
        assert_eq!(drops, 0);
        assert!(report.lines().any(|l| l == "idle"), "{report}");
    }
}
