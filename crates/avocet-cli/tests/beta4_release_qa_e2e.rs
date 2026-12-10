//! Week 60 (`v0.1.0-beta.4`) Release 7 gate: release artifacts and the headline programs of the
//! release through the shipped `avocet` binary.
//!
//! The Release 7 gates in `docs/milestone.md` are covered by the remediation suites, which the
//! release workflow runs next to this file:
//!
//! - check/test parity and the strict allocation audit over `tests/ui/pass`: `remediation_r1_e2e`
//! - memory reclamation probes: `remediation_r2_e2e` (peak memory and ASAN/LSAN/TSAN run in CI)
//! - MVS regression on JIT, Debug and `--release`: `mvs_value_semantics_e2e`
//! - structured concurrency: `remediation_r4_e2e`
//! - LLVM Release path and fallback: `release_build_e2e`
//! - map and closure values with callbacks: `week59_values_e2e`
//!
//! This suite checks that the release artifacts agree with each other and that the recipes for
//! `task.scope`, maps and function values give the same output under the strict JIT, the Debug
//! executable and the `--release` executable.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-cli")
        .to_path_buf()
}

fn avocet() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_avocet"));
    command.current_dir(workspace_root());
    command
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

fn front_matter(text: &str) -> BTreeMap<String, String> {
    text.split("---")
        .nth(1)
        .expect("spec front matter")
        .lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

#[test]
fn release7_artifacts_are_synced() {
    let root = workspace_root();
    let version = env!("CARGO_PKG_VERSION");
    let tag = format!("v{version}");

    let cli = avocet().arg("--version").output().unwrap();
    assert_success(&cli, "avocet --version");
    assert!(String::from_utf8_lossy(&cli.stdout).contains(version));

    let en = front_matter(&fs::read_to_string(root.join("docs/spec/avocet-spec.md")).unwrap());
    let ko = front_matter(&fs::read_to_string(root.join("docs/spec/avocet-spec.ko.md")).unwrap());
    assert_eq!(
        Some(en["spec_version"].as_str()),
        ko["spec_version"].strip_suffix("-ko"),
        "the Korean spec must track the English spec version"
    );
    assert_eq!(en["phase4a_release"], tag);
    assert_eq!(ko["phase4a_release"], tag);

    let report_rel = format!("docs/reports/phase4a-{tag}.md");
    let report = fs::read_to_string(root.join(&report_rel)).expect("Phase 4A report");
    assert!(report.contains(&tag));
    assert!(
        report.contains(&format!("**Language spec**: `v{}`", en["spec_version"])),
        "{report_rel} must name the shipped language spec"
    );
    assert!(report.contains("beta4_release_qa_e2e"));

    for (doc, needle) in [
        ("README.md", report_rel.as_str()),
        ("tools/package-release.py", report_rel.as_str()),
        (".github/workflows/release.yml", report_rel.as_str()),
        (".github/workflows/release.yml", "beta4_release_qa_e2e"),
        ("docs/installation-guide.md", tag.as_str()),
        ("CHANGELOG.md", &format!("## [{version}]")),
    ] {
        assert!(
            fs::read_to_string(root.join(doc)).unwrap().contains(needle),
            "{doc} must mention {needle}"
        );
    }
}

#[test]
fn release7_recipes_match_across_jit_debug_and_release() {
    let dir = std::env::temp_dir().join(format!("avocet_beta4_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let binary = dir.join(format!("recipe{}", std::env::consts::EXE_SUFFIX));
    for (recipe, expected) in [
        ("docs/examples/recipes/task-scope.avo", "42"),
        ("docs/examples/recipes/map-lookup.avo", "9"),
        ("docs/examples/recipes/function-values.avo", "42"),
    ] {
        let tested = avocet()
            .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
            .args(["test", recipe])
            .output()
            .unwrap();
        assert_success(&tested, &format!("avocet test {recipe}"));

        let run = avocet()
            .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
            .args(["run", recipe])
            .output()
            .unwrap();
        assert_success(&run, &format!("avocet run {recipe}"));
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), expected);

        for profile in [&[][..], &["--release"][..]] {
            let built = avocet()
                .arg("build")
                .args(profile)
                .arg(recipe)
                .arg("-o")
                .arg(&binary)
                .output()
                .unwrap();
            assert_success(&built, &format!("avocet build {profile:?} {recipe}"));
            let native = Command::new(&binary).output().unwrap();
            assert_success(&native, recipe);
            assert_eq!(
                String::from_utf8_lossy(&native.stdout).trim(),
                expected,
                "{recipe} {profile:?}"
            );
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
