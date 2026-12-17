//! Arbitrary bytes as a TOML config: validation never panics, and every
//! diagnostic is well-formed (a known code, a span inside its file).
#![no_main]

use libfuzzer_sys::fuzz_target;
use pinout_core::diag::CODES;
use pinout_core::host::FakeHost;
use pinout_core::{Input, Options, validate};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    // Keep the dry run small: an input may ask for thousands of instances.
    if text.len() > 16 * 1024 {
        return;
    }
    let mut host = FakeHost::new();
    host.everything_exists = true;
    let vars = ["region=eu1".to_owned()];
    let input = Input {
        config_name: "fuzz.toml",
        config_text: text,
        cli_vars: &vars,
        options: Options {
            run_shell: false,
            check_owned: true,
        },
    };
    let outcome = validate(&input, &host);
    assert_eq!(outcome.app.is_none(), outcome.diags.has_errors());
    for d in outcome.diags.all() {
        assert!(
            CODES.iter().any(|c| c.code == d.code),
            "unknown code {}",
            d.code
        );
        let file = outcome
            .sources
            .get(d.file)
            .expect("diagnostic names a known file");
        if let Some(span) = d.span {
            assert!(
                span.start <= span.end && span.end <= file.text.len(),
                "{d:?}"
            );
        }
        assert!(!d.message.is_empty());
    }
    let _ = outcome.diags.render_plain(&outcome.sources);
});
