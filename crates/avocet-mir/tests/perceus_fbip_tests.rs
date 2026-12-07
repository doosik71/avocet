//! Week 19 Perceus Reuse Analysis (FBIP) & RC Elision verification suite.
//!
//! Includes a direct CFG MIR executor backed by real `avocet-rt` heap allocations
//! (`avocet_alloc`, `avocet_dup`, `avocet_drop`, `avocet_drop_reuse`, `avocet_alloc_at`,
//! `avocet_pin`) proving the Week 19 Exit Criteria:
//! `increment_head(Node)` performs **0 `malloc` and 0 `free`** when `rc == 1` (`fbip.fast`)
//! and seamlessly falls back to Copy-on-Write (`fbip.cow`) when `rc > 1` or FFI-pinned.

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::mem::{align_of, size_of};
use std::path::{Path, PathBuf};

use avocet_diag::SourceFile;
use avocet_mir::{
    MirCfgBody, MirInst, MirOperand, MirPlace, MirRvalue, MirTerminator, ParamOwnership,
};
use avocet_parser::BinaryOp;
use avocet_rt::{
    alloc_stats, alloc_typed, avocet_alloc_at, avocet_drop, avocet_drop_reuse, avocet_dup,
    avocet_pin, avocet_unpin, header_ptr_const, reset_alloc_stats,
};

#[repr(C)]
#[derive(Copy, Clone, Debug)]
struct RtNode {
    val: i64,
    next: *mut u8,
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-mir")
        .to_path_buf()
}

fn compile_fbip_example() -> avocet_mir::MirProgram {
    let path = workspace_root()
        .join("tests")
        .join("ui")
        .join("pass")
        .join("perceus_fbip_and_elision.avo");
    let src = SourceFile::new(
        "tests/ui/pass/perceus_fbip_and_elision.avo",
        fs::read_to_string(&path).unwrap(),
    );
    let parsed = avocet_parser::parse(&src);
    assert!(parsed.diagnostics.is_empty());
    let hir = avocet_hir::lower_and_check(&src, &parsed.program);
    assert!(hir.diagnostics.is_empty());
    let mir = avocet_mir::lower_and_check(&src, &hir.program);
    assert!(mir.diagnostics.is_empty());
    assert_eq!(mir.program.verify_cfgs(), Ok(()));
    mir.program
}

/// Minimal CFG MIR executor for `Node`-manipulating functions backed by real `avocet-rt` heap ops.
/// Returns `(result_node_ptr, took_fast_path)`.
unsafe fn exec_node_cfg_on_avocet_rt(cfg: &MirCfgBody, arg_node_ptr: *mut u8) -> (*mut u8, bool) {
    #[derive(Copy, Clone, Debug)]
    enum Val {
        Int(i64),
        Ptr(*mut u8),
    }

    impl Val {
        fn as_int(self) -> i64 {
            match self {
                Val::Int(v) => v,
                Val::Ptr(p) => p as i64,
            }
        }
        fn as_ptr(self) -> *mut u8 {
            match self {
                Val::Ptr(p) => p,
                Val::Int(v) => v as *mut u8,
            }
        }
    }

    let mut env: HashMap<String, Val> = HashMap::new();
    env.insert(cfg.params[0].name.clone(), Val::Ptr(arg_node_ptr));

    let read_place = |place: &MirPlace, env: &HashMap<String, Val>| -> Val {
        match place {
            MirPlace::Local { name, .. } => env[name],
            MirPlace::Temp(t) => env[&t.to_string()],
            MirPlace::ReturnSlot => env["_ret"],
            MirPlace::Field { base, field } => {
                let base_ptr = match base.as_ref() {
                    MirPlace::Local { name, .. } => env[name].as_ptr(),
                    MirPlace::Temp(t) => env[&t.to_string()].as_ptr(),
                    other => panic!("unsupported nested base place {other}"),
                };
                let node = unsafe { &*(base_ptr as *const RtNode) };
                match field.as_str() {
                    "val" => Val::Int(node.val),
                    "next" => Val::Ptr(node.next),
                    other => panic!("unknown field {other}"),
                }
            }
            MirPlace::Index { .. } => panic!("unexpected index place"),
        }
    };

    let read_op = |op: &MirOperand, env: &HashMap<String, Val>| -> Val {
        match op {
            MirOperand::Place(p) => read_place(p, env),
            MirOperand::ConstInt(s) => Val::Int(s.parse::<i64>().unwrap()),
            MirOperand::ConstNone => Val::Ptr(std::ptr::null_mut()),
            other => panic!("unsupported operand {other}"),
        }
    };

    let mut cur_bb = 0usize;
    let mut took_fast_path = false;

    loop {
        let bb = &cfg.blocks[cur_bb];
        if bb.label == "fbip.fast" {
            took_fast_path = true;
        }
        for inst in &bb.insts {
            match inst {
                MirInst::Dup { place, .. } => {
                    let ptr = read_place(place, &env).as_ptr();
                    unsafe { avocet_dup(ptr) };
                }
                MirInst::Drop { place, .. } => {
                    let ptr = read_place(place, &env).as_ptr();
                    unsafe { avocet_drop(ptr, size_of::<RtNode>(), align_of::<RtNode>()) };
                }
                MirInst::Assign { place, rvalue, .. } => {
                    let val = match rvalue {
                        MirRvalue::Use(op) => read_op(op, &env),
                        MirRvalue::Binary {
                            op: BinaryOp::Add,
                            left,
                            right,
                        } => Val::Int(read_op(left, &env).as_int() + read_op(right, &env).as_int()),
                        MirRvalue::DropReuse { place: old_p, .. } => {
                            let old_ptr = read_place(old_p, &env).as_ptr();
                            let tok = unsafe { avocet_drop_reuse(old_ptr) };
                            Val::Ptr(tok)
                        }
                        MirRvalue::AllocAt { token, fields, .. } => {
                            let raw_tok = match token {
                                Some(tok_op) => read_op(tok_op, &env).as_ptr(),
                                None => std::ptr::null_mut(),
                            };
                            let dst = unsafe {
                                avocet_alloc_at(raw_tok, size_of::<RtNode>(), align_of::<RtNode>())
                            };
                            let node_mut = unsafe { &mut *(dst as *mut RtNode) };
                            for (fname, fop) in fields {
                                match fname.as_str() {
                                    "val" => node_mut.val = read_op(fop, &env).as_int(),
                                    "next" => node_mut.next = read_op(fop, &env).as_ptr(),
                                    other => panic!("unknown RtNode field {other}"),
                                }
                            }
                            Val::Ptr(dst)
                        }
                        other => panic!("unsupported rvalue in FBIP test executor: {other}"),
                    };
                    let key = match place {
                        MirPlace::Local { name, .. } => name.clone(),
                        MirPlace::Temp(t) => t.to_string(),
                        MirPlace::ReturnSlot => "_ret".to_string(),
                        other => panic!("unsupported assignment place {other}"),
                    };
                    env.insert(key, val);
                }
                MirInst::StorageLive { .. } | MirInst::StorageDead { .. } => {}
                other => panic!("unsupported inst in FBIP test executor: {other}"),
            }
        }

        match &bb.terminator {
            MirTerminator::Goto { target } => cur_bb = target.0,
            MirTerminator::SwitchReuse {
                token,
                reuse_bb,
                cow_bb,
            } => {
                let tok_ptr = read_op(token, &env).as_ptr();
                cur_bb = if !tok_ptr.is_null() {
                    reuse_bb.0
                } else {
                    cow_bb.0
                };
            }
            MirTerminator::Return { value: Some(v) } => {
                return (read_op(v, &env).as_ptr(), took_fast_path);
            }
            other => panic!("unexpected terminator {other}"),
        }
    }
}

