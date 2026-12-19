//! Raw declarations of the libshr C API: `shared.h`, `shared_q.h` and
//! `shared_map.h`, written by hand against libshr 0.20.0.
//!
//! Nothing here is safe to call without reading the libshr headers. The
//! `shr` crate is the safe interface.
//!
//! Notes that apply to every function:
//!
//! - **Enums are plain integers.** `sh_status_e`, `sh_type_e` and the other
//!   C enums are declared as `c_uint` with constants, never as Rust enums:
//!   their values come back from C, and in the case of item types from
//!   shared memory written by other processes, so any bit pattern must be
//!   representable.
//! - **Buffers belong to the caller.** Every call that returns data takes
//!   `void **buffer, size_t *buff_size`. libshr allocates the buffer with
//!   `malloc` when `*buffer` is null, and replaces it (`free` + `malloc`)
//!   when it is too small. The caller keeps it between calls and releases
//!   it with `free`. A non-null `*buffer` with `*buff_size == 0` is rejected
//!   with `SH_ERR_ARG`.
//! - **Handles may be shared between threads** (libshr README, "Threads and
//!   handles"): any number of threads may use one handle at once, provided
//!   each has its own buffer and the handle is closed or destroyed only
//!   after every other thread has finished with it.
//! - **Timeouts are relative** `struct timespec` values.
//!
//! Functions added in libshr 0.20.0 are declared behind the `cfg`s that
//! `build.rs` emits when it finds their symbols in the library:
//! `libshr_q_head`, `libshr_key_scan`, `libshr_notify`, `libshr_when_full`,
//! `libshr_ro_open`.
#![allow(unsafe_code)]
#![allow(non_camel_case_types)]

use core::ffi::{c_char, c_int, c_long, c_uint, c_void};
use core::marker::{PhantomData, PhantomPinned};

pub use libc::{size_t, time_t, timespec};

#[cfg(not(target_pointer_width = "64"))]
compile_error!("libshr-sys supports 64-bit targets only (x86_64 and aarch64)");

/// Version of the libshr this crate was built against, from
/// `LIBSHR_DIR/VERSION` (`"unknown"` for a system library without one).
pub const VERSION: &str = env!("LIBSHR_VERSION");

// ---------------------------------------------------------------------------
// shared.h
// ---------------------------------------------------------------------------

/// Status code (`sh_status_e`).
pub type sh_status_e = c_uint;

/// success
pub const SH_OK: sh_status_e = 0;
/// retry previous
pub const SH_RETRY: sh_status_e = 1;
/// no items available
pub const SH_ERR_EMPTY: sh_status_e = 2;
/// depth limit reached
pub const SH_ERR_LIMIT: sh_status_e = 3;
/// invalid argument
pub const SH_ERR_ARG: sh_status_e = 4;
/// not enough memory to satisfy request
pub const SH_ERR_NOMEM: sh_status_e = 5;
/// permission error
pub const SH_ERR_ACCESS: sh_status_e = 6;
/// existence error
pub const SH_ERR_EXIST: sh_status_e = 7;
/// invalid state
pub const SH_ERR_STATE: sh_status_e = 8;
/// problem with path name
pub const SH_ERR_PATH: sh_status_e = 9;
/// required operation not supported
pub const SH_ERR_NOSUPPORT: sh_status_e = 10;
/// system error
pub const SH_ERR_SYS: sh_status_e = 11;
/// update conflict
pub const SH_ERR_CONFLICT: sh_status_e = 12;
/// no match found for key
pub const SH_ERR_NO_MATCH: sh_status_e = 13;
/// exceeds data bounds
pub const SH_ERR_BOUNDS: sh_status_e = 14;
/// one past the last status code
pub const SH_ERR_MAX: sh_status_e = 15;

/// Data type tag (`sh_type_e`).
pub type sh_type_e = c_uint;

