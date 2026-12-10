//! Multi-Threaded Atomic RC Auto-Promotion Pass (`kind = 00 -> 01`) for Avocet MIR
//! (Week 26, RFC-0001 §4.2).
//!
//! ## Responsibilities
//!
//! 1. **Thread-Boundary Capture Analysis**:
//!    - Scans every `task.scope(|s| ...)` `s.spawn(|| ...)` (and `task.timeout(ms, || ...)`)
//!      boundary across all functions, `impl` methods, and inline `test` blocks.
//!    - Identifies all outer-scope locals captured by the spawned closure that require Perceus
//!      heap reference counting ([`needs_rc`]). Pure stack scalars (`i64`, `f64`, `bool`) and
//!      generational arena value handles (`std.arena.Id<T>`) are skipped with zero overhead.
//!
//! 2. **Type-Specific Object-Tree Promotion Function Generation (`PromoteFnSpec`)**:
//!    - For every distinct RC-managed type `T` crossing a thread boundary — and transitively
//!      for every RC-managed child field/element/variant reachable from `T` (cycle-safe for
//!      recursive structs/enums such as `Node { val: i64, next: Node? }`) — generates a
//!      deterministic [`PromoteFnSpec`] describing the `00 -> 01` promotion function
//!      (e.g. `__avocet_promote_Node`, `__avocet_promote_list_str`).
//!
//! 3. **CFG MIR Insertion (`MirInst::PromoteAtomic`)**:
//!    - Inserts `MirInst::PromoteAtomic { place, ty, promote_fn }` into the function's CFG
//!      immediately before the `task.scope(...)` / `s.spawn(...)` / `task.timeout(...)` call
//!      for every outer-scope captured RC local.
//!    - Because this pass runs BEFORE [`crate::escape::run_escape_analysis_pass`], escape
//!      analysis treats every `PromoteAtomic` target as escaped and never strips its 8-byte
//!      Perceus header via stack promotion.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;

use avocet_diag::ByteSpan;
use avocet_hir::{
    HirEnum, HirEnumVariantKind, HirPattern, HirPatternKind, HirStruct, LocalId, LocalInfo, Ty,
};
use serde::{Deserialize, Serialize};

use crate::cfg::{MirCfgBody, MirInst, MirPlace, MirRvalue};
use crate::mir::{MirBlock, MirCallee, MirExpr, MirExprKind, MirProgram, MirStmt, MirStringPart};
use crate::perceus::needs_rc;

/// Field-level child promotion step inside a generated struct promotion function.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromoteFieldStep {
    pub field_name: String,
    pub field_index: usize,
    pub field_ty: Ty,
    pub child_promote_fn: String,
}

/// Variant-level child promotion step inside a generated enum promotion function.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromoteVariantStep {
    pub variant_name: String,
    pub tag: usize,
    pub rc_fields: Vec<PromoteFieldStep>,
}

/// Structural body of a compiler-generated `00 -> 01` atomic RC promotion function.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromoteTypeKind {
    /// Leaf heap object (e.g. `str`) whose header flips `00 -> 01` with no RC children.
    LeafHeader,
    /// User-defined `struct` with zero or more RC-managed child fields.
    Struct {
        struct_name: String,
        rc_fields: Vec<PromoteFieldStep>,
    },
    /// User-defined `enum` dispatching on tag to promote RC payload fields.
    Enum {
        enum_name: String,
        rc_variants: Vec<PromoteVariantStep>,
    },
    /// Heap list `[T]` whose header flips `00 -> 01`, then iterates elements if `T` needs RC.
    List {
        elem_ty: Ty,
        elem_promote_fn: Option<String>,
    },
    /// Heap map `{K: V}` promoting header plus any RC keys/values.
    Map {
        key_ty: Ty,
        key_promote_fn: Option<String>,
        value_ty: Ty,
        value_promote_fn: Option<String>,
    },
    /// Optional `T?` promoting inner `Some(v)` payload when `T` needs RC.
    Optional {
        inner_ty: Ty,
        inner_promote_fn: String,
    },
    /// `Result<T, E>` promoting `Ok` and/or `Err` payloads when they need RC.
    Result {
        ok_ty: Ty,
        ok_promote_fn: Option<String>,
        err_ty: Ty,
        err_promote_fn: Option<String>,
    },
    /// Tuple `(T0, T1, ...)` promoting each RC-managed element.
    Tuple { rc_elems: Vec<(usize, Ty, String)> },
    /// External/builtin heap object (e.g. `std.arena.Pool<T>`, closure frame) promoted via header.
    OpaqueHeap { type_name: String },
}