#[test]
fn fbip_mir_structure_and_rc_elision_snapshot() {
    let program = compile_fbip_example();
    let fn_by_name = |name: &str| {
        &program
            .functions
            .iter()
            .find(|f| f.sig.name == name)
            .unwrap_or_else(|| panic!("missing fn {name}"))
            .cfg
    };

    // 1. increment_head(node: owned Node) -> Node
    let inc = fn_by_name("increment_head");
    assert_eq!(inc.params[0].ownership, ParamOwnership::Owned);
    let inc_stats = inc.rc_stats();
    assert_eq!(inc_stats.reuse_sites, 1);
    assert_eq!(inc_stats.elided_rc_pairs, 1);
    let fast_bb = inc.blocks.iter().find(|b| b.label == "fbip.fast").unwrap();
    let cow_bb = inc.blocks.iter().find(|b| b.label == "fbip.cow").unwrap();
    // Fast path has ZERO dup/drop instructions!
    assert!(
        !fast_bb
            .insts
            .iter()
            .any(|i| matches!(i, MirInst::Dup { .. } | MirInst::Drop { .. }))
    );
    // Slow path dups preserved child `node.next` before CoW alloc!
    assert!(
        cow_bb
            .insts
            .iter()
            .any(|i| matches!(i, MirInst::Dup { .. }))
    );

    // 2. replace_both: FBIP reuse overwriting all fields (no preserved fields)
    let rep = fn_by_name("replace_both");
    assert_eq!(rep.params[0].ownership, ParamOwnership::Owned);
    assert_eq!(rep.rc_stats().reuse_sites, 1);

    // 3. chained_local_update: local-variable FBIP reuse!
    let local_fbip = fn_by_name("chained_local_update");
    assert_eq!(local_fbip.rc_stats().reuse_sites, 1);

    // 4. read_only_elision: RC Elision cancels `dup(a)` + `drop(a)` down to 0 RC ops!
    let elided = fn_by_name("read_only_elision");
    assert_eq!(elided.rc_stats().total_rc_ops(), 0);
    assert_eq!(elided.rc_stats().elided_rc_pairs, 1);

    // 5. node_val remains Borrowed with 0 RC ops!
    let nv = fn_by_name("node_val");
    assert_eq!(nv.params[0].ownership, ParamOwnership::Borrowed);
    assert_eq!(nv.rc_stats().total_rc_ops(), 0);

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);
    let dump = program.dump_cfg();
    settings.bind(|| {
        insta::assert_snapshot!("mir_perceus_fbip_and_elision", dump);
    });
}

