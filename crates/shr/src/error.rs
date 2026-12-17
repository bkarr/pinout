//! Errors: libshr's status codes, and what they mean for each operation.

use core::ffi::CStr;
use core::fmt;
use core::str::FromStr;

use crate::sys;

/// A libshr status code (`sh_status_e`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
    /// `SH_OK`
    Ok,
    /// `SH_RETRY`
    Retry,
    /// `SH_ERR_EMPTY`: nothing available, or a timed wait ran out.
    Empty,
    /// `SH_ERR_LIMIT`: the queue is at its maximum depth.
    Limit,
    /// `SH_ERR_ARG`
    Arg,
    /// `SH_ERR_NOMEM`
    NoMem,
    /// `SH_ERR_ACCESS`
    Access,
    /// `SH_ERR_EXIST`: on create, the name exists; on open, it does not.
    Exist,
    /// `SH_ERR_STATE`: wrong handle mode, or not an object of this kind.
    State,
    /// `SH_ERR_PATH`
    Path,
    /// `SH_ERR_NOSUPPORT`
    NoSupport,
    /// `SH_ERR_SYS`
    Sys,
    /// `SH_ERR_CONFLICT`: map token mismatch, or add of an existing key.
    Conflict,
    /// `SH_ERR_NO_MATCH`: no such key.
    NoMatch,
    /// `SH_ERR_BOUNDS`
    Bounds,
    /// A code this crate does not know.
    Unknown(u32),
}

impl Status {
    /// The status for a raw `sh_status_e` value.
    #[must_use]
    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            sys::SH_OK => Self::Ok,
            sys::SH_RETRY => Self::Retry,
            sys::SH_ERR_EMPTY => Self::Empty,
            sys::SH_ERR_LIMIT => Self::Limit,
            sys::SH_ERR_ARG => Self::Arg,
            sys::SH_ERR_NOMEM => Self::NoMem,
            sys::SH_ERR_ACCESS => Self::Access,
            sys::SH_ERR_EXIST => Self::Exist,
            sys::SH_ERR_STATE => Self::State,
            sys::SH_ERR_PATH => Self::Path,
            sys::SH_ERR_NOSUPPORT => Self::NoSupport,
            sys::SH_ERR_SYS => Self::Sys,
            sys::SH_ERR_CONFLICT => Self::Conflict,
            sys::SH_ERR_NO_MATCH => Self::NoMatch,
            sys::SH_ERR_BOUNDS => Self::Bounds,
            other => Self::Unknown(other),
        }
    }

    /// The raw `sh_status_e` value.
    #[must_use]
    pub const fn as_raw(self) -> u32 {
        match self {
            Self::Ok => sys::SH_OK,
            Self::Retry => sys::SH_RETRY,
            Self::Empty => sys::SH_ERR_EMPTY,
            Self::Limit => sys::SH_ERR_LIMIT,
            Self::Arg => sys::SH_ERR_ARG,
            Self::NoMem => sys::SH_ERR_NOMEM,
            Self::Access => sys::SH_ERR_ACCESS,
            Self::Exist => sys::SH_ERR_EXIST,
            Self::State => sys::SH_ERR_STATE,
            Self::Path => sys::SH_ERR_PATH,
            Self::NoSupport => sys::SH_ERR_NOSUPPORT,
            Self::Sys => sys::SH_ERR_SYS,
            Self::Conflict => sys::SH_ERR_CONFLICT,
            Self::NoMatch => sys::SH_ERR_NO_MATCH,
            Self::Bounds => sys::SH_ERR_BOUNDS,
            Self::Unknown(raw) => raw,
        }
    }

    /// libshr's own text for the status (`shr_explain`).
    #[must_use]
    pub fn explain(self) -> &'static str {
        // SAFETY: shr_explain accepts any value and returns a pointer to a
        // static, NUL-terminated string that is never freed or changed.
        let text: &'static CStr = unsafe { CStr::from_ptr(sys::shr_explain(self.as_raw())) };
        text.to_str().unwrap_or("unknown status")
    }
}

