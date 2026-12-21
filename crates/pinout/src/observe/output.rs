//! Child output (spec §12.2, O-2).
//!
//! ```text
//! child ─pipe─► pump (one task per stream) ──try_send──► bounded channel ──► write_lines (own thread) ──► Logger
//!                 │ never waits on the channel:                                  or FileSink for `output = <path>`
//!                 └ a full channel drops the line and counts it (O-2c)
//! ```
//!
//! - [`LineAssembler`] turns bytes into lines: a partial line is held until
//!   its newline or the end of the stream, a line longer than the limit is
//!   emitted in pieces that end in [`SPLIT_MARKER`], and bytes that are not
//!   UTF-8 are replaced, not dropped (O-2b).
//! - [`pump`] reads a pipe as fast as the child writes and hands lines over
//!   without ever blocking on the receiver.
//! - [`write_lines`] is the receiving end for output that goes to pinout's
//!   log. It blocks on the log, so it runs on a thread of its own.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use pinout_core::event::SlotId;
use pinout_core::model::LogLevel;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use super::log::{Labels, Logger};
use super::rotate::RotatingFile;

/// Longest line passed on whole: 64 KiB.
pub const MAX_LINE: usize = 64 * 1024;

/// How much is read from a child's stream at a time.
const READ_CHUNK: usize = 4 * 1024;
/// Lines the channel between the readers and the log writer holds.
pub const CHANNEL_LINES: usize = 4096;
/// Appended to each piece of an over-long line except the last.
pub const SPLIT_MARKER: &str = "…";

/// Splits a byte stream into lines.
#[derive(Debug)]
pub struct LineAssembler {
    max: usize,
    buf: Vec<u8>,
}

impl LineAssembler {
    /// An assembler that splits lines longer than `max` bytes (at least 4).
    #[must_use]
    pub fn new(max: usize) -> Self {
        Self {
            max: max.max(4),
            buf: Vec::new(),
        }
    }

    /// Bytes of an unfinished line being held.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    fn decode(bytes: &[u8]) -> String {
        let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        String::from_utf8_lossy(bytes).into_owned()
    }

    /// Where to cut an over-long line: at `max`, moved back so a UTF-8
    /// sequence is not cut in two.
    fn cut_point(&self) -> usize {
        let mut cut = self.max.min(self.buf.len());
        // Step back over at most three continuation bytes to the start of
        // the sequence that straddles the cut.
        for _ in 0..3 {
            match self.buf.get(cut) {
                Some(b) if b & 0xC0 == 0x80 && cut > 1 => cut = cut.saturating_sub(1),
                _ => break,
            }
        }
        cut
    }

    /// Feeds bytes in; `emit` is called once for each line completed.
    pub fn push(&mut self, mut chunk: &[u8], mut emit: impl FnMut(String)) {
        while !chunk.is_empty() {
            let newline = chunk.iter().position(|b| *b == b'\n');
            let (part, rest, complete) = match newline {
                Some(i) => (
                    chunk.get(..i).unwrap_or_default(),
                    chunk.get(i.saturating_add(1)..).unwrap_or_default(),
                    true,
                ),
                None => (chunk, &[][..], false),
            };
            self.buf.extend_from_slice(part);
            chunk = rest;
            // Emit full pieces while what is held is longer than a line may
            // be. A line of exactly `max` bytes is not split.
            while self.buf.len() > self.max {
                let cut = self.cut_point();
                let tail = self.buf.split_off(cut);
                let mut piece = String::from_utf8_lossy(&self.buf).into_owned();
                piece.push_str(SPLIT_MARKER);
                emit(piece);
                self.buf = tail;
            }
            if complete {
                emit(Self::decode(&self.buf));
                self.buf.clear();
            }
        }
    }

    /// The stream has ended: emits the partial line, if there is one.
    pub fn finish(&mut self, mut emit: impl FnMut(String)) {
        if !self.buf.is_empty() {
            emit(Self::decode(&self.buf));
            self.buf.clear();
        }
    }
}

