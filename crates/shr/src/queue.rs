//! Shared-memory queues (`shared_q`).

use core::ffi::c_int;
use core::mem::ManuallyDrop;
use core::ptr::{self, NonNull};
use std::ffi::CString;
use std::time::{Duration, SystemTime};

use crate::buf::{self, Fields, ItemRef, RecvBuf};
use crate::error::{Op, ShrError, Status};
use crate::kind::Metrics;
use crate::sys;
use crate::types::{Mode, Type};

/// The name as libshr takes it, or the error libshr would give for a name
/// it cannot be given at all (one with an embedded NUL).
pub(crate) fn c_name(op: Op, name: &str) -> Result<CString, ShrError> {
    CString::new(name).map_err(|_| ShrError::new(op, name, Status::Path))
}

/// Refuses, before libshr maps it, a name that exists but is not an object
/// of the kind being opened (`valid` is that kind's validity check).
///
/// libshr would refuse it too, with the same status, but only after
/// mapping the file read-write, and on some of its failure paths for a
/// file that is no libshr object at all it does not release the file
/// descriptor. The validity check maps the header read-only and releases
/// everything.
pub(crate) fn not_foreign(name: &str, valid: bool) -> Result<(), ShrError> {
    if !valid && crate::kind::name_exists(name) {
        return Err(ShrError::new(Op::Open, name, Status::State));
    }
    Ok(())
}

/// A handle on a shared-memory queue.
///
/// # Threads
///
/// `Queue` is `Send` and `Sync`. libshr 0.20.0 documents (README, "Threads
/// and handles"; `shared_q.h`) that a handle may be used by any number of
/// threads at once, on three conditions, each of which this type enforces
/// statically:
///
/// - *each thread has its own buffer*: the buffer is a separate
///   [`RecvBuf`], taken by `&mut`;
/// - *the handle is closed only after every other thread has finished with
///   it*: closing happens in `Drop`, which needs ownership;
/// - *likewise for destroy*: [`Queue::destroy`] takes `self`.
///
/// Sharing has one cost: while any thread is blocked in a timed call, the
/// handle keeps the old mappings made as the queue's memory grew. That is
/// address space only, released when the handle is next idle. A thread that
/// blocks for long periods on a queue that grows a great deal may prefer a
/// handle of its own, which is cheap (one `mmap`).
///
/// # Closing and destroying
///
/// Dropping a handle closes it and leaves the queue in `/dev/shm`. Only
/// [`Queue::destroy`] (or [`destroy`](crate::destroy) by name) removes it.
#[derive(Debug)]
pub struct Queue {
    raw: NonNull<sys::shr_q_s>,
    name: String,
    mode: Mode,
}

// SAFETY: a libshr handle has no thread affinity; it is heap memory plus
// mappings of a shared-memory file.
unsafe impl Send for Queue {}
// SAFETY: libshr 0.20.0 documents concurrent use of one handle by any
// number of threads as supported, given per-thread buffers and no
// concurrent close or destroy. Every `&self` method passes only buffers it
// owns or holds by `&mut`; close and destroy need ownership of the handle.
unsafe impl Sync for Queue {}

impl Queue {
    /// Creates a queue and opens it.
    ///
    /// `max_depth` is the number of items at which adds are refused (or,
    /// for the timed forms, wait); 0 means no limit.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::AlreadyExists`](crate::ErrorKind) if anything with that
    /// name exists in `/dev/shm`, whatever its kind; otherwise libshr's
    /// status.
    pub fn create(name: &str, max_depth: u32, mode: Mode) -> Result<Self, ShrError> {
        let cname = c_name(Op::Create, name)?;
        let mut raw: *mut sys::shr_q_s = ptr::null_mut();
        // SAFETY: `raw` is a valid out-pointer and `cname` a NUL-terminated
        // string that outlives the call; libshr copies the name.
        let status =
            unsafe { sys::shr_q_create(&raw mut raw, cname.as_ptr(), max_depth, mode.as_raw()) };
        Self::from_raw(Op::Create, name, mode, status, raw)
    }

