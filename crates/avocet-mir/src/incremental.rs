//! Per-module `salsa` MIR incremental queries and span-free per-function MIR fingerprints (Week 24).
//!
//! Enables function-level selective recompilation in `avocet-codegen-cranelift`: editing the body
//! of one function (even inserting/deleting lines that shift byte spans of sibling functions)
//! changes **only** that function's `mir_hash`, allowing every sibling function in the same module
//! and every other module in the project to reuse its cached compiled object code.

use std::cell::Cell;
use std::sync::Arc;

use avocet_diag::{Diagnostic, SourceFile};
use avocet_hir::incremental::{fnv1a_bytes, fnv1a_init, fnv1a_str};
use avocet_hir::{
    HirExpr, HirExprKind, HirPattern, HirPatternKind, ProjectDeps, SourceModule, check_module_hir,
};

use crate::mir::{
    MirBlock, MirCallee, MirExpr, MirExprKind, MirFn, MirProgram, MirStmt, MirStringPart,
};

thread_local! {
    static MIR_RUNS: Cell<u64> = const { Cell::new(0) };
}

/// Telemetry counters for `avocet-mir` incremental `salsa` query executions on the current thread.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MirIncrementalStats {
    pub mir_runs: u64,
}

/// Returns the total number of `lower_module_mir` query executions on the current thread.
pub fn mir_incremental_stats() -> MirIncrementalStats {
    MirIncrementalStats {
        mir_runs: MIR_RUNS.with(Cell::get),
    }
}

/// Resets `avocet-mir` incremental query telemetry counters on the current thread.
pub fn reset_mir_incremental_stats() {
    MIR_RUNS.with(|c| c.set(0));
}

/// Span-free structural fingerprint of a single compiled function or `impl` method.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FnMirFingerprint {
    /// Canonical symbol key within the module (e.g. `"fn:compute"` or `"impl:Temperature::warm"`).
    pub symbol_key: String,
    /// Index into `MirProgram::functions` (or `(impl_idx, method_idx)` for methods).
    pub loc: FnMirLoc,
    /// Structural FNV-1a hash of the function signature + body + contracts + CFG (span-independent!).
    pub mir_hash: u64,
}

/// Location of a concrete function or impl method inside a [`MirProgram`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FnMirLoc {
    Function(usize),
    ImplMethod { impl_idx: usize, method_idx: usize },
}

/// Memoized MIR lowering + MVS/Perceus verification output for a single [`SourceModule`].
#[derive(Clone, Debug, PartialEq)]
pub struct CheckedMirModule {
    pub program: Option<Arc<MirProgram>>,
    pub diagnostics: Vec<Diagnostic>,
    pub fn_fingerprints: Vec<FnMirFingerprint>,
    pub interface_hash: u64,
}

impl Eq for CheckedMirModule {}

/// Incremental `salsa` query: lowers a single [`SourceModule`] from HIR to CFG/Perceus MIR
/// and computes span-free per-function structural fingerprints.
#[salsa::tracked]
pub fn lower_module_mir(
    db: &dyn salsa::Database,
    file: SourceModule,
    deps: ProjectDeps,
) -> CheckedMirModule {
    MIR_RUNS.with(|c| c.set(c.get() + 1));
    let hir = check_module_hir(db, file, deps);
    let mut diagnostics = hir.diagnostics;

    let Some(hir_prog) = hir.program else {
        return CheckedMirModule {
            program: None,
            diagnostics,
            fn_fingerprints: Vec::new(),
            interface_hash: hir.interface_hash,
        };
    };

    if !diagnostics.is_empty() {
        return CheckedMirModule {
            program: None,
            diagnostics,
            fn_fingerprints: Vec::new(),
            interface_hash: hir.interface_hash,
        };
    }

    let source = SourceFile::new(file.path(db).clone(), file.text(db).clone());
    let mir = crate::lower_and_check(&source, &hir_prog);
    diagnostics.extend(mir.diagnostics);

    if !diagnostics.is_empty() {
        return CheckedMirModule {
            program: None,
            diagnostics,
            fn_fingerprints: Vec::new(),
            interface_hash: hir.interface_hash,
        };
    }

    let fn_fingerprints = compute_program_fingerprints(&mir.program);
    CheckedMirModule {
        program: Some(Arc::new(mir.program)),
        diagnostics,
        fn_fingerprints,
        interface_hash: hir.interface_hash,
    }
}

