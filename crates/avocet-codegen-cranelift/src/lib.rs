//! Avocet Cranelift JIT debug backend with native `mut` pointer passing and runtime contract
//! (`requires` / `old(...)` / `ensures`) and inline `test` execution.

mod aot;
mod incremental;
mod jit;
mod linker;
mod runtime;

pub use aot::{AotObjectArtifact, ObjectOptions};
pub use incremental::{IncrementalBuildReport, IncrementalProject};
pub use jit::NativeExport;
pub use jit::jit_ffi::FfiLinkOptions;
pub use jit::jit_project::{memory_coverage_diagnostics, native_codegen_diagnostics};
pub use linker::{BuildOptions, BuildReport, build_host_object};

use std::fmt::Write;

use avocet_diag::{AiJsonReport, Diagnostic, SourceFile};
use avocet_mir::MirProgram;
use serde::{Deserialize, Serialize};

/// Execution outcome of a single inline `test "..." { ... }` block.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestOutcome {
    pub name: String,
    pub passed: bool,
    pub duration_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<Diagnostic>,
}

/// Aggregated result of JIT compiling and running inline tests.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestRunReport {
    pub outcomes: Vec<TestOutcome>,
    pub compile_ms: f64,
    pub total_ms: f64,
}

impl TestRunReport {
    pub fn passed_count(&self) -> usize {
        self.outcomes.iter().filter(|o| o.passed).count()
    }

    pub fn failed_count(&self) -> usize {
        self.outcomes.iter().filter(|o| !o.passed).count()
    }

    pub fn all_passed(&self) -> bool {
        self.failed_count() == 0
    }

    /// Converts all runtime contract/assertion failures into an RFC-0002 AI-JSON v1.0 report.
    pub fn to_ai_json_report(&self) -> AiJsonReport {
        let diagnostics = self
            .outcomes
            .iter()
            .filter_map(|o| o.diagnostic.clone())
            .collect();
        AiJsonReport::from_diagnostics(diagnostics)
    }

    /// Formats the test execution summary for terminal display.
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        for o in &self.outcomes {
            let status = if o.passed { "ok" } else { "FAILED" };
            let _ = writeln!(
                out,
                "test \"{}\" ... {status} ({:.2} ms)",
                o.name, o.duration_ms
            );
        }
        let failures: Vec<Diagnostic> = self
            .outcomes
            .iter()
            .filter_map(|o| o.diagnostic.clone())
            .collect();
        if !failures.is_empty() {
            out.push('\n');
            let report = AiJsonReport::from_diagnostics(failures);
            out.push_str(&report.format_human());
            out.push('\n');
        }
        let overall = if self.all_passed() { "ok" } else { "FAILED" };
        let _ = write!(
            out,
            "test result: {overall}. {} passed; {} failed (jit compile {:.2} ms, total {:.2} ms)",
            self.passed_count(),
            self.failed_count(),
            self.compile_ms,
            self.total_ms
        );
        out
    }
}

/// Compiles `mir` natively via Cranelift JIT and executes all inline `test` blocks
/// (optionally filtered by substring).
pub fn run_tests(
    source: &SourceFile,
    mir: &MirProgram,
    filter: Option<&str>,
) -> Result<TestRunReport, String> {
    jit::compile_and_run_tests(source, mir, filter, &FfiLinkOptions::default())
}

/// [`run_tests`] with explicit native libraries for `use c` imports (RFC-0004, Week 42).
pub fn run_tests_with_ffi(
    source: &SourceFile,
    mir: &MirProgram,
    filter: Option<&str>,
    ffi: &FfiLinkOptions,
) -> Result<TestRunReport, String> {
    jit::compile_and_run_tests(source, mir, filter, ffi)
}

/// Compiles a multi-module/multi-package Avocet project in a single Cranelift JIT module
/// and executes all matching inline `test` blocks with cross-module calls resolved.
pub fn run_project_tests(
    modules: &[(String, &SourceFile, &MirProgram)],
    filter: Option<&str>,
) -> Result<TestRunReport, String> {
    jit::compile_and_run_project_tests(modules, filter, &FfiLinkOptions::default())
}

