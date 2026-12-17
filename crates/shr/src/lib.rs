//! Safe Rust interface to libshr: shared-memory queues and maps that
//! processes on one host use to exchange data.
//!
//! - [`Queue`] and [`Map`] are handles on objects in `/dev/shm`. Dropping
//!   a handle closes it; destroying an object is always an explicit call.
//! - Data read from an object lands in a [`RecvBuf`] and is seen through an
//!   [`ItemRef`] that borrows it, so an item can be inspected or forwarded
//!   ([`Queue::forward`]) without being copied again.
//! - [`ObjectKind`] is the one trait a kind of object implements;
//!   [`KINDS`] lists the kinds, as object-safe [`DynKind`] values, for code
//!   that chooses a kind by name.
//! - [`name_exists`] is the kind-agnostic check that a name is free: all
//!   kinds share the `/dev/shm` namespace.
//!
//! Handles are `Send` and `Sync`: libshr 0.20.0 supports any number of
//! threads on one handle. See [`Queue`] for the conditions and how the
//! types enforce them.
//!
//! Some calls exist only when the libshr this crate was built against
//! provides them, and are compiled under a `cfg` that the build script
//! sets: [`Queue::head`] (`libshr_q_head`), [`Map::scan`]
//! (`libshr_key_scan`), [`Map::wait`] (`libshr_notify`),
//! [`Map::open_read_only`] (`libshr_ro_open`). [`WhenFull::Fail`] needs
//! `libshr_when_full`. libshr 0.20.0 provides all of them.
#![allow(unsafe_code)]

#[cfg(not(target_os = "linux"))]
compile_error!("shr supports Linux only: libshr objects live in /dev/shm");

use libshr_sys as sys;

mod buf;
mod error;
mod kind;
mod map;
mod options;
mod queue;
#[cfg(feature = "testing")]
pub mod testing;
mod types;

pub use buf::{FieldIter, Fields, Item, ItemRef, RecvBuf};
pub use error::{ErrorKind, MapError, Op, ShrError, Status, Token};
pub use kind::{
    AnyOptions, DynKind, Erased, KINDS, MapKind, Metrics, NAME_MAX, ObjectKind, QueueKind, SHM_DIR,
    destroy, is_valid_name, kind_by_name, kind_of, name_exists, shm_path,
};
pub use map::{Map, MapItem, WhenFull};
#[cfg(libshr_key_scan)]
pub use map::{Scan, ScanEntry};
pub use options::{MapOptions, OptionError, QueueOptions, parse_duration, parse_size};
#[cfg(libshr_q_head)]
pub use queue::Head;
pub use queue::Queue;
pub use types::{Mode, Type};

/// The version of libshr this crate was built against (for `--version`).
pub const LIBSHR_VERSION: &str = sys::VERSION;
