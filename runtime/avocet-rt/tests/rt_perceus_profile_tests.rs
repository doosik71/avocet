#![allow(unsafe_code)]

use std::hint::black_box;
use std::mem::{align_of, size_of};
use std::time::Instant;

use avocet_rt::{
    AuditScope, alloc_at_typed, alloc_typed, avocet_alloc, avocet_drain_deferred,
    avocet_drop_deferred, avocet_drop_deferred_budget, avocet_enqueue_deferred_child,
    avocet_promote_atomic, drop_reuse_typed, drop_typed, dup_typed,
};

#[repr(C)]
struct ProfileNode {
    val: i64,
    next: *mut u8,
}

unsafe extern "C" fn scan_profile_node(payload: *mut u8) {
    let node = unsafe { &mut *(payload as *mut ProfileNode) };
    let next = node.next;
    node.next = std::ptr::null_mut();
    if !next.is_null() {
        unsafe {
            avocet_enqueue_deferred_child(
                next,
                size_of::<ProfileNode>(),
                align_of::<ProfileNode>(),
                Some(scan_profile_node),
            );
        }
    }
}

#[test]
fn profile_fbip_reuse_vs_naive_alloc_free_100k() {
    const N: i64 = 100_000;

    // 1. Perceus FBIP fast path (1 alloc, 1 free, 100,000 in-place reuses)
    let fbip_scope = AuditScope::enter();
    let t_fbip = Instant::now();
    let mut cur = alloc_typed(ProfileNode {
        val: 0,
        next: std::ptr::null_mut(),
    });
    for i in 1..=N {
        unsafe {
            let tok = drop_reuse_typed(cur);
            cur = alloc_at_typed(
                tok,
                ProfileNode {
                    val: black_box(i),
                    next: std::ptr::null_mut(),
                },
            );
        }
    }
    let fbip_final = unsafe { (*cur.as_ptr()).val };
    unsafe {
        assert!(drop_typed(cur));
    }
    let fbip_us = t_fbip.elapsed().as_micros();
    let fbip_audit = fbip_scope.finish();

    assert_eq!(fbip_final, N);
    assert!(fbip_audit.is_clean(), "FBIP leaked: {fbip_audit:?}");
    assert_eq!(fbip_audit.allocs, 1);
    assert_eq!(fbip_audit.frees, 1);
    assert_eq!(fbip_audit.reuse_hits, N as u64);
    assert_eq!(fbip_audit.cow_allocs, 0);

    // 2. Baseline naive heap alloc + free per update (N+1 allocs, N+1 frees)
    let base_scope = AuditScope::enter();
    let t_base = Instant::now();
    let mut cur_b = alloc_typed(ProfileNode {
        val: 0,
        next: std::ptr::null_mut(),
    });
    for i in 1..=N {
        unsafe {
            let next_b = alloc_typed(ProfileNode {
                val: black_box(i),
                next: std::ptr::null_mut(),
            });
            assert!(drop_typed(cur_b));
            cur_b = next_b;
        }
    }
    let base_final = unsafe { (*cur_b.as_ptr()).val };
    unsafe {
        assert!(drop_typed(cur_b));
    }
    let base_us = t_base.elapsed().as_micros();
    let base_audit = base_scope.finish();

    assert_eq!(base_final, N);
    assert!(base_audit.is_clean(), "baseline leaked: {base_audit:?}");
    assert_eq!(base_audit.allocs, (N + 1) as u64);
    assert_eq!(base_audit.frees, (N + 1) as u64);

    eprintln!(
        "[PROFILE FBIP 100k] fbip={}us (allocs=1, reuse_hits={}) vs naive={}us (allocs={})",
        fbip_us, fbip_audit.reuse_hits, base_us, base_audit.allocs
    );
}

#[test]
fn profile_thread_local_vs_shared_atomic_rc_200k() {
    const N: usize = 200_000;
    let scope = AuditScope::enter();

    let tl = alloc_typed(ProfileNode {
        val: 1,
        next: std::ptr::null_mut(),
    });
    let t_tl = Instant::now();
    for _ in 0..N {
        unsafe {
            dup_typed(tl);
            assert!(!drop_typed(tl));
        }
    }
    let tl_us = t_tl.elapsed().as_micros();

    let sa = alloc_typed(ProfileNode {
        val: 2,
        next: std::ptr::null_mut(),
    });
    unsafe {
        avocet_promote_atomic(sa.as_ptr() as *mut u8);
    }
    let t_sa = Instant::now();
    for _ in 0..N {
        unsafe {
            dup_typed(sa);
            assert!(!drop_typed(sa));
        }
    }
    let sa_us = t_sa.elapsed().as_micros();

    unsafe {
        assert!(drop_typed(tl));
        assert!(drop_typed(sa));
    }
    let audit = scope.finish();
    assert!(audit.is_clean(), "RC profile leaked: {audit:?}");

    eprintln!(
        "[PROFILE RC 200k] thread_local={}us vs shared_atomic={}us",
        tl_us, sa_us
    );
}

#[test]
fn profile_deferred_drop_1m_and_frame_budget() {
    const DEEP: usize = 1_000_000;
    const BUDGET_NODES: usize = 10_000;
    const FRAME_BUDGET: usize = 256;

    // 1. 1,000,000-node deep linked list O(1) stack deferred drop
    let mut head: *mut u8 = std::ptr::null_mut();
    for i in 0..DEEP {
        let p = avocet_alloc(size_of::<ProfileNode>(), align_of::<ProfileNode>());
        unsafe {
            std::ptr::write(
                p as *mut ProfileNode,
                ProfileNode {
                    val: i as i64,
                    next: head,
                },
            );
        }
        head = p;
    }
    let t_deep = Instant::now();
    unsafe {
        assert!(avocet_drop_deferred(
            head,
            size_of::<ProfileNode>(),
            align_of::<ProfileNode>(),
            Some(scan_profile_node),
        ));
    }
    let deep_ms = t_deep.elapsed().as_secs_f64() * 1000.0;

    // 2. Frame-budget incremental draining (256 nodes per slice over 10,000-node chain)
    let budget_scope = AuditScope::enter();
    let mut bhead: *mut u8 = std::ptr::null_mut();
    for i in 0..BUDGET_NODES {
        let p = avocet_alloc(size_of::<ProfileNode>(), align_of::<ProfileNode>());
        unsafe {
            std::ptr::write(
                p as *mut ProfileNode,
                ProfileNode {
                    val: i as i64,
                    next: bhead,
                },
            );
        }
        bhead = p;
    }
    let mut total_drained = 0usize;
    let mut max_slice_us = 0u128;
    let mut slices = 0usize;
    unsafe {
        assert!(avocet_drop_deferred_budget(
            bhead,
            size_of::<ProfileNode>(),
            align_of::<ProfileNode>(),
            Some(scan_profile_node),
            0,
        ));
    }
    loop {
        let ts = Instant::now();
        let n = avocet_drain_deferred(FRAME_BUDGET);
        let us = ts.elapsed().as_micros();
        if n == 0 {
            break;
        }
        total_drained += n;
        slices += 1;
        if us > max_slice_us {
            max_slice_us = us;
        }
    }
    let audit = budget_scope.finish();
    assert_eq!(total_drained, BUDGET_NODES);
    assert!(audit.is_clean(), "deferred budget leaked: {audit:?}");

    eprintln!(
        "[PROFILE DEFERRED] 1M_nodes={:.2}ms | 10k_budget_256: slices={}, max_slice={}us",
        deep_ms, slices, max_slice_us
    );
}
