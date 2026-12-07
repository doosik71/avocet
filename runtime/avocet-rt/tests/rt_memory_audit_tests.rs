#![allow(unsafe_code)]

use std::mem::{align_of, size_of};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use avocet_rt::{
    AuditScope, JitAllocScope, StaticBox, alloc_at_typed, alloc_typed, avocet_alloc, avocet_drop,
    avocet_drop_deferred, avocet_drop_reuse, avocet_dup, avocet_enqueue_deferred_child,
    avocet_free, avocet_list_new, avocet_list_push, avocet_pin, avocet_promote_atomic,
    avocet_str_concat, avocet_str_drop, avocet_str_new, avocet_tagged_drop, avocet_tagged_new1,
    avocet_unpin, drop_reuse_typed, drop_typed, dup_typed,
};

#[repr(C)]
struct Node {
    val: i64,
    next: *mut u8,
}

unsafe extern "C" fn scan_node_children(payload: *mut u8) {
    let node = unsafe { &mut *(payload as *mut Node) };
    let next = node.next;
    node.next = std::ptr::null_mut();
    if !next.is_null() {
        unsafe {
            avocet_enqueue_deferred_child(
                next,
                size_of::<Node>(),
                align_of::<Node>(),
                Some(scan_node_children),
            );
        }
    }
}

#[repr(C, align(32))]
struct SimdBlock {
    lanes: [f64; 4],
}

static STATIC_PAIR: StaticBox<[i64; 2]> = StaticBox::new([777, 0]);

#[test]
fn audit_zero_leaks_across_fbip_cow_pinned_overaligned_and_static() {
    let scope = AuditScope::enter();

    // 1. Unique FBIP fast path: 1,000 updates with 0 extra allocations and 0 leaks.
    let mut node = alloc_typed(Node {
        val: 0,
        next: std::ptr::null_mut(),
    });
    for i in 1..=1_000_i64 {
        unsafe {
            let tok = drop_reuse_typed(node);
            assert!(tok.is_some(), "unique node must reuse in-place");
            node = alloc_at_typed(
                tok,
                Node {
                    val: i,
                    next: std::ptr::null_mut(),
                },
            );
        }
    }
    unsafe {
        assert_eq!((*node.as_ptr()).val, 1_000);
        assert!(drop_typed(node));
    }

    // 2. Shared CoW slow path + pinned CoW path.
    let shared = alloc_typed(Node {
        val: 10,
        next: std::ptr::null_mut(),
    });
    unsafe {
        dup_typed(shared);
        let tok = drop_reuse_typed(shared);
        assert!(tok.is_none(), "shared node must trigger CoW");
        let fresh = alloc_at_typed(
            tok,
            Node {
                val: 20,
                next: std::ptr::null_mut(),
            },
        );
        assert!(drop_typed(fresh));

        // Now `shared` is unique again; pin it and confirm CoW without freeing pinned buffer!
        avocet_pin(shared.as_ptr() as *mut u8);
        let pinned_tok = drop_reuse_typed(shared);
        assert!(pinned_tok.is_none(), "pinned node must trigger CoW");
        let cow_copy = alloc_at_typed(
            pinned_tok,
            Node {
                val: 30,
                next: std::ptr::null_mut(),
            },
        );
        avocet_unpin(shared.as_ptr() as *mut u8);
        assert!(drop_typed(cow_copy));
        assert!(drop_typed(shared));
    }

    // 3. Overaligned 32-byte payload (header still at payload_ptr - 8).
    let simd = alloc_typed(SimdBlock {
        lanes: [1.0, 2.0, 3.0, 4.0],
    });
    assert_eq!((simd.as_ptr() as usize) % 32, 0);
    unsafe {
        assert!(drop_typed(simd));
    }

    // 4. StaticConst immortal object: dup/drop/drop_reuse never allocate or free.
    unsafe {
        let sp = STATIC_PAIR.as_payload_ptr() as *mut u8;
        avocet_dup(sp);
        assert!(!avocet_drop(
            sp,
            size_of::<[i64; 2]>(),
            align_of::<[i64; 2]>()
        ));
        assert!(avocet_drop_reuse(sp).is_null());
    }

    let report = scope.finish();
    assert!(report.is_clean(), "expected clean audit report: {report:?}");
    assert_eq!(report.reuse_hits, 1_000);
    assert_eq!(report.cow_allocs, 2);
}

