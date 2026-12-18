//! Shared-memory maps (`shared_map`).

use core::mem::ManuallyDrop;
use core::ptr::{self, NonNull};
use std::ffi::CString;
#[cfg(libshr_notify)]
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::buf::{self, Fields, ItemRef, RecvBuf};
use crate::error::{MapError, Op, ShrError, Status, Token};
use crate::kind::Metrics;
use crate::queue::{c_name, not_foreign};
use crate::sys;
use crate::types::Type;

/// What a map with a size limit does when an add or put needs more memory
/// than the limit allows.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum WhenFull {
    /// Evict the least recently written entries to make room.
    #[default]
    Evict,
    /// Refuse the write ([`MapError::Full`]) and leave the map unchanged.
    Fail,
}

/// A map value with its state token, borrowing the [`RecvBuf`] it was read
/// into.
#[derive(Debug, Clone, Copy)]
pub struct MapItem<'b> {
    /// The entry's token at the time of the read.
    pub token: Token,
    /// The value. Its `timestamp` is always `None`.
    pub value: ItemRef<'b>,
}

/// A handle on a shared-memory map.
///
/// Keys and values are byte strings of at least one byte. A value is a
/// plain item or a vector of typed fields, as on a queue. Every entry
/// carries a [`Token`] that changes with each write, which makes
/// [`Map::update`] and [`Map::delete`] compare-and-swap operations.
///
/// # Threads
///
/// `Map` is `Send` and `Sync`, for the same reasons as
/// [`Queue`](crate::Queue): libshr 0.20.0 documents concurrent use of one
/// handle, given per-thread buffers (each call here uses its own) and no
/// concurrent close or destroy (both need ownership).
///
/// # Closing and destroying
///
/// Dropping a handle closes it. Only [`Map::destroy`] removes the map.
#[derive(Debug)]
pub struct Map {
    raw: NonNull<sys::shr_map_s>,
    name: String,
    read_only: bool,
}

// SAFETY: a libshr handle has no thread affinity.
unsafe impl Send for Map {}
// SAFETY: libshr 0.20.0 documents concurrent use of one handle by any
// number of threads, given per-thread buffers and no concurrent close or
// destroy. Every `&self` method uses a buffer it owns or holds by `&mut`;
// close and destroy need ownership of the handle.
unsafe impl Sync for Map {}

impl Map {
    /// Creates a map that evicts when full, and opens it.
    ///
    /// `max_size` is the memory limit in bytes: 0 for none, otherwise a
    /// multiple of 4096.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::AlreadyExists`](crate::ErrorKind) if the name is taken;
    /// `SH_ERR_ARG` for a size that is not a multiple of 4096.
    pub fn create(name: &str, max_size: usize) -> Result<Self, ShrError> {
        Self::create_with(name, max_size, WhenFull::Evict)
    }

    /// Creates a map, choosing what it does at its size limit.
    ///
    /// # Errors
    ///
    /// As [`Map::create`]. `SH_ERR_NOSUPPORT` for [`WhenFull::Fail`] when
    /// the libshr this crate was built against cannot do it.
    pub fn create_with(name: &str, max_size: usize, when_full: WhenFull) -> Result<Self, ShrError> {
        let cname = c_name(Op::Create, name)?;
        let mut raw: *mut sys::shr_map_s = ptr::null_mut();
        #[cfg(libshr_when_full)]
        let status = {
            let mode = match when_full {
                WhenFull::Evict => sys::SM_EVICT_WHEN_FULL,
                WhenFull::Fail => sys::SM_FAIL_WHEN_FULL,
            };
            // SAFETY: `raw` is a valid out-pointer and `cname` a
            // NUL-terminated string that outlives the call.
            unsafe { sys::shr_map_create_mode(&raw mut raw, cname.as_ptr(), max_size, mode) }
        };
        #[cfg(not(libshr_when_full))]
        let status = {
            if when_full == WhenFull::Fail {
                return Err(ShrError::new(Op::Create, name, Status::NoSupport));
            }
            // SAFETY: as above.
            unsafe { sys::shr_map_create(&raw mut raw, cname.as_ptr(), max_size) }
        };
        Self::from_raw(Op::Create, name, false, status, raw)
    }

