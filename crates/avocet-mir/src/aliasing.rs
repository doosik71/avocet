//! Precision MVS access-path aliasing analysis (`E2041`) and second-class reference
//! escape detection (`E2043`) for Avocet MIR (Week 16).

use std::collections::{HashMap, HashSet};

use avocet_diag::ByteSpan;
use avocet_hir::{BindingOrigin, HirConst, HirExpr, HirExprKind, LocalId, LocalInfo, Ty};
use avocet_parser::UnaryOp;

use crate::mir::{MirBlock, MirCallee, MirExpr, MirExprKind, MirStmt, MirStringPart};

/// A single projection step from a root local binding (`x`, `x.f`, `x[0]`, `x[i]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathSegment {
    /// Struct or tuple field projection (`.x`, `.0`).
    Field(String),
    /// Compile-time constant index (`[0]`, `[-1]`, `["key"]`, `[CONST_IDX]`).
    ConstIndex(String),
    /// Dynamic runtime index (`[i]`, `[i + 1]`).
    DynamicIndex,
}

/// Complete projection path rooted at a local binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessPath {
    pub root: LocalId,
    pub root_name: String,
    pub segments: Vec<PathSegment>,
}

/// Aliasing relationship between two mutable [`AccessPath`]s in the same call.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AliasRelation {
    /// Provably disjoint memory regions (e.g. `p.x` vs `p.y`, `a[0]` vs `a[1]`, `a[i].x` vs `a[j].y`).
    Disjoint,
    /// Definitely overlapping paths (identical path or parent/child prefix: `p` vs `p.x`, `a[0]` vs `a[0]`).
    MustAlias,
    /// Potentially overlapping due to one or more dynamic index projections (`a[i]` vs `a[j]`, `a[i]` vs `a[0]`).
    MayAliasDynamic,
}

impl AccessPath {
    /// Returns true if this path refers directly to a bare local variable with no field/index projections.
    pub fn is_bare_local(&self) -> bool {
        self.segments.is_empty()
    }

    /// Formats this access path for human/AI-JSON diagnostics.
    pub fn display(&self) -> String {
        let mut out = self.root_name.clone();
        for seg in &self.segments {
            match seg {
                PathSegment::Field(name) => {
                    out.push('.');
                    out.push_str(name);
                }
                PathSegment::ConstIndex(idx) => {
                    out.push('[');
                    out.push_str(idx);
                    out.push(']');
                }
                PathSegment::DynamicIndex => {
                    out.push_str("[*]");
                }
            }
        }
        out
    }

    /// Extracts an [`AccessPath`] from a MIR lvalue expression if it is rooted at a local binding.
    pub fn extract(
        expr: &MirExpr,
        locals: &[LocalInfo],
        const_indices: &HashMap<String, String>,
    ) -> Option<Self> {
        let mut reversed = Vec::new();
        let mut cur = expr;
        loop {
            match &cur.kind {
                MirExprKind::Local(id) => {
                    reversed.reverse();
                    let root_name = locals
                        .get(id.0)
                        .map_or_else(|| format!("_local{}", id.0), |l| l.name.clone());
                    return Some(Self {
                        root: *id,
                        root_name,
                        segments: reversed,
                    });
                }
                MirExprKind::Field { base, field } => {
                    reversed.push(PathSegment::Field(field.clone()));
                    cur = base;
                }
                MirExprKind::Index { base, index } => {
                    let seg = match eval_const_index(index, const_indices) {
                        Some(val) => PathSegment::ConstIndex(val),
                        None => PathSegment::DynamicIndex,
                    };
                    reversed.push(seg);
                    cur = base;
                }
                _ => return None,
            }
        }
    }

