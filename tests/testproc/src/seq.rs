//! The sequence writer and the sequence reader of the tap tests.
//!
//! A writer adds the items `<id>.<pid>:<seq>`, with `seq` counting from 0,
//! to the queue a managed setting names, and follows `set`, `hold` and
//! `release`. Each launch is a *stream* of its own (`<id>.<pid>`), so a
//! restarted writer needs no memory; a writer that ends in order adds
//! `<id>.<pid>:end:<count>` last.
//!
//! A reader takes the items of a queue and checks every stream: no item
//! twice, none missing, and, unless told that reordering is allowed, each
//! stream in order and no item of a writer's earlier launch after one of
//! a later launch. It keeps a result file up to date.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::managed::Shared;

static TERMINATED: AtomicBool = AtomicBool::new(false);

extern "C" fn note_termination(_signal: libc::c_int) {
    TERMINATED.store(true, Ordering::Release);
}

/// Makes SIGTERM set a flag, so that the loops below end between items.
pub fn watch_termination() {
    let handler = note_termination as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic.
    unsafe { libc::signal(libc::SIGTERM, handler) };
}

fn terminated() -> bool {
    TERMINATED.load(Ordering::Acquire)
}

/// Runs the writer until `stop`, end-of-file on the channel, or SIGTERM.
pub fn write(shared: &Shared, setting: &str, id: &str, interval: Duration) {
    let tag = format!("{id}.{}", std::process::id());
    let mut seq = 0u64;
    let mut queue: Option<(String, shr::Queue)> = None;
    let done = || terminated() || shared.stopping.load(Ordering::Acquire);
    // One attempt to add `item` where the settings say now. The lock on
    // `writing` is held across reading the state and the attempt: the
    // protocol thread takes it before it acknowledges a change.
    let attempt = |item: &str, queue: &mut Option<(String, shr::Queue)>| -> bool {
        let _writing = shared.writing.lock().unwrap();
        let target = {
            let state = shared.state.lock().unwrap();
            if !state.configured || state.held {
                return false;
            }
            match state.settings.get(setting) {
                Some(t) => t.clone(),
                None => return false,
            }
        };
        if queue.as_ref().is_none_or(|(name, _)| *name != target) {
            match shr::Queue::open(&target, shr::Mode::Write) {
                Ok(q) => *queue = Some((target, q)),
                Err(e) => {
                    eprintln!("pinout-testproc: {target}: {e}");
                    return false;
                }
            }
        }
        let Some((_, q)) = queue.as_ref() else {
            return false;
        };
        matches!(
            q.add_timeout(item.as_bytes(), Duration::from_millis(20)),
            Ok(true)
        )
    };
    while !done() {
        if attempt(&format!("{tag}:{seq}"), &mut queue) {
            seq += 1;
            if !interval.is_zero() {
                std::thread::sleep(interval);
            }
        } else {
            // Held, not configured yet, or the queue is full.
            let state = shared.state.lock().unwrap();
            let _ = shared
                .changed
                .wait_timeout(state, Duration::from_millis(5))
                .unwrap();
        }
    }
    // The end of the stream, unless the writer is held: it must not
    // write then, and the stream stays open-ended.
    let deadline = Instant::now() + Duration::from_secs(2);
    let end = format!("{tag}:end:{seq}");
    while Instant::now() < deadline {
        if attempt(&end, &mut queue) {
            break;
        }
        let state = shared.state.lock().unwrap();
        if state.held || !state.configured {
            break;
        }
        drop(state);
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What the reader knows of one stream.
#[derive(Default)]
struct Stream {
    first: Option<u64>,
    /// Every sequence number below this has been seen (from `first`).
    next: u64,
    /// Seen above `next`.
    ahead: BTreeSet<u64>,
    seen: u64,
    max: u64,
    end: Option<u64>,
}

#[derive(Default)]
struct Check {
    from_any: bool,
    streams: BTreeMap<String, Stream>,
    /// The stream last seen of each writer.
    latest: BTreeMap<String, String>,
    /// Streams that are no longer the latest of their writer.
    old: BTreeSet<String>,
    items: u64,
    dups: u64,
    jumps: u64,
    reorders: u64,
    epoch_reorders: u64,
    malformed: u64,
}

impl Check {
    fn item(&mut self, item: &str) {
        self.items += 1;
        let Some((key, rest)) = item.split_once(':') else {
            self.malformed += 1;
            return;
        };
        let writer = key.rsplit_once('.').map_or(key, |(w, _)| w).to_owned();
        match self.latest.get(&writer) {
            Some(latest) if latest == key => {}
            Some(_) if self.old.contains(key) => self.epoch_reorders += 1,
            Some(latest) => {
                self.old.insert(latest.clone());
                self.latest.insert(writer, key.to_owned());
            }
            None => {
                self.latest.insert(writer, key.to_owned());
            }
        }
        let s = self.streams.entry(key.to_owned()).or_default();
        if let Some(n) = rest.strip_prefix("end:") {
            match n.parse() {
                Ok(n) => s.end = Some(n),
                Err(_) => self.malformed += 1,
            }
            return;
        }
        let Ok(seq) = rest.parse::<u64>() else {
            self.malformed += 1;
            return;
        };
        let first = match s.first {
            Some(first) => first,
            None => {
                let first = if self.from_any { seq } else { 0 };
                s.first = Some(first);
                s.next = first;
                first
            }
        };
        if seq < first || seq < s.next || s.ahead.contains(&seq) {
            if seq < first {
                self.reorders += 1;
            } else {
                self.dups += 1;
            }
            return;
        }
        if s.seen > 0 {
            if seq < s.max {
                self.reorders += 1;
            } else if seq > s.max + 1 {
                self.jumps += 1;
            }
        } else if seq != first {
            self.jumps += 1;
        }
        s.seen += 1;
        s.max = s.max.max(seq);
        s.ahead.insert(seq);
        while s.ahead.remove(&s.next) {
            s.next += 1;
        }
    }

    fn render(&self) -> String {
        let mut holes = 0u64;
        let mut incomplete = 0u64;
        let mut ended = 0u64;
        let mut lines = String::new();
        for (key, s) in &self.streams {
            let first = s.first.unwrap_or(0);
            let span = if s.seen == 0 { 0 } else { s.max - first + 1 };
            holes += span - s.seen;
            if let Some(n) = s.end {
                ended += 1;
                if s.seen != n.saturating_sub(first) {
                    incomplete += 1;
                }
            }
            lines.push_str(&format!(
                "stream {key} first={first} seen={} max={} end={}\n",
                s.seen,
                s.max,
                s.end.map_or_else(|| "-".to_owned(), |n| n.to_string())
            ));
        }
        format!(
            "items={}\nstreams={}\nended={ended}\ndups={}\njumps={}\nreorders={}\nepoch_reorders={}\nholes={holes}\nincomplete={incomplete}\nmalformed={}\n{lines}",
            self.items,
            self.streams.len(),
            self.dups,
            self.jumps,
            self.reorders,
            self.epoch_reorders,
            self.malformed,
        )
    }
}

/// Runs the reader until SIGTERM, then takes what is left in the queue
/// and writes the last result.
pub fn read(queue: &str, result: &str, from_any: bool) {
    let q = crate::open(queue, shr::Mode::Read);
    let mut buf = shr::RecvBuf::new();
    let mut check = Check {
        from_any,
        ..Check::default()
    };
    let mut written = Instant::now();
    let mut dirty = true;
    loop {
        let stop = terminated();
        let wait = if stop {
            Duration::ZERO
        } else {
            Duration::from_millis(50)
        };
        match q.remove_timeout(&mut buf, wait) {
            Ok(Some(item)) => {
                let text = String::from_utf8_lossy(item.bytes()).into_owned();
                check.item(&text);
                dirty = true;
            }
            Ok(None) if stop => break,
            Ok(None) => {}
            Err(e) => {
                eprintln!("pinout-testproc: {queue}: {e}");
                break;
            }
        }
        if dirty && written.elapsed() >= Duration::from_millis(100) {
            crate::write_file(result, &check.render());
            written = Instant::now();
            dirty = false;
        }
    }
    crate::write_file(result, &format!("{}final=true\n", check.render()));
}