    /// Opens an existing map for reading and writing.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::NotFound`](crate::ErrorKind) if there is no such name,
    /// [`ErrorKind::WrongKind`](crate::ErrorKind) if it is not a map.
    pub fn open(name: &str) -> Result<Self, ShrError> {
        let cname = c_name(Op::Open, name)?;
        not_foreign(name, Self::is_valid(name))?;
        let mut raw: *mut sys::shr_map_s = ptr::null_mut();
        // SAFETY: as in `create_with`.
        let status = unsafe { sys::shr_map_open(&raw mut raw, cname.as_ptr()) };
        Self::from_raw(Op::Open, name, false, status, raw)
    }

    /// Opens an existing map read-only: every call that would change it
    /// fails with [`MapError::ReadOnly`], and [`Map::destroy`] is refused.
    ///
    /// This guards against mistakes, not against a hostile process: the
    /// mode belongs to the handle, and any process that can open the map
    /// can open it for writing.
    ///
    /// # Errors
    ///
    /// As [`Map::open`].
    #[cfg(libshr_ro_open)]
    pub fn open_read_only(name: &str) -> Result<Self, ShrError> {
        let cname = c_name(Op::Open, name)?;
        not_foreign(name, Self::is_valid(name))?;
        let mut raw: *mut sys::shr_map_s = ptr::null_mut();
        // SAFETY: as in `create_with`.
        let status =
            unsafe { sys::shr_map_open_mode(&raw mut raw, cname.as_ptr(), sys::SM_READ_ONLY) };
        Self::from_raw(Op::Open, name, true, status, raw)
    }

    fn from_raw(
        op: Op,
        name: &str,
        read_only: bool,
        status: sys::sh_status_e,
        raw: *mut sys::shr_map_s,
    ) -> Result<Self, ShrError> {
        match NonNull::new(raw) {
            Some(raw) if status == sys::SH_OK => Ok(Self {
                raw,
                name: name.to_owned(),
                read_only,
            }),
            Some(_) => {
                let mut raw = raw;
                // SAFETY: `raw` is a live handle nothing else refers to.
                unsafe { sys::shr_map_close(&raw mut raw) };
                Err(ShrError::raw(op, name, status))
            }
            None if status == sys::SH_OK => Err(ShrError::new(op, name, Status::State)),
            None => Err(ShrError::raw(op, name, status)),
        }
    }

    /// True if `name` exists in `/dev/shm` and is a map this libshr can
    /// open.
    #[must_use]
    pub fn is_valid(name: &str) -> bool {
        let Ok(cname) = CString::new(name) else {
            return false;
        };
        if name.is_empty() {
            return false;
        }
        // SAFETY: `cname` is a NUL-terminated string; the call only reads
        // the file's header.
        unsafe { sys::shr_map_is_valid(cname.as_ptr()) }
    }

    /// The map's physical name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// True if the handle was opened read-only.
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// What the map does at its size limit. Always [`WhenFull::Evict`] for
    /// a map without a limit, whose writes fail only when the system has no
    /// memory.
    #[must_use]
    pub fn when_full(&self) -> WhenFull {
        #[cfg(libshr_when_full)]
        {
            // SAFETY: the handle is live.
            if unsafe { sys::shr_map_when_full(self.raw.as_ptr()) } == sys::SM_FAIL_WHEN_FULL {
                return WhenFull::Fail;
            }
        }
        WhenFull::Evict
    }

    /// The number of entries.
    #[must_use]
    pub fn count(&self) -> i64 {
        // SAFETY: the handle is live.
        unsafe { sys::shr_map_count(self.raw.as_ptr()) }
    }

    /// The shared memory the map occupies, in bytes: the length of its
    /// file in `/dev/shm`, which libshr extends as the map grows. libshr
    /// 0.20.0 has no call for a map's size or for the bytes in use, so
    /// this is the extent, not the sum of the entries. `None` if the file
    /// cannot be examined.
    #[must_use]
    pub fn size(&self) -> Option<u64> {
        std::fs::metadata(std::path::Path::new(crate::SHM_DIR).join(&self.name))
            .ok()
            .map(|m| m.len())
    }

