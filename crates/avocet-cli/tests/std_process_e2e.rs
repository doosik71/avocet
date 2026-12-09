//! `std.env`, `std.io` and `std.process` in native executables: command-line arguments,
//! standard error and exit status, as a command-line tool written in Avocet uses them.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

const PROGRAM: &str = r#"use std.env
use std.io
use std.process

fn fail(msg: str) -> i64 {
    io.eprintln("오류: {msg}")
    process.exit(3)
}

pub fn main() -> i32 {
    let argv = env.args()
    if argv.len() < 2 {
        let code = fail("입력 파일이 필요합니다")
    }
    let mut i = 1
    while i < argv.len() {
        print("[{argv[i]}]")
        i += 1
    }
    io.eprint("처리 ")
    io.eprintln("완료")
    if argv[1] == "--exit-early" {
        process.exit(7)
    }
    return 0
}
"#;

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("avocet std process {}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn arguments_stderr_and_exit_status_reach_the_process() {
    let avocet = env!("CARGO_BIN_EXE_avocet");
    let dir = temp_dir();
    let source = dir.join("도구.avo");
    fs::write(&source, PROGRAM).unwrap();
    let exe = dir.join(format!("도구{}", std::env::consts::EXE_SUFFIX));
    let build = Command::new(avocet)
        .arg("build")
        .arg(&source)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    // Each argument arrives whole, spaces and Korean included; diagnostics go to stderr.
    let run = Command::new(&exe)
        .args(["한글 입력.rs", "다른 출력.avo"])
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"),
        "[한글 입력.rs]\n[다른 출력.avo]\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stderr).replace("\r\n", "\n"),
        "처리 완료\n"
    );

    // `process.exit` in a function that never returns: stdout stays empty.
    let fail = Command::new(&exe).output().unwrap();
    assert_eq!(fail.status.code(), Some(3));
    assert!(fail.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&fail.stderr).replace("\r\n", "\n"),
        "오류: 입력 파일이 필요합니다\n"
    );

    // Output printed before `process.exit` is flushed.
    let early = Command::new(&exe).arg("--exit-early").output().unwrap();
    assert_eq!(early.status.code(), Some(7));
    assert_eq!(
        String::from_utf8_lossy(&early.stdout).replace("\r\n", "\n"),
        "[--exit-early]\n"
    );

    // `avocet run FILE -- ARGS` forwards the arguments and the exit status.
    let via_run = Command::new(avocet)
        .arg("run")
        .arg(&source)
        .args(["--", "a b"])
        .output()
        .unwrap();
    assert_eq!(via_run.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&via_run.stdout).contains("[a b]"));

    let _ = fs::remove_dir_all(&dir);
}