/// tuple of multiple types
pub const SH_TUPLE_T: sh_type_e = 0;
/// unspecified byte object
pub const SH_OBJ_T: sh_type_e = 1;
/// integer data type determined by length
pub const SH_INTEGER_T: sh_type_e = 2;
/// floating point type determined by length
pub const SH_FLOAT_T: sh_type_e = 3;
/// ascii string (char values 0-127)
pub const SH_ASCII_T: sh_type_e = 4;
/// utf-8 string
pub const SH_UTF8_T: sh_type_e = 5;
/// key/value pairs
pub const SH_DICT_T: sh_type_e = 6;
/// json string
pub const SH_JSON_T: sh_type_e = 7;
/// xml string
pub const SH_XML_T: sh_type_e = 8;

/// One field of a vector item (`sh_vec_s`).
///
/// The C declaration differs by architecture: on x86_64 a 32-bit pad comes
/// before `type`; elsewhere `type` comes first and the compiler pads after
/// it. Either way the struct is 24 bytes with `len` at 8 and `base` at 16.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct sh_vec_s {
    /// pad for alignment (x86_64 only); libshr does not read it
    #[cfg(target_arch = "x86_64")]
    pub _zeroes_: u32,
    /// type of data in vector
    pub type_: sh_type_e,
    /// length of data
    pub len: size_t,
    /// pointer to vector data
    pub base: *mut c_void,
}

impl sh_vec_s {
    /// A field with the pad, where there is one, zeroed.
    #[must_use]
    pub const fn new(type_: sh_type_e, base: *mut c_void, len: size_t) -> Self {
        Self {
            #[cfg(target_arch = "x86_64")]
            _zeroes_: 0,
            type_,
            len,
            base,
        }
    }
}

unsafe extern "C" {
    /// Returns a static, NUL-terminated explanation of a status code. Never
    /// null; out-of-range codes get a generic text.
    pub fn shr_explain(status: sh_status_e) -> *mut c_char;
}

// ---------------------------------------------------------------------------
// shared_q.h
// ---------------------------------------------------------------------------

/// Opaque queue handle (`shr_q_s`).
#[repr(C)]
#[derive(Debug)]
pub struct shr_q_s {
    _data: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

/// Queue event (`sq_event_e`).
pub type sq_event_e = c_uint;

/// not an event, used to simplify subscription
pub const SQ_EVNT_ALL: sq_event_e = 0;
/// non-event
pub const SQ_EVNT_NONE: sq_event_e = 0;
/// first item added to queue
pub const SQ_EVNT_INIT: sq_event_e = 1;
/// queue limit reached
pub const SQ_EVNT_LIMIT: sq_event_e = 2;
/// max time limit reached
pub const SQ_EVNT_TIME: sq_event_e = 3;
/// depth level reached
pub const SQ_EVNT_LEVEL: sq_event_e = 4;
/// last item on queue removed
pub const SQ_EVNT_EMPTY: sq_event_e = 5;
/// item added to empty queue
pub const SQ_EVNT_NONEMPTY: sq_event_e = 6;

/// Queue open mode (`sq_mode_e`). The values are bit flags: read is 1,
/// write is 2.
pub type sq_mode_e = c_uint;

/// queue instance unable to modify queue contents
pub const SQ_IMMUTABLE: sq_mode_e = 0;
/// queue instance able to remove items from queue
pub const SQ_READ_ONLY: sq_mode_e = 1;
/// queue instance able to add items to queue
pub const SQ_WRITE_ONLY: sq_mode_e = 2;
/// queue instance can add/remove items
pub const SQ_READWRITE: sq_mode_e = 3;

/// Result of a queue remove (`sq_item_s`). Every pointer points into the
/// caller's buffer and is valid until that buffer is next passed to libshr
/// or freed.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct sq_item_s {
    /// returned status
    pub status: sh_status_e,
    /// data type
    pub type_: sh_type_e,
    /// length of data being returned
    pub length: size_t,
    /// pointer to data value being returned
    pub value: *mut c_void,
    /// pointer to timestamp of add to queue
    pub timestamp: *mut timespec,
    /// pointer to data buffer
    pub buffer: *mut c_void,
    /// size of the data in the buffer
    pub buf_size: size_t,
    /// vector count
    pub vcount: c_int,
    /// array of vector fields
    pub vector: *mut sh_vec_s,
}

