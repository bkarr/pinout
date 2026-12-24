//! `--managed`: the managed-process protocol on the descriptor named by
//! `PINOUT_FD` (pinout's specification §10), played as the flags say.
//!
//! One thread reads pinout's lines and answers them. What it learns is
//! kept in [`Shared`], which the sequence writer follows.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// How the process plays the protocol.
#[derive(Default, Clone)]
pub struct Opts {
    /// The version in `hello`.
    pub version: u32,
    /// The capabilities in `hello`, in order.
    pub caps: Vec<String>,
    /// Never send `hello`.
    pub no_hello: bool,
    /// Rewritten with the current settings and hold state at each change.
    pub settings_file: Option<String>,
    /// Every line received (`< line`) and sent (`> line`) is appended.
    pub log: Option<String>,
    /// `set` of these names is answered with `nack`.
    pub nack: Vec<String>,
    /// `set`, `hold` and `release` are never answered.
    pub no_ack: bool,
    /// ... or answered after this long.
    pub slow_ack: Option<Duration>,
    /// `ready` is sent this long after `settings-end`.
    pub ready_after: Duration,
    /// `ready` is never sent.
    pub never_ready: bool,
    /// `ping` is not answered ...
    pub no_pong: bool,
    /// ... after this many answers.
    pub pong_count: Option<u64>,
    /// `stop` is ignored.
    pub ignore_stop: bool,
    /// Sent as `status <text>` after the handshake.
    pub status: Option<String>,
    /// Sent as one `metric <pair> …` after the handshake.
    pub metric: Vec<String>,
    /// `status tick <n>` and `metric ticks=<n>` are sent this often.
    pub status_every: Option<Duration>,
    /// Lines sent as they are after the handshake.
    pub send_raw: Vec<String>,
    /// This many `status` lines are sent at once after the handshake.
    pub flood_status: u64,
    /// `stop` ends the process at once, with status 0.
    pub exit_on_stop: bool,
}

/// What the protocol thread has learnt.
#[derive(Default)]
pub struct State {
    /// The settings, by name.
    pub settings: BTreeMap<String, String>,
    /// True between `hold` and `release`.
    pub held: bool,
    /// True once `settings-end` has come.
    pub configured: bool,
    /// True once `stop` has come (and is not ignored), or the channel
    /// has closed.
    pub stop: bool,
    /// Counts every change, so that a follower notices one.
    pub version: u64,
}

/// The state, and the lock a writer holds while it writes an item: the
/// protocol thread takes it before it acknowledges, so that an `ack`
/// means that nothing is being written under the old state any more.
#[derive(Default)]
pub struct Shared {
    pub state: Mutex<State>,
    pub changed: Condvar,
    pub writing: Mutex<()>,
    /// Set once the process should end: `stop`, or end-of-file.
    pub stopping: AtomicBool,
}

struct Session {
    opts: Opts,
    shared: Arc<Shared>,
    out: Arc<Mutex<UnixStream>>,
    pongs: u64,
}

fn append(path: Option<&String>, line: &str) {
    if let Some(path) = path {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            // In one write: `writeln!` makes two, and a line of the other
            // thread could come between the text and its end.
            let _ = f.write_all(format!("{line}\n").as_bytes());
        }
    }
}

fn send(out: &Mutex<UnixStream>, log: Option<&String>, line: &str) {
    append(log, &format!("> {line}"));
    let mut out = out.lock().unwrap();
    let _ = out.write_all(format!("{line}\n").as_bytes());
}

impl Session {
    fn send(&self, line: &str) {
        send(&self.out, self.opts.log.as_ref(), line);
    }

    fn write_settings(&self) {
        let Some(path) = &self.opts.settings_file else {
            return;
        };
        let state = self.shared.state.lock().unwrap();
        let mut text = String::new();
        for (k, v) in &state.settings {
            text.push_str(&format!("{k}={v}\n"));
        }
        text.push_str(&format!("held={}\n", state.held));
        text.push_str(&format!("configured={}\n", state.configured));
        drop(state);
        crate::write_file(path, &text);
    }

    fn change(&self, f: impl FnOnce(&mut State)) {
        let mut state = self.shared.state.lock().unwrap();
        f(&mut state);
        state.version += 1;
        drop(state);
        self.shared.changed.notify_all();
        self.write_settings();
    }

