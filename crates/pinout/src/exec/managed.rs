//! The managed channel of one launch (spec §10.1, MP-1; DESIGN §10.1).
//!
//! The runtime owns the socket and nothing else: it gives the child one
//! end of a stream socket pair as fd 3, forwards every line it reads as
//! [`Event::ManagedLine`], reports end-of-file as
//! [`Event::ManagedClosed`], and writes the lines of
//! [`pinout_core::Effect::ManagedSend`]. The grammar, the handshake and
//! the rate limit are the core's.
//!
//! ```text
//! core ── ManagedSend ──► Channel::send ── try_send ──► queue (256) ──► writer task ──► socket
//! socket ──► reader task ── lines of at most 16 KiB ──► Event::ManagedLine ──► supervisor
//! ```
//!
//! Neither direction can hold the supervisor up: a line for a process
//! that does not read waits in the queue, and is dropped when the queue
//! is full. pinout holds the only other end of the socket, so the child
//! reads end-of-file when pinout dies. A line is never logged: it may
//! hold a secret setting in clear.

use std::io;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::Duration;

use pinout_core::event::{Event, SlotRef};
use pinout_core::managed::proto::MAX_LINE;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Notify, mpsc};

use super::Ctx;
use crate::observe::log::InstanceLogger;
use crate::os::pidfd::Process;

/// The descriptor number of the channel in the child (`PINOUT_FD`).
pub const CHILD_FD: i32 = 3;
/// Lines that may wait to be written to one process.
pub const QUEUE_LINES: usize = 256;
/// How long after end-of-file the process is given to be seen exiting,
/// before the end-of-file is reported as a channel closed by a process
/// that runs on (spec §10.2).
pub const EXIT_GRACE: Duration = Duration::from_millis(500);

/// pinout's end of a managed channel, before its tasks are started.
#[derive(Debug)]
pub struct Pending {
    read: OwnedReadHalf,
    write: OwnedWriteHalf,
}

/// Makes the socket pair of a launch: the child's end, and pinout's.
/// Must be called on the runtime.
///
/// # Errors
///
/// The pair cannot be made or registered with the runtime.
pub fn pair() -> io::Result<(OwnedFd, Pending)> {
    // Both ends are close-on-exec: the child gets its end as fd 3 through
    // the spawn's extra descriptor, and no other child inherits either.
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    ours.set_nonblocking(true)?;
    let (read, write) = UnixStream::from_std(ours)?.into_split();
    Ok((theirs.into(), Pending { read, write }))
}

/// The sending side of a channel.
#[derive(Debug)]
pub struct Channel {
    tx: mpsc::Sender<String>,
}

impl Channel {
    /// Queues one line (without its newline) for the process. Never
    /// waits. False if the channel is closed or its queue is full: the
    /// line is dropped.
    pub fn send(&self, line: String) -> bool {
        self.tx.try_send(line).is_ok()
    }
}

/// Splits what was read into lines (spec §10.1): a line longer than
/// [`MAX_LINE`] bytes is skipped up to its newline; bytes that are not
/// UTF-8 are replaced.
#[derive(Debug, Default)]
pub struct Lines {
    line: Vec<u8>,
    skipping: bool,
}

/// What [`Lines::push`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// A whole line, without its newline.
    Line(String),
    /// A line that was too long, now skipped.
    TooLong,
}

impl Lines {
    /// Takes the next bytes read; calls `emit` for every line they end.
    pub fn push(&mut self, mut chunk: &[u8], mut emit: impl FnMut(Found)) {
        while !chunk.is_empty() {
            let (piece, newline, rest) = match chunk.iter().position(|b| *b == b'\n') {
                Some(i) => (
                    chunk.get(..i).unwrap_or_default(),
                    true,
                    chunk.get(i.saturating_add(1)..).unwrap_or_default(),
                ),
                None => (chunk, false, &[][..]),
            };
            chunk = rest;
            if !self.skipping {
                if self.line.len().saturating_add(piece.len()) > MAX_LINE {
                    self.skipping = true;
                    self.line.clear();
                } else {
                    self.line.extend_from_slice(piece);
                }
            }
            if newline {
                if self.skipping {
                    self.skipping = false;
                    emit(Found::TooLong);
                } else {
                    emit(Found::Line(
                        String::from_utf8_lossy(&self.line).into_owned(),
                    ));
                }
                self.line.clear();
            }
        }
    }
}

/// Writes the queued lines until the queue is dropped or a write fails
/// (the process has closed its end, or is gone).
async fn write_lines(mut socket: OwnedWriteHalf, mut rx: mpsc::Receiver<String>) {
    while let Some(mut line) = rx.recv().await {
        line.push('\n');
        if socket.write_all(line.as_bytes()).await.is_err() {
            break;
        }
    }
}

