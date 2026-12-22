//! Template text: parsing never panics, printing and parsing again gives
//! the same template, and rendering against a fixed scope never panics.
#![no_main]

use std::sync::{Arc, OnceLock};

use libfuzzer_sys::fuzz_target;
use pinout_core::host::FakeHost;
use pinout_core::model::App;
use pinout_core::vars::draws::Draws;
use pinout_core::vars::eval::{Evaluator, Mode};
use pinout_core::vars::scope::Scopes;
use pinout_core::vars::template::Template;
use pinout_core::{Input, Options, validate};

const CONFIG: &str = r#"
[app]
id = "fuzz"
[vars]
a = "text"
n = 42
l = ["x", "y", [1, 2]]
t = { k = "v", length = 1, inner = { deep = [7, 8] } }
c = { counter = { start = 1 } }
s = { literal = "hidden", secret = true }
[[stage]]
name = "s"
groups = ["g"]
[process.g]
instances = 0
working_dir = "/"
exec = "/x"
"#;

fn host() -> FakeHost {
    let mut h = FakeHost::new();
    h.everything_exists = true;
    h
}

fn app() -> &'static Arc<App> {
    static APP: OnceLock<Arc<App>> = OnceLock::new();
    APP.get_or_init(|| {
        let input = Input {
            config_name: "fixed.toml",
            config_text: CONFIG,
            cli_vars: &[],
            overlay: None,
            options: Options::default(),
        };
        validate(&input, &host())
            .app
            .expect("the fixed config is valid")
    })
}

fuzz_target!(|text: &str| {
    let Ok(t) = Template::parse(text) else { return };
    let printed = t.to_string();
    let again = Template::parse(&printed).expect("printed template parses");
    assert_eq!(again, t);
    assert_eq!(again.to_string(), printed);

    let app = app();
    let h = host();
    let mut scopes = Scopes::new(app);
    let draws = Draws::new();
    let slot = scopes
        .add_instance(pinout_core::model::GroupId(0), 0, Default::default())
        .expect("group exists");
    let mut ev = Evaluator::new(app, &mut scopes, &draws, &h, Mode::Real);
    let first = ev.render(&t, slot);
    // Pinned values make a second rendering identical.
    assert_eq!(first, ev.render(&t, slot));
});
