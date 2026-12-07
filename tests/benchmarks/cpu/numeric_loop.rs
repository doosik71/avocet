#[inline(always)]
fn mix_step(acc: i64, i: i64) -> i64 {
    let v = (i * 31 + 17) % 97;
    acc + v
}

fn numeric_kernel(n: i64) -> i64 {
    let mut i = 0i64;
    let mut acc = 0i64;
    while i < n {
        acc = mix_step(acc, i);
        i += 1;
    }
    acc
}

fn main() {
    let n = 50_000_000i64 + (std::env::args().len() as i64 - 1);
    let ans = numeric_kernel(n);
    println!("{ans}");
}
