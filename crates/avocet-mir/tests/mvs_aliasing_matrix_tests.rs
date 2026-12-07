//! Week 16 MVS Aliasing & Second-Class Reference Test Matrix.
//!
//! Covers 30 distinct complex struct/field/index/tuple/method-receiver aliasing &
//! disjointness scenarios (exceeding the 25-case Week 16 Exit Criteria) plus 7
//! second-class reference escape scenarios (`E2043`).

use avocet_diag::{SourceFile, validate_v1_schema};

const PREAMBLE: &str = r#"
pub struct Point {
    pub x: i64
    pub y: i64
}

pub struct Rect {
    pub top_left: Point
    pub bottom_right: Point
}

pub struct Scene {
    pub primary: Rect
    pub secondary: Rect
}

impl Point {
    pub fn merge(mut self, other: mut Point) {
        self.x += other.x
        other.y += 1
    }

    pub fn absorb(mut self, val: mut i64) {
        self.x += val
        val = 0
    }
}

fn swap_i64(a: mut i64, b: mut i64) {
    let t = a
    a = b
    b = t
}

fn swap_pts(a: mut Point, b: mut Point) {
    let t = a
    a = b
    b = t
}

fn touch_pt_and_field(p: mut Point, c: mut i64) {
    p.x += c
    c += 1
}

fn touch_field_and_pt(c: mut i64, p: mut Point) {
    c += 1
    p.x += c
}

fn touch_rect_and_pt(r: mut Rect, p: mut Point) {
    r.top_left.x += p.x
    p.y += 1
}

fn touch_rect_and_coord(r: mut Rect, c: mut i64) {
    r.top_left.x += c
    c += 1
}

fn touch_scene_and_coord(s: mut Scene, c: mut i64) {
    s.primary.top_left.x += c
    c += 1
}

fn touch_arr_and_elem(arr: mut [i64], elem: mut i64) {
    elem += 1
    arr[0] = elem
}

fn tri_i64(a: mut i64, b: mut i64, c: mut i64) {
    a += 1
    b += 2
    c += 3
}

const IDX_A: i64 = 0
const IDX_B: i64 = 0
const IDX_C: i64 = 1
"#;

fn check_case(name: &str, body: &str, expected_codes: &[&str]) {
    let full = format!("{PREAMBLE}\nfn case_fn(i: i64, j: i64) {{\n{body}\n}}\n");
    let source = SourceFile::new(format!("matrix/{name}.avo"), full);

    let parsed = avocet_parser::parse(&source);
    assert!(
        parsed.diagnostics.is_empty(),
        "case '{name}' parse failed: {:?}",
        parsed.diagnostics
    );

    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    assert!(
        hir.diagnostics.is_empty(),
        "case '{name}' HIR failed: {:?}",
        hir.diagnostics
    );

    let mir = avocet_mir::lower_and_check(&source, &hir.program);
    assert_eq!(mir.program.verify_cfgs(), Ok(()));

    let report = mir.to_ai_json_report();
    let json = report.to_json_value().unwrap();
    assert_eq!(
        validate_v1_schema(&json),
        Ok(()),
        "case '{name}' produced invalid AI-JSON"
    );

    let actual_codes: Vec<&str> = report.diagnostics.iter().map(|d| d.code.as_str()).collect();
    assert_eq!(
        actual_codes,
        expected_codes,
        "case '{name}' diagnostic code mismatch.\nReport:\n{}",
        report.to_json_pretty().unwrap()
    );
}

