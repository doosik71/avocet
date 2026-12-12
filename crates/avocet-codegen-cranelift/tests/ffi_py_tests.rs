//! Week 43 — Python FFI (`use py "module"`) executed in-process through the CPython C-API by the
//! Cranelift JIT and AOT backends, plus PEP 3118 zero-copy buffers.
//!
//! Exit criterion (docs/milestone.md): the `normalize_with_python` NumPy zero-copy example and
//! `py:` symbol lookups pass. Tests that need an interpreter run when one is discoverable
//! (`AVOCET_PYTHON` / `AVOCET_PYTHON_LIB`, else `python3` / `python` on `PATH`) and skip
//! otherwise; the NumPy tests additionally need NumPy installed in that interpreter.

#![allow(unsafe_code)]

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

fn include_dir() -> PathBuf {
    workspace_root().join("tests/ui/include")
}

fn lower(rel: &str) -> (SourceFile, MirProgram) {
    let content = fs::read_to_string(workspace_root().join(rel)).unwrap();
    let source = SourceFile::new(rel, content);
    let parsed = avocet_parser::parse(&source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let hir =
        avocet_hir::lower_and_check_with_c_includes(&source, &parsed.program, &[include_dir()]);
    assert!(hir.diagnostics.is_empty(), "HIR: {:?}", hir.diagnostics);
    let mir = avocet_mir::lower_and_check(&source, &hir.program);
    assert!(mir.diagnostics.is_empty(), "MIR: {:?}", mir.diagnostics);
    (source, mir.program)
}

fn python_available() -> bool {
    if avocet_rt::avocet_py_available() {
        return true;
    }
    eprintln!("skipping: no CPython runtime found (set AVOCET_PYTHON)");
    false
}

fn numpy_available() -> bool {
    if !python_available() {
        return false;
    }
    let mut stubs = avocet_ffi::PyStubSet::new(Vec::new());
    if stubs.file("numpy").is_none() {
        eprintln!("skipping: NumPy is not installed in the host interpreter");
        return false;
    }
    true
}

#[test]
fn jit_calls_python_with_stub_typing_exceptions_and_buffers() {
    let (source, mir) = lower("tests/ui/pass/jit_ffi_python.avo");
    let imports: Vec<_> = mir
        .imports
        .iter()
        .filter_map(|u| u.foreign.as_ref())
        .collect();
    assert!(
        imports[0]
            .resolved_path
            .as_deref()
            .is_some_and(|p| p.ends_with("tests/ui/include/math.pyi")),
        "{:?}",
        imports[0].resolved_path
    );
    // Python modules never contribute native libraries.
    assert!(FfiLinkOptions::default().libraries_for(&mir).is_empty());
    if !python_available() {
        return;
    }
    let report = run_tests_with_ffi(&source, &mir, None, &FfiLinkOptions::default()).unwrap();
    assert!(report.all_passed(), "{}", report.format_human());
    assert_eq!(report.passed_count(), 5);
}

#[test]
fn numpy_normalize_runs_zero_copy_in_jit_and_native_binary() {
    if !numpy_available() {
        return;
    }
    let (source, mir) = lower("docs/examples/ffi/numpy_normalize.avo");
    let numpy = mir.imports[0].foreign.as_ref().unwrap();
    assert!(
        numpy
            .resolved_path
            .as_deref()
            .is_some_and(|p| p.ends_with("numpy/__init__.pyi")),
        "NumPy's own stubs type the calls: {:?}",
        numpy.resolved_path
    );

    // 1. Cranelift JIT (`avocet test`).
    let report = run_tests_with_ffi(&source, &mir, None, &FfiLinkOptions::default()).unwrap();
    assert!(report.all_passed(), "{}", report.format_human());
    assert_eq!(report.passed_count(), 2);

    // 2. AOT (`avocet build` / `run`): libpython is loaded at run time, not linked.
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let exe = std::env::temp_dir().join(format!("avocet_numpy_{}{ext}", std::process::id()));
    build_executable(
        &mir,
        &BuildOptions {
            output_path: exe.clone(),
            emit_object_only: false,
            target_triple: None,
            ffi: FfiLinkOptions::default(),
        },
    )
    .expect("numpy example must build without linking Python");
    let out = Command::new(&exe).output().expect("binary must run");
    let _ = fs::remove_file(&exe);
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    assert!(out.status.success(), "{:?}\n{stdout}", out.status);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines[0].starts_with("python 3."), "{stdout}");
    assert_eq!(&lines[1..], ["z[0] = -1.5", "z[7] = 2"]);
}

