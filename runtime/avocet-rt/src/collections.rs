//! Perceus-managed runtime representations for Avocet strings, dynamic lists/slices,
//! and tagged unions (`enum`, `Option<T>`, `Result<T, E>`) backed by `avocet_alloc`
//! and the 8-byte RFC-0001 `ObjHeader` (Week 21).

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::mem::{align_of, size_of};
use std::ptr;
use std::slice;

use crate::alloc::{avocet_alloc, avocet_drop, avocet_drop_with_dtor};

// ============================================================================
// 1. Heap Strings: `[ObjHeader (8B) | len: u64 (8B) | utf8 bytes (len B) | NUL (1B)]`
//
// The trailing NUL is not part of `len`; it makes `s.as_c_str()` a zero-cost pointer to the
// bytes for C FFI (RFC-0004 §2.1, Week 42).
// ============================================================================

/// Payload bytes of a heap string of `len` UTF-8 bytes: length word, bytes, trailing NUL.
#[inline]
fn str_payload_size(len: usize) -> usize {
    size_of::<u64>() + len + 1
}

/// Returns the NUL-terminated byte pointer of an Avocet string (`s.as_c_str()`). Heap strings
/// always carry a trailing NUL, so this is a pointer offset with no allocation. Interior NUL
/// bytes truncate the string as seen by C.
///
/// # Safety
/// `s` must be null or a valid payload pointer returned by [`avocet_str_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_str_as_c_str(s: *const u8) -> *const u8 {
    if s.is_null() {
        return c"".as_ptr().cast();
    }
    unsafe { s.add(size_of::<u64>()) }
}

/// Copies a NUL-terminated C string into a new owned Avocet string (`ffi.View<str>.to_owned()`).
/// Invalid UTF-8 is replaced with U+FFFD; a null pointer yields the empty string.
///
/// # Safety
/// `p` must be null or point to a NUL-terminated byte string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_str_from_c(p: *const u8) -> *mut u8 {
    if p.is_null() {
        return unsafe { avocet_str_new(ptr::null(), 0) };
    }
    let bytes = unsafe { std::ffi::CStr::from_ptr(p.cast()) }.to_bytes();
    match std::str::from_utf8(bytes) {
        Ok(s) => unsafe { avocet_str_new(s.as_ptr(), s.len()) },
        Err(_) => {
            let lossy = String::from_utf8_lossy(bytes);
            unsafe { avocet_str_new(lossy.as_ptr(), lossy.len()) }
        }
    }
}

/// Byte length of a NUL-terminated C string (`ffi.View<str>.len()`); `0` for null.
///
/// # Safety
/// `p` must be null or point to a NUL-terminated byte string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_c_strlen(p: *const u8) -> i64 {
    if p.is_null() {
        return 0;
    }
    unsafe { std::ffi::CStr::from_ptr(p.cast()) }
        .to_bytes()
        .len() as i64
}

/// Allocates a new Perceus heap string copying `len` UTF-8 bytes from `ptr`.
///
/// # Safety
/// If `len > 0`, `ptr` must be valid for reads of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_str_new(ptr: *const u8, len: usize) -> *mut u8 {
    let payload_size = str_payload_size(len);
    let payload = avocet_alloc(payload_size, align_of::<u64>());
    unsafe {
        *(payload as *mut u64) = len as u64;
        if len > 0 && !ptr.is_null() {
            ptr::copy_nonoverlapping(ptr, payload.add(size_of::<u64>()), len);
        }
        *payload.add(size_of::<u64>() + len) = 0;
    }
    payload
}

/// Returns the byte length of an Avocet heap string (`0` if null).
///
/// # Safety
/// `s` must be null or a valid payload pointer returned by [`avocet_str_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_str_len(s: *const u8) -> i64 {
    if s.is_null() {
        return 0;
    }
    unsafe { *(s as *const u64) as i64 }
}

/// Helper returning a Rust `&[u8]` view over an Avocet heap string payload.
///
/// # Safety
/// `s` must be null or a valid payload pointer returned by [`avocet_str_new`].
#[inline]
pub unsafe fn avocet_str_bytes<'a>(s: *const u8) -> &'a [u8] {
    if s.is_null() {
        return &[];
    }
    unsafe {
        let len = *(s as *const u64) as usize;
        let data = s.add(size_of::<u64>());
        slice::from_raw_parts(data, len)
    }
}