/// Compiler-generated atomic RC object-tree promotion function specification (`00 -> 01`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromoteFnSpec {
    pub fn_name: String,
    pub target_ty: Ty,
    pub kind: PromoteTypeKind,
}

impl PromoteFnSpec {
    /// Formats a deterministic textual IR dump of this generated promotion function.
    pub fn dump(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "fn {}(obj: {}) {{", self.fn_name, self.target_ty);
        let _ = writeln!(out, "  if header_kind(obj) != 00 {{ return }}");
        let _ = writeln!(out, "  header_promote_00_to_01(obj)");
        match &self.kind {
            PromoteTypeKind::LeafHeader => {
                let _ = writeln!(out, "  // leaf heap object: no RC child pointers");
            }
            PromoteTypeKind::Struct { rc_fields, .. } => {
                if rc_fields.is_empty() {
                    let _ = writeln!(out, "  // struct has no RC child fields");
                } else {
                    for f in rc_fields {
                        let _ = writeln!(
                            out,
                            "  enqueue_child(obj.{} /* #{} : {} */, {})",
                            f.field_name, f.field_index, f.field_ty, f.child_promote_fn
                        );
                    }
                }
            }
            PromoteTypeKind::Enum { rc_variants, .. } => {
                if rc_variants.is_empty() {
                    let _ = writeln!(out, "  // enum has no RC payload variants");
                } else {
                    let _ = writeln!(out, "  match tag(obj) {{");
                    for v in rc_variants {
                        let _ = writeln!(out, "    tag {} ({}) => {{", v.tag, v.variant_name);
                        for f in &v.rc_fields {
                            let _ = writeln!(
                                out,
                                "      enqueue_child(field#{} ({}: {}), {})",
                                f.field_index, f.field_name, f.field_ty, f.child_promote_fn
                            );
                        }
                        let _ = writeln!(out, "    }}");
                    }
                    let _ = writeln!(out, "    _ => {{}}");
                    let _ = writeln!(out, "  }}");
                }
            }
            PromoteTypeKind::List {
                elem_ty,
                elem_promote_fn,
            } => {
                if let Some(elem_fn) = elem_promote_fn {
                    let _ = writeln!(
                        out,
                        "  for elem in obj /* [{}] */ {{ enqueue_child(elem, {}) }}",
                        elem_ty, elem_fn
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "  // shallow list promotion: primitive elements [{}]",
                        elem_ty
                    );
                }
            }
            PromoteTypeKind::Map {
                key_promote_fn,
                value_promote_fn,
                ..
            } => {
                if let Some(kfn) = key_promote_fn {
                    let _ = writeln!(out, "  for k in keys(obj) {{ enqueue_child(k, {kfn}) }}");
                }
                if let Some(vfn) = value_promote_fn {
                    let _ = writeln!(out, "  for v in values(obj) {{ enqueue_child(v, {vfn}) }}");
                }
            }
            PromoteTypeKind::Optional {
                inner_promote_fn, ..
            } => {
                let _ = writeln!(
                    out,
                    "  if is_some(obj) {{ enqueue_child(unwrap(obj), {inner_promote_fn}) }}"
                );
            }
            PromoteTypeKind::Result {
                ok_promote_fn,
                err_promote_fn,
                ..
            } => {
                if let Some(ok_fn) = ok_promote_fn {
                    let _ = writeln!(out, "  if is_ok(obj) {{ enqueue_child(ok(obj), {ok_fn}) }}");
                }
                if let Some(err_fn) = err_promote_fn {
                    let _ = writeln!(
                        out,
                        "  if is_err(obj) {{ enqueue_child(err(obj), {err_fn}) }}"
                    );
                }
            }
            PromoteTypeKind::Tuple { rc_elems } => {
                for (idx, ty, pfn) in rc_elems {
                    let _ = writeln!(out, "  enqueue_child(obj.{idx} /* {ty} */, {pfn})");
                }
            }
            PromoteTypeKind::OpaqueHeap { type_name } => {
                let _ = writeln!(out, "  // opaque heap object ({type_name}) header promoted");
            }
        }
        let _ = writeln!(out, "}}");
        out
    }
}

/// A single RC-managed local variable promoted at a `s.spawn` / `task.timeout` boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotedCapture {
    pub local_id: LocalId,
    pub name: String,
    pub ty: Ty,
    pub promote_fn: String,
    pub defined_inside_scope: bool,
}

/// Audit record of all RC promotions emitted for one `s.spawn` or `task.timeout` site.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnBoundaryPromotion {
    pub fn_name: String,
    pub boundary_kind: String,
    pub captures: Vec<PromotedCapture>,
    pub span: ByteSpan,
}