unsafe extern "C" {
    pub fn shr_q_create(
        q: *mut *mut shr_q_s,
        name: *const c_char,
        max_depth: c_uint,
        mode: sq_mode_e,
    ) -> sh_status_e;
    pub fn shr_q_open(q: *mut *mut shr_q_s, name: *const c_char, mode: sq_mode_e) -> sh_status_e;
    /// Frees the handle and sets `*q` to null.
    pub fn shr_q_close(q: *mut *mut shr_q_s) -> sh_status_e;
    /// Unlinks the queue, frees the handle and sets `*q` to null, whatever
    /// status it returns.
    pub fn shr_q_destroy(q: *mut *mut shr_q_s) -> sh_status_e;
    pub fn shr_q_monitor(q: *mut shr_q_s, signal: c_int) -> sh_status_e;
    pub fn shr_q_listen(q: *mut shr_q_s, signal: c_int) -> sh_status_e;
    pub fn shr_q_call(q: *mut shr_q_s, signal: c_int) -> sh_status_e;
    pub fn shr_q_add(q: *mut shr_q_s, value: *mut c_void, length: size_t) -> sh_status_e;
    pub fn shr_q_add_wait(q: *mut shr_q_s, value: *mut c_void, length: size_t) -> sh_status_e;
    pub fn shr_q_add_timedwait(
        q: *mut shr_q_s,
        value: *mut c_void,
        length: size_t,
        timeout: *mut timespec,
    ) -> sh_status_e;
    pub fn shr_q_addv(
        q: *mut shr_q_s,
        vector: *mut sh_vec_s,
        vcnt: c_int,
        repr: sh_type_e,
    ) -> sh_status_e;
    pub fn shr_q_addv_wait(
        q: *mut shr_q_s,
        vector: *mut sh_vec_s,
        vcnt: c_int,
        repr: sh_type_e,
    ) -> sh_status_e;
    pub fn shr_q_addv_timedwait(
        q: *mut shr_q_s,
        vector: *mut sh_vec_s,
        vcnt: c_int,
        repr: sh_type_e,
        timeout: *mut timespec,
    ) -> sh_status_e;
    pub fn shr_q_remove(
        q: *mut shr_q_s,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
    ) -> sq_item_s;
    pub fn shr_q_remove_wait(
        q: *mut shr_q_s,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
    ) -> sq_item_s;
    pub fn shr_q_remove_timedwait(
        q: *mut shr_q_s,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
        timeout: *mut timespec,
    ) -> sq_item_s;
    pub fn shr_q_event(q: *mut shr_q_s) -> sq_event_e;
    pub fn shr_q_event_timedwait(q: *mut shr_q_s, timeout: *mut timespec) -> sq_event_e;
    pub fn shr_q_exceeds_idle_time(q: *mut shr_q_s, lim_secs: time_t, lim_nsecs: c_long) -> bool;
    /// Count of items, or -1 if `q` is null.
    pub fn shr_q_count(q: *mut shr_q_s) -> c_long;
    pub fn shr_q_buffer(q: *mut shr_q_s) -> size_t;
    pub fn shr_q_level(q: *mut shr_q_s, level: c_int) -> sh_status_e;
    pub fn shr_q_timelimit(q: *mut shr_q_s, seconds: time_t, nanoseconds: c_long) -> sh_status_e;
    pub fn shr_q_clean(q: *mut shr_q_s, timelimit: *mut timespec) -> sh_status_e;
    pub fn shr_q_last_empty(q: *mut shr_q_s, timestamp: *mut timespec) -> sh_status_e;
    /// Time and unique id of the item at the front of the queue, without
    /// removing it. `id` may be null. libshr 0.20.0.
    #[cfg(libshr_q_head)]
    pub fn shr_q_head(q: *mut shr_q_s, added: *mut timespec, id: *mut c_long) -> sh_status_e;
    pub fn shr_q_discard(q: *mut shr_q_s, flag: bool) -> sh_status_e;
    pub fn shr_q_will_discard(q: *mut shr_q_s) -> bool;
    pub fn shr_q_limit_lifo(q: *mut shr_q_s, flag: bool) -> sh_status_e;
    pub fn shr_q_will_lifo(q: *mut shr_q_s) -> bool;
    pub fn shr_q_subscribe(q: *mut shr_q_s, event: sq_event_e) -> sh_status_e;
    pub fn shr_q_unsubscribe(q: *mut shr_q_s, event: sq_event_e) -> sh_status_e;
    pub fn shr_q_is_subscribed(q: *mut shr_q_s, event: sq_event_e) -> bool;
    pub fn shr_q_prod(q: *mut shr_q_s) -> sh_status_e;
    pub fn shr_q_call_count(q: *mut shr_q_s) -> c_long;
    pub fn shr_q_target_delay(q: *mut shr_q_s, seconds: time_t, nanoseconds: c_long)
    -> sh_status_e;
    pub fn shr_q_is_valid(name: *const c_char) -> bool;
}

