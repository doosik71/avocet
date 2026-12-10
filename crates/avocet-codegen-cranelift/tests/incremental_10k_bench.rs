use std::fmt::Write;

use avocet_codegen_cranelift::IncrementalProject;

/// Generates a valid, non-trivial Avocet module of ~530 lines (~20 concrete functions + 1 struct
/// with 2 methods) so 20 modules total > 10,500 lines and ~440 functions.
fn generate_synthetic_module(mod_idx: usize, imports_mod0: bool, tweak_fn5: bool) -> String {
    let mut s = String::with_capacity(16_384);
    if imports_mod0 {
        let _ = writeln!(s, "use mod_00");
        let _ = writeln!(s);
    }

    let _ = writeln!(s, "pub struct State{mod_idx:02} {{");
    let _ = writeln!(s, "    pub acc: i64");
    let _ = writeln!(s, "    pub step: i64");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);

    let _ = writeln!(s, "impl State{mod_idx:02} {{");
    let _ = writeln!(s, "    pub fn score(self) -> i64 {{");
    let _ = writeln!(s, "        let base = self.acc * 2 + self.step");
    let _ = writeln!(s, "        if base < 0 {{");
    let _ = writeln!(s, "            return -base");
    let _ = writeln!(s, "        }}");
    let _ = writeln!(s, "        return base");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s);
    let _ = writeln!(s, "    pub fn advance(mut self, delta: i64) {{");
    let _ = writeln!(s, "        self.acc += delta");
    let _ = writeln!(s, "        self.step += 1");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);

    for fn_idx in 0..20usize {
        let _ = writeln!(
            s,
            "pub fn compute_{mod_idx:02}_{fn_idx:02}(x: i64, y: i64) -> i64"
        );
        let _ = writeln!(s, "    requires x >= 0");
        let _ = writeln!(s, "{{");
        let _ = writeln!(s, "    let mut a = x + {}", (mod_idx + 1) * (fn_idx + 3));
        let _ = writeln!(s, "    let mut b = y * 2 + {}", fn_idx + 1);
        if imports_mod0 && fn_idx == 0 {
            let _ = writeln!(s, "    let ext = mod_00.compute_00_00(x, y)");
            let _ = writeln!(s, "    a += ext");
        }
        // Extra body lines on single-function edit test (shifts byte spans of all later functions!)
        if tweak_fn5 && mod_idx == 0 && fn_idx == 5 {
            let _ = writeln!(s, "    let edited_bonus = a + b + 42");
            let _ = writeln!(s, "    a = a + edited_bonus");
            let _ = writeln!(s, "    b = b + 7");
        }
        let _ = writeln!(s, "    let mut i = 0");
        let _ = writeln!(s, "    while i < 4 {{");
        let _ = writeln!(s, "        let tmp = (a + b) - i");
        let _ = writeln!(s, "        if tmp > 100 {{");
        let _ = writeln!(s, "            a = a + 3");
        let _ = writeln!(s, "        }} else {{");
        let _ = writeln!(s, "            b = b + 5");
        let _ = writeln!(s, "        }}");
        let _ = writeln!(s, "        i += 1");
        let _ = writeln!(s, "    }}");
        let _ = writeln!(s, "    let c1 = a * 3 - b");
        let _ = writeln!(s, "    let c2 = if c1 >= 0 {{ c1 + 1 }} else {{ -c1 + 2 }}");
        let _ = writeln!(s, "    let c3 = c2 + x + y");
        let _ = writeln!(s, "    let c4 = c3 * 2 - {}", fn_idx + 7);
        let _ = writeln!(
            s,
            "    let c5 = if c4 > 50 {{ c4 - 10 }} else {{ c4 + 10 }}"
        );
        let _ = writeln!(s, "    let c6 = c5 + a - b");
        let _ = writeln!(s, "    return c6");
        let _ = writeln!(s, "}}");
        let _ = writeln!(s);
    }

    s
}

