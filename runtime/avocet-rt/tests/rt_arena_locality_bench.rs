//! Week 49 cache-locality benchmark: `std.arena.Pool<T>` handles vs. heap pointer chasing.
//!
//! The same singly-linked chain of `N` nodes is walked three ways:
//!
//! 1. `arena_linked` — nodes in one `Pool<T>` (contiguous slots), `next` is an `Id<T>`;
//!    `arena_in_order` is the same pool linked in slot order.
//! 2. `box_in_order` — one `Box` per node, allocated in walk order (the allocator's best case).
//! 3. `box_scattered` — one `Box` per node, allocated in a shuffled order between other
//!    live allocations, the way long-lived graphs end up after churn.
//!
//! plus `arena_sweep`, a sequential pass over every slot (`Pool::iter`), which is how
//! whole-graph passes (mark, layout, relax) use an arena.
//!
//! The walk order is a random permutation, so every variant chases dependent loads; what
//! differs is how far apart the nodes sit. The default `N` keeps `cargo test` fast; the
//! report numbers come from
//! `AVOCET_ARENA_BENCH_N=2097152 cargo test --release -p avocet-rt --test rt_arena_locality_bench -- --nocapture`.

#![allow(unsafe_code)] // The pointer-chasing baseline walks raw `next` pointers.

use std::hint::black_box;
use std::time::Instant;

use avocet_rt::{Id, Pool};

struct ArenaNode {
    value: i64,
    next: Option<Id<ArenaNode>>,
}

struct HeapNode {
    value: i64,
    next: *const HeapNode,
}

/// xorshift64*, deterministic across platforms.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn permutation(n: usize, rng: &mut Rng) -> Vec<usize> {
    let mut p: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        p.swap(i, rng.below(i + 1));
    }
    p
}

fn median_ns_per_node(n: usize, reps: usize, mut walk: impl FnMut() -> i64) -> (i64, f64) {
    let mut times = Vec::with_capacity(reps);
    let mut sum = 0;
    for _ in 0..reps {
        let t0 = Instant::now();
        sum = black_box(walk());
        times.push(t0.elapsed().as_secs_f64());
    }
    times.sort_by(f64::total_cmp);
    (sum, times[reps / 2] * 1e9 / n as f64)
}

#[test]
fn arena_traversal_vs_pointer_chasing() {
    let n: usize = std::env::var("AVOCET_ARENA_BENCH_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1 << 15);
    let reps = 5;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let order = permutation(n, &mut rng);
    let expected: i64 = (0..n as i64).sum();

    // 1. Arena: insert in slot order, link in walk order.
    let mut pool: Pool<ArenaNode> = Pool::with_capacity(n);
    let ids: Vec<Id<ArenaNode>> = (0..n)
        .map(|i| {
            pool.insert(ArenaNode {
                value: i as i64,
                next: None,
            })
        })
        .collect();
    for w in order.windows(2) {
        pool.get_mut(ids[w[0]]).expect("live").next = Some(ids[w[1]]);
    }
    let head = ids[order[0]];
    let (arena_sum, arena_ns) = median_ns_per_node(n, reps, || {
        let mut sum = 0;
        let mut cur = Some(head);
        while let Some(id) = cur {
            let node = pool.get(id).expect("live");
            sum += node.value;
            cur = node.next;
        }
        sum
    });
    // The same pool relinked in slot order (the arena analogue of `box_in_order`).
    let mut in_order_pool: Pool<ArenaNode> = Pool::with_capacity(n);
    let slot_ids: Vec<Id<ArenaNode>> = order
        .iter()
        .map(|&i| {
            in_order_pool.insert(ArenaNode {
                value: i as i64,
                next: None,
            })
        })
        .collect();
    for w in slot_ids.windows(2) {
        in_order_pool.get_mut(w[0]).expect("live").next = Some(w[1]);
    }
    let (arena_seq_sum, arena_seq_ns) = median_ns_per_node(n, reps, || {
        let mut sum = 0;
        let mut cur = Some(slot_ids[0]);
        while let Some(id) = cur {
            let node = in_order_pool.get(id).expect("live");
            sum += node.value;
            cur = node.next;
        }
        sum
    });
    let (sweep_sum, sweep_ns) =
        median_ns_per_node(n, reps, || pool.iter().map(|(_, node)| node.value).sum());

    // 2. Boxes allocated in walk order.
    let in_order: Vec<Box<HeapNode>> = order
        .iter()
        .map(|&i| {
            Box::new(HeapNode {
                value: i as i64,
                next: std::ptr::null(),
            })
        })
        .collect();
    let mut in_order = in_order;
    for k in (0..n - 1).rev() {
        let next: *const HeapNode = &*in_order[k + 1];
        in_order[k].next = next;
    }
    let walk_boxes = |head: *const HeapNode| {
        let mut sum = 0;
        let mut cur = head;
        while !cur.is_null() {
            // SAFETY: every `next` points at a live `Box` owned by the vectors above.
            let node = unsafe { &*cur };
            sum += node.value;
            cur = node.next;
        }
        sum
    };
    let in_order_head: *const HeapNode = &*in_order[0];
    let (in_order_sum, in_order_ns) = median_ns_per_node(n, reps, || walk_boxes(in_order_head));

    // 3. Boxes allocated in shuffled order, interleaved with other live allocations.
    let alloc_order = permutation(n, &mut rng);
    let mut scattered: Vec<Option<Box<HeapNode>>> = (0..n).map(|_| None).collect();
    let mut ballast: Vec<Vec<u8>> = Vec::with_capacity(n);
    for &i in &alloc_order {
        scattered[i] = Some(Box::new(HeapNode {
            value: i as i64,
            next: std::ptr::null(),
        }));
        ballast.push(vec![0u8; 16 + rng.below(96)]);
    }
    for w in order.windows(2) {
        let next: *const HeapNode = &**scattered[w[1]].as_ref().expect("allocated");
        scattered[w[0]].as_mut().expect("allocated").next = next;
    }
    let scattered_head: *const HeapNode = &**scattered[order[0]].as_ref().expect("allocated");
    let (scattered_sum, scattered_ns) = median_ns_per_node(n, reps, || walk_boxes(scattered_head));

    assert_eq!(arena_sum, expected);
    assert_eq!(sweep_sum, expected);
    assert_eq!(arena_seq_sum, expected);
    assert_eq!(in_order_sum, expected);
    assert_eq!(scattered_sum, expected);
    black_box(&ballast);

    println!("arena locality benchmark (N = {n}, median of {reps}, ns/node)");
    println!("  arena_sweep    {sweep_ns:8.2}");
    println!("  arena_in_order {arena_seq_ns:8.2}");
    println!("  arena_linked   {arena_ns:8.2}");
    println!("  box_in_order   {in_order_ns:8.2}");
    println!("  box_scattered  {scattered_ns:8.2}");
    println!(
        "  speedup: in-order {:.2}x, sweep vs box_in_order {:.2}x, random links {:.2}x",
        in_order_ns / arena_seq_ns.max(f64::MIN_POSITIVE),
        in_order_ns / sweep_ns.max(f64::MIN_POSITIVE),
        scattered_ns / arena_ns.max(f64::MIN_POSITIVE)
    );
}
