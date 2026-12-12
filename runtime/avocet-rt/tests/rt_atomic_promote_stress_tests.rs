//! Week 26 Multi-Threaded Atomic RC Auto-Promotion (`00 -> 01`) & `std.arena.Pool<T>` / `Id<T>`
//! TSAN-Safe Stress Tests.

#![allow(unsafe_code)]

use std::mem::{align_of, size_of};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use avocet_rt::{
    HeaderKind, Id, Pool, StaticBox, avocet_alloc, avocet_alloc_at, avocet_arena_clear,
    avocet_arena_contains, avocet_arena_drop, avocet_arena_get, avocet_arena_insert,
    avocet_arena_len, avocet_arena_new, avocet_arena_remove, avocet_arena_set, avocet_drop,
    avocet_drop_deferred, avocet_drop_reuse, avocet_drop_with_dtor, avocet_dup,
    avocet_enqueue_deferred_child, avocet_header_raw, avocet_list_drop, avocet_list_get,
    avocet_list_len, avocet_list_new, avocet_list_push, avocet_promote_enqueue_child,
    avocet_promote_list, avocet_promote_str, avocet_promote_tagged, avocet_promote_tree,
    avocet_str_bytes, avocet_str_drop, avocet_str_new, avocet_tagged_drop, avocet_tagged_field,
    avocet_tagged_new1, promote_stats, reset_promote_stats, task_scope,
};

#[test]
fn overlapping_pins_preserve_shared_list_pin_depth() {
    const THREADS: usize = 4;
    let list = avocet_list_new(0);
    unsafe { avocet_rt::avocet_promote_list_shallow(list) };
    let address = list as usize;
    let barrier = Barrier::new(THREADS);
    let bad_depths = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                let list = address as *mut u8;
                for _ in 0..128 {
                    unsafe { avocet_rt::avocet_pin_enter(list) };
                    barrier.wait();
                    if unsafe { avocet_rt::avocet_pin_depth(list) } != THREADS as u32 {
                        bad_depths.fetch_add(1, Ordering::Relaxed);
                    }
                    barrier.wait();
                    unsafe { avocet_rt::avocet_pin_exit(list) };
                    barrier.wait();
                }
            });
        }
    });
    assert_eq!(bad_depths.load(Ordering::Relaxed), 0);
    assert_eq!(unsafe { avocet_rt::avocet_pin_depth(list) }, 0);
    unsafe { avocet_list_drop(list) };
}

#[repr(C)]
struct TreeNode {
    value: i64,
    label: *mut u8, // AvocetStr
    tags: *mut u8,  // AvocetList of AvocetStr
    left: *mut u8,  // *mut TreeNode (nullable)
    right: *mut u8, // *mut TreeNode (nullable)
}

static LIVE_TREE_NODES: AtomicUsize = AtomicUsize::new(0);
static LIVE_STRINGS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn promote_str_scan(_ptr: *mut u8) {}

unsafe extern "C" fn promote_tree_node_scan(payload: *mut u8) {
    let node = unsafe { &*(payload as *const TreeNode) };
    if !node.label.is_null() {
        let _ = unsafe { avocet_promote_str(node.label) };
    }
    if !node.tags.is_null() {
        let _ = unsafe { avocet_promote_list(node.tags, Some(promote_str_scan)) };
    }
    if !node.left.is_null() {
        unsafe { avocet_promote_enqueue_child(node.left, Some(promote_tree_node_scan)) };
    }
    if !node.right.is_null() {
        unsafe { avocet_promote_enqueue_child(node.right, Some(promote_tree_node_scan)) };
    }
}