/// Computes span-free structural MIR fingerprints for every concrete function and impl method.
pub fn compute_program_fingerprints(mir: &MirProgram) -> Vec<FnMirFingerprint> {
    let mut out = Vec::with_capacity(mir.functions.len());
    for (idx, f) in mir.functions.iter().enumerate() {
        if !f.sig.generic_params.is_empty() {
            continue;
        }
        out.push(FnMirFingerprint {
            symbol_key: format!("fn:{}", f.sig.name),
            loc: FnMirLoc::Function(idx),
            mir_hash: hash_mir_fn(f),
        });
    }
    for (imp_idx, imp) in mir.impls.iter().enumerate() {
        let tname = imp.target_type.to_string();
        for (m_idx, m) in imp.methods.iter().enumerate() {
            if !m.sig.generic_params.is_empty() {
                continue;
            }
            out.push(FnMirFingerprint {
                symbol_key: format!("impl:{tname}::{}", m.sig.name),
                loc: FnMirLoc::ImplMethod {
                    impl_idx: imp_idx,
                    method_idx: m_idx,
                },
                mir_hash: hash_mir_fn(m),
            });
        }
    }
    out
}

/// Computes a deterministic, span-independent 64-bit FNV-1a hash of a [`MirFn`].
pub fn hash_mir_fn(f: &MirFn) -> u64 {
    let mut h = fnv1a_init();
    fnv1a_str(&mut h, &f.sig.name);
    fnv1a_bytes(&mut h, &[u8::from(f.sig.is_pub), u8::from(f.sig.is_async)]);
    for p in &f.sig.params {
        fnv1a_str(&mut h, &p.name);
        fnv1a_bytes(&mut h, &[u8::from(p.is_mut), u8::from(p.is_self)]);
        fnv1a_str(&mut h, &p.ty.to_string());
    }
    fnv1a_str(&mut h, &f.sig.return_type.to_string());
    for l in &f.locals {
        fnv1a_str(&mut h, &l.name);
        fnv1a_bytes(&mut h, &[u8::from(l.is_mut)]);
        fnv1a_str(&mut h, &l.ty.to_string());
    }
    for c in &f.contracts {
        fnv1a_bytes(&mut h, &[c.kind as u8]);
        hash_hir_expr(&c.condition, &mut h);
    }
    hash_mir_block(&f.body, &mut h);
    // Include CFG Perceus/FBIP/Escape optimization summary in the structural hash.
    let rc = f.cfg.rc_stats();
    fnv1a_bytes(&mut h, &(rc.dup_count as u64).to_le_bytes());
    fnv1a_bytes(&mut h, &(rc.drop_count as u64).to_le_bytes());
    fnv1a_bytes(&mut h, &(rc.reuse_sites as u64).to_le_bytes());
    fnv1a_bytes(&mut h, &(rc.elided_rc_pairs as u64).to_le_bytes());
    fnv1a_bytes(&mut h, &(rc.stack_promotions as u64).to_le_bytes());
    h
}

