use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_workspace_dir(label: &str) -> PathBuf {
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("avocet_w30_{label}_{pid}_{seq}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp workspace dir");
    dir
}

fn avocet_bin() -> &'static str {
    env!("CARGO_BIN_EXE_avocet")
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write test file");
}

#[test]
fn pkg_init_add_lock_tree_and_determinism() {
    let root = temp_workspace_dir("init_add_lock");
    let lib_dir = root.join("geom");
    let app_dir = root.join("demo");

    // 1. Initialize library and binary packages via `avocet pkg init`.
    let out_lib = Command::new(avocet_bin())
        .args(["pkg", "init"])
        .arg(&lib_dir)
        .args(["--name", "geom", "--lib"])
        .output()
        .expect("run avocet pkg init --lib");
    assert!(
        out_lib.status.success(),
        "pkg init --lib failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_lib.stdout),
        String::from_utf8_lossy(&out_lib.stderr)
    );
    assert!(lib_dir.join("Avocet.toml").is_file());
    assert!(lib_dir.join("src/lib.avo").is_file());

    let out_app = Command::new(avocet_bin())
        .args(["pkg", "init"])
        .arg(&app_dir)
        .args(["--name", "demo"])
        .output()
        .expect("run avocet pkg init");
    assert!(
        out_app.status.success(),
        "pkg init failed:\nstderr: {}",
        String::from_utf8_lossy(&out_app.stderr)
    );
    assert!(app_dir.join("Avocet.toml").is_file());
    assert!(app_dir.join("src/main.avo").is_file());

    // 2. Add local path dependency via `avocet pkg add`.
    let out_add = Command::new(avocet_bin())
        .args(["pkg", "add", "geom", "--path", "../geom", "--manifest-path"])
        .arg(app_dir.join("Avocet.toml"))
        .output()
        .expect("run avocet pkg add");
    assert!(
        out_add.status.success(),
        "pkg add failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_add.stdout),
        String::from_utf8_lossy(&out_add.stderr)
    );

    let lock_path = app_dir.join("Avocet.lock");
    assert!(lock_path.is_file(), "expected Avocet.lock to be generated");
    let lock_first = fs::read_to_string(&lock_path).expect("read Avocet.lock");
    assert!(lock_first.contains("lockfile_version = 1"));
    assert!(lock_first.contains("name = \"demo\""));
    assert!(lock_first.contains("name = \"geom\""));
    assert!(lock_first.contains("checksum = \"sha256:"));
    assert!(lock_first.contains("dependencies = [\"geom\"]"));

    // 3. Verify `avocet pkg lock --check` succeeds and re-locking is byte-identical.
    let out_check = Command::new(avocet_bin())
        .args(["pkg", "lock", "--check", "--manifest-path"])
        .arg(app_dir.join("Avocet.toml"))
        .output()
        .expect("run avocet pkg lock --check");
    assert!(
        out_check.status.success(),
        "pkg lock --check failed:\nstderr: {}",
        String::from_utf8_lossy(&out_check.stderr)
    );

    let out_relock = Command::new(avocet_bin())
        .args(["pkg", "lock", "--manifest-path"])
        .arg(app_dir.join("Avocet.toml"))
        .output()
        .expect("run avocet pkg lock");
    assert!(out_relock.status.success());
    let lock_second = fs::read_to_string(&lock_path).expect("read Avocet.lock again");
    assert_eq!(lock_first, lock_second, "Avocet.lock must be deterministic");

    // 4. Verify `avocet pkg tree` displays the dependency hierarchy.
    let out_tree = Command::new(avocet_bin())
        .args(["pkg", "tree", "--manifest-path"])
        .arg(app_dir.join("Avocet.toml"))
        .output()
        .expect("run avocet pkg tree");
    assert!(out_tree.status.success());
    let tree_stdout = String::from_utf8_lossy(&out_tree.stdout);
    assert!(
        tree_stdout.contains("demo v0.1.0") && tree_stdout.contains("geom v0.1.0"),
        "unexpected tree output:\n{tree_stdout}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn multi_package_workspace_test_build_and_release_e2e() {
    let root = temp_workspace_dir("multi_pkg_ws");

    write_file(
        &root.join("Avocet.toml"),
        r#"[workspace]
members = [
    "packages/math",
    "packages/stats",
    "packages/app",
]
default-member = "packages/app"
"#,
    );

    write_file(
        &root.join("packages/math/Avocet.toml"),
        r#"[package]
name = "math"
version = "0.1.0"
edition = "2026"
"#,
    );
    write_file(
        &root.join("packages/math/src/lib.avo"),
        r#"pub fn square(x: i64) -> i64 {
    return x * x
}

pub fn add_scaled(a: i64, b: i64, k: i64) -> i64
    requires k > 0
{
    return a + b * k
}

test "math square and scaled" {
    assert square(5) == 25
    assert add_scaled(10, 5, 4) == 30
}
"#,
    );

    write_file(
        &root.join("packages/stats/Avocet.toml"),
        r#"[package]
name = "stats"
version = "0.1.0"
edition = "2026"

[dependencies]
math = { path = "../math" }
"#,
    );
    write_file(
        &root.join("packages/stats/src/lib.avo"),
        r#"use math

pub fn sum_of_squares(a: i64, b: i64) -> i64 {
    return math.square(a) + math.square(b)
}

test "stats sum of squares" {
    assert sum_of_squares(3, 4) == 25
}
"#,
    );

    write_file(
        &root.join("packages/app/Avocet.toml"),
        r#"[package]
name = "app"
version = "0.1.0"
edition = "2026"

[dependencies]
math = { path = "../math" }
stats = { path = "../stats" }
"#,
    );
    write_file(
        &root.join("packages/app/src/main.avo"),
        r#"use math
use stats

pub fn compute() -> i64 {
    return stats.sum_of_squares(3, 4) + math.add_scaled(10, 5, 4)
}

pub fn main() {
    print(compute())
}

test "app transitive workspace call" {
    assert compute() == 55
}
"#,
    );

    // 1. `avocet check` across the entire multi-package workspace.
    let out_check = Command::new(avocet_bin())
        .arg("check")
        .current_dir(&root)
        .output()
        .expect("run avocet check in workspace");
    assert!(
        out_check.status.success(),
        "workspace check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_check.stdout),
        String::from_utf8_lossy(&out_check.stderr)
    );
    assert!(root.join("Avocet.lock").is_file());

    let docs = root.join("api");
    let result = Command::new(avocet_bin())
        .arg("doc")
        .arg("--output")
        .arg(&docs)
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let math_docs = fs::read_to_string(docs.join("math.html")).unwrap();
    assert!(math_docs.contains("requires k &gt; 0"));
    assert!(math_docs.contains("add_scaled(10, 5, 4)"));
    let llms = fs::read_to_string(docs.join("llms.txt")).unwrap();
    assert!(llms.contains("[stats](stats.html)"));
    assert!(llms.contains("requires k > 0"));

    // 2. `avocet test` runs inline tests across all 3 workspace packages in one JIT session.
    let out_test = Command::new(avocet_bin())
        .arg("test")
        .current_dir(&root)
        .output()
        .expect("run avocet test in workspace");
    let test_stdout = String::from_utf8_lossy(&out_test.stdout);
    assert!(
        out_test.status.success(),
        "workspace test failed:\nstdout: {test_stdout}\nstderr: {}",
        String::from_utf8_lossy(&out_test.stderr)
    );
    assert!(
        test_stdout.contains("3 passed; 0 failed"),
        "expected 3 workspace tests to pass:\n{test_stdout}"
    );
    assert!(test_stdout.contains("math::math square and scaled"));
    assert!(test_stdout.contains("stats::stats sum of squares"));
    assert!(test_stdout.contains("app::app transitive workspace call"));

    // 3. `avocet test --package app` filters to `app` while resolving `math` & `stats`.
    let out_test_pkg = Command::new(avocet_bin())
        .args(["test", "--package", "app"])
        .current_dir(&root)
        .output()
        .expect("run avocet test --package app");
    let test_pkg_stdout = String::from_utf8_lossy(&out_test_pkg.stdout);
    assert!(out_test_pkg.status.success());
    assert!(
        test_pkg_stdout.contains("1 passed; 0 failed"),
        "expected 1 test for --package app:\n{test_pkg_stdout}"
    );

    // 4. `avocet build` (Debug) compiles & links all 3 packages into a native executable.
    let out_build = Command::new(avocet_bin())
        .arg("build")
        .current_dir(&root)
        .output()
        .expect("run avocet build in workspace");
    let build_stdout = String::from_utf8_lossy(&out_build.stdout);
    assert!(
        out_build.status.success(),
        "workspace build failed:\nstdout: {build_stdout}\nstderr: {}",
        String::from_utf8_lossy(&out_build.stderr)
    );
    assert!(
        build_stdout.contains("3 package(s)"),
        "expected 3 package(s) in build report:\n{build_stdout}"
    );

    let exe_name = if cfg!(windows) { "app.exe" } else { "app" };
    let debug_bin = root.join("target/debug").join(exe_name);
    assert!(
        debug_bin.is_file(),
        "missing debug binary at {}",
        debug_bin.display()
    );
    let run_debug = Command::new(&debug_bin)
        .output()
        .expect("run built debug workspace binary");
    assert!(run_debug.status.success());
    assert_eq!(String::from_utf8_lossy(&run_debug.stdout).trim(), "55");

    // 5. `avocet build --release` verifies MLIR->LLVM release pass & produces working binary.
    let out_rel = Command::new(avocet_bin())
        .args(["build", "--release"])
        .current_dir(&root)
        .output()
        .expect("run avocet build --release in workspace");
    let rel_stdout = String::from_utf8_lossy(&out_rel.stdout);
    assert!(
        out_rel.status.success(),
        "workspace release build failed:\nstdout: {rel_stdout}\nstderr: {}",
        String::from_utf8_lossy(&out_rel.stderr)
    );
    assert!(rel_stdout.contains("[release]"));
    assert!(rel_stdout.contains("[MLIR->LLVM:"));

    let rel_bin = root.join("target/release").join(exe_name);
    assert!(
        rel_bin.is_file(),
        "missing release binary at {}",
        rel_bin.display()
    );
    let run_rel = Command::new(&rel_bin)
        .output()
        .expect("run built release workspace binary");
    assert!(run_rel.status.success());
    assert_eq!(String::from_utf8_lossy(&run_rel.stdout).trim(), "55");

    // 6. `avocet run` directly builds and runs the workspace default member.
    let out_run = Command::new(avocet_bin())
        .arg("run")
        .current_dir(&root)
        .output()
        .expect("run avocet run in workspace");
    assert!(
        out_run.status.success(),
        "workspace run failed:\nstderr: {}",
        String::from_utf8_lossy(&out_run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_run.stdout).trim(), "55");

    #[cfg(feature = "mlir")]
    {
        use object::{Object, ObjectSection};

        let kernel =
            "\npub fn scale(a: [f32]) -> [f32] {\n    return std.par.map(a, |x| x + x)\n}\n";
        for file in ["packages/math/src/lib.avo", "packages/app/src/main.avo"] {
            let path = root.join(file);
            let mut source = fs::read_to_string(&path).unwrap();
            source.push_str(kernel);
            write_file(&path, &source);
        }
        let fat = Command::new(avocet_bin())
            .args(["build", "--fat"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            fat.status.success(),
            "{}",
            String::from_utf8_lossy(&fat.stderr)
        );
        let bytes = fs::read(&debug_bin).unwrap();
        let binary = object::File::parse(bytes.as_slice()).unwrap();
        let data = [
            avocet_hal::ELF_SECTIONS[0],
            avocet_hal::MACHO_SECTIONS[0],
            avocet_hal::PE_SECTIONS[0],
        ]
        .iter()
        .find_map(|name| binary.section_by_name(name))
        .unwrap()
        .data()
        .unwrap();
        let end = data.iter().rposition(|&byte| byte != 0).unwrap() + 1;
        let manifest: serde_json::Value = serde_json::from_slice(&data[..end]).unwrap();
        let modules = manifest["modules"].as_array().unwrap();
        assert_eq!(modules.len(), 2);
        assert_eq!(
            modules[0]["kernels"][0]["name"],
            modules[1]["kernels"][0]["name"]
        );
        assert_ne!(modules[0]["ptx"]["offset"], modules[1]["ptx"]["offset"]);
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn git_dependency_resolution_lock_test_and_build_e2e() {
    let root = temp_workspace_dir("git_dep");
    let repo_dir = root.join("greeter_repo");
    let consumer_dir = root.join("consumer");

    // 1. Create a local Git repository with a tagged commit `v0.1.0`.
    write_file(
        &repo_dir.join("Avocet.toml"),
        r#"[package]
name = "greeter"
version = "0.1.0"
edition = "2026"
"#,
    );
    write_file(
        &repo_dir.join("src/lib.avo"),
        r#"pub fn magic_bonus(x: i64) -> i64 {
    return x * 10 + 7
}
"#,
    );

    let run_git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo_dir)
            .output()
            .expect("invoke git");
        assert!(
            out.status.success(),
            "git {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    run_git(&["init", "--quiet"]);
    run_git(&["config", "user.email", "ci@avocet.dev"]);
    run_git(&["config", "user.name", "Avocet CI"]);
    run_git(&["add", "."]);
    run_git(&["commit", "--quiet", "-m", "Initial greeter v0.1.0"]);
    run_git(&["tag", "v0.1.0"]);
    let expected_rev = run_git(&["rev-parse", "HEAD"]);
    assert_eq!(expected_rev.len(), 40);

    // 2. Create consumer package referencing the local Git repo by tag.
    let repo_url = repo_dir.to_string_lossy().replace('\\', "/");
    write_file(
        &consumer_dir.join("Avocet.toml"),
        &format!(
            r#"[package]
name = "consumer"
version = "0.1.0"
edition = "2026"

[dependencies]
greeter = {{ git = "{repo_url}", tag = "v0.1.0" }}
"#
        ),
    );
    write_file(
        &consumer_dir.join("src/main.avo"),
        r#"use greeter

pub fn main() {
    print(greeter.magic_bonus(4))
}

test "uses git dependency" {
    assert greeter.magic_bonus(4) == 47
}
"#,
    );

    // 3. Resolve & lock via `avocet pkg lock`.
    let out_lock = Command::new(avocet_bin())
        .args(["pkg", "lock"])
        .current_dir(&consumer_dir)
        .output()
        .expect("run avocet pkg lock on git dep");
    assert!(
        out_lock.status.success(),
        "pkg lock failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_lock.stdout),
        String::from_utf8_lossy(&out_lock.stderr)
    );

    let lock_text = fs::read_to_string(consumer_dir.join("Avocet.lock")).expect("read lockfile");
    assert!(
        lock_text.contains(&format!("rev = \"{expected_rev}\"")),
        "expected pinned git rev {expected_rev} in Avocet.lock:\n{lock_text}"
    );
    assert!(lock_text.contains("#v0.1.0"));
    assert!(lock_text.contains("checksum = \"sha256:"));

    // 4. `avocet test` runs consumer's test calling the Git dependency.
    let out_test = Command::new(avocet_bin())
        .arg("test")
        .current_dir(&consumer_dir)
        .output()
        .expect("run avocet test with git dep");
    let test_stdout = String::from_utf8_lossy(&out_test.stdout);
    assert!(
        out_test.status.success(),
        "test with git dep failed:\nstdout: {test_stdout}\nstderr: {}",
        String::from_utf8_lossy(&out_test.stderr)
    );
    assert!(test_stdout.contains("1 passed; 0 failed"));

    // 5. `avocet build` compiles & links consumer + Git dependency into a native binary.
    let out_build = Command::new(avocet_bin())
        .arg("build")
        .current_dir(&consumer_dir)
        .output()
        .expect("run avocet build with git dep");
    assert!(
        out_build.status.success(),
        "build with git dep failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_build.stdout),
        String::from_utf8_lossy(&out_build.stderr)
    );

    let exe_name = if cfg!(windows) {
        "consumer.exe"
    } else {
        "consumer"
    };
    let bin = consumer_dir.join("target/debug").join(exe_name);
    let run_out = Command::new(&bin)
        .output()
        .expect("run consumer binary with git dep");
    assert!(run_out.status.success());
    assert_eq!(String::from_utf8_lossy(&run_out.stdout).trim(), "47");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn dependency_cycle_detection_reports_clean_error() {
    let root = temp_workspace_dir("cycle");
    write_file(
        &root.join("alpha/Avocet.toml"),
        r#"[package]
name = "alpha"
version = "0.1.0"
edition = "2026"

[dependencies]
beta = { path = "../beta" }
"#,
    );
    write_file(
        &root.join("alpha/src/lib.avo"),
        "pub fn a() -> i64 { return 1 }\n",
    );

    write_file(
        &root.join("beta/Avocet.toml"),
        r#"[package]
name = "beta"
version = "0.1.0"
edition = "2026"

[dependencies]
alpha = { path = "../alpha" }
"#,
    );
    write_file(
        &root.join("beta/src/lib.avo"),
        "pub fn b() -> i64 { return 2 }\n",
    );

    let out = Command::new(avocet_bin())
        .args(["pkg", "lock", "--manifest-path"])
        .arg(root.join("alpha/Avocet.toml"))
        .output()
        .expect("run avocet pkg lock on cyclic deps");
    assert!(!out.status.success(), "expected cycle error");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("dependency cycle detected"),
        "expected cycle diagnostic in stderr, got:\n{stderr}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn package_submodule_exports_resolve_and_link_in_each_native_profile() {
    let root = temp_workspace_dir("submodule_exports");
    let app = root.join("app");
    let main = app.join("src/main.avo");
    let lib_manifest = root.join("pricing/Avocet.toml");
    let lib_config = "[package]\nname = \"pricing\"\nentry = \"code/entry.avo\"\n";
    write_file(
        &lib_manifest,
        &format!("{lib_config}exports = [\n    \"compute.rates\",\n    \"compute_rates\",\n]\n"),
    );
    write_file(
        &root.join("pricing/code/entry.avo"),
        "pub fn base() -> i64 {\n    return 1\n}\n",
    );
    write_file(
        &root.join("pricing/code/compute/rates.avo"),
        "use detail.helper\n\npub fn quote() -> i64 {\n    return helper.value()\n}\n\nfn private() -> i64 {\n    return 0\n}\n",
    );
    write_file(
        &root.join("pricing/code/detail/helper.avo"),
        "use seed\n\npub fn value() -> i64 {\n    return seed.value()\n}\n",
    );
    write_file(
        &root.join("pricing/code/seed.avo"),
        "pub fn value() -> i64 {\n    return 40\n}\n",
    );
    write_file(
        &root.join("pricing/code/compute_rates.avo"),
        "pub fn quote() -> i64 {\n    return 1\n}\n",
    );
    write_file(
        &app.join("Avocet.toml"),
        "[package]\nname = \"app\"\n\n[dependencies]\npricing = { path = \"../pricing\" }\n",
    );
    write_file(
        &app.join("src/pricing/compute/rates.avo"),
        "pub fn quote() -> i64 {\n    return 0\n}\n",
    );
    write_file(
        &app.join("src/own.avo"),
        "pub fn extra() -> i64 {\n    return 1\n}\n",
    );
    write_file(
        &main,
        "use pricing.compute.rates\nuse pricing.compute_rates\nuse own\n\nfn total() -> i64 {\n    return rates.quote() + compute_rates.quote() + own.extra()\n}\n\npub fn main() {\n    print(total())\n}\n\ntest \"total\" {\n    assert total() == 42\n}\n",
    );
    let invoke = |args: &[&str]| {
        Command::new(avocet_bin())
            .args(args)
            .current_dir(&app)
            .output()
            .unwrap()
    };
    for args in [&["check"][..], &["test"], &["run"]] {
        let result = invoke(args);
        assert!(result.status.success(), "{args:?}: {result:?}");
        if args == ["run"] {
            assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "42");
        }
    }
    for (profile, args) in [
        ("debug", &["build"][..]),
        ("release", &["build", "--release"]),
    ] {
        let build = invoke(args);
        assert!(build.status.success(), "{build:?}");
        let binary = format!("app{}", std::env::consts::EXE_SUFFIX);
        let result = Command::new(app.join("target").join(profile).join(binary))
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "42");
    }
    let docs = invoke(&["doc", "--output", "api"]);
    assert!(docs.status.success(), "{docs:?}");
    let api = app.join("api");
    let nested = fs::read_to_string(api.join("pricing_compute_rates.html")).unwrap();
    let flat = fs::read_to_string(api.join("pricing_compute_rates_2.html")).unwrap();
    assert!(nested.contains("pricing.compute.rates.quote"));
    assert!(!nested.contains("pricing.compute.rates.private"));
    assert!(flat.contains("pricing.compute_rates.quote"));

    let mut mcp = avocet_mcp::McpServer::new();
    mcp.load_workspace_dir(&app).unwrap();
    let result = mcp
        .tool_run_tests(serde_json::json!({
            "target_files": ["src/main.avo"]
        }))
        .unwrap();
    assert_eq!(result["summary"]["passed"], 1, "{result}");

    for (import, body, expected) in [
        ("pricing.compute.rates", "print(rates.private())", "E4011"),
        (
            "pricing.detail.helper",
            "print(helper.value())",
            "is private",
        ),
        ("pricing.compute.missing", "", "does not exist"),
    ] {
        write_file(
            &main,
            &format!("use {import}\n\npub fn main() {{\n    {body}\n}}\n"),
        );
        let result = invoke(&["check"]);
        let diagnostics = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            !result.status.success() && diagnostics.contains(expected),
            "{diagnostics}"
        );
    }

    write_file(&lib_manifest, lib_config);
    write_file(
        &main,
        "use pricing.compute.rates\n\npub fn main() {\n    print(rates.quote())\n}\n",
    );
    let result = invoke(&["check"]);
    let diagnostics = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        !result.status.success() && diagnostics.contains("is private"),
        "{diagnostics}"
    );
    let result = mcp
        .tool_check(serde_json::json!({
            "files": [{ "path": "src/main.avo", "content": fs::read_to_string(&main).unwrap() }]
        }))
        .unwrap();
    assert!(
        result["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diag| diag["message"].as_str().unwrap().contains("is private")),
        "{result}"
    );
    fs::remove_dir_all(root).unwrap();
}