unsafe extern "C" fn drop_tree_node_children(payload: *mut u8) {
    let node = unsafe { &*(payload as *const TreeNode) };
    if !node.label.is_null() && unsafe { avocet_str_drop(node.label) } {
        LIVE_STRINGS.fetch_sub(1, Ordering::Relaxed);
    }
    if !node.tags.is_null() {
        // Drop each element string if we are the last owner of the list.
        let len = unsafe { avocet_list_len(node.tags) };
        let mut elems = Vec::with_capacity(len as usize);
        for i in 0..len {
            elems.push(unsafe { avocet_list_get(node.tags, i) } as usize as *mut u8);
        }
        if unsafe { avocet_list_drop(node.tags) } {
            for elem in elems {
                if !elem.is_null() && unsafe { avocet_str_drop(elem) } {
                    LIVE_STRINGS.fetch_sub(1, Ordering::Relaxed);
                }
            }
        }
    }
    if !node.left.is_null() {
        unsafe { drop_tree_node(node.left) };
    }
    if !node.right.is_null() {
        unsafe { drop_tree_node(node.right) };
    }
    LIVE_TREE_NODES.fetch_sub(1, Ordering::Relaxed);
}

unsafe fn drop_tree_node(ptr: *mut u8) {
    let _ = unsafe {
        avocet_drop_with_dtor(
            ptr,
            size_of::<TreeNode>(),
            align_of::<TreeNode>(),
            Some(drop_tree_node_children),
        )
    };
}

unsafe fn alloc_str_tracked(text: &str) -> *mut u8 {
    LIVE_STRINGS.fetch_add(1, Ordering::Relaxed);
    unsafe { avocet_str_new(text.as_ptr(), text.len()) }
}

unsafe fn build_binary_tree(depth: u32, id: i64) -> *mut u8 {
    let left = if depth > 0 {
        unsafe { build_binary_tree(depth - 1, id * 2 + 1) }
    } else {
        ptr::null_mut()
    };
    let right = if depth > 0 {
        unsafe { build_binary_tree(depth - 1, id * 2 + 2) }
    } else {
        ptr::null_mut()
    };

    let label = unsafe { alloc_str_tracked(&format!("node-{id}")) };
    let tags = avocet_list_new(2);
    let t0 = unsafe { alloc_str_tracked("alpha") };
    let t1 = unsafe { alloc_str_tracked("beta") };
    unsafe {
        avocet_list_push(tags, t0 as usize as i64);
        avocet_list_push(tags, t1 as usize as i64);
    }

    let raw = avocet_alloc(size_of::<TreeNode>(), align_of::<TreeNode>());
    LIVE_TREE_NODES.fetch_add(1, Ordering::Relaxed);
    unsafe {
        ptr::write(
            raw as *mut TreeNode,
            TreeNode {
                value: id,
                label,
                tags,
                left,
                right,
            },
        );
    }
    raw
}

unsafe fn assert_tree_kind(ptr: *mut u8, expected: HeaderKind) {
    if ptr.is_null() {
        return;
    }
    assert_eq!(
        HeaderKind::from_bits(unsafe { avocet_header_raw(ptr) }),
        expected
    );
    let node = unsafe { &*(ptr as *const TreeNode) };
    assert_eq!(
        HeaderKind::from_bits(unsafe { avocet_header_raw(node.label) }),
        expected
    );
    assert_eq!(
        HeaderKind::from_bits(unsafe { avocet_header_raw(node.tags) }),
        expected
    );
    let len = unsafe { avocet_list_len(node.tags) };
    for i in 0..len {
        let elem = unsafe { avocet_list_get(node.tags, i) } as usize as *mut u8;
        assert_eq!(
            HeaderKind::from_bits(unsafe { avocet_header_raw(elem) }),
            expected
        );
    }
    unsafe {
        assert_tree_kind(node.left, expected);
        assert_tree_kind(node.right, expected);
    }
}

unsafe fn sum_tree_values(ptr: *const u8) -> i64 {
    if ptr.is_null() {
        return 0;
    }
    let node = unsafe { &*(ptr as *const TreeNode) };
    let label_len = unsafe { avocet_str_bytes(node.label) }.len() as i64;
    node.value
        + label_len
        + unsafe { sum_tree_values(node.left) }
        + unsafe { sum_tree_values(node.right) }
}