// ---------------------------------------------------------------------------
// shared_map.h
// ---------------------------------------------------------------------------

/// Opaque map handle (`shr_map_s`).
#[repr(C)]
#[derive(Debug)]
pub struct shr_map_s {
    _data: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

/// Result of a map call (`sm_item_s`). Every pointer points into the
/// caller's buffer and is valid until that buffer is next passed to libshr
/// or freed.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct sm_item_s {
    /// returned status
    pub status: sh_status_e,
    /// state token
    pub token: c_long,
    /// data type
    pub type_: sh_type_e,
    /// length of data being returned
    pub vlength: size_t,
    /// pointer to data value being returned
    pub value: *mut c_void,
    /// pointer to data buffer
    pub buffer: *mut c_void,
    /// size of buffer
    pub buf_size: size_t,
    /// vector count
    pub vcount: c_int,
    /// array of vectors
    pub vector: *mut sh_vec_s,
    /// `shr_map_scan`: pointer to key, in the buffer
    pub key: *mut c_void,
    /// `shr_map_scan`: length of key
    pub klength: size_t,
}

/// `shr_map_scan` flag: return keys, types and lengths, not values.
pub const SM_SCAN_KEYS_ONLY: c_int = 1;

/// What a map does at its size limit (`sm_full_e`).
pub type sm_full_e = c_uint;

/// at its size limit the map evicts the least recently written entries
pub const SM_EVICT_WHEN_FULL: sm_full_e = 0;
/// at its size limit adds and puts fail with `SH_ERR_NOMEM`
pub const SM_FAIL_WHEN_FULL: sm_full_e = 1;

/// Map open mode (`sm_open_e`).
pub type sm_open_e = c_uint;

/// every call may be made
pub const SM_READ_WRITE: sm_open_e = 0;
/// calls that change the map fail with `SH_ERR_ACCESS`
pub const SM_READ_ONLY: sm_open_e = 1;