/// The operation an error came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Op {
    /// Creating an object.
    Create,
    /// Opening an existing object.
    Open,
    /// Closing a handle.
    Close,
    /// Destroying an object.
    Destroy,
    /// Adding to a queue, or to a map with `add`.
    Add,
    /// Removing from a queue, or an unconditional map remove.
    Remove,
    /// Changing a queue setting.
    Set,
    /// Reading the head of a queue.
    Head,
    /// Map `get`.
    Get,
    /// Map `put`.
    Put,
    /// Map `update` (with a token).
    Update,
    /// Map `delete` (with a token).
    Delete,
    /// Map scan.
    Scan,
    /// Waiting for, or signalling, a map change.
    Wait,
    /// Reading an object's metrics.
    Metrics,
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Create => "create",
            Self::Open => "open",
            Self::Close => "close",
            Self::Destroy => "destroy",
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Set => "set",
            Self::Head => "head",
            Self::Get => "get",
            Self::Put => "put",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::Scan => "scan",
            Self::Wait => "wait",
            Self::Metrics => "metrics",
        })
    }
}

/// What an error means to a caller, worked out from the operation and the
/// status together. libshr reuses codes: `SH_ERR_EXIST` is "already exists"
/// from create and "does not exist" from open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Create: an object, or any file, with that name already exists.
    AlreadyExists,
    /// Open or destroy: no object with that name.
    NotFound,
    /// The name exists but is not an object of the requested kind, or was
    /// made by an incompatible libshr.
    WrongKind,
    /// Non-blocking add: the queue is at its maximum depth.
    Full,
    /// A timed operation ran out of time. The timed calls of this crate
    /// report that in their return value; this is for completeness.
    Timeout,
    /// Permission denied, or a write through a read-only handle.
    Access,
    /// The name is not a valid object name.
    InvalidName,
    /// The handle's mode does not allow the operation.
    WrongMode,
    /// An argument libshr rejects: an empty item, key or field, a zero
    /// token, a size that is not a multiple of the page size.
    InvalidArgument,
    /// Shared memory could not be allocated or grown.
    NoMemory,
    /// Anything else.
    Other,
}

/// A failed libshr call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{op} {name}: {explain}")]
pub struct ShrError {
    /// The operation that failed.
    pub op: Op,
    /// The physical name of the object.
    pub name: String,
    /// libshr's status.
    pub status: Status,
    /// libshr's text for the status.
    pub explain: &'static str,
}

impl ShrError {
    pub(crate) fn new(op: Op, name: &str, status: Status) -> Self {
        Self {
            op,
            name: name.to_owned(),
            status,
            explain: status.explain(),
        }
    }

    pub(crate) fn raw(op: Op, name: &str, status: sys::sh_status_e) -> Self {
        Self::new(op, name, Status::from_raw(status))
    }

    /// What the error means, given the operation it came from.
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        match (self.op, self.status) {
            (Op::Create, Status::Exist) => ErrorKind::AlreadyExists,
            (_, Status::Exist) => ErrorKind::NotFound,
            (Op::Open | Op::Destroy | Op::Metrics, Status::State) => ErrorKind::WrongKind,
            (_, Status::State) => ErrorKind::WrongMode,
            (_, Status::Limit) => ErrorKind::Full,
            (_, Status::Empty) => ErrorKind::Timeout,
            (_, Status::Access) => ErrorKind::Access,
            (_, Status::Path) => ErrorKind::InvalidName,
            (_, Status::Arg) => ErrorKind::InvalidArgument,
            (_, Status::NoMem) => ErrorKind::NoMemory,
            _ => ErrorKind::Other,
        }
    }

    /// Create failed because the name is taken.
    #[must_use]
    pub fn is_already_exists(&self) -> bool {
        self.kind() == ErrorKind::AlreadyExists
    }

    /// Open or destroy failed because there is no such object.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        self.kind() == ErrorKind::NotFound
    }

    /// A non-blocking add failed because the queue is at its maximum depth.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.kind() == ErrorKind::Full
    }

    /// Permission was denied.
    #[must_use]
    pub fn is_access(&self) -> bool {
        self.kind() == ErrorKind::Access
    }
}

