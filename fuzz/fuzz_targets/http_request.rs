//! Arbitrary bytes as the head of an HTTP request (spec §12.4): parsing
//! never panics, every request gets a route, the document routes are
//! only ever reached by a `GET` or `HEAD` of their exact path, and every
//! fixed answer renders to a well-formed response.
#![no_main]

use libfuzzer_sys::fuzz_target;

// The request parser belongs to the `pinout` binary; it has no
// dependency on the rest of it.
#[allow(dead_code, reason = "only the parsing side is fuzzed")]
#[path = "../../crates/pinout/src/httpreq.rs"]
mod httpreq;

use httpreq::Route;

fuzz_target!(|data: &[u8]| {
    let _ = httpreq::complete(data);
    let text = String::from_utf8_lossy(data);
    let request = httpreq::parse(&text);
    let line = text.lines().next().unwrap_or_default();
    match request.route {
        Route::Health | Route::Status | Route::Describe { .. } => {
            assert!(
                line.starts_with("GET ") || line.starts_with("HEAD "),
                "{line:?} reached {:?}",
                request.route
            );
            let path = line.split(' ').nth(1).unwrap_or_default();
            let path = path.split(['?', '#']).next().unwrap_or_default();
            assert!(matches!(path, "/health" | "/status" | "/describe"), "{line:?}");
        }
        Route::MethodNotAllowed | Route::NotFound | Route::Bad => {}
    }
    assert!(!request.head_only || line.starts_with("HEAD "));
    if let Some(response) = httpreq::fixed(request.route) {
        let bytes = httpreq::render(&response, request.head_only);
        assert!(bytes.starts_with(b"HTTP/1.1 "));
        let head_end = bytes
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("a response has a head");
        if request.head_only {
            assert_eq!(bytes.len(), head_end + 4, "HEAD has no body");
        }
    }
});
