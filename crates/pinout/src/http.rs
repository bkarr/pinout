//! The HTTP endpoint (spec §12.4, O-4, O-5): a minimal HTTP/1.1 responder
//! on a tokio listener. One request per connection, headers capped at
//! 8 KiB, a 5 s read timeout, and no framework.
//!
//! | Request | Response |
//! |---|---|
//! | `GET /health` | `200` when running; `503` with the state name when starting or stopping; the configured status when degraded (O-4a) |
//! | `GET /status`, `GET /describe[?history]` | the document as JSON, on `detail_address` only (O-5b) |
//! | anything else | `404` |
//!
//! The documents are the ones the `status` and `describe` commands
//! answer with: the connection's task gathers the runtime's part and asks
//! the supervisor, which owns the core, to build the document.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use pinout_core::event::AppDisplay;
use pinout_core::status::{DocKind, RuntimeInput};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

use crate::exec::{Ctx, spawn};
use crate::httpreq::{self, MAX_HEADERS, Response, Route, plain};
use crate::observe::metrics;

/// How long a client gets to send its request.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Connections served at once; more wait in the listen queue.
const MAX_CONNECTIONS: usize = 64;

/// A request for a document, from a connection's task to the supervisor.
#[derive(Debug)]
pub struct Query {
    /// Which document.
    pub kind: DocKind,
    /// The runtime's part, gathered by the asker.
    pub input: Box<RuntimeInput>,
    /// Where the document goes.
    pub reply: oneshot::Sender<serde_json::Value>,
}

/// Which connections of a listener may read `/status` and `/describe`
/// (O-5b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    /// All of them: the listener is bound to `detail_address`.
    All,
    /// None: the detail paths have a listener of their own.
    Never,
    /// Those that reached the listener at this local address: the
    /// listener is bound to every address, `detail_address` is one of
    /// them.
    LocalIp(IpAddr),
}

/// How `address` and `detail_address` map to listeners: the rule for the
/// listener on `address`, and the address of a second listener if the
/// detail paths need one (spec §12.4).
#[must_use]
pub fn layout(address: &str, detail_address: &str) -> (Detail, Option<String>) {
    let (a, d) = (address.parse::<IpAddr>(), detail_address.parse::<IpAddr>());
    if address == detail_address || matches!((&a, &d), (Ok(a), Ok(d)) if a == d) {
        return (Detail::All, None);
    }
    match (a, d) {
        // One socket on every address already has the port; the detail
        // address is told apart by where a connection arrived.
        (Ok(a), Ok(d)) if a.is_unspecified() => (Detail::LocalIp(d.to_canonical()), None),
        _ => (Detail::Never, Some(detail_address.to_owned())),
    }
}

/// What one listener needs to answer.
#[derive(Debug, Clone)]
pub struct Endpoint {
    /// The application state, as the supervisor last set it.
    pub state: watch::Receiver<AppDisplay>,
    /// The status for `/health` when degraded (O-4a).
    pub degraded_status: u16,
    /// Who may read the documents.
    pub detail: Detail,
    /// The way to the supervisor.
    pub queries: mpsc::Sender<Query>,
}

impl Endpoint {
    /// The answer to `GET /health`.
    #[must_use]
    pub fn health(&self) -> Response {
        let state = *self.state.borrow();
        let status = match state {
            AppDisplay::Running => 200,
            AppDisplay::Degraded => self.degraded_status,
            AppDisplay::Starting | AppDisplay::Stopping | AppDisplay::Exited => 503,
        };
        plain(status, state.as_str())
    }

    fn allows(&self, local: Option<IpAddr>) -> bool {
        if !cfg!(feature = "p2") {
            // The documents are a P2 feature (DESIGN §2).
            return false;
        }
        match self.detail {
            Detail::All => true,
            Detail::Never => false,
            Detail::LocalIp(ip) => local.is_some_and(|l| l.to_canonical() == ip),
        }
    }

    /// A document, built by the supervisor.
    async fn document(&self, ctx: &Arc<Ctx>, kind: DocKind) -> Response {
        let c = Arc::clone(ctx);
        let Ok(input) = tokio::task::spawn_blocking(move || metrics::gather(&c)).await else {
            return plain(503, "unavailable");
        };
        let (reply, answer) = oneshot::channel();
        let query = Query {
            kind,
            input: Box::new(input),
            reply,
        };
        if self.queries.send(query).await.is_err() {
            return plain(503, "exiting");
        }
        match tokio::time::timeout(READ_TIMEOUT, answer).await {
            Ok(Ok(doc)) => httpreq::json(doc.to_string()),
            _ => plain(503, "unavailable"),
        }
    }

    /// The answer to a request that arrived at the local address `local`.
    pub async fn respond(&self, ctx: &Arc<Ctx>, route: Route, local: Option<IpAddr>) -> Response {
        if let Some(fixed) = httpreq::fixed(route) {
            return fixed;
        }
        let kind = match route {
            Route::Status => DocKind::Status,
            Route::Describe { history } => DocKind::Describe { history },
            _ => return self.health(),
        };
        if !self.allows(local) {
            // Not served here: as unknown as any other path.
            return plain(404, "not found");
        }
        self.document(ctx, kind).await
    }
}

