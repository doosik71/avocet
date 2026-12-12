use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn avocet() -> Command {
    Command::new(env!("CARGO_BIN_EXE_avocet"))
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/wasm/week73_stdin.avo")
}

fn with_pipe(command: &mut Command, input: &[u8]) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn stdout(output: &Output) -> &str {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::str::from_utf8(&output.stdout).unwrap().trim_end()
}

#[test]
fn stdin_reads_a_pipe_in_jit_and_native_debug() {
    let source = fixture();
    let test = with_pipe(
        avocet()
            .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
            .arg("test")
            .arg(&source),
        b"jit\n\xff\n",
    );
    assert!(stdout(&test).contains("1 passed; 0 failed"));
    let debug = with_pipe(avocet().arg("run").arg(&source), b"\r\nlast");
    assert_eq!(
        stdout(&debug).lines().collect::<Vec<_>>(),
        ["line<>", "line<last>", "eof", "eof", "eof", "eof"]
    );
}

#[test]
fn release_reads_redirected_stdin_and_reports_invalid_utf8() {
    let dir = std::env::temp_dir().join(format!("avocet_week73_stdin_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let redirected = dir.join("input");
    let mut input = "한글\r\n\n".as_bytes().to_vec();
    input.extend(b"\xff\nlast\r");
    fs::write(&redirected, input).unwrap();
    let source = fixture();
    let release = avocet()
        .args(["run", "--release"])
        .arg(source)
        .stdin(File::open(redirected).unwrap())
        .output()
        .unwrap();
    assert_eq!(
        stdout(&release).lines().collect::<Vec<_>>(),
        [
            "line<한글>",
            "line<>",
            "invalid utf-8",
            "line<last\r>",
            "eof",
            "eof"
        ]
    );
    fs::remove_dir_all(dir).unwrap();
}