fn hash_mir_block(block: &MirBlock, h: &mut u64) {
    fnv1a_bytes(h, b"BLK");
    fnv1a_str(h, &block.ty.to_string());
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let {
                local_id, value, ..
            } => {
                fnv1a_bytes(h, b"LET");
                fnv1a_bytes(h, &(local_id.0 as u64).to_le_bytes());
                hash_mir_expr(value, h);
            }
            MirStmt::Assign {
                op, target, value, ..
            } => {
                fnv1a_bytes(h, b"ASN");
                fnv1a_bytes(h, &[*op as u8]);
                hash_mir_expr(target, h);
                hash_mir_expr(value, h);
            }
            MirStmt::Expr(e) => {
                fnv1a_bytes(h, b"EXP");
                hash_mir_expr(e, h);
            }
            MirStmt::Return { value, .. } => {
                fnv1a_bytes(h, b"RET");
                if let Some(v) = value {
                    hash_mir_expr(v, h);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                fnv1a_bytes(h, b"WHL");
                hash_mir_expr(condition, h);
                hash_mir_block(body, h);
            }
            MirStmt::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                fnv1a_bytes(h, b"FOR");
                hash_hir_pattern(pattern, h);
                hash_mir_expr(iterable, h);
                hash_mir_block(body, h);
            }
            MirStmt::Defer { body, .. } => {
                fnv1a_bytes(h, b"DEF");
                hash_mir_expr(body, h);
            }
            MirStmt::Assert { condition, .. } => {
                fnv1a_bytes(h, b"AST");
                hash_mir_expr(condition, h);
            }
            MirStmt::Const(c) => {
                fnv1a_bytes(h, b"CST");
                fnv1a_str(h, &c.name);
                fnv1a_str(h, &c.ty.to_string());
                hash_hir_expr(&c.value, h);
            }
        }
    }
    if let Some(tail) = &block.tail_expr {
        fnv1a_bytes(h, b"TL");
        hash_mir_expr(tail, h);
    }
}

