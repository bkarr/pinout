//! One control-queue item: parsing never panics, an item that is too
//! long or not UTF-8 is rejected, and whatever parses renders to a line
//! that parses to the same command.
#![no_main]

use libfuzzer_sys::fuzz_target;
use pinout_core::control::Source;
use pinout_core::control::parse::{MAX_LINE, parse, render, render_request};

fuzz_target!(|item: &[u8]| {
    let Some((first, item)) = item.split_first() else {
        return;
    };
    let reader = if first & 1 == 0 {
        Source::Queue
    } else {
        Source::Group("g".to_owned())
    };
    let req = parse(item, &reader);
    if item.len() > MAX_LINE || std::str::from_utf8(item).is_err() {
        assert!(req.command.is_err());
    }
    if matches!(reader, Source::Group(_)) {
        assert_eq!(req.source, reader, "`@from` can't override a group queue");
    }
    let Ok(command) = &req.command else { return };
    let line = render(command);
    if line.len() > MAX_LINE {
        return; // encoding made it longer than an item may be
    }
    let again = parse(line.as_bytes(), &Source::Queue);
    assert_eq!(again.command.as_ref(), Ok(command), "line: {line:?}");
    assert_eq!(render(command), line);
    // The whole line, envelope included.
    if let Some(full) = render_request(&req) {
        if full.len() <= MAX_LINE {
            let back = parse(full.as_bytes(), &reader);
            assert_eq!(back.command, req.command, "line: {full:?}");
            assert_eq!(back.id, req.id);
            assert_eq!(back.reply, req.reply);
            assert_eq!(back.source, req.source);
        }
    }
});