    /// Determines whether two mutable access paths are disjoint, definitely aliasing,
    /// or potentially aliasing through a dynamic index.
    pub fn relation(&self, other: &Self) -> AliasRelation {
        if self.root != other.root {
            return AliasRelation::Disjoint;
        }

        let mut saw_dynamic = false;
        for (a, b) in self.segments.iter().zip(other.segments.iter()) {
            match (a, b) {
                (PathSegment::Field(fa), PathSegment::Field(fb)) => {
                    if fa != fb {
                        return AliasRelation::Disjoint;
                    }
                }
                (PathSegment::ConstIndex(ia), PathSegment::ConstIndex(ib)) => {
                    if ia != ib {
                        return AliasRelation::Disjoint;
                    }
                }
                (PathSegment::DynamicIndex, _) | (_, PathSegment::DynamicIndex) => {
                    // Continue scanning deeper segments: e.g. `pts[i].x` vs `pts[j].y`
                    // has a disjoint field projection even if `i == j`!
                    saw_dynamic = true;
                }
                // Field vs Index on the same level (impossible in well-typed code, treat conservatively)
                (PathSegment::Field(_), PathSegment::ConstIndex(_))
                | (PathSegment::ConstIndex(_), PathSegment::Field(_)) => {
                    return AliasRelation::Disjoint;
                }
            }
        }

        if saw_dynamic {
            AliasRelation::MayAliasDynamic
        } else {
            AliasRelation::MustAlias
        }
    }
}

/// Builds a map of top-level compile-time constant literal values usable for constant index folding.
pub fn collect_const_index_values(consts: &[HirConst]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for c in consts {
        if let Some(val) = eval_hir_const_index(&c.value, &map) {
            map.insert(c.name.clone(), val);
        }
    }
    map
}

fn eval_hir_const_index(expr: &HirExpr, known: &HashMap<String, String>) -> Option<String> {
    match &expr.kind {
        HirExprKind::IntLit(v) => Some(normalize_int_lit(v)),
        HirExprKind::StringLit(s) => Some(format!("{s:?}")),
        HirExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => {
            if let HirExprKind::IntLit(v) = &operand.kind {
                Some(format!("-{}", normalize_int_lit(v)))
            } else {
                None
            }
        }
        HirExprKind::ConstRef { name, .. } => known.get(name).cloned(),
        _ => None,
    }
}

fn eval_const_index(expr: &MirExpr, known: &HashMap<String, String>) -> Option<String> {
    match &expr.kind {
        MirExprKind::IntLit(v) => Some(normalize_int_lit(v)),
        MirExprKind::StringLit(s) => Some(format!("{s:?}")),
        MirExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => {
            if let MirExprKind::IntLit(v) = &operand.kind {
                Some(format!("-{}", normalize_int_lit(v)))
            } else {
                None
            }
        }
        MirExprKind::ConstRef { name, .. } => known.get(name).cloned(),
        _ => None,
    }
}

fn normalize_int_lit(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
    if let Ok(n) = cleaned.parse::<i128>() {
        n.to_string()
    } else {
        cleaned
    }
}

/// Returns the offending second-class reference/view type name if `ty` contains one anywhere
/// in its structure (directly or nested inside `T?`, `[T]`, `{K: V}`, `(A, B)`, `Result<T, E>`,
/// or generic arguments).
pub fn find_second_class_ref_type(ty: &Ty) -> Option<String> {
    match ty {
        Ty::Named { name, args } => {
            if is_second_class_ref_name(name) {
                return Some(ty.to_string());
            }
            for a in args {
                if let Some(found) = find_second_class_ref_type(a) {
                    return Some(found);
                }
            }
            None
        }
        Ty::List(elem) | Ty::Optional(elem) => find_second_class_ref_type(elem),
        Ty::Map { key, value } => {
            find_second_class_ref_type(key).or_else(|| find_second_class_ref_type(value))
        }
        Ty::Result { ok, err } => {
            find_second_class_ref_type(ok).or_else(|| find_second_class_ref_type(err))
        }
        Ty::Tuple(elems) => elems.iter().find_map(find_second_class_ref_type),
        Ty::Fn { params, ret } => params
            .iter()
            .find_map(find_second_class_ref_type)
            .or_else(|| find_second_class_ref_type(ret)),
        _ => None,
    }
}

fn is_second_class_ref_name(name: &str) -> bool {
    // `ffi.View<T>` escapes are reported by the FFI safety pass as the more specific `E6010`.
    if name == avocet_ffi::FFI_VIEW {
        return false;
    }
    let terminal = name.rsplit('.').next().unwrap_or(name);
    matches!(
        terminal,
        "Ref" | "MutRef" | "Borrow" | "MutBorrow" | "View" | "SliceView" | "StrView"
    )
}

