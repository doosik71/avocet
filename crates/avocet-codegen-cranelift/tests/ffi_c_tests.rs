//! Week 42 — wrapper-free C FFI (`use c "header.h"`) executed natively by the Cranelift JIT
//! and AOT backends.
//!
//! Exit criterion (docs/milestone.md): the `use c "sqlite3.h"` example (version query + query
//! execution) builds and runs without wrappers. The SQLite tests run against the system
//! library when a `sqlite3.h` is available — the Windows SDK ships it as
//! `um/winsqlite/winsqlite3.h` (+ `winsqlite3.lib` / `winsqlite3.dll`); elsewhere set
//! `AVOCET_TEST_SQLITE_INCLUDE` (and optionally `AVOCET_TEST_SQLITE_LIB`, default `sqlite3`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use avocet_codegen_cranelift::{
    BuildOptions, FfiLinkOptions, build_executable, run_tests_with_ffi,
};
use avocet_diag::SourceFile;
use avocet_mir::MirProgram;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-codegen-cranelift")
        .to_path_buf()
}

fn lower(rel: &str, include: &Path) -> (SourceFile, MirProgram) {
    let content = fs::read_to_string(workspace_root().join(rel)).unwrap();
    let source = SourceFile::new(rel, content);
    let parsed = avocet_parser::parse(&source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let hir =
        avocet_hir::lower_and_check_with_c_includes(&source, &parsed.program, &[include.into()]);
    assert!(hir.diagnostics.is_empty(), "HIR: {:?}", hir.diagnostics);
    let mir = avocet_mir::lower_and_check(&source, &hir.program);
    assert!(mir.diagnostics.is_empty(), "MIR: {:?}", mir.diagnostics);
    (source, mir.program)
}

#[test]
fn jit_calls_c_runtime_functions_constants_and_struct_fields() {
    let include = workspace_root().join("tests/ui/include");
    let (source, mir) = lower("tests/ui/pass/jit_ffi_libc.avo", &include);

    // The HIR records exactly the called prototypes for codegen; C runtime headers link nothing.
    let foreign = mir.imports[0].foreign.as_ref().unwrap();
    let called: Vec<&str> = foreign.functions.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        called,
        ["abs", "free", "getenv", "localeconv", "malloc", "strlen"]
    );
    assert_eq!(foreign.link, None);
    assert!(FfiLinkOptions::default().libraries_for(&mir).is_empty());

    let report = run_tests_with_ffi(&source, &mir, None, &FfiLinkOptions::default()).unwrap();
    assert!(report.all_passed(), "{}", report.format_human());
    assert_eq!(report.passed_count(), 6);
}

/// Copies the system SQLite header as `sqlite3.h` into a temp include dir, returning the dir
/// and the library to link. `None` when no SQLite development header is available.
fn system_sqlite() -> Option<(PathBuf, String)> {
    let lib = std::env::var("AVOCET_TEST_SQLITE_LIB").ok();
    if let Ok(dir) = std::env::var("AVOCET_TEST_SQLITE_INCLUDE") {
        return Some((
            PathBuf::from(dir),
            lib.unwrap_or_else(|| "sqlite3".to_string()),
        ));
    }
    let sdk = Path::new(r"C:\Program Files (x86)\Windows Kits\10\Include");
    let mut versions: Vec<PathBuf> = fs::read_dir(sdk)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    versions.sort();
    let header = versions
        .into_iter()
        .rev()
        .map(|v| v.join("um").join("winsqlite").join("winsqlite3.h"))
        .find(|p| p.is_file())?;
    let dir = std::env::temp_dir().join(format!("avocet_sqlite_inc_{}", std::process::id()));
    fs::create_dir_all(&dir).ok()?;
    fs::copy(&header, dir.join("sqlite3.h")).ok()?;
    Some((dir, lib.unwrap_or_else(|| "winsqlite3".to_string())))
}