/// Runs Week 26 automatic atomic RC promotion (`00 -> 01`) across `program`:
/// discovers all `s.spawn` / `task.timeout` captured RC objects, generates recursive
/// [`PromoteFnSpec`] promotion functions, and inserts `MirInst::PromoteAtomic` into CFGs.
pub fn run_atomic_promotion_pass(program: &mut MirProgram) {
    let structs_by_name: HashMap<String, HirStruct> = program
        .structs
        .iter()
        .map(|s| (s.name.clone(), s.clone()))
        .collect();
    let enums_by_name: HashMap<String, HirEnum> = program
        .enums
        .iter()
        .map(|e| (e.name.clone(), e.clone()))
        .collect();

    let mut generator = PromoteFnGenerator::new(&structs_by_name, &enums_by_name);
    let mut all_boundaries = Vec::new();

    for f in &mut program.functions {
        process_body(
            &f.cfg.name.clone(),
            &f.body,
            &f.locals,
            &mut f.cfg,
            &mut generator,
            &mut all_boundaries,
        );
    }

    for imp in &mut program.impls {
        for m in &mut imp.methods {
            process_body(
                &m.cfg.name.clone(),
                &m.body,
                &m.locals,
                &mut m.cfg,
                &mut generator,
                &mut all_boundaries,
            );
        }
    }

    for t in &mut program.tests {
        let name = format!("test::{}", t.name);
        process_body(
            &name,
            &t.body,
            &t.locals,
            &mut t.cfg,
            &mut generator,
            &mut all_boundaries,
        );
    }

    program.promote_fns = generator.finish();
    program.spawn_promotions = all_boundaries;
}

/// Returns the deterministic canonical promotion function symbol name for `ty`.
pub fn promote_fn_name_for_ty(ty: &Ty) -> String {
    format!("__avocet_promote_{}", mangle_ty_name(ty))
}

fn mangle_ty_name(ty: &Ty) -> String {
    match ty {
        Ty::Str => "str".to_string(),
        Ty::I8 => "i8".to_string(),
        Ty::I16 => "i16".to_string(),
        Ty::I32 => "i32".to_string(),
        Ty::I64 => "i64".to_string(),
        Ty::U8 => "u8".to_string(),
        Ty::U16 => "u16".to_string(),
        Ty::U32 => "u32".to_string(),
        Ty::U64 => "u64".to_string(),
        Ty::F32 => "f32".to_string(),
        Ty::F64 => "f64".to_string(),
        Ty::Bool => "bool".to_string(),
        Ty::Unit => "unit".to_string(),
        Ty::Error => "err".to_string(),
        Ty::List(inner) => format!("list_{}", mangle_ty_name(inner)),
        Ty::Map { key, value } => format!("map_{}_{}", mangle_ty_name(key), mangle_ty_name(value)),
        Ty::Optional(inner) => format!("opt_{}", mangle_ty_name(inner)),
        Ty::Result { ok, err } => format!("res_{}_{}", mangle_ty_name(ok), mangle_ty_name(err)),
        Ty::Tuple(elems) => {
            let parts: Vec<String> = elems.iter().map(mangle_ty_name).collect();
            format!("tup_{}", parts.join("_"))
        }
        Ty::Named { name, args } => {
            let clean = name.replace('.', "_");
            if args.is_empty() {
                clean
            } else {
                let parts: Vec<String> = args.iter().map(mangle_ty_name).collect();
                format!("{clean}_{}", parts.join("_"))
            }
        }
        Ty::Fn { .. } => "closure".to_string(),
    }
}

struct PromoteFnGenerator<'a> {
    structs: &'a HashMap<String, HirStruct>,
    enums: &'a HashMap<String, HirEnum>,
    generated: BTreeMap<String, PromoteFnSpec>,
    in_progress: HashSet<String>,
}

impl<'a> PromoteFnGenerator<'a> {
    fn new(structs: &'a HashMap<String, HirStruct>, enums: &'a HashMap<String, HirEnum>) -> Self {
        Self {
            structs,
            enums,
            generated: BTreeMap::new(),
            in_progress: HashSet::new(),
        }
    }

