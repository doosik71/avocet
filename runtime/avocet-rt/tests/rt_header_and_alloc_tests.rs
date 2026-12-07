//! Week 17 unit & integration test suite for `avocet-rt`:
//! 64-bit Perceus header bit layout, thread-local non-atomic RC (`kind=00`),
//! immortal static constants (`kind=10`), atomic promotion (`kind=01`),
//! over-aligned heap allocation, FFI pinning, and FBIP (`drop_reuse` + `alloc_at`).

#![allow(unsafe_code)]

use std::mem::{align_of, size_of};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use avocet_rt::{
    DropAction, FLAG_DEBUG_INVARIANT, FLAG_PINNED, FLAGS_MASK, HeaderKind, KIND_MASK, ObjHeader,
    RC_MASK, RC_MAX, StaticBox, alloc_at_typed, alloc_stats, alloc_typed, avocet_alloc,
    avocet_drop, avocet_drop_reuse, avocet_drop_with_dtor, avocet_dup, avocet_header_raw,
    avocet_is_pinned, avocet_is_unique, avocet_pin, avocet_promote_atomic, avocet_unpin,
    drop_reuse_typed, drop_typed, dup_typed, header_ptr_const, object_layout, reset_alloc_stats,
};

#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq)]
struct Temperature {
    celsius: f64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Node {
    val: i64,
    next: usize,
}

#[repr(C, align(64))]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct SimdBlock {
    lanes: [u64; 8],
}

static STATIC_TEMP: StaticBox<Temperature> = StaticBox::new(Temperature { celsius: 25.0 });

#[test]
fn header_size_align_and_bitfield_layout() {
    assert_eq!(size_of::<ObjHeader>(), 8);
    assert_eq!(align_of::<ObjHeader>(), 8);
    assert_eq!(RC_MASK, 0x0FFF_FFFF_FFFF_FFFF);
    assert_eq!(KIND_MASK, 0x3000_0000_0000_0000);
    assert_eq!(FLAGS_MASK, 0xC000_0000_0000_0000);
    assert_eq!(RC_MASK | KIND_MASK | FLAGS_MASK, u64::MAX);
    assert_eq!(RC_MASK & KIND_MASK, 0);
    assert_eq!(KIND_MASK & FLAGS_MASK, 0);
    assert_eq!(RC_MASK & FLAGS_MASK, 0);

    // Fresh ThreadLocal header must be raw 0 (branch-prediction fast path)
    let tl = ObjHeader::new_thread_local();
    assert_eq!(tl.load_raw(), 0);
    assert_eq!(tl.ref_count(), 0);
    assert_eq!(tl.strong_count(), Some(1));
    assert_eq!(tl.kind(), HeaderKind::ThreadLocal);
    assert_eq!(tl.flags_bits(), 0);
    assert!(!tl.is_pinned());
    assert!(!tl.has_debug_invariant());
    assert!(tl.is_unique());
    assert!(tl.is_reusable());

    // Round-trip every (kind, flags, rc) combination cleanly
    for kind in [
        HeaderKind::ThreadLocal,
        HeaderKind::SharedAtomic,
        HeaderKind::StaticConst,
        HeaderKind::Reserved,
    ] {
        for flags in 0u8..=3u8 {
            for rc in [0u64, 1, 42, 1 << 40, RC_MAX] {
                let h = ObjHeader::from_parts(rc, kind, flags);
                assert_eq!(h.ref_count(), rc);
                assert_eq!(h.kind(), kind);
                assert_eq!(h.flags_bits(), flags);
                assert_eq!(h.is_pinned(), (flags & 0b01) != 0);
                assert_eq!(h.has_debug_invariant(), (flags & 0b10) != 0);
            }
        }
    }
}