    /// The entry count and the size, as metrics.
    #[must_use]
    pub fn metrics(&self) -> Metrics {
        Metrics {
            count: self.count(),
            idle: None,
            head_age: None,
            size: self.size(),
        }
    }

    // ---- errors -----------------------------------------------------------

    fn shr(&self, op: Op, status: Status) -> MapError {
        MapError::Shr(ShrError::new(op, &self.name, status))
    }

    /// The result of a write: the entry's new token, or what went wrong.
    fn written(&self, op: Op, item: &sys::sm_item_s) -> Result<Token, MapError> {
        let token = Token(item.token);
        match item.status {
            sys::SH_OK => Ok(token),
            sys::SH_ERR_CONFLICT if op == Op::Add => Err(MapError::Exists { current: token }),
            sys::SH_ERR_CONFLICT => Err(MapError::TokenMismatch { current: token }),
            // A delete or remove on a map with no entries at all is
            // reported as empty rather than as no match.
            sys::SH_ERR_NO_MATCH | sys::SH_ERR_EMPTY => Err(MapError::NotFound),
            sys::SH_ERR_ACCESS if self.read_only => Err(MapError::ReadOnly),
            sys::SH_ERR_NOMEM if self.when_full() == WhenFull::Fail => Err(MapError::Full),
            other => Err(self.shr(op, Status::from_raw(other))),
        }
    }

    fn key_ptr(key: &[u8]) -> *mut u8 {
        // libshr reads the key and never writes it; the parameter is
        // non-const only by omission.
        key.as_ptr().cast_mut()
    }

    fn check_fields(&self, op: Op, fields: &[(Type, &[u8])]) -> Result<(), MapError> {
        if buf::fields_valid(fields) {
            Ok(())
        } else {
            Err(self.shr(op, Status::Arg))
        }
    }

    // ---- writes -----------------------------------------------------------
    //
    // Every libshr write returns the value it replaced in a caller's
    // buffer. These methods use a buffer of their own for that and drop it,
    // so each thread has its own, as libshr requires.

    /// Adds a key that is not in the map, with a plain value of type
    /// [`Type::Obj`]. Returns the new entry's token.
    ///
    /// # Errors
    ///
    /// [`MapError::Exists`], with the existing entry's token, if the key is
    /// present. [`MapError::Full`], [`MapError::ReadOnly`]. `SH_ERR_ARG`
    /// for an empty key or value.
    pub fn add(&self, key: &[u8], value: &[u8]) -> Result<Token, MapError> {
        let mut old = RecvBuf::new();
        let (buffer, size) = old.raw_parts();
        // SAFETY: the handle is live; key and value are live slices that
        // libshr copies (zero lengths are rejected before the pointers are
        // used); `buffer`/`size` satisfy the buffer contract and are used
        // by this call only.
        let item = unsafe {
            sys::shr_map_add(
                self.raw.as_ptr(),
                Self::key_ptr(key),
                key.len(),
                value.as_ptr().cast_mut().cast(),
                value.len(),
                buffer,
                size,
            )
        };
        self.written(Op::Add, &item)
    }

    /// [`Map::add`] with a value made of typed fields. One field makes a
    /// plain value of that field's type; several make a vector whose
    /// overall type is `repr`.
    ///
    /// # Errors
    ///
    /// As [`Map::add`]; `SH_ERR_ARG` also for an empty field list, an empty
    /// field, or a [`Type::Tuple`] field in a multi-field vector.
    pub fn addv(
        &self,
        key: &[u8],
        fields: &[(Type, &[u8])],
        repr: Type,
    ) -> Result<Token, MapError> {
        self.check_fields(Op::Add, fields)?;
        let mut old = RecvBuf::new();
        let (buffer, size) = old.raw_parts();
        let item = buf::with_vector(fields, |vec, count| {
            // SAFETY: as in `add`; `vec` points to `count` initialized
            // fields describing live slices.
            unsafe {
                sys::shr_map_addv(
                    self.raw.as_ptr(),
                    Self::key_ptr(key),
                    key.len(),
                    vec,
                    count,
                    repr.as_raw(),
                    buffer,
                    size,
                )
            }
        });
        self.written(Op::Add, &item)
    }

