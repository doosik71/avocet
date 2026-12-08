//! Week 18 Perceus Exact Liveness & Borrowing Inference verification suite.
//!
//! Verifies:
//! 1. Exit Criteria: Read-only functions & read-only call chains emit **0 RC ops** (`dup`/`drop`).
//! 2. Exact Liveness: Owned locals are dropped **immediately after their last use**, before
//!    subsequent computations in the same block.
//! 3. Borrowing Escape: Borrowed parameters emit `dup` ONLY on branches/sites where they escape.
//! 4. Dead-Branch Exact Drop: Owned locals unused on one branch of `if` are dropped at that
//!    branch's entry block.
//! 5. Shared Copy vs Last-Use Move: Copying a still-live local emits `dup`; moving a dead
//!    local emits 0 RC ops.
//! 6. Child Field Extraction (`increment_head`): Emits `dup(node.next)` matching RFC-0001 §3.2.

use std::fs;
use std::path::{Path, PathBuf};

use avocet_diag::SourceFile;
use avocet_mir::{MirInst, MirRvalue, ParamOwnership};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-mir")
        .to_path_buf()
}

#[test]
fn perceus_exact_liveness_and_zero_rc_read_only_borrowing() {
    let path = workspace_root()
        .join("tests")
        .join("ui")
        .join("pass")
        .join("perceus_liveness_and_borrowing.avo");
    let src = SourceFile::new(
        "tests/ui/pass/perceus_liveness_and_borrowing.avo",
        fs::read_to_string(&path).unwrap(),
    );

    let parsed = avocet_parser::parse(&src);
    assert!(parsed.diagnostics.is_empty());
    let hir = avocet_hir::lower_and_check(&src, &parsed.program);
    assert!(hir.diagnostics.is_empty());
    let mir = avocet_mir::lower_and_check(&src, &hir.program);
    assert!(mir.diagnostics.is_empty());
    assert_eq!(mir.program.verify_cfgs(), Ok(()));

    let fn_by_name = |name: &str| {
        &mir.program
            .functions
            .iter()
            .find(|f| f.sig.name == name)
            .unwrap_or_else(|| panic!("missing fn {name}"))
            .cfg
    };

    // 1. Exit Criteria: Read-only functions emit 0 RC operations and infer Borrowed params!
    let node_val = fn_by_name("node_val");
    assert_eq!(node_val.params[0].ownership, ParamOwnership::Borrowed);
    assert_eq!(
        node_val.rc_stats().total_rc_ops(),
        0,
        "read-only node_val must emit 0 RC ops:\n{}",
        node_val.dump()
    );

    let sum_nodes = fn_by_name("sum_nodes");
    assert_eq!(sum_nodes.params[0].ownership, ParamOwnership::Borrowed);
    assert_eq!(sum_nodes.params[1].ownership, ParamOwnership::Borrowed);
    assert_eq!(
        sum_nodes.rc_stats().total_rc_ops(),
        0,
        "read-only call chain sum_nodes must emit 0 RC ops:\n{}",
        sum_nodes.dump()
    );

    // 2. Exact Liveness: `drop(a)` & `drop(b)` appear IMMEDIATELY after `sum_nodes(a, b)`
    //    and BEFORE the subsequent `total * 2` multiplication!
    let exact_fn = fn_by_name("exact_liveness_local");
    let stats = exact_fn.rc_stats();
    assert_eq!(
        stats.dup_count,
        0,
        "no dups needed for read-only call:\n{}",
        exact_fn.dump()
    );
    assert_eq!(
        stats.drop_count,
        2,
        "expected exact drops for a and b:\n{}",
        exact_fn.dump()
    );
    let insts = &exact_fn.blocks[0].insts;
    let call_idx = insts
        .iter()
        .position(|i| {
            matches!(
                i,
                MirInst::Assign {
                    rvalue: MirRvalue::Call { callee, .. },
                    ..
                } if callee == "sum_nodes"
            )
        })
        .expect("sum_nodes call");
    let mul_idx = insts
        .iter()
        .position(|i| {
            matches!(
                i,
                MirInst::Assign {
                    rvalue: MirRvalue::Binary { .. },
                    ..
                }
            )
        })
        .expect("subsequent multiplication");
    let drop_indices: Vec<usize> = insts
        .iter()
        .enumerate()
        .filter_map(|(idx, i)| matches!(i, MirInst::Drop { .. }).then_some(idx))
        .collect();
    assert_eq!(drop_indices.len(), 2);
    for idx in drop_indices {
        assert!(
            idx > call_idx && idx < mul_idx,
            "drop must occur immediately after last use (call={call_idx}) and before later math (mul={mul_idx}), got {idx}\n{}",
            exact_fn.dump()
        );
    }

    // 3. Conditional escape of borrowed parameter: `dup(n)` ONLY in `if.then`, 0 RC ops in `if.else`!
    let esc_fn = fn_by_name("escape_borrowed_on_branch");
    assert_eq!(esc_fn.params[0].ownership, ParamOwnership::Borrowed);
    assert_eq!(esc_fn.rc_stats().dup_count, 1);
    assert_eq!(esc_fn.rc_stats().drop_count, 0);
    let then_bb = esc_fn.blocks.iter().find(|b| b.label == "if.then").unwrap();
    let else_bb = esc_fn.blocks.iter().find(|b| b.label == "if.else").unwrap();
    assert!(
        then_bb
            .insts
            .iter()
            .any(|i| matches!(i, MirInst::Dup { .. }))
    );
    assert!(
        !else_bb
            .insts
            .iter()
            .any(|i| matches!(i, MirInst::Dup { .. } | MirInst::Drop { .. }))
    );

    // 4. Dead-branch exact drop: `if.else` drops `a` at its very first instruction!
    let branch_fn = fn_by_name("branch_dead_drop");
    let b_else = branch_fn
        .blocks
        .iter()
        .find(|b| b.label == "if.else")
        .unwrap();
    assert!(
        matches!(b_else.insts.first(), Some(MirInst::Drop { .. })),
        "expected immediate drop(a) at entry of dead else branch:\n{}",
        branch_fn.dump()
    );

    // 5. Shared copy (`dup(a); b = a; node_val(a); drop(a)`): RC Elision cancels the redundant
    //    `dup(a)` + `drop(a)` pair down to 0 RC ops (Week 19 RC Elision)!
    let copy_fn = fn_by_name("shared_copy_and_move");
    assert_eq!(copy_fn.rc_stats().dup_count, 0);
    assert_eq!(copy_fn.rc_stats().drop_count, 0);
    assert_eq!(copy_fn.rc_stats().elided_rc_pairs, 1);

    // 6. RFC-0001 §3 `increment_head(node: owned Node) -> Node`:
    //    FBIP lowers into `drop_reuse(node)` + `fbip.fast` (0 RC) / `fbip.cow` (`dup(node.next)`).
    let inc_fn = fn_by_name("increment_head");
    assert_eq!(inc_fn.params[0].ownership, ParamOwnership::Owned);
    assert_eq!(inc_fn.rc_stats().reuse_sites, 1);
    assert_eq!(inc_fn.rc_stats().dup_count, 1);
    assert_eq!(inc_fn.rc_stats().drop_count, 0);
    assert!(
        inc_fn.dump().contains("drop_reuse(node)") && inc_fn.dump().contains("dup(node.next)"),
        "expected drop_reuse(node) and cow dup(node.next) in increment_head:\n{}",
        inc_fn.dump()
    );

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);
    let dump = mir.program.dump_cfg();
    settings.bind(|| {
        insta::assert_snapshot!("mir_perceus_liveness_and_borrowing", dump);
    });
}