    /// Ensures a [`PromoteFnSpec`] exists for `ty` and all transitively reachable RC child types.
    /// Returns the generated promotion function name.
    fn ensure_promote_fn(&mut self, ty: &Ty) -> String {
        let fn_name = promote_fn_name_for_ty(ty);
        if self.generated.contains_key(&fn_name) || self.in_progress.contains(&fn_name) {
            return fn_name;
        }
        self.in_progress.insert(fn_name.clone());

        let kind = match ty {
            Ty::Str => PromoteTypeKind::LeafHeader,
            Ty::List(elem_ty) => {
                let elem_promote_fn = if needs_rc(elem_ty) {
                    Some(self.ensure_promote_fn(elem_ty))
                } else {
                    None
                };
                PromoteTypeKind::List {
                    elem_ty: elem_ty.as_ref().clone(),
                    elem_promote_fn,
                }
            }
            Ty::Map { key, value } => {
                let key_promote_fn = if needs_rc(key) {
                    Some(self.ensure_promote_fn(key))
                } else {
                    None
                };
                let value_promote_fn = if needs_rc(value) {
                    Some(self.ensure_promote_fn(value))
                } else {
                    None
                };
                PromoteTypeKind::Map {
                    key_ty: key.as_ref().clone(),
                    key_promote_fn,
                    value_ty: value.as_ref().clone(),
                    value_promote_fn,
                }
            }
            Ty::Optional(inner) => {
                let inner_promote_fn = self.ensure_promote_fn(inner);
                PromoteTypeKind::Optional {
                    inner_ty: inner.as_ref().clone(),
                    inner_promote_fn,
                }
            }
            Ty::Result { ok, err } => {
                let ok_promote_fn = if needs_rc(ok) {
                    Some(self.ensure_promote_fn(ok))
                } else {
                    None
                };
                let err_promote_fn = if needs_rc(err) {
                    Some(self.ensure_promote_fn(err))
                } else {
                    None
                };
                PromoteTypeKind::Result {
                    ok_ty: ok.as_ref().clone(),
                    ok_promote_fn,
                    err_ty: err.as_ref().clone(),
                    err_promote_fn,
                }
            }
            Ty::Tuple(elems) => {
                let mut rc_elems = Vec::new();
                for (idx, elem_ty) in elems.iter().enumerate() {
                    if needs_rc(elem_ty) {
                        let pfn = self.ensure_promote_fn(elem_ty);
                        rc_elems.push((idx, elem_ty.clone(), pfn));
                    }
                }
                PromoteTypeKind::Tuple { rc_elems }
            }
            Ty::Named { name, args } => {
                if let Some(sdef) = self.structs.get(name) {
                    let subst: HashMap<String, Ty> = sdef
                        .generic_params
                        .iter()
                        .cloned()
                        .zip(args.iter().cloned())
                        .collect();
                    let mut rc_fields = Vec::new();
                    for (field_index, field) in sdef.fields.iter().enumerate() {
                        let concrete_ty = field.ty.substitute(&subst);
                        if needs_rc(&concrete_ty) {
                            let child_promote_fn = self.ensure_promote_fn(&concrete_ty);
                            rc_fields.push(PromoteFieldStep {
                                field_name: field.name.clone(),
                                field_index,
                                field_ty: concrete_ty,
                                child_promote_fn,
                            });
                        }
                    }
                    PromoteTypeKind::Struct {
                        struct_name: name.clone(),
                        rc_fields,
                    }
                } else if let Some(edef) = self.enums.get(name) {
                    let subst: HashMap<String, Ty> = edef
                        .generic_params
                        .iter()
                        .cloned()
                        .zip(args.iter().cloned())
                        .collect();
                    let mut rc_variants = Vec::new();
                    for (tag, variant) in edef.variants.iter().enumerate() {
                        let mut rc_fields = Vec::new();
                        match &variant.kind {
                            HirEnumVariantKind::Unit => {}
                            HirEnumVariantKind::Tuple(tys) => {
                                for (idx, vty) in tys.iter().enumerate() {
                                    let concrete_ty = vty.substitute(&subst);
                                    if needs_rc(&concrete_ty) {
                                        let child_promote_fn = self.ensure_promote_fn(&concrete_ty);
                                        rc_fields.push(PromoteFieldStep {
                                            field_name: format!("_{idx}"),
                                            field_index: idx,
                                            field_ty: concrete_ty,
                                            child_promote_fn,
                                        });
                                    }
                                }
                            }
                            HirEnumVariantKind::Struct(fields) => {
                                for (idx, field) in fields.iter().enumerate() {
                                    let concrete_ty = field.ty.substitute(&subst);
                                    if needs_rc(&concrete_ty) {
                                        let child_promote_fn = self.ensure_promote_fn(&concrete_ty);
                                        rc_fields.push(PromoteFieldStep {
                                            field_name: field.name.clone(),
                                            field_index: idx,
                                            field_ty: concrete_ty,
                                            child_promote_fn,
                                        });
                                    }
                                }
                            }
                        }
                        if !rc_fields.is_empty() {
                            rc_variants.push(PromoteVariantStep {
                                variant_name: variant.name.clone(),
                                tag,
                                rc_fields,
                            });
                        }
                    }
                    PromoteTypeKind::Enum {
                        enum_name: name.clone(),
                        rc_variants,
                    }
                } else {
                    PromoteTypeKind::OpaqueHeap {
                        type_name: name.clone(),
                    }
                }
            }
            other => PromoteTypeKind::OpaqueHeap {
                type_name: other.to_string(),
            },
        };

        self.in_progress.remove(&fn_name);
        self.generated.insert(
            fn_name.clone(),
            PromoteFnSpec {
                fn_name: fn_name.clone(),
                target_ty: ty.clone(),
                kind,
            },
        );
        fn_name
    }

