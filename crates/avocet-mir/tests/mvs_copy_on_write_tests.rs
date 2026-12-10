//! Mutable value semantics under Perceus: the MIR passes that keep a shared value independent.
//!
//! - `uniqueness`: every in-place update is preceded by `make_unique` of each object on its path,
//!   root first, except for a stack-promoted root (which no other binding holds).
//! - `escape`: a value that is both updated in place and shared stays on the heap (copy-on-write
//!   needs its reference count), and so does a record that takes a heap value in place (a stack
//!   record releases none of its fields).
//! - `fbip`: a `dup`/`drop` pair is not elided across a builtin method that updates the receiver
//!   in place (`ys.push(x)` on an alias of the pair's binding).

use avocet_diag::SourceFile;
use avocet_mir::{MirCfgBody, MirInst, MirProgram};

fn lower(src: &str) -> MirProgram {
    let src = SourceFile::new("mvs.avo", src.to_string());
    let parsed = avocet_parser::parse(&src);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let hir = avocet_hir::lower_and_check(&src, &parsed.program);
    assert!(hir.diagnostics.is_empty(), "{:?}", hir.diagnostics);
    let mir = avocet_mir::lower_and_check(&src, &hir.program);
    assert!(mir.diagnostics.is_empty(), "{:?}", mir.diagnostics);
    assert_eq!(mir.program.verify_cfgs(), Ok(()));
    mir.program
}

fn cfg<'a>(program: &'a MirProgram, name: &str) -> &'a MirCfgBody {
    &program
        .functions
        .iter()
        .find(|f| f.sig.name == name)
        .unwrap_or_else(|| panic!("missing fn {name}"))
        .cfg
}

/// The `make_unique` places of a body, in order.
fn make_unique_places(body: &MirCfgBody) -> Vec<String> {
    body.blocks
        .iter()
        .flat_map(|bb| &bb.insts)
        .filter_map(|inst| match inst {
            MirInst::MakeUnique { place, .. } => Some(place.to_string()),
            _ => None,
        })
        .collect()
}

const RECORDS: &str = "struct In {
    x: i64
    items: [i64]
}

struct Out {
    inner: In
    tag: str
}
";

#[test]
fn nested_updates_make_each_object_on_the_path_unique_root_first() {
    let program = lower(&format!(
        "{RECORDS}
fn nested(o: Out) -> Out {{
    let mut c = o
    c.inner.items[0] = 9
    c.inner.x += 1
    return c
}}
"
    ));
    let body = cfg(&program, "nested");
    assert_eq!(
        make_unique_places(body),
        ["c", "c.inner", "c.inner.items", "c", "c.inner"],
        "{}",
        body.dump()
    );
}

#[test]
fn a_record_that_stores_itself_is_made_unique_first() {
    let program = lower(
        "struct Node {
    val: i64
    next: Node?
}

fn cycle() -> i64 {
    let mut a = Node { val: 1, next: none }
    a.next = Some(a)
    return a.val
}
",
    );
    let body = cfg(&program, "cycle");
    let dump = body.dump();
    // `Some(a)` takes a reference first; the update then copies `a` instead of writing the
    // record the option holds.
    let dup = dump.find("dup(a)").expect(&dump);
    let unique = dump.find("make_unique(a)").expect(&dump);
    let store = dump.find("a.next = ").expect(&dump);
    assert!(dup < unique && unique < store, "{dump}");
}

#[test]
fn an_unshared_stack_record_needs_no_copy_on_write() {
    let program = lower(
        "struct P {
    x: i64
    y: i64
}

fn local() -> i64 {
    let mut p = P { x: 1, y: 2 }
    p.x = 5
    return p.x + p.y
}
",
    );
    let body = cfg(&program, "local");
    assert_eq!(body.rc_stats().stack_promotions, 1, "{}", body.dump());
    assert!(make_unique_places(body).is_empty(), "{}", body.dump());
}

#[test]
fn a_shared_and_updated_value_stays_on_the_heap() {
    let program = lower(
        "struct P {
    x: i64
    y: i64
}

fn shared() -> i64 {
    let a = P { x: 1, y: 2 }
    let mut b = a
    b.x = 5
    return a.x * 10 + b.x
}

fn shared_list() -> i64 {
    let xs = [1, 2, 3]
    let mut ys = xs
    ys[0] = 9
    return xs[0] * 10 + ys[0]
}
",
    );
    for name in ["shared", "shared_list"] {
        let body = cfg(&program, name);
        assert_eq!(body.rc_stats().stack_promotions, 0, "{}", body.dump());
        assert!(!make_unique_places(body).is_empty(), "{}", body.dump());
    }
}