#[test]
fn incremental_10k_line_project_single_function_edit_under_100ms() {
    const NUM_MODULES: usize = 20;

    let mut project = IncrementalProject::new();
    for i in 0..NUM_MODULES {
        let name = format!("mod_{i:02}");
        let path = format!("bench/{name}.avo");
        let src = generate_synthetic_module(i, i > 0, false);
        project.add_module(name, path, src);
    }
    for i in 1..NUM_MODULES {
        let name = format!("mod_{i:02}");
        project.set_dependencies(&name, &["mod_00"]);
    }

    let total_lines = project.total_lines();
    assert!(
        total_lines >= 10_000,
        "Week 24 benchmark requires >= 10,000 lines, got {total_lines}"
    );

    // 1. Cold full build across all 20 modules (>10,000 lines, 440 concrete functions).
    let cold = project.rebuild().expect("cold 10k build must succeed");
    assert!(
        !cold.has_errors(),
        "expected 0 diagnostics in cold 10k build, got {:?}",
        cold.diagnostics
    );
    assert_eq!(cold.total_modules, NUM_MODULES);
    assert_eq!(cold.functions_recompiled, cold.total_functions);
    assert_eq!(cold.functions_cached, 0);
    assert!(cold.total_object_bytes > 50_000);

    // 2. No-op rebuild: 0 queries re-executed, 0 functions recompiled.
    let noop = project.rebuild().expect("noop rebuild must succeed");
    assert!(!noop.has_errors());
    assert_eq!(noop.modules_reparsed, 0);
    assert_eq!(noop.modules_rechecked_hir, 0);
    assert_eq!(noop.modules_relowered_mir, 0);
    assert_eq!(noop.functions_recompiled, 0);
    assert_eq!(noop.functions_cached, cold.total_functions);

    // 3. Single-function body edit in root module `mod_00` (imported by ALL 19 other modules!),
    //    inserting 3 new lines inside `compute_00_05` so every subsequent function's spans shift.
    let edited_mod0 = generate_synthetic_module(0, false, true);
    project.update_module("mod_00", edited_mod0);

    let incr = project
        .rebuild()
        .expect("incremental single-fn edit rebuild must succeed");
    assert!(
        !incr.has_errors(),
        "expected 0 diagnostics after body edit, got {:?}",
        incr.diagnostics
    );

    eprintln!(
        "[BENCH 10K INCREMENTAL] lines={} modules={} funcs={} | cold={:.2}ms | noop={:.2}ms | single-fn-edit={:.2}ms (fe={:.2}ms, cg={:.2}ms, reparsed={}, hir={}, mir={}, recompiled={}, cached={})",
        incr.total_lines,
        incr.total_modules,
        incr.total_functions,
        cold.total_ms,
        noop.total_ms,
        incr.total_ms,
        incr.frontend_ms,
        incr.codegen_ms,
        incr.modules_reparsed,
        incr.modules_rechecked_hir,
        incr.modules_relowered_mir,
        incr.functions_recompiled,
        incr.functions_cached,
    );

    // Verify salsa early-cutoff: all 19 downstream importers of `mod_00` skip HIR & MIR!
    assert_eq!(incr.modules_reparsed, 1, "only mod_00 should reparse");
    assert_eq!(
        incr.modules_rechecked_hir, 1,
        "early-cutoff must prevent HIR recheck of all 19 importers"
    );
    assert_eq!(
        incr.modules_relowered_mir, 1,
        "early-cutoff must prevent MIR re-lowering of all 19 importers"
    );

    // Verify span-free MIR fingerprinting: ONLY the 1 edited function recompiles in Cranelift!
    assert_eq!(
        incr.functions_recompiled, 1,
        "only the single edited function should recompile"
    );
    assert_eq!(incr.functions_cached, incr.total_functions - 1);

    // Week 24 Exit Criterion: < 100ms incremental rebuild on 10,000+ lines!
    // AddressSanitizer slows the rebuild several times (about 180ms in CI); the CI ASAN step
    // sets ASAN_OPTIONS, which stable Rust cannot detect at compile time.
    let limit_ms = if std::env::var_os("ASAN_OPTIONS").is_some() {
        500.0
    } else {
        100.0
    };
    assert!(
        incr.total_ms < limit_ms,
        "Week 24 exit criterion failed: incremental rebuild took {:.2}ms (must be < {limit_ms}ms)",
        incr.total_ms
    );
}

#[test]
fn incremental_cross_module_signature_change_propagates_to_importers() {
    let mut project = IncrementalProject::new();
    project.add_module(
        "core_math",
        "src/core_math.avo",
        r#"
pub fn add_tax(amount: i64) -> i64 {
    return amount + amount / 10
}
"#,
    );
    project.add_module(
        "app_service",
        "src/app_service.avo",
        r#"
use core_math

pub fn checkout(subtotal: i64) -> i64 {
    let total: i64 = core_math.add_tax(subtotal)
    return total
}
"#,
    );
    project.set_dependencies("app_service", &["core_math"]);

    // 1. Cold build passes cleanly.
    let r1 = project.rebuild().unwrap();
    assert!(!r1.has_errors(), "{:?}", r1.diagnostics);
    assert_eq!(r1.functions_recompiled, 2);

    // 2. Body-only edit in `core_math.add_tax`: `app_service` is cut off early!
    project.update_module(
        "core_math",
        r#"
pub fn add_tax(amount: i64) -> i64 {
    let rate = 20
    return amount + amount / rate
}
"#,
    );
    let r2 = project.rebuild().unwrap();
    assert!(!r2.has_errors(), "{:?}", r2.diagnostics);
    assert_eq!(r2.modules_rechecked_hir, 1);
    assert_eq!(r2.modules_relowered_mir, 1);
    assert_eq!(r2.functions_recompiled, 1);
    assert_eq!(r2.functions_cached, 1);

    // 3. Signature change in `core_math.add_tax` (`-> f64`): MUST invalidate `app_service`
    //    and report `E4001` type mismatch!
    project.update_module(
        "core_math",
        r#"
pub fn add_tax(amount: i64) -> f64 {
    return f64(amount) * 1.1
}
"#,
    );
    let r3 = project.rebuild().unwrap();
    assert!(
        r3.has_errors(),
        "signature change in core_math must surface E4001 in app_service"
    );
    assert!(
        r3.diagnostics.iter().any(|d| d.code == "E4001"),
        "expected E4001 in app_service, got {:?}",
        r3.diagnostics
    );
}
