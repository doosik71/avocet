//! Week 49 `std.core` / `std.collections` / `std.arena` end-to-end suite.
//!
//! 1. The inline tests of the collection, string, formatting and arena UI files and of the
//!    new recipes pass on the Cranelift JIT (`avocet test`).
//! 2. The same APIs produce identical output from the Debug (Cranelift AOT) and `--release`
//!    native binaries.
//! 3. The arena graph benchmark (`tests/benchmarks/cpu/arena_graph.avo`) runs natively and
//!    reports the closed-form BFS checksum; its wall time is printed for the report.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Instant;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-cli")
        .to_path_buf()
}

fn avocet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_avocet"));
    cmd.current_dir(workspace_root());
    cmd
}

fn assert_success(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed ({:?})\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
}

#[test]
fn collection_string_and_arena_tests_pass_on_the_jit() {
    for (file, tests) in [
        ("tests/ui/pass/std_core_collections.avo", 7),
        ("tests/ui/pass/std_arena_graph.avo", 4),
        ("docs/examples/recipes/09-text-report.avo", 1),
        ("docs/examples/recipes/10-arena-cycle.avo", 2),
    ] {
        let out = avocet().args(["test", file]).output().unwrap();
        assert_success(&out, &format!("avocet test {file}"));
        let text = stdout(&out);
        assert!(
            text.contains(&format!("{tests} passed; 0 failed")),
            "{file}: {text}"
        );
    }
}

#[test]
fn text_report_recipe_matches_between_debug_and_release_binaries() {
    let expected = "\
skip dave
alice |  12|000c
carol |   7|0007
bob   |   7|0007
ALICE CAROL BOB
total=26 max=12
brown,fox,quick,the 3.142 2.5
len=2 stale=false reused=true gen=2
dangling=true
";
    let file = "docs/examples/recipes/09-text-report.avo";
    let debug = avocet().args(["run", file]).output().unwrap();
    assert_success(&debug, "avocet run (debug)");
    assert_eq!(stdout(&debug), expected);
    let release = avocet().args(["run", "--release", file]).output().unwrap();
    assert_success(&release, "avocet run --release");
    assert_eq!(stdout(&release), expected);

    let cycle = avocet()
        .args(["run", "docs/examples/recipes/10-arena-cycle.avo"])
        .output()
        .unwrap();
    assert_success(&cycle, "avocet run 10-arena-cycle.avo");
    assert_eq!(stdout(&cycle), "cycle sum=40\n");
}

#[test]
fn arena_graph_benchmark_reports_the_closed_form_checksum() {
    let file = "tests/benchmarks/cpu/arena_graph.avo";
    for release in [false, true] {
        let exe = std::env::temp_dir().join(format!(
            "avocet_w49_arena_graph_{}_{}{}",
            std::process::id(),
            u8::from(release),
            std::env::consts::EXE_SUFFIX
        ));
        let mut build = avocet();
        build.args(["build", file, "-o"]).arg(&exe);
        if release {
            build.arg("--release");
        }
        assert_success(&build.output().unwrap(), "avocet build arena_graph.avo");
        let mut times = Vec::new();
        let mut text = String::new();
        for _ in 0..3 {
            let t0 = Instant::now();
            let out = Command::new(&exe).output().unwrap();
            times.push(t0.elapsed().as_secs_f64() * 1e3);
            assert_success(&out, "arena_graph binary");
            text = stdout(&out);
        }
        assert_eq!(text, "vertices=14400 bfs_sum=1713600 ok=true\n");
        times.sort_by(f64::total_cmp);
        println!(
            "arena_graph ({}) 120x120 grid, 20 BFS rounds: median {:.1} ms",
            if release { "release" } else { "debug" },
            times[1]
        );
        let _ = std::fs::remove_file(&exe);
    }
}
