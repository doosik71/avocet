use std::fs;
use std::path::Path;

use avocet_diag::SourceFile;
use avocet_hir::Ty;
use avocet_mir::{MirInst, PromoteTypeKind, lower_and_check, needs_rc, promote_fn_name_for_ty};

fn compile_mir(name: &str, code: &str) -> avocet_mir::MirResult {
    let src = SourceFile::new(name, code);
    let parsed = avocet_parser::parse(&src);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected parse errors in {name}: {:#?}",
        parsed.diagnostics
    );
    let hir = avocet_hir::lower_and_check(&src, &parsed.program);
    assert!(
        hir.diagnostics.is_empty(),
        "unexpected HIR errors in {name}: {:#?}",
        hir.diagnostics
    );
    lower_and_check(&src, &hir.program)
}

#[test]
fn generates_recursive_object_tree_promote_fns_and_inserts_promote_atomic_at_spawn() {
    let code = r#"
pub struct Node {
    pub val: i64
    pub label: str
    pub next: Node?
}

pub struct Config {
    pub host: str
    pub port: i64
    pub tags: [str]
    pub root: Node
}

pub async fn run_parallel(cfg: Config, limit: i64) -> (i64, i64) {
    let local_node = Node { val: limit, label: "worker", next: none }
    return await task.scope(|s| async {
        let t1 = s.spawn(|| cfg.port + limit)
        let t2 = s.spawn(|| local_node.val)
        return (await t1, await t2)
    })
}
"#;

    let mir = compile_mir("promote_tree.avo", code);
    assert!(
        !mir.has_errors(),
        "unexpected MIR errors: {:#?}",
        mir.diagnostics
    );

    // 1. Verify recursive `PromoteFnSpec` functions were generated for `Config`, `Node`, `[str]`,
    //    `Node?`, and `str`.
    let fn_names: Vec<&str> = mir
        .program
        .promote_fns
        .iter()
        .map(|f| f.fn_name.as_str())
        .collect();
    assert!(
        fn_names.contains(&"__avocet_promote_Config"),
        "expected __avocet_promote_Config in {fn_names:?}"
    );
    assert!(
        fn_names.contains(&"__avocet_promote_Node"),
        "expected __avocet_promote_Node in {fn_names:?}"
    );
    assert!(
        fn_names.contains(&"__avocet_promote_opt_Node"),
        "expected __avocet_promote_opt_Node in {fn_names:?}"
    );
    assert!(
        fn_names.contains(&"__avocet_promote_list_str"),
        "expected __avocet_promote_list_str in {fn_names:?}"
    );
    assert!(
        fn_names.contains(&"__avocet_promote_str"),
        "expected __avocet_promote_str in {fn_names:?}"
    );

    // Verify `Config` promotes ONLY its RC fields (`host`, `tags`, `root`) and skips scalar `port`.
    let cfg_spec = mir
        .program
        .promote_fns
        .iter()
        .find(|f| f.fn_name == "__avocet_promote_Config")
        .unwrap();
    match &cfg_spec.kind {
        PromoteTypeKind::Struct { rc_fields, .. } => {
            let names: Vec<&str> = rc_fields.iter().map(|f| f.field_name.as_str()).collect();
            assert_eq!(names, vec!["host", "tags", "root"]);
        }
        other => panic!("expected Struct promote kind for Config, got {other:?}"),
    }
    let cfg_dump = cfg_spec.dump();
    assert!(cfg_dump.contains("if header_kind(obj) != 00 { return }"));
    assert!(cfg_dump.contains("header_promote_00_to_01(obj)"));
    assert!(cfg_dump.contains("enqueue_child(obj.root"));

    // Verify `Node` recursively refers to `__avocet_promote_opt_Node` (cycle-safe generation!).
    let node_spec = mir
        .program
        .promote_fns
        .iter()
        .find(|f| f.fn_name == "__avocet_promote_Node")
        .unwrap();
    match &node_spec.kind {
        PromoteTypeKind::Struct { rc_fields, .. } => {
            let names: Vec<&str> = rc_fields.iter().map(|f| f.field_name.as_str()).collect();
            assert_eq!(names, vec!["label", "next"]);
            assert_eq!(rc_fields[1].child_promote_fn, "__avocet_promote_opt_Node");
        }
        other => panic!("expected Struct promote kind for Node, got {other:?}"),
    }

    // 2. Verify CFG contains `MirInst::PromoteAtomic` for `cfg` and `local_node`, NOT `limit`!
    let run_fn = mir
        .program
        .functions
        .iter()
        .find(|f| f.sig.name == "run_parallel")
        .unwrap();
    let cfg_dump = run_fn.cfg.dump();
    assert!(
        cfg_dump.contains("promote_atomic(cfg, __avocet_promote_Config)"),
        "expected promote_atomic(cfg, ...) in CFG:\n{cfg_dump}"
    );
    assert!(
        cfg_dump.contains("promote_atomic(local_node, __avocet_promote_Node)"),
        "expected promote_atomic(local_node, ...) in CFG:\n{cfg_dump}"
    );
    assert!(
        !cfg_dump.contains("promote_atomic(limit"),
        "scalar `limit: i64` must NOT be promoted"
    );
    assert_eq!(run_fn.cfg.rc_stats().promote_atomic_count, 2);

    // 3. Escape analysis MUST NOT stack-promote `local_node` because it crosses `s.spawn`!
    let local_node_meta = run_fn
        .cfg
        .locals
        .iter()
        .find(|l| l.name == "local_node")
        .unwrap();
    assert!(
        !local_node_meta.stack_promoted,
        "local_node crosses s.spawn so it must stay heap-allocated with an ObjHeader"
    );
}

