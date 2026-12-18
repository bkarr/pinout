//! Performance checks (TESTING §8.4; NF-3, NF-4, NF-5, NF-5a). All are
//! `#[ignore]`d: run them with `--release -- --ignored --test-threads=1`
//! on a quiet machine. The measured numbers are printed.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crate::harness::{Run, is_inst, kill, msg};

/// A config of `instances` `/bin/sleep` processes in ten groups and
/// `objects` queues.
pub fn large_config(instances: usize, objects: usize) -> String {
    let mut body = String::from("\n[objects]\n");
    for i in 0..objects {
        writeln!(body, "q{i} = {{ max_depth = 4 }}").unwrap();
    }
    let groups: Vec<String> = (0..10).map(|g| format!("\"g{g}\"")).collect();
    write!(
        body,
        "\n[[stage]]\nname = \"main\"\ngroups = [{}]\n",
        groups.join(", ")
    )
    .unwrap();
    for g in 0..10 {
        write!(
            body,
            r#"
[process.g{g}]
instances = {}
working_dir = "/"
exec = "/bin/sleep"
args = "100000"
settle = "50ms"
"#,
            instances / 10
        )
        .unwrap();
    }
    body
}

/// Starts the large application at info level (the default of a real
/// deployment).
pub fn start_large(name: &str, instances: usize, objects: usize) -> Run {
    let config = format!(
        "{}{}",
        crate::harness::header(""),
        large_config(instances, objects)
    )
    .replace("level = \"debug\"", "level = \"info\"");
    Run::start_with(name, &config, &[])
}

fn status_kb(pid: u32, key: &str) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
        .unwrap()
}

/// User plus system CPU time of a process, in clock ticks.
fn cpu_ticks(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let rest = stat.rsplit_once(')').unwrap().1;
    let f: Vec<&str> = rest.split_whitespace().collect();
    f[11].parse::<u64>().unwrap() + f[12].parse::<u64>().unwrap()
}

/// The bounds are those of a release build measured on its own, which
/// is how `cargo xtask ci` runs these tests. A debug build (a plain
/// `cargo test -- --ignored`, beside every other test) measures and
/// prints, and asserts nothing about the numbers.
fn enforced() -> bool {
    let on = !cfg!(debug_assertions);
    if !on {
        eprintln!("debug build: the numbers are reported, the bounds are not asserted");
    }
    on
}

fn p99(samples: &mut [i64]) -> (i64, i64, i64) {
    samples.sort_unstable();
    let at = |q: usize| samples[(samples.len() * q / 100).min(samples.len() - 1)];
    (at(50), at(99), samples[samples.len() - 1])
}

/// verifies: NF-5, NF-5a; spec: §16
#[test]
#[ignore = "performance measurement"]
fn perf_start_500_instances_100_objects() {
    let begun = Instant::now();
    let mut run = start_large("perf500", 500, 100);
    run.wait_running();
    let start = begun.elapsed();
    std::thread::sleep(Duration::from_secs(1));
    let rss = status_kb(run.pid, "VmRSS:");
    let hwm = status_kb(run.pid, "VmHWM:");
    let stop_begun = Instant::now();
    run.shutdown(0);
    let stop = stop_begun.elapsed();
    eprintln!(
        "PERF start(500 instances, 100 objects) = {start:?}; stop = {stop:?}; RSS = {:.1} MB (peak {:.1} MB)",
        rss as f64 / 1024.0,
        hwm as f64 / 1024.0
    );
    if enforced() {
        assert!(start < Duration::from_secs(5), "start took {start:?}");
        assert!(rss < 50 * 1024, "RSS is {rss} kB");
    }
}

const IDLE: &str = r#"
[[stage]]
name = "main"
groups = ["a", "b"]

[process.a]
instances = 20
working_dir = "/"
exec = "/bin/sleep"
args = "100000"
settle = "20ms"

[process.a.supervise]
backoff_initial = "1ms"
give_up_after = 100000

[process.b]
instances = 1
working_dir = "/"
exec = "/bin/sleep"
args = "100000"
settle = "20ms"
"#;

/// verifies: NF-3; spec: §16
///
/// The time from a process's death to pinout's record of it, and from
/// sending a command to pinout's record of it, on an idle application.
#[test]
#[ignore = "performance measurement"]
fn perf_exit_detection_and_command_latency() {
    let mut run = Run::start("perflat", IDLE);
    run.wait_running();
    let mut pids: Vec<u32> = (0..20).map(|i| run.pid_of(0, "a", i)).collect();
    let mut exits = Vec::new();
    for round in 0..200usize {
        let slot = round % 20;
        let index = slot as u64;
        let mark = run.mark();
        let sent = Instant::now();
        kill(pids[slot], "KILL");
        run.wait_after(mark, "exited", |r| {
            is_inst(r, "a", index) && msg(r).starts_with("exited:")
        });
        // Includes kill(1) and the harness's own pipe read: an upper bound.
        exits.push(i64::try_from(sent.elapsed().as_micros()).unwrap());
        pids[slot] = run.pid_of(mark, "a", index);
        run.wait_inst(mark, "a", index, "ready");
    }
    let q = shr::Queue::open(&run.control_queue(), shr::Mode::Write).unwrap();
    let mut commands = Vec::new();
    for _ in 0..200 {
        let mark = run.mark();
        let sent = Instant::now();
        q.add(b"stop nosuchgroup").unwrap();
        run.wait_after(mark, "the command", |r| msg(r).starts_with("command from"));
        commands.push(i64::try_from(sent.elapsed().as_micros()).unwrap());
        std::thread::sleep(Duration::from_millis(3));
    }
    drop(q);
    let (e50, e99, emax) = p99(&mut exits);
    let (c50, c99, cmax) = p99(&mut commands);
    eprintln!("PERF exit detection: p50 {e50} us, p99 {e99} us, max {emax} us");
    eprintln!("PERF command latency: p50 {c50} us, p99 {c99} us, max {cmax} us");
    run.shutdown(0);
    if enforced() {
        assert!(e99 < 50_000, "exit detection p99 {e99} us");
        assert!(c99 < 50_000, "command latency p99 {c99} us");
    }
}

/// verifies: NF-4; spec: §16
#[test]
#[ignore = "performance measurement"]
fn perf_idle_cpu() {
    let mut run = Run::start("perfidle", IDLE);
    run.wait_running();
    std::thread::sleep(Duration::from_secs(1));
    let before = cpu_ticks(run.pid);
    std::thread::sleep(Duration::from_secs(10));
    let ticks = cpu_ticks(run.pid) - before;
    // 100 ticks a second on Linux.
    let percent = ticks as f64 / 10.0;
    eprintln!("PERF idle CPU over 10 s: {ticks} ticks = {percent:.2} %");
    run.shutdown(0);
    if enforced() {
        assert!(percent < 0.5, "idle CPU {percent} %");
    }
}
