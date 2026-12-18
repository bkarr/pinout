//! The request side of the HTTP endpoint (spec §12.4): what a request
//! head asks for, and how a response is written. Pure text handling with
//! no dependency on the rest of pinout, so that it can be fuzzed on its
//! own.

/// The most bytes of request line and headers that are read.
pub const MAX_HEADERS: usize = 8 * 1024;

/// What a request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// `GET /health`
    Health,
    /// `GET /status`
    Status,
    /// `GET /describe`; `?history` adds the metric samples.
    Describe {
        /// With the samples of each object.
        history: bool,
    },
    /// A known path with a method it does not have.
    MethodNotAllowed,
    /// Anything else.
    NotFound,
    /// Not an HTTP/1.x request line.
    Bad,
}

/// A parsed request head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    /// What it asks for.
    pub route: Route,
    /// True for `HEAD`: the response has no body.
    pub head_only: bool,
}

/// Reads the request line of a head (request line and headers). Never
/// fails: what is not understood is [`Route::Bad`].
#[must_use]
pub fn parse(head: &str) -> Request {
    let bad = Request {
        route: Route::Bad,
        head_only: false,
    };
    let mut words = head.lines().next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return bad;
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return bad;
    }
    let (path, query) = match target.split_once(['?', '#']) {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    let known = match path {
        "/health" => Route::Health,
        "/status" => Route::Status,
        "/describe" => Route::Describe {
            history: query
                .split(['&', '#'])
                .any(|p| matches!(p, "history" | "history=1" | "history=true")),
        },
        _ => Route::NotFound,
    };
    let reads = matches!(method, "GET" | "HEAD");
    Request {
        route: if known != Route::NotFound && !reads {
            Route::MethodNotAllowed
        } else {
            known
        },
        head_only: method == "HEAD",
    }
}

/// A response: status, content type and body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// The status code.
    pub status: u16,
    /// True if the body is JSON; plain text otherwise.
    pub json: bool,
    /// The body.
    pub body: String,
}

/// The reason phrase of a status.
#[must_use]
pub const fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// A plain-text response: `body` and a newline.
#[must_use]
pub fn plain(status: u16, body: &str) -> Response {
    Response {
        status,
        json: false,
        body: format!("{body}\n"),
    }
}

/// A JSON response.
#[must_use]
pub fn json(body: String) -> Response {
    Response {
        status: 200,
        json: true,
        body: format!("{body}\n"),
    }
}

/// The responses that need nothing but the route. `None` for the routes
/// that need the application's state.
#[must_use]
pub fn fixed(route: Route) -> Option<Response> {
    match route {
        Route::Bad => Some(plain(400, "bad request")),
        Route::NotFound => Some(plain(404, "not found")),
        Route::MethodNotAllowed => Some(plain(405, "method not allowed")),
        Route::Health | Route::Status | Route::Describe { .. } => None,
    }
}

/// Renders a response. A `HEAD` request gets the headers only.
#[must_use]
pub fn render(r: &Response, head_only: bool) -> Vec<u8> {
    let kind = if r.json {
        "application/json"
    } else {
        "text/plain; charset=utf-8"
    };
    let mut out = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        r.status,
        reason(r.status),
        r.body.len()
    )
    .into_bytes();
    if !head_only {
        out.extend_from_slice(r.body.as_bytes());
    }
    out
}

/// True once `head` holds a whole request head: it ends in an empty line.
#[must_use]
pub fn complete(head: &[u8]) -> bool {
    head.windows(4).any(|w| w == b"\r\n\r\n") || head.windows(2).any(|w| w == b"\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(head: &str) -> Route {
        parse(head).route
    }

    /// verifies: O-4, O-5; spec: §12.4
    #[test]
    fn requests_are_routed() {
        assert_eq!(
            route("GET /health HTTP/1.1\r\nHost: x\r\n\r\n"),
            Route::Health
        );
        assert_eq!(route("HEAD /health HTTP/1.0\r\n\r\n"), Route::Health);
        assert!(parse("HEAD /health HTTP/1.0\r\n\r\n").head_only);
        assert_eq!(route("GET /health?x=1 HTTP/1.1\r\n\r\n"), Route::Health);
        assert_eq!(route("GET /status HTTP/1.1\r\n\r\n"), Route::Status);
        assert_eq!(
            route("GET /describe HTTP/1.1\r\n\r\n"),
            Route::Describe { history: false }
        );
        assert_eq!(
            route("GET /describe?history HTTP/1.1\r\n\r\n"),
            Route::Describe { history: true }
        );
        for path in ["/", "/healthz", "/health/x", "/status/"] {
            assert_eq!(
                route(&format!("GET {path} HTTP/1.1\r\n\r\n")),
                Route::NotFound,
                "{path}"
            );
        }
        assert_eq!(
            route("POST /health HTTP/1.1\r\n\r\n"),
            Route::MethodNotAllowed
        );
        assert_eq!(
            route("DELETE /status HTTP/1.1\r\n\r\n"),
            Route::MethodNotAllowed
        );
        assert_eq!(route("POST /nothing HTTP/1.1\r\n\r\n"), Route::NotFound);
        for bad in [
            "",
            "GET",
            "GET /health",
            "GET /health SPDY/3",
            "a b c d",
            "GET health HTTP/1.1",
        ] {
            assert_eq!(route(bad), Route::Bad, "{bad:?}");
        }
    }

    /// verifies: O-4; spec: §12.4
    #[test]
    fn responses_are_complete_http() {
        let text = String::from_utf8(render(&plain(200, "running"), false)).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(text.contains("Content-Length: 8\r\n"));
        assert!(text.ends_with("\r\n\r\nrunning\n"));
        let head = String::from_utf8(render(&plain(200, "running"), true)).unwrap();
        assert!(head.ends_with("\r\n\r\n"));
        let doc = String::from_utf8(render(&json("{}".to_owned()), false)).unwrap();
        assert!(doc.contains("Content-Type: application/json\r\n"));
        assert!(complete(b"GET / HTTP/1.1\r\n\r\n"));
        assert!(!complete(b"GET / HTTP/1.1\r\n"));
    }
}