#[test]
fn thread_local_non_atomic_dup_drop_lifecycle() {
    let h = ObjHeader::new_thread_local();
    h.set_debug_invariant(true);
    assert!(h.is_unique());
    assert_eq!(h.ref_count(), 0);
    assert_eq!(h.strong_count(), Some(1));

    // dup: 0 -> 1 -> 2 -> 3 (logical owners: 1 -> 2 -> 3 -> 4)
    h.dup();
    assert!(!h.is_unique());
    assert_eq!(h.ref_count(), 1);
    assert_eq!(h.strong_count(), Some(2));

    h.dup();
    h.dup();
    assert_eq!(h.ref_count(), 3);
    assert_eq!(h.strong_count(), Some(4));
    assert_eq!(h.kind(), HeaderKind::ThreadLocal);
    assert!(h.has_debug_invariant());
    assert!(!h.is_pinned());

    // drop: 3 -> 2 -> 1 -> 0 -> Free
    assert_eq!(h.drop_ref(), DropAction::Alive);
    assert_eq!(h.ref_count(), 2);
    assert_eq!(h.drop_ref(), DropAction::Alive);
    assert_eq!(h.ref_count(), 1);
    assert_eq!(h.drop_ref(), DropAction::Alive);
    assert_eq!(h.ref_count(), 0);
    assert!(h.is_unique());
    assert_eq!(h.drop_ref(), DropAction::Free);
    // Header bits remain intact even on Free decision
    assert_eq!(h.kind(), HeaderKind::ThreadLocal);
    assert!(h.has_debug_invariant());
}

#[test]
fn static_const_path_ignores_dup_drop_pin_and_reuse() {
    reset_alloc_stats();

    let hdr = STATIC_TEMP.header();
    assert_eq!(hdr.kind(), HeaderKind::StaticConst);
    assert_eq!(hdr.ref_count(), 0);
    assert_eq!(hdr.strong_count(), None);
    assert!(!hdr.is_unique());
    assert!(!hdr.is_reusable());
    let initial_raw = hdr.load_raw();
    assert_eq!(initial_raw, 0b10u64 << 60);

    let payload = STATIC_TEMP.as_payload_ptr() as *mut u8;
    unsafe {
        // Verify header sits strictly at payload_ptr - 8
        assert_eq!(header_ptr_const(payload), hdr as *const ObjHeader);
        assert_eq!(avocet_header_raw(payload), initial_raw);
        assert!(!avocet_is_unique(payload));

        for _ in 0..100 {
            avocet_dup(payload);
        }
        assert_eq!(avocet_header_raw(payload), initial_raw);

        avocet_pin(payload);
        assert!(!avocet_is_pinned(payload));
        assert_eq!(avocet_header_raw(payload), initial_raw);

        for _ in 0..100 {
            let freed = avocet_drop(payload, size_of::<Temperature>(), align_of::<Temperature>());
            assert!(!freed, "StaticConst must never be freed");
        }
        assert_eq!(avocet_header_raw(payload), initial_raw);

        let token = avocet_drop_reuse(payload);
        assert!(token.is_null(), "StaticConst must never be reused in-place");
    }

    assert_eq!(STATIC_TEMP.get().celsius, 25.0);
    let stats = alloc_stats();
    assert_eq!(stats.alloc_count, 0);
    assert_eq!(stats.free_count, 0);
}

#[test]
fn flags_pinned_and_debug_invariant_do_not_corrupt_rc_or_kind() {
    let h = ObjHeader::new_thread_local();
    h.dup();
    h.dup();
    assert_eq!(h.ref_count(), 2);

    h.set_pinned(true);
    assert!(h.is_pinned());
    assert!(!h.has_debug_invariant());
    assert_eq!(h.ref_count(), 2);
    assert_eq!(h.kind(), HeaderKind::ThreadLocal);
    assert_eq!(h.load_raw() & FLAG_PINNED, FLAG_PINNED);

    h.set_debug_invariant(true);
    assert!(h.is_pinned());
    assert!(h.has_debug_invariant());
    assert_eq!(h.load_raw() & FLAG_DEBUG_INVARIANT, FLAG_DEBUG_INVARIANT);
    assert_eq!(h.ref_count(), 2);

    h.promote_to_atomic();
    assert_eq!(h.kind(), HeaderKind::SharedAtomic);
    assert!(h.is_pinned());
    assert!(h.has_debug_invariant());
    assert_eq!(h.ref_count(), 2);

    h.set_pinned(false);
    assert!(!h.is_pinned());
    assert!(h.has_debug_invariant());
    assert_eq!(h.ref_count(), 2);
    assert_eq!(h.kind(), HeaderKind::SharedAtomic);
}

