//! The integration harness (TESTING §8.1): runs the real `pinout` binary
//! with a unique application id in a temporary directory, follows its JSON
//! log, and checks on the way out that nothing is left behind.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

/// A bound on how long a test waits for something that should happen at
/// once. It only limits how long a failure takes.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// The `pinout` binary under test.
pub fn pinout_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_pinout"))
}

/// The path of `pinout-testproc`, built on first use.
pub fn testproc() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        if let Some(p) = std::env::var_os("PINOUT_TESTPROC") {
            return PathBuf::from(p);
        }
        let start = pinout_bin();
        let release = !cfg!(debug_assertions);
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "--quiet", "-p", "pinout-testproc"])
            .current_dir(env!("CARGO_MANIFEST_DIR"));
        if release {
            cmd.arg("--release");
        }
        let status = cmd
            .status()
            .expect("cargo is needed to build pinout-testproc");
        assert!(status.success(), "building pinout-testproc failed");
        // The binary is in the profile directory, which is an ancestor of
        // `start`; how many levels up depends on cargo's layout.
        start
            .ancestors()
            .map(|dir| dir.join("pinout-testproc"))
            .find(|path| path.is_file())
            .unwrap_or_else(|| panic!("pinout-testproc was not built above {}", start.display()))
    })
}

/// A unique application id for a test: `t<pid>_<name>_<n>`.
pub fn unique_id(name: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("t{}_{name}_{n}", std::process::id())
}

/// True if `pid` is a running process (a zombie does not count).
pub fn alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|state| state != "Z" && state != "X")
}

/// Waits until `cond` holds; panics with `what` after [`TIMEOUT`].
pub fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < TIMEOUT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until `path` exists and is not empty, and returns its text.
pub fn wait_file(path: &Path) -> String {
    let mut text = String::new();
    wait_until(&format!("{}", path.display()), || {
        text = std::fs::read_to_string(path).unwrap_or_default();
        !text.is_empty()
    });
    text
}

/// Waits until `path` holds a pid, and returns it.
pub fn wait_pid_file(path: &Path) -> u32 {
    wait_file(path).trim().parse().unwrap()
}

/// Sends a signal to a process with `kill(1)`.
pub fn kill(pid: u32, signal: &str) {
    let _ = Command::new("kill")
        .args([&format!("-{signal}"), &pid.to_string()])
        .stderr(Stdio::null())
        .status();
}

/// The names in `/dev/shm` that contain `needle`.
pub fn shm_names(needle: &str) -> Vec<String> {
    std::fs::read_dir("/dev/shm")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.contains(needle))
        .collect()
}

/// The pids of the processes whose environment has `entry`.
pub fn pids_with_env(entry: &str) -> Vec<u32> {
    let mut found = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(env) = std::fs::read(e.path().join("environ")) else {
            continue;
        };
        if env.split(|b| *b == 0).any(|v| v == entry.as_bytes()) && alive(pid) {
            found.push(pid);
        }
    }
    found
}

/// A free TCP port on the loopback interface.
pub fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// `GET path` on the loopback interface: status code and body.
pub fn http_get(port: u16, path: &str) -> Option<(u16, String)> {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .ok()?;
    let mut text = String::new();
    s.read_to_string(&mut text).ok()?;
    let status = text.split(' ').nth(1)?.parse().ok()?;
    let body = text.split_once("\r\n\r\n")?.1.to_owned();
    Some((status, body))
}

/// Milliseconds since the epoch of a record's `ts` (`2026-12-12T10:00:00.123Z`).
/// Only differences are used, so the date is reduced to days in a
/// 31-day month: good for runs that do not cross a month.
pub fn ts_millis(record: &Value) -> i64 {
    let ts = record["ts"].as_str().unwrap();
    let n = |range: std::ops::Range<usize>| ts[range].parse::<i64>().unwrap();
    let (day, h, m, s, ms) = (n(8..10), n(11..13), n(14..16), n(17..19), n(20..23));
    (((day * 24 + h) * 60 + m) * 60 + s) * 1000 + ms
}

