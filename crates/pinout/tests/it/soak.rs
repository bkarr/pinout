//! Soak and chaos (TESTING §10.2, §10.3): the example applications under
//! load, with a random operator action several times a second, and, in
//! the chaos run, random faults on top.
//!
//! Both tests are `#[ignore]`d. `PINOUT_SOAK_SECS` sets how long each
//! runs (default 60), `PINOUT_SOAK_SEED` the random sequence (default:
//! from the clock; printed, so that a run can be repeated). The numbers
//! are printed at the end; see them with `--nocapture`.
//!
//! Checked throughout: every status document is consistent with what
//! was asked for; a counter value is never given to a second slot; no
//! tick is lost or doubled on its way through any tap; pinout's memory,
//! descriptors and threads and the names in `/dev/shm` do not grow. At
//! the end the application shuts down cleanly, and nothing is left.

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::examples::{config_of, start};
use crate::harness::{Run, alive, kill, msg, pinout_bin, shm_names, wait_until};
use crate::m6::{CopyReader, SeqResult, dropped_copies};
use crate::more::json_of;
use crate::p2::group_slots;

fn soak_time() -> Duration {
    let secs = std::env::var("PINOUT_SOAK_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    Duration::from_secs(secs)
}

/// A small generator (xorshift64*): the runs must be repeatable from a
/// seed, not strong.
struct Rng(u64);

impl Rng {
    fn new(salt: u64) -> Self {
        let seed = std::env::var("PINOUT_SOAK_SEED")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos() as u64
            });
        eprintln!("PINOUT_SOAK_SEED={seed}");
        Self((seed ^ salt) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// What `/proc` says about pinout at one moment.
#[derive(Debug, Clone, Copy)]
struct Sample {
    rss_kb: u64,
    fds: u64,
    threads: u64,
    shm: u64,
}

fn sample(pid: u32, id: &str) -> Option<Sample> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let field = |name: &str| -> Option<u64> {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.split_whitespace().next()?.parse().ok())
    };
    Some(Sample {
        rss_kb: field("VmRSS:")?,
        fds: std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?.count() as u64,
        threads: field("Threads:")?,
        shm: shm_names(id).len() as u64,
    })
}

/// Samples pinout once a second, on a thread of its own, until told to
/// stop: an action of the driver may take many seconds.
struct Sampler {
    stop: Arc<AtomicBool>,
    samples: Arc<Mutex<Vec<Sample>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Sampler {
    fn start(run: &Run, warm_up: Duration) -> Self {
        let (pid, id) = (run.pid, run.id.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let samples = Arc::new(Mutex::new(Vec::new()));
        let (s, v) = (Arc::clone(&stop), Arc::clone(&samples));
        let thread = std::thread::spawn(move || {
            let started = Instant::now();
            while !s.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(500));
                if started.elapsed() >= warm_up {
                    v.lock().unwrap().extend(sample(pid, &id));
                }
            }
        });
        Self {
            stop,
            samples,
            thread: Some(thread),
        }
    }

    fn finish(mut self) -> Vec<Sample> {
        self.stop.store(true, Ordering::Release);
        self.thread.take().unwrap().join().unwrap();
        std::mem::take(&mut self.samples.lock().unwrap())
    }
}

fn median(mut v: Vec<u64>) -> u64 {
    v.sort_unstable();
    v[v.len() / 2]
}