    /// Opens an existing queue.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::NotFound`](crate::ErrorKind) if there is no such name,
    /// [`ErrorKind::WrongKind`](crate::ErrorKind) if it is not a queue.
    pub fn open(name: &str, mode: Mode) -> Result<Self, ShrError> {
        let cname = c_name(Op::Open, name)?;
        not_foreign(name, Self::is_valid(name))?;
        let mut raw: *mut sys::shr_q_s = ptr::null_mut();
        // SAFETY: as in `create`.
        let status = unsafe { sys::shr_q_open(&raw mut raw, cname.as_ptr(), mode.as_raw()) };
        Self::from_raw(Op::Open, name, mode, status, raw)
    }

    fn from_raw(
        op: Op,
        name: &str,
        mode: Mode,
        status: sys::sh_status_e,
        raw: *mut sys::shr_q_s,
    ) -> Result<Self, ShrError> {
        match NonNull::new(raw) {
            Some(raw) if status == sys::SH_OK => Ok(Self {
                raw,
                name: name.to_owned(),
                mode,
            }),
            Some(_) => {
                // libshr frees and clears the handle on every failure path;
                // if a future version does not, release it here.
                let mut raw = raw;
                // SAFETY: `raw` is a live handle nothing else refers to.
                unsafe { sys::shr_q_close(&raw mut raw) };
                Err(ShrError::raw(op, name, status))
            }
            None if status == sys::SH_OK => Err(ShrError::new(op, name, Status::State)),
            None => Err(ShrError::raw(op, name, status)),
        }
    }