    /// Sets a key to a plain value of type [`Type::Obj`], whether or not it
    /// is present. Returns the entry's new token.
    ///
    /// # Errors
    ///
    /// [`MapError::Full`], [`MapError::ReadOnly`]. `SH_ERR_ARG` for an
    /// empty key or value.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<Token, MapError> {
        let mut old = RecvBuf::new();
        let (buffer, size) = old.raw_parts();
        // SAFETY: as in `add`.
        let item = unsafe {
            sys::shr_map_put(
                self.raw.as_ptr(),
                Self::key_ptr(key),
                key.len(),
                value.as_ptr().cast_mut().cast(),
                value.len(),
                buffer,
                size,
            )
        };
        self.written(Op::Put, &item)
    }

    /// [`Map::put`] with a value made of typed fields (see [`Map::addv`]).
    ///
    /// # Errors
    ///
    /// As [`Map::put`] and [`Map::addv`].
    pub fn putv(
        &self,
        key: &[u8],
        fields: &[(Type, &[u8])],
        repr: Type,
    ) -> Result<Token, MapError> {
        self.check_fields(Op::Put, fields)?;
        let mut old = RecvBuf::new();
        let (buffer, size) = old.raw_parts();
        let item = buf::with_vector(fields, |vec, count| {
            // SAFETY: as in `addv`.
            unsafe {
                sys::shr_map_putv(
                    self.raw.as_ptr(),
                    Self::key_ptr(key),
                    key.len(),
                    vec,
                    count,
                    repr.as_raw(),
                    buffer,
                    size,
                )
            }
        });
        self.written(Op::Put, &item)
    }

    /// Replaces the value of a key only if the entry still has `token`
    /// (compare-and-swap). Returns the entry's new token.
    ///
    /// # Errors
    ///
    /// [`MapError::TokenMismatch`], with the entry's current token, if it
    /// has been written since. [`MapError::NotFound`], [`MapError::Full`],
    /// [`MapError::ReadOnly`]. `SH_ERR_ARG` for a zero token or an empty
    /// key or value.
    pub fn update(&self, key: &[u8], token: Token, value: &[u8]) -> Result<Token, MapError> {
        let mut old = RecvBuf::new();
        let (buffer, size) = old.raw_parts();
        let token = token.0;
        // SAFETY: as in `add`.
        let item = unsafe {
            sys::shr_map_update(
                self.raw.as_ptr(),
                Self::key_ptr(key),
                key.len(),
                value.as_ptr().cast_mut().cast(),
                value.len(),
                buffer,
                size,
                token,
            )
        };
        self.written(Op::Update, &item)
    }

    /// [`Map::update`] with a value made of typed fields (see
    /// [`Map::addv`]).
    ///
    /// # Errors
    ///
    /// As [`Map::update`] and [`Map::addv`].
    pub fn updatev(
        &self,
        key: &[u8],
        token: Token,
        fields: &[(Type, &[u8])],
        repr: Type,
    ) -> Result<Token, MapError> {
        self.check_fields(Op::Update, fields)?;
        let mut old = RecvBuf::new();
        let (buffer, size) = old.raw_parts();
        let token = token.0;
        let item = buf::with_vector(fields, |vec, count| {
            // SAFETY: as in `addv`.
            unsafe {
                sys::shr_map_updatev(
                    self.raw.as_ptr(),
                    Self::key_ptr(key),
                    key.len(),
                    vec,
                    count,
                    repr.as_raw(),
                    buffer,
                    size,
                    token,
                )
            }
        });
        self.written(Op::Update, &item)
    }

    /// Removes a key only if the entry still has `token` (compare-and-swap).
    ///
    /// # Errors
    ///
    /// [`MapError::TokenMismatch`], with the entry's current token, if it
    /// has been written since. [`MapError::NotFound`],
    /// [`MapError::ReadOnly`]. `SH_ERR_ARG` for a zero token.
    pub fn delete(&self, key: &[u8], token: Token) -> Result<(), MapError> {
        let mut old = RecvBuf::new();
        let (buffer, size) = old.raw_parts();
        let token = token.0;
        // SAFETY: as in `add`.
        let item = unsafe {
            sys::shr_map_delete(
                self.raw.as_ptr(),
                Self::key_ptr(key),
                key.len(),
                buffer,
                size,
                token,
            )
        };
        self.written(Op::Delete, &item).map(|_| ())
    }

    /// Removes a key whatever its token.
    ///
    /// # Errors
    ///
    /// [`MapError::NotFound`], [`MapError::ReadOnly`].
    pub fn remove(&self, key: &[u8]) -> Result<(), MapError> {
        let mut old = RecvBuf::new();
        let (buffer, size) = old.raw_parts();
        // SAFETY: as in `add`.
        let item = unsafe {
            sys::shr_map_remove(
                self.raw.as_ptr(),
                Self::key_ptr(key),
                key.len(),
                buffer,
                size,
            )
        };
        self.written(Op::Remove, &item).map(|_| ())
    }

    // ---- reads ------------------------------------------------------------

    /// Reads the value of a key into `buf`. `None` if the key is not in
    /// the map.
    ///
    /// # Errors
    ///
    /// `SH_ERR_ARG` for an empty key; otherwise libshr's status.
    pub fn get<'b>(
        &self,
        key: &[u8],
        buf: &'b mut RecvBuf,
    ) -> Result<Option<MapItem<'b>>, ShrError> {
        let (buffer, size) = buf.raw_parts();
        // SAFETY: the handle is live; the key is a live slice; `buffer` and
        // `size` point into `buf`, which satisfies the buffer contract and
        // is held exclusively.
        let item = unsafe {
            sys::shr_map_get(
                self.raw.as_ptr(),
                Self::key_ptr(key),
                key.len(),
                buffer,
                size,
            )
        };
        match item.status {
            sys::SH_OK => {}
            // An empty map answers "empty" instead of "no match".
            sys::SH_ERR_NO_MATCH | sys::SH_ERR_EMPTY => return Ok(None),
            other => return Err(ShrError::raw(Op::Get, &self.name, other)),
        }
        let value = self.value(Op::Get, buf, &item)?;
        Ok(Some(MapItem {
            token: Token(item.token),
            value,
        }))
    }

    fn value<'b>(
        &self,
        op: Op,
        buf: &'b RecvBuf,
        item: &sys::sm_item_s,
    ) -> Result<ItemRef<'b>, ShrError> {
        // SAFETY: libshr returned SH_OK with a value for a call given
        // `buf`, so the vector it reports was written by that call.
        let fields = unsafe { Fields::new(buf, item.vector, item.vcount) }
            .ok_or_else(|| ShrError::new(op, &self.name, Status::Bounds))?;
        Ok(ItemRef {
            ty: Type::from_raw(item.type_),
            fields,
            timestamp: None,
        })
    }

    /// Starts a scan of the entries whose keys begin with `prefix` (all
    /// entries for an empty prefix). See [`Scan`].
    #[cfg(libshr_key_scan)]
    #[must_use]
    pub fn scan(&self, prefix: &[u8]) -> Scan<'_> {
        Scan {
            map: self,
            prefix: prefix.to_vec(),
            cursor: 0,
            after: 0,
            keys_only: false,
            done: false,
        }
    }

    // ---- change notification ---------------------------------------------

    /// The count of changes made to the map: every add, put, update,
    /// delete, remove and eviction, and every [`Map::wake`]. The count
    /// wraps, so compare it only for equality, and pass it to
    /// [`Map::wait`].
    #[cfg(libshr_notify)]
    #[must_use]
    pub fn changes(&self) -> i64 {
        // SAFETY: the handle is live.
        unsafe { sys::shr_map_changes(self.raw.as_ptr()) }
    }

    /// A token below every entry not yet published. A reader that takes
    /// the mark before a scan and passes it to [`Scan::after`] on its next
    /// scan misses no write.
    #[cfg(libshr_notify)]
    #[must_use]
    pub fn mark(&self) -> Token {
        // SAFETY: the handle is live.
        Token(unsafe { sys::shr_map_mark(self.raw.as_ptr()) })
    }

    /// Waits until the change count differs from `seen` (a value from
    /// [`Map::changes`]), or for `timeout`. Returns at once if it differs
    /// already. `true` means the map changed; `false` means the time ran
    /// out. `None` waits without limit: only [`Map::wake`] or a change
    /// ends it.
    ///
    /// The wait sleeps in the kernel and holds nothing other calls wait
    /// for; other threads may use the same handle meanwhile.
    ///
    /// # Errors
    ///
    /// `SH_ERR_SYS` if the underlying futex call fails.
    #[cfg(libshr_notify)]
    pub fn wait(&self, seen: i64, timeout: Option<Duration>) -> Result<bool, ShrError> {
        let mut ts = timeout.map(buf::timespec);
        let ts_ptr = ts.as_mut().map_or(ptr::null_mut(), |t| &raw mut *t);
        // SAFETY: the handle is live; `ts_ptr` is null or points to a valid
        // timespec that outlives the call.
        let status = unsafe { sys::shr_map_wait(self.raw.as_ptr(), seen, ts_ptr) };
        match status {
            sys::SH_OK => Ok(true),
            sys::SH_ERR_EMPTY => Ok(false),
            other => Err(ShrError::raw(Op::Wait, &self.name, other)),
        }
    }

    /// Counts a change without making one, which ends every [`Map::wait`]
    /// on this map, in every process. Works on a read-only handle.
    ///
    /// # Errors
    ///
    /// libshr's status.
    #[cfg(libshr_notify)]
    pub fn wake(&self) -> Result<(), ShrError> {
        // SAFETY: the handle is live.
        let status = unsafe { sys::shr_map_wake(self.raw.as_ptr()) };
        if status == sys::SH_OK {
            Ok(())
        } else {
            Err(ShrError::raw(Op::Wait, &self.name, status))
        }
    }

    // ---- end of life ------------------------------------------------------

    /// Closes the handle, reporting libshr's status. Dropping the handle
    /// does the same and ignores the status.
    ///
    /// # Errors
    ///
    /// libshr's status.
    pub fn close(self) -> Result<(), ShrError> {
        let mut this = ManuallyDrop::new(self);
        let name = core::mem::take(&mut this.name);
        let mut raw = this.raw.as_ptr();
        // SAFETY: the handle is live and owned; `this` is never dropped,
        // so it is not closed twice.
        let status = unsafe { sys::shr_map_close(&raw mut raw) };
        if status == sys::SH_OK {
            Ok(())
        } else {
            Err(ShrError::raw(Op::Close, &name, status))
        }
    }

    /// Destroys the map: unlinks it from `/dev/shm` and releases the
    /// handle. The handle is released whatever the outcome.
    ///
    /// # Errors
    ///
    /// `SH_ERR_ACCESS` through a read-only handle (the map is left in
    /// place); otherwise libshr's status.
    pub fn destroy(self) -> Result<(), ShrError> {
        let mut this = ManuallyDrop::new(self);
        let name = core::mem::take(&mut this.name);
        let mut raw = this.raw.as_ptr();
        // SAFETY: the handle is live and owned; `this` is never dropped.
        let status = unsafe { sys::shr_map_destroy(&raw mut raw) };
        if !raw.is_null() {
            // A refused destroy (read-only handle) leaves the handle open.
            // SAFETY: `raw` is still the live handle; this is its only
            // close.
            unsafe { sys::shr_map_close(&raw mut raw) };
        }
        if status == sys::SH_OK {
            Ok(())
        } else {
            Err(ShrError::raw(Op::Destroy, &name, status))
        }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        let mut raw = self.raw.as_ptr();
        // SAFETY: the handle is live, and `&mut self` in drop means no
        // other thread is using it. Close never destroys the map.
        unsafe { sys::shr_map_close(&raw mut raw) };
    }
}

