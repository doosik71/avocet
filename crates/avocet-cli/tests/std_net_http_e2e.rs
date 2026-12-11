use std::path::Path;
use std::process::{Command, Output};

const DASHBOARD: &str = "docs/examples/recipes/13-fetch-dashboard.avo";

fn avocet() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_avocet"));
    command.current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    command.env("AVOCET_STRICT_ALLOC_AUDIT", "1");
    command
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn test_program(path: &str, count: usize) {
    let output = avocet().args(["test", path]).output().unwrap();
    let text = output_text(&output);
    assert!(output.status.success(), "{path}: {text}");
    assert!(
        text.contains(&format!("{count} passed; 0 failed")),
        "{text}"
    );
}

#[test]
fn tcp_http2_and_cancellation_release_native_allocations() {
    test_program("tests/net/plain.avo", 6);
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn tls_verifies_peer_identity_and_https_negotiates_http2() {
    test_program("tests/net/tls.avo", 2);
}

#[test]
fn dashboard_fetches_two_http11_endpoints_in_parallel() {
    test_program(DASHBOARD, 1);
    for profile in [None, Some("--release")] {
        let output = avocet()
            .arg("run")
            .args(profile)
            .arg(DASHBOARD)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", output_text(&output));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "/profile /alerts"
        );
    }
}

#[test]
fn wasip2_reports_networking_as_unavailable() {
    let output = avocet()
        .args(["build", "--target", "wasm32-wasip2", DASHBOARD])
        .output()
        .unwrap();
    let text = output_text(&output);
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("std.http.accept"), "{text}");
    assert!(text.contains("not available on wasm32-wasip2"), "{text}");
}