    fn finish(self) -> Vec<PromoteFnSpec> {
        self.generated.into_values().collect()
    }
}

/// Information collected about a single `task.scope` / `s.spawn` / `task.timeout` site in a body.
struct DiscoveredBoundary {
    boundary_kind: &'static str,
    span: ByteSpan,
    enclosing_scope_span: Option<ByteSpan>,
    captured_rc_locals: Vec<(LocalId, bool)>, // (local_id, defined_inside_scope)
}

fn process_body(
    fn_name: &str,
    body: &MirBlock,
    locals: &[LocalInfo],
    cfg: &mut MirCfgBody,
    generator: &mut PromoteFnGenerator<'_>,
    all_boundaries: &mut Vec<SpawnBoundaryPromotion>,
) {
    let mut finder = BoundaryFinder {
        locals,
        scope_locals: HashSet::new(),
        active_scope_span: None,
        boundaries: Vec::new(),
    };
    finder.walk_block(body);

    if finder.boundaries.is_empty() {
        return;
    }

    // Group CFG `PromoteAtomic` insertions by target call span (either enclosing `task.scope`
    // call span for spawns inside a scope closure, or direct `s.spawn` / `task.timeout` span).
    let mut cfg_promotions_by_span: HashMap<ByteSpan, Vec<(LocalId, String, Ty, String)>> =
        HashMap::new();

    for boundary in finder.boundaries {
        let mut captures = Vec::new();
        for (local_id, defined_inside_scope) in boundary.captured_rc_locals {
            let Some(info) = locals.get(local_id.0) else {
                continue;
            };
            let promote_fn = generator.ensure_promote_fn(&info.ty);
            captures.push(PromotedCapture {
                local_id,
                name: info.name.clone(),
                ty: info.ty.clone(),
                promote_fn: promote_fn.clone(),
                defined_inside_scope,
            });
            if !defined_inside_scope {
                let target_span = boundary.enclosing_scope_span.unwrap_or(boundary.span);
                let list = cfg_promotions_by_span.entry(target_span).or_default();
                if !list.iter().any(|(id, _, _, _)| *id == local_id) {
                    list.push((local_id, info.name.clone(), info.ty.clone(), promote_fn));
                }
            }
        }
        all_boundaries.push(SpawnBoundaryPromotion {
            fn_name: fn_name.to_string(),
            boundary_kind: boundary.boundary_kind.to_string(),
            captures,
            span: boundary.span,
        });
    }

    if cfg_promotions_by_span.is_empty() {
        return;
    }

    // Insert `MirInst::PromoteAtomic` right before the matching `task.scope` / `s.spawn` /
    // `task.timeout` instruction in the CFG.
    for bb in &mut cfg.blocks {
        let mut new_insts = Vec::with_capacity(bb.insts.len());
        for inst in std::mem::take(&mut bb.insts) {
            let call_span = match &inst {
                MirInst::Assign {
                    rvalue: MirRvalue::Call { callee, .. },
                    span,
                    ..
                }
                | MirInst::Eval {
                    rvalue: MirRvalue::Call { callee, .. },
                    span,
                } if callee == "task.scope"
                    || callee == "task.timeout"
                    || callee == ".spawn"
                    || callee.ends_with(".spawn") =>
                {
                    Some(*span)
                }
                _ => None,
            };

            if let Some(span) = call_span
                && let Some(promotes) = cfg_promotions_by_span.remove(&span)
            {
                for (id, name, ty, promote_fn) in promotes {
                    new_insts.push(MirInst::PromoteAtomic {
                        place: MirPlace::Local { id, name },
                        ty,
                        promote_fn,
                    });
                }
            }
            new_insts.push(inst);
        }
        bb.insts = new_insts;
    }
}

