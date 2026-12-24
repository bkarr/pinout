//! `pinout-testproc`: a process that behaves as a test tells it to
//! (TESTING §8.2). Every flag is independent; they are applied in the
//! order below, whatever their order on the command line.
//!
//! ```text
//! setup:    --write-pid <file>   write our pid to <file>
//!           --ignore-term        ignore SIGTERM
//!           --print-env          print the environment, one NAME=value per line
//!           --print-limits       print nice=, core=, stack=, nofile=
//!           --send-command <queue> <cmd>   add <cmd> to a libshr queue
//!           --fork-child         leave a child running in our process
//!                                group; with --write-pid its pid goes to
//!                                <file>.child
//!           --ready-after <dur>  after <dur>, create --ready-file <path>
//!                                or listen on --ready-port <port>
//!           --flood-lines <n>    write <n> lines to stdout
//!           --line-length <len>  ... each this long (default 80)
//!           --traced-add <queue> <item>   open <queue>, stop for the parent
//!                                to trace (ptrace), then add <item>
//!           --traced-remove <queue>   the same, then remove one item
//!           --kill-when <state>  with one of the two: be that parent. Run
//!                                the call one instruction at a time and
//!                                kill it once the queue (empty before an
//!                                add, of one item before a remove) is
//!                                `linked` (the item is on the list) or
//!                                `unlinked` (off the list). Exit with 3 if
//!                                the call cannot be stepped here
//!           --produce <queue> <n> <prefix>   add <prefix>0 … <prefix>n-1
//!                                to a libshr queue, waiting while it is full
//! managed:  --managed            speak the managed protocol on fd $PINOUT_FD:
//!                                `hello`, then answer what pinout sends; with
//!                                --ready-after, `ready` is sent that long
//!                                after `settings-end`
//!           --hello-version <n>  the version in `hello` (default 1)
//!           --no-cap <name>      leave a capability out of `hello` (default:
//!                                ready hold ping stop); may be repeated
//!           --cap <name>         add a capability word, known or not
//!           --no-hello           never send `hello`
//!           --never-ready        never send `ready`
//!           --settings-file <f>  keep <f> up to date: name=value lines, held=
//!           --managed-log <f>    append every line received (`< …`) and
//!                                sent (`> …`)
//!           --nack <name>        answer `set` of this setting with `nack`
//!           --no-ack             never answer `set`, `hold`, `release`
//!           --slow-ack <dur>     answer them after <dur>
//!           --no-pong            never answer `ping`
//!           --pong-count <n>     answer only the first <n> pings
//!           --ignore-stop        ignore `stop`
//!           --status <text>      send `status <text>` after the handshake
//!           --metric <name=n>    send it in one `metric` line after the
//!                                handshake; may be repeated
//!           --status-every <dur> send `status tick <n>`, `metric ticks=<n>`
//!           --send-raw <line>    send <line> after the handshake; repeatable
//!           --flood-status <n>   send <n> status lines at once
//!           --write-seq <setting>  then: the sequence writer (see `seq`): add
//!                                numbered items to the queue the setting
//!                                names, following `set`, `hold`, `release`
//!           --writer-id <id>     its name (default $PINOUT_GROUP-$PINOUT_INDEX)
//!           --seq-interval <dur> pause between items (default 1ms)
//!           (with --managed and no other "then" flag: run until `stop` or
//!           end-of-file on the channel)
//! then:     --crash-after <dur>  exit with --exit-code (default 1) after <dur>
//!           --run-for <dur>      exit with --exit-code (default 0) after <dur>
//!           --echo-stdin-eof     exit when stdin reaches end-of-file
//!           --relay <in> <out> <tag>   forever: take an item from <in>,
//!                                add "<tag>:<item>" to <out>
//!           --sink <queue> <file>   forever: take an item, append it to
//!                                <file> as one line
//!           --read-check <queue> --result <file> [--from-any]
//!                                the sequence reader (see `seq`): take items
//!                                until SIGTERM, check them, keep <file> up
//!                                to date; --from-any: a stream may begin at
//!                                any number (a copy queue)
//!           --hang               never exit
//!           (none)               exit at once
//!           --exit-code <n>      the status to exit with
//! ```
//!
//! Durations are `150ms`, `250us`, `2s`, or a bare number of seconds.

mod managed;
mod seq;

use std::io::{Read, Write};
use std::process::exit;
use std::time::Duration;