/// Returns `1` if two Avocet heap strings have identical UTF-8 bytes, `0` otherwise.
///
/// # Safety
/// `a` and `b` must be null or valid Avocet string pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_str_eq(a: *const u8, b: *const u8) -> i64 {
    let ba = unsafe { avocet_str_bytes(a) };
    let bb = unsafe { avocet_str_bytes(b) };
    i64::from(ba == bb)
}

/// Concatenates two Avocet heap strings into a freshly allocated Perceus heap string.
///
/// # Safety
/// `a` and `b` must be null or valid Avocet string pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_str_concat(a: *const u8, b: *const u8) -> *mut u8 {
    let ba = unsafe { avocet_str_bytes(a) };
    let bb = unsafe { avocet_str_bytes(b) };
    let total = ba.len() + bb.len();
    let payload = avocet_alloc(str_payload_size(total), align_of::<u64>());
    unsafe {
        *(payload as *mut u64) = total as u64;
        let dst = payload.add(size_of::<u64>());
        *dst.add(total) = 0;
        if !ba.is_empty() {
            ptr::copy_nonoverlapping(ba.as_ptr(), dst, ba.len());
        }
        if !bb.is_empty() {
            ptr::copy_nonoverlapping(bb.as_ptr(), dst.add(ba.len()), bb.len());
        }
    }
    payload
}

/// Formats an `i64` into a Perceus heap string.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_str_from_i64(val: i64) -> *mut u8 {
    let s = val.to_string();
    unsafe { avocet_str_new(s.as_ptr(), s.len()) }
}

/// Formats an `f64` into a Perceus heap string (matching Avocet canonical display).
#[unsafe(no_mangle)]
pub extern "C" fn avocet_str_from_f64(val: f64) -> *mut u8 {
    let s = val.to_string();
    unsafe { avocet_str_new(s.as_ptr(), s.len()) }
}

/// Formats a `bool` (`0` = false, non-zero = true) into a Perceus heap string.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_str_from_bool(val: i64) -> *mut u8 {
    let s = if val != 0 { "true" } else { "false" };
    unsafe { avocet_str_new(s.as_ptr(), s.len()) }
}

/// Returns `1` if `haystack` contains `needle`, `0` otherwise.
///
/// # Safety
/// `haystack` and `needle` must be null or valid Avocet string pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_str_contains(haystack: *const u8, needle: *const u8) -> i64 {
    let h = std::str::from_utf8(unsafe { avocet_str_bytes(haystack) }).unwrap_or("");
    let n = std::str::from_utf8(unsafe { avocet_str_bytes(needle) }).unwrap_or("");
    i64::from(h.contains(n))
}

/// Returns `1` if `s` starts with `prefix`, `0` otherwise.
///
/// # Safety
/// `s` and `prefix` must be null or valid Avocet string pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_str_starts_with(s: *const u8, prefix: *const u8) -> i64 {
    let hs = std::str::from_utf8(unsafe { avocet_str_bytes(s) }).unwrap_or("");
    let p = std::str::from_utf8(unsafe { avocet_str_bytes(prefix) }).unwrap_or("");
    i64::from(hs.starts_with(p))
}

/// Drops a Perceus heap string, freeing its buffer if last owner.
///
/// # Safety
/// `s` must be null or a valid payload pointer returned by [`avocet_str_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_str_drop(s: *mut u8) -> bool {
    if s.is_null() {
        return false;
    }
    let len = unsafe { *(s as *const u64) as usize };
    unsafe { avocet_drop(s, str_payload_size(len), align_of::<u64>()) }
}

// ============================================================================
// 2. Heap Dynamic Lists / Slices: `AvocetList { len, cap, data: *mut i64 }`
// ============================================================================

#[repr(C)]
pub(crate) struct AvocetList {
    pub(crate) len: usize,
    pub(crate) cap: usize,
    pub(crate) data: *mut i64,
    trace_id: std::sync::atomic::AtomicU64,
}

