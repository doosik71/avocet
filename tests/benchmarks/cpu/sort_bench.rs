#[inline(always)]
fn lcg_next(seed: i64) -> i64 {
    (seed * 1_103_515_245 + 12_345) % 2_147_483_647
}

fn sift_down(xs: &mut [i64], start: usize, end: usize) {
    let mut root = start;
    loop {
        let left = root * 2 + 1;
        if left > end {
            break;
        }
        let mut swap_idx = root;
        if xs[swap_idx] < xs[left] {
            swap_idx = left;
        }
        let right = left + 1;
        if right <= end && xs[swap_idx] < xs[right] {
            swap_idx = right;
        }
        if swap_idx == root {
            break;
        }
        xs.swap(root, swap_idx);
        root = swap_idx;
    }
}

fn heapsort(xs: &mut [i64]) {
    let n = xs.len();
    let mut start = (n - 2) / 2;
    loop {
        sift_down(xs, start, n - 1);
        if start == 0 {
            break;
        }
        start -= 1;
    }
    let mut end = n - 1;
    while end > 0 {
        xs.swap(0, end);
        end -= 1;
        sift_down(xs, 0, end);
    }
}

fn main() {
    let n = (400_000usize) + (std::env::args().len() - 1);
    let mut xs = Vec::with_capacity(n);
    let mut seed = 42i64;
    for _ in 0..n {
        seed = lcg_next(seed);
        xs.push(seed);
    }
    heapsort(&mut xs);
    let checksum = xs[0] + xs[n / 2] + xs[n - 1];
    println!("{checksum}");
}