/// Wrapper allowing already-promoted `SharedAtomic` payload pointers to cross `task_scope::spawn`.
#[derive(Copy, Clone)]
struct SharedPtr(*mut u8);
impl SharedPtr {
    #[inline]
    fn ptr(self) -> *mut u8 {
        self.0
    }
}
unsafe impl Send for SharedPtr {}
unsafe impl Sync for SharedPtr {}

#[test]
fn promote_object_tree_nested_structs_lists_and_strings_then_multithreaded_stress() {
    let base_nodes = LIVE_TREE_NODES.load(Ordering::Relaxed);
    let base_strs = LIVE_STRINGS.load(Ordering::Relaxed);
    reset_promote_stats();

    // Depth 5 binary tree: 2^6 - 1 = 63 TreeNodes, each with 1 label str + 1 list + 2 tag strs = 5 heap objs/node -> 315 heap objs.
    let root = unsafe { build_binary_tree(5, 1) };
    assert_eq!(LIVE_TREE_NODES.load(Ordering::Relaxed) - base_nodes, 63);
    assert_eq!(LIVE_STRINGS.load(Ordering::Relaxed) - base_strs, 63 * 3);

    // 1. Before `s.spawn`, every object in the tree is ThreadLocal (`kind = 00`).
    unsafe { assert_tree_kind(root, HeaderKind::ThreadLocal) };

    // 2. Promote the entire object tree (`00 -> 01`) at the `s.spawn` boundary.
    let promoted = unsafe { avocet_promote_tree(root, Some(promote_tree_node_scan)) };
    assert_eq!(
        promoted,
        63 * 5,
        "every TreeNode + label + list + 2 tag strings must be promoted from 00 to 01"
    );
    unsafe { assert_tree_kind(root, HeaderKind::SharedAtomic) };

    // 3. Promoting the same tree a second time short-circuits in O(1) with 0 newly promoted nodes!
    let promoted_again = unsafe { avocet_promote_tree(root, Some(promote_tree_node_scan)) };
    assert_eq!(promoted_again, 0);
    let stats = promote_stats();
    assert!(stats.already_atomic_skips >= 1);

    // 4. StaticConst objects are untouched and short-circuited cleanly.
    static IMMORTAL_NUM: StaticBox<i64> = StaticBox::new(999);
    let static_promoted = unsafe {
        avocet_promote_tree(
            IMMORTAL_NUM.as_payload_ptr() as *mut u8,
            Some(promote_str_scan),
        )
    };
    assert_eq!(static_promoted, 0);
    assert_eq!(IMMORTAL_NUM.header().kind(), HeaderKind::StaticConst);

    // 5. Tagged union promotion (`Option`/`Result`/`enum`) also flips children `00 -> 01`.
    let inner_str = unsafe { alloc_str_tracked("tagged-payload") };
    let tagged = avocet_tagged_new1(1, inner_str as usize as i64);
    assert_eq!(
        HeaderKind::from_bits(unsafe { avocet_header_raw(tagged) }),
        HeaderKind::ThreadLocal
    );
    let tagged_promoted = unsafe { avocet_promote_tagged(tagged, 1, 0b1, Some(promote_str_scan)) };
    assert_eq!(tagged_promoted, 2);
    assert_eq!(
        HeaderKind::from_bits(unsafe { avocet_header_raw(tagged) }),
        HeaderKind::SharedAtomic
    );
    let extracted_str = unsafe { avocet_tagged_field(tagged, 0) } as usize as *mut u8;
    assert_eq!(
        HeaderKind::from_bits(unsafe { avocet_header_raw(extracted_str) }),
        HeaderKind::SharedAtomic
    );
    assert!(unsafe { avocet_str_drop(extracted_str) });
    LIVE_STRINGS.fetch_sub(1, Ordering::Relaxed);
    assert!(unsafe { avocet_tagged_drop(tagged, 1) });

    // 6. Multi-threaded `task_scope` stress: 8 threads concurrently dup/read/drop across the
    //    promoted `TreeNode` hierarchy (0 data races under TSAN, 0 memory leaks).
    let expected_sum = unsafe { sum_tree_values(root) };
    let shared_root = SharedPtr(root);
    let results: Vec<i64> = task_scope(|s, _ctx| {
        // Pre-dup all 8 worker handles before spawning any thread.
        for _ in 0..8 {
            unsafe { avocet_dup(shared_root.ptr()) };
        }
        let mut handles = Vec::new();
        for _worker in 0..8 {
            handles.push(s.spawn(move |_ctx| {
                let root_ptr = shared_root.ptr();
                let mut acc = 0i64;
                for _iter in 0..250 {
                    // Concurrent atomic dup/drop bursts on the root and its subtrees.
                    unsafe {
                        avocet_dup(root_ptr);
                        let node = &*(root_ptr as *const TreeNode);
                        avocet_dup(node.label);
                        avocet_dup(node.tags);
                        if !node.left.is_null() {
                            avocet_dup(node.left);
                            drop_tree_node(node.left);
                        }
                        if !node.right.is_null() {
                            avocet_dup(node.right);
                            drop_tree_node(node.right);
                        }
                        acc = sum_tree_values(root_ptr);
                        assert!(!avocet_str_drop(node.label));
                        assert!(!avocet_list_drop(node.tags));
                        drop_tree_node(root_ptr);
                    }
                }
                // Release this worker's owned handle.
                unsafe { drop_tree_node(root_ptr) };
                acc
            }));
        }
        handles
            .into_iter()
            .map(|h| h.await_value().unwrap())
            .collect()
    });

    for sum in results {
        assert_eq!(sum, expected_sum);
    }

    // Release the parent's final reference -> exact 0 leaked TreeNodes and 0 leaked strings!
    unsafe { drop_tree_node(root) };
    assert_eq!(LIVE_TREE_NODES.load(Ordering::Relaxed), base_nodes);
    assert_eq!(LIVE_STRINGS.load(Ordering::Relaxed), base_strs);
}

