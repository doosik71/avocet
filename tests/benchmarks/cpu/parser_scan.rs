#[inline(always)]
fn is_digit(ch: i64) -> bool {
    (48..=57).contains(&ch)
}

fn parse_stream(buf: &[i64]) -> i64 {
    let n = buf.len();
    let mut pos = 0usize;
    let mut total = 0i64;
    while pos < n {
        let mut acc = 0i64;
        let mut add_op = 1i64;
        let mut in_expr = true;
        while in_expr && pos < n {
            let mut term = 1i64;
            let mut in_term = true;
            while in_term && pos < n {
                let mut num = 0i64;
                while pos < n {
                    let ch = buf[pos];
                    if is_digit(ch) {
                        num = num * 10 + (ch - 48);
                        pos += 1;
                    } else {
                        break;
                    }
                }
                term *= num;
                if pos < n && buf[pos] == 42 {
                    pos += 1;
                } else {
                    in_term = false;
                }
            }
            if add_op == 1 {
                acc += term;
            } else {
                acc -= term;
            }
            if pos < n {
                let op = buf[pos];
                if op == 43 {
                    add_op = 1;
                    pos += 1;
                } else if op == 45 {
                    add_op = 0;
                    pos += 1;
                } else {
                    if op == 59 {
                        pos += 1;
                    }
                    in_expr = false;
                }
            } else {
                in_expr = false;
            }
        }
        total += acc;
    }
    total
}

fn main() {
    let reps = 15_384usize;
    let pat = [49i64, 50, 51, 43, 52, 53, 42, 54, 55, 45, 56, 57, 59];
    let mut buf = Vec::with_capacity(reps * 13);
    for _ in 0..reps {
        buf.extend_from_slice(&pat);
    }
    let passes = 80 + (std::env::args().len() - 1);
    let mut grand_total = 0i64;
    for _ in 0..passes {
        grand_total += parse_stream(&buf);
    }
    println!("{grand_total}");
}