/// The resource check: the last third of the run against the first
/// (after a warm-up), each by its median.
fn assert_bounded(samples: &[Sample], what: &str) {
    assert!(samples.len() >= 9, "{what}: only {} samples", samples.len());
    let third = samples.len() / 3;
    let (first, last) = (&samples[..third], &samples[samples.len() - third..]);
    let med = |s: &[Sample], f: fn(&Sample) -> u64| median(s.iter().map(f).collect());
    let max = |f: fn(&Sample) -> u64| samples.iter().map(f).max().unwrap();
    type Field = fn(&Sample) -> u64;
    let rows: [(&str, Field, u64); 4] = [
        // Allowed growth: a quarter and 4 MiB; a handful of descriptors
        // (a tap, a restart in flight); the blocking pool's idle threads.
        ("rss_kb", |s| s.rss_kb, 0),
        ("fds", |s| s.fds, 16),
        ("threads", |s| s.threads, 16),
        ("shm names", |s| s.shm, 4),
    ];
    for (name, f, slack) in rows {
        let (a, b) = (med(first, f), med(last, f));
        eprintln!(
            "{what}: {name}: first third {a}, last third {b}, max {}",
            max(f)
        );
        let allowed = if name == "rss_kb" {
            a + a / 4 + 4096
        } else {
            a + slack
        };
        assert!(b <= allowed, "{what}: {name} grew from {a} to {b}");
    }
}

/// The quotes example and what the driver knows about it.
struct Quotes {
    run: Run,
    rng: Rng,
    chaos: bool,
    /// The copy reader of the tap in place, and whether the tap was
    /// asked for as `unordered`.
    tap: Option<CopyReader>,
    taps: u64,
    copies: u64,
    /// The `port` counter value each server slot was seen with.
    ports: BTreeMap<u64, String>,
    servers: u64,
    tee_kills: u64,
    /// Commands that took more than 3 s.
    slow: u64,
    /// Copies the taps said they dropped (the copy queue was full).
    dropped: u64,
    kills: u64,
    unordered: u64,
    /// Commands that failed, by verb (expected only under chaos).
    failed: BTreeMap<String, u64>,
    done: BTreeMap<String, u64>,
    last_fault: Instant,
    samples: Vec<Sample>,
}

impl Quotes {
    fn start(chaos: bool, salt: u64) -> Self {
        let run = start(
            "quotes",
            &config_of("quotes"),
            &[
                "requests=500".to_owned(),
                "servers=3".to_owned(),
                "tick=500us".to_owned(),
                "ping=1s".to_owned(),
            ],
        );
        run.wait_running();
        Self {
            run,
            rng: Rng::new(salt),
            chaos,
            tap: None,
            taps: 0,
            copies: 0,
            ports: BTreeMap::new(),
            servers: 3,
            tee_kills: 0,
            slow: 0,
            dropped: 0,
            kills: 0,
            unordered: 0,
            failed: BTreeMap::new(),
            done: BTreeMap::new(),
            last_fault: Instant::now() - Duration::from_secs(3600),
            samples: Vec::new(),
        }
    }

    /// Sends a command. In the soak every command must succeed; under
    /// chaos one may fail (a writer was killed or frozen in the middle
    /// of a `set`, say), which is counted.
    fn ctl(&mut self, args: &[&str]) -> Option<String> {
        let (asked, mark) = (Instant::now(), self.run.mark());
        let out = self.run.ctl(args);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        if asked.elapsed() > Duration::from_secs(3) {
            // Worth a look: what pinout logged meanwhile.
            eprintln!("slow: ctl {args:?} took {:?}:", asked.elapsed());
            for r in self.run.records().iter().skip(mark) {
                eprintln!(
                    "  | {} {} {} {}",
                    r["ts"].as_str().unwrap_or(""),
                    r["group"].as_str().unwrap_or("-"),
                    r["index"],
                    msg(r)
                );
            }
            self.slow += 1;
        }
        let verb = args[0].to_owned();
        if out.status.success() {
            *self.done.entry(verb).or_default() += 1;
            return Some(text);
        }
        assert!(
            self.chaos,
            "ctl {args:?} failed: {text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        if !matches!(out.status.code(), Some(5)) {
            self.where_it_waits();
        }
        assert!(
            matches!(out.status.code(), Some(5)),
            "ctl {args:?}: {out:?}"
        );
        *self.failed.entry(verb).or_default() += 1;
        None
    }

    fn status(&mut self) -> Value {
        let text = self.ctl(&["status"]).expect("status always answers");
        json_of(&text)
    }