#[derive(Default)]
struct Opts {
    write_pid: Option<String>,
    ignore_term: bool,
    print_env: bool,
    print_limits: bool,
    send_command: Option<(String, String)>,
    fork_child: bool,
    ready_after: Option<Duration>,
    ready_file: Option<String>,
    ready_port: Option<u16>,
    flood_lines: Option<u64>,
    line_length: usize,
    traced_add: Option<(String, String)>,
    traced_remove: Option<String>,
    kill_when: Option<String>,
    produce: Option<(String, u64, String)>,
    relay: Option<(String, String, String)>,
    sink: Option<(String, String)>,
    crash_after: Option<Duration>,
    run_for: Option<Duration>,
    echo_stdin_eof: bool,
    hang: bool,
    exit_code: Option<i32>,
    managed: Option<managed::Opts>,
    write_seq: Option<String>,
    writer_id: Option<String>,
    seq_interval: Option<Duration>,
    read_check: Option<String>,
    result: Option<String>,
    from_any: bool,
}

/// More steps than any call takes: one that is not over by then never will
/// be. An atomic operation made of a load-exclusive and a store-exclusive
/// is tried again and again, since a step in between makes the store fail.
/// On aarch64 it depends on the compiler whether a program has these (Rust
/// 1.101 does) or the single instructions that newer CPUs offer.
const MAX_STEPS: u32 = 50_000;

/// `--kill-when`: what a process leaves in a queue that is killed at one
/// point of a call on it.
fn kill_when(state: &str, o: &Opts) {
    let (queue, args) = match (&o.traced_add, &o.traced_remove) {
        (Some((q, item)), _) => (q, vec!["--traced-add", q, item]),
        (_, Some(q)) => (q, vec!["--traced-remove", q]),
        _ => usage("--kill-when needs --traced-add or --traced-remove"),
    };
    let q = open(queue, shr::Mode::Read);
    let reached = || match state {
        "linked" => q.head().unwrap().is_some(),
        "unlinked" => q.head().unwrap().is_none(),
        _ => usage("--kill-when: linked or unlinked"),
    };
    // Waited for below, with waitpid, which reports its stops too.
    #[allow(clippy::zombie_processes)]
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(args)
        .spawn()
        .unwrap();
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    let stopped = || {
        let mut status = 0;
        // SAFETY: waits for our own child; `status` is valid.
        assert_eq!(unsafe { libc::waitpid(pid, &raw mut status, 0) }, pid);
        libc::WIFSTOPPED(status)
    };
    assert!(stopped(), "the call did not stop to be traced");
    // Or nothing would be killed in the middle of the call.
    assert!(!reached(), "the queue was {state} before the call");
    let mut steps = 0;
    while !reached() && steps < MAX_STEPS {
        steps += 1;
        // SAFETY: the child is stopped and traced by this thread; a step
        // touches no memory of ours.
        let rc = unsafe { libc::ptrace(libc::PTRACE_SINGLESTEP, pid, 0, 0) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        assert!(stopped(), "the call ended before the queue was {state}");
    }
    // SAFETY: signals our own child, which has not been reaped.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    while stopped() {}
    if steps == MAX_STEPS {
        eprintln!("the call cannot be single-stepped: not {state} after {steps} steps");
        exit(3);
    }
}

/// Lets the parent trace this process, and stops until it goes on.
fn stop_for_tracer() {
    // SAFETY: PTRACE_TRACEME takes no arguments; raise has no memory
    // effects.
    unsafe {
        if libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) != 0 {
            usage("cannot be traced");
        }
        libc::raise(libc::SIGSTOP);
    }
}

fn usage(msg: &str) -> ! {
    eprintln!("pinout-testproc: {msg}");
    exit(64)
}

fn duration(text: &str) -> Duration {
    let parse = |n: &str| n.parse::<u64>().ok();
    let d = if let Some(us) = text.strip_suffix("us") {
        parse(us).map(Duration::from_micros)
    } else if let Some(ms) = text.strip_suffix("ms") {
        parse(ms).map(Duration::from_millis)
    } else if let Some(s) = text.strip_suffix('s') {
        parse(s).map(Duration::from_secs)
    } else {
        parse(text).map(Duration::from_secs)
    };
    d.unwrap_or_else(|| usage(&format!("bad duration {text:?}")))
}

