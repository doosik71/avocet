//! Week 20 Deferred Drop stress & correctness tests for `avocet-rt`.
//!
//! Exit Criteria: Dropping a 1,000,000-node deep linked list triggers **0 stack overflow**
//! and leaves **0 leaked objects** (`live_objects == 0`, `live_bytes == 0`).

#![allow(unsafe_code)]

use std::mem::{align_of, size_of};
use std::ptr;

use avocet_rt::{
    alloc_stats, alloc_typed, avocet_deferred_pending, avocet_drain_deferred, avocet_drop_deferred,
    avocet_drop_deferred_budget, avocet_dup, avocet_enqueue_deferred_child, deferred_drop_stats,
    reset_alloc_stats, reset_deferred_drop_stats,
};

#[repr(C)]
struct ListNode {
    val: i64,
    next: *mut u8,
}

unsafe extern "C" fn scan_list_node(payload_ptr: *mut u8) {
    let node = unsafe { &*(payload_ptr as *const ListNode) };
    if !node.next.is_null() {
        unsafe {
            avocet_enqueue_deferred_child(
                node.next,
                size_of::<ListNode>(),
                align_of::<ListNode>(),
                Some(scan_list_node),
            );
        }
    }
}

#[repr(C)]
struct TreeNode {
    val: i64,
    left: *mut u8,
    right: *mut u8,
}

unsafe extern "C" fn scan_tree_node(payload_ptr: *mut u8) {
    let node = unsafe { &*(payload_ptr as *const TreeNode) };
    if !node.left.is_null() {
        unsafe {
            avocet_enqueue_deferred_child(
                node.left,
                size_of::<TreeNode>(),
                align_of::<TreeNode>(),
                Some(scan_tree_node),
            );
        }
    }
    if !node.right.is_null() {
        unsafe {
            avocet_enqueue_deferred_child(
                node.right,
                size_of::<TreeNode>(),
                align_of::<TreeNode>(),
                Some(scan_tree_node),
            );
        }
    }
}

#[test]
fn deferred_drop_reclaims_one_million_deep_linked_list_without_stack_overflow() {
    reset_alloc_stats();
    reset_deferred_drop_stats();

    const DEPTH: usize = 1_000_000;
    let mut head: *mut u8 = ptr::null_mut();
    for i in 0..DEPTH {
        let node = alloc_typed(ListNode {
            val: i as i64,
            next: head,
        });
        head = node.as_ptr() as *mut u8;
    }

    let before_drop = alloc_stats();
    assert_eq!(before_drop.alloc_count, DEPTH as u64);
    assert_eq!(before_drop.live_objects, DEPTH as u64);

    // Drop the 1,000,000-node chain iteratively via thread-local free-list (O(1) stack!).
    let dropped = unsafe {
        avocet_drop_deferred(
            head,
            size_of::<ListNode>(),
            align_of::<ListNode>(),
            Some(scan_list_node),
        )
    };
    assert!(dropped);

    let after_drop = alloc_stats();
    assert_eq!(after_drop.alloc_count, DEPTH as u64);
    assert_eq!(after_drop.free_count, DEPTH as u64);
    assert_eq!(after_drop.live_objects, 0, "expected zero leaked nodes");
    assert_eq!(after_drop.live_bytes, 0, "expected zero leaked bytes");

    let dd_stats = deferred_drop_stats();
    assert_eq!(dd_stats.enqueued_total, DEPTH as u64);
    assert_eq!(dd_stats.reclaimed_total, DEPTH as u64);
    assert_eq!(dd_stats.pending_len, 0);
    // For a singly-linked list, the thread-local queue holds at most 1 node at a time!
    assert_eq!(dd_stats.max_queue_len, 1);
}

#[test]
fn deferred_drop_incremental_budget_drains_without_frame_spikes() {
    reset_alloc_stats();
    reset_deferred_drop_stats();

    const COUNT: usize = 500;
    let mut head: *mut u8 = ptr::null_mut();
    for i in 0..COUNT {
        let node = alloc_typed(ListNode {
            val: i as i64,
            next: head,
        });
        head = node.as_ptr() as *mut u8;
    }

    // Reclaim at most 100 nodes per frame tick!
    let started = unsafe {
        avocet_drop_deferred_budget(
            head,
            size_of::<ListNode>(),
            align_of::<ListNode>(),
            Some(scan_list_node),
            100,
        )
    };
    assert!(started);
    assert_eq!(alloc_stats().free_count, 100);
    assert_eq!(avocet_deferred_pending(), 1);

    let mut total_drained = 100usize;
    while avocet_deferred_pending() > 0 {
        let n = avocet_drain_deferred(100);
        assert!(n <= 100);
        total_drained += n;
    }

    assert_eq!(total_drained, COUNT);
    assert_eq!(alloc_stats().live_objects, 0);
    assert_eq!(alloc_stats().live_bytes, 0);
}

#[test]
fn deferred_drop_handles_shared_dag_subtrees_without_double_free() {
    reset_alloc_stats();
    reset_deferred_drop_stats();

    // Build a diamond DAG:
    //      root
    //     /    \
    //   left  right
    //     \    /
    //     shared_leaf (rc = 2)
    let shared_leaf = alloc_typed(TreeNode {
        val: 42,
        left: ptr::null_mut(),
        right: ptr::null_mut(),
    })
    .as_ptr() as *mut u8;

    // Share leaf across both left and right children
    unsafe { avocet_dup(shared_leaf) };

    let left = alloc_typed(TreeNode {
        val: 1,
        left: shared_leaf,
        right: ptr::null_mut(),
    })
    .as_ptr() as *mut u8;

    let right = alloc_typed(TreeNode {
        val: 2,
        left: ptr::null_mut(),
        right: shared_leaf,
    })
    .as_ptr() as *mut u8;

    let root = alloc_typed(TreeNode {
        val: 0,
        left,
        right,
    })
    .as_ptr() as *mut u8;

    assert_eq!(alloc_stats().live_objects, 4);

    let dropped = unsafe {
        avocet_drop_deferred(
            root,
            size_of::<TreeNode>(),
            align_of::<TreeNode>(),
            Some(scan_tree_node),
        )
    };
    assert!(dropped);

    let stats = alloc_stats();
    assert_eq!(stats.alloc_count, 4);
    assert_eq!(
        stats.free_count, 4,
        "shared DAG leaf must be freed exactly once"
    );
    assert_eq!(stats.live_objects, 0);
    assert_eq!(stats.live_bytes, 0);
}
