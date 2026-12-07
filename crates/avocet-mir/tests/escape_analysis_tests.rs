//! Week 20 Escape Analysis & Stack Promotion verification suite.
//!
//! Exit Criteria: Non-escaping local structs, nested structs, and small fixed arrays
//! are promoted to the stack with **0 RC operations** (`dup == 0`, `drop == 0`), while
//! escaping structs and large arrays (> `MAX_STACK_LIST_ELEMS`) remain heap-allocated.

use std::fs;
use std::path::{Path, PathBuf};

use avocet_diag::SourceFile;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-mir")
        .to_path_buf()
}

#[test]
fn escape_analysis_promotes_non_escaping_structs_and_small_arrays_with_zero_rc() {
    let path = workspace_root()
        .join("tests")
        .join("ui")
        .join("pass")
        .join("escape_analysis_stack_promotion.avo");
    let src = SourceFile::new(
        "tests/ui/pass/escape_analysis_stack_promotion.avo",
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

    // 1. Non-escaping local struct: stack-promoted, 0 RC ops!
    let local_s = fn_by_name("stack_local_struct");
    let s1 = local_s.rc_stats();
    assert_eq!(
        s1.stack_promotions,
        1,
        "expected Point promoted to stack:\n{}",
        local_s.dump()
    );
    assert_eq!(
        s1.total_rc_ops(),
        0,
        "stack-promoted struct must have 0 RC ops:\n{}",
        local_s.dump()
    );
    assert!(
        local_s
            .locals
            .iter()
            .any(|l| l.name == "p" && l.stack_promoted)
    );

    // 2. Non-escaping nested structs (2 Points + 1 Rect = 3 stack promotions), 0 RC ops!
    let nested = fn_by_name("stack_nested_structs");
    let s2 = nested.rc_stats();
    assert_eq!(
        s2.stack_promotions,
        3,
        "expected tl, br, r promoted to stack:\n{}",
        nested.dump()
    );
    assert_eq!(
        s2.total_rc_ops(),
        0,
        "nested stack-promoted structs must have 0 RC ops:\n{}",
        nested.dump()
    );

    // 3. Non-escaping small array (len=4 <= 16): stack-promoted, 0 RC ops!
    let small_arr = fn_by_name("stack_small_array");
    let s3 = small_arr.rc_stats();
    assert_eq!(
        s3.stack_promotions,
        1,
        "expected small list promoted to stack:\n{}",
        small_arr.dump()
    );
    assert_eq!(
        s3.total_rc_ops(),
        0,
        "stack-promoted small array must have 0 RC ops:\n{}",
        small_arr.dump()
    );
    assert!(
        small_arr
            .locals
            .iter()
            .any(|l| l.name == "xs" && l.stack_promoted)
    );

    // 4. Escaping returned struct: MUST stay on heap!
    let esc_s = fn_by_name("heap_escaping_struct");
    assert_eq!(esc_s.rc_stats().stack_promotions, 0);
    assert!(esc_s.locals.iter().all(|l| !l.stack_promoted));

    // 5. Large array (len=20 > MAX_STACK_LIST_ELEMS=16): MUST stay on heap & be dropped!
    let large_arr = fn_by_name("heap_large_array");
    let s5 = large_arr.rc_stats();
    assert_eq!(
        s5.stack_promotions, 0,
        "large array > 16 must not be stack-promoted"
    );
    assert_eq!(
        s5.drop_count, 1,
        "heap large array must be dropped via Exact Liveness"
    );

    // 6. Struct escaping inside Ok(p): MUST stay on heap!
    let esc_res = fn_by_name("heap_escaping_in_result");
    assert_eq!(esc_res.rc_stats().stack_promotions, 0);

    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(workspace_root().join("tests").join("ui").join("snapshots"));
    settings.set_prepend_module_to_snapshot(false);
    let dump = mir.program.dump_cfg();
    settings.bind(|| {
        insta::assert_snapshot!("mir_escape_analysis_stack_promotion", dump);
    });
}
