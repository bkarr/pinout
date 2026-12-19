//! Receive buffers and the items read into them.

use core::ffi::{c_int, c_void};
use core::fmt;
use core::marker::PhantomData;
use core::ptr;
use std::time::{Duration, SystemTime};

use crate::sys;
use crate::types::Type;

/// A buffer that libshr fills with the data of a removed or fetched item.
///
/// libshr allocates it with `malloc` on first use and replaces it with a
/// larger one when an item does not fit, so one `RecvBuf` used in a loop
/// settles at the size of the largest item seen. It is freed on drop.
///
/// A buffer is separate from any handle: one handle can serve several
/// buffers (one per thread, as libshr requires), and one buffer can be used
/// with several handles in turn. The items read into it ([`ItemRef`])
/// borrow it, so the borrow checker keeps an item from outliving the next
/// call that overwrites the buffer.
pub struct RecvBuf {
    // Invariant: either `ptr` is null and `cap` is 0, or `ptr` came from
    // malloc and is valid for `cap > 0` bytes. libshr keeps this invariant
    // in every call that takes `(void **buffer, size_t *buff_size)`.
    ptr: *mut c_void,
    cap: usize,
}

// SAFETY: the buffer is plain heap memory owned by this value, with no
// thread affinity (malloc and free may be called from any thread).
unsafe impl Send for RecvBuf {}
// SAFETY: a shared reference gives read access only to bytes that nothing
// writes while the reference lives (libshr writes through `&mut`).
unsafe impl Sync for RecvBuf {}

impl RecvBuf {
    /// An empty buffer. Nothing is allocated until libshr first fills it.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            ptr: ptr::null_mut(),
            cap: 0,
        }
    }

    /// The size of the allocation, in bytes; 0 before first use.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.cap
    }

    /// The two out-parameters every libshr read call takes.
    pub(crate) fn raw_parts(&mut self) -> (*mut *mut c_void, *mut usize) {
        (&raw mut self.ptr, &raw mut self.cap)
    }

    /// The bytes `[p, p + len)`, if they lie inside the allocation.
    ///
    /// # Safety
    ///
    /// The range must be one libshr has just filled in a call given this
    /// buffer, so that the bytes are initialized.
    #[cfg(libshr_key_scan)]
    pub(crate) unsafe fn slice(&self, p: *const u8, len: usize) -> Option<&[u8]> {
        if !self.contains(p, len) {
            return None;
        }
        // SAFETY: the range was just checked to lie inside the live
        // allocation, which is not written while `&self` is held; the
        // caller guarantees libshr has initialized it.
        Some(unsafe { core::slice::from_raw_parts(p, len) })
    }

    /// True if `[p, p + len)` lies inside the allocation.
    fn contains(&self, p: *const u8, len: usize) -> bool {
        if self.ptr.is_null() || p.is_null() {
            return false;
        }
        let start = self.ptr as usize;
        let Some(end) = start.checked_add(self.cap) else {
            return false;
        };
        let at = p as usize;
        let Some(stop) = at.checked_add(len) else {
            return false;
        };
        at >= start && stop <= end
    }
}

impl Default for RecvBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for RecvBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecvBuf")
            .field("capacity", &self.cap)
            .finish()
    }
}

impl Drop for RecvBuf {
    fn drop(&mut self) {
        // SAFETY: by the invariant, `ptr` is null (free accepts it) or a
        // live malloc allocation that nothing else owns.
        unsafe { libc::free(self.ptr) }
    }
}

/// The fields of an item, borrowed from a [`RecvBuf`].
///
/// A plain item has one field; a vector item has several, each with its own
/// type. Nothing is copied: the slices point into the buffer.
#[derive(Clone, Copy)]
pub struct Fields<'b> {
    // Invariant (checked by `Fields::new`): `vec` points to `count >= 1`
    // properly aligned `sh_vec_s` inside the buffer borrowed for `'b`, whose
    // `type_`, `len` and `base` members are initialized, and each
    // `[base, base + len)` lies inside the same buffer. The x86_64 pad
    // member is *not* initialized by libshr, so the array is only ever read
    // member by member, never as a whole `sh_vec_s`.
    vec: *const sys::sh_vec_s,
    count: usize,
    buf: PhantomData<&'b [u8]>,
}