    /// Answers a `set`, `hold` or `release` once nothing is written
    /// under the old state any more.
    fn answer(&self, id: &str, nack: Option<&str>) {
        if self.opts.no_ack {
            return;
        }
        drop(self.shared.writing.lock().unwrap());
        let line = match nack {
            Some(reason) => format!("nack {id} {reason}"),
            None => format!("ack {id}"),
        };
        match self.opts.slow_ack {
            None => self.send(&line),
            Some(delay) => {
                let (out, log) = (Arc::clone(&self.out), self.opts.log.clone());
                std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    send(&out, log.as_ref(), &line);
                });
            }
        }
    }

    fn after_handshake(&self) {
        let o = &self.opts;
        if o.caps.iter().any(|c| c == "ready") && !o.never_ready {
            let (out, log, delay) = (Arc::clone(&self.out), o.log.clone(), o.ready_after);
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                send(&out, log.as_ref(), "ready");
            });
        }
        if let Some(text) = &o.status {
            self.send(&format!("status {text}"));
        }
        if !o.metric.is_empty() {
            self.send(&format!("metric {}", o.metric.join(" ")));
        }
        for line in &o.send_raw {
            self.send(line);
        }
        for i in 0..o.flood_status {
            self.send(&format!("status flood {i}"));
        }
        if let Some(every) = o.status_every {
            let (out, log) = (Arc::clone(&self.out), o.log.clone());
            std::thread::spawn(move || {
                let mut n = 0u64;
                loop {
                    n += 1;
                    std::thread::sleep(every);
                    send(&out, log.as_ref(), &format!("status tick {n}"));
                    send(&out, log.as_ref(), &format!("metric ticks={n}"));
                }
            });
        }
    }

    fn handle(&mut self, line: &str) {
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        match verb {
            "welcome" | "reject" => {}
            "setting" => {
                let (name, value) = rest.split_once(' ').unwrap_or((rest, ""));
                self.change(|s| {
                    s.settings.insert(name.to_owned(), value.to_owned());
                });
            }
            "settings-end" => {
                self.change(|s| s.configured = true);
                self.after_handshake();
            }
            "set" => {
                let mut parts = rest.splitn(3, ' ');
                let id = parts.next().unwrap_or_default();
                let name = parts.next().unwrap_or_default();
                let value = parts.next().unwrap_or_default();
                if self.opts.nack.iter().any(|n| n == name) {
                    self.answer(id, Some("refused by --nack"));
                } else {
                    if !self.opts.no_ack {
                        self.change(|s| {
                            s.settings.insert(name.to_owned(), value.to_owned());
                        });
                    }
                    self.answer(id, None);
                }
            }
            "hold" => {
                self.change(|s| s.held = true);
                // The hold of the handshake (before `settings-end`)
                // needs no answer.
                if self.shared.state.lock().unwrap().configured {
                    self.answer(rest, None);
                }
            }
            "release" => {
                self.change(|s| s.held = false);
                self.answer(rest, None);
            }
            "ping" => {
                let answer =
                    !self.opts.no_pong && self.opts.pong_count.is_none_or(|n| self.pongs < n);
                if answer {
                    self.pongs += 1;
                    self.send(&format!("pong {rest}"));
                }
            }
            "stop" if !self.opts.ignore_stop => {
                if self.opts.exit_on_stop {
                    std::process::exit(0);
                }
                self.shared.stopping.store(true, Ordering::Release);
                self.change(|s| s.stop = true);
            }
            _ => {}
        }
    }
}

/// Starts the protocol thread. Returns the shared state and the thread,
/// which ends at end-of-file or after `stop`.
pub fn start(opts: Opts) -> (Arc<Shared>, std::thread::JoinHandle<()>) {
    let fd: i32 = std::env::var("PINOUT_FD")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| crate::usage("--managed needs PINOUT_FD"));
    // SAFETY: pinout gave us this descriptor for the channel, and nothing
    // else in this process owns it.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    let reader = stream
        .try_clone()
        .unwrap_or_else(|e| crate::usage(&format!("fd {fd}: {e}")));
    let shared = Arc::new(Shared::default());
    let mut session = Session {
        opts,
        shared: Arc::clone(&shared),
        out: Arc::new(Mutex::new(stream)),
        pongs: 0,
    };
    let thread = std::thread::spawn(move || {
        if !session.opts.no_hello {
            let mut hello = format!("hello {}", session.opts.version);
            for cap in &session.opts.caps {
                hello.push(' ');
                hello.push_str(cap);
            }
            session.send(&hello);
        }
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            append(session.opts.log.as_ref(), &format!("< {line}"));
            session.handle(&line);
            if session.shared.stopping.load(Ordering::Acquire) {
                return;
            }
        }
        // End-of-file: pinout is gone, or has closed the channel.
        append(session.opts.log.as_ref(), "< EOF");
        session.shared.stopping.store(true, Ordering::Release);
        session.change(|s| s.stop = true);
    });
    (shared, thread)
}
