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
//! then:     --crash-after <dur>  exit with --exit-code (default 1) after <dur>
//!           --run-for <dur>      exit with --exit-code (default 0) after <dur>
//!           --echo-stdin-eof     exit when stdin reaches end-of-file
//!           --hang               never exit
//!           (none)               exit at once
//!           --exit-code <n>      the status to exit with
//! ```
//!
//! Durations are `150ms`, `2s`, or a bare number of seconds.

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
    crash_after: Option<Duration>,
    run_for: Option<Duration>,
    echo_stdin_eof: bool,
    hang: bool,
    exit_code: Option<i32>,
}

fn usage(msg: &str) -> ! {
    eprintln!("pinout-testproc: {msg}");
    exit(64)
}

fn duration(text: &str) -> Duration {
    let parse = |n: &str| n.parse::<u64>().ok();
    let d = if let Some(ms) = text.strip_suffix("ms") {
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
    while let Some(flag) = args.next() {
        let f = flag.as_str();
        match f {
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
    o
}

fn write_file(path: &str, text: &str) {
    // Write then rename, so a reader never sees a half-written file.
    let tmp = format!("{path}.tmp{}", std::process::id());
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, path))
        .unwrap_or_else(|e| usage(&format!("cannot write {path}: {e}")));
}

fn limit(resource: libc::__rlimit_resource_t) -> String {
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
    exit(o.exit_code.unwrap_or(0));
}