// SAFETY: `Fields` is a view of immutable bytes, equivalent to `&'b [u8]`.
unsafe impl Send for Fields<'_> {}
// SAFETY: as above.
unsafe impl Sync for Fields<'_> {}

impl<'b> Fields<'b> {
    /// Checks what libshr returned against the buffer it returned it in.
    ///
    /// # Safety
    ///
    /// `vector` and `vcount` must be the `vector` and `vcount` members of
    /// an item libshr has just returned with `SH_OK` for a call that was
    /// given `buf`, so that the array's members are initialized.
    pub(crate) unsafe fn new(
        buf: &'b RecvBuf,
        vector: *const sys::sh_vec_s,
        vcount: c_int,
    ) -> Option<Self> {
        let count = usize::try_from(vcount).ok().filter(|&n| n >= 1)?;
        let bytes = count.checked_mul(size_of::<sys::sh_vec_s>())?;
        if !buf.contains(vector.cast(), bytes) || !vector.is_aligned() {
            return None;
        }
        let fields = Self {
            vec: vector,
            count,
            buf: PhantomData,
        };
        for i in 0..count {
            // SAFETY: `i < count`, and the array was just checked to lie
            // inside the buffer, aligned; the caller guarantees its members
            // are initialized.
            let (_, base, len) = unsafe { fields.raw_field(i) };
            if !buf.contains(base, len) {
                return None;
            }
        }
        Some(fields)
    }

    /// Reads the members of field `i`.
    ///
    /// # Safety
    ///
    /// `i < self.count`, and the array is in bounds, aligned and has its
    /// `type_`, `len` and `base` members initialized.
    unsafe fn raw_field(&self, i: usize) -> (sys::sh_type_e, *const u8, usize) {
        // SAFETY: per the contract, `vec.add(i)` is inside the array, and
        // each member is read on its own through a raw place, so the
        // uninitialized pad is never touched.
        unsafe {
            let v = self.vec.add(i);
            (
                (&raw const (*v).type_).read(),
                (&raw const (*v).base).read().cast(),
                (&raw const (*v).len).read(),
            )
        }
    }

    /// The number of fields; at least 1.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.count
    }

    /// Always false: an item has at least one field.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Field `i`: its type and bytes.
    #[must_use]
    pub fn get(&self, i: usize) -> Option<(Type, &'b [u8])> {
        if i >= self.count {
            return None;
        }
        // SAFETY: `i < count`; the rest is the struct invariant.
        let (ty, base, len) = unsafe { self.raw_field(i) };
        // SAFETY: by the invariant `[base, base + len)` is inside the
        // buffer, which is borrowed (shared) for `'b`, so the bytes are
        // initialized by libshr's copy and not written while `'b` lasts.
        let bytes = unsafe { core::slice::from_raw_parts(base, len) };
        Some((Type::from_raw(ty), bytes))
    }

    /// The fields in order.
    #[must_use]
    pub fn iter(&self) -> FieldIter<'b> {
        FieldIter {
            fields: *self,
            next: 0,
        }
    }

    /// The raw vector, for handing straight back to libshr.
    pub(crate) fn as_raw(&self) -> (*mut sys::sh_vec_s, c_int) {
        // `count` came from a positive `c_int`.
        (
            self.vec.cast_mut(),
            c_int::try_from(self.count).unwrap_or(c_int::MAX),
        )
    }
}

impl fmt::Debug for Fields<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<'b> IntoIterator for Fields<'b> {
    type Item = (Type, &'b [u8]);
    type IntoIter = FieldIter<'b>;
    fn into_iter(self) -> FieldIter<'b> {
        self.iter()
    }
}

impl<'b> IntoIterator for &Fields<'b> {
    type Item = (Type, &'b [u8]);
    type IntoIter = FieldIter<'b>;
    fn into_iter(self) -> FieldIter<'b> {
        self.iter()
    }
}