fn parse() -> Opts {
    let mut o = Opts {
        line_length: 80,
        ..Opts::default()
    };
    let mut args = std::env::args().skip(1);
    let value = |flag: &str, args: &mut dyn Iterator<Item = String>| {
        args.next()
            .unwrap_or_else(|| usage(&format!("{flag} needs a value")))
    };
    let mut m = managed::Opts {
        version: 1,
        caps: ["ready", "hold", "ping", "stop"]
            .map(str::to_owned)
            .to_vec(),
        ..managed::Opts::default()
    };
    let mut is_managed = false;
    let number = |text: String| -> u64 {
        text.parse()
            .unwrap_or_else(|_| usage(&format!("bad number {text:?}")))
    };
    while let Some(flag) = args.next() {
        let f = flag.as_str();
        match f {
            "--managed" => is_managed = true,
            "--hello-version" => {
                m.version = u32::try_from(number(value(f, &mut args))).unwrap_or(u32::MAX);
            }
            "--no-cap" => {
                let cap = value(f, &mut args);
                m.caps.retain(|c| *c != cap);
            }
            "--cap" => m.caps.push(value(f, &mut args)),
            "--no-hello" => m.no_hello = true,
            "--never-ready" => m.never_ready = true,
            "--settings-file" => m.settings_file = Some(value(f, &mut args)),
            "--managed-log" => m.log = Some(value(f, &mut args)),
            "--nack" => m.nack.push(value(f, &mut args)),
            "--no-ack" => m.no_ack = true,
            "--slow-ack" => m.slow_ack = Some(duration(&value(f, &mut args))),
            "--no-pong" => m.no_pong = true,
            "--pong-count" => m.pong_count = Some(number(value(f, &mut args))),
            "--ignore-stop" => m.ignore_stop = true,
            "--status" => m.status = Some(value(f, &mut args)),
            "--metric" => m.metric.push(value(f, &mut args)),
            "--status-every" => m.status_every = Some(duration(&value(f, &mut args))),
            "--send-raw" => m.send_raw.push(value(f, &mut args)),
            "--flood-status" => m.flood_status = number(value(f, &mut args)),
            "--write-seq" => o.write_seq = Some(value(f, &mut args)),
            "--writer-id" => o.writer_id = Some(value(f, &mut args)),
            "--seq-interval" => o.seq_interval = Some(duration(&value(f, &mut args))),
            "--read-check" => o.read_check = Some(value(f, &mut args)),
            "--result" => o.result = Some(value(f, &mut args)),
            "--from-any" => o.from_any = true,
            "--write-pid" => o.write_pid = Some(value(f, &mut args)),
            "--ignore-term" => o.ignore_term = true,
            "--print-env" => o.print_env = true,
            "--print-limits" => o.print_limits = true,
            "--send-command" => {
                let queue = value(f, &mut args);
                o.send_command = Some((queue, value(f, &mut args)));
            }
            "--fork-child" => o.fork_child = true,
            "--ready-after" => o.ready_after = Some(duration(&value(f, &mut args))),
            "--ready-file" => o.ready_file = Some(value(f, &mut args)),
            "--ready-port" => {
                o.ready_port = Some(
                    value(f, &mut args)
                        .parse()
                        .unwrap_or_else(|_| usage("bad port")),
                );
            }
            "--flood-lines" => {
                o.flood_lines = Some(
                    value(f, &mut args)
                        .parse()
                        .unwrap_or_else(|_| usage("bad line count")),
                );
            }
            "--line-length" => {
                o.line_length = value(f, &mut args)
                    .parse()
                    .unwrap_or_else(|_| usage("bad line length"));
            }
            "--traced-add" => {
                let queue = value(f, &mut args);
                o.traced_add = Some((queue, value(f, &mut args)));
            }
            "--kill-when" => o.kill_when = Some(value(f, &mut args)),
            "--traced-remove" => o.traced_remove = Some(value(f, &mut args)),
            "--produce" => {
                let queue = value(f, &mut args);
                let count = value(f, &mut args)
                    .parse()
                    .unwrap_or_else(|_| usage("bad item count"));
                o.produce = Some((queue, count, value(f, &mut args)));
            }
            "--relay" => {
                let from = value(f, &mut args);
                let to = value(f, &mut args);
                o.relay = Some((from, to, value(f, &mut args)));
            }
            "--sink" => {
                let queue = value(f, &mut args);
                o.sink = Some((queue, value(f, &mut args)));
            }
            "--crash-after" => o.crash_after = Some(duration(&value(f, &mut args))),
            "--run-for" => o.run_for = Some(duration(&value(f, &mut args))),
            "--echo-stdin-eof" => o.echo_stdin_eof = true,
            "--hang" => o.hang = true,
            "--exit-code" => {
                o.exit_code = Some(
                    value(f, &mut args)
                        .parse()
                        .unwrap_or_else(|_| usage("bad exit code")),
                );
            }
            other => usage(&format!("unknown flag {other}")),
        }
    }
    if is_managed {
        m.ready_after = o.ready_after.take().unwrap_or_default();
        m.exit_on_stop = o.write_seq.is_none();
        o.managed = Some(m);
    }
    o
}