struct BoundaryFinder<'a> {
    locals: &'a [LocalInfo],
    scope_locals: HashSet<LocalId>,
    active_scope_span: Option<ByteSpan>,
    boundaries: Vec<DiscoveredBoundary>,
}

impl BoundaryFinder<'_> {
    fn walk_block(&mut self, block: &MirBlock) {
        for stmt in &block.stmts {
            self.walk_stmt(stmt);
        }
        if let Some(tail) = &block.tail_expr {
            self.walk_expr(tail);
        }
    }

    fn walk_stmt(&mut self, stmt: &MirStmt) {
        match stmt {
            MirStmt::Let {
                local_id, value, ..
            } => {
                self.walk_expr(value);
                if self.active_scope_span.is_some() {
                    self.scope_locals.insert(*local_id);
                }
            }
            MirStmt::Const(_) => {}
            MirStmt::Assign { target, value, .. } => {
                self.walk_expr(target);
                self.walk_expr(value);
            }
            MirStmt::Return { value, .. } => {
                if let Some(v) = value {
                    self.walk_expr(v);
                }
            }
            MirStmt::Assert {
                condition, message, ..
            } => {
                self.walk_expr(condition);
                if let Some(m) = message {
                    self.walk_expr(m);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                self.walk_expr(condition);
                self.walk_block(body);
            }
            MirStmt::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                self.walk_expr(iterable);
                if self.active_scope_span.is_some() {
                    collect_pattern_locals(pattern, &mut self.scope_locals);
                }
                self.walk_block(body);
            }
            MirStmt::Defer { body, .. } | MirStmt::Expr(body) => self.walk_expr(body),
        }
    }

    fn walk_expr(&mut self, expr: &MirExpr) {
        match &expr.kind {
            MirExprKind::Call { callee, args } => {
                // Case 1: `task.scope(|s| ...)`
                if matches!(
                    callee,
                    MirCallee::ImportedFunction { module, name }
                        if module == "task" && name == "scope"
                ) {
                    let prev_scope_span = self.active_scope_span;
                    let prev_scope_locals = self.scope_locals.clone();
                    // Outermost `task.scope` span is the CFG call anchor.
                    if self.active_scope_span.is_none() {
                        self.active_scope_span = Some(expr.span);
                    }
                    for arg in args {
                        if let MirExprKind::Lambda { params, body } = &arg.expr.kind {
                            for p in params {
                                self.scope_locals.insert(p.local_id);
                            }
                            self.walk_expr(body);
                        } else {
                            self.walk_expr(&arg.expr);
                        }
                    }
                    self.active_scope_span = prev_scope_span;
                    self.scope_locals = prev_scope_locals;
                    return;
                }

                // Case 2: `s.spawn(|| ...)`
                if let MirCallee::Method {
                    receiver, method, ..
                } = callee
                    && method == "spawn"
                    && matches!(&receiver.ty, Ty::Named { name, .. } if name == "TaskScope")
                {
                    self.walk_expr(receiver);
                    if let Some(arg0) = args.first() {
                        let captures = self.collect_rc_captures(&arg0.expr);
                        self.boundaries.push(DiscoveredBoundary {
                            boundary_kind: "task.scope.spawn",
                            span: expr.span,
                            enclosing_scope_span: self.active_scope_span,
                            captured_rc_locals: captures,
                        });
                    }
                    for arg in args {
                        self.walk_expr(&arg.expr);
                    }
                    return;
                }

                // Case 3: `task.timeout(ms, || ...)`
                if matches!(
                    callee,
                    MirCallee::ImportedFunction { module, name }
                        if module == "task" && name == "timeout"
                ) {
                    if let Some(arg1) = args.get(1) {
                        let captures = self.collect_rc_captures(&arg1.expr);
                        if !captures.is_empty() {
                            self.boundaries.push(DiscoveredBoundary {
                                boundary_kind: "task.timeout",
                                span: expr.span,
                                enclosing_scope_span: self.active_scope_span,
                                captured_rc_locals: captures,
                            });
                        }
                    }
                    for arg in args {
                        self.walk_expr(&arg.expr);
                    }
                    return;
                }

                match callee {
                    MirCallee::Method { receiver, .. } => self.walk_expr(receiver),
                    MirCallee::Dynamic(inner) => self.walk_expr(inner),
                    _ => {}
                }
                for arg in args {
                    self.walk_expr(&arg.expr);
                }
            }
            MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => self.walk_block(b),
            MirExprKind::Lambda { body, .. } => self.walk_expr(body),
            MirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.walk_expr(condition);
                self.walk_block(then_branch);
                if let Some(eb) = else_branch {
                    self.walk_expr(eb);
                }
            }
            MirExprKind::Match { scrutinee, arms } => {
                self.walk_expr(scrutinee);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.walk_expr(g);
                    }
                    self.walk_expr(&arm.body);
                }
            }
            MirExprKind::Unary { operand, .. }
            | MirExprKind::Try(operand)
            | MirExprKind::Field { base: operand, .. }
            | MirExprKind::Old { inner: operand, .. } => self.walk_expr(operand),
            MirExprKind::Binary { left, right, .. }
            | MirExprKind::Index {
                base: left,
                index: right,
            } => {
                self.walk_expr(left);
                self.walk_expr(right);
            }
            MirExprKind::ListLit(elems) | MirExprKind::TupleLit(elems) => {
                for e in elems {
                    self.walk_expr(e);
                }
            }
            MirExprKind::MapLit(entries) => {
                for e in entries {
                    self.walk_expr(&e.key);
                    self.walk_expr(&e.value);
                }
            }
            MirExprKind::StructLit { fields, .. } => {
                for f in fields {
                    self.walk_expr(&f.value);
                }
            }
            MirExprKind::StringInterp(parts) => {
                for p in parts {
                    if let MirStringPart::Expr { expr: inner, .. } = p {
                        self.walk_expr(inner);
                    }
                }
            }
            MirExprKind::IntLit(_)
            | MirExprKind::FloatLit(_)
            | MirExprKind::StringLit(_)
            | MirExprKind::BoolLit(_)
            | MirExprKind::NoneLit
            | MirExprKind::Local(_)
            | MirExprKind::ConstRef { .. }
            | MirExprKind::FnRef(_)
            | MirExprKind::ResultRef
            | MirExprKind::EnumVariant { .. }
            | MirExprKind::Error => {}
        }
    }

    /// Computes all free RC-managed outer locals captured by `closure_expr`.
    fn collect_rc_captures(&self, closure_expr: &MirExpr) -> Vec<(LocalId, bool)> {
        let mut defined_inside = HashSet::new();
        let mut referenced = BTreeSet::new();
        match &closure_expr.kind {
            MirExprKind::Lambda { params, body } => {
                for p in params {
                    defined_inside.insert(p.local_id);
                }
                collect_expr_local_uses(body, &mut defined_inside, &mut referenced);
            }
            _ => {
                collect_expr_local_uses(closure_expr, &mut defined_inside, &mut referenced);
            }
        }

        let mut captures = Vec::new();
        for id_raw in referenced {
            let id = LocalId(id_raw);
            if defined_inside.contains(&id) {
                continue;
            }
            let Some(info) = self.locals.get(id.0) else {
                continue;
            };
            // Skip `TaskScope` handle itself and any non-RC scalar / `std.arena.Id<T>`.
            if matches!(&info.ty, Ty::Named { name, .. } if name == "TaskScope") {
                continue;
            }
            if !needs_rc(&info.ty) {
                continue;
            }
            let defined_inside_scope = self.scope_locals.contains(&id);
            captures.push((id, defined_inside_scope));
        }
        captures
    }
}