/// Iterator over the fields of an item.
#[derive(Debug, Clone)]
pub struct FieldIter<'b> {
    fields: Fields<'b>,
    next: usize,
}

impl<'b> Iterator for FieldIter<'b> {
    type Item = (Type, &'b [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.fields.get(self.next)?;
        self.next = self.next.saturating_add(1);
        Some(item)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.fields.count.saturating_sub(self.next);
        (left, Some(left))
    }
}

impl ExactSizeIterator for FieldIter<'_> {}

/// An item read from a queue or a map, borrowing the [`RecvBuf`] it was
/// read into.
#[derive(Debug, Clone, Copy)]
pub struct ItemRef<'b> {
    /// The item's type. For a vector item, the type the vector as a whole
    /// represents; for a plain item, the type of its one field.
    pub ty: Type,
    /// The item's fields: one for a plain item, several for a vector item.
    pub fields: Fields<'b>,
    /// When the item was added (queues only; `None` for map values).
    pub timestamp: Option<SystemTime>,
}

impl<'b> ItemRef<'b> {
    /// The bytes of the first field: the whole value of a plain item.
    #[must_use]
    pub fn bytes(&self) -> &'b [u8] {
        self.fields.get(0).map_or(&[], |(_, b)| b)
    }

    /// True if the item has more than one field.
    #[must_use]
    pub const fn is_vector(&self) -> bool {
        self.fields.len() > 1
    }

    /// Copies the item out of the buffer.
    #[must_use]
    pub fn to_owned(&self) -> Item {
        Item {
            ty: self.ty,
            fields: self.fields.iter().map(|(t, b)| (t, b.to_vec())).collect(),
            timestamp: self.timestamp,
        }
    }
}

/// An item that owns its data. See [`ItemRef::to_owned`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// The item's type (see [`ItemRef::ty`]).
    pub ty: Type,
    /// The item's fields, each with its type.
    pub fields: Vec<(Type, Vec<u8>)>,
    /// When the item was added (queues only).
    pub timestamp: Option<SystemTime>,
}

impl Item {
    /// The fields in the form `Queue::addv` and `Map::putv` take.
    #[must_use]
    pub fn field_refs(&self) -> Vec<(Type, &[u8])> {
        self.fields
            .iter()
            .map(|(t, b)| (*t, b.as_slice()))
            .collect()
    }

    /// The bytes of the first field.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.fields.first().map_or(&[], |(_, b)| b.as_slice())
    }
}

/// A `struct timespec` as a point in time, if it is one.
pub(crate) fn system_time(ts: libc::timespec) -> Option<SystemTime> {
    let secs = u64::try_from(ts.tv_sec).ok()?;
    let nanos = u32::try_from(ts.tv_nsec)
        .ok()
        .filter(|&n| n < 1_000_000_000)?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
}

/// A relative timeout as libshr takes it. Very long timeouts are cut to
/// about 68 years, which keeps libshr's own addition to the current time
/// from overflowing.
pub(crate) fn timespec(d: Duration) -> libc::timespec {
    let secs = d.as_secs().min(i32::MAX.unsigned_abs().into());
    libc::timespec {
        // `time_t` is inferred: naming it is deprecated on musl
        // (libc#1848). `secs` fits in an `i32`, so this cannot fail.
        tv_sec: secs.try_into().unwrap_or(i32::MAX.into()),
        tv_nsec: d.subsec_nanos().into(),
    }
}

/// Why a field list cannot be written.
pub(crate) fn fields_valid(fields: &[(Type, &[u8])]) -> bool {
    // libshr requires at least one field and no empty field, and, in a
    // vector of two or more, a field type other than SH_TUPLE_T (0). It
    // detects a bad field only after allocating shared memory for the
    // item, so the check is made here first.
    !fields.is_empty()
        && c_int::try_from(fields.len()).is_ok()
        && fields
            .iter()
            .all(|(t, b)| !b.is_empty() && (fields.len() == 1 || *t != Type::Tuple))
}