fn write_file(path: &str, text: &str) {
    // Write then rename, so a reader never sees a half-written file.
    let tmp = format!("{path}.tmp{}", std::process::id());
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, path))
        .unwrap_or_else(|e| usage(&format!("cannot write {path}: {e}")));
}

/// What `getrlimit` takes: glibc has a type of its own, musl an `int`.
#[cfg(target_env = "gnu")]
type Resource = libc::__rlimit_resource_t;
#[cfg(not(target_env = "gnu"))]
type Resource = libc::c_int;

fn limit(resource: Resource) -> String {
    let mut r = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `r` is a valid out-pointer.
    if unsafe { libc::getrlimit(resource, &raw mut r) } != 0 {
        return "error".to_owned();
    }
    if r.rlim_cur == libc::RLIM_INFINITY {
        "unlimited".to_owned()
    } else {
        r.rlim_cur.to_string()
    }
}

fn flood(lines: u64, length: usize) {
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::with_capacity(1 << 16, stdout.lock());
    let pad = "x".repeat(length);
    for i in 0..lines {
        let head = format!("{i} ");
        let rest = length.saturating_sub(head.len());
        // A closed pipe ends the flood; nothing else to do about it.
        if writeln!(out, "{head}{}", &pad[..rest]).is_err() {
            return;
        }
    }
    let _ = out.flush();
}

fn open(queue: &str, mode: shr::Mode) -> shr::Queue {
    shr::Queue::open(queue, mode).unwrap_or_else(|e| {
        eprintln!("pinout-testproc: {queue}: {e}");
        exit(3)
    })
}

/// Adds one item, waiting while the queue is full.
fn add(queue: &shr::Queue, item: &[u8]) {
    loop {
        match queue.add_timeout(item, Duration::from_millis(200)) {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => {
                eprintln!("pinout-testproc: {e}");
                exit(3);
            }
        }
    }
}

/// Calls `each` with every item taken from `queue`, forever.
fn consume(queue: &shr::Queue, mut each: impl FnMut(&[u8])) -> ! {
    let mut buf = shr::RecvBuf::new();
    loop {
        match queue.remove_timeout(&mut buf, Duration::from_millis(200)) {
            Ok(Some(item)) => {
                // The fields of a vector, separated by tabs.
                let mut joined = Vec::new();
                for (i, (_, field)) in item.fields.iter().enumerate() {
                    if i > 0 {
                        joined.push(b'\t');
                    }
                    joined.extend_from_slice(field);
                }
                each(&joined);
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("pinout-testproc: {e}");
                exit(3);
            }
        }
    }
}