/// The state token of a map entry.
///
/// Every write gives the entry a new token; tokens are never reused within
/// a map. `update` and `delete` succeed only if the entry still carries the
/// token given, which makes them compare-and-swap operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Token(pub i64);

impl Token {
    /// The raw token value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for Token {
    type Err = core::num::ParseIntError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse().map(Self)
    }
}

/// A failed map operation. The first three are outcomes a caller is
/// expected to handle, not faults.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MapError {
    /// `update`, `delete` or `remove`: the key is not in the map.
    #[error("key not found")]
    NotFound,
    /// `add`: the key is already in the map, with this token.
    #[error("key exists (token {current})")]
    Exists {
        /// The existing entry's token.
        current: Token,
    },
    /// `update` or `delete`: the entry has changed since the token was
    /// read. `current` is its token now.
    #[error("token mismatch (current token {current})")]
    TokenMismatch {
        /// The entry's token now.
        current: Token,
    },
    /// A write to a map created with [`WhenFull::Fail`](crate::WhenFull)
    /// that is at its size limit. The map is unchanged.
    #[error("map is full")]
    Full,
    /// A write through a handle opened read-only.
    #[error("map is open read-only")]
    ReadOnly,
    /// Any other failure.
    #[error(transparent)]
    Shr(#[from] ShrError),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// verifies: SO-4a; spec: §1.4
    #[test]
    fn status_round_trip_and_explain() {
        for raw in 0..=sys::SH_ERR_MAX {
            let s = Status::from_raw(raw);
            assert_eq!(s.as_raw(), raw);
            assert!(!s.explain().is_empty());
        }
        assert_eq!(Status::Ok.explain(), "success");
        assert_eq!(Status::from_raw(sys::SH_ERR_MAX), Status::Unknown(15));
        assert!(!Status::Unknown(4000).explain().is_empty());
    }

    /// The same status means different things from different calls.
    ///
    /// verifies: SO-4a; spec: §5.3
    #[test]
    fn kinds_depend_on_operation() {
        let e = |op, status| ShrError::new(op, "x", status).kind();
        assert_eq!(e(Op::Create, Status::Exist), ErrorKind::AlreadyExists);
        assert_eq!(e(Op::Open, Status::Exist), ErrorKind::NotFound);
        assert_eq!(e(Op::Destroy, Status::Exist), ErrorKind::NotFound);
        assert_eq!(e(Op::Open, Status::State), ErrorKind::WrongKind);
        assert_eq!(e(Op::Add, Status::State), ErrorKind::WrongMode);
        assert_eq!(e(Op::Add, Status::Limit), ErrorKind::Full);
        assert_eq!(e(Op::Create, Status::Access), ErrorKind::Access);
        assert_eq!(e(Op::Create, Status::Path), ErrorKind::InvalidName);
        assert_eq!(e(Op::Add, Status::Arg), ErrorKind::InvalidArgument);
        assert_eq!(e(Op::Add, Status::NoMem), ErrorKind::NoMemory);
        assert_eq!(e(Op::Add, Status::Sys), ErrorKind::Other);
    }

    #[test]
    fn display() {
        let e = ShrError::new(Op::Create, "orders_17", Status::Exist);
        assert_eq!(e.to_string(), "create orders_17: existence error");
        assert_eq!(
            MapError::TokenMismatch { current: Token(9) }.to_string(),
            "token mismatch (current token 9)"
        );
        assert_eq!(MapError::from(e.clone()).to_string(), e.to_string());
        assert_eq!("42".parse::<Token>(), Ok(Token(42)));
    }
}