/// A process-unique diagnostic ID independent of allocator address reuse.
pub(crate) unsafe fn list_trace_id(list: *const u8) -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    if list.is_null() {
        return 0;
    }
    let id = unsafe { &(*list.cast::<AvocetList>()).trace_id };
    let current = id.load(Relaxed);
    if current != 0 {
        return current;
    }
    let next = NEXT.fetch_add(1, Relaxed);
    id.compare_exchange(0, next, Relaxed, Relaxed)
        .map_or_else(|other| other, |_| next)
}

/// Returns a raw slice view of the 64-bit elements stored inside an `AvocetList`.
///
/// # Safety
/// `list` must be null or a valid pointer returned by [`avocet_list_new`].
#[inline]
pub(crate) unsafe fn list_elems_raw<'a>(list: *const u8) -> &'a [i64] {
    if list.is_null() {
        return &[];
    }
    let l = unsafe { &*(list as *const AvocetList) };
    if l.len == 0 || l.data.is_null() {
        &[]
    } else {
        unsafe { slice::from_raw_parts(l.data, l.len) }
    }
}

/// Allocates a Perceus heap list pre-sized to `len` elements (`len == cap == n`) with
/// uninitialized backing storage for SIMD kernels and `std.par` bulk materialization.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_par_alloc_list(len: usize) -> *mut u8 {
    let payload = avocet_alloc(size_of::<AvocetList>(), align_of::<AvocetList>());
    let data = if len > 0 {
        let layout = Layout::array::<i64>(len).expect("avocet-rt: list capacity overflow");
        let raw = unsafe { alloc(layout) as *mut i64 };
        if raw.is_null() {
            handle_alloc_error(layout);
        }
        raw
    } else {
        ptr::null_mut()
    };
    unsafe {
        ptr::write(
            payload as *mut AvocetList,
            AvocetList {
                len,
                cap: len,
                data,
                trace_id: Default::default(),
            },
        );
    }
    crate::alloc::register_alloc_dtor(payload, drop_list_buffer);
    payload
}

/// Allocates a new Perceus heap list with initial capacity `cap`.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_list_new(cap: usize) -> *mut u8 {
    let payload = avocet_alloc(size_of::<AvocetList>(), align_of::<AvocetList>());
    let data = if cap > 0 {
        let layout = Layout::array::<i64>(cap).expect("avocet-rt: list capacity overflow");
        let raw = unsafe { alloc(layout) as *mut i64 };
        if raw.is_null() {
            handle_alloc_error(layout);
        }
        raw
    } else {
        ptr::null_mut()
    };
    unsafe {
        ptr::write(
            payload as *mut AvocetList,
            AvocetList {
                len: 0,
                cap,
                data,
                trace_id: Default::default(),
            },
        );
    }
    crate::alloc::register_alloc_dtor(payload, drop_list_buffer);
    payload
}

/// A new heap list holding the elements of `list`, for MVS copy-on-write: an update of a
/// shared list goes to a copy of its own. Elements are copied as words, so a list of heap values
/// shares them with `list`; the caller then takes a reference to each
/// ([`avocet_list_dup_elems`]).
///
/// # Safety
/// `list` must be null or a valid list (a heap list or a stack list of the same layout).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_copy(list: *const u8) -> *mut u8 {
    let len = unsafe { avocet_list_len(list) } as usize;
    let copy = avocet_list_new(len);
    if len > 0 {
        let src = unsafe { &*(list as *const AvocetList) };
        let dst = unsafe { &mut *(copy as *mut AvocetList) };
        unsafe { ptr::copy_nonoverlapping(src.data, dst.data, len) };
        dst.len = len;
    }
    copy
}

/// MVS copy-on-write of a list, for generated code without a list layout of its own (the LLVM
/// IR of the MLIR pipeline): `list` itself if it is unique, otherwise a copy
/// ([`avocet_list_copy`]) that takes a reference to each element when `elem_rc` is non-zero,
/// after releasing the caller's reference to the original, which keeps its other owners.
///
/// # Safety
/// `list` must be null or a valid list whose elements, when `elem_rc != 0`, are null or live
/// Avocet payloads.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_cow_list(list: *mut u8, elem_rc: i64) -> *mut u8 {
    if list.is_null() {
        return list;
    }
    let hdr = unsafe { &*crate::alloc::header_ptr_const(list) };
    if hdr.is_unique() {
        return list;
    }
    let copy = unsafe { avocet_list_copy(list) };
    if elem_rc != 0 {
        unsafe { avocet_list_dup_elems(copy) };
    }
    let _ = hdr.drop_ref();
    copy
}

