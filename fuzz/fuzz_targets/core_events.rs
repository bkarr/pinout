//! Event sequences against the supervisor core, through the test
//! harness: the core never panics, every invariant of the lifecycle
//! model holds after every event (the harness checks them), and a
//! shutdown always completes.
//!
//! The input is read two bytes at a time: an operation and its argument.
#![no_main]

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use pinout_core::control::Source;
use pinout_core::control::parse::parse;
use pinout_core::event::{CheckOutcome, Event, ExitStatus, LaunchFailure, Sig};
use pinout_core::model::App;
use pinout_core::testing::{self, Harness, LaunchAnswer, Responders, StopAnswer};

const CONFIG: &str = r#"
[app]
id = "fuzz"
finish = { groups = ["c"], when = "all-exited" }
[app.control]
parallel = 3
stage_stop_timeout = "30s"
[app.supervise]
give_up_after = 3
give_up_window = "60s"
[objects]
q = {}
[[stage]]
name = "s0"
groups = ["a"]
[[stage]]
name = "s1"
groups = ["b", "c"]
[process.a]
instances = 2
working_dir = "/"
exec = "/bin/a"
max_runtime = "90s"
critical = { min_ready = 1 }
[[process.a.on_stop]]
queue = "${q}"
fields = ["bye"]
[process.b]
instances = 3
working_dir = "/"
exec = "/bin/b"
restart = "on-failure"
max_instances = 5
[process.b.restart_seq]
batch = 2
[[process.b.on_ready]]
queue = "${q}"
fields = ["hi"]
required = true
[process.c]
instances = 1
working_dir = "/"
exec = "/bin/c"
restart = "never"
[process.t]
tool = true
instances = 1
working_dir = "/"
exec = "/bin/t"
[job.j]
interval = "5s"
working_dir = "/"
command = "j"
"#;

const GROUPS: [&str; 6] = ["a", "b", "c", "t", "*", "nosuch"];
const VERBS: [&str; 3] = ["stop", "start", "restart"];

fn app() -> &'static Arc<App> {
    static APP: OnceLock<Arc<App>> = OnceLock::new();
    APP.get_or_init(|| testing::app(CONFIG, &testing::host()))
}

fn pick<T: Copy>(items: &[T], n: u8) -> T {
    items[usize::from(n) % items.len()]
}

fn step(h: &mut Harness, op: u8, arg: u8) {
    let group = pick(&GROUPS, arg >> 3);
    let index = u32::from(arg & 7);
    let delay = Duration::from_millis(u64::from(arg) * 100);
    match op % 20 {
        0 => h.command(&format!("{} {group}", pick(&VERBS, arg))),
        1 => h.command(&format!("{} {group} #{index}", pick(&VERBS, arg >> 6))),
        2 => h.command(&format!("scale {group} {index}")),
        3 => h.command(&format!("@reply=r start {group} {}", index % 3)),
        4 | 5 => {
            let group = pick(&GROUPS[..4], arg >> 3);
            if h.can_crash(group, index) {
                let status = if arg & 0x80 == 0 {
                    ExitStatus::Code(0)
                } else {
                    ExitStatus::Code(1)
                };
                h.crash(group, index, status);
            }
        }
        6 | 7 => h.advance(delay),
        8 => h.advance(delay * 100),
        9 => h.respond.ready = Some((delay, CheckOutcome::Ok)),
        10 => h.respond.ready = Some((delay, CheckOutcome::Failed("no".to_owned()))),
        11 => h.respond.launch = Some((delay, LaunchAnswer::Spawn)),
        12 => {
            let failure = if arg & 1 == 0 {
                LaunchFailure::PreCheck("no".to_owned())
            } else {
                LaunchFailure::Spawn("no".to_owned())
            };
            h.respond.launch = Some((delay, LaunchAnswer::Fail(failure)));
        }
        13 => h.respond.stop = Some((delay, StopAnswer::Exit(ExitStatus::Code(0)))),
        14 => h.respond.stop = Some((delay, StopAnswer::Detach)),
        15 => {
            if let Some(r) = h.respond.on_ready.as_mut() {
                r.1.required_failed = arg & 1 == 1;
            }
        }
        16 => h.signal(pick(&[Sig::Term, Sig::Int, Sig::Hup], arg)),
        17 => h.command(pick(
            &["shutdown", "abort x", "reload", "status", "bogus"],
            arg,
        )),
        18 => {
            // A raw line, from a group queue.
            let line = [b's', b't', b'o', b'p', b' ', arg, b' ', b'#', arg >> 4];
            h.event(Event::Command(parse(&line, &Source::Group("b".to_owned()))));
        }
        _ => h.event(Event::TaskPanicked("task".to_owned())),
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() > 400 {
        return;
    }
    let mut h = Harness::with_app(Arc::clone(app()), testing::host());
    let mut steps = data.chunks_exact(2);
    // The first few steps land before or during startup.
    h.respond.ready = Some((Duration::from_secs(1), CheckOutcome::Ok));
    h.start();
    for s in steps.by_ref().take(3) {
        step(&mut h, s[0], s[1]);
    }
    h.advance(Duration::from_secs(3));
    for s in steps {
        step(&mut h, s[0], s[1]);
    }
    h.respond = Responders::default();
    h.command("shutdown");
    h.advance(Duration::from_secs(4000));
    assert!(
        h.exit_code().is_some(),
        "shutdown did not complete: {:#?}",
        h.core.abstract_state()
    );
});