/// Captured `mut` parameter inside an escaping lambda expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EscapingMutCapture {
    pub local_id: LocalId,
    pub param_name: String,
    pub capture_span: ByteSpan,
    pub decl_span: ByteSpan,
}

/// Walks an expression that is escaping (e.g., returned from a function or stored in a struct
/// field) and collects any nested `lambda` captures of outer `mut` function parameters.
pub fn find_escaping_mut_captures(expr: &MirExpr, locals: &[LocalInfo]) -> Vec<EscapingMutCapture> {
    let mut out = Vec::new();
    let mut seen_locals = HashSet::new();
    collect_escaping_lambdas(expr, locals, &mut seen_locals, &mut out);
    out
}

fn collect_escaping_lambdas(
    expr: &MirExpr,
    locals: &[LocalInfo],
    seen: &mut HashSet<LocalId>,
    out: &mut Vec<EscapingMutCapture>,
) {
    match &expr.kind {
        MirExprKind::Lambda { params, body } => {
            let shadowed: HashSet<&str> = params.iter().map(|p| p.name.as_str()).collect();
            scan_lambda_body_for_mut_params(body, locals, &shadowed, seen, out);
        }
        MirExprKind::TupleLit(elems) | MirExprKind::ListLit(elems) => {
            for e in elems {
                collect_escaping_lambdas(e, locals, seen, out);
            }
        }
        MirExprKind::MapLit(entries) => {
            for e in entries {
                collect_escaping_lambdas(&e.key, locals, seen, out);
                collect_escaping_lambdas(&e.value, locals, seen, out);
            }
        }
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                collect_escaping_lambdas(&f.value, locals, seen, out);
            }
        }
        MirExprKind::Call { callee, args } => {
            if matches!(
                callee,
                MirCallee::BuiltinOk | MirCallee::BuiltinErr | MirCallee::BuiltinSome
            ) {
                for a in args {
                    collect_escaping_lambdas(&a.expr, locals, seen, out);
                }
            }
        }
        MirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            if let Some(tail) = &then_branch.tail_expr {
                collect_escaping_lambdas(tail, locals, seen, out);
            }
            if let Some(eb) = else_branch {
                collect_escaping_lambdas(eb, locals, seen, out);
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
            if let Some(tail) = &b.tail_expr {
                collect_escaping_lambdas(tail, locals, seen, out);
            }
        }
        MirExprKind::Match { arms, .. } => {
            for a in arms {
                collect_escaping_lambdas(&a.body, locals, seen, out);
            }
        }
        _ => {}
    }
}