#[test]
fn complex_struct_and_array_aliasing_matrix_30_cases_100_percent_accurate() {
    // --- 20 MUST-DETECT ALIASING CASES (E2041) ---
    let aliasing_cases: &[(&str, &str)] = &[
        // 1. Whole struct vs whole struct
        (
            "01_whole_struct_same",
            "let mut p = Point { x: 1, y: 2 }\n    swap_pts(p, p)",
        ),
        // 2. Same struct field
        (
            "02_same_struct_field",
            "let mut p = Point { x: 1, y: 2 }\n    swap_i64(p.x, p.x)",
        ),
        // 3. Whole struct vs child field (prefix overlap)
        (
            "03_parent_vs_child_field",
            "let mut p = Point { x: 1, y: 2 }\n    touch_pt_and_field(p, p.x)",
        ),
        // 4. Child field vs parent struct (reverse prefix overlap)
        (
            "04_child_field_vs_parent",
            "let mut p = Point { x: 1, y: 2 }\n    touch_field_and_pt(p.y, p)",
        ),
        // 5. Nested struct same leaf field
        (
            "05_nested_same_leaf",
            "let mut r = Rect { top_left: Point { x: 1, y: 2 }, bottom_right: Point { x: 3, y: 4 } }\n    swap_i64(r.top_left.x, r.top_left.x)",
        ),
        // 6. Nested struct vs child sub-struct
        (
            "06_rect_vs_substruct",
            "let mut r = Rect { top_left: Point { x: 1, y: 2 }, bottom_right: Point { x: 3, y: 4 } }\n    touch_rect_and_pt(r, r.top_left)",
        ),
        // 7. Nested struct vs deep leaf field
        (
            "07_rect_vs_deep_leaf",
            "let mut r = Rect { top_left: Point { x: 1, y: 2 }, bottom_right: Point { x: 3, y: 4 } }\n    touch_rect_and_coord(r, r.bottom_right.y)",
        ),
        // 8. 3-level nested Scene vs deep leaf field
        (
            "08_scene_vs_3level_leaf",
            "let mut s = Scene { primary: Rect { top_left: Point { x: 1, y: 2 }, bottom_right: Point { x: 3, y: 4 } }, secondary: Rect { top_left: Point { x: 5, y: 6 }, bottom_right: Point { x: 7, y: 8 } } }\n    touch_scene_and_coord(s, s.primary.top_left.x)",
        ),
        // 9. Same constant array index
        (
            "09_same_const_array_idx",
            "let mut arr = [1, 2, 3]\n    swap_i64(arr[0], arr[0])",
        ),
        // 10. Same constant array index + same field
        (
            "10_same_const_idx_same_field",
            "let mut pts = [Point { x: 1, y: 2 }, Point { x: 3, y: 4 }]\n    swap_i64(pts[0].x, pts[0].x)",
        ),
        // 11. Whole array vs constant element
        (
            "11_whole_array_vs_elem",
            "let mut arr = [1, 2, 3]\n    touch_arr_and_elem(arr, arr[1])",
        ),
        // 12. Dynamic index vs dynamic index
        (
            "12_dynamic_vs_dynamic_idx",
            "let mut arr = [1, 2, 3]\n    swap_i64(arr[i], arr[j])",
        ),
        // 13. Dynamic index vs constant index
        (
            "13_dynamic_vs_const_idx",
            "let mut arr = [1, 2, 3]\n    swap_i64(arr[i], arr[0])",
        ),
        // 14. Dynamic index + same struct field
        (
            "14_dynamic_idx_same_field",
            "let mut pts = [Point { x: 1, y: 2 }, Point { x: 3, y: 4 }]\n    swap_i64(pts[i].x, pts[j].x)",
        ),
        // 15. `mut self` receiver vs same struct argument
        (
            "15_mut_self_vs_same_struct",
            "let mut p = Point { x: 1, y: 2 }\n    p.merge(p)",
        ),
        // 16. `mut self` receiver vs own field
        (
            "16_mut_self_vs_own_field",
            "let mut p = Point { x: 1, y: 2 }\n    p.absorb(p.x)",
        ),
        // 17. Distinct const names folding to same constant index (IDX_A == 0, IDX_B == 0)
        (
            "17_const_folded_same_idx",
            "let mut arr = [1, 2, 3]\n    swap_i64(arr[IDX_A], arr[IDX_B])",
        ),
        // 18. 2D matrix same constant coordinates
        (
            "18_2d_same_const_idx",
            "let mut grid = [[1, 2], [3, 4]]\n    swap_i64(grid[0][1], grid[0][1])",
        ),
        // 19. 2D matrix same row + dynamic column
        (
            "19_2d_same_row_dynamic_col",
            "let mut grid = [[1, 2], [3, 4]]\n    swap_i64(grid[0][i], grid[0][j])",
        ),
        // 20. Tuple same field & 3-way call conflict (arg 1 vs arg 3)
        (
            "20_three_way_conflict_arg1_arg3",
            "let mut p = Point { x: 1, y: 2 }\n    tri_i64(p.x, p.y, p.x)",
        ),
    ];

    for (name, body) in aliasing_cases {
        check_case(name, body, &["E2041"]);
    }

    // --- 10 DISJOINT MUST-PASS CASES (0 DIAGNOSTICS) ---
    let disjoint_cases: &[(&str, &str)] = &[
        // 21. Distinct sibling fields of same struct
        (
            "21_disjoint_struct_fields",
            "let mut p = Point { x: 1, y: 2 }\n    swap_i64(p.x, p.y)",
        ),
        // 22. Distinct sibling nested sub-structs
        (
            "22_disjoint_nested_substructs",
            "let mut r = Rect { top_left: Point { x: 1, y: 2 }, bottom_right: Point { x: 3, y: 4 } }\n    swap_pts(r.top_left, r.bottom_right)",
        ),
        // 23. Same leaf name under distinct nested sub-structs
        (
            "23_disjoint_nested_same_leaf_name",
            "let mut r = Rect { top_left: Point { x: 1, y: 2 }, bottom_right: Point { x: 3, y: 4 } }\n    swap_i64(r.top_left.x, r.bottom_right.x)",
        ),
        // 24. Distinct constant array indices
        (
            "24_disjoint_const_array_idx",
            "let mut arr = [1, 2, 3]\n    swap_i64(arr[0], arr[1])",
        ),
        // 25. Distinct const-folded indices (IDX_A == 0, IDX_C == 1)
        (
            "25_disjoint_const_folded_idx",
            "let mut arr = [1, 2, 3]\n    swap_i64(arr[IDX_A], arr[IDX_C])",
        ),
        // 26. Same constant array index, distinct struct fields
        (
            "26_same_idx_disjoint_fields",
            "let mut pts = [Point { x: 1, y: 2 }, Point { x: 3, y: 4 }]\n    swap_i64(pts[0].x, pts[0].y)",
        ),
        // 27. Dynamic array indices, distinct struct fields (disjoint even if i == j!)
        (
            "27_dynamic_idx_disjoint_fields",
            "let mut pts = [Point { x: 1, y: 2 }, Point { x: 3, y: 4 }]\n    swap_i64(pts[i].x, pts[j].y)",
        ),
        // 28. 2D matrix distinct rows with dynamic inner columns
        (
            "28_2d_disjoint_rows_dynamic_col",
            "let mut grid = [[1, 2], [3, 4]]\n    swap_i64(grid[0][i], grid[1][j])",
        ),
        // 29. Distinct tuple elements
        (
            "29_disjoint_tuple_fields",
            "let mut pair = (10, 20)\n    swap_i64(pair.0, pair.1)",
        ),
        // 30. `mut self` on sub-struct vs disjoint sibling field
        (
            "30_mut_self_substruct_vs_sibling_field",
            "let mut r = Rect { top_left: Point { x: 1, y: 2 }, bottom_right: Point { x: 3, y: 4 } }\n    r.top_left.absorb(r.bottom_right.x)",
        ),
    ];

    for (name, body) in disjoint_cases {
        check_case(name, body, &[]);
    }
}