#[test]
fn rc_60bit_saturation_promotes_to_static_const_without_overflow() {
    let h = ObjHeader::from_parts(RC_MAX, HeaderKind::ThreadLocal, 0b01);
    assert_eq!(h.ref_count(), RC_MAX);
    assert_eq!(h.kind(), HeaderKind::ThreadLocal);

    // One more dup saturates into immortal StaticConst rather than overflowing into kind/flags.
    h.dup();
    assert_eq!(h.kind(), HeaderKind::StaticConst);
    assert!(h.is_pinned());
    assert_eq!(h.drop_ref(), DropAction::Alive);
}

#[test]
fn heap_allocator_standard_and_overaligned_objects_preserve_header_at_minus_8() {
    reset_alloc_stats();

    // Standard <= 8B alignment: overhead must be strictly 8 bytes!
    let (layout_temp, offset_temp) =
        object_layout(size_of::<Temperature>(), align_of::<Temperature>());
    assert_eq!(offset_temp, 8);
    assert_eq!(layout_temp.size(), 8 + size_of::<Temperature>());

    // Over-aligned (64B) SIMD struct: payload_ptr is 64B-aligned and header sits at payload_ptr - 8.
    let simd = alloc_typed(SimdBlock {
        lanes: [1, 2, 3, 4, 5, 6, 7, 8],
    });
    assert_eq!((simd.as_ptr() as usize) % 64, 0);
    unsafe {
        let hdr = &*header_ptr_const(simd.as_ptr() as *const u8);
        assert_eq!(hdr.load_raw(), 0);
        assert_eq!(hdr.kind(), HeaderKind::ThreadLocal);
        assert_eq!(simd.as_ref().lanes[7], 8);
        assert!(drop_typed(simd));
    }

    // Verify custom destructor callback fires ONLY on final drop
    static DTOR_CALLS: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn count_dtor(_ptr: *mut u8) {
        DTOR_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    let raw = avocet_alloc(size_of::<i64>(), align_of::<i64>());
    unsafe {
        *(raw as *mut i64) = 999;
        avocet_dup(raw);
        assert!(!avocet_drop_with_dtor(
            raw,
            size_of::<i64>(),
            align_of::<i64>(),
            Some(count_dtor)
        ));
        assert_eq!(DTOR_CALLS.load(Ordering::SeqCst), 0);
        assert!(avocet_drop_with_dtor(
            raw,
            size_of::<i64>(),
            align_of::<i64>(),
            Some(count_dtor)
        ));
        assert_eq!(DTOR_CALLS.load(Ordering::SeqCst), 1);
    }

    let stats = alloc_stats();
    assert_eq!(stats.alloc_count, 2);
    assert_eq!(stats.free_count, 2);
    assert_eq!(stats.live_objects, 0);
    assert_eq!(stats.live_bytes, 0);
}

#[test]
fn perceus_fbip_unique_reuses_in_place_with_zero_malloc_free() {
    reset_alloc_stats();

    let mut cur = alloc_typed(Node { val: 0, next: 0 });
    let original_addr = cur.as_ptr() as usize;

    // Simulate RFC-0001 §3 `increment_head(Node)` 1,000 times on a uniquely owned Node.
    for i in 1..=1000i64 {
        unsafe {
            let old_val = cur.as_ref().val;
            let old_next = cur.as_ref().next;
            let token = drop_reuse_typed(cur);
            assert!(
                token.is_some(),
                "unique unpinned node must yield reuse token"
            );
            cur = alloc_at_typed(
                token,
                Node {
                    val: old_val + 1,
                    next: old_next,
                },
            );
            assert_eq!(cur.as_ptr() as usize, original_addr);
            assert_eq!(cur.as_ref().val, i);
        }
    }

    let mid_stats = alloc_stats();
    assert_eq!(
        mid_stats.alloc_count, 1,
        "expected 0 extra mallocs during FBIP"
    );
    assert_eq!(mid_stats.free_count, 0, "expected 0 frees during FBIP");
    assert_eq!(mid_stats.reuse_hits, 1000);
    assert_eq!(mid_stats.cow_allocs, 0);
    assert_eq!(mid_stats.live_objects, 1);

    unsafe {
        assert!(drop_typed(cur));
    }
    let final_stats = alloc_stats();
    assert_eq!(final_stats.live_objects, 0);
    assert_eq!(final_stats.live_bytes, 0);
}

#[test]
fn perceus_fbip_shared_and_pinned_objects_trigger_cow_slow_path() {
    reset_alloc_stats();

    // 1. Shared object (rc > 0) must CoW and leave original untouched
    let orig = alloc_typed(Node { val: 10, next: 0 });
    unsafe {
        dup_typed(orig);
        let token = drop_reuse_typed(orig);
        assert!(token.is_none(), "shared node cannot be reused in-place");
        let updated = alloc_at_typed(token, Node { val: 11, next: 0 });
        assert_ne!(updated.as_ptr(), orig.as_ptr());
        assert_eq!(orig.as_ref().val, 10);
        assert_eq!(updated.as_ref().val, 11);
        assert!(avocet_is_unique(orig.as_ptr() as *const u8));
        assert!(drop_typed(orig));
        assert!(drop_typed(updated));
    }

    // 2. Pinned unique object (rc == 0, flags.pinned == 1) must ALSO trigger CoW so FFI pointer stays valid!
    let pinned = alloc_typed(Node { val: 42, next: 0 });
    unsafe {
        avocet_pin(pinned.as_ptr() as *mut u8);
        assert!(avocet_is_pinned(pinned.as_ptr() as *const u8));
        assert!(avocet_is_unique(pinned.as_ptr() as *const u8));

        let token = drop_reuse_typed(pinned);
        assert!(
            token.is_none(),
            "pinned object must never be reused in-place"
        );
        let cow_copy = alloc_at_typed(token, Node { val: 99, next: 0 });
        assert_ne!(cow_copy.as_ptr(), pinned.as_ptr());
        assert_eq!(pinned.as_ref().val, 42);
        assert_eq!(cow_copy.as_ref().val, 99);

        avocet_unpin(pinned.as_ptr() as *mut u8);
        assert!(drop_typed(pinned));
        assert!(drop_typed(cow_copy));
    }

    let stats = alloc_stats();
    assert_eq!(stats.cow_allocs, 2);
    assert_eq!(stats.reuse_hits, 0);
    assert_eq!(stats.live_objects, 0);
    assert_eq!(stats.live_bytes, 0);
}

#[test]
fn promote_to_atomic_and_multithreaded_shared_rc_stress() {
    let obj = alloc_typed(Node { val: 777, next: 0 });
    let addr = obj.as_ptr() as usize;

    unsafe {
        avocet_promote_atomic(obj.as_ptr() as *mut u8);
        let hdr = &*header_ptr_const(obj.as_ptr() as *const u8);
        assert_eq!(hdr.kind(), HeaderKind::SharedAtomic);
        assert!(hdr.is_unique());
    }

    // Spawn 8 worker threads, each holding a dup'd reference and doing 500 dup/drop cycles.
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for _ in 0..8 {
        unsafe { avocet_dup(addr as *mut u8) };
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let ptr = addr as *mut u8;
            b.wait();
            for _ in 0..500 {
                unsafe {
                    avocet_dup(ptr);
                    let val = (*(ptr as *const Node)).val;
                    assert_eq!(val, 777);
                    let freed = avocet_drop(ptr, size_of::<Node>(), align_of::<Node>());
                    assert!(!freed);
                }
            }
            unsafe {
                let freed = avocet_drop(ptr, size_of::<Node>(), align_of::<Node>());
                assert!(!freed, "main thread still holds root owner");
            }
        }));
    }

    for h in handles {
        h.join().expect("worker thread panicked");
    }

    unsafe {
        let hdr = &*header_ptr_const(obj.as_ptr() as *const u8);
        assert_eq!(hdr.kind(), HeaderKind::SharedAtomic);
        assert_eq!(hdr.ref_count(), 0);
        assert!(hdr.is_unique());
        assert!(drop_typed(obj));
    }
}