    /// One look at the status document, and what must hold in it.
    fn check_status(&mut self) {
        let doc = self.status();
        assert_eq!(doc["v"], 1, "{doc}");
        let state = doc["app"]["state"].as_str().unwrap();
        assert!(matches!(state, "running" | "degraded"), "{doc}");
        if !self.chaos {
            assert_eq!(state, "running", "{doc}");
        }
        // Counters (S-9, NS-3): a slot keeps its value, and no value is
        // ever given to a second slot.
        for slot in group_slots(&doc, "server") {
            let index = slot["index"].as_u64().unwrap();
            let port = slot["vars"]["port"].to_string();
            if let Some(known) = self.ports.get(&index) {
                assert_eq!(*known, port, "slot {index} changed its port: {doc}");
            } else {
                assert!(
                    !self.ports.values().any(|p| *p == port),
                    "port {port} of slot {index} was used before: {:?}",
                    self.ports
                );
                self.ports.insert(index, port);
            }
        }
        let live = group_slots(&doc, "server")
            .iter()
            .filter(|s| s["state"] != "stopped")
            .count() as u64;
        assert!(live <= 8, "{doc}");
        if !self.chaos {
            assert_eq!(
                group_slots(&doc, "server").len() as u64,
                self.servers,
                "{doc}"
            );
            assert_eq!(group_slots(&doc, "ticker").len(), 2, "{doc}");
        }
        // The taps shown are the taps asked for.
        let shown = doc["taps"].as_array().map_or(0, Vec::len);
        if !self.chaos {
            assert_eq!(shown, usize::from(self.tap.is_some()), "{doc}");
        }
        assert!(shown <= 1, "{doc}");
    }

    fn tapped_now(&mut self) -> bool {
        self.status()["taps"]
            .as_array()
            .is_some_and(|t| !t.is_empty())
    }

    fn tap(&mut self) {
        let unordered = self.chaos && self.rng.below(3) == 0;
        let args: &[&str] = if unordered {
            &["tap", "ticks_q", "unordered"]
        } else {
            &["tap", "ticks_q"]
        };
        let Some(reply) = self.ctl(args) else {
            // A failed tap was reverted, or is still being reverted.
            wait_until("the failed tap to be gone", || !self.tapped_now());
            return;
        };
        let copy = json_of(&reply)["queue"].as_str().unwrap().to_owned();
        self.taps += 1;
        self.unordered += u64::from(unordered);
        let result = self.run.path(&format!("copy{}.result", self.taps));
        self.tap = Some(CopyReader::start(&copy, &result));
    }

    fn untap(&mut self) {
        let unordered = self.chaos && self.rng.below(3) == 0;
        let args: &[&str] = if unordered {
            &["untap", "ticks_q", "unordered"]
        } else {
            &["untap", "ticks_q"]
        };
        self.unordered += u64::from(unordered);
        let mark = self.run.mark();
        if self.ctl(args).is_none() {
            // Suspended (a writer did not answer): it goes on when the
            // writer is back, or when asked again.
            let deadline = Instant::now() + Duration::from_secs(120);
            while self.tapped_now() {
                assert!(Instant::now() < deadline, "the untap never finished");
                std::thread::sleep(Duration::from_millis(500));
                let _ = self.ctl(&["untap", "ticks_q"]);
            }
        }
        let dropped = dropped_copies(&self.run, mark);
        self.dropped += dropped;
        let copied = self.tap.take().unwrap().finish();
        // What the observer saw is what went by: nothing twice, and
        // nothing missing that the tap did not count as dropped. (A
        // killed tee cannot say what it dropped.)
        if self.chaos {
            copied.assert_copy(u64::MAX, false);
        } else {
            copied.assert_copy(dropped, true);
        }
        self.copies += copied.get("items");
    }