fn main() {
    let o = parse();
    let pid = std::process::id();

    if o.ignore_term {
        // SAFETY: SIG_IGN is a valid disposition for SIGTERM.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    }
    if let Some(path) = &o.write_pid {
        write_file(path, &pid.to_string());
    }
    if o.print_env {
        let mut out = std::io::stdout().lock();
        for (k, v) in std::env::vars_os() {
            let _ = writeln!(out, "{}={}", k.to_string_lossy(), v.to_string_lossy());
        }
    }
    if o.print_limits {
        // SAFETY: getpriority takes plain integers; `who` 0 is this process.
        let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        println!("nice={nice}");
        println!("core={}", limit(libc::RLIMIT_CORE));
        println!("stack={}", limit(libc::RLIMIT_STACK));
        println!("nofile={}", limit(libc::RLIMIT_NOFILE));
    }
    if let Some((queue, cmd)) = &o.send_command {
        let sent = shr::Queue::open(queue, shr::Mode::Write).and_then(|q| q.add(cmd.as_bytes()));
        if let Err(e) = sent {
            eprintln!("pinout-testproc: {e}");
            exit(3);
        }
    }
    if o.fork_child {
        // A copy of ourselves that only hangs. It inherits our process
        // group, environment and standard streams, and outlives us.
        let exe = std::env::current_exe().unwrap_or_else(|e| usage(&e.to_string()));
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--hang");
        if o.ignore_term {
            cmd.arg("--ignore-term");
        }
        if let Some(path) = &o.write_pid {
            cmd.args(["--write-pid", &format!("{path}.child")]);
        }
        if let Err(e) = cmd.spawn() {
            usage(&format!("cannot fork a child: {e}"));
        }
    }
    let _ = std::io::stdout().flush();

    // The managed channel: the handshake starts at once, on a thread of
    // its own.
    let channel = o.managed.clone().map(managed::start);
    if let Some(after) = o.ready_after {
        let file = o.ready_file.clone();
        let port = o.ready_port;
        std::thread::spawn(move || {
            std::thread::sleep(after);
            if let Some(path) = &file {
                write_file(path, "ready");
            }
            if let Some(port) = port {
                match std::net::TcpListener::bind(("127.0.0.1", port)) {
                    Ok(listener) => {
                        for conn in listener.incoming() {
                            drop(conn);
                        }
                    }
                    Err(e) => usage(&format!("cannot listen on port {port}: {e}")),
                }
            }
        });
    }
    if let Some(lines) = o.flood_lines {
        flood(lines, o.line_length);
    }

    if let Some(state) = &o.kill_when {
        kill_when(state, &o);
        exit(0);
    }
    if let Some((queue, item)) = &o.traced_add {
        let q = open(queue, shr::Mode::Write);
        stop_for_tracer();
        let _ = q.add(item.as_bytes());
        exit(0);
    }
    if let Some(queue) = &o.traced_remove {
        let q = open(queue, shr::Mode::Read);
        let mut buf = shr::RecvBuf::new();
        stop_for_tracer();
        let _ = q.remove(&mut buf);
        exit(0);
    }
    if let Some((queue, count, prefix)) = &o.produce {
        let q = open(queue, shr::Mode::Write);
        for i in 0..*count {
            add(&q, format!("{prefix}{i}").as_bytes());
        }
        println!("produced {count}");
        let _ = std::io::stdout().flush();
    }
    if let Some((from, to, tag)) = &o.relay {
        let out = open(to, shr::Mode::Write);
        consume(&open(from, shr::Mode::Read), |item| {
            let mut tagged = format!("{tag}:").into_bytes();
            tagged.extend_from_slice(item);
            add(&out, &tagged);
        });
    }
    if let Some((queue, path)) = &o.sink {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap_or_else(|e| usage(&format!("cannot open {path}: {e}")));
        consume(&open(queue, shr::Mode::Read), |item| {
            let mut line = item.to_vec();
            line.push(b'\n');
            let _ = file.write_all(&line);
        });
    }

    if let Some(queue) = &o.read_check {
        let result = o
            .result
            .as_deref()
            .unwrap_or_else(|| usage("--read-check needs --result"));
        seq::watch_termination();
        seq::read(queue, result, o.from_any);
        exit(o.exit_code.unwrap_or(0));
    }
    if let Some(setting) = &o.write_seq {
        let Some((shared, _)) = &channel else {
            usage("--write-seq needs --managed");
        };
        let id = o.writer_id.clone().unwrap_or_else(|| {
            let var = |name: &str| std::env::var(name).unwrap_or_default();
            format!("{}-{}", var("PINOUT_GROUP"), var("PINOUT_INDEX"))
        });
        seq::watch_termination();
        let interval = o.seq_interval.unwrap_or(Duration::from_millis(1));
        seq::write(shared, setting, &id, interval);
        exit(o.exit_code.unwrap_or(0));
    }

    if let Some(after) = o.crash_after {
        std::thread::sleep(after);
        exit(o.exit_code.unwrap_or(1));
    }
    if let Some(time) = o.run_for {
        std::thread::sleep(time);
        exit(o.exit_code.unwrap_or(0));
    }
    if o.echo_stdin_eof {
        let mut sink = Vec::new();
        let _ = std::io::stdin().lock().read_to_end(&mut sink);
        println!("stdin-eof");
        exit(o.exit_code.unwrap_or(0));
    }
    if o.hang {
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
    if let Some((_, thread)) = channel {
        // A managed process with nothing else to do runs until `stop` or
        // the end of the channel.
        let _ = thread.join();
    }
    exit(o.exit_code.unwrap_or(0));
}