#[test]
fn a_loop_that_only_reads_a_list_keeps_it_on_the_stack() {
    let program = lower(
        "fn histogram(data: [i64]) -> i64 {
    let mut bins = [0, 0, 0, 0, 0]
    for d in data {
        bins[d % 5] += 1
    }
    let mut best = 0
    for b in bins {
        if b > best {
            best = b
        }
    }
    return best
}
",
    );
    let body = cfg(&program, "histogram");
    assert_eq!(body.rc_stats().stack_promotions, 1, "{}", body.dump());
}

#[test]
fn list_uniqueness_survives_a_back_edge_only_without_a_new_alias() {
    let program = lower(
        "fn unique(n: i64) -> [i64] {
    let mut xs = [0]
    let mut i = 0
    while i < n {
        xs[0] += 1
        i += 1
    }
    return xs
}

fn shared(input: [i64], n: i64) -> [i64] {
    let mut xs = input
    let mut i = 0
    while i < n {
        let previous = xs
        xs[0] += 1
        i += previous[0]
    }
    return xs
}

fn checked(input: [i64], n: i64) -> [i64] {
    let mut xs = input
    xs[0] += 1
    let mut i = 0
    while i < n {
        xs[0] += 1
        i += 1
    }
    return xs
}
",
    );
    let unique = cfg(&program, "unique");
    assert!(!unique.dump().contains("stack ["), "{}", unique.dump());
    assert!(make_unique_places(unique).is_empty(), "{}", unique.dump());
    let shared = cfg(&program, "shared");
    assert_eq!(make_unique_places(shared), ["xs"], "{}", shared.dump());
    let checked = cfg(&program, "checked");
    assert_eq!(make_unique_places(checked), ["xs"], "{}", checked.dump());
    assert!(
        checked.blocks[0]
            .insts
            .iter()
            .any(|inst| { matches!(inst, MirInst::MakeUnique { .. }) })
    );
}

#[test]
fn a_record_that_takes_a_heap_value_in_place_stays_on_the_heap() {
    let program = lower(&format!(
        "{RECORDS}
fn replace() -> i64 {{
    let mut a = In {{ x: 1, items: [1] }}
    let fresh = [4, 5]
    a.items = fresh
    return a.items.len()
}}
"
    ));
    let body = cfg(&program, "replace");
    let dump = body.dump();
    assert!(!dump.contains("stack In"), "{dump}");
}

#[test]
fn rc_pairs_are_not_elided_across_an_in_place_receiver_update() {
    let program = lower(
        "fn shared_push(n: i64) -> i64 {
    let xs = [n]
    let mut ys = xs
    ys.push(5)
    return xs.len() * 10 + ys.len()
}

fn read_only(n: i64) -> i64 {
    let xs = [n]
    let ys = xs
    return xs.len() + ys.len()
}
",
    );
    let pushed = cfg(&program, "shared_push");
    let dump = pushed.dump();
    // `xs` keeps the reference `ys` takes, so `ys.push` sees the list shared and copies it.
    assert!(dump.contains("dup(xs)"), "{dump}");
    assert!(dump.contains("drop(xs)"), "{dump}");
    let read = cfg(&program, "read_only");
    assert!(!read.dump().contains("make_unique"), "{}", read.dump());
}

#[test]
fn rc_pairs_are_not_elided_once_the_value_a_binding_borrows_from_is_dropped() {
    let program = lower(&format!(
        "{RECORDS}
enum Holder {{
    Full(In)
    Many([i64])
    Empty
}}

fn both() -> i64 {{
    let h = Holder.Many([1, 2])
    let m = Holder.Full(In {{ x: 1, items: [5, 6, 7] }})
    let x = match h {{
        Holder.Full(v) => v.items[0] * 10 + v.items.len()
        Holder.Many(xs) => xs.len()
        Holder.Empty => 0
    }}
    let y = match m {{
        Holder.Full(v) => v.items.len()
        Holder.Many(xs) => xs[1]
        Holder.Empty => 0
    }}
    return x * 10 + y
}}
"
    ));
    let body = cfg(&program, "both");
    let dump = body.dump();
    // Each pattern binding borrows its payload from the box that `drop(h)` / `drop(m)` may free
    // before `xs.len()` / `v.items.len()` reads it: the pair's reference keeps it alive.
    assert_eq!(dump.matches("dup(xs)").count(), 2, "{dump}");
    assert_eq!(dump.matches("dup(v)").count(), 2, "{dump}");
}