    /// A command got no answer: what pinout and its children were doing
    /// (the taps' phases, every process's state and kernel wait).
    fn where_it_waits(&self) {
        let out = self.run.ctl(&["status"]);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        eprintln!("--- status, after the command got no answer:\n{text}");
        let mut pids: Vec<(String, u32)> = Vec::new();
        if let Ok(doc) = serde_json::from_str::<Value>(&text) {
            for group in ["ticker", "auditor", "server"] {
                for s in group_slots(&doc, group) {
                    if let Some(pid) = s["pid"].as_u64().and_then(|p| u32::try_from(p).ok()) {
                        pids.push((format!("{group} #{}", s["index"]), pid));
                    }
                }
            }
        }
        if let Some(pid) = self.tee_pid() {
            pids.push(("tee".to_owned(), pid));
        }
        for (who, pid) in pids {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .unwrap_or("?")
                .to_owned();
            let wchan = std::fs::read_to_string(format!("/proc/{pid}/wchan")).unwrap_or_default();
            eprintln!("--- {who} (pid {pid}): state {state}, wchan {wchan}");
        }
    }

    fn live_pids(&mut self, group: &str) -> Vec<u32> {
        let doc = self.status();
        group_slots(&doc, group)
            .iter()
            .filter(|s| s["state"] == "ready")
            .filter_map(|s| u32::try_from(s["pid"].as_u64()?).ok())
            .collect()
    }

    fn tee_pid(&self) -> Option<u32> {
        let manifest = format!("/dev/shm/{}.manifest", self.run.control_queue());
        std::fs::read_to_string(manifest)
            .ok()?
            .lines()
            .filter_map(|l| l.strip_prefix("proc pinout.tee "))
            .filter_map(|l| l.split_whitespace().nth(1)?.parse().ok())
            .find(|pid| alive(*pid))
    }

    /// One random operator action (TESTING §10.2).
    fn operate(&mut self) {
        match self.rng.below(12) {
            0 => {
                self.ctl(&["restart", "server"]);
            }
            1 => {
                let i = self.rng.below(2).to_string();
                self.ctl(&["restart", "ticker", &format!("#{i}")]);
            }
            2 => {
                // Stop a server slot and start it again.
                let doc = self.status();
                let slots = group_slots(&doc, "server");
                let pick = &slots[self.rng.below(slots.len() as u64) as usize];
                let index = format!("#{}", pick["index"]);
                self.ctl(&["stop", "server", &index]);
                self.ctl(&["start", "server", &index]);
            }
            3 => {
                let n = 3 + self.rng.below(4);
                if self.ctl(&["scale", "server", &n.to_string()]).is_some() {
                    self.servers = n;
                }
            }
            4 => {
                self.ctl(&["reload"]);
            }
            5..=7 => {
                if self.tap.is_some() {
                    self.untap();
                } else {
                    self.tap();
                }
            }
            8 | 9 => {
                let pace = format!("pace=p{}", self.rng.below(1000));
                self.ctl(&["set", "ticker", &pace]);
            }
            10 => {
                self.ctl(&["describe"]);
            }
            _ => self.check_status(),
        }
    }

    /// One random fault (TESTING §10.3).
    fn fault(&mut self) {
        self.last_fault = Instant::now();
        match self.rng.below(5) {
            0 | 1 => {
                // A ticker: a tapped writer, as likely as not.
                let pids = self.live_pids("ticker");
                if let Some(pid) = pids.first() {
                    kill(*pid, "KILL");
                    self.kills += 1;
                }
            }
            2 => {
                // A server, while enough of them are ready for the group
                // to stay above `critical.min_ready`.
                let pids = self.live_pids("server");
                if pids.len() >= 3 {
                    kill(pids[self.rng.below(pids.len() as u64) as usize], "KILL");
                    self.kills += 1;
                }
            }
            3 => {
                if let Some(pid) = self.tee_pid() {
                    kill(pid, "KILL");
                    self.tee_kills += 1;
                }
            }
            _ => {
                // Frozen for longer than its liveness timeout: found and
                // replaced (MP-8).
                let pids = self.live_pids("ticker");
                if let Some(pid) = pids.last().copied() {
                    let mark = self.run.mark();
                    kill(pid, "STOP");
                    self.run.wait_after(mark, "the hang to be found", |r| {
                        msg(r).contains("liveness: no `pong`")
                    });
                    wait_until("the frozen ticker to be gone", || !alive(pid));
                    self.kills += 1;
                }
            }
        }
    }