/// Compiles `mir` via `cranelift-object` into a native relocatable `.o` / `.obj` artifact.
pub fn compile_object(mir: &MirProgram, opts: &ObjectOptions) -> Result<AotObjectArtifact, String> {
    aot::compile_to_object(mir, opts, None)
}

/// Compiles `mir` via `cranelift-object` and statically links it with `avocet-rt` into a
/// standalone native executable (or writes `.o`/`.obj` when `opts.emit_object_only == true`).
pub fn build_executable(mir: &MirProgram, opts: &BuildOptions) -> Result<BuildReport, String> {
    linker::build_native(mir, opts, None)
}

/// Builds a native executable or object with embedded HAL sections.
pub fn build_fat_executable(
    mir: &MirProgram,
    opts: &BuildOptions,
    fat: &avocet_hal::FatBinary,
) -> Result<BuildReport, String> {
    linker::build_native(mir, opts, Some(fat))
}

/// Compiles a multi-module/multi-package project into per-module `.o`/`.obj` artifacts and
/// statically links all of them with `avocet-rt` into a standalone native executable.
pub fn build_project_executable(
    modules: &[(String, &MirProgram)],
    entry_module: &str,
    opts: &BuildOptions,
) -> Result<BuildReport, String> {
    linker::build_project_native(modules, entry_module, opts, None)
}

/// Builds a multi-module native executable with a shared HAL package in the entry object.
pub fn build_fat_project_executable(
    modules: &[(String, &MirProgram)],
    entry_module: &str,
    opts: &BuildOptions,
    fat: &avocet_hal::FatBinary,
) -> Result<BuildReport, String> {
    linker::build_project_native(modules, entry_module, opts, Some(fat))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executes_bank_ok_natively_under_50ms() {
        let src = SourceFile::new(
            "bank_ok.avo",
            r#"
pub fn withdraw(balance: mut i64, amount: i64) -> i64
    requires amount > 0
    requires balance >= amount
    ensures  balance == old(balance) - amount
    ensures  result == balance
{
    balance -= amount
    return balance
}

test "withdraw updates balance" {
    let mut b = 1000
    assert withdraw(b, 400) == 600
    assert b == 600
}
"#,
        );
        let parsed = avocet_parser::parse(&src);
        assert!(parsed.diagnostics.is_empty());
        let hir = avocet_hir::lower_and_check(&src, &parsed.program);
        assert!(hir.diagnostics.is_empty());
        let mir = avocet_mir::lower_and_check(&src, &hir.program);
        assert!(mir.diagnostics.is_empty());

        let report = run_tests(&src, &mir.program, None).unwrap();
        assert!(report.all_passed(), "{}", report.format_human());
        assert_eq!(report.passed_count(), 1);
        // This latency budget applies to ordinary builds, outside sanitizer instrumentation.
        // macOS CI runners have a separate timing baseline.
        if !cfg!(target_os = "macos")
            && std::env::var("AVOCET_TEST_SANITIZER").as_deref() != Ok("address")
        {
            assert!(
                report.total_ms < 50.0,
                "expected JIT run under 50ms, took {:.2}ms",
                report.total_ms
            );
        }
    }

    #[test]
    fn signed_magic_i64_matches_exact_division_and_remainder() {
        let divisors = [2i64, 3, 5, 7, 10, 16, 97, 1000, 2_147_483_647];
        let samples = [
            i64::MIN + 1,
            -1_000_000_007,
            -97,
            -1,
            0,
            1,
            7,
            96,
            97,
            98,
            1_000_000_007,
            i64::MAX - 1,
            i64::MAX,
        ];
        for d in divisors {
            let (magic, shift, add_lhs) = jit::signed_magic_i64(d);
            for n in samples {
                let hi = ((i128::from(n) * i128::from(magic)) >> 64) as i64;
                let mut q = if add_lhs { hi.wrapping_add(n) } else { hi };
                if shift > 0 {
                    q >>= shift;
                }
                q = q.wrapping_add(((q as u64) >> 63) as i64);
                assert_eq!(q, n / d, "div mismatch for {n} / {d}");
                assert_eq!(n - q * d, n % d, "rem mismatch for {n} % {d}");
            }
        }
    }
}