/// Appends a 64-bit value to `list`, growing its backing buffer if necessary.
///
/// # Safety
/// `list` must be a valid pointer returned by [`avocet_list_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_push(list: *mut u8, val: i64) {
    if list.is_null() {
        return;
    }
    let l = unsafe { &mut *(list as *mut AvocetList) };
    if l.len == l.cap {
        let new_cap = if l.cap == 0 { 4 } else { l.cap * 2 };
        let new_layout = Layout::array::<i64>(new_cap).expect("avocet-rt: list grow overflow");
        let new_data = unsafe { alloc(new_layout) as *mut i64 };
        if new_data.is_null() {
            handle_alloc_error(new_layout);
        }
        if l.len > 0 && !l.data.is_null() {
            unsafe { ptr::copy_nonoverlapping(l.data, new_data, l.len) };
        }
        if l.cap > 0 && !l.data.is_null() {
            let old_layout = Layout::array::<i64>(l.cap).expect("valid old list layout");
            // RFC-0004 rule 2: foreign code may hold the old buffer address; park it until
            // the final unpin instead of freeing it under the callee.
            if !crate::pin::park_list_buffer_if_pinned(list, l.data, old_layout) {
                unsafe { dealloc(l.data as *mut u8, old_layout) };
            }
        }
        l.data = new_data;
        l.cap = new_cap;
    }
    unsafe {
        *l.data.add(l.len) = val;
    }
    l.len += 1;
}

/// Returns the number of elements in `list` (`0` if null).
///
/// # Safety
/// `list` must be null or a valid pointer returned by [`avocet_list_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_len(list: *const u8) -> i64 {
    if list.is_null() {
        return 0;
    }
    unsafe { (*(list as *const AvocetList)).len as i64 }
}

/// Reads the element at `idx` from `list` (returns `0` on out-of-bounds/null).
///
/// # Safety
/// `list` must be null or a valid pointer returned by [`avocet_list_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_get(list: *const u8, idx: i64) -> i64 {
    if list.is_null() || idx < 0 {
        return 0;
    }
    let l = unsafe { &*(list as *const AvocetList) };
    let u = idx as usize;
    if u >= l.len {
        return 0;
    }
    unsafe { *l.data.add(u) }
}

/// Writes `val` at `idx` in `list` (no-op on out-of-bounds/null).
///
/// # Safety
/// `list` must be null or a valid pointer returned by [`avocet_list_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_set(list: *mut u8, idx: i64, val: i64) {
    if list.is_null() || idx < 0 {
        return;
    }
    let l = unsafe { &mut *(list as *mut AvocetList) };
    let u = idx as usize;
    if u >= l.len {
        return;
    }
    // RFC-0004 rule 2: never overwrite bytes a foreign callee is reading — copy the pinned
    // buffer first (CoW slow path) and mutate the copy.
    if let Some(fresh) =
        unsafe { crate::pin::detach_list_buffer_if_pinned(list, l.data, l.len, l.cap) }
    {
        l.data = fresh;
    }
    unsafe {
        *l.data.add(u) = val;
    }
}

/// Writes `val` at `idx` in `list` and returns the element it displaces, which the caller
/// owns. An out-of-range or null write stores nothing and returns `val` itself, so the
/// caller releases the returned word either way.
///
/// # Safety
/// `list` must be null or a valid pointer returned by [`avocet_list_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_replace(list: *mut u8, idx: i64, val: i64) -> i64 {
    if list.is_null() || idx < 0 {
        return val;
    }
    let l = unsafe { &mut *(list as *mut AvocetList) };
    let u = idx as usize;
    if u >= l.len {
        return val;
    }
    if let Some(fresh) =
        unsafe { crate::pin::detach_list_buffer_if_pinned(list, l.data, l.len, l.cap) }
    {
        l.data = fresh;
    }
    unsafe { std::mem::replace(&mut *l.data.add(u), val) }
}

unsafe extern "C" fn drop_list_buffer(payload: *mut u8) {
    let l = unsafe { &mut *(payload as *mut AvocetList) };
    if l.cap > 0 && !l.data.is_null() {
        let layout = Layout::array::<i64>(l.cap).expect("valid list buffer layout");
        unsafe { dealloc(l.data as *mut u8, layout) };
        l.data = ptr::null_mut();
        l.cap = 0;
        l.len = 0;
    }
}