    /// True if `name` exists in `/dev/shm` and is a queue this libshr can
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
        // the file's header through a private read-only mapping.
        unsafe { sys::shr_q_is_valid(cname.as_ptr()) }
    }

    /// The queue's physical name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The mode the handle was opened with.
    #[must_use]
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    fn check(&self, op: Op, status: sys::sh_status_e) -> Result<(), ShrError> {
        if status == sys::SH_OK {
            Ok(())
        } else {
            Err(ShrError::raw(op, &self.name, status))
        }
    }

    fn invalid(&self, op: Op) -> ShrError {
        ShrError::new(op, &self.name, Status::Arg)
    }

    // ---- adding -----------------------------------------------------------

    /// Adds a plain item of type [`Type::Obj`], without blocking.
    ///
    /// # Errors
    ///
    /// [`ShrError::is_full`] if the queue is at its maximum depth.
    /// `SH_ERR_ARG` for an empty item; `SH_ERR_STATE` if the handle cannot
    /// write.
    pub fn add(&self, data: &[u8]) -> Result<(), ShrError> {
        // SAFETY: the handle is live; libshr reads `data.len()` bytes from
        // the pointer and does not keep or write through it (the parameter
        // is non-const only by omission). An empty slice is rejected by
        // libshr on its length before the pointer is used.
        let status = unsafe {
            sys::shr_q_add(
                self.raw.as_ptr(),
                data.as_ptr().cast_mut().cast(),
                data.len(),
            )
        };
        self.check(Op::Add, status)
    }

    /// Adds a plain item, waiting up to `timeout` for room in a queue that
    /// is at its maximum depth. Returns `false` if there was still no room.
    ///
    /// # Errors
    ///
    /// As [`Queue::add`], except that a full queue is `Ok(false)`.
    pub fn add_timeout(&self, data: &[u8], timeout: Duration) -> Result<bool, ShrError> {
        let mut ts = buf::timespec(timeout);
        // SAFETY: as in `add`; `ts` is a valid timespec for the call.
        let status = unsafe {
            sys::shr_q_add_timedwait(
                self.raw.as_ptr(),
                data.as_ptr().cast_mut().cast(),
                data.len(),
                &raw mut ts,
            )
        };
        self.timed(status)
    }

    /// Adds an item made of typed fields, without blocking.
    ///
    /// With one field, the item is a plain item of that field's type and
    /// `repr` is not stored. With several, it is a vector item whose
    /// overall type is `repr`.
    ///
    /// # Errors
    ///
    /// [`ShrError::is_full`] if the queue is at its maximum depth.
    /// `SH_ERR_ARG` if `fields` is empty, a field is empty, or a field of a
    /// multi-field vector has type [`Type::Tuple`].
    pub fn addv(&self, fields: &[(Type, &[u8])], repr: Type) -> Result<(), ShrError> {
        if !buf::fields_valid(fields) {
            return Err(self.invalid(Op::Add));
        }
        let status = buf::with_vector(fields, |vec, count| {
            // SAFETY: `vec` points to `count` initialized fields whose
            // `base`/`len` describe live slices; libshr copies the data and
            // keeps no pointer.
            unsafe { sys::shr_q_addv(self.raw.as_ptr(), vec, count, repr.as_raw()) }
        });
        self.check(Op::Add, status)
    }

    /// [`Queue::addv`], waiting up to `timeout` for room. Returns `false`
    /// if there was still no room.
    ///
    /// # Errors
    ///
    /// As [`Queue::addv`], except that a full queue is `Ok(false)`.
    pub fn addv_timeout(
        &self,
        fields: &[(Type, &[u8])],
        repr: Type,
        timeout: Duration,
    ) -> Result<bool, ShrError> {
        if !buf::fields_valid(fields) {
            return Err(self.invalid(Op::Add));
        }
        let mut ts = buf::timespec(timeout);
        let status = buf::with_vector(fields, |vec, count| {
            // SAFETY: as in `addv`; `ts` is a valid timespec for the call.
            unsafe {
                sys::shr_q_addv_timedwait(self.raw.as_ptr(), vec, count, repr.as_raw(), &raw mut ts)
            }
        });
        self.timed(status)
    }

    /// Adds a copy of an item read from another queue (or a map), keeping
    /// its type and vector layout, without blocking. The item's fields are
    /// handed to libshr as they lie in the receive buffer: nothing is
    /// copied or allocated on the way.
    ///
    /// # Errors
    ///
    /// As [`Queue::addv`].
    pub fn forward(&self, item: &ItemRef<'_>) -> Result<(), ShrError> {
        let (vec, count) = self.forwardable(&item.fields)?;
        // SAFETY: `Fields` guarantees `vec` points to `count` fields whose
        // type, length and base are initialized and whose data lies in a
        // buffer borrowed for the length of this call; libshr reads only
        // those three members.
        let status = unsafe { sys::shr_q_addv(self.raw.as_ptr(), vec, count, item.ty.as_raw()) };
        self.check(Op::Add, status)
    }

    /// [`Queue::forward`], waiting up to `timeout` for room. Returns
    /// `false` if there was still no room.
    ///
    /// # Errors
    ///
    /// As [`Queue::addv_timeout`].
    pub fn forward_timeout(&self, item: &ItemRef<'_>, timeout: Duration) -> Result<bool, ShrError> {
        let (vec, count) = self.forwardable(&item.fields)?;
        let mut ts = buf::timespec(timeout);
        // SAFETY: as in `forward`; `ts` is a valid timespec for the call.
        let status = unsafe {
            sys::shr_q_addv_timedwait(self.raw.as_ptr(), vec, count, item.ty.as_raw(), &raw mut ts)
        };
        self.timed(status)
    }

    /// The raw vector of `fields`, if libshr will accept every field.
    fn forwardable(&self, fields: &Fields<'_>) -> Result<(*mut sys::sh_vec_s, c_int), ShrError> {
        let many = fields.len() > 1;
        if fields
            .iter()
            .any(|(t, b)| b.is_empty() || (many && t == Type::Tuple))
        {
            return Err(self.invalid(Op::Add));
        }
        Ok(fields.as_raw())
    }

    /// `Ok(true)` for success, `Ok(false)` for a timed add that found the
    /// queue still full.
    fn timed(&self, status: sys::sh_status_e) -> Result<bool, ShrError> {
        match status {
            sys::SH_OK => Ok(true),
            sys::SH_ERR_LIMIT => Ok(false),
            other => Err(ShrError::raw(Op::Add, &self.name, other)),
        }
    }

    // ---- removing ---------------------------------------------------------

    /// Removes the next item, if there is one, without blocking.
    ///
    /// # Errors
    ///
    /// `SH_ERR_STATE` if the handle cannot read.
    pub fn remove<'b>(&self, buf: &'b mut RecvBuf) -> Result<Option<ItemRef<'b>>, ShrError> {
        let (buffer, size) = buf.raw_parts();
        // SAFETY: the handle is live; `buffer`/`size` point into `buf`,
        // which satisfies libshr's buffer contract (null with size 0, or a
        // malloc block of that size) and is held exclusively.
        let item = unsafe { sys::shr_q_remove(self.raw.as_ptr(), buffer, size) };
        self.item(buf, &item)
    }

    /// Removes the next item, waiting up to `timeout` for one to arrive.
    /// Returns `None` if none did.
    ///
    /// The returned item borrows `buf` until the buffer is next used.
    ///
    /// # Errors
    ///
    /// `SH_ERR_STATE` if the handle cannot read.
    pub fn remove_timeout<'b>(
        &self,
        buf: &'b mut RecvBuf,
        timeout: Duration,
    ) -> Result<Option<ItemRef<'b>>, ShrError> {
        let mut ts = buf::timespec(timeout);
        let (buffer, size) = buf.raw_parts();
        // SAFETY: as in `remove`; `ts` is a valid timespec for the call.
        let item =
            unsafe { sys::shr_q_remove_timedwait(self.raw.as_ptr(), buffer, size, &raw mut ts) };
        self.item(buf, &item)
    }

    fn item<'b>(
        &self,
        buf: &'b RecvBuf,
        item: &sys::sq_item_s,
    ) -> Result<Option<ItemRef<'b>>, ShrError> {
        match item.status {
            sys::SH_OK => {}
            sys::SH_ERR_EMPTY => return Ok(None),
            other => return Err(ShrError::raw(Op::Remove, &self.name, other)),
        }
        // SAFETY: libshr returned SH_OK for a call given `buf`, so the
        // vector it reports was written by that call.
        let fields = unsafe { Fields::new(buf, item.vector, item.vcount) }
            .ok_or_else(|| ShrError::new(Op::Remove, &self.name, Status::Bounds))?;
        // The timestamp is the first two words of the buffer.
        let timestamp = if item.timestamp.is_null()
            || item.timestamp.cast::<core::ffi::c_void>() != item.buffer
            || buf.capacity() < size_of::<libc::timespec>()
        {
            None
        } else {
            // SAFETY: the pointer is the start of the buffer, which holds
            // at least a timespec that libshr copied in; an unaligned read
            // makes no assumption about malloc's alignment.
            buf::system_time(unsafe { item.timestamp.read_unaligned() })
        };
        Ok(Some(ItemRef {
            ty: Type::from_raw(item.type_),
            fields,
            timestamp,
        }))
    }

    // ---- state and settings -----------------------------------------------

    /// The number of items on the queue.
    #[must_use]
    pub fn count(&self) -> i64 {
        // SAFETY: the handle is live.
        unsafe { sys::shr_q_count(self.raw.as_ptr()) }
    }

    /// Sets whether items older than the time limit (or, with a target
    /// delay, items the delay algorithm selects) are dropped when they
    /// reach the front, instead of being delivered. Off at creation.
    ///
    /// # Errors
    ///
    /// libshr's status.
    pub fn set_discard(&self, on: bool) -> Result<(), ShrError> {
        // SAFETY: the handle is live.
        self.check(Op::Set, unsafe {
            sys::shr_q_discard(self.raw.as_ptr(), on)
        })
    }

    /// True if expired items are discarded.
    #[must_use]
    pub fn discard(&self) -> bool {
        // SAFETY: the handle is live.
        unsafe { sys::shr_q_will_discard(self.raw.as_ptr()) }
    }

    /// Turns adaptive LIFO on or off: at or above the level
    /// ([`Queue::set_level`]) newly added items are served first.
    ///
    /// # Errors
    ///
    /// libshr's status.
    pub fn set_limit_lifo(&self, on: bool) -> Result<(), ShrError> {
        // SAFETY: the handle is live.
        self.check(Op::Set, unsafe {
            sys::shr_q_limit_lifo(self.raw.as_ptr(), on)
        })
    }

    /// True if adaptive LIFO is on.
    #[must_use]
    pub fn limit_lifo(&self) -> bool {
        // SAFETY: the handle is live.
        unsafe { sys::shr_q_will_lifo(self.raw.as_ptr()) }
    }

    /// Sets the target delay and turns on the CoDel algorithm. libshr also
    /// turns on discard ([`Queue::set_discard`]).
    ///
    /// # Errors
    ///
    /// libshr's status.
    pub fn set_target_delay(&self, delay: Duration) -> Result<(), ShrError> {
        let ts = buf::timespec(delay);
        // SAFETY: the handle is live.
        let status = unsafe { sys::shr_q_target_delay(self.raw.as_ptr(), ts.tv_sec, ts.tv_nsec) };
        self.check(Op::Set, status)
    }

    /// Sets the depth at which a level event is raised and above which
    /// adaptive LIFO applies. Must be greater than 0.
    ///
    /// # Errors
    ///
    /// `SH_ERR_ARG` for 0 or a value above `i32::MAX`.
    pub fn set_level(&self, level: u32) -> Result<(), ShrError> {
        let level = c_int::try_from(level).map_err(|_| self.invalid(Op::Set))?;
        // SAFETY: the handle is live.
        self.check(Op::Set, unsafe {
            sys::shr_q_level(self.raw.as_ptr(), level)
        })
    }

    /// Sets the age at which an item on the queue raises a time-limit
    /// event and, with discard on, is dropped.
    ///
    /// # Errors
    ///
    /// libshr's status.
    pub fn set_time_limit(&self, limit: Duration) -> Result<(), ShrError> {
        let ts = buf::timespec(limit);
        // SAFETY: the handle is live.
        let status = unsafe { sys::shr_q_timelimit(self.raw.as_ptr(), ts.tv_sec, ts.tv_nsec) };
        self.check(Op::Set, status)
    }

    /// True if no item has been added for at least `limit`. Whole seconds
    /// are compared exactly; libshr's comparison of the sub-second part is
    /// only reliable when the seconds are equal, so pass whole seconds.
    #[must_use]
    pub fn exceeds_idle_time(&self, limit: Duration) -> bool {
        let ts = buf::timespec(limit);
        // SAFETY: the handle is live.
        unsafe { sys::shr_q_exceeds_idle_time(self.raw.as_ptr(), ts.tv_sec, ts.tv_nsec) }
    }

    /// How long since an item was last added, in whole seconds; `None` if
    /// nothing has ever been added.
    ///
    /// libshr has no call that returns this, only the threshold test
    /// [`Queue::exceeds_idle_time`], so the value is found by bisection on
    /// that test (about 32 cheap calls).
    #[must_use]
    pub fn idle_time(&self) -> Option<Duration> {
        // A queue that was never added to has a last-add time of 0, the
        // epoch, so it looks idle for as long as the clock has run. Any
        // last-add time in the first year after the epoch is taken as
        // "never".
        const YEAR: u64 = 365 * 24 * 3600;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(u64::MAX, |d| d.as_secs());
        let never = now.saturating_sub(YEAR).max(1);
        let exceeds = |secs: u64| self.exceeds_idle_time(Duration::from_secs(secs));
        if exceeds(never) {
            return None;
        }
        if !exceeds(0) {
            // Clock went backwards since the last add.
            return Some(Duration::ZERO);
        }
        // Invariant: exceeds(lo) && !exceeds(hi).
        let (mut lo, mut hi) = (0u64, never);
        while hi.saturating_sub(lo) > 1 {
            let mid = lo.saturating_add(hi.saturating_sub(lo) / 2);
            if exceeds(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Some(Duration::from_secs(lo))
    }

    /// The item at the front of the queue, without removing it: when it
    /// was added, and its unique id. `None` if the queue is empty.
    ///
    /// Two calls that return the same id saw the same item at the front.
    ///
    /// # Errors
    ///
    /// libshr's status.
    #[cfg(libshr_q_head)]
    pub fn head(&self) -> Result<Option<Head>, ShrError> {
        let mut added = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut id: core::ffi::c_long = 0;
        // SAFETY: the handle is live; both out-pointers are valid.
        let status = unsafe { sys::shr_q_head(self.raw.as_ptr(), &raw mut added, &raw mut id) };
        match status {
            sys::SH_OK => Ok(Some(Head {
                added: buf::system_time(added).unwrap_or(SystemTime::UNIX_EPOCH),
                id,
            })),
            sys::SH_ERR_EMPTY => Ok(None),
            other => Err(ShrError::raw(Op::Head, &self.name, other)),
        }
    }

    /// How long the item at the front has been on the queue; `None` if the
    /// queue is empty.
    ///
    /// # Errors
    ///
    /// libshr's status.
    #[cfg(libshr_q_head)]
    pub fn head_age(&self) -> Result<Option<Duration>, ShrError> {
        Ok(self
            .head()?
            .map(|h| h.added.elapsed().unwrap_or(Duration::ZERO)))
    }

    /// Depth, idle time and, where libshr provides it, head age.
    #[must_use]
    pub fn metrics(&self) -> Metrics {
        #[cfg(libshr_q_head)]
        let head_age = self.head_age().ok().flatten();
        #[cfg(not(libshr_q_head))]
        let head_age = None;
        Metrics {
            count: self.count(),
            idle: self.idle_time(),
            head_age,
            size: None,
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
        // SAFETY: the handle is live and, being owned, used by no one else;
        // `this` is never dropped, so it is not closed twice.
        let status = unsafe { sys::shr_q_close(&raw mut raw) };
        if status == sys::SH_OK {
            Ok(())
        } else {
            Err(ShrError::raw(Op::Close, &name, status))
        }
    }

    /// Destroys the queue: unlinks it from `/dev/shm` and releases the
    /// handle. Other processes that have it open keep their mappings, but
    /// no one can open it again.
    ///
    /// The handle is released whatever the outcome.
    ///
    /// # Errors
    ///
    /// libshr's status, typically `SH_ERR_SYS` if the name was already
    /// unlinked.
    pub fn destroy(self) -> Result<(), ShrError> {
        let mut this = ManuallyDrop::new(self);
        let name = core::mem::take(&mut this.name);
        let mut raw = this.raw.as_ptr();
        // SAFETY: as in `close`. shr_q_destroy frees the handle on every
        // path once given a non-null one.
        let status = unsafe { sys::shr_q_destroy(&raw mut raw) };
        if status == sys::SH_OK {
            Ok(())
        } else {
            Err(ShrError::raw(Op::Destroy, &name, status))
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let mut raw = self.raw.as_ptr();
        // SAFETY: the handle is live, and `&mut self` in drop means no
        // other thread is using it. Close never destroys the queue.
        unsafe { sys::shr_q_close(&raw mut raw) };
    }
}

/// The item at the front of a queue. See [`Queue::head`].
#[cfg(libshr_q_head)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    /// When the item was added.
    pub added: SystemTime,
    /// The item's unique id within the queue. Ids are not consecutive.
    pub id: i64,
}