#[repr(C)]
struct CounterBox {
    val: i64,
    gen_tag: i64,
}

#[test]
fn promote_atomic_fbip_cow_contention_multithreaded_zero_leaks() {
    let freed_count = Arc::new(AtomicUsize::new(0));
    let total_allocs = Arc::new(AtomicUsize::new(0));

    // Run 600 rounds of 4-thread FBIP `drop_reuse` + `alloc_at` contention on promoted objects.
    for round in 0..600i64 {
        let raw = avocet_alloc(size_of::<CounterBox>(), align_of::<CounterBox>());
        total_allocs.fetch_add(1, Ordering::Relaxed);
        unsafe {
            ptr::write(
                raw as *mut CounterBox,
                CounterBox {
                    val: round,
                    gen_tag: 1,
                },
            );
            let promoted = avocet_promote_tree(raw, None);
            assert_eq!(promoted, 1);
        }

        let shared = SharedPtr(raw);
        let allocs_c = Arc::clone(&total_allocs);
        let frees_c = Arc::clone(&freed_count);

        task_scope(|s, _ctx| {
            // Acquire all 3 sibling references BEFORE spawning any worker thread so `rc == 3`
            // (4 logical owners) is established before thread 0 can race `drop_reuse`.
            for _ in 1..4 {
                unsafe { avocet_dup(shared.ptr()) };
            }
            let mut handles = Vec::new();
            for tid in 0..4i64 {
                let a = Arc::clone(&allocs_c);
                let f = Arc::clone(&frees_c);
                handles.push(s.spawn(move |_ctx| {
                    let p = shared.ptr();
                    // Race `drop_reuse`: exactly one thread may win the reuse token; others CoW!
                    let val_read = unsafe { (*(p as *const CounterBox)).val };
                    assert_eq!(val_read, round);
                    let token = unsafe { avocet_drop_reuse(p) };
                    if token.is_null() {
                        a.fetch_add(1, Ordering::Relaxed);
                    }
                    let next = unsafe {
                        avocet_alloc_at(token, size_of::<CounterBox>(), align_of::<CounterBox>())
                    };
                    unsafe {
                        ptr::write(
                            next as *mut CounterBox,
                            CounterBox {
                                val: val_read + tid + 1,
                                gen_tag: 2,
                            },
                        );
                        let check = (*(next as *const CounterBox)).val;
                        assert_eq!(check, round + tid + 1);
                        let was_freed =
                            avocet_drop(next, size_of::<CounterBox>(), align_of::<CounterBox>());
                        assert!(was_freed);
                    }
                    f.fetch_add(1, Ordering::Relaxed);
                }));
            }
            for h in handles {
                h.await_value().unwrap();
            }
        });
    }

    assert_eq!(
        total_allocs.load(Ordering::Relaxed),
        freed_count.load(Ordering::Relaxed),
        "every single allocated CounterBox (including CoW slow paths) must be freed cleanly"
    );
}