#[test]
fn increment_head_mir_executed_on_avocet_rt_has_zero_malloc_free_when_rc_is_1() {
    let program = compile_fbip_example();
    let inc_cfg = &program
        .functions
        .iter()
        .find(|f| f.sig.name == "increment_head")
        .unwrap()
        .cfg;

    // Allocate tail + head on real `avocet-rt` heap.
    let tail = alloc_typed(RtNode {
        val: 999,
        next: std::ptr::null_mut(),
    });
    let mut head = alloc_typed(RtNode {
        val: 10,
        next: tail.as_ptr() as *mut u8,
    })
    .as_ptr() as *mut u8;
    let initial_head_addr = head as usize;

    // --- Case A: Unique owner (`rc == 1`) -> 100 calls with ZERO malloc / ZERO free! ---
    reset_alloc_stats();
    for step in 1..=100i64 {
        let (new_head, fast) = unsafe { exec_node_cfg_on_avocet_rt(inc_cfg, head) };
        assert!(fast, "unique Node (rc==1) must execute fbip.fast");
        assert_eq!(
            new_head as usize, initial_head_addr,
            "in-place FBIP must reuse exact same heap address"
        );
        head = new_head;
        let node_ref = unsafe { &*(head as *const RtNode) };
        assert_eq!(node_ref.val, 10 + step);
        assert_eq!(node_ref.next, tail.as_ptr() as *mut u8);
        // Preserved child `tail` was NEVER unnecessarily dup'd on the fast path!
        let tail_hdr = unsafe { &*header_ptr_const(tail.as_ptr() as *const u8) };
        assert_eq!(tail_hdr.ref_count(), 0);
    }

    let fast_stats = alloc_stats();
    assert_eq!(
        fast_stats.alloc_count, 0,
        "FBIP rc==1 must call malloc 0 times"
    );
    assert_eq!(
        fast_stats.free_count, 0,
        "FBIP rc==1 must call free 0 times"
    );
    assert_eq!(fast_stats.reuse_hits, 100);
    assert_eq!(fast_stats.cow_allocs, 0);

    // --- Case B: Shared owner (`rc == 2`) -> automatic CoW slow path (`fbip.cow`)! ---
    reset_alloc_stats();
    unsafe { avocet_dup(head) };
    let (cow_head, fast_shared) = unsafe { exec_node_cfg_on_avocet_rt(inc_cfg, head) };
    assert!(!fast_shared, "shared Node (rc==2) must execute fbip.cow");
    assert_ne!(cow_head as usize, initial_head_addr);
    unsafe {
        assert_eq!(
            (*(head as *const RtNode)).val,
            110,
            "original shared node preserved"
        );
        assert_eq!((*(cow_head as *const RtNode)).val, 111, "CoW copy updated");
        // Child `tail` was properly dup'd on the CoW slow path (`rc == 1`, i.e., 2 owners)!
        let tail_hdr = &*header_ptr_const(tail.as_ptr() as *const u8);
        assert_eq!(tail_hdr.ref_count(), 1);
    }
    let cow_stats = alloc_stats();
    assert_eq!(cow_stats.alloc_count, 1);
    assert_eq!(cow_stats.cow_allocs, 1);
    assert_eq!(cow_stats.reuse_hits, 0);

    // --- Case C: Unique but FFI-pinned (`rc == 1, pinned == 1`) -> forced CoW! ---
    unsafe { avocet_pin(head) };
    let (pinned_cow, fast_pinned) = unsafe { exec_node_cfg_on_avocet_rt(inc_cfg, head) };
    assert!(!fast_pinned, "FFI-pinned Node must NOT be mutated in-place");
    assert_ne!(pinned_cow as usize, initial_head_addr);
    unsafe {
        assert_eq!((*(head as *const RtNode)).val, 110);
        assert_eq!((*(pinned_cow as *const RtNode)).val, 111);
        avocet_unpin(head);
    }

    // Clean up all heap objects (head + cow_head + pinned_cow + 3 refs to tail).
    unsafe {
        assert!(!avocet_drop(
            tail.as_ptr() as *mut u8,
            size_of::<RtNode>(),
            align_of::<RtNode>()
        ));
        assert!(!avocet_drop(
            tail.as_ptr() as *mut u8,
            size_of::<RtNode>(),
            align_of::<RtNode>()
        ));
        assert!(avocet_drop(
            tail.as_ptr() as *mut u8,
            size_of::<RtNode>(),
            align_of::<RtNode>()
        ));
        assert!(avocet_drop(head, size_of::<RtNode>(), align_of::<RtNode>()));
        assert!(avocet_drop(
            cow_head,
            size_of::<RtNode>(),
            align_of::<RtNode>()
        ));
        assert!(avocet_drop(
            pinned_cow,
            size_of::<RtNode>(),
            align_of::<RtNode>()
        ));
    }
}