/// One entry of a scan, borrowing the [`RecvBuf`] it was read into.
#[cfg(libshr_key_scan)]
#[derive(Debug, Clone, Copy)]
pub struct ScanEntry<'b> {
    /// The entry's key.
    pub key: &'b [u8],
    /// The entry's token.
    pub token: Token,
    /// The value's type.
    pub ty: Type,
    /// The number of fields in the value.
    pub field_count: usize,
    /// The stored length of the value in bytes. For a vector value this
    /// includes libshr's per-field headers and padding.
    pub value_len: usize,
    /// The value; `None` in a keys-only scan.
    pub value: Option<ItemRef<'b>>,
}

/// A scan in progress. Made by [`Map::scan`].
///
/// ```no_run
/// # fn main() -> Result<(), shr::ShrError> {
/// let map = shr::Map::open("board_1234")?;
/// let mut buf = shr::RecvBuf::new();
/// let mut scan = map.scan(b"task/");
/// while let Some(entry) = scan.next(&mut buf)? {
///     println!("{:?} token {}", entry.key, entry.token);
/// }
/// # Ok(()) }
/// ```
///
/// The scan does not hold the map between calls. A key present for the
/// whole scan is returned at least once, with a value it had during the
/// scan; a key added or removed meanwhile may or may not be returned; and
/// a key may be returned twice if the map's index grows during the scan.
/// Keys come in no useful order.
#[cfg(libshr_key_scan)]
#[derive(Debug)]
pub struct Scan<'m> {
    map: &'m Map,
    prefix: Vec<u8>,
    cursor: u64,
    after: i64,
    keys_only: bool,
    done: bool,
}