fn collect_pattern_locals(pat: &HirPattern, defined: &mut HashSet<LocalId>) {
    match &pat.kind {
        HirPatternKind::Binding(local_id) => {
            defined.insert(*local_id);
        }
        HirPatternKind::Tuple(pats) => {
            for p in pats {
                collect_pattern_locals(p, defined);
            }
        }
        HirPatternKind::Some(inner) | HirPatternKind::Ok(inner) | HirPatternKind::Err(inner) => {
            collect_pattern_locals(inner, defined);
        }
        HirPatternKind::EnumVariant { args, .. } => {
            for p in args {
                collect_pattern_locals(p, defined);
            }
        }
        HirPatternKind::StructVariant { fields, .. } => {
            for (_, p) in fields {
                collect_pattern_locals(p, defined);
            }
        }
        HirPatternKind::Wildcard
        | HirPatternKind::IntLit(_)
        | HirPatternKind::FloatLit(_)
        | HirPatternKind::StringLit(_)
        | HirPatternKind::BoolLit(_)
        | HirPatternKind::NoneLit
        | HirPatternKind::Error => {}
    }
}

pub(crate) fn collect_block_local_uses(
    block: &MirBlock,
    defined_inside: &mut HashSet<LocalId>,
    referenced: &mut BTreeSet<usize>,
) {
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let {
                local_id, value, ..
            } => {
                collect_expr_local_uses(value, defined_inside, referenced);
                defined_inside.insert(*local_id);
            }
            MirStmt::Const(_) => {}
            MirStmt::Assign { target, value, .. } => {
                collect_expr_local_uses(target, defined_inside, referenced);
                collect_expr_local_uses(value, defined_inside, referenced);
            }
            MirStmt::Return { value, .. } => {
                if let Some(v) = value {
                    collect_expr_local_uses(v, defined_inside, referenced);
                }
            }
            MirStmt::Assert {
                condition, message, ..
            } => {
                collect_expr_local_uses(condition, defined_inside, referenced);
                if let Some(m) = message {
                    collect_expr_local_uses(m, defined_inside, referenced);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                collect_expr_local_uses(condition, defined_inside, referenced);
                collect_block_local_uses(body, defined_inside, referenced);
            }
            MirStmt::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                collect_expr_local_uses(iterable, defined_inside, referenced);
                collect_pattern_locals(pattern, defined_inside);
                collect_block_local_uses(body, defined_inside, referenced);
            }
            MirStmt::Defer { body, .. } | MirStmt::Expr(body) => {
                collect_expr_local_uses(body, defined_inside, referenced);
            }
        }
    }
    if let Some(tail) = &block.tail_expr {
        collect_expr_local_uses(tail, defined_inside, referenced);
    }
}

