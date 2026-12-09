//! Test isolation for `avocet test` (LANG-10).
//!
//! An error reported inside a `test` block fails that test alone: the test is removed from
//! the program before code generation and reported as failed with the error, and the other
//! tests still compile and run. An error anywhere else still stops the run, since the code
//! the tests exercise does not compile.

use avocet_codegen_cranelift::TestOutcome;
use avocet_diag::{Diagnostic, Severity, SourceFile, SpanRole};
use avocet_mir::MirProgram;

/// One module whose tests may run: its source, program and the prefix of its test names
/// (`"module::"` in a workspace, empty for a single file).
pub struct TestModule<'a> {
    pub source: &'a SourceFile,
    pub mir: &'a mut MirProgram,
    pub prefix: String,
}

/// The result of [`isolate_failing_tests`].
pub struct Isolated {
    /// Failed outcomes of the tests removed, each with its first error.
    pub outcomes: Vec<TestOutcome>,
    /// Further errors of those tests, reported with the run.
    pub extra: Vec<Diagnostic>,
}

/// Moves every error of `diagnostics` that lies in a test block of `modules` into a failed
/// outcome for that test and removes the test from its program. Returns `None`, changing
/// nothing, when some error lies outside every test. Tests that `filter` does not select are
/// removed without being reported.
pub fn isolate_failing_tests(
    diagnostics: &mut Vec<Diagnostic>,
    modules: &mut [TestModule<'_>],
    filter: Option<&str>,
) -> Option<Isolated> {
    // `(module, test index)` of each error, in order.
    let mut owners = Vec::new();
    for d in diagnostics.iter().filter(|d| d.severity == Severity::Error) {
        let span = d
            .spans
            .iter()
            .find(|s| s.role == SpanRole::Primary)
            .or_else(|| d.spans.first())?;
        let owner = modules.iter().enumerate().find_map(|(m, module)| {
            if module.source.name() != span.file {
                return None;
            }
            module
                .mir
                .tests
                .iter()
                .position(|t| {
                    let first = module.source.line_col(t.span.start).line;
                    let last = module.source.line_col(t.span.end).line;
                    (first..=last).contains(&span.line)
                })
                .map(|t| (m, t))
        })?;
        owners.push(owner);
    }
    if owners.is_empty() {
        return None;
    }

    let mut errors = Vec::new();
    diagnostics.retain(|d| {
        if d.severity == Severity::Error {
            errors.push(d.clone());
            false
        } else {
            true
        }
    });
    let mut isolated = Isolated {
        outcomes: Vec::new(),
        extra: Vec::new(),
    };
    let mut reported = Vec::new();
    for (owner, error) in owners.iter().zip(errors) {
        let (m, t) = *owner;
        let module = &modules[m];
        let test = &module.mir.tests[t];
        let name = format!("{}{}", module.prefix, test.name);
        if filter.is_some_and(|f| !name.contains(f) && !test.name.contains(f)) {
            continue;
        }
        if reported.contains(owner) {
            isolated.extra.push(error);
            continue;
        }
        reported.push(*owner);
        isolated.outcomes.push(TestOutcome {
            name,
            passed: false,
            duration_ms: 0.0,
            diagnostic: Some(error),
        });
    }
    // Remove the failing tests, highest index first so the others keep theirs.
    let mut removed = owners;
    removed.sort_unstable();
    removed.dedup();
    for (m, t) in removed.into_iter().rev() {
        modules[m].mir.tests.remove(t);
    }
    Some(isolated)
}