unsafe extern "C" {
    /// Count of entries, or -1 if `map` is null.
    pub fn shr_map_count(map: *mut shr_map_s) -> c_long;
    /// `max_size` must be 0 or a multiple of 4096.
    pub fn shr_map_create(
        map: *mut *mut shr_map_s,
        name: *const c_char,
        max_size: size_t,
    ) -> sh_status_e;
    #[cfg(libshr_when_full)]
    pub fn shr_map_create_mode(
        map: *mut *mut shr_map_s,
        name: *const c_char,
        max_size: size_t,
        when_full: sm_full_e,
    ) -> sh_status_e;
    #[cfg(libshr_when_full)]
    pub fn shr_map_when_full(map: *mut shr_map_s) -> sm_full_e;
    pub fn shr_map_open(map: *mut *mut shr_map_s, name: *const c_char) -> sh_status_e;
    #[cfg(libshr_ro_open)]
    pub fn shr_map_open_mode(
        map: *mut *mut shr_map_s,
        name: *const c_char,
        mode: sm_open_e,
    ) -> sh_status_e;
    #[cfg(libshr_ro_open)]
    pub fn shr_map_is_read_only(map: *mut shr_map_s) -> bool;
    /// Frees the handle and sets `*map` to null.
    pub fn shr_map_close(map: *mut *mut shr_map_s) -> sh_status_e;
    /// `token` must not be 0; use `shr_map_remove` to remove whatever the
    /// state.
    pub fn shr_map_delete(
        map: *mut shr_map_s,
        key: *mut u8,
        klength: size_t,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
        token: c_long,
    ) -> sm_item_s;
    /// Unlinks the map, frees the handle and sets `*map` to null. On a
    /// read-only handle it fails with `SH_ERR_ACCESS` and leaves the handle
    /// open.
    pub fn shr_map_destroy(map: *mut *mut shr_map_s) -> sh_status_e;
    pub fn shr_map_add(
        map: *mut shr_map_s,
        key: *mut u8,
        klength: size_t,
        value: *mut c_void,
        vlength: size_t,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
    ) -> sm_item_s;
    pub fn shr_map_addv(
        map: *mut shr_map_s,
        key: *mut u8,
        klength: size_t,
        vector: *mut sh_vec_s,
        vcnt: c_int,
        repr: sh_type_e,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
    ) -> sm_item_s;
    pub fn shr_map_is_valid(name: *const c_char) -> bool;
    pub fn shr_map_get(
        map: *mut shr_map_s,
        key: *mut u8,
        klength: size_t,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
    ) -> sm_item_s;
    pub fn shr_map_get_select(
        map: *mut shr_map_s,
        key: *mut u8,
        klength: size_t,
        field: c_int,
        offset: size_t,
        length: size_t,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
    ) -> sm_item_s;
    pub fn shr_map_get_attr(
        map: *mut shr_map_s,
        key: *mut u8,
        klength: size_t,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
    ) -> sm_item_s;
    pub fn shr_map_put(
        map: *mut shr_map_s,
        key: *mut u8,
        klength: size_t,
        value: *mut c_void,
        vlength: size_t,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
    ) -> sm_item_s;
    pub fn shr_map_putv(
        map: *mut shr_map_s,
        key: *mut u8,
        klength: size_t,
        vector: *mut sh_vec_s,
        vcnt: c_int,
        repr: sh_type_e,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
    ) -> sm_item_s;
    pub fn shr_map_remove(
        map: *mut shr_map_s,
        key: *mut u8,
        klength: size_t,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
    ) -> sm_item_s;
    /// One entry per call. `*cursor` is 0 to start and is set back to 0,
    /// with status `SH_ERR_EMPTY`, when the scan is finished. libshr 0.20.0.
    #[cfg(libshr_key_scan)]
    pub fn shr_map_scan(
        map: *mut shr_map_s,
        cursor: *mut u64,
        prefix: *mut u8,
        plength: size_t,
        after_token: c_long,
        flags: c_int,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
    ) -> sm_item_s;
    /// Count of changes; wraps, compare for equality only. libshr 0.20.0.
    #[cfg(libshr_notify)]
    pub fn shr_map_changes(map: *mut shr_map_s) -> c_long;
    #[cfg(libshr_notify)]
    pub fn shr_map_mark(map: *mut shr_map_s) -> c_long;
    /// `timeout` is relative; null waits without limit. `SH_ERR_EMPTY` on
    /// timeout. libshr 0.20.0.
    #[cfg(libshr_notify)]
    pub fn shr_map_wait(map: *mut shr_map_s, seen: c_long, timeout: *mut timespec) -> sh_status_e;
    #[cfg(libshr_notify)]
    pub fn shr_map_wake(map: *mut shr_map_s) -> sh_status_e;
    pub fn shr_map_update(
        map: *mut shr_map_s,
        key: *mut u8,
        klength: size_t,
        value: *mut c_void,
        vlength: size_t,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
        token: c_long,
    ) -> sm_item_s;
    pub fn shr_map_updatev(
        map: *mut shr_map_s,
        key: *mut u8,
        klength: size_t,
        vector: *mut sh_vec_s,
        vcnt: c_int,
        repr: sh_type_e,
        buffer: *mut *mut c_void,
        buff_size: *mut size_t,
        token: c_long,
    ) -> sm_item_s;
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    /// The layout the C compiler gives `sh_vec_s`. The x86_64 declaration
    /// has an explicit leading pad; every other target relies on natural
    /// alignment. `len` and `base` land in the same place on both.
    ///
    /// verifies: NF-8c; spec: §1.4
    #[test]
    fn sh_vec_layout() {
        assert_eq!(size_of::<sh_vec_s>(), 24);
        assert_eq!(align_of::<sh_vec_s>(), 8);
        #[cfg(target_arch = "x86_64")]
        {
            assert_eq!(offset_of!(sh_vec_s, _zeroes_), 0);
            assert_eq!(offset_of!(sh_vec_s, type_), 4);
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            assert_eq!(offset_of!(sh_vec_s, type_), 0);
        }
        assert_eq!(offset_of!(sh_vec_s, len), 8);
        assert_eq!(offset_of!(sh_vec_s, base), 16);
    }

    /// verifies: NF-8c; spec: §1.4
    #[test]
    fn sq_item_layout() {
        assert_eq!(size_of::<sq_item_s>(), 64);
        assert_eq!(offset_of!(sq_item_s, status), 0);
        assert_eq!(offset_of!(sq_item_s, type_), 4);
        assert_eq!(offset_of!(sq_item_s, length), 8);
        assert_eq!(offset_of!(sq_item_s, value), 16);
        assert_eq!(offset_of!(sq_item_s, timestamp), 24);
        assert_eq!(offset_of!(sq_item_s, buffer), 32);
        assert_eq!(offset_of!(sq_item_s, buf_size), 40);
        assert_eq!(offset_of!(sq_item_s, vcount), 48);
        assert_eq!(offset_of!(sq_item_s, vector), 56);
    }

    /// verifies: NF-8c; spec: §1.4
    #[test]
    fn sm_item_layout() {
        assert_eq!(size_of::<sm_item_s>(), 88);
        assert_eq!(offset_of!(sm_item_s, status), 0);
        assert_eq!(offset_of!(sm_item_s, token), 8);
        assert_eq!(offset_of!(sm_item_s, type_), 16);
        assert_eq!(offset_of!(sm_item_s, vlength), 24);
        assert_eq!(offset_of!(sm_item_s, value), 32);
        assert_eq!(offset_of!(sm_item_s, buffer), 40);
        assert_eq!(offset_of!(sm_item_s, buf_size), 48);
        assert_eq!(offset_of!(sm_item_s, vcount), 56);
        assert_eq!(offset_of!(sm_item_s, vector), 64);
        assert_eq!(offset_of!(sm_item_s, key), 72);
        assert_eq!(offset_of!(sm_item_s, klength), 80);
    }

    /// The scalar types the declarations assume on LP64.
    #[test]
    fn scalar_sizes() {
        assert_eq!(size_of::<c_long>(), 8);
        assert_eq!(size_of::<size_t>(), 8);
        assert_eq!(size_of::<timespec>(), 16);
        assert_eq!(size_of::<sh_status_e>(), 4);
        assert_eq!(size_of::<bool>(), 1);
    }

    /// Links against the library and calls into it: `shr_explain` returns
    /// libshr's static text for each status.
    #[test]
    fn explain_links_and_answers() {
        for status in SH_OK..=SH_ERR_MAX {
            // SAFETY: shr_explain accepts any status value and returns a
            // pointer to a static NUL-terminated string.
            let text = unsafe { core::ffi::CStr::from_ptr(shr_explain(status)) };
            assert!(!text.to_bytes().is_empty());
        }
        // SAFETY: as above.
        let ok = unsafe { core::ffi::CStr::from_ptr(shr_explain(SH_OK)) };
        assert_eq!(ok.to_str().unwrap(), "success");
    }

    /// The symbol behind each optional `cfg` resolves at link time, and the
    /// 0.20.0 library this workspace pins provides all of them.
    #[test]
    fn version_and_optional_symbols() {
        assert!(VERSION == "unknown" || VERSION.starts_with(|c: char| c.is_ascii_digit()));
        #[cfg(libshr_q_head)]
        let _: unsafe extern "C" fn(
            *mut shr_q_s,
            *mut timespec,
            *mut c_long,
        ) -> sh_status_e = shr_q_head;
        #[cfg(libshr_key_scan)]
        let _ = shr_map_scan as *const () as usize;
        #[cfg(libshr_notify)]
        let _ = (
            shr_map_wait as *const () as usize,
            shr_map_wake as *const () as usize,
            shr_map_mark as *const () as usize,
        );
        #[cfg(libshr_when_full)]
        let _ = shr_map_create_mode as *const () as usize;
        #[cfg(libshr_ro_open)]
        let _ = shr_map_open_mode as *const () as usize;
    }
}
