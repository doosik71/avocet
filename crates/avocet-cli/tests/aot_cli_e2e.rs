use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static CLI_SEQ: AtomicU64 = AtomicU64::new(1);

fn avocet_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_avocet"))
}

fn write_temp_avo(prefix: &str, content: &str) -> PathBuf {
    let seq = CLI_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let path = std::env::temp_dir().join(format!("{prefix}_{pid}_{seq}.avo"));
    fs::write(&path, content).expect("write temp .avo");
    path
}

#[test]
fn cli_build_and_run_produce_working_standalone_native_binary() {
    let avo = write_temp_avo(
        "avocet_cli_aot",
        r#"
pub fn fib(n: i64) -> i64 {
    if n <= 1 {
        return n
    }
    return fib(n - 1) + fib(n - 2)
}

pub fn main() {
    let v = fib(10)
    print("fib10={v}")
}
"#,
    );

    let seq = CLI_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let obj_ext = if cfg!(windows) { "obj" } else { "o" };
    let exe_ext = if cfg!(windows) { ".exe" } else { "" };
    let obj_out = std::env::temp_dir().join(format!("avocet_cli_out_{pid}_{seq}.{obj_ext}"));
    let exe_out = std::env::temp_dir().join(format!("avocet_cli_out_{pid}_{seq}{exe_ext}"));

    // 1. `avocet build --emit-obj`
    let build_obj = Command::new(avocet_bin())
        .args([
            "build",
            avo.to_str().unwrap(),
            "--emit-obj",
            "-o",
            obj_out.to_str().unwrap(),
        ])
        .output()
        .expect("run avocet build --emit-obj");
    assert!(
        build_obj.status.success(),
        "avocet build --emit-obj failed:\nstderr: {}",
        String::from_utf8_lossy(&build_obj.stderr)
    );
    assert!(obj_out.exists() && fs::metadata(&obj_out).unwrap().len() > 128);
    let _ = fs::remove_file(&obj_out);

    // 2. `avocet build -o <exe>` -> execute standalone binary directly
    let build_exe = Command::new(avocet_bin())
        .args([
            "build",
            avo.to_str().unwrap(),
            "-o",
            exe_out.to_str().unwrap(),
        ])
        .output()
        .expect("run avocet build");
    assert!(
        build_exe.status.success(),
        "avocet build failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build_exe.stdout),
        String::from_utf8_lossy(&build_exe.stderr)
    );
    assert!(exe_out.exists());

    let run_standalone = Command::new(&exe_out)
        .output()
        .expect("execute standalone binary");
    let _ = fs::remove_file(&exe_out);
    assert!(run_standalone.status.success());
    assert_eq!(
        String::from_utf8_lossy(&run_standalone.stdout).replace("\r\n", "\n"),
        "fib10=55\n"
    );

    // 3. `avocet run <file>` builds & runs directly
    let run_cli = Command::new(avocet_bin())
        .args(["run", avo.to_str().unwrap()])
        .output()
        .expect("run avocet run");
    let _ = fs::remove_file(&avo);
    assert!(
        run_cli.status.success(),
        "avocet run failed:\nstderr: {}",
        String::from_utf8_lossy(&run_cli.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_cli.stdout).replace("\r\n", "\n"),
        "fib10=55\n"
    );
}

#[test]
fn cli_build_emits_ai_json_on_static_error() {
    let broken = write_temp_avo(
        "avocet_cli_err",
        r#"
pub fn main() {
    let x: i64 = "not_an_int"
}
"#,
    );

    let out = Command::new(avocet_bin())
        .args([
            "build",
            broken.to_str().unwrap(),
            "--error-format",
            "ai-json",
        ])
        .output()
        .expect("run avocet build on broken file");
    let _ = fs::remove_file(&broken);

    assert_eq!(out.status.code(), Some(1));
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid AI-JSON stdout");
    assert_eq!(json["schema_version"], "1.0");
    assert_eq!(json["status"], "error");
    assert_eq!(json["diagnostics"][0]["code"], "E4001");
}