pub(crate) fn collect_expr_local_uses(
    expr: &MirExpr,
    defined_inside: &mut HashSet<LocalId>,
    referenced: &mut BTreeSet<usize>,
) {
    match &expr.kind {
        MirExprKind::Local(id) => {
            if !defined_inside.contains(id) {
                referenced.insert(id.0);
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
            collect_block_local_uses(b, defined_inside, referenced);
        }
        MirExprKind::Lambda { params, body } => {
            for p in params {
                defined_inside.insert(p.local_id);
            }
            collect_expr_local_uses(body, defined_inside, referenced);
        }
        MirExprKind::Call { callee, args } => {
            match callee {
                MirCallee::Method { receiver, .. } => {
                    collect_expr_local_uses(receiver, defined_inside, referenced);
                }
                MirCallee::Dynamic(inner) => {
                    collect_expr_local_uses(inner, defined_inside, referenced);
                }
                _ => {}
            }
            for arg in args {
                collect_expr_local_uses(&arg.expr, defined_inside, referenced);
            }
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_expr_local_uses(condition, defined_inside, referenced);
            collect_block_local_uses(then_branch, defined_inside, referenced);
            if let Some(eb) = else_branch {
                collect_expr_local_uses(eb, defined_inside, referenced);
            }
        }
        MirExprKind::Match { scrutinee, arms } => {
            collect_expr_local_uses(scrutinee, defined_inside, referenced);
            for arm in arms {
                collect_pattern_locals(&arm.pattern, defined_inside);
                if let Some(g) = &arm.guard {
                    collect_expr_local_uses(g, defined_inside, referenced);
                }
                collect_expr_local_uses(&arm.body, defined_inside, referenced);
            }
        }
        MirExprKind::Unary { operand, .. }
        | MirExprKind::Try(operand)
        | MirExprKind::Field { base: operand, .. }
        | MirExprKind::Old { inner: operand, .. } => {
            collect_expr_local_uses(operand, defined_inside, referenced);
        }
        MirExprKind::Binary { left, right, .. }
        | MirExprKind::Index {
            base: left,
            index: right,
        } => {
            collect_expr_local_uses(left, defined_inside, referenced);
            collect_expr_local_uses(right, defined_inside, referenced);
        }
        MirExprKind::ListLit(elems) | MirExprKind::TupleLit(elems) => {
            for e in elems {
                collect_expr_local_uses(e, defined_inside, referenced);
            }
        }
        MirExprKind::MapLit(entries) => {
            for e in entries {
                collect_expr_local_uses(&e.key, defined_inside, referenced);
                collect_expr_local_uses(&e.value, defined_inside, referenced);
            }
        }
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                collect_expr_local_uses(&f.value, defined_inside, referenced);
            }
        }
        MirExprKind::StringInterp(parts) => {
            for p in parts {
                if let MirStringPart::Expr { expr: inner, .. } = p {
                    collect_expr_local_uses(inner, defined_inside, referenced);
                }
            }
        }
        MirExprKind::IntLit(_)
        | MirExprKind::FloatLit(_)
        | MirExprKind::StringLit(_)
        | MirExprKind::BoolLit(_)
        | MirExprKind::NoneLit
        | MirExprKind::ConstRef { .. }
        | MirExprKind::FnRef(_)
        | MirExprKind::ResultRef
        | MirExprKind::EnumVariant { .. }
        | MirExprKind::Error => {}
    }
}
