//! Lines on the managed channel (spec §10.2), as a process may write
//! them on fd 3: parsing never panics; what parses renders to a line
//! that parses to the same message, in both directions; a line over the
//! limit is malformed; and whatever a running process says, an unknown
//! verb above all, is never fatal: the instance stays ready and the
//! application stays up, with every invariant of the core holding after
//! every line (the harness checks them).
//!
//! The input is split into lines. A line that starts with a control
//! byte is an operator action instead: 0x01 a `set` (which the lines
//! that follow may acknowledge, refuse or leave to time out), 0x02 a
//! second passing, 0x03 a queue tap, 0x04 its untap.
#![no_main]

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use pinout_core::event::{AppDisplay, Event};
use pinout_core::managed::proto::{In, MAX_LINE, Out, is_text};
use pinout_core::model::App;
use pinout_core::testing::{self, Harness};

const CONFIG: &str = r#"
[app]
id = "fuzz"
[objects]
q = {}
[[stage]]
name = "main"
groups = ["w", "c"]
[process.w]
instances = 1
working_dir = "/"
exec = "/bin/w"
managed = true
settings = { output = "${q}", level = "info" }
writes = ["q"]
critical = true
[process.c]
instances = 1
working_dir = "/"
exec = "/bin/c"
args = "${q}"
reads = ["q"]
"#;

fn app() -> &'static Arc<App> {
    static APP: OnceLock<Arc<App>> = OnceLock::new();
    APP.get_or_init(|| testing::app(CONFIG, &testing::host()))
}

fn grammar(line: &str) {
    let i = In::parse(line);
    let o = Out::parse(line);
    if line.len() > MAX_LINE {
        assert!(matches!(i, In::Malformed { .. }), "{i:?}");
        assert!(matches!(o, Out::Malformed { .. }), "{o:?}");
    }
    if !matches!(i, In::Unknown(_) | In::Malformed { .. }) {
        assert_eq!(In::parse(&i.render()), i);
    }
    if !matches!(o, Out::Unknown(_) | Out::Malformed { .. }) {
        assert_eq!(Out::parse(&o.render()), o);
        if is_text(line) {
            let sent = o.line().expect("what was read can be sent");
            assert_eq!(Out::parse(&sent), o);
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let mut h = Harness::with_app(Arc::clone(app()), testing::host());
    h.start();
    h.expect_app(AppDisplay::Running);
    // From here on the process is the input: nothing answers for it.
    h.respond.managed.ack = false;
    h.respond.managed.pong = false;
    h.tap_traffic = false;

    for raw in data.split(|b| *b == b'\n').take(64) {
        match raw.first() {
            Some(1) => h.command("@reply=r set w level=debug"),
            Some(2) => h.advance(Duration::from_secs(1)),
            Some(3) => h.command("@reply=r tap q"),
            Some(4) => h.command("@reply=r untap q"),
            _ => {
                // The reader replaces what is not UTF-8 (spec §10.1).
                let line = String::from_utf8_lossy(raw);
                grammar(&line);
                let slot = h.slot("w", 0);
                h.event(Event::ManagedLine(slot, line.into_owned()));
            }
        }
        assert_eq!(h.exit_code(), None, "a managed line ended the application");
        h.expect_state("w", 0, "ready");
    }
});