    fn drive(&mut self, time: Duration) {
        let started = Instant::now();
        let sampler = Sampler::start(&self.run, time / 10);
        let mut actions = 0u64;
        while started.elapsed() < time {
            self.operate();
            actions += 1;
            if self.chaos && self.rng.below(4) == 0 {
                self.fault();
            }
            assert!(!self.run.exited(), "pinout ended by itself");
            std::thread::sleep(Duration::from_millis(50 + self.rng.below(200)));
        }
        self.samples = sampler.finish();
        eprintln!(
            "{}: {actions} actions in {:?}: done {:?}, failed {:?}; {} taps ({} unordered tap/untap), {} copies read, {} copies dropped; {} commands over 3 s; {} instance kills, {} tee kills",
            if self.chaos { "chaos" } else { "soak" },
            started.elapsed(),
            self.done,
            self.failed,
            self.taps,
            self.unordered,
            self.copies,
            self.dropped,
            self.slow,
            self.kills,
            self.tee_kills,
        );
    }

    /// For a stream without its end marker: what pinout logged about the
    /// process that wrote it, to tell how it ended.
    fn print_open_ended(&self, ticks: &SeqResult) {
        let records = self.run.records();
        for line in ticks.streams.iter().filter(|l| l.contains("end=-")) {
            let Some(pid) = line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.rsplit('.').next())
                .and_then(|p| p.parse::<u64>().ok())
            else {
                continue;
            };
            eprintln!("open-ended: {line}; pinout's records of pid {pid}:");
            for r in records.iter().filter(|r| {
                r["pid"].as_u64() == Some(pid) || msg(r).contains(&format!("pid {pid}"))
            }) {
                eprintln!("  | {r}");
            }
        }
    }

    /// The end: the last tap goes, the application shuts down cleanly,
    /// and the auditor's count is looked at.
    fn finish(mut self, what: &str) {
        if self.tap.is_some() {
            self.untap();
        }
        // Under chaos the last fault may still be being repaired.
        wait_until("the application to be running", || {
            self.status()["app"]["state"] == "running"
        });
        self.check_status();
        self.run.shutdown(0);
        let ticks = SeqResult::read(&self.run.path("ticks.result"));
        eprintln!(
            "{what}: the auditor read {} ticks of {} launches ({} ended in order): dups {}, holes {}, reorders {}, incomplete {}",
            ticks.get("items"),
            ticks.get("streams"),
            ticks.get("ended"),
            ticks.get("dups"),
            ticks.get("holes"),
            ticks.get("reorders") + ticks.get("jumps"),
            ticks.get("incomplete"),
        );
        assert!(ticks.is_final, "{ticks:#?}");
        assert!(ticks.get("items") > 1000, "{ticks:#?}");
        assert_eq!(ticks.get("dups"), 0, "{ticks:#?}");
        assert_eq!(ticks.get("malformed"), 0, "{ticks:#?}");
        if self.chaos {
            // A killed tee loses at most the one item it held.
            assert!(ticks.get("holes") <= self.tee_kills, "{ticks:#?}");
            assert!(ticks.get("incomplete") <= self.tee_kills, "{ticks:#?}");
            if self.unordered == 0 && self.tee_kills == 0 {
                ticks.assert_ordered("the ticks");
            }
        } else {
            // No fault, ordered taps only: every tick, once, in order.
            ticks.assert_ordered("the ticks");
            if ticks.get("ended") != ticks.get("streams") {
                self.print_open_ended(&ticks);
            }
            assert_eq!(ticks.get("ended"), ticks.get("streams"), "{ticks:#?}");
        }
        // (A run that was not driven for a time has no samples.)
        if !self.samples.is_empty() {
            assert_bounded(&self.samples, what);
        }
        // `Run`'s drop checks that no object and no process is left.
    }
}