#[repr(C)]
struct ChainNode {
    id: i64,
    next: *mut u8,
}

unsafe extern "C" fn promote_chain_scan(payload: *mut u8) {
    let node = unsafe { &*(payload as *const ChainNode) };
    if !node.next.is_null() {
        unsafe { avocet_promote_enqueue_child(node.next, Some(promote_chain_scan)) };
    }
}

unsafe extern "C" fn drop_chain_scan(payload: *mut u8) {
    let node = unsafe { &*(payload as *const ChainNode) };
    if !node.next.is_null() {
        unsafe {
            avocet_enqueue_deferred_child(
                node.next,
                size_of::<ChainNode>(),
                align_of::<ChainNode>(),
                Some(drop_chain_scan),
            );
        }
    }
}

#[test]
fn promote_deep_200k_linked_chain_iterative_o1_stack_and_deferred_drop() {
    // 200,000-node deep singly linked list: recursive promotion or drop would overflow the stack.
    const DEPTH: usize = 200_000;
    let mut head: *mut u8 = ptr::null_mut();
    for i in 0..DEPTH {
        let node = avocet_alloc(size_of::<ChainNode>(), align_of::<ChainNode>());
        unsafe {
            ptr::write(
                node as *mut ChainNode,
                ChainNode {
                    id: i as i64,
                    next: head,
                },
            );
        }
        head = node;
    }

    let promoted = unsafe { avocet_promote_tree(head, Some(promote_chain_scan)) };
    assert_eq!(promoted, DEPTH);
    assert_eq!(
        HeaderKind::from_bits(unsafe { avocet_header_raw(head) }),
        HeaderKind::SharedAtomic
    );

    // Drop the promoted atomic chain on another thread via `task_scope` using O(1)-stack deferred drop!
    let shared_head = SharedPtr(head);
    let freed_root = task_scope(|s, _ctx| {
        let h = s.spawn(move |_ctx| unsafe {
            let head_ptr = shared_head.ptr();
            avocet_drop_deferred(
                head_ptr,
                size_of::<ChainNode>(),
                align_of::<ChainNode>(),
                Some(drop_chain_scan),
            )
        });
        h.await_value().unwrap()
    });
    assert!(freed_root);
}

struct GraphNode {
    name: String,
    weight: i64,
    neighbors: Vec<Id<GraphNode>>,
    drop_tracker: Arc<AtomicUsize>,
}

impl Drop for GraphNode {
    fn drop(&mut self) {
        self.drop_tracker.fetch_add(1, Ordering::Relaxed);
    }
}

struct DllNode {
    value: i64,
    prev: Option<Id<DllNode>>,
    next: Option<Id<DllNode>>,
}