#[cfg(libshr_key_scan)]
impl Scan<'_> {
    /// Returns only entries written after `token` (see [`Map::mark`]).
    #[must_use]
    pub const fn after(mut self, token: Token) -> Self {
        self.after = token.0;
        self
    }

    /// Returns keys, tokens, types and lengths without copying values.
    #[must_use]
    pub const fn keys_only(mut self, on: bool) -> Self {
        self.keys_only = on;
        self
    }

    /// The next entry, read into `buf`; `None` when the scan is finished
    /// (and on every call after that).
    ///
    /// # Errors
    ///
    /// libshr's status. After `SH_ERR_NOMEM` the scan has not moved and
    /// the call may be repeated.
    pub fn next<'b>(&mut self, buf: &'b mut RecvBuf) -> Result<Option<ScanEntry<'b>>, ShrError> {
        if self.done {
            return Ok(None);
        }
        let name = &self.map.name;
        let after = self.after;
        let prefix = if self.prefix.is_empty() {
            ptr::null_mut()
        } else {
            self.prefix.as_ptr().cast_mut()
        };
        let flags = if self.keys_only {
            sys::SM_SCAN_KEYS_ONLY
        } else {
            0
        };
        let (buffer, size) = buf.raw_parts();
        // SAFETY: the handle is live for `'m`; the cursor is a valid
        // in/out word owned by this scan; the prefix is null with length 0
        // or a live slice libshr only reads; `buffer`/`size` point into
        // `buf`, which satisfies the buffer contract and is held
        // exclusively.
        let item = unsafe {
            sys::shr_map_scan(
                self.map.raw.as_ptr(),
                &raw mut self.cursor,
                prefix,
                self.prefix.len(),
                after,
                flags,
                buffer,
                size,
            )
        };
        match item.status {
            sys::SH_OK => {}
            sys::SH_ERR_EMPTY => {
                self.done = true;
                return Ok(None);
            }
            other => return Err(ShrError::raw(Op::Scan, name, other)),
        }
        let buf: &'b RecvBuf = buf;
        let corrupt = || ShrError::new(Op::Scan, name, Status::Bounds);
        // SAFETY: libshr returned SH_OK for a scan given `buf`, having
        // copied the key to `item.key`.
        let key =
            unsafe { buf.slice(item.key.cast_const().cast(), item.klength) }.ok_or_else(corrupt)?;
        let value = if self.keys_only || item.vector.is_null() {
            None
        } else {
            Some(self.map.value(Op::Scan, buf, &item)?)
        };
        Ok(Some(ScanEntry {
            key,
            token: Token(item.token),
            ty: Type::from_raw(item.type_),
            field_count: usize::try_from(item.vcount).unwrap_or(0),
            value_len: item.vlength,
            value,
        }))
    }
}