/// The present time, as [`ts_millis`] has it for a record written now.
pub fn now_millis() -> i64 {
    const DAY: i64 = 24 * 60 * 60 * 1000;
    let since = std::time::UNIX_EPOCH.elapsed().unwrap();
    let ms = i64::try_from(since.as_millis()).unwrap();
    // The day of the month, counted in years that begin on 1 March and
    // from 0000-03-01, 719468 days before the epoch.
    let of_era = (ms / DAY + 719_468) % 146_097;
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * month + 2) / 5 + 1;
    day * DAY + ms % DAY
}

/// Notices when the system clock is set (WSL does so now and then): times
/// from before and after cannot be compared.
pub struct Clock(i64, std::time::Instant);

impl Clock {
    pub fn start() -> Self {
        Self(now_millis(), std::time::Instant::now())
    }

    pub fn was_set(&self) -> bool {
        let passed = i64::try_from(self.1.elapsed().as_millis()).unwrap();
        let set = (now_millis() - self.0 - passed).abs() > 15;
        if set {
            eprintln!("the system clock was set during the test: times not checked");
        }
        set
    }
}

#[derive(Default)]
struct Log {
    records: Mutex<Vec<Value>>,
    other: Mutex<Vec<String>>,
    cond: Condvar,
}

/// One `pinout run` under test.
pub struct Run {
    /// The application id.
    pub id: String,
    /// The working directory, removed at the end.
    pub dir: tempfile::TempDir,
    child: Option<Child>,
    /// pinout's pid.
    pub pid: u32,
    /// The binary `ctl` runs.
    cli: PathBuf,
    log: Arc<Log>,
    /// Reads the log until its end.
    reader: std::thread::JoinHandle<()>,
    exit: Option<i32>,
    /// Set when pinout was killed on purpose: its leftovers are the
    /// test's subject, and the test cleans them itself.
    pub expect_leftovers: bool,
}

/// Fills the placeholders of a config: `{id}`, `{dir}` and `{testproc}`.
pub fn fill(text: &str, id: &str, dir: &Path) -> String {
    text.replace("{id}", id)
        .replace("{dir}", dir.to_str().unwrap())
        .replace("{testproc}", testproc().to_str().unwrap())
}

/// The start of every test config: the id, a JSON log on stderr at debug
/// level, and millisecond supervision timings. `app_keys` are further
/// keys of `[app]`.
pub fn header(app_keys: &str) -> String {
    format!(
        r#"format = 1

[app]
id = "{{id}}"
{app_keys}

[app.logging]
format = "json"
level = "debug"

[app.supervise]
backoff_initial = "100ms"
backoff_max = "2s"
grace_min = "200ms"
"#
    )
}

impl Run {
    /// Starts `pinout run` on `header("") + body`.
    pub fn start(name: &str, body: &str) -> Self {
        Self::start_with(name, &format!("{}{body}", header("")), &[])
    }

    /// Starts `pinout run` on a whole config, with extra arguments.
    pub fn start_with(name: &str, config: &str, args: &[&str]) -> Self {
        let id = unique_id(name);
        let dir = tempfile::tempdir().unwrap();
        Self::start_in(id, dir, config, args)
    }

    /// Starts `pinout run` with a given id and directory.
    pub fn start_in(id: String, dir: tempfile::TempDir, config: &str, args: &[&str]) -> Self {
        Self::start_env(id, dir, config, args, &[])
    }