#[test]
fn arena_pool_cyclic_graph_doubly_linked_list_aba_safety_and_mt_read_stress() {
    let dropped_nodes = Arc::new(AtomicUsize::new(0));

    // 1. Cyclic directed graph: A -> B -> C -> A (impossible with raw RC pointers; 0 leaks with Pool<T>!).
    {
        let mut graph: Pool<GraphNode> = Pool::with_capacity(8);
        assert!(graph.is_empty());

        let a = graph.insert(GraphNode {
            name: "A".to_string(),
            weight: 10,
            neighbors: Vec::new(),
            drop_tracker: Arc::clone(&dropped_nodes),
        });
        let b = graph.insert(GraphNode {
            name: "B".to_string(),
            weight: 20,
            neighbors: Vec::new(),
            drop_tracker: Arc::clone(&dropped_nodes),
        });
        let c = graph.insert(GraphNode {
            name: "C".to_string(),
            weight: 30,
            neighbors: Vec::new(),
            drop_tracker: Arc::clone(&dropped_nodes),
        });

        // Wire cyclic edges: A -> B -> C -> A and B -> A.
        graph.get_mut(a).unwrap().neighbors.push(b);
        graph.get_mut(b).unwrap().neighbors.push(c);
        graph.get_mut(b).unwrap().neighbors.push(a);
        graph.get_mut(c).unwrap().neighbors.push(a);

        assert_eq!(graph.len(), 3);
        assert!(graph.contains(a));
        assert!(graph.contains(b));
        assert!(graph.contains(c));

        // Walk around the cycle 3 steps: A -> B -> C -> A.
        let step1 = graph.get(a).unwrap().neighbors[0];
        let step2 = graph.get(step1).unwrap().neighbors[0];
        let step3 = graph.get(step2).unwrap().neighbors[0];
        assert_eq!(step3, a);
        assert_eq!(graph.get(step3).unwrap().name, "A");

        // 2. ABA / stale-handle protection: remove B and reuse its slot with D.
        let removed_b = graph.remove(b).expect("B exists");
        assert_eq!(removed_b.name, "B");
        drop(removed_b);
        assert_eq!(dropped_nodes.load(Ordering::Relaxed), 1);
        assert!(!graph.contains(b));
        assert!(graph.get(b).is_none());

        let d = graph.insert(GraphNode {
            name: "D".to_string(),
            weight: 40,
            neighbors: vec![c, a],
            drop_tracker: Arc::clone(&dropped_nodes),
        });
        assert_eq!(d.index(), b.index(), "free-list must reuse B's slot index");
        assert_ne!(
            d.generation(),
            b.generation(),
            "generation must increment to invalidate stale handles"
        );
        assert!(
            graph.get(b).is_none(),
            "stale Id B must return None (ABA safe)"
        );
        assert_eq!(graph.get(d).unwrap().name, "D");

        // Update A to point to D instead of stale B, then share immutable graph across 8 threads!
        graph.get_mut(a).unwrap().neighbors[0] = d;
        let shared_graph = Arc::new(graph);
        let sums: Vec<i64> = task_scope(|s, _ctx| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let g = Arc::clone(&shared_graph);
                handles.push(s.spawn(move |_ctx| {
                    let mut total = 0i64;
                    for _ in 0..200 {
                        let mut cur = a;
                        for _ in 0..3 {
                            let node = g.get(cur).unwrap();
                            total += node.weight;
                            cur = node.neighbors[0];
                        }
                        // Stale handle check from concurrent worker threads
                        assert!(g.get(b).is_none());
                    }
                    total
                }));
            }
            handles
                .into_iter()
                .map(|h| h.await_value().unwrap())
                .collect()
        });
        for sum in sums {
            // Each 3-step cycle A(10) -> D(40) -> C(30) sums to 80; 200 reps = 16,000.
            assert_eq!(sum, 16_000);
        }
    }

    // All 4 inserted GraphNodes (B removed + A, C, D dropped with Pool) were cleanly dropped!
    assert_eq!(dropped_nodes.load(Ordering::Relaxed), 4);

    // 3. Doubly-linked list with `prev` and `next` value handles + `clear()` invalidation.
    let mut dll: Pool<DllNode> = Pool::new();
    let n1 = dll.insert(DllNode {
        value: 100,
        prev: None,
        next: None,
    });
    let n2 = dll.insert(DllNode {
        value: 200,
        prev: Some(n1),
        next: None,
    });
    let n3 = dll.insert(DllNode {
        value: 300,
        prev: Some(n2),
        next: None,
    });
    dll.get_mut(n1).unwrap().next = Some(n2);
    dll.get_mut(n2).unwrap().next = Some(n3);

    // Forward walk: 100 -> 200 -> 300
    let mut fwd = Vec::new();
    let mut cur = Some(n1);
    while let Some(id) = cur {
        let node = dll.get(id).unwrap();
        fwd.push(node.value);
        cur = node.next;
    }
    assert_eq!(fwd, vec![100, 200, 300]);

    // Backward walk: 300 -> 200 -> 100
    let mut bwd = Vec::new();
    let mut cur = Some(n3);
    while let Some(id) = cur {
        let node = dll.get(id).unwrap();
        bwd.push(node.value);
        cur = node.prev;
    }
    assert_eq!(bwd, vec![300, 200, 100]);

    // `clear()` invalidates all handles
    dll.clear();
    assert!(dll.is_empty());
    assert!(dll.get(n1).is_none());
    assert!(dll.get(n2).is_none());
    assert!(dll.get(n3).is_none());
}