/// Which stream a line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// Whose output a reader reads: the instance (or job, or hook) and the
/// levels its lines are logged at (O-2, O-2a).
#[derive(Debug)]
pub struct Source {
    /// The instance fields for each record (O-1c).
    pub labels: Labels,
    /// Level of stdout lines; `info` by default.
    pub stdout_level: LogLevel,
    /// Level of stderr lines; `error` by default.
    pub stderr_level: LogLevel,
    dropped: AtomicU64,
    /// The slot and the output taps that may want its lines (I-4).
    tap: Option<(SlotId, Arc<OutputTaps>)>,
    /// The ready check that waits for a line (P-6d).
    ready_line: Option<Arc<ReadyLine>>,
}

/// Lines a [`ReadyLine`] keeps until its pattern is known.
pub const READY_LINES: usize = 1000;

/// The `ready.line` check of one launch (P-6d). Its pattern is rendered
/// only once the process runs, so the lines are kept from the start, up
/// to [`READY_LINES`], and looked at when the pattern comes; after that
/// each line is matched as it is read, until one matches or the check
/// ends.
#[derive(Debug)]
pub struct ReadyLine {
    state: Mutex<LineState>,
    found: tokio::sync::Notify,
}

#[derive(Debug)]
enum LineState {
    Keeping(Vec<String>),
    Watching(regex_lite::Regex),
    Matched(String),
    Done,
}

impl Default for ReadyLine {
    fn default() -> Self {
        Self {
            state: Mutex::new(LineState::Keeping(Vec::new())),
            found: tokio::sync::Notify::new(),
        }
    }
}

impl ReadyLine {
    fn state(&self) -> std::sync::MutexGuard<'_, LineState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One line of the instance's output.
    pub(crate) fn offer(&self, line: &str) {
        let mut state = self.state();
        match &mut *state {
            LineState::Keeping(lines) if lines.len() < READY_LINES => lines.push(line.to_owned()),
            LineState::Watching(re) if re.is_match(line) => {
                *state = LineState::Matched(line.to_owned());
                self.found.notify_one();
            }
            _ => {}
        }
    }

    /// Waits until a line matches `re`, among those kept and those still
    /// to come, and returns it.
    pub async fn wait_for(&self, re: regex_lite::Regex) -> String {
        {
            let mut state = self.state();
            if let LineState::Keeping(lines) = &*state {
                if let Some(l) = lines.iter().find(|l| re.is_match(l)) {
                    let l = l.clone();
                    *state = LineState::Done;
                    return l;
                }
            }
            if matches!(*state, LineState::Keeping(_)) {
                *state = LineState::Watching(re);
            }
        }
        loop {
            {
                let mut state = self.state();
                if matches!(*state, LineState::Matched(_)) {
                    if let LineState::Matched(l) = std::mem::replace(&mut *state, LineState::Done) {
                        return l;
                    }
                }
            }
            self.found.notified().await;
        }
    }

    /// Ends the check: nothing more is kept or matched.
    pub fn stop(&self) {
        *self.state() = LineState::Done;
    }
}

/// One line on its way to an output tap's queue, as the fields of spec
/// §12.6: stage, group, index, pid, `out` or `err`, line.
pub type TapLine = [String; 6];

/// Lines that may wait for an output tap's writer.
pub const TAP_LINES: usize = 1024;

/// Where one output tap takes its lines.
#[derive(Debug, Clone)]
struct TapSink {
    tap: u64,
    tx: mpsc::Sender<TapLine>,
    dropped: Arc<AtomicU64>,
}

/// The output taps (I-4, spec §12.6): which slots' lines go to which
/// tap. The readers of every instance ask it for each line; with no tap
/// that is one atomic load.
#[derive(Debug, Default)]
pub struct OutputTaps {
    active: AtomicUsize,
    sinks: RwLock<HashMap<SlotId, Vec<TapSink>>>,
}