fn scan_lambda_body_for_mut_params(
    expr: &MirExpr,
    locals: &[LocalInfo],
    shadowed: &HashSet<&str>,
    seen: &mut HashSet<LocalId>,
    out: &mut Vec<EscapingMutCapture>,
) {
    match &expr.kind {
        MirExprKind::Local(id) => {
            if let Some(info) = locals.get(id.0)
                && info.is_mut
                && matches!(info.origin, BindingOrigin::Param { .. })
                && !shadowed.contains(info.name.as_str())
                && seen.insert(*id)
            {
                out.push(EscapingMutCapture {
                    local_id: *id,
                    param_name: info.name.clone(),
                    capture_span: expr.span,
                    decl_span: info.decl_span,
                });
            }
        }
        MirExprKind::StringInterp(parts) => {
            for p in parts {
                if let MirStringPart::Expr { expr, .. } = p {
                    scan_lambda_body_for_mut_params(expr, locals, shadowed, seen, out);
                }
            }
        }
        MirExprKind::ListLit(elems) | MirExprKind::TupleLit(elems) => {
            for e in elems {
                scan_lambda_body_for_mut_params(e, locals, shadowed, seen, out);
            }
        }
        MirExprKind::MapLit(entries) => {
            for e in entries {
                scan_lambda_body_for_mut_params(&e.key, locals, shadowed, seen, out);
                scan_lambda_body_for_mut_params(&e.value, locals, shadowed, seen, out);
            }
        }
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                scan_lambda_body_for_mut_params(&f.value, locals, shadowed, seen, out);
            }
        }
        MirExprKind::Lambda { params, body } => {
            let mut inner_shadowed = shadowed.clone();
            for p in params {
                inner_shadowed.insert(p.name.as_str());
            }
            scan_lambda_body_for_mut_params(body, locals, &inner_shadowed, seen, out);
        }
        MirExprKind::Match { scrutinee, arms } => {
            scan_lambda_body_for_mut_params(scrutinee, locals, shadowed, seen, out);
            for a in arms {
                if let Some(g) = &a.guard {
                    scan_lambda_body_for_mut_params(g, locals, shadowed, seen, out);
                }
                scan_lambda_body_for_mut_params(&a.body, locals, shadowed, seen, out);
            }
        }
        MirExprKind::Unary { operand, .. }
        | MirExprKind::Try(operand)
        | MirExprKind::Old { inner: operand, .. } => {
            scan_lambda_body_for_mut_params(operand, locals, shadowed, seen, out);
        }
        MirExprKind::Binary { left, right, .. } => {
            scan_lambda_body_for_mut_params(left, locals, shadowed, seen, out);
            scan_lambda_body_for_mut_params(right, locals, shadowed, seen, out);
        }
        MirExprKind::Call { callee, args } => {
            match callee {
                MirCallee::Method { receiver, .. } => {
                    scan_lambda_body_for_mut_params(receiver, locals, shadowed, seen, out);
                }
                MirCallee::Dynamic(inner) => {
                    scan_lambda_body_for_mut_params(inner, locals, shadowed, seen, out);
                }
                _ => {}
            }
            for a in args {
                scan_lambda_body_for_mut_params(&a.expr, locals, shadowed, seen, out);
            }
        }
        MirExprKind::Field { base, .. } => {
            scan_lambda_body_for_mut_params(base, locals, shadowed, seen, out);
        }
        MirExprKind::Index { base, index } => {
            scan_lambda_body_for_mut_params(base, locals, shadowed, seen, out);
            scan_lambda_body_for_mut_params(index, locals, shadowed, seen, out);
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            scan_lambda_body_for_mut_params(condition, locals, shadowed, seen, out);
            scan_block_for_mut_params(then_branch, locals, shadowed, seen, out);
            if let Some(eb) = else_branch {
                scan_lambda_body_for_mut_params(eb, locals, shadowed, seen, out);
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
            scan_block_for_mut_params(b, locals, shadowed, seen, out);
        }
        _ => {}
    }
}

fn scan_block_for_mut_params(
    block: &MirBlock,
    locals: &[LocalInfo],
    shadowed: &HashSet<&str>,
    seen: &mut HashSet<LocalId>,
    out: &mut Vec<EscapingMutCapture>,
) {
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let { value, .. }
            | MirStmt::Defer { body: value, .. }
            | MirStmt::Expr(value) => {
                scan_lambda_body_for_mut_params(value, locals, shadowed, seen, out);
            }
            MirStmt::Assign { target, value, .. } => {
                scan_lambda_body_for_mut_params(target, locals, shadowed, seen, out);
                scan_lambda_body_for_mut_params(value, locals, shadowed, seen, out);
            }
            MirStmt::Return { value: Some(v), .. } => {
                scan_lambda_body_for_mut_params(v, locals, shadowed, seen, out);
            }
            MirStmt::Assert {
                condition, message, ..
            } => {
                scan_lambda_body_for_mut_params(condition, locals, shadowed, seen, out);
                if let Some(m) = message {
                    scan_lambda_body_for_mut_params(m, locals, shadowed, seen, out);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                scan_lambda_body_for_mut_params(condition, locals, shadowed, seen, out);
                scan_block_for_mut_params(body, locals, shadowed, seen, out);
            }
            MirStmt::For { iterable, body, .. } => {
                scan_lambda_body_for_mut_params(iterable, locals, shadowed, seen, out);
                scan_block_for_mut_params(body, locals, shadowed, seen, out);
            }
            MirStmt::Const(_) | MirStmt::Return { value: None, .. } => {}
        }
    }
    if let Some(tail) = &block.tail_expr {
        scan_lambda_body_for_mut_params(tail, locals, shadowed, seen, out);
    }
}
