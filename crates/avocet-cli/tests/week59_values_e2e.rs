use std::{fs, path::Path, process::Command};

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_avocet"))
}

fn verify_native(dir: &Path, source: &str, expected: &str, args: &[&str]) {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join("main.avo");
    fs::write(&path, source).unwrap();
    let tested = cli()
        .arg("test")
        .args(args)
        .arg(&path)
        .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
        .output()
        .unwrap();
    assert!(tested.status.success(), "{tested:?}");
    let binary = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    for profile in [&[][..], &["--release"][..]] {
        let built = cli()
            .arg("build")
            .args(args)
            .args(profile)
            .arg(&path)
            .arg("-o")
            .arg(&binary)
            .output()
            .unwrap();
        assert!(built.status.success(), "{built:?}");
        let run = Command::new(&binary).output().unwrap();
        assert!(run.status.success(), "{run:?}");
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), expected);
    }
}

#[test]
fn map_copy_and_escaping_callable_snapshots() {
    let dir = std::env::temp_dir().join(format!("avocet_week59_map_{}", std::process::id()));
    verify_native(
        &dir,
        r#"
fn maker(prefix: str) -> fn(i64) -> str {
    return |n: i64| "{prefix}{n}"
}
fn plus(n: i64) -> i64 { return n + 7 }
fn probe() -> str {
    let f = plus
    let callbacks = {1: maker("item")}
    let original = {"key": callbacks[1](f(35)), "duplicate": "old", "duplicate": "new"}
    let mut copy = original
    copy["key"] = "changed"
    copy["extra"] = "inserted"
    assert copy.len == 3
    assert original.len == 2
    assert original["duplicate"] == "new"
    assert copy["key"] == "changed"
    return original["key"]
}
pub fn main() { print(probe()) }
test "map and closure ownership" { assert probe() == "item42" }
"#,
        "item42",
        &[],
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escaping_closure_cannot_capture_a_mutable_binding() {
    let dir = std::env::temp_dir().join(format!("avocet_week59_mut_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("main.avo");
    fs::write(
        &source,
        "fn make() -> fn(i64) -> i64 {\n    let mut base = 1\n    return |n: i64| n + base\n}\n",
    )
    .unwrap();
    let output = cli().arg("check").arg(&source).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("capture immutable values"),
        "{output:?}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn native_c_callback_preserves_the_pinned_list_snapshot() {
    let compiler = if cfg!(windows) { "gcc" } else { "cc" };
    if !Command::new(compiler)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
    {
        assert!(
            std::env::var_os("AVOCET_TEST_REQUIRE_CALLBACK").is_none(),
            "missing C compiler"
        );
        return;
    }
    let dir = std::env::temp_dir().join(format!("avocet_week59_callback_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let header = "#include <stdint.h>\nint64_t week59_invoke(int64_t (*callback)(void *, int64_t), void *context, int64_t n);\n";
    fs::write(dir.join("callback.h"), header).unwrap();
    let library_source = dir.join("callback.c");
    fs::write(&library_source, format!("{header}\n#ifdef _WIN32\n__declspec(dllexport)\n#endif\nint64_t week59_invoke(int64_t (*callback)(void *, int64_t), void *context, int64_t n) {{ return callback(context, n); }}\n")).unwrap();
    let library = dir.join(if cfg!(windows) {
        "callback.dll"
    } else if cfg!(target_os = "macos") {
        "libcallback.dylib"
    } else {
        "libcallback.so"
    });
    let mut cc = Command::new(compiler);
    if cfg!(windows) {
        cc.arg("-shared").arg(format!(
            "-Wl,--out-implib,{}",
            dir.join("callback.lib").display()
        ));
    } else {
        cc.arg("-fPIC").arg(if cfg!(target_os = "macos") {
            "-dynamiclib"
        } else {
            "-shared"
        });
    }
    // The runtime loader needs to find the fixture when launching the linked executable.
    if cfg!(unix) && !cfg!(target_os = "macos") {
        cc.arg(format!("-Wl,-soname,{}", library.display()));
    } else if cfg!(target_os = "macos") {
        cc.arg(format!("-Wl,-install_name,{}", library.display()));
    }
    let built = cc
        .arg(library_source)
        .arg("-o")
        .arg(library)
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");
    verify_native(
        &dir,
        r#"
use c "callback.h" as cb
fn probe() -> i64 {
    let original = [5, 7]
    let bump = |n: i64| {
        let mut copy = original
        copy[0] = n
        copy[0] + copy[1]
    }
    let result = ffi { cb.week59_invoke(bump, 35) }
    assert original[0] == 5
    return result
}
pub fn main() { print(probe()) }
test "C reentry" { assert probe() == 42 }
"#,
        "42",
        &["-L", dir.to_str().unwrap()],
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn python_finalizes_native_handles_at_the_last_avocet_reference() {
    let dir = std::env::temp_dir().join(format!("avocet_week59_python_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let availability = dir.join("available.avo");
    fs::write(&availability, "pub fn main() { print(py.available()) }\n").unwrap();
    let probe = cli().arg("run").arg(&availability).output().unwrap();
    assert!(probe.status.success(), "{probe:?}");
    if String::from_utf8_lossy(&probe.stdout).trim() != "true" {
        assert!(
            std::env::var_os("AVOCET_TEST_REQUIRE_PYTHON").is_none(),
            "CPython was unavailable"
        );
        fs::remove_dir_all(dir).unwrap();
        return;
    }
    verify_native(
        &dir,
        r#"
fn drop_probe() -> Result<(), PyError> {
    let _ = py.eval("setattr(__import__('builtins'), '_avocet_finalized', False)")?
    let object = py.eval("type('Probe', (), dict(__del__=lambda self: setattr(__import__('builtins'), '_avocet_finalized', True)))()")?
    let alias = object
    let _ = alias.to_str()?
    return Ok(())
}
fn finalized() -> Result<bool, PyError> {
    drop_probe()?
    let flag = py.eval("__import__('builtins')._avocet_finalized")?
    return flag.to_bool()
}
pub fn main() { print(finalized() ?? false) }
test "finalizer before process exit" { assert (finalized() ?? false) }
"#,
        "true",
        &[],
    );
    fs::remove_dir_all(dir).unwrap();
}