    /// Starts `pinout run` with extra variables in its environment.
    pub fn start_env(
        id: String,
        dir: tempfile::TempDir,
        config: &str,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> Self {
        Self::launch(pinout_bin(), pinout_bin(), id, dir, config, args, envs)
    }

    /// Starts `run` of the pinout `runner` on `header("") + body`; `ctl`
    /// commands go through the pinout `client`.
    pub fn start_bins(runner: &Path, client: &Path, name: &str, body: &str) -> Self {
        let config = format!("{}{body}", header(""));
        let dir = tempfile::tempdir().unwrap();
        Self::launch(runner, client, unique_id(name), dir, &config, &[], &[])
    }

    fn launch(
        runner: &Path,
        client: &Path,
        id: String,
        dir: tempfile::TempDir,
        config: &str,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> Self {
        std::fs::write(dir.path().join("app.toml"), fill(config, &id, dir.path())).unwrap();
        let mut child = Command::new(runner)
            .args(["run", "app.toml"])
            .args(args)
            .current_dir(dir.path())
            .env("PINOUT_IT_MARK", &id)
            .envs(envs.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Log::default());
        let stderr = child.stderr.take().unwrap();
        let sink = Arc::clone(&log);
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                match serde_json::from_str::<Value>(&line) {
                    Ok(v) if v.is_object() => sink.records.lock().unwrap().push(v),
                    _ => sink.other.lock().unwrap().push(line),
                }
                sink.cond.notify_all();
            }
        });
        Self {
            id,
            pid: child.id(),
            cli: client.to_owned(),
            dir,
            child: Some(child),
            log,
            reader,
            exit: None,
            expect_leftovers: false,
        }
    }

    /// A path in the working directory.
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// `<id>:<pid>`.
    pub fn target(&self) -> String {
        format!("{}:{}", self.id, self.pid)
    }

    /// The physical name of the control queue.
    pub fn control_queue(&self) -> String {
        format!("pinout_ctl_{}_{}", self.id, self.pid)
    }

    /// Every log record so far.
    pub fn records(&self) -> Vec<Value> {
        self.log.records.lock().unwrap().clone()
    }

    /// What pinout wrote to stderr that was not a log record.
    pub fn other_output(&self) -> Vec<String> {
        self.log.other.lock().unwrap().clone()
    }

    /// The number of records so far: a mark for [`Run::wait_after`].
    pub fn mark(&self) -> usize {
        self.log.records.lock().unwrap().len()
    }

    fn dump(&self) -> String {
        let mut out = String::new();
        for r in self.records() {
            out.push_str(&r.to_string());
            out.push('\n');
        }
        for l in self.other_output() {
            out.push_str(&l);
            out.push('\n');
        }
        out
    }

    /// Waits for the first record at or after `mark` that matches;
    /// returns its position and the record.
    pub fn wait_after(
        &self,
        mark: usize,
        what: &str,
        pred: impl Fn(&Value) -> bool,
    ) -> (usize, Value) {
        let deadline = Instant::now() + TIMEOUT;
        let mut records = self.log.records.lock().unwrap();
        let mut from = mark;
        loop {
            if let Some((i, r)) = records.iter().enumerate().skip(from).find(|(_, r)| pred(r)) {
                return (i, r.clone());
            }
            from = records.len();
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                drop(records);
                panic!(
                    "timed out waiting for {what}; the log so far:\n{}",
                    self.dump()
                );
            }
            records = self.log.cond.wait_timeout(records, left).unwrap().0;
        }
    }

    /// Waits for a record that matches, from the start of the log.
    pub fn wait_for(&self, what: &str, pred: impl Fn(&Value) -> bool) -> (usize, Value) {
        self.wait_after(0, what, pred)
    }

    /// Waits for a record whose message contains `text`.
    pub fn wait_msg(&self, text: &str) -> (usize, Value) {
        self.wait_for(text, |r| msg(r).contains(text))
    }

    /// Checks that nothing was started by the `reload` command given since
    /// `mark`. What was logged before the command, but read only now, does
    /// not count.
    pub fn assert_reload_started_nothing(&self, mark: usize) {
        let (at, _) = self.wait_after(mark, "the reload command", |r| {
            msg(r).starts_with("command from cli:") && msg(r).ends_with(" reload")
        });
        let started = |r: &Value| msg(r) == "started";
        assert!(!self.records().iter().skip(at).any(started));
    }

    /// Waits for an instance's record with exactly this message, at or
    /// after `mark`.
    pub fn wait_inst(&self, mark: usize, group: &str, index: u64, message: &str) -> (usize, Value) {
        self.wait_after(mark, &format!("{group}#{index} {message}"), |r| {
            is_inst(r, group, index) && msg(r) == message
        })
    }

    /// Waits for `application is running`.
    pub fn wait_running(&self) -> (usize, Value) {
        self.wait_msg("application is running")
    }

    /// The pid in an instance's first `message` record at or after `mark`.
    pub fn pid_of(&self, mark: usize, group: &str, index: u64) -> u32 {
        let (_, r) = self.wait_inst(mark, group, index, "started");
        u32::try_from(r["pid"].as_u64().unwrap()).unwrap()
    }

    /// The position of the first record that matches, if any.
    pub fn find(&self, pred: impl Fn(&Value) -> bool) -> Option<usize> {
        self.records().iter().position(pred)
    }

    /// Runs `pinout ctl <id>:<pid> args…`.
    pub fn ctl(&self, args: &[&str]) -> Output {
        Command::new(&self.cli)
            .arg("ctl")
            .arg(self.target())
            .args(args)
            .output()
            .unwrap()
    }

    /// Runs `pinout ctl` and expects success.
    pub fn ctl_ok(&self, args: &[&str]) -> String {
        let out = self.ctl(args);
        assert!(
            out.status.success(),
            "ctl {args:?} failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Sends a signal to pinout.
    pub fn signal(&self, signal: &str) {
        kill(self.pid, signal);
    }

    /// Waits for pinout to exit and returns its status (`None`: killed by
    /// a signal). All it logged can then be found in the records.
    pub fn wait_exit(&mut self) -> Option<i32> {
        let start = Instant::now();
        let child = self.child.as_mut().unwrap();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                self.exit = status.code();
                // The reader sees end-of-file once every holder of the pipe
                // is gone, which a process that outlives pinout can delay.
                let exited = Instant::now();
                while !self.reader.is_finished() && exited.elapsed() < Duration::from_secs(2) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                return status.code();
            }
            if start.elapsed() >= TIMEOUT {
                panic!("pinout did not exit; the log so far:\n{}", self.dump());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// True if pinout has exited.
    pub fn exited(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|c| c.try_wait().unwrap().is_some())
    }

    /// What this run has left in `/dev/shm` and as processes.
    pub fn leftovers(&self) -> (Vec<String>, Vec<u32>) {
        // Of this instance only: another instance of the same application
        // may be running (G7).
        let (own, pid_end) = (
            format!("{}_{}", self.id, self.pid),
            format!("_{}", self.pid),
        );
        let names = shm_names("")
            .into_iter()
            .filter(|n| {
                // The reply queue of a command that has ended.
                let reply = n
                    .strip_prefix(&format!("pinout_reply_{}_", self.id))
                    .and_then(|rest| rest.split_once('_')?.0.parse().ok())
                    .is_some_and(|pid: u32| !alive(pid));
                reply
                    || n.contains(&own)
                    || n.ends_with(&pid_end)
                    || (n.contains(&self.id) && !n.starts_with("pinout_"))
            })
            .collect();
        (
            names,
            pids_with_env(&format!("PINOUT_INSTANCE={}_{}", self.id, self.pid)),
        )
    }

    /// Shuts down with SIGTERM and expects exit status `code`.
    pub fn shutdown(&mut self, code: i32) {
        self.signal("TERM");
        let got = self.wait_exit();
        assert_eq!(got, Some(code), "exit status; the log:\n{}", self.dump());
    }
}

impl Run {
    /// For a failed test: whether pinout was still running, and the end
    /// of what it logged, so that a failure far from here (a nightly run)
    /// can be understood from its output alone.
    fn print_log_tail(&self, status: Option<std::process::ExitStatus>, n: usize) {
        let records = self.log.records.lock().unwrap();
        let other = self.log.other.lock().unwrap();
        eprintln!(
            "--- pinout (pid {}): {}; the last {} of its {} log records:",
            self.pid,
            status.map_or_else(|| "still running".to_owned(), |s| format!("exited, {s}")),
            n.min(records.len()),
            records.len()
        );
        for r in records.iter().skip(records.len().saturating_sub(n)) {
            eprintln!("  | {r}");
        }
        if !other.is_empty() {
            eprintln!(
                "--- other output of pinout (the last {}):",
                n.min(other.len())
            );
            for l in other.iter().skip(other.len().saturating_sub(n)) {
                eprintln!("  | {l}");
            }
        }
        eprintln!("---");
    }
}

impl Drop for Run {
    /// Teardown and leak check (TESTING §8.1): a pinout that is still
    /// running is killed and cleaned up after; whatever a finished run
    /// left behind fails the test.
    fn drop(&mut self) {
        let mut child = self.child.take().unwrap();
        let status = child.try_wait().ok().flatten();
        let finished = status.is_some();
        if std::thread::panicking() {
            self.print_log_tail(status, 300);
        }
        if !finished {
            let _ = child.kill();
        }
        let _ = child.wait();
        // Exit paths that take a moment to let go of the last process.
        let leak = if finished && !self.expect_leftovers {
            let start = Instant::now();
            loop {
                let (names, pids) = self.leftovers();
                if (names.is_empty() && pids.is_empty()) || start.elapsed() > Duration::from_secs(2)
                {
                    break (names, pids);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        } else {
            (Vec::new(), Vec::new())
        };
        let clean = Command::new(pinout_bin())
            .args(["clean", "--force", &self.target()])
            .output();
        for pid in pids_with_env(&format!("PINOUT_IT_MARK={}", self.id)) {
            kill(pid, "KILL");
        }
        if std::thread::panicking() {
            return;
        }
        assert!(
            leak.0.is_empty() && leak.1.is_empty(),
            "pinout left objects {:?} and processes {:?} behind; the log:\n{}",
            leak.0,
            leak.1,
            self.dump()
        );
        let (names, pids) = self.leftovers();
        assert!(
            names.is_empty() && pids.is_empty(),
            "after `clean --force`: objects {names:?}, processes {pids:?}; clean said {clean:?}"
        );
    }
}

/// A record's message.
pub fn msg(r: &Value) -> &str {
    r["msg"].as_str().unwrap_or_default()
}

/// True if the record is about this instance.
pub fn is_inst(r: &Value, group: &str, index: u64) -> bool {
    r["group"] == group && r["index"] == index
}

/// The published and strict validators of a document, compiled once;
/// the published one from what `pinout schema <kind>` prints.
fn document_validators(
    kind: pinout_core::docschema::Document,
) -> &'static [(&'static str, jsonschema::Validator); 2] {
    use pinout_core::docschema::{Document, json_schema};
    type Pair = [(&'static str, jsonschema::Validator); 2];
    static STATUS: OnceLock<Pair> = OnceLock::new();
    static DESCRIBE: OnceLock<Pair> = OnceLock::new();
    let cell = match kind {
        Document::Status => &STATUS,
        Document::Describe => &DESCRIBE,
    };
    cell.get_or_init(|| {
        let out = Command::new(pinout_bin())
            .args(["schema", kind.name()])
            .output()
            .unwrap();
        assert!(out.status.success(), "pinout schema {}", kind.name());
        let published: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            published,
            json_schema(kind, false),
            "`pinout schema {}` prints the published schema",
            kind.name()
        );
        [
            ("published", jsonschema::validator_for(&published).unwrap()),
            (
                "strict",
                jsonschema::validator_for(&json_schema(kind, true)).unwrap(),
            ),
        ]
    })
}

/// Panics unless `doc`, a status or describe document from a running
/// application, is valid against the schema `pinout schema <kind>`
/// prints, and against the strict form of it, which refuses members the
/// schema does not list (spec §12.5).
pub fn assert_document_valid(kind: pinout_core::docschema::Document, doc: &Value) {
    for (form, validator) in document_validators(kind) {
        let errors: Vec<String> = validator
            .iter_errors(doc)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(
            errors.is_empty(),
            "the {} document is not valid against the {form} schema:\n  {}\n{doc:#}",
            kind.name(),
            errors.join("\n  ")
        );
    }
}