/// Calls `f` with `fields` laid out as a C array of `sh_vec_s`.
///
/// The array lives on the stack for up to [`INLINE_FIELDS`] fields, so
/// short vectors are written without a heap allocation.
pub(crate) fn with_vector<R>(
    fields: &[(Type, &[u8])],
    f: impl FnOnce(*mut sys::sh_vec_s, c_int) -> R,
) -> R {
    let to_vec = |(t, b): &(Type, &[u8])| {
        sys::sh_vec_s::new(t.as_raw(), b.as_ptr().cast_mut().cast(), b.len())
    };
    let count = c_int::try_from(fields.len()).unwrap_or(c_int::MAX);
    let mut inline = [sys::sh_vec_s::new(0, ptr::null_mut(), 0); INLINE_FIELDS];
    if let Some(slots) = inline.get_mut(..fields.len()) {
        for (slot, field) in slots.iter_mut().zip(fields) {
            *slot = to_vec(field);
        }
        f(inline.as_mut_ptr(), count)
    } else {
        let mut heap: Vec<sys::sh_vec_s> = fields.iter().map(to_vec).collect();
        f(heap.as_mut_ptr(), count)
    }
}

/// Vectors up to this many fields are passed to libshr from the stack.
pub(crate) const INLINE_FIELDS: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_buffer_frees_nothing() {
        let buf = RecvBuf::new();
        assert_eq!(buf.capacity(), 0);
        assert!(!buf.contains(core::ptr::NonNull::<u8>::dangling().as_ptr(), 0));
        drop(buf);
    }

    #[test]
    fn timespec_conversion() {
        let ts = timespec(Duration::from_millis(1250));
        assert_eq!((ts.tv_sec, ts.tv_nsec), (1, 250_000_000));
        let long = timespec(Duration::MAX);
        assert_eq!(long.tv_sec, i64::from(i32::MAX));
        assert!(long.tv_nsec < 1_000_000_000);
    }

    #[test]
    fn system_time_conversion() {
        let t = system_time(libc::timespec {
            tv_sec: 10,
            tv_nsec: 5,
        })
        .unwrap();
        assert_eq!(
            t.duration_since(SystemTime::UNIX_EPOCH).unwrap(),
            Duration::new(10, 5)
        );
        assert!(
            system_time(libc::timespec {
                tv_sec: -1,
                tv_nsec: 0
            })
            .is_none()
        );
        assert!(
            system_time(libc::timespec {
                tv_sec: 1,
                tv_nsec: 2_000_000_000
            })
            .is_none()
        );
    }

    #[test]
    fn field_validation() {
        assert!(!fields_valid(&[]));
        assert!(fields_valid(&[(Type::Utf8, b"a")]));
        assert!(fields_valid(&[(Type::Tuple, b"a")]));
        assert!(!fields_valid(&[(Type::Utf8, b"")]));
        assert!(!fields_valid(&[(Type::Utf8, b"a"), (Type::Tuple, b"b")]));
        assert!(fields_valid(&[(Type::Utf8, b"a"), (Type::Obj, b"b")]));
    }

    #[test]
    fn vector_layout_inline_and_heap() {
        let data: Vec<Vec<u8>> = (1..=12u8).map(|n| vec![n; usize::from(n)]).collect();
        for n in [1usize, INLINE_FIELDS, INLINE_FIELDS + 1, 12] {
            let fields: Vec<(Type, &[u8])> = data[..n]
                .iter()
                .map(|d| (Type::Obj, d.as_slice()))
                .collect();
            with_vector(&fields, |p, cnt| {
                assert_eq!(usize::try_from(cnt).unwrap(), n);
                for (i, (_, d)) in fields.iter().enumerate() {
                    // SAFETY: `p` points to `cnt` initialized elements.
                    let v = unsafe { *p.add(i) };
                    assert_eq!(v.len, d.len());
                    assert_eq!(v.base.cast_const().cast::<u8>(), d.as_ptr());
                    assert_eq!(v.type_, sys::SH_OBJ_T);
                }
            });
        }
    }
}