impl OutputTaps {
    fn read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<SlotId, Vec<TapSink>>> {
        self.sinks.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<SlotId, Vec<TapSink>>> {
        self.sinks.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts copying the lines of `slots` to `tx`. A line that finds
    /// the channel full is dropped and counted in `dropped`.
    pub fn add(
        &self,
        tap: u64,
        slots: &[SlotId],
        tx: &mpsc::Sender<TapLine>,
        dropped: &Arc<AtomicU64>,
    ) {
        let mut sinks = self.write();
        for slot in slots {
            sinks.entry(*slot).or_default().push(TapSink {
                tap,
                tx: tx.clone(),
                dropped: Arc::clone(dropped),
            });
        }
        self.active
            .store(sinks.values().map(Vec::len).sum(), Ordering::Release);
    }

    /// Stops copying for a tap. Its channel closes once the last sender
    /// is dropped here.
    pub fn remove(&self, tap: u64) {
        let mut sinks = self.write();
        sinks.retain(|_, v| {
            v.retain(|s| s.tap != tap);
            !v.is_empty()
        });
        self.active
            .store(sinks.values().map(Vec::len).sum(), Ordering::Release);
    }

    /// Stops every tap.
    pub fn clear(&self) {
        self.write().clear();
        self.active.store(0, Ordering::Release);
    }

    /// Offers one line of a slot to the taps on it. Never waits.
    fn offer(&self, slot: SlotId, labels: &Labels, stream: Stream, text: &str) {
        if self.active.load(Ordering::Acquire) == 0 {
            return;
        }
        let sinks = self.read();
        let Some(list) = sinks.get(&slot) else {
            return;
        };
        for sink in list {
            let line: TapLine = [
                labels.stage.clone().unwrap_or_default(),
                labels.group.clone(),
                labels.index.to_string(),
                labels.pid.map(|p| p.to_string()).unwrap_or_default(),
                match stream {
                    Stream::Stdout => "out",
                    Stream::Stderr => "err",
                }
                .to_owned(),
                text.to_owned(),
            ];
            if sink.tx.try_send(line).is_err() {
                sink.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

impl Source {
    /// A source with the default levels (O-2).
    #[must_use]
    pub fn new(labels: Labels) -> Self {
        Self::with_levels(labels, LogLevel::Info, LogLevel::Error)
    }

    /// A source with a group's own levels (O-2a).
    #[must_use]
    pub const fn with_levels(
        labels: Labels,
        stdout_level: LogLevel,
        stderr_level: LogLevel,
    ) -> Self {
        Self {
            labels,
            stdout_level,
            stderr_level,
            dropped: AtomicU64::new(0),
            tap: None,
            ready_line: None,
        }
    }

    /// The same source, whose lines output taps on `slot` get too (I-4).
    #[must_use]
    pub fn tapped(mut self, slot: SlotId, taps: Arc<OutputTaps>) -> Self {
        self.tap = Some((slot, taps));
        self
    }

    /// The same source, whose lines a `ready.line` check sees (P-6d).
    #[must_use]
    pub fn watched(mut self, ready_line: Option<Arc<ReadyLine>>) -> Self {
        self.ready_line = ready_line;
        self
    }

    /// Lines dropped from this source so far, over its whole life.
    #[must_use]
    #[allow(dead_code, reason = "used by tests and by later milestones")]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// `server#3`, as in the drop summary.
    #[must_use]
    pub fn short_name(&self) -> String {
        format!("{}#{}", self.labels.group, self.labels.index)
    }
}

/// What travels from a reader to the log writer.
#[derive(Debug, Clone)]
pub enum Output {
    /// One line of output.
    Line {
        /// Whose.
        source: Arc<Source>,
        /// From which stream.
        stream: Stream,
        /// The line, without its newline.
        text: String,
    },
    /// Lines were dropped because the channel was full (O-2c).
    Dropped {
        /// Whose.
        source: Arc<Source>,
        /// How many since the last summary.
        lines: u64,
    },
}

/// What one reader did, returned when its stream ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PumpStats {
    /// Bytes read.
    pub bytes: u64,
    /// Lines handed over.
    pub lines: u64,
    /// Lines dropped.
    pub dropped: u64,
}

/// Reads `reader` to its end, handing each line to `tx`.
///
/// The hand-off never waits: when the channel is full the line is dropped
/// and counted, and reading goes on, so the child never blocks on a full
/// pipe because pinout's log is slow (O-2c). Once there is room again a
/// [`Output::Dropped`] summary goes ahead of the next line. Only after the
/// stream has ended, when no one can block on it any more, does the reader
/// wait to deliver a last summary.
///
/// Returns when the stream ends, a read fails, or the receiver is gone
/// (reading continues to the end even then, to keep the child unblocked).
pub async fn pump<R>(
    mut reader: R,
    source: Arc<Source>,
    stream: Stream,
    tx: mpsc::Sender<Output>,
    max_line: usize,
) -> PumpStats
where
    R: AsyncRead + Unpin,
{
    let mut stats = PumpStats::default();
    let mut lines = LineAssembler::new(max_line);
    // A small chunk per stream: with hundreds of instances a buffer of a
    // whole line for each would dominate pinout's memory (NF-5a).
    let mut buf = vec![0u8; READ_CHUNK];
    // Dropped lines not yet reported downstream.
    let mut unreported: u64 = 0;
    let offer = |text: String, stats: &mut PumpStats, unreported: &mut u64| {
        // An output tap gets every line read, whatever becomes of it on
        // its way to the log (I-4).
        if let Some((slot, taps)) = &source.tap {
            taps.offer(*slot, &source.labels, stream, &text);
        }
        if let Some(r) = &source.ready_line {
            r.offer(&text);
        }
        if *unreported > 0 {
            let summary = Output::Dropped {
                source: Arc::clone(&source),
                lines: *unreported,
            };
            match tx.try_send(summary) {
                Ok(()) => *unreported = 0,
                Err(TrySendError::Full(_) | TrySendError::Closed(_)) => {}
            }
        }
        let line = Output::Line {
            source: Arc::clone(&source),
            stream,
            text,
        };
        if *unreported == 0 && tx.try_send(line).is_ok() {
            stats.lines = stats.lines.saturating_add(1);
        } else {
            stats.dropped = stats.dropped.saturating_add(1);
            *unreported = unreported.saturating_add(1);
            source.dropped.fetch_add(1, Ordering::Relaxed);
        }
    };
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                stats.bytes = stats.bytes.saturating_add(u64::try_from(n).unwrap_or(0));
                let chunk = buf.get(..n).unwrap_or_default();
                lines.push(chunk, |l| offer(l, &mut stats, &mut unreported));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    lines.finish(|l| offer(l, &mut stats, &mut unreported));
    if unreported > 0 {
        let _ = tx
            .send(Output::Dropped {
                source,
                lines: unreported,
            })
            .await;
    }
    stats
}

/// Wraps the read end of a child's pipe for [`pump`].
///
/// # Errors
///
/// The descriptor is not a pipe, or cannot be registered with the runtime.
pub fn pipe_reader(
    pipe: impl Into<std::os::fd::OwnedFd>,
) -> io::Result<tokio::net::unix::pipe::Receiver> {
    tokio::net::unix::pipe::Receiver::from_owned_fd(pipe.into())
}

/// Logs one item from the channel.
pub fn log_output(logger: &Logger, item: &Output) {
    match item {
        Output::Line {
            source,
            stream,
            text,
        } => {
            let level = match stream {
                Stream::Stdout => source.stdout_level,
                Stream::Stderr => source.stderr_level,
            };
            logger.log(level, Some(&source.labels), text, &[]);
        }
        Output::Dropped { source, lines } => logger.log(
            LogLevel::Warning,
            Some(&source.labels),
            &format!("dropped {lines} lines from {}", source.short_name()),
            &[],
        ),
    }
}

/// The log writer: takes items off the channel and logs them, until every
/// sender is gone. It blocks, on the channel and on the log output, so run
/// it on a thread of its own (`std::thread`), never on a runtime worker.
pub fn write_lines(mut rx: mpsc::Receiver<Output>, logger: &Logger) {
    while let Some(item) = rx.blocking_recv() {
        log_output(logger, &item);
    }
}

/// The receiving end for a group with `output = <path>` (O-3): lines go to
/// a rotating file of their own instead of pinout's log.
#[derive(Debug)]
pub struct FileSink {
    file: RotatingFile,
}

impl FileSink {
    /// Opens the file with the rotation of O-1a.
    pub fn open(path: &std::path::Path, max_size: u64, keep: u32) -> io::Result<Self> {
        Ok(Self {
            file: RotatingFile::open(path, max_size, keep)?,
        })
    }

    /// Writes one item: a line as it came, a drop summary as a marked line.
    pub fn write(&mut self, item: &Output) -> io::Result<()> {
        let mut line = match item {
            Output::Line { text, .. } => text.clone(),
            Output::Dropped { lines, .. } => format!("[pinout: dropped {lines} lines]"),
        };
        line.push('\n');
        self.file.write_record(line.as_bytes())
    }

    /// Writes items until every sender is gone. Blocking, like
    /// [`write_lines`].
    pub fn run(mut self, mut rx: mpsc::Receiver<Output>) -> io::Result<()> {
        while let Some(item) = rx.blocking_recv() {
            self.write(&item)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arithmetic_side_effects, reason = "test code")]
    use pinout_core::model::LogFormat;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::os::pidfd::Process;
    use crate::os::spawn::{SpawnSpec, Stdio, spawn};
    use crate::testutil::{self, TIMEOUT};

    fn assemble(max: usize, chunks: &[&[u8]]) -> Vec<String> {
        let mut a = LineAssembler::new(max);
        let mut out = Vec::new();
        for c in chunks {
            a.push(c, |l| out.push(l));
        }
        a.finish(|l| out.push(l));
        out
    }

    fn source() -> Arc<Source> {
        Arc::new(Source::new(
            Labels::new(Some("workers"), "server", 3).with_pid(77),
        ))
    }

    /// verifies: O-2b; spec: §12.2
    #[test]
    fn partial_lines_are_held_until_newline_or_close() {
        let mut a = LineAssembler::new(100);
        let mut out = Vec::new();
        a.push(b"hel", |l| out.push(l));
        assert!(out.is_empty());
        assert_eq!(a.pending(), 3);
        a.push(b"lo\nwor", |l| out.push(l));
        assert_eq!(out, ["hello"]);
        a.push(b"ld", |l| out.push(l));
        assert_eq!(out, ["hello"]);
        a.finish(|l| out.push(l));
        assert_eq!(out, ["hello", "world"]);
        assert_eq!(a.pending(), 0);

        assert_eq!(assemble(100, &[b"a\n\nb\r\n"]), ["a", "", "b"]);
        assert_eq!(assemble(100, &[b""]), Vec::<String>::new());
    }

    /// verifies: O-2b; spec: §12.2
    #[test]
    fn long_lines_are_split_with_a_marker() {
        let lines = assemble(8, &[b"0123456789abcdefghij\nshort\n"]);
        assert_eq!(lines, ["01234567…", "89abcdef…", "ghij", "short"]);
        // Exactly the limit is not split; one more byte is.
        assert_eq!(assemble(8, &[b"01234567\n"]), ["01234567"]);
        assert_eq!(assemble(8, &[b"012345678\n"]), ["01234567…", "8"]);
        // A long line without a newline is still passed on piece by piece,
        // so memory stays bounded, and the rest comes at the close.
        let mut a = LineAssembler::new(8);
        let mut out = Vec::new();
        for _ in 0..5 {
            a.push(b"xxxxxx", |l| out.push(l));
            assert!(a.pending() <= 8);
        }
        assert_eq!(out.len(), 3);
        a.finish(|l| out.push(l));
        assert_eq!(out.concat().replace(SPLIT_MARKER, "").len(), 30);
    }

    /// verifies: O-2b; spec: §12.2
    #[test]
    fn default_limit_is_64_kib() {
        let line = vec![b'a'; MAX_LINE + 10];
        let mut input = line.clone();
        input.push(b'\n');
        let lines = assemble(MAX_LINE, &[&input]);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), MAX_LINE + SPLIT_MARKER.len());
        assert!(lines[0].ends_with(SPLIT_MARKER));
        assert_eq!(lines[1], "a".repeat(10));
    }

    /// verifies: O-2b; spec: §12.2
    #[test]
    fn invalid_utf8_is_replaced_not_dropped() {
        let lines = assemble(100, &[b"ok \xff\xfe bytes\n", b"caf\xc3", b"\xa9\n"]);
        assert_eq!(lines, ["ok \u{fffd}\u{fffd} bytes", "café"]);
        // A split never cuts a character in two: "é" is two bytes, and the
        // cut falls in the middle of the fourth one.
        let lines = assemble(7, &["ééééé\n".as_bytes()]);
        assert_eq!(lines, ["ééé…", "éé"]);
        assert!(lines.iter().all(|l| !l.contains('\u{fffd}')));
    }

    /// verifies: O-2, O-2a; spec: §12.2
    #[tokio::test]
    async fn lines_reach_the_log_with_levels_and_instance_fields() {
        let (log, mem) = Logger::memory(LogLevel::Debug, LogFormat::Text);
        let (tx, rx) = mpsc::channel(CHANNEL_LINES);
        let src = source();
        let (mut w_out, r_out) = tokio::io::duplex(64);
        let (mut w_err, r_err) = tokio::io::duplex(64);
        let out = tokio::spawn(pump(
            r_out,
            Arc::clone(&src),
            Stream::Stdout,
            tx.clone(),
            MAX_LINE,
        ));
        let err = tokio::spawn(pump(r_err, Arc::clone(&src), Stream::Stderr, tx, MAX_LINE));
        w_out.write_all(b"listening\npartial").await.unwrap();
        w_err.write_all(b"oops\n").await.unwrap();
        drop((w_out, w_err));
        let stats = out.await.unwrap();
        assert_eq!((stats.lines, stats.dropped, stats.bytes), (2, 0, 17));
        err.await.unwrap();
        let writer = std::thread::spawn(move || write_lines(rx, &log));
        writer.join().unwrap();
        let lines = mem.lines();
        assert_eq!(lines.len(), 3);
        assert!(
            lines
                .iter()
                .any(|l| l.ends_with("INFO  workers/server#3[77] listening"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.ends_with("INFO  workers/server#3[77] partial"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.ends_with("ERROR workers/server#3[77] oops"))
        );

        // A group may choose its own levels (O-2a).
        let (log, mem) = Logger::memory(LogLevel::Debug, LogFormat::Text);
        let src = Arc::new(Source::with_levels(
            Labels::new(None, "tool", 0),
            LogLevel::Debug,
            LogLevel::Info,
        ));
        log_output(
            &log,
            &Output::Line {
                source: src,
                stream: Stream::Stderr,
                text: "chatty".into(),
            },
        );
        assert!(mem.lines()[0].ends_with("INFO  tool#0 chatty"));
    }

    /// verifies: O-2c; spec: §12.2
    ///
    /// The log is blocked for the whole run: nothing takes lines off the
    /// channel. The child still writes its flood and exits, the lines that
    /// did not fit are counted, and the summary arrives once the channel
    /// has drained.
    #[tokio::test]
    async fn a_flood_never_blocks_the_child_and_drops_are_counted() {
        const LINES: u64 = 50_000;
        let mut spec = SpawnSpec::command([
            testutil::testproc().to_str().unwrap(),
            "--flood-lines",
            &LINES.to_string(),
            "--line-length",
            "100",
        ]);
        spec.stdin = Stdio::Null;
        spec.stderr = Stdio::Null;
        let mut s = spawn(spec).unwrap();
        let p = Process::new(s.pidfd).unwrap();
        let src = source();
        let (tx, mut rx) = mpsc::channel(64);
        let reader = pipe_reader(s.stdout.take().unwrap()).unwrap();
        let pump = tokio::spawn(pump(reader, Arc::clone(&src), Stream::Stdout, tx, MAX_LINE));

        // 5 MB into a 64 KiB pipe: the child can only finish if pinout
        // keeps reading.
        let st = tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(st.success());

        // Now the "log" wakes up and drains the channel.
        let mut got = 0u64;
        let mut reported = 0u64;
        let mut first = None;
        while let Some(item) = tokio::time::timeout(TIMEOUT, rx.recv()).await.unwrap() {
            match item {
                Output::Line { text, .. } => {
                    assert_eq!(text.len(), 100);
                    first.get_or_insert(text);
                    got += 1;
                }
                Output::Dropped { lines, .. } => reported += lines,
            }
        }
        let stats = pump.await.unwrap();
        assert_eq!(stats.bytes, LINES * 101);
        assert_eq!(stats.lines, got);
        assert_eq!(stats.lines + stats.dropped, LINES);
        assert!(stats.dropped > 0);
        assert_eq!(reported, stats.dropped);
        assert_eq!(src.dropped(), stats.dropped);
        assert!(first.unwrap().starts_with("0 x"));
    }

    /// verifies: O-2c; spec: §12.2
    #[tokio::test]
    async fn drop_summary_precedes_the_next_line_and_is_logged() {
        let (tx, mut rx) = mpsc::channel(2);
        let src = source();
        let (mut w, r) = tokio::io::duplex(1 << 16);
        let pump = tokio::spawn(pump(r, Arc::clone(&src), Stream::Stdout, tx, MAX_LINE));
        // Five lines into a channel of two: three are dropped.
        w.write_all(b"1\n2\n3\n4\n5\n").await.unwrap();
        w.flush().await.unwrap();
        while src.dropped() < 3 {
            tokio::task::yield_now().await;
        }
        let mut seen = Vec::new();
        for _ in 0..2 {
            if let Some(Output::Line { text, .. }) = rx.recv().await {
                seen.push(text);
            }
        }
        // The channel has drained; the next line is preceded by the count.
        w.write_all(b"6\n").await.unwrap();
        drop(w);
        let (log, mem) = Logger::memory(LogLevel::Debug, LogFormat::Text);
        while let Some(item) = rx.recv().await {
            log_output(&log, &item);
        }
        assert_eq!(seen, ["1", "2"]);
        let lines = mem.lines();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with("WARN  workers/server#3[77] dropped 3 lines from server#3"));
        assert!(lines[1].ends_with("INFO  workers/server#3[77] 6"));
        let stats = pump.await.unwrap();
        assert_eq!((stats.lines, stats.dropped), (3, 3));
    }

    /// verifies: O-2c; spec: §12.2
    #[tokio::test]
    async fn reading_continues_when_the_receiver_is_gone() {
        let (tx, rx) = mpsc::channel(4);
        drop(rx);
        let (mut w, r) = tokio::io::duplex(64);
        let pump = tokio::spawn(pump(r, source(), Stream::Stdout, tx, MAX_LINE));
        for _ in 0..100 {
            w.write_all(b"line that nobody will ever read\n")
                .await
                .unwrap();
        }
        drop(w);
        let stats = tokio::time::timeout(TIMEOUT, pump).await.unwrap().unwrap();
        assert_eq!(stats.dropped, 100);
        assert_eq!(stats.bytes, 3200);
    }

    /// verifies: O-3; spec: §12.2
    #[tokio::test]
    async fn file_output_gets_plain_lines_with_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server_3.log");
        let sink = FileSink::open(&path, 64, 1).unwrap();
        let (tx, rx) = mpsc::channel(CHANNEL_LINES);
        let (mut w, r) = tokio::io::duplex(64);
        let pump = tokio::spawn(pump(r, source(), Stream::Stdout, tx, MAX_LINE));
        let writer = std::thread::spawn(move || sink.run(rx));
        for i in 0..10 {
            w.write_all(format!("output line {i}\n").as_bytes())
                .await
                .unwrap();
        }
        drop(w);
        pump.await.unwrap();
        tokio::task::spawn_blocking(move || writer.join().unwrap().unwrap())
            .await
            .unwrap();
        let live = std::fs::read_to_string(&path).unwrap();
        let old = std::fs::read_to_string(dir.path().join("server_3.log.1")).unwrap();
        assert!(live.ends_with("output line 9\n"));
        assert!(old.len() <= 64 && live.len() <= 64);
        assert!(format!("{old}{live}").contains("output line 5\noutput line 6\n"));
    }
}