/// Drops a Perceus heap list, freeing its backing buffer when the last owner drops.
///
/// # Safety
/// `list` must be null or a valid pointer returned by [`avocet_list_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_drop(list: *mut u8) -> bool {
    unsafe {
        avocet_drop_with_dtor(
            list,
            size_of::<AvocetList>(),
            align_of::<AvocetList>(),
            Some(drop_list_buffer),
        )
    }
}

unsafe extern "C" fn drop_str_list_buffer(payload: *mut u8) {
    let l = unsafe { &*(payload as *const AvocetList) };
    for i in 0..l.len {
        unsafe { avocet_str_drop(*l.data.add(i) as *mut u8) };
    }
    unsafe { drop_list_buffer(payload) };
}

/// Drops a Perceus heap list of `str` elements: when the last owner drops, every element
/// string is released before the backing buffer is freed.
///
/// # Safety
/// `list` must be null or a valid pointer returned by [`avocet_list_new`] whose elements are
/// all `str` payload pointers the list owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_drop_str(list: *mut u8) -> bool {
    unsafe {
        avocet_drop_with_dtor(
            list,
            size_of::<AvocetList>(),
            align_of::<AvocetList>(),
            Some(drop_str_list_buffer),
        )
    }
}

unsafe extern "C" fn drop_list_list_buffer(payload: *mut u8) {
    let l = unsafe { &*(payload as *const AvocetList) };
    for i in 0..l.len {
        unsafe { avocet_list_drop(*l.data.add(i) as *mut u8) };
    }
    unsafe { drop_list_buffer(payload) };
}

unsafe extern "C" fn drop_str_list_list_buffer(payload: *mut u8) {
    let l = unsafe { &*(payload as *const AvocetList) };
    for i in 0..l.len {
        unsafe { avocet_list_drop_str(*l.data.add(i) as *mut u8) };
    }
    unsafe { drop_list_buffer(payload) };
}

/// Drops a Perceus heap list of lists (`[[i64]]`, or `[[str]]` when `strings` is set): when
/// the last owner drops, each inner list loses the outer list's reference before the backing
/// buffer is freed. Inner lists hold values or strings, so the release is two levels deep.
///
/// # Safety
/// `list` must be null or a valid pointer returned by [`avocet_list_new`] whose elements are
/// all null or lists the list owns, of `str` elements when `strings` is set and of plain
/// values otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_drop_lists(list: *mut u8, strings: bool) -> bool {
    let dtor: unsafe extern "C" fn(*mut u8) = if strings {
        drop_str_list_list_buffer
    } else {
        drop_list_list_buffer
    };
    unsafe {
        avocet_drop_with_dtor(
            list,
            size_of::<AvocetList>(),
            align_of::<AvocetList>(),
            Some(dtor),
        )
    }
}

unsafe extern "C" fn drop_optional_string(payload: *mut u8) {
    unsafe { avocet_str_drop(avocet_tagged_field(payload, 0) as *mut u8) };
}

/// Releases a `str?` payload and its string when the last reference is gone.
///
/// # Safety
/// `value` must be null or an owned `Some(str)` box.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_optional_str_drop(value: *mut u8) {
    unsafe { avocet_drop_with_dtor(value, 16, 8, Some(drop_optional_string)) };
}

unsafe extern "C" fn drop_optional_string_list(payload: *mut u8) {
    let list = unsafe { &*payload.cast::<AvocetList>() };
    for index in 0..list.len {
        let item = unsafe { *list.data.add(index) } as *mut u8;
        unsafe { avocet_optional_str_drop(item) };
    }
    unsafe { drop_list_buffer(payload) };
}

unsafe extern "C" fn drop_optional_string_lists(payload: *mut u8) {
    let list = unsafe { &*payload.cast::<AvocetList>() };
    for index in 0..list.len {
        let row = unsafe { *list.data.add(index) } as *mut u8;
        unsafe { drop_list_with(row, drop_optional_string_list) };
    }
    unsafe { drop_list_buffer(payload) };
}