fn hash_mir_expr(expr: &MirExpr, h: &mut u64) {
    fnv1a_str(h, &expr.ty.to_string());
    match &expr.kind {
        MirExprKind::IntLit(s) => {
            fnv1a_bytes(h, b"I");
            fnv1a_str(h, s);
        }
        MirExprKind::FloatLit(s) => {
            fnv1a_bytes(h, b"F");
            fnv1a_str(h, s);
        }
        MirExprKind::StringLit(s) => {
            fnv1a_bytes(h, b"S");
            fnv1a_str(h, s);
        }
        MirExprKind::StringInterp(parts) => {
            fnv1a_bytes(h, b"SI");
            for p in parts {
                match p {
                    MirStringPart::Literal(l) => fnv1a_str(h, l),
                    MirStringPart::Expr {
                        expr, format_spec, ..
                    } => {
                        hash_mir_expr(expr, h);
                        if let Some(spec) = format_spec {
                            fnv1a_str(h, spec);
                        }
                    }
                }
            }
        }
        MirExprKind::BoolLit(b) => fnv1a_bytes(h, &[b'B', u8::from(*b)]),
        MirExprKind::NoneLit => fnv1a_bytes(h, b"NONE"),
        MirExprKind::Local(id) => {
            fnv1a_bytes(h, b"L");
            fnv1a_bytes(h, &(id.0 as u64).to_le_bytes());
        }
        MirExprKind::ConstRef { name, .. } => {
            fnv1a_bytes(h, b"CR");
            fnv1a_str(h, name);
        }
        MirExprKind::ResultRef => fnv1a_bytes(h, b"RES"),
        MirExprKind::Old { inner, .. } => {
            fnv1a_bytes(h, b"OLD");
            hash_mir_expr(inner, h);
        }
        MirExprKind::Unary { op, operand } => {
            fnv1a_bytes(h, &[b'U', *op as u8]);
            hash_mir_expr(operand, h);
        }
        MirExprKind::Binary { op, left, right } => {
            fnv1a_bytes(h, &[b'X', *op as u8]);
            hash_mir_expr(left, h);
            hash_mir_expr(right, h);
        }
        MirExprKind::Call { callee, args } => {
            fnv1a_bytes(h, b"CALL");
            match callee {
                MirCallee::Function(fid) => fnv1a_bytes(h, &(fid.0 as u64).to_le_bytes()),
                MirCallee::ImportedFunction { module, name } => {
                    fnv1a_str(h, module);
                    fnv1a_str(h, name);
                }
                MirCallee::Method {
                    receiver,
                    method,
                    is_mut_self,
                } => {
                    hash_mir_expr(receiver, h);
                    fnv1a_str(h, method);
                    fnv1a_bytes(h, &[u8::from(*is_mut_self)]);
                }
                MirCallee::BuiltinCast(ty) => fnv1a_str(h, &ty.to_string()),
                MirCallee::BuiltinPrint => fnv1a_bytes(h, b"PRT"),
                MirCallee::BuiltinOk => fnv1a_bytes(h, b"OK"),
                MirCallee::BuiltinErr => fnv1a_bytes(h, b"ERR"),
                MirCallee::BuiltinSome => fnv1a_bytes(h, b"SOM"),
                MirCallee::Dynamic(inner) => hash_mir_expr(inner, h),
            }
            for a in args {
                fnv1a_bytes(h, &[u8::from(a.pass_by_mut)]);
                hash_mir_expr(&a.expr, h);
            }
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            fnv1a_bytes(h, b"IF");
            hash_mir_expr(condition, h);
            hash_mir_block(then_branch, h);
            if let Some(eb) = else_branch {
                hash_mir_expr(eb, h);
            }
        }
        MirExprKind::Block(b) => hash_mir_block(b, h),
        MirExprKind::AsyncBlock(b) => {
            fnv1a_bytes(h, b"ASY");
            hash_mir_block(b, h);
        }
        MirExprKind::StructLit {
            struct_id,
            enum_variant,
            fields,
        } => {
            fnv1a_bytes(h, b"SL");
            if let Some(sid) = struct_id {
                fnv1a_bytes(h, &(sid.0 as u64).to_le_bytes());
            }
            if let Some((eid, v)) = enum_variant {
                fnv1a_bytes(h, &(eid.0 as u64).to_le_bytes());
                fnv1a_str(h, v);
            }
            for f in fields {
                fnv1a_str(h, &f.name);
                hash_mir_expr(&f.value, h);
            }
        }
        MirExprKind::Field { base, field } => {
            fnv1a_bytes(h, b"FLD");
            hash_mir_expr(base, h);
            fnv1a_str(h, field);
        }
        MirExprKind::EnumVariant { enum_id, variant } => {
            fnv1a_bytes(h, b"EV");
            fnv1a_bytes(h, &(enum_id.0 as u64).to_le_bytes());
            fnv1a_str(h, variant);
        }
        MirExprKind::ListLit(elems) => {
            fnv1a_bytes(h, b"LST");
            for e in elems {
                hash_mir_expr(e, h);
            }
        }
        MirExprKind::MapLit(entries) => {
            fnv1a_bytes(h, b"MAP");
            for entry in entries {
                hash_mir_expr(&entry.key, h);
                hash_mir_expr(&entry.value, h);
            }
        }
        MirExprKind::TupleLit(elems) => {
            fnv1a_bytes(h, b"TUP");
            for e in elems {
                hash_mir_expr(e, h);
            }
        }
        MirExprKind::Index { base, index } => {
            fnv1a_bytes(h, b"IDX");
            hash_mir_expr(base, h);
            hash_mir_expr(index, h);
        }
        MirExprKind::Try(inner) => {
            fnv1a_bytes(h, b"TRY");
            hash_mir_expr(inner, h);
        }
        MirExprKind::Match { scrutinee, arms } => {
            fnv1a_bytes(h, b"MCH");
            hash_mir_expr(scrutinee, h);
            for arm in arms {
                hash_hir_pattern(&arm.pattern, h);
                if let Some(g) = &arm.guard {
                    hash_mir_expr(g, h);
                }
                hash_mir_expr(&arm.body, h);
            }
        }
        MirExprKind::Lambda { params, body } => {
            fnv1a_bytes(h, b"LAM");
            for p in params {
                fnv1a_bytes(h, &(p.local_id.0 as u64).to_le_bytes());
                fnv1a_str(h, &p.ty.to_string());
            }
            hash_mir_expr(body, h);
        }
        MirExprKind::FnRef(fid) => {
            fnv1a_bytes(h, b"FR");
            fnv1a_bytes(h, &(fid.0 as u64).to_le_bytes());
        }
        MirExprKind::Error => fnv1a_bytes(h, b"E"),
    }
}