#[test]
fn audit_zero_leaks_across_deferred_drop_and_collections() {
    let scope = AuditScope::enter();

    // Build a 100,000-node chain and reclaim via deferred drop in O(1) stack space.
    let mut head: *mut u8 = std::ptr::null_mut();
    for i in 0..100_000_i64 {
        let p = avocet_alloc(size_of::<Node>(), align_of::<Node>());
        unsafe {
            std::ptr::write(p as *mut Node, Node { val: i, next: head });
        }
        head = p;
    }
    unsafe {
        assert!(avocet_drop_deferred(
            head,
            size_of::<Node>(),
            align_of::<Node>(),
            Some(scan_node_children),
        ));
    }

    // Strings & tagged boxes
    unsafe {
        let s1 = avocet_str_new(b"hello ".as_ptr(), 6);
        let s2 = avocet_str_new(b"perceus".as_ptr(), 7);
        let s3 = avocet_str_concat(s1, s2);
        let b = avocet_tagged_new1(0, s3 as i64);
        assert!(avocet_tagged_drop(b, 1));
        assert!(avocet_str_drop(s3));
        assert!(avocet_str_drop(s2));
        assert!(avocet_str_drop(s1));
    }

    let report = scope.finish();
    assert!(report.is_clean(), "expected zero leaks: {report:?}");
    assert_eq!(report.allocs, 100_004);
    assert_eq!(report.frees, 100_004);
}

#[test]
fn audit_detects_double_free_and_layout_mismatch_safely() {
    let scope = AuditScope::enter();
    unsafe {
        let p = avocet_alloc(16, 8);
        avocet_free(p, 16, 8);
        // Intentional double-free caught safely by AuditScope without UB.
        avocet_free(p, 16, 8);

        let q = avocet_alloc(24, 8);
        // Intentional mismatched size caught safely (freed with recorded valid layout).
        avocet_free(q, 16, 8);
    }
    let report = scope.finish();
    assert_eq!(report.leaked_objects, 0);
    assert_eq!(report.double_free_attempts, 1);
    assert_eq!(report.layout_mismatches, 1);
    assert!(!report.is_clean());
}

#[test]
fn audit_jit_alloc_scope_reclaims_surviving_lists_and_strings_without_leaks() {
    let outer = AuditScope::enter();
    {
        let jit = JitAllocScope::enter();
        unsafe {
            let list = avocet_list_new(1);
            for i in 0..32_i64 {
                avocet_list_push(list, i);
            }
            let _s = avocet_str_new(b"surviving-jit-str".as_ptr(), 17);
            let _t = avocet_tagged_new1(1, 99);
            // Intentionally leave list, string, and tagged box alive at scope exit
            // (simulating an early contract trap in a JIT test).
        }
        let inner_report = jit.reclaim_and_finish();
        assert!(
            inner_report.is_clean(),
            "JitAllocScope must reclaim all survivors cleanly: {inner_report:?}"
        );
        assert_eq!(inner_report.reclaimed_on_teardown, 3);
    }
    let outer_report = outer.finish();
    assert!(
        outer_report.is_clean(),
        "outer scope must see zero leaks: {outer_report:?}"
    );
}

#[test]
fn audit_shared_atomic_drop_reuse_race_never_leaks_or_double_frees() {
    // Regression test for the SharedAtomic TOCTOU race in `avocet_drop_reuse`:
    // Two threads race `drop` vs `drop_reuse` on 4,000 promoted SharedAtomic objects.
    // Every object must be freed or reclaimed as a reuse token EXACTLY once (no leak, no double free).
    const ITERATIONS: usize = 4_000;
    let total_freed = Arc::new(AtomicUsize::new(0));

    for i in 0..ITERATIONS {
        let p = avocet_alloc(size_of::<Node>(), align_of::<Node>()) as usize;
        unsafe {
            std::ptr::write(
                p as *mut Node,
                Node {
                    val: i as i64,
                    next: std::ptr::null_mut(),
                },
            );
            avocet_promote_atomic(p as *mut u8);
            // Two logical owners (ref_count = 1).
            avocet_dup(p as *mut u8);
        }

        let freed_a = Arc::clone(&total_freed);
        let freed_b = Arc::clone(&total_freed);

        let t1 = thread::spawn(move || unsafe {
            let tok = avocet_drop_reuse(p as *mut u8);
            if !tok.is_null() {
                // We became sole owner and received a valid reuse token: free it once!
                avocet_free(tok, size_of::<Node>(), align_of::<Node>());
                freed_a.fetch_add(1, Ordering::Relaxed);
            }
        });

        let t2 = thread::spawn(move || unsafe {
            if avocet_drop(p as *mut u8, size_of::<Node>(), align_of::<Node>()) {
                freed_b.fetch_add(1, Ordering::Relaxed);
            }
        });

        t1.join().unwrap();
        t2.join().unwrap();
    }

    assert_eq!(
        total_freed.load(Ordering::Relaxed),
        ITERATIONS,
        "every SharedAtomic object must be reclaimed exactly once (0 leaks, 0 double-frees)"
    );
}
