//! Incremental `salsa`-backed virtual buffer validation pipeline.

use avocet_diag::{Diagnostic, SourceFile};
use avocet_mir::MirProgram;

/// In-memory virtual `.avo` file tracked by `salsa`.
#[salsa::input]
pub struct VirtualFile {
    #[return_ref]
    pub path: String,
    #[return_ref]
    pub text: String,
}

/// Memoized output of running `parse -> hir -> mir` on a `VirtualFile`.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckedFile {
    pub diagnostics: Vec<Diagnostic>,
    pub mir_program: Option<MirProgram>,
}

impl Eq for CheckedFile {}

/// Incremental `salsa` query: re-runs only when `file`'s path or text changes.
#[salsa::tracked]
pub fn check_virtual_file(db: &dyn salsa::Database, file: VirtualFile) -> CheckedFile {
    let source = SourceFile::new(file.path(db).clone(), file.text(db).clone());
    let parsed = avocet_parser::parse(&source);
    let mut diagnostics = parsed.diagnostics;
    let mut mir_program = None;

    if diagnostics.is_empty() {
        let hir = avocet_hir::lower_and_check(&source, &parsed.program);
        diagnostics.extend(hir.diagnostics);

        let mir = avocet_mir::lower_and_check(&source, &hir.program);
        diagnostics.extend(mir.diagnostics);

        if diagnostics.is_empty() {
            mir_program = Some(mir.program);
        }
    }

    CheckedFile {
        diagnostics,
        mir_program,
    }
}