unsafe fn drop_list_with(list: *mut u8, drop: unsafe extern "C" fn(*mut u8)) {
    unsafe {
        avocet_drop_with_dtor(
            list,
            size_of::<AvocetList>(),
            align_of::<AvocetList>(),
            Some(drop),
        )
    };
}

/// Drops a list of rows, each a list of nullable strings.
///
/// # Safety
/// The pointer must be null or refer to a live, owned `[[str?]]`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_drop_optional_str_lists(list: *mut u8) {
    unsafe { drop_list_with(list, drop_optional_string_lists) };
}

/// Takes one more reference to every element of `list`. The `std.collections` runtime copies
/// element words into a new list (`reversed`, `slice`, `concat`, `sorted`); a list of heap
/// values then shares its elements, and each needs a reference of its own.
///
/// # Safety
/// `list` must be null or a valid pointer returned by [`avocet_list_new`] whose elements are
/// all null or live Avocet payloads.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_dup_elems(list: *mut u8) {
    if list.is_null() {
        return;
    }
    let l = unsafe { &*(list as *const AvocetList) };
    for i in 0..l.len {
        unsafe { crate::alloc::avocet_dup(*l.data.add(i) as *mut u8) };
    }
}

/// Drops a Perceus heap list whose elements are heap boxes of `elem_size` bytes (tuples,
/// records). When the last owner drops, each element loses the list's reference, the ones
/// that die are released through `elem_scan` on the deferred free-list, and the buffer is freed.
/// A pinned list is parked as a plain list: its elements stay alive.
///
/// # Safety
/// `list` must be null or a valid pointer returned by [`avocet_list_new`] whose elements are
/// all null or live Avocet payloads of `(elem_size, 8)` that `elem_scan` can release.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_list_drop_boxed(
    list: *mut u8,
    elem_size: usize,
    elem_scan: Option<crate::deferred::ChildScanFn>,
) -> bool {
    if list.is_null() {
        return false;
    }
    let hdr = unsafe { &*crate::alloc::header_ptr_const(list) };
    match hdr.drop_ref() {
        crate::header::DropAction::Alive => false,
        crate::header::DropAction::Free if hdr.is_pinned() => {
            crate::pin::park_pinned_object(
                list,
                size_of::<AvocetList>(),
                align_of::<AvocetList>(),
                Some(drop_list_buffer),
            );
            false
        }
        crate::header::DropAction::Free => {
            let l = unsafe { &*(list as *const AvocetList) };
            for i in 0..l.len {
                unsafe {
                    crate::deferred::avocet_enqueue_deferred_child(
                        *l.data.add(i) as *mut u8,
                        elem_size,
                        8,
                        elem_scan,
                    );
                }
            }
            unsafe {
                drop_list_buffer(list);
                crate::alloc::avocet_free(list, size_of::<AvocetList>(), align_of::<AvocetList>());
            }
            crate::deferred::avocet_drain_deferred(usize::MAX);
            true
        }
    }
}

// ============================================================================
// 3. Uniform Tagged Union Boxes (`enum`, `Option<T>`, `Result<T, E>`)
//    Layout: `[ObjHeader (8B) | tag: i64 (8B) | field_0: i64 ... field_{k-1}: i64]`
// ============================================================================

/// Allocates a tagged union box with `tag` and `arity` 64-bit payload slots initialized to `0`.
#[unsafe(no_mangle)]
pub extern "C" fn avocet_tagged_alloc(tag: i64, arity: usize) -> *mut u8 {
    let words = 1 + arity;
    let payload = avocet_alloc(words * size_of::<i64>(), align_of::<i64>());
    unsafe {
        let slots = payload as *mut i64;
        *slots = tag;
        for i in 1..words {
            *slots.add(i) = 0;
        }
    }
    payload
}

/// Allocates a 1-field tagged union box (e.g., `Some(v)`, `Ok(v)`, `Err(e)`, 1-arg enum variant).
#[unsafe(no_mangle)]
pub extern "C" fn avocet_tagged_new1(tag: i64, p0: i64) -> *mut u8 {
    let payload = avocet_alloc(2 * size_of::<i64>(), align_of::<i64>());
    unsafe {
        let slots = payload as *mut i64;
        *slots = tag;
        *slots.add(1) = p0;
    }
    payload
}