#[test]
fn skips_stack_scalars_and_arena_ids_at_spawn_boundary() {
    let code = r#"
use std.arena

pub struct GraphNode {
    pub weight: i64
    pub next: Id<GraphNode>?
}

pub async fn compute_with_ids(root_id: Id<GraphNode>, count: i64, flag: bool) -> i64 {
    return await task.scope(|s| async {
        let t1 = s.spawn(|| i64(root_id.index) + count)
        let t2 = s.spawn(|| if flag { i64(root_id.generation) } else { 0 })
        return await t1 + await t2
    })
}
"#;

    let mir = compile_mir("skip_scalars_and_ids.avo", code);
    assert!(
        !mir.has_errors(),
        "unexpected MIR errors: {:#?}",
        mir.diagnostics
    );

    // `std.arena.Id<GraphNode>` is a 64-bit value handle -> zero RC overhead!
    let id_ty = Ty::Named {
        name: "std.arena.Id".to_string(),
        args: vec![Ty::Named {
            name: "GraphNode".to_string(),
            args: Vec::new(),
        }],
    };
    assert!(!needs_rc(&id_ty));
    assert_eq!(
        promote_fn_name_for_ty(&Ty::List(Box::new(Ty::Str))),
        "__avocet_promote_list_str"
    );

    // Zero promotion functions or `PromoteAtomic` instructions emitted when only scalars & `Id<T>` cross spawn!
    assert!(
        mir.program.promote_fns.is_empty(),
        "expected 0 promote_fns for scalar/Id<T>-only spawns, got: {:#?}",
        mir.program.promote_fns
    );
    let f = &mir.program.functions[0];
    assert_eq!(f.cfg.rc_stats().promote_atomic_count, 0);
    for bb in &f.cfg.blocks {
        for inst in &bb.insts {
            assert!(!matches!(inst, MirInst::PromoteAtomic { .. }));
        }
    }
}

#[test]
fn checks_stdlib_arena_avo_and_cyclic_graph_end_to_end() {
    // 1. Parse, format-check, HIR-check, and MIR-check `stdlib/std/arena.avo`.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap();
    let arena_path = root.join("stdlib").join("std").join("arena.avo");
    let arena_src = fs::read_to_string(&arena_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", arena_path.display()));
    let mir_stdlib = compile_mir("stdlib/std/arena.avo", &arena_src);
    assert!(
        !mir_stdlib.has_errors(),
        "stdlib/std/arena.avo produced MIR errors: {:#?}",
        mir_stdlib.diagnostics
    );

    // 2. Check cyclic graph usage with `std.arena.Pool<T>` and `Id<T>` crossing `s.spawn`.
    let cyclic_code = r#"
use std.arena

pub struct Vertex {
    pub label: str
    pub next: Id<Vertex>?
}

pub async fn build_and_inspect_cycle() -> i64 {
    let mut pool: Pool<Vertex> = std.arena.Pool.new<Vertex>()
    let a = pool.insert(Vertex { label: "A", next: none })
    let b = pool.insert(Vertex { label: "B", next: Some(a) })
    let _ok = pool.set(a, Vertex { label: "A", next: Some(b) })
    let has_a = pool.contains(a)
    let len = pool.len()
    return await task.scope(|s| async {
        let t1 = s.spawn(|| if has_a { pool.len() } else { 0 })
        let t2 = s.spawn(|| i64(b.index) + len)
        return await t1 + await t2
    })
}
"#;
    let mir_cyclic = compile_mir("cyclic_graph.avo", cyclic_code);
    assert!(
        !mir_cyclic.has_errors(),
        "cyclic_graph.avo produced MIR errors: {:#?}",
        mir_cyclic.diagnostics
    );
    // `pool` (heap `std.arena.Pool<Vertex>`) IS promoted across `s.spawn`, while `b: Id<Vertex>`,
    // `has_a: bool`, and `len: i64` are NOT promoted!
    let f = &mir_cyclic.program.functions[0];
    let dump = f.cfg.dump();
    assert!(
        dump.contains("promote_atomic(pool, __avocet_promote_std_arena_Pool_Vertex)"),
        "expected promote_atomic(pool, ...) in CFG:\n{dump}"
    );
    assert!(!dump.contains("promote_atomic(b,"));
    assert!(!dump.contains("promote_atomic(len,"));
    assert!(!dump.contains("promote_atomic(has_a,"));
}
