//! MCP Self-Healing Guardrails (RFC-0002 §3 — Week 34):
//!
//! 1. **Contract Weakening Ban (`W9001: contract_weakened`)**:
//!    Tracks baseline `requires`, `ensures`, and `invariant` clauses per file and blocks
//!    agents from deleting or weakening contracts to silence compiler/test failures.
//!    Allows valid contract strengthening and supports explicit user approval.
//! 2. **Repeat-Error Escalation (`escalation_recommended: true`)**:
//!    Detects identical `(file, code, line)` diagnostics repeating across consecutive
//!    validation turns (or any `W9001` contract-weakening violation) so the agent stops
//!    guessing and asks the user for guidance.

use std::collections::{BTreeMap, HashMap, HashSet};

use avocet_diag::{
    ByteSpan, ContextSymbol, Diagnostic, SourceFile, build_contract_weakened_warning,
};
use avocet_parser::{
    BinaryOp, ContractKind, Expr, ExprKind, FnDecl, Item, Program, StructDecl, TypeKind, UnaryOp,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaselineContract {
    pub kind: &'static str, // "requires" | "ensures" | "invariant"
    pub raw: String,
    pub expr_text: String,
    pub expr: Expr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaselineFn {
    pub name: String,
    pub signature: String,
    pub contracts: Vec<BaselineContract>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaselineStruct {
    pub name: String,
    pub signature: String,
    pub invariants: Vec<BaselineContract>,
}

/// Snapshot of all contracts and invariants established for a file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileContractBaseline {
    pub functions: BTreeMap<String, BaselineFn>,
    pub structs: BTreeMap<String, BaselineStruct>,
}

impl FileContractBaseline {
    /// Extracts all function `requires`/`ensures` and struct `invariant` clauses from an AST.
    pub fn from_ast(source: &SourceFile, program: &Program) -> Self {
        let mut baseline = Self::default();
        for item in &program.items {
            match item {
                Item::Fn(f) => {
                    baseline.insert_fn(None, source, f);
                }
                Item::Impl(imp) => {
                    let owner = format_type_name(&imp.target_type.kind);
                    for m in &imp.methods {
                        baseline.insert_fn(Some(&owner), source, m);
                    }
                }
                Item::Struct(s) => {
                    baseline.insert_struct(source, s);
                }
                _ => {}
            }
        }
        baseline
    }

    pub fn is_empty(&self) -> bool {
        self.functions.values().all(|f| f.contracts.is_empty())
            && self.structs.values().all(|s| s.invariants.is_empty())
    }

    fn insert_fn(&mut self, owner: Option<&str>, source: &SourceFile, f: &FnDecl) {
        let key = match owner {
            Some(o) => format!("{o}.{}", f.name.name),
            None => f.name.name.clone(),
        };
        let contracts = f
            .contracts
            .iter()
            .map(|c| {
                let kw = match c.kind {
                    ContractKind::Requires => "requires",
                    ContractKind::Ensures => "ensures",
                };
                let expr_text = strip_clause_prefix(kw, &c.raw_text);
                let raw = format!("{kw} {expr_text}");
                BaselineContract {
                    kind: kw,
                    raw,
                    expr_text,
                    expr: c.condition.clone(),
                }
            })
            .collect();
        let signature = extract_fn_header(source, f);
        self.functions.insert(
            key.clone(),
            BaselineFn {
                name: key,
                signature,
                contracts,
            },
        );
    }

    fn insert_struct(&mut self, _source: &SourceFile, s: &StructDecl) {
        let vis = if s.is_pub { "pub " } else { "" };
        let signature = format!("{vis}struct {}", s.name.name);
        let invariants = s
            .invariants
            .iter()
            .map(|inv| {
                let expr_text = strip_clause_prefix("invariant", &inv.raw_text);
                let raw = format!("invariant {expr_text}");
                BaselineContract {
                    kind: "invariant",
                    raw,
                    expr_text,
                    expr: inv.condition.clone(),
                }
            })
            .collect();
        self.structs.insert(
            s.name.name.clone(),
            BaselineStruct {
                name: s.name.name.clone(),
                signature,
                invariants,
            },
        );
    }
}

/// Checks `current_program` against `baseline` and returns `W9001` diagnostics for any deleted
/// or weakened `requires`, `ensures`, or `invariant` clause.
pub fn detect_contract_weakening(
    baseline: &FileContractBaseline,
    current_source: &SourceFile,
    current_program: &Program,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    // Index current functions & structs by canonical key.
    let mut current_fns: HashMap<String, &FnDecl> = HashMap::new();
    let mut current_structs: HashMap<String, &StructDecl> = HashMap::new();

    for item in &current_program.items {
        match item {
            Item::Fn(f) => {
                current_fns.insert(f.name.name.clone(), f);
            }
            Item::Impl(imp) => {
                let owner = format_type_name(&imp.target_type.kind);
                for m in &imp.methods {
                    current_fns.insert(format!("{owner}.{}", m.name.name), m);
                }
            }
            Item::Struct(s) => {
                current_structs.insert(s.name.name.clone(), s);
            }
            _ => {}
        }
    }

    // 1. Verify function `requires` & `ensures` clauses.
    for (fn_key, base_fn) in &baseline.functions {
        if base_fn.contracts.is_empty() {
            continue;
        }
        let Some(&cur_fn) = current_fns.get(fn_key) else {
            continue;
        };

        let cur_clauses: Vec<(&'static str, String, &Expr, ByteSpan)> = cur_fn
            .contracts
            .iter()
            .map(|c| {
                let kw = match c.kind {
                    ContractKind::Requires => "requires",
                    ContractKind::Ensures => "ensures",
                };
                let expr_text = strip_clause_prefix(kw, &c.raw_text);
                (kw, expr_text, &c.condition, c.span)
            })
            .collect();

        let ctx_sym = ContextSymbol {
            name: base_fn.name.clone(),
            signature: base_fn.signature.clone(),
            contracts: base_fn.contracts.iter().map(|c| c.raw.clone()).collect(),
        };

        // Insertion point for restoring a deleted contract: start of line containing `{`.
        let insert_offset = line_start_of(current_source, cur_fn.body.span.start);
        let indent = line_indent_at(current_source, cur_fn.span.start);

        for base_c in &base_fn.contracts {
            let same_kind: Vec<_> = cur_clauses
                .iter()
                .filter(|(kw, _, _, _)| *kw == base_c.kind)
                .collect();

            // Preserved or strengthened if ANY current clause of the same kind implies `base_c`.
            let preserved = same_kind.iter().any(|(_, expr_text, expr, _)| {
                normalize_ws(expr_text) == normalize_ws(&base_c.expr_text)
                    || expr_implies(expr, &base_c.expr)
            });
            if preserved {
                continue;
            }

            // Check if a current clause explicitly weakens `base_c` (tautology or `base_c => cur`).
            if let Some((_, cur_text, _, cur_span)) =
                same_kind.iter().find(|(_, _, cur_expr, _)| {
                    is_tautology(cur_expr) || expr_implies(&base_c.expr, cur_expr)
                })
            {
                let weakened_raw = format!("{} {cur_text}", base_c.kind);
                diagnostics.push(build_contract_weakened_warning(
                    current_source,
                    *cur_span,
                    *cur_span,
                    &base_fn.name,
                    &base_c.raw,
                    Some(&weakened_raw),
                    &base_c.raw,
                    Some(ctx_sym.clone()),
                ));
            } else {
                // Deleted (or replaced by an unrelated clause that does not imply `base_c`).
                let replacement = format!("{indent}    {}\n", base_c.raw);
                diagnostics.push(build_contract_weakened_warning(
                    current_source,
                    cur_fn.name.span,
                    ByteSpan::point(insert_offset),
                    &base_fn.name,
                    &base_c.raw,
                    None,
                    &replacement,
                    Some(ctx_sym.clone()),
                ));
            }
        }
    }

    // 2. Verify struct `invariant` clauses.
    for (struct_name, base_struct) in &baseline.structs {
        if base_struct.invariants.is_empty() {
            continue;
        }
        let Some(&cur_struct) = current_structs.get(struct_name) else {
            continue;
        };

        let cur_invs: Vec<(String, &Expr, ByteSpan)> = cur_struct
            .invariants
            .iter()
            .map(|inv| {
                let expr_text = strip_clause_prefix("invariant", &inv.raw_text);
                (expr_text, &inv.condition, inv.span)
            })
            .collect();

        let ctx_sym = ContextSymbol {
            name: base_struct.name.clone(),
            signature: base_struct.signature.clone(),
            contracts: base_struct
                .invariants
                .iter()
                .map(|c| c.raw.clone())
                .collect(),
        };

        // Insertion point for restoring a deleted invariant: right before closing `}`.
        let close_offset = find_closing_brace_line_start(current_source, cur_struct.span);
        let indent = line_indent_at(current_source, cur_struct.span.start);

        for base_inv in &base_struct.invariants {
            let preserved = cur_invs.iter().any(|(expr_text, expr, _)| {
                normalize_ws(expr_text) == normalize_ws(&base_inv.expr_text)
                    || expr_implies(expr, &base_inv.expr)
            });
            if preserved {
                continue;
            }

            if let Some((cur_text, _, cur_span)) = cur_invs.iter().find(|(_, cur_expr, _)| {
                is_tautology(cur_expr) || expr_implies(&base_inv.expr, cur_expr)
            }) {
                let weakened_raw = format!("invariant {cur_text}");
                diagnostics.push(build_contract_weakened_warning(
                    current_source,
                    *cur_span,
                    *cur_span,
                    &base_struct.name,
                    &base_inv.raw,
                    Some(&weakened_raw),
                    &base_inv.raw,
                    Some(ctx_sym.clone()),
                ));
            } else {
                let replacement = format!("{indent}    {}\n", base_inv.raw);
                diagnostics.push(build_contract_weakened_warning(
                    current_source,
                    cur_struct.name.span,
                    ByteSpan::point(close_offset),
                    &base_struct.name,
                    &base_inv.raw,
                    None,
                    &replacement,
                    Some(ctx_sym.clone()),
                ));
            }
        }
    }

    diagnostics
}

/// Tracks consecutive identical `(file, code, line)` diagnostics across MCP turns to detect
/// infinite agent retry loops (`escalation_recommended: true`).
#[derive(Clone, Debug, Default)]
pub struct RepeatErrorTracker {
    consecutive_counts: HashMap<(String, String, usize), usize>,
}

impl RepeatErrorTracker {
    /// Updates counts for the current check's diagnostics and returns `true` if ANY diagnostic
    /// has repeated at least 2 consecutive times (or is a `W9001` guardrail warning).
    pub fn record_and_should_escalate(&mut self, diagnostics: &[Diagnostic]) -> bool {
        let current_sigs: HashSet<(String, String, usize)> = diagnostics
            .iter()
            .filter_map(|d| {
                let sp = d.spans.first()?;
                Some((sp.file.clone(), d.code.clone(), sp.line))
            })
            .collect();

        let has_w9001 = diagnostics.iter().any(|d| d.code == "W9001");

        // Keep only signatures that persisted into the current check; increment their streak.
        let mut next_counts = HashMap::with_capacity(current_sigs.len());
        let mut repeated = false;
        for sig in current_sigs {
            let streak = self.consecutive_counts.get(&sig).copied().unwrap_or(0) + 1;
            if streak >= 2 {
                repeated = true;
            }
            next_counts.insert(sig, streak);
        }
        self.consecutive_counts = next_counts;

        repeated || has_w9001
    }

    /// Returns the currently active streak count for a specific `(file, code, line)` signature.
    pub fn streak(&self, file: &str, code: &str, line: usize) -> usize {
        self.consecutive_counts
            .get(&(file.to_string(), code.to_string(), line))
            .copied()
            .unwrap_or(0)
    }
}

// ============================================================================
// Lightweight Logical & Numeric Entailment for Contract Strengthening/Weakening
// ============================================================================

/// Returns `true` if expression `strong` statically entails expression `weak` (`strong => weak`).
fn expr_implies(strong: &Expr, weak: &Expr) -> bool {
    if is_tautology(weak) {
        return true;
    }
    if expr_structurally_eq(strong, weak) {
        return true;
    }

    // Conjunction elimination on LHS: `(A and B) => W` if `A => W` or `B => W`
    if let ExprKind::Binary {
        op: BinaryOp::And,
        left,
        right,
    } = &strong.kind
        && (expr_implies(left, weak) || expr_implies(right, weak))
    {
        return true;
    }

    // Conjunction introduction on RHS: `S => (A and B)` if `S => A` and `S => B`
    if let ExprKind::Binary {
        op: BinaryOp::And,
        left,
        right,
    } = &weak.kind
    {
        return expr_implies(strong, left) && expr_implies(strong, right);
    }

    // Disjunction introduction on RHS: `S => (A or B)` if `S => A` or `S => B`
    if let ExprKind::Binary {
        op: BinaryOp::Or,
        left,
        right,
    } = &weak.kind
        && (expr_implies(strong, left) || expr_implies(strong, right))
    {
        return true;
    }

    // Disjunction elimination on LHS: `(A or B) => W` if `A => W` and `B => W`
    if let ExprKind::Binary {
        op: BinaryOp::Or,
        left,
        right,
    } = &strong.kind
    {
        return expr_implies(left, weak) && expr_implies(right, weak);
    }

    // Numeric comparison entailment on identical subject expressions (e.g. `x > 0 => x >= 0`).
    if let (Some((s_lhs, s_op, s_val)), Some((w_lhs, w_op, w_val))) =
        (extract_num_cmp(strong), extract_num_cmp(weak))
        && expr_structurally_eq(s_lhs, w_lhs)
    {
        return cmp_implies(s_op, s_val, w_op, w_val);
    }

    // Same-subject non-literal relational weakening: `a > b => a >= b`, `a < b => a <= b`
    if let (
        ExprKind::Binary {
            op: s_op,
            left: sl,
            right: sr,
        },
        ExprKind::Binary {
            op: w_op,
            left: wl,
            right: wr,
        },
    ) = (&strong.kind, &weak.kind)
        && expr_structurally_eq(sl, wl)
        && expr_structurally_eq(sr, wr)
    {
        return matches!(
            (s_op, w_op),
            (BinaryOp::Gt, BinaryOp::Ge)
                | (BinaryOp::Lt, BinaryOp::Le)
                | (BinaryOp::Eq, BinaryOp::Ge | BinaryOp::Le)
        );
    }

    false
}

/// Returns `true` if `expr` is an obvious tautology (`true`, `x == x`, `1 == 1`, `not false`).
fn is_tautology(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::BoolLit(true) => true,
        ExprKind::Unary {
            op: UnaryOp::Not,
            operand,
        } => matches!(operand.kind, ExprKind::BoolLit(false)),
        ExprKind::Binary {
            op: BinaryOp::Eq | BinaryOp::Le | BinaryOp::Ge,
            left,
            right,
        } => expr_structurally_eq(left, right),
        ExprKind::Binary {
            op: BinaryOp::Or,
            left,
            right,
        } => is_tautology(left) || is_tautology(right),
        _ => false,
    }
}

fn extract_num_cmp(expr: &Expr) -> Option<(&Expr, BinaryOp, f64)> {
    let ExprKind::Binary { op, left, right } = &expr.kind else {
        return None;
    };
    if !matches!(
        op,
        BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Eq
    ) {
        return None;
    }
    if let Some(val) = eval_numeric_lit(right) {
        return Some((left.as_ref(), *op, val));
    }
    if let Some(val) = eval_numeric_lit(left) {
        let flipped = match op {
            BinaryOp::Gt => BinaryOp::Lt,
            BinaryOp::Ge => BinaryOp::Le,
            BinaryOp::Lt => BinaryOp::Gt,
            BinaryOp::Le => BinaryOp::Ge,
            BinaryOp::Eq => BinaryOp::Eq,
            _ => return None,
        };
        return Some((right.as_ref(), flipped, val));
    }
    None
}

fn eval_numeric_lit(expr: &Expr) -> Option<f64> {
    match &expr.kind {
        ExprKind::IntLit(raw) => raw.replace('_', "").parse::<i128>().ok().map(|v| v as f64),
        ExprKind::FloatLit(raw) => raw.replace('_', "").parse::<f64>().ok(),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => eval_numeric_lit(operand).map(|v| -v),
        _ => None,
    }
}

fn cmp_implies(s_op: BinaryOp, s_val: f64, w_op: BinaryOp, w_val: f64) -> bool {
    match (s_op, w_op) {
        (BinaryOp::Gt, BinaryOp::Gt) => s_val >= w_val,
        (BinaryOp::Gt, BinaryOp::Ge) => s_val >= w_val,
        (BinaryOp::Ge, BinaryOp::Ge) => s_val >= w_val,
        (BinaryOp::Ge, BinaryOp::Gt) => s_val > w_val,
        (BinaryOp::Lt, BinaryOp::Lt) => s_val <= w_val,
        (BinaryOp::Lt, BinaryOp::Le) => s_val <= w_val,
        (BinaryOp::Le, BinaryOp::Le) => s_val <= w_val,
        (BinaryOp::Le, BinaryOp::Lt) => s_val < w_val,
        (BinaryOp::Eq, BinaryOp::Eq) => (s_val - w_val).abs() <= f64::EPSILON,
        (BinaryOp::Eq, BinaryOp::Gt) => s_val > w_val,
        (BinaryOp::Eq, BinaryOp::Ge) => s_val >= w_val,
        (BinaryOp::Eq, BinaryOp::Lt) => s_val < w_val,
        (BinaryOp::Eq, BinaryOp::Le) => s_val <= w_val,
        _ => false,
    }
}

/// Span-independent structural equality on AST expressions.
fn expr_structurally_eq(a: &Expr, b: &Expr) -> bool {
    match (&a.kind, &b.kind) {
        (ExprKind::IntLit(x), ExprKind::IntLit(y)) => x.replace('_', "") == y.replace('_', ""),
        (ExprKind::FloatLit(x), ExprKind::FloatLit(y)) => x.replace('_', "") == y.replace('_', ""),
        (ExprKind::StringLit(x), ExprKind::StringLit(y)) => x == y,
        (ExprKind::BoolLit(x), ExprKind::BoolLit(y)) => x == y,
        (ExprKind::NoneLit, ExprKind::NoneLit) => true,
        (ExprKind::Ident(x), ExprKind::Ident(y)) => x.name == y.name,
        (ExprKind::Old { inner: x, .. }, ExprKind::Old { inner: y, .. }) => {
            expr_structurally_eq(x, y)
        }
        (
            ExprKind::Unary {
                op: oa,
                operand: ea,
            },
            ExprKind::Unary {
                op: ob,
                operand: eb,
            },
        ) => oa == ob && expr_structurally_eq(ea, eb),
        (
            ExprKind::Binary {
                op: oa,
                left: la,
                right: ra,
            },
            ExprKind::Binary {
                op: ob,
                left: lb,
                right: rb,
            },
        ) => oa == ob && expr_structurally_eq(la, lb) && expr_structurally_eq(ra, rb),
        (
            ExprKind::Field {
                base: ba,
                field: fa,
            },
            ExprKind::Field {
                base: bb,
                field: fb,
            },
        ) => fa.name == fb.name && expr_structurally_eq(ba, bb),
        (
            ExprKind::Index {
                base: ba,
                index: ia,
            },
            ExprKind::Index {
                base: bb,
                index: ib,
            },
        ) => expr_structurally_eq(ba, bb) && expr_structurally_eq(ia, ib),
        (
            ExprKind::Call {
                callee: ca,
                args: aa,
                ..
            },
            ExprKind::Call {
                callee: cb,
                args: ab,
                ..
            },
        ) => {
            aa.len() == ab.len()
                && expr_structurally_eq(ca, cb)
                && aa
                    .iter()
                    .zip(ab.iter())
                    .all(|(x, y)| expr_structurally_eq(x, y))
        }
        _ => false,
    }
}

fn strip_clause_prefix(kw: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix(kw)
        .map(str::trim)
        .unwrap_or(trimmed)
        .to_string()
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn format_type_name(kind: &TypeKind) -> String {
    match kind {
        TypeKind::Named { path, .. } => path
            .segments
            .iter()
            .map(|id| id.name.as_str())
            .collect::<Vec<_>>()
            .join("."),
        _ => "Self".to_string(),
    }
}

fn extract_fn_header(source: &SourceFile, f: &FnDecl) -> String {
    let end = f
        .contracts
        .first()
        .map_or(f.body.span.start, |c| c.span.start);
    let start = f.span.start.min(end);
    source
        .slice(ByteSpan::new(start, end))
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn line_start_of(source: &SourceFile, offset: usize) -> usize {
    let bytes = source.content().as_bytes();
    let mut pos = offset.min(bytes.len());
    while pos > 0 && bytes[pos - 1] != b'\n' {
        pos -= 1;
    }
    pos
}

fn line_indent_at(source: &SourceFile, offset: usize) -> String {
    let start = line_start_of(source, offset);
    let rest = &source.content()[start..];
    rest.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn find_closing_brace_line_start(source: &SourceFile, struct_span: ByteSpan) -> usize {
    let bytes = source.content().as_bytes();
    let mut pos = struct_span.end.min(bytes.len());
    while pos > struct_span.start {
        pos -= 1;
        if bytes[pos] == b'}' {
            return line_start_of(source, pos);
        }
    }
    line_start_of(source, struct_span.end)
}