#[test]
fn second_class_reference_rules_block_all_storage_and_escape_paths() {
    let cases: &[(&str, &str)] = &[
        (
            "struct_field_view",
            r#"pub struct Bad { pub v: View<str> }"#,
        ),
        (
            "struct_field_nested_optional_mutref",
            r#"pub struct Bad { pub r: MutRef<i64>? }"#,
        ),
        ("enum_payload_ref", r#"pub enum Bad { Hold(Ref<i64>) }"#),
        (
            "fn_return_view",
            r#"fn bad(v: View<str>) -> View<str> { return v }"#,
        ),
        (
            "generic_struct_lit_view",
            r#"
pub struct Wrap<T> { pub item: T }
fn bad(v: View<str>) { let _w = Wrap { item: v } }
"#,
        ),
        (
            "escaping_return_lambda_capturing_mut_param",
            r#"fn bad(x: mut i64) -> fn() -> i64 { return || x + 1 }"#,
        ),
        (
            "escaping_struct_field_lambda_capturing_mut_param",
            r#"
pub struct Holder { pub f: fn() -> i64 }
fn bad(x: mut i64) { let _h = Holder { f: || x + 1 } }
"#,
        ),
    ];

    for (name, src) in cases {
        let source = SourceFile::new(format!("ref_escape/{name}.avo"), *src);
        let parsed = avocet_parser::parse(&source);
        assert!(parsed.diagnostics.is_empty(), "parse failed on {name}");
        let hir = avocet_hir::lower_and_check(&source, &parsed.program);
        assert!(
            hir.diagnostics.is_empty(),
            "HIR failed on {name}: {:?}",
            hir.diagnostics
        );
        let mir = avocet_mir::lower_and_check(&source, &hir.program);
        let report = mir.to_ai_json_report();
        assert_eq!(validate_v1_schema(&report.to_json_value().unwrap()), Ok(()));
        let codes: Vec<&str> = report.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(
            codes,
            vec!["E2043"],
            "case '{name}' expected exactly one E2043, got:\n{}",
            report.to_json_pretty().unwrap()
        );
    }
}