fn hash_hir_pattern(pat: &HirPattern, h: &mut u64) {
    match &pat.kind {
        HirPatternKind::Wildcard => fnv1a_bytes(h, b"_"),
        HirPatternKind::IntLit(s) => fnv1a_str(h, s),
        HirPatternKind::FloatLit(s) => fnv1a_str(h, s),
        HirPatternKind::StringLit(s) => fnv1a_str(h, s),
        HirPatternKind::BoolLit(b) => fnv1a_bytes(h, &[u8::from(*b)]),
        HirPatternKind::NoneLit => fnv1a_bytes(h, b"N"),
        HirPatternKind::Binding(id) => fnv1a_bytes(h, &(id.0 as u64).to_le_bytes()),
        HirPatternKind::Tuple(ps) => {
            for p in ps {
                hash_hir_pattern(p, h);
            }
        }
        HirPatternKind::Some(inner) | HirPatternKind::Ok(inner) | HirPatternKind::Err(inner) => {
            hash_hir_pattern(inner, h);
        }
        HirPatternKind::EnumVariant {
            enum_name,
            variant,
            args,
            ..
        } => {
            fnv1a_str(h, enum_name);
            fnv1a_str(h, variant);
            for a in args {
                hash_hir_pattern(a, h);
            }
        }
        HirPatternKind::StructVariant {
            enum_name,
            variant,
            fields,
            ..
        } => {
            fnv1a_str(h, enum_name);
            fnv1a_str(h, variant);
            for (name, p) in fields {
                fnv1a_str(h, name);
                hash_hir_pattern(p, h);
            }
        }
        HirPatternKind::Error => fnv1a_bytes(h, b"E"),
    }
}

fn hash_hir_expr(expr: &HirExpr, h: &mut u64) {
    fnv1a_str(h, &expr.ty.to_string());
    match &expr.kind {
        HirExprKind::IntLit(s) | HirExprKind::FloatLit(s) | HirExprKind::StringLit(s) => {
            fnv1a_str(h, s);
        }
        HirExprKind::BoolLit(b) => fnv1a_bytes(h, &[u8::from(*b)]),
        HirExprKind::NoneLit => fnv1a_bytes(h, b"N"),
        HirExprKind::Local(id) => fnv1a_bytes(h, &(id.0 as u64).to_le_bytes()),
        HirExprKind::ConstRef { name, .. } => fnv1a_str(h, name),
        HirExprKind::ResultRef => fnv1a_bytes(h, b"R"),
        HirExprKind::Old { inner, .. }
        | HirExprKind::Unary { operand: inner, .. }
        | HirExprKind::Try(inner) => hash_hir_expr(inner, h),
        HirExprKind::Binary { op, left, right } => {
            fnv1a_bytes(h, &[*op as u8]);
            hash_hir_expr(left, h);
            hash_hir_expr(right, h);
        }
        HirExprKind::Field { base, field, .. } => {
            hash_hir_expr(base, h);
            fnv1a_str(h, field);
        }
        HirExprKind::Call { args, .. } => {
            for a in args {
                hash_hir_expr(a, h);
            }
        }
        _ => fnv1a_bytes(h, b"H"),
    }
}