/// Remediation MEM-2: built-in method receivers (`s.contains(..)`, `s.len()`) live inside the
/// CFG callee string. Liveness must still treat them as read, so `drop(s)` comes after the call.
#[test]
fn perceus_keeps_builtin_method_receiver_live_until_the_call() {
    let src = SourceFile::new(
        "receiver_liveness.avo",
        "fn f(i: i64) -> bool {\n    let s = \"abc{i}\"\n    return s.contains(\"b\")\n}\n\nfn g(i: i64) -> i64 {\n    let s = \"abc{i}\"\n    return s.len()\n}\n".to_string(),
    );
    let parsed = avocet_parser::parse(&src);
    assert!(parsed.diagnostics.is_empty());
    let hir = avocet_hir::lower_and_check(&src, &parsed.program);
    assert!(hir.diagnostics.is_empty(), "{:?}", hir.diagnostics);
    let mir = avocet_mir::lower_and_check(&src, &hir.program);
    assert!(mir.diagnostics.is_empty(), "{:?}", mir.diagnostics);

    let dump = mir.program.dump_cfg();
    for call in ["s.contains(", "s.len("] {
        let call_at = dump
            .find(call)
            .unwrap_or_else(|| panic!("missing `{call}` in\n{dump}"));
        let fn_start = dump[..call_at].rfind("fn ").unwrap();
        let fn_end = dump[call_at..]
            .find("\n}")
            .map_or(dump.len(), |e| call_at + e);
        let drop_at = dump[fn_start..fn_end]
            .find("drop(s)")
            .map(|d| fn_start + d)
            .unwrap_or_else(|| panic!("missing drop(s) in\n{dump}"));
        assert!(drop_at > call_at, "drop(s) precedes `{call}`:\n{dump}");
    }
}