#[test]
fn sqlite_example_runs_in_jit_and_as_native_binary_without_wrappers() {
    let Some((include, lib)) = system_sqlite() else {
        eprintln!("skipping: no system sqlite3.h (set AVOCET_TEST_SQLITE_INCLUDE)");
        return;
    };
    let (source, mir) = lower("docs/examples/ffi/sqlite_query.avo", &include);
    let foreign = mir.imports[0].foreign.as_ref().unwrap();
    assert_eq!(
        foreign.link.as_deref(),
        Some("sqlite3"),
        "header-derived default"
    );
    let ffi = FfiLinkOptions {
        libs: Some(vec![lib]),
        lib_dirs: Vec::new(),
    };

    // 1. Cranelift JIT (`avocet test`): the library is loaded with `libloading`.
    let report = run_tests_with_ffi(&source, &mir, None, &ffi).unwrap();
    assert!(report.all_passed(), "{}", report.format_human());
    assert_eq!(report.passed_count(), 2);

    // 2. AOT (`avocet build` / `run`): linked against the native import library.
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let exe = std::env::temp_dir().join(format!("avocet_sqlite_{}{ext}", std::process::id()));
    build_executable(
        &mir,
        &BuildOptions {
            output_path: exe.clone(),
            emit_object_only: false,
            target_triple: None,
            ffi,
        },
    )
    .expect("sqlite example must link against the system library");
    let out = Command::new(&exe).output().expect("binary must run");
    let _ = fs::remove_file(&exe);
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    assert!(out.status.success(), "{:?}\n{stdout}", out.status);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines[0].starts_with("sqlite 3."), "{stdout}");
    assert_eq!(&lines[1..], ["total score = 100", "best player = grace"]);
}

#[test]
fn missing_native_library_is_a_clear_jit_error() {
    let include = workspace_root().join("tests/ui/include");
    let (source, mir) = lower("tests/ui/pass/jit_ffi_libc.avo", &include);
    let ffi = FfiLinkOptions {
        libs: Some(vec!["avocet_no_such_library_42".to_string()]),
        lib_dirs: Vec::new(),
    };
    let err = run_tests_with_ffi(&source, &mir, None, &ffi).unwrap_err();
    assert!(
        err.contains("cannot load native library 'avocet_no_such_library_42'"),
        "{err}"
    );
}

#[test]
fn header_projection_errors_for_constants_and_opaque_structs() {
    let include = workspace_root().join("tests/ui/include");
    let src = r#"
use c "sqlite3.h" as sqlite
use c "avocet_demo_libc.h" as c

pub fn opaque_field(db: ffi.Ptr<sqlite.sqlite3>) -> i64 {
    return db.handle
}

pub fn unknown_field(lc: ffi.Ptr<c.lconv>) -> i64 {
    return lc.currency
}

pub fn unknown_constant() -> i32 {
    return c.NOT_A_MACRO
}
"#;
    let source = SourceFile::new("tests/ui/include/projection_errors.avo", src);
    let parsed = avocet_parser::parse(&source);
    let hir = avocet_hir::lower_and_check_with_c_includes(&source, &parsed.program, &[include]);
    let msgs: Vec<String> = hir
        .diagnostics
        .iter()
        .map(|d| format!("{}: {}", d.code.as_str(), d.message))
        .collect();
    assert!(
        msgs.iter()
            .any(|m| m.starts_with("E4008")
                && m.contains("C type 'sqlite3' from 'sqlite3.h' is opaque")),
        "{msgs:?}"
    );
    assert!(
        msgs.iter().any(|m| m.starts_with("E4008")
            && m.contains("Unknown field 'currency' on C struct 'lconv'")),
        "{msgs:?}"
    );
    assert!(
        msgs.iter()
            .any(|m| m.starts_with("E4002") && m.contains("Undefined C constant 'NOT_A_MACRO'")),
        "{msgs:?}"
    );
}