#[test]
fn arena_c_abi_perceus_box_and_atomic_promotion() {
    let arena = avocet_arena_new(4);
    assert_eq!(
        HeaderKind::from_bits(unsafe { avocet_header_raw(arena) }),
        HeaderKind::ThreadLocal
    );

    let id1 = unsafe { avocet_arena_insert(arena, 111) };
    let id2 = unsafe { avocet_arena_insert(arena, 222) };
    assert_eq!(unsafe { avocet_arena_len(arena) }, 2);
    assert_eq!(unsafe { avocet_arena_contains(arena, id1) }, 1);

    let mut out = 0i64;
    assert_eq!(unsafe { avocet_arena_get(arena, id2, &mut out) }, 1);
    assert_eq!(out, 222);

    assert_eq!(unsafe { avocet_arena_set(arena, id1, 333) }, 1);
    assert_eq!(unsafe { avocet_arena_remove(arena, id2, &mut out) }, 1);
    assert_eq!(out, 222);
    assert_eq!(unsafe { avocet_arena_contains(arena, id2) }, 0);

    // Re-insert reuses id2's slot with a bumped generation -> stale id2 stays invalid!
    let id3 = unsafe { avocet_arena_insert(arena, 444) };
    assert_eq!(id3 as u32, id2 as u32);
    assert_ne!(id3 >> 32, id2 >> 32);
    assert_eq!(unsafe { avocet_arena_get(arena, id2, &mut out) }, 0);
    assert_eq!(unsafe { avocet_arena_get(arena, id3, &mut out) }, 1);
    assert_eq!(out, 444);

    // Promote the Perceus-boxed arena from `00 -> 01` and share read-only across `task_scope`!
    assert_eq!(unsafe { avocet_promote_tree(arena, None) }, 1);
    assert_eq!(
        HeaderKind::from_bits(unsafe { avocet_header_raw(arena) }),
        HeaderKind::SharedAtomic
    );
    let shared_arena = SharedPtr(arena);
    task_scope(|s, _ctx| {
        for _ in 0..4 {
            unsafe { avocet_dup(shared_arena.ptr()) };
        }
        let mut hs = Vec::new();
        for _ in 0..4 {
            hs.push(s.spawn(move |_ctx| {
                let ap = shared_arena.ptr();
                let mut v = 0i64;
                assert_eq!(unsafe { avocet_arena_get(ap, id1, &mut v) }, 1);
                assert_eq!(v, 333);
                assert_eq!(unsafe { avocet_arena_get(ap, id3, &mut v) }, 1);
                assert_eq!(v, 444);
                assert!(!unsafe { avocet_arena_drop(ap) });
            }));
        }
        for h in hs {
            h.await_value().unwrap();
        }
    });

    unsafe { avocet_arena_clear(arena) };
    assert_eq!(unsafe { avocet_arena_len(arena) }, 0);
    assert!(unsafe { avocet_arena_drop(arena) });
}