/// What the reader and the exit watcher of a launch share.
#[derive(Debug, Default)]
pub struct Shared {
    /// Told by the exit watcher once the process has been reaped.
    exited: Notify,
}

impl Shared {
    /// The process has been reaped: the reader takes what is left on the
    /// socket and ends.
    pub fn process_exited(&self) {
        self.exited.notify_one();
    }
}

/// Starts the writer of a channel and returns the sending side and the
/// reading half, which [`read`] takes once `Spawned` has been sent.
pub fn start_writer(ctx: &Arc<Ctx>, pending: Pending) -> (Channel, OwnedReadHalf) {
    let (tx, rx) = mpsc::channel(QUEUE_LINES);
    super::spawn("managed writer", ctx, write_lines(pending.write, rx));
    (Channel { tx }, pending.read)
}

/// Sends what the reader found to the supervisor.
async fn forward(
    ctx: &Ctx,
    slot: SlotRef,
    found: &mut Vec<Found>,
    noted: &mut bool,
    log: &InstanceLogger,
) {
    for f in found.drain(..) {
        match f {
            Found::Line(line) => ctx.send(Event::ManagedLine(slot, line)).await,
            Found::TooLong if *noted => {}
            Found::TooLong => {
                *noted = true;
                log.warning(&format!(
                    "a managed message longer than {MAX_LINE} bytes was skipped"
                ));
            }
        }
    }
}

/// The reader of a channel: forwards every line as
/// [`Event::ManagedLine`], in order, until end-of-file, a read error, or
/// the exit of the process.
///
/// Returns true if it has reported [`Event::ManagedClosed`]: the channel
/// ended while the process ran on. Otherwise the process has exited, and
/// the exit watcher reports the end of the channel after the exit, so
/// that the core never takes the end-of-file of a dying process for a
/// process that closed its channel.
pub async fn read(
    ctx: Arc<Ctx>,
    slot: SlotRef,
    mut socket: OwnedReadHalf,
    shared: Arc<Shared>,
    process: Arc<Process>,
    log: InstanceLogger,
) -> bool {
    let mut lines = Lines::default();
    let mut found: Vec<Found> = Vec::new();
    let mut buf = vec![0u8; 4096];
    let mut noted = false;
    let exited = loop {
        let read = tokio::select! {
            biased;
            r = socket.read(&mut buf) => r,
            () = shared.exited.notified() => break true,
        };
        match read {
            Ok(0) => break false,
            Ok(n) => {
                lines.push(buf.get(..n).unwrap_or_default(), |f| found.push(f));
                forward(&ctx, slot, &mut found, &mut noted, &log).await;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break false,
        }
    };
    if exited {
        // What the process wrote before it died is still delivered; a
        // descendant that holds the descriptor is not waited for.
        loop {
            match socket.try_read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => lines.push(buf.get(..n).unwrap_or_default(), |f| found.push(f)),
            }
        }
        forward(&ctx, slot, &mut found, &mut noted, &log).await;
        return false;
    }
    // End-of-file: of a process that is exiting, as a rule.
    if matches!(process.wait_for(EXIT_GRACE).await, Ok(Some(_))) {
        return false;
    }
    ctx.send(Event::ManagedClosed(slot)).await;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(chunks: &[&[u8]]) -> Vec<Found> {
        let mut lines = Lines::default();
        let mut out = Vec::new();
        for c in chunks {
            lines.push(c, |f| out.push(f));
        }
        out
    }

    /// verifies: MP-1; spec: §10.1
    #[test]
    fn lines_are_split_whatever_the_chunks() {
        let line = |s: &str| Found::Line(s.to_owned());
        assert_eq!(
            feed(&[b"hello 1 ready\nsta", b"tus a b", b"\n\nrest"]),
            vec![line("hello 1 ready"), line("status a b"), line("")]
        );
        // Bytes that are not UTF-8 are replaced, not refused.
        assert_eq!(feed(&[b"status \xff\n"]), vec![line("status \u{fffd}")]);
    }

    /// verifies: MP-1; spec: §10.1
    #[test]
    fn a_line_over_the_limit_is_skipped_to_its_newline() {
        let long = vec![b'x'; MAX_LINE + 1];
        let exact = vec![b'y'; MAX_LINE];
        let mut input = long.clone();
        input.extend_from_slice(b"\nready\n");
        input.extend_from_slice(&exact);
        input.push(b'\n');
        // Fed byte by byte in the middle, to cross every boundary.
        let (head, tail) = input.split_at(MAX_LINE - 2);
        let mut lines = Lines::default();
        let mut out = Vec::new();
        lines.push(head, |f| out.push(f));
        for b in tail {
            lines.push(std::slice::from_ref(b), |f| out.push(f));
        }
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], Found::TooLong);
        assert_eq!(out[1], Found::Line("ready".to_owned()));
        assert_eq!(out[2], Found::Line(String::from_utf8(exact).unwrap()));
    }
}