/// The NumPy array built from `py.as_buffer` points at the Avocet list's own slot array.
#[test]
fn numpy_reads_the_avocet_list_memory_in_place() {
    if !numpy_available() {
        return;
    }
    let _scope = avocet_rt::JitAllocScope::enter();
    let s = |v: &str| unsafe { avocet_rt::avocet_str_new(v.as_ptr(), v.len()) };
    let ok = |r: *mut u8| unsafe {
        let slots = r as *const i64;
        assert_eq!(*slots, 0, "python call failed");
        *slots.add(1)
    };
    unsafe {
        let list = avocet_rt::avocet_list_new(4);
        for v in [1.0f64, 2.0, 3.0, 4.0] {
            avocet_rt::avocet_list_push(list, v.to_bits() as i64);
        }
        let data = *(list.add(16) as *const usize);
        let view = ok(avocet_rt::avocet_py_as_buffer(list, avocet_rt::PY_KIND_F64));
        let arg = avocet_rt::avocet_py_arg(view, avocet_rt::PY_KIND_OBJECT);
        let arr = ok(avocet_rt::avocet_py_call(
            s("numpy"),
            s("asarray"),
            &arg,
            1,
            avocet_rt::PY_KIND_OBJECT,
        ));
        let ctypes = ok(avocet_rt::avocet_py_getattr(arr as _, s("ctypes")));
        let addr = ok(avocet_rt::avocet_py_getattr(ctypes as _, s("data")));
        let addr = ok(avocet_rt::avocet_py_convert(
            addr as _,
            avocet_rt::PY_KIND_I64,
        ));
        assert_eq!(addr as usize, data, "NumPy must not copy the Avocet buffer");
        assert_eq!(
            avocet_rt::avocet_pin_depth(list),
            1,
            "pinned while NumPy holds it"
        );
        avocet_rt::avocet_list_drop(list);
    }
}

#[test]
fn numpy_py_symbol_lookup_projects_real_stubs() {
    if !numpy_available() {
        return;
    }
    let mut stubs = avocet_ffi::PyStubSet::new(Vec::new());
    let Some(avocet_ffi::PySymbolInfo::Function {
        contextual_return,
        stub_signatures,
        ..
    }) = avocet_ffi::describe_py_symbol(&mut stubs, "numpy", Some("mean"), "np")
    else {
        panic!("numpy.mean must resolve through the re-exports in numpy/__init__.pyi");
    };
    assert!(contextual_return, "overloaded returns stay dynamic");
    assert!(stub_signatures.len() > 1);
    assert!(matches!(
        avocet_ffi::describe_py_symbol(&mut stubs, "numpy", Some("linalg.norm"), "np"),
        Some(avocet_ffi::PySymbolInfo::Function { .. })
    ));
}

#[test]
fn python_stub_projection_errors() {
    let src = r#"
use py "math" as math

pub fn bad(xs: [f64]) -> Result<f64, PyError> {
    let a: f64 = math.no_such_function(1.0)?
    let b: f64 = math.sqrt()?
    let c: f64 = math.sqrt("x")?
    let m = {"k": 1}
    let d: f64 = math.fsum(m)?
    let e = py.as_buffer(["a"])?
    let f = math.tau?
    return Ok(a + b + c + d)
}
"#;
    let source = SourceFile::new("tests/ui/include/py_projection_errors.avo", src);
    let parsed = avocet_parser::parse(&source);
    let hir =
        avocet_hir::lower_and_check_with_c_includes(&source, &parsed.program, &[include_dir()]);
    let msgs: Vec<String> = hir
        .diagnostics
        .iter()
        .map(|d| format!("{}: {}", d.code.as_str(), d.message))
        .collect();
    let has = |code: &str, text: &str| msgs.iter().any(|m| m.starts_with(code) && m.contains(text));
    assert!(
        has(
            "E4002",
            "Undefined Python function 'no_such_function' in module 'math'"
        ),
        "{msgs:?}"
    );
    assert!(
        has(
            "E4003",
            "'math.sqrt' takes 1 positional argument(s), found 0"
        ),
        "{msgs:?}"
    );
    assert!(
        has(
            "E4001",
            "Argument 1 to Python function 'math.sqrt' expects 'f64', found 'str'"
        ),
        "{msgs:?}"
    );
    assert!(has("E4001", "cannot be passed to Python"), "{msgs:?}");
    assert!(
        has("E4001", "'py.as_buffer' shares numeric lists"),
        "{msgs:?}"
    );
    assert!(
        has("E4002", "Undefined Python attribute 'tau' in module 'math'"),
        "{msgs:?}"
    );
}