/// Reads the discriminant tag of a tagged union box (`-1` if null).
///
/// # Safety
/// `ptr` must be null or a valid pointer returned by [`avocet_tagged_alloc`] / [`avocet_tagged_new1`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_tagged_tag(ptr: *const u8) -> i64 {
    if ptr.is_null() {
        return -1;
    }
    unsafe { *(ptr as *const i64) }
}

/// Reads field `field_idx` (`0`-based, stored at word `1 + field_idx`) from a tagged union box.
///
/// # Safety
/// `ptr` must be a valid pointer with at least `field_idx + 1` payload fields.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_tagged_field(ptr: *const u8, field_idx: usize) -> i64 {
    if ptr.is_null() {
        return 0;
    }
    unsafe { *(ptr as *const i64).add(1 + field_idx) }
}

/// Drops a tagged union box allocated with `arity` payload fields.
///
/// # Safety
/// `ptr` must be null or a valid pointer returned by [`avocet_tagged_alloc`] / [`avocet_tagged_new1`]
/// with matching `arity` (`arity = 1` for [`avocet_tagged_new1`]).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_tagged_drop(ptr: *mut u8, arity: usize) -> bool {
    let words = 1 + arity;
    unsafe { avocet_drop(ptr, words * size_of::<i64>(), align_of::<i64>()) }
}

#[cfg(test)]
mod pin_cow_tests {
    use super::*;
    use crate::pin::{avocet_pin_enter, avocet_pin_exit, pin_stats, reset_pin_stats};

    #[test]
    fn pinned_list_set_and_grow_keep_foreign_view_stable() {
        reset_pin_stats();
        unsafe {
            let list = avocet_list_new(2);
            avocet_list_push(list, 10);
            avocet_list_push(list, 20);
            let l = &*(list as *const AvocetList);
            let foreign_view = l.data as *const i64; // what a C callee received

            avocet_pin_enter(list);
            // Re-entrant mutation while pinned: CoW, the foreign buffer is untouched.
            avocet_list_set(list, 0, 99);
            assert_eq!(*foreign_view, 10, "pinned bytes must not change");
            assert_eq!(avocet_list_get(list, 0), 99, "Avocet sees its own write");
            // Growth while pinned: old buffer parked, not freed.
            avocet_list_push(list, 30);
            avocet_list_push(list, 40);
            avocet_list_push(list, 50);
            assert_eq!(*foreign_view.add(1), 20);
            assert!(avocet_pin_exit(list));

            assert_eq!(avocet_list_len(list), 5);
            assert_eq!(avocet_list_get(list, 4), 50);
            avocet_list_drop(list);
        }
        assert!(pin_stats().cow_detaches >= 2);
    }

    #[test]
    fn unpinned_list_set_stays_in_place() {
        unsafe {
            let list = avocet_list_new(1);
            avocet_list_push(list, 1);
            let before = (*(list as *const AvocetList)).data;
            avocet_list_set(list, 0, 2);
            assert_eq!((*(list as *const AvocetList)).data, before);
            avocet_list_drop(list);
        }
    }
}

#[cfg(test)]
mod c_string_tests {
    use super::*;

    #[test]
    fn heap_strings_are_nul_terminated_for_zero_cost_c_views() {
        // Reclaims the strings the assertions leave behind (LSAN in CI).
        let _heap = crate::alloc::JitAllocScope::enter();
        unsafe {
            let s = avocet_str_new(b"sqlite".as_ptr(), 6);
            let c = avocet_str_as_c_str(s);
            assert_eq!(std::ffi::CStr::from_ptr(c.cast()).to_bytes(), b"sqlite");
            let joined = avocet_str_concat(s, s);
            assert_eq!(
                std::ffi::CStr::from_ptr(avocet_str_as_c_str(joined).cast()).to_bytes(),
                b"sqlitesqlite"
            );
            assert_eq!(avocet_c_strlen(avocet_str_as_c_str(joined)), 12);
            let owned = avocet_str_from_c(c"3.45.1".as_ptr().cast());
            assert_eq!(avocet_str_bytes(owned), b"3.45.1");
            assert_eq!(avocet_str_len(avocet_str_from_c(ptr::null())), 0);
            assert!(avocet_str_drop(owned));
            assert!(avocet_str_drop(joined));
            assert!(avocet_str_drop(s));
        }
    }
}