/// verifies: NF-6, MP-9, S-9, SO-5; spec: §10.7, §7.7, §5.4
///
/// TESTING §10.2: the quotes example under steady load, with a random
/// operator action (restart, stop and start, scale, reload, tap, untap,
/// set, status, describe) a few times a second.
#[test]
#[ignore = "soak: PINOUT_SOAK_SECS seconds (default 60)"]
fn soak_quotes_under_operator_actions() {
    let mut app = Quotes::start(false, 0x5041_4b00);
    app.drive(soak_time());
    app.finish("soak");
}

/// One run of the board example in which its fan-out's tee is killed:
/// the tee is started again, the agents finish their work, and the
/// application ends cleanly.
fn board_with_a_killed_fanout() {
    let mut run = start("board", &config_of("board"), &[]);
    let (_, started) = run.wait_for("the fan-out", |r| {
        msg(r).starts_with("fan-out `events` started (pid ")
    });
    let pid: u32 = msg(&started)
        .split("(pid ")
        .nth(1)
        .and_then(|rest| rest.split(')').next()?.parse().ok())
        .unwrap();
    kill(pid, "KILL");
    let (at, _) = run.wait_msg("fan-out `events` ended unexpectedly");
    run.wait_after(at, "the fan-out to be started again", |r| {
        msg(r).starts_with("fan-out `events` started (pid ")
    });
    run.wait_running();
    // The word the workers wait for.
    let go = Command::new(pinout_bin())
        .args(["map", &run.target(), "board", "put", "go", "1"])
        .output()
        .unwrap();
    assert!(go.status.success(), "{go:?}");
    assert_eq!(run.wait_exit(), Some(0), "the board run");
    wait_until("the killed tee to be gone", || !alive(pid));
    // The events written while no tee ran waited in the source: the new
    // tee forwarded every one of them.
    let audit = std::fs::read_to_string(run.path("audit.log")).unwrap_or_default();
    assert_eq!(
        audit.lines().filter(|l| l.starts_with("joined")).count(),
        3,
        "audit.log: {audit:?}"
    );
}

/// verifies: NF-6, NF-7, MP-8, MP-9, BB-7, S-1; spec: §10.7, §10.8, §11.5, §7.6
///
/// TESTING §10.3: the same, with faults: `kill -9` of random instances
/// and of the tap's tee, instances frozen for longer than their liveness
/// timeout; meanwhile the board example is run again and again with its
/// fan-out's tee killed.
#[test]
#[ignore = "chaos: PINOUT_SOAK_SECS seconds (default 60)"]
fn chaos_quotes_and_board_under_random_faults() {
    let time = soak_time();
    let boards = std::thread::spawn(move || {
        let started = Instant::now();
        let mut runs = 0u64;
        while started.elapsed() < time {
            board_with_a_killed_fanout();
            runs += 1;
        }
        runs
    });
    let mut app = Quotes::start(true, 0x4348_414f);
    app.drive(time);
    app.finish("chaos");
    let runs = boards.join().unwrap();
    eprintln!("chaos: {runs} board runs, each with its fan-out killed once");
    assert!(runs > 0);
}

/// verifies: MP-1, MP-3, MP-4, MP-9, MP-9a; spec: §10
///
/// The managed part of the quotes example: the tickers are told by a
/// setting where to write and say when they are ready; the operator
/// changes a setting, and taps and untaps their queue while they write;
/// the auditor sees every tick once and in order.
#[test]
fn quotes_example_managed_tickers() {
    let mut app = Quotes::start(false, 1);
    let doc = app.status();
    let tickers = group_slots(&doc, "ticker");
    assert_eq!(tickers.len(), 2);
    assert!(tickers.iter().all(|s| s["status"] == "ticking"), "{doc}");
    app.ctl(&["set", "ticker", "pace=brisk"]);
    for _ in 0..3 {
        app.tap();
        std::thread::sleep(Duration::from_millis(300));
        app.check_status();
        app.untap();
    }
    assert!(app.copies > 100, "{} ticks copied", app.copies);
    let described = json_of(&app.ctl(&["describe"]).unwrap());
    let slots = group_slots(&described, "ticker");
    assert!(
        slots.len() == 2 && slots.iter().all(|s| s["settings"]["pace"] == "brisk"),
        "{described}"
    );
    app.finish("quotes");
}