/// Reads the request head: up to the empty line, [`MAX_HEADERS`] bytes or
/// the end of the stream.
async fn read_head(stream: &mut TcpStream) -> Result<String, Response> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if httpreq::complete(&head) {
            break;
        }
        if head.len() >= MAX_HEADERS {
            return Err(plain(431, "request headers too large"));
        }
        let room = MAX_HEADERS.saturating_sub(head.len()).min(chunk.len());
        let buf = chunk.get_mut(..room).unwrap_or_default();
        match stream.read(buf).await {
            Ok(0) => break,
            Ok(n) => head.extend_from_slice(buf.get(..n).unwrap_or_default()),
            Err(_) => return Err(plain(400, "bad request")),
        }
    }
    String::from_utf8(head).map_err(|_| plain(400, "bad request"))
}

async fn serve_one(ctx: Arc<Ctx>, mut stream: TcpStream, endpoint: Endpoint) {
    let head = match tokio::time::timeout(READ_TIMEOUT, read_head(&mut stream)).await {
        Ok(head) => head,
        Err(_) => Err(plain(408, "request timeout")),
    };
    let (response, head_only) = match head {
        Ok(head) => {
            let request = httpreq::parse(&head);
            let local = stream.local_addr().ok().map(|a| a.ip());
            (
                endpoint.respond(&ctx, request.route, local).await,
                request.head_only,
            )
        }
        Err(response) => (response, false),
    };
    let _ = tokio::time::timeout(READ_TIMEOUT, async {
        let _ = stream
            .write_all(&httpreq::render(&response, head_only))
            .await;
        let _ = stream.shutdown().await;
    })
    .await;
}

/// Serves requests until the task is dropped.
pub async fn serve(ctx: Arc<Ctx>, listener: TcpListener, endpoint: Endpoint) {
    let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(permit) = Arc::clone(&limit).acquire_owned().await else {
            return;
        };
        match listener.accept().await {
            Ok((stream, _)) => {
                let (endpoint, c) = (endpoint.clone(), Arc::clone(&ctx));
                spawn("http connection", &ctx, async move {
                    serve_one(c, stream, endpoint).await;
                    drop(permit);
                });
            }
            Err(e) => {
                ctx.logger.debug(&format!("http: accept failed: {e}"));
                // Out of descriptors, most likely: do not spin on it.
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(
        state: AppDisplay,
        degraded_status: u16,
        detail: Detail,
    ) -> (Endpoint, watch::Sender<AppDisplay>) {
        let (tx, rx) = watch::channel(state);
        let (queries, _) = mpsc::channel(1);
        (
            Endpoint {
                state: rx,
                degraded_status,
                detail,
                queries,
            },
            tx,
        )
    }

    /// verifies: O-4, O-4a; spec: §12.4
    #[test]
    fn health_follows_the_application_state() {
        let (h, tx) = endpoint(AppDisplay::Starting, 503, Detail::All);
        assert_eq!(h.health(), plain(503, "starting"));
        tx.send_replace(AppDisplay::Running);
        assert_eq!(h.health(), plain(200, "running"));
        tx.send_replace(AppDisplay::Degraded);
        assert_eq!(h.health(), plain(503, "degraded"));
        tx.send_replace(AppDisplay::Stopping);
        assert_eq!(h.health(), plain(503, "stopping"));
        // Degraded can be configured to count as healthy.
        let (h, _tx) = endpoint(AppDisplay::Degraded, 200, Detail::All);
        assert_eq!(h.health(), plain(200, "degraded"));
    }

    /// verifies: O-5b; spec: §12.4
    ///
    /// The documents are served on the detail address only: by default
    /// the loopback address, whatever `/health` is bound to.
    #[cfg(feature = "p2")]
    #[test]
    fn detail_paths_are_loopback_only_unless_enabled() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let lan: IpAddr = "192.0.2.7".parse().unwrap();
        // The defaults: health everywhere, detail on loopback.
        assert_eq!(layout("0.0.0.0", "127.0.0.1"), (Detail::LocalIp(lo), None));
        let (e, _tx) = endpoint(AppDisplay::Running, 503, Detail::LocalIp(lo));
        assert!(e.allows(Some(lo)));
        assert!(e.allows(Some("::ffff:127.0.0.1".parse().unwrap())));
        assert!(!e.allows(Some(lan)));
        assert!(!e.allows(None));
        // Explicitly enabled for other addresses.
        assert_eq!(layout("0.0.0.0", "0.0.0.0"), (Detail::All, None));
        assert_eq!(layout("127.0.0.1", "127.0.0.1"), (Detail::All, None));
        // Two specific addresses: two listeners.
        assert_eq!(
            layout("192.0.2.7", "127.0.0.1"),
            (Detail::Never, Some("127.0.0.1".to_owned()))
        );
        let (e, _tx) = endpoint(AppDisplay::Running, 503, Detail::Never);
        assert!(!e.allows(Some(lo)));
    }
}
