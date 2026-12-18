//! systemd integration (spec §13.6, H-8): the notification protocol of
//! `Type=notify` units, spoken directly as datagrams to `NOTIFY_SOCKET`.
//!
//! | When | Message |
//! |---|---|
//! | the application is Running | `READY=1` |
//! | its state changes | `STATUS=running`, `STATUS=degraded: 2 failed (server#3, handler#0)` |
//! | shutdown begins | `STOPPING=1` |
//! | every half `WATCHDOG_USEC`, from the supervisor loop | `WATCHDOG=1` |

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::time::Duration;

/// Where the messages go.
#[derive(Debug)]
enum Address {
    Path(PathBuf),
    /// A name in the abstract namespace (`@name` in the variable).
    Abstract(Vec<u8>),
}

/// The channel to the service manager.
#[derive(Debug)]
pub struct Systemd {
    socket: UnixDatagram,
    address: Address,
    watchdog: Option<Duration>,
}

/// The interval between two `WATCHDOG=1` messages: half of
/// `WATCHDOG_USEC`, if the watchdog is on and meant for this process.
#[must_use]
pub fn watchdog_interval(usec: Option<&str>, for_pid: Option<&str>, me: u32) -> Option<Duration> {
    let usec: u64 = usec?.trim().parse().ok().filter(|u| *u > 0)?;
    if let Some(pid) = for_pid {
        if pid.trim().parse::<u32>().ok() != Some(me) {
            return None;
        }
    }
    Some(Duration::from_micros(
        usec.checked_div(2).unwrap_or(1).max(1),
    ))
}

impl Systemd {
    /// The channel `NOTIFY_SOCKET` names, if pinout runs under a service
    /// manager that wants to be told.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let name = std::env::var_os("NOTIFY_SOCKET")?;
        let var = |n: &str| std::env::var(n).ok();
        Self::open(
            name.as_bytes(),
            watchdog_interval(
                var("WATCHDOG_USEC").as_deref(),
                var("WATCHDOG_PID").as_deref(),
                std::process::id(),
            ),
        )
    }

    /// A channel to the socket with this name: a path, or `@name` for the
    /// abstract namespace.
    #[must_use]
    pub fn open(name: &[u8], watchdog: Option<Duration>) -> Option<Self> {
        let address = match name.split_first() {
            Some((b'@', rest)) if !rest.is_empty() => Address::Abstract(rest.to_vec()),
            Some((b'/', _)) => Address::Path(PathBuf::from(OsStr::from_bytes(name))),
            _ => return None,
        };
        let socket = UnixDatagram::unbound().ok()?;
        // A service manager that does not read must never hold the
        // supervisor up.
        socket.set_nonblocking(true).ok()?;
        Some(Self {
            socket,
            address,
            watchdog,
        })
    }

    /// The watchdog interval, if the watchdog is on.
    #[must_use]
    pub const fn watchdog(&self) -> Option<Duration> {
        self.watchdog
    }

    /// Sends one message. A failure is ignored: the service manager is
    /// not there, or not listening.
    pub fn send(&self, message: &str) {
        let _ = match &self.address {
            Address::Path(p) => self.socket.send_to(message.as_bytes(), p),
            Address::Abstract(name) => {
                use std::os::linux::net::SocketAddrExt;
                match std::os::unix::net::SocketAddr::from_abstract_name(name) {
                    Ok(addr) => self.socket.send_to_addr(message.as_bytes(), &addr),
                    Err(e) => Err(e),
                }
            }
        };
    }
}

/// The `STATUS=` text for a state (spec §13.6): the state's name, and
/// for a degraded application the failed instances.
#[must_use]
pub fn status_line(state: &str, failed: &[String]) -> String {
    if failed.is_empty() {
        return format!("STATUS={state}");
    }
    const SHOWN: usize = 8;
    let mut names: Vec<&str> = failed.iter().take(SHOWN).map(String::as_str).collect();
    if failed.len() > SHOWN {
        names.push("…");
    }
    format!(
        "STATUS={state}: {} failed ({})",
        failed.len(),
        names.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// verifies: H-8; spec: §13.6
    #[test]
    fn messages_reach_a_path_and_an_abstract_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify.sock");
        let server = UnixDatagram::bind(&path).unwrap();
        let s = Systemd::open(path.to_str().unwrap().as_bytes(), None).unwrap();
        s.send("READY=1");
        let mut buf = [0u8; 64];
        let n = server.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");

        use std::os::linux::net::SocketAddrExt;
        let name = format!("pinout-test-{}", std::process::id());
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let server = UnixDatagram::bind_addr(&addr).unwrap();
        let s = Systemd::open(format!("@{name}").as_bytes(), None).unwrap();
        s.send("STOPPING=1");
        let n = server.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"STOPPING=1");

        assert!(Systemd::open(b"relative", None).is_none());
        // Nobody listening: nothing happens.
        Systemd::open(b"/nonexistent/pinout.sock", None)
            .unwrap()
            .send("READY=1");
    }

    /// verifies: H-8; spec: §13.6
    #[test]
    fn watchdog_interval_is_half_the_timeout_and_only_for_this_pid() {
        let half = Some(Duration::from_millis(500));
        assert_eq!(watchdog_interval(Some("1000000"), None, 7), half);
        assert_eq!(watchdog_interval(Some("1000000"), Some("7"), 7), half);
        assert_eq!(watchdog_interval(Some("1000000"), Some("8"), 7), None);
        assert_eq!(watchdog_interval(Some("0"), None, 7), None);
        assert_eq!(watchdog_interval(Some("soon"), None, 7), None);
        assert_eq!(watchdog_interval(None, None, 7), None);
    }

    /// verifies: H-8; spec: §13.6
    #[test]
    fn the_status_line_names_failed_instances() {
        assert_eq!(status_line("running", &[]), "STATUS=running");
        assert_eq!(
            status_line("degraded", &["server#3".to_owned(), "handler#0".to_owned()]),
            "STATUS=degraded: 2 failed (server#3, handler#0)"
        );
    }
}
