use std::collections::HashMap;

use avocet_diag::{
    ByteSpan, Diagnostic, ImmutableBindingPatchSite, SourceFile, build_aliasing_violation,
    build_immutability_violation, build_path_aliasing_violation, build_reference_escape_violation,
};
use avocet_hir::{
    BindingOrigin, FnSig, HirBlock, HirCallee, HirEnumVariantKind, HirExpr, HirExprKind,
    HirProgram, HirStmt, HirStringPart, HirStruct, LocalInfo,
};

use crate::aliasing::{
    AccessPath, AliasRelation, collect_const_index_values, find_escaping_mut_captures,
    find_second_class_ref_type,
};
use crate::cfg_builder::CfgLoweringContext;
use crate::mir::{
    MirBlock, MirCallArg, MirCallee, MirExpr, MirExprKind, MirFn, MirImpl, MirMapEntry,
    MirMatchArm, MirProgram, MirStmt, MirStringPart, MirStructLitField, MirTest, RootPlace,
};

pub(crate) struct MirBuilder<'a> {
    source: &'a SourceFile,
    fn_sigs: Vec<FnSig>,
    structs: &'a [HirStruct],
    const_indices: HashMap<String, String>,
    current_fn_ret_has_ref: bool,
    pub(crate) diagnostics: Vec<Diagnostic>,
}

impl<'a> MirBuilder<'a> {
    pub(crate) fn new(source: &'a SourceFile, hir: &'a HirProgram) -> Self {
        let fn_sigs = hir.functions.iter().map(|f| f.sig.clone()).collect();
        let const_indices = collect_const_index_values(&hir.consts);
        Self {
            source,
            fn_sigs,
            structs: &hir.structs,
            const_indices,
            current_fn_ret_has_ref: false,
            diagnostics: Vec::new(),
        }
    }

    pub(crate) fn lower_and_verify(&mut self, hir: &HirProgram) -> MirProgram {
        // Week 16: Enforce MVS second-class reference storage ban on structs and enums.
        self.verify_second_class_ref_declarations(hir);

        let cfg_ctx = CfgLoweringContext::new(
            self.source,
            &self.fn_sigs,
            &hir.structs,
            &hir.enums,
            (&hir.imported_structs, &hir.imported_enums),
        );

        let mut functions = Vec::with_capacity(hir.functions.len());
        for f in &hir.functions {
            self.current_fn_ret_has_ref = self.check_fn_return_type_escape(&f.sig);
            let body = self.lower_block(&f.body, &f.locals);
            self.check_escaping_tail_expr(&body, &f.locals);
            self.current_fn_ret_has_ref = false;
            let cfg =
                cfg_ctx.build_fn_cfg(f.sig.name.clone(), &f.sig, &f.locals, &f.contracts, &body);
            functions.push(MirFn {
                sig: f.sig.clone(),
                locals: f.locals.clone(),
                contracts: f.contracts.clone(),
                body,
                cfg,
                async_sm: None,
            });
        }

        let mut impls = Vec::with_capacity(hir.impls.len());
        for imp in &hir.impls {
            let mut methods = Vec::with_capacity(imp.methods.len());
            for m in &imp.methods {
                self.current_fn_ret_has_ref = self.check_fn_return_type_escape(&m.sig);
                let body = self.lower_block(&m.body, &m.locals);
                self.check_escaping_tail_expr(&body, &m.locals);
                self.current_fn_ret_has_ref = false;
                let qualified_name = match &imp.trait_name {
                    Some(tr) => format!("<{} as {}>.{}", imp.target_type, tr, m.sig.name),
                    None => format!("{}.{}", imp.target_type, m.sig.name),
                };
                let cfg =
                    cfg_ctx.build_fn_cfg(qualified_name, &m.sig, &m.locals, &m.contracts, &body);
                methods.push(MirFn {
                    sig: m.sig.clone(),
                    locals: m.locals.clone(),
                    contracts: m.contracts.clone(),
                    body,
                    cfg,
                    async_sm: None,
                });
            }
            impls.push(MirImpl {
                generic_params: imp.generic_params.clone(),
                trait_id: imp.trait_id,
                trait_name: imp.trait_name.clone(),
                target_type: imp.target_type.clone(),
                methods,
                span: imp.span,
            });
        }

        let mut tests = Vec::with_capacity(hir.tests.len());
        for t in &hir.tests {
            let body = self.lower_block(&t.body, &t.locals);
            let cfg = cfg_ctx.build_test_cfg(&t.name, &t.locals, &body);
            tests.push(MirTest {
                name: t.name.clone(),
                locals: t.locals.clone(),
                body,
                cfg,
                span: t.span,
            });
        }

        MirProgram {
            imports: hir.imports.clone(),
            consts: hir.consts.clone(),
            structs: hir.structs.clone(),
            enums: hir.enums.clone(),
            traits: hir.traits.clone(),
            impls,
            functions,
            tests,
            promote_fns: Vec::new(),
            spawn_promotions: Vec::new(),
            inlining_stats: crate::inline::InliningStats::default(),
            imported_structs: hir.imported_structs.clone(),
            imported_enums: hir.imported_enums.clone(),
            owned_imports: Default::default(),
        }
    }

    fn lower_block(&mut self, block: &HirBlock, locals: &[LocalInfo]) -> MirBlock {
        let stmts = block
            .stmts
            .iter()
            .map(|s| self.lower_stmt(s, locals))
            .collect();
        let tail_expr = block
            .tail_expr
            .as_deref()
            .map(|e| Box::new(self.lower_expr(e, locals)));
        MirBlock {
            stmts,
            tail_expr,
            ty: block.ty.clone(),
            span: block.span,
        }
    }

    fn lower_stmt(&mut self, stmt: &HirStmt, locals: &[LocalInfo]) -> MirStmt {
        match stmt {
            HirStmt::Let {
                local_id,
                value,
                span,
            } => MirStmt::Let {
                local_id: *local_id,
                value: self.lower_expr(value, locals),
                span: *span,
            },
            HirStmt::Const(c) => {
                if let HirExprKind::IntLit(v) = &c.value.kind {
                    let cleaned: String = v.chars().filter(|&ch| ch != '_').collect();
                    self.const_indices.insert(c.name.clone(), cleaned);
                } else if let HirExprKind::StringLit(s) = &c.value.kind {
                    self.const_indices.insert(c.name.clone(), format!("{s:?}"));
                }
                MirStmt::Const(c.clone())
            }
            HirStmt::Assign {
                target,
                op,
                value,
                span,
            } => {
                let mir_target = self.lower_expr(target, locals);
                let mir_value = self.lower_expr(value, locals);
                self.check_assign_mutability(&mir_target, *span, locals);
                MirStmt::Assign {
                    target: mir_target,
                    op: *op,
                    value: mir_value,
                    span: *span,
                }
            }
            HirStmt::Return { value, span } => {
                let mir_val = value.as_ref().map(|v| self.lower_expr(v, locals));
                if let Some(ref val) = mir_val {
                    self.check_escaping_return_value(val, locals);
                }
                MirStmt::Return {
                    value: mir_val,
                    span: *span,
                }
            }
            HirStmt::Assert {
                condition,
                message,
                span,
            } => MirStmt::Assert {
                condition: self.lower_expr(condition, locals),
                message: message.as_ref().map(|m| self.lower_expr(m, locals)),
                span: *span,
            },
            HirStmt::While {
                condition,
                body,
                span,
            } => MirStmt::While {
                condition: self.lower_expr(condition, locals),
                body: self.lower_block(body, locals),
                span: *span,
            },
            HirStmt::For {
                pattern,
                iterable,
                body,
                span,
            } => MirStmt::For {
                pattern: pattern.clone(),
                iterable: self.lower_expr(iterable, locals),
                body: self.lower_block(body, locals),
                span: *span,
            },
            HirStmt::Defer { body, span } => MirStmt::Defer {
                body: self.lower_expr(body, locals),
                span: *span,
            },
            HirStmt::Expr(e) => MirStmt::Expr(self.lower_expr(e, locals)),
        }
    }

    fn lower_expr(&mut self, expr: &HirExpr, locals: &[LocalInfo]) -> MirExpr {
        let kind = match &expr.kind {
            HirExprKind::IntLit(v) => MirExprKind::IntLit(v.clone()),
            HirExprKind::FloatLit(v) => MirExprKind::FloatLit(v.clone()),
            HirExprKind::StringLit(v) => MirExprKind::StringLit(v.clone()),
            HirExprKind::StringInterp(parts) => MirExprKind::StringInterp(
                parts
                    .iter()
                    .map(|p| match p {
                        HirStringPart::Literal(lit) => MirStringPart::Literal(lit.clone()),
                        HirStringPart::Expr {
                            expr,
                            format_spec,
                            span,
                        } => MirStringPart::Expr {
                            expr: Box::new(self.lower_expr(expr, locals)),
                            format_spec: format_spec.clone(),
                            span: *span,
                        },
                    })
                    .collect(),
            ),
            HirExprKind::BoolLit(b) => MirExprKind::BoolLit(*b),
            HirExprKind::NoneLit => MirExprKind::NoneLit,
            HirExprKind::Local(id) => MirExprKind::Local(*id),
            HirExprKind::ConstRef { name, decl_span } => MirExprKind::ConstRef {
                name: name.clone(),
                decl_span: *decl_span,
            },
            HirExprKind::FnRef(id) => MirExprKind::FnRef(*id),
            HirExprKind::ResultRef => MirExprKind::ResultRef,
            HirExprKind::ListLit(elems) => {
                MirExprKind::ListLit(elems.iter().map(|e| self.lower_expr(e, locals)).collect())
            }
            HirExprKind::MapLit(entries) => MirExprKind::MapLit(
                entries
                    .iter()
                    .map(|e| MirMapEntry {
                        key: self.lower_expr(&e.key, locals),
                        value: self.lower_expr(&e.value, locals),
                        span: e.span,
                    })
                    .collect(),
            ),
            HirExprKind::TupleLit(elems) => {
                MirExprKind::TupleLit(elems.iter().map(|e| self.lower_expr(e, locals)).collect())
            }
            HirExprKind::StructLit {
                struct_id,
                enum_variant,
                fields,
            } => {
                let mir_fields: Vec<MirStructLitField> = fields
                    .iter()
                    .map(|f| MirStructLitField {
                        name: f.name.clone(),
                        value: self.lower_expr(&f.value, locals),
                        span: f.span,
                    })
                    .collect();
                self.check_struct_lit_reference_escape(*struct_id, &mir_fields, locals);
                MirExprKind::StructLit {
                    struct_id: *struct_id,
                    enum_variant: enum_variant.clone(),
                    fields: mir_fields,
                }
            }
            HirExprKind::EnumVariant { enum_id, variant } => MirExprKind::EnumVariant {
                enum_id: *enum_id,
                variant: variant.clone(),
            },
            HirExprKind::Lambda { params, body } => MirExprKind::Lambda {
                params: params.clone(),
                body: Box::new(self.lower_expr(body, locals)),
            },
            HirExprKind::Match { scrutinee, arms } => MirExprKind::Match {
                scrutinee: Box::new(self.lower_expr(scrutinee, locals)),
                arms: arms
                    .iter()
                    .map(|a| MirMatchArm {
                        pattern: a.pattern.clone(),
                        guard: a.guard.as_ref().map(|g| self.lower_expr(g, locals)),
                        body: self.lower_expr(&a.body, locals),
                        span: a.span,
                    })
                    .collect(),
            },
            HirExprKind::Unary { op, operand } => MirExprKind::Unary {
                op: *op,
                operand: Box::new(self.lower_expr(operand, locals)),
            },
            HirExprKind::Binary { op, left, right } => MirExprKind::Binary {
                op: *op,
                left: Box::new(self.lower_expr(left, locals)),
                right: Box::new(self.lower_expr(right, locals)),
            },
            HirExprKind::Call { callee, args } => {
                return self.lower_call(callee, args, &expr.ty, expr.span, locals);
            }
            HirExprKind::Field { base, field, .. } => MirExprKind::Field {
                base: Box::new(self.lower_expr(base, locals)),
                field: field.clone(),
            },
            HirExprKind::Index { base, index } => MirExprKind::Index {
                base: Box::new(self.lower_expr(base, locals)),
                index: Box::new(self.lower_expr(index, locals)),
            },
            HirExprKind::Try(inner) => MirExprKind::Try(Box::new(self.lower_expr(inner, locals))),
            HirExprKind::Old { inner, raw_text } => MirExprKind::Old {
                inner: Box::new(self.lower_expr(inner, locals)),
                raw_text: raw_text.clone(),
            },
            HirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => MirExprKind::If {
                condition: Box::new(self.lower_expr(condition, locals)),
                then_branch: self.lower_block(then_branch, locals),
                else_branch: else_branch
                    .as_deref()
                    .map(|e| Box::new(self.lower_expr(e, locals))),
            },
            HirExprKind::Block(b) => MirExprKind::Block(self.lower_block(b, locals)),
            HirExprKind::AsyncBlock(b) => MirExprKind::AsyncBlock(self.lower_block(b, locals)),
            HirExprKind::Error => MirExprKind::Error,
        };

        MirExpr {
            kind,
            ty: expr.ty.clone(),
            span: expr.span,
        }
    }

    fn lower_call(
        &mut self,
        callee: &HirCallee,
        args: &[HirExpr],
        ty: &avocet_hir::Ty,
        span: ByteSpan,
        locals: &[LocalInfo],
    ) -> MirExpr {
        let mut seen_mut_paths: Vec<(AccessPath, ByteSpan)> = Vec::new();

        let (mir_callee, param_muts_override): (MirCallee, Option<&[bool]>) = match callee {
            HirCallee::Function(fn_id) => (MirCallee::Function(*fn_id), None),
            HirCallee::ImportedFunction {
                module,
                name,
                param_muts,
            } => (
                MirCallee::ImportedFunction {
                    module: module.clone(),
                    name: name.clone(),
                },
                Some(param_muts.as_slice()),
            ),
            HirCallee::Method {
                receiver,
                method,
                is_mut_self,
                param_muts,
            } => {
                let mir_recv = self.lower_expr(receiver, locals);
                if *is_mut_self {
                    match mir_recv.root_place() {
                        RootPlace::Local(local_id) => {
                            let local = &locals[local_id.0];
                            if !local.is_mut {
                                let patch_site = origin_to_patch_site(local.origin);
                                self.diagnostics.push(build_immutability_violation(
                                    self.source,
                                    &local.name,
                                    mir_recv.span,
                                    format!(
                                        "cannot call 'mut self' method '{method}' on immutable variable '{}'",
                                        local.name
                                    ),
                                    Some(local.decl_span),
                                    patch_site,
                                    None,
                                ));
                            }
                            if let Some(path) =
                                AccessPath::extract(&mir_recv, locals, &self.const_indices)
                            {
                                seen_mut_paths.push((path, mir_recv.span));
                            }
                        }
                        RootPlace::Const { name, decl_span } => {
                            self.diagnostics.push(build_immutability_violation(
                                self.source,
                                &name,
                                mir_recv.span,
                                format!(
                                    "cannot call 'mut self' method '{method}' on compile-time constant '{name}'"
                                ),
                                Some(decl_span),
                                ImmutableBindingPatchSite::NotPatchable,
                                None,
                            ));
                        }
                        RootPlace::NonPlace => {
                            if !matches!(mir_recv.kind, MirExprKind::Error) {
                                let raw = self.source.slice(mir_recv.span).trim();
                                self.diagnostics.push(build_immutability_violation(
                                    self.source,
                                    raw,
                                    mir_recv.span,
                                    format!(
                                        "cannot call 'mut self' method '{method}' on a temporary value"
                                    ),
                                    None,
                                    ImmutableBindingPatchSite::NotPatchable,
                                    None,
                                ));
                            }
                        }
                    }
                }
                (
                    MirCallee::Method {
                        receiver: Box::new(mir_recv),
                        method: method.clone(),
                        is_mut_self: *is_mut_self,
                    },
                    Some(param_muts.as_slice()),
                )
            }
            HirCallee::BuiltinCast(t) => (MirCallee::BuiltinCast(t.clone()), None),
            HirCallee::BuiltinPrint => (MirCallee::BuiltinPrint, None),
            HirCallee::BuiltinOk => (MirCallee::BuiltinOk, None),
            HirCallee::BuiltinErr => (MirCallee::BuiltinErr, None),
            HirCallee::BuiltinSome => (MirCallee::BuiltinSome, None),
            HirCallee::Dynamic(expr) => (
                MirCallee::Dynamic(Box::new(self.lower_expr(expr, locals))),
                None,
            ),
        };

        let callee_sig = match callee {
            HirCallee::Function(fn_id) => self.fn_sigs.get(fn_id.0).cloned(),
            _ => None,
        };

        let mut mir_args = Vec::with_capacity(args.len());

        for (i, arg) in args.iter().enumerate() {
            let mir_expr = self.lower_expr(arg, locals);
            let pass_by_mut = if let Some(muts) = param_muts_override {
                muts.get(i).copied().unwrap_or(false)
            } else {
                callee_sig
                    .as_ref()
                    .and_then(|sig| sig.params.get(i))
                    .is_some_and(|p| p.is_mut)
            };

            if pass_by_mut {
                let ctx_sym = callee_sig.as_ref().map(FnSig::to_context_symbol);
                match mir_expr.root_place() {
                    RootPlace::Local(local_id) => {
                        let local = &locals[local_id.0];
                        if !local.is_mut {
                            let patch_site = origin_to_patch_site(local.origin);
                            self.diagnostics.push(build_immutability_violation(
                                self.source,
                                &local.name,
                                mir_expr.span,
                                format!(
                                    "cannot pass immutable variable '{}' to 'mut' parameter",
                                    local.name
                                ),
                                Some(local.decl_span),
                                patch_site,
                                ctx_sym.clone(),
                            ));
                        }

                        if let Some(cur_path) =
                            AccessPath::extract(&mir_expr, locals, &self.const_indices)
                        {
                            for (prev_path, prev_span) in &seen_mut_paths {
                                match prev_path.relation(&cur_path) {
                                    AliasRelation::Disjoint => {}
                                    relation @ (AliasRelation::MustAlias
                                    | AliasRelation::MayAliasDynamic) => {
                                        if prev_path.is_bare_local() && cur_path.is_bare_local() {
                                            self.diagnostics.push(build_aliasing_violation(
                                                self.source,
                                                &local.name,
                                                *prev_span,
                                                mir_expr.span,
                                                ctx_sym.clone(),
                                            ));
                                        } else {
                                            self.diagnostics.push(build_path_aliasing_violation(
                                                self.source,
                                                &prev_path.display(),
                                                &cur_path.display(),
                                                relation == AliasRelation::MayAliasDynamic,
                                                *prev_span,
                                                mir_expr.span,
                                                ctx_sym.clone(),
                                            ));
                                        }
                                        break;
                                    }
                                }
                            }
                            seen_mut_paths.push((cur_path, mir_expr.span));
                        }
                    }
                    RootPlace::Const { name, decl_span } => {
                        self.diagnostics.push(build_immutability_violation(
                            self.source,
                            &name,
                            mir_expr.span,
                            format!(
                                "cannot pass compile-time constant '{name}' to 'mut' parameter"
                            ),
                            Some(decl_span),
                            ImmutableBindingPatchSite::NotPatchable,
                            ctx_sym,
                        ));
                    }
                    RootPlace::NonPlace => {
                        if !matches!(mir_expr.kind, MirExprKind::Error) {
                            let raw = self.source.slice(mir_expr.span).trim();
                            self.diagnostics.push(build_immutability_violation(
                                self.source,
                                raw,
                                mir_expr.span,
                                "cannot pass temporary expression to 'mut' parameter; expected a mutable variable",
                                None,
                                ImmutableBindingPatchSite::NotPatchable,
                                ctx_sym,
                            ));
                        }
                    }
                }
            }

            mir_args.push(MirCallArg {
                span: mir_expr.span,
                expr: mir_expr,
                pass_by_mut,
            });
        }

        MirExpr {
            kind: MirExprKind::Call {
                callee: mir_callee,
                args: mir_args,
            },
            ty: ty.clone(),
            span,
        }
    }

    fn check_assign_mutability(
        &mut self,
        target: &MirExpr,
        assign_span: ByteSpan,
        locals: &[LocalInfo],
    ) {
        match target.root_place() {
            RootPlace::Local(local_id) => {
                let local = &locals[local_id.0];
                if !local.is_mut {
                    let patch_site = origin_to_patch_site(local.origin);
                    self.diagnostics.push(build_immutability_violation(
                        self.source,
                        &local.name,
                        assign_span,
                        format!("cannot assign to immutable variable '{}'", local.name),
                        Some(local.decl_span),
                        patch_site,
                        None,
                    ));
                }
            }
            RootPlace::Const { name, decl_span } => {
                self.diagnostics.push(build_immutability_violation(
                    self.source,
                    &name,
                    assign_span,
                    format!("cannot assign to compile-time constant '{name}'"),
                    Some(decl_span),
                    ImmutableBindingPatchSite::NotPatchable,
                    None,
                ));
            }
            RootPlace::NonPlace => {}
        }
    }

    fn verify_second_class_ref_declarations(&mut self, hir: &HirProgram) {
        for s in &hir.structs {
            for field in &s.fields {
                if let Some(ref_ty) = find_second_class_ref_type(&field.ty) {
                    self.diagnostics.push(build_reference_escape_violation(
                        self.source,
                        format!(
                            "Struct '{}' field '{}' cannot store second-class reference type '{ref_ty}'.",
                            s.name, field.name
                        ),
                        field.span,
                        format!("second-class reference '{ref_ty}' cannot be stored in a struct field"),
                        Some((s.span, format!("in struct '{}'", s.name))),
                        false,
                    ));
                }
            }
        }

        for e in &hir.enums {
            for variant in &e.variants {
                match &variant.kind {
                    HirEnumVariantKind::Unit => {}
                    HirEnumVariantKind::Tuple(tys) => {
                        for ty in tys {
                            if let Some(ref_ty) = find_second_class_ref_type(ty) {
                                self.diagnostics.push(build_reference_escape_violation(
                                    self.source,
                                    format!(
                                        "Enum '{}' variant '{}' cannot store second-class reference type '{ref_ty}'.",
                                        e.name, variant.name
                                    ),
                                    variant.span,
                                    format!(
                                        "second-class reference '{ref_ty}' cannot be stored in an enum variant"
                                    ),
                                    Some((e.span, format!("in enum '{}'", e.name))),
                                    false,
                                ));
                            }
                        }
                    }
                    HirEnumVariantKind::Struct(fields) => {
                        for field in fields {
                            if let Some(ref_ty) = find_second_class_ref_type(&field.ty) {
                                self.diagnostics.push(build_reference_escape_violation(
                                    self.source,
                                    format!(
                                        "Enum '{}' variant '{}' field '{}' cannot store second-class reference type '{ref_ty}'.",
                                        e.name, variant.name, field.name
                                    ),
                                    field.span,
                                    format!(
                                        "second-class reference '{ref_ty}' cannot be stored in an enum field"
                                    ),
                                    Some((e.span, format!("in enum '{}'", e.name))),
                                    false,
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    fn check_fn_return_type_escape(&mut self, sig: &FnSig) -> bool {
        if let Some(ref_ty) = find_second_class_ref_type(&sig.return_type) {
            self.diagnostics.push(build_reference_escape_violation(
                self.source,
                format!(
                    "Function '{}' cannot return second-class reference type '{ref_ty}'.",
                    sig.name
                ),
                sig.span,
                format!("second-class reference '{ref_ty}' cannot escape via function return"),
                None,
                false,
            ));
            true
        } else {
            false
        }
    }

    fn check_escaping_tail_expr(&mut self, body: &MirBlock, locals: &[LocalInfo]) {
        if let Some(tail) = &body.tail_expr {
            self.check_escaping_return_value(tail, locals);
        }
    }

    fn check_escaping_return_value(&mut self, val: &MirExpr, locals: &[LocalInfo]) {
        // 1. Disallow escaping lambda that captures a `mut` parameter (2nd-class reference).
        for cap in find_escaping_mut_captures(val, locals) {
            self.diagnostics.push(build_reference_escape_violation(
                self.source,
                format!(
                    "Escaping closure cannot capture 'mut' parameter '{}' across a function return.",
                    cap.param_name
                ),
                cap.capture_span,
                format!("'mut' parameter '{}' is a second-class reference and cannot escape", cap.param_name),
                Some((
                    cap.decl_span,
                    format!("'mut' parameter '{}' declared here", cap.param_name),
                )),
                false,
            ));
        }

        // 2. Disallow returning a value of a second-class reference/view type (e.g. via generic/inferred return).
        if !self.current_fn_ret_has_ref
            && let Some(ref_ty) = find_second_class_ref_type(&val.ty)
        {
            self.diagnostics.push(build_reference_escape_violation(
                self.source,
                format!("Cannot return second-class reference value of type '{ref_ty}'."),
                val.span,
                format!("second-class reference '{ref_ty}' cannot escape function scope"),
                None,
                true,
            ));
        }
    }

    fn check_struct_lit_reference_escape(
        &mut self,
        struct_id: Option<avocet_hir::StructId>,
        fields: &[MirStructLitField],
        locals: &[LocalInfo],
    ) {
        let struct_decl = struct_id.and_then(|sid| self.structs.get(sid.0));
        for field in fields {
            // 1. Escaping closure stored in a struct field capturing a `mut` parameter.
            for cap in find_escaping_mut_captures(&field.value, locals) {
                self.diagnostics.push(build_reference_escape_violation(
                    self.source,
                    format!(
                        "Struct field '{}' cannot store closure capturing 'mut' parameter '{}'.",
                        field.name, cap.param_name
                    ),
                    cap.capture_span,
                    format!(
                        "'mut' parameter '{}' cannot escape into struct field '{}'",
                        cap.param_name, field.name
                    ),
                    Some((
                        cap.decl_span,
                        format!("'mut' parameter '{}' declared here", cap.param_name),
                    )),
                    false,
                ));
            }

            // 2. Storing a second-class reference/view into a generic struct field (`Box<T> { value: view }`).
            let decl_already_flagged = struct_decl
                .and_then(|s| s.fields.iter().find(|f| f.name == field.name))
                .is_some_and(|f| find_second_class_ref_type(&f.ty).is_some());
            if !decl_already_flagged
                && let Some(ref_ty) = find_second_class_ref_type(&field.value.ty)
            {
                self.diagnostics.push(build_reference_escape_violation(
                    self.source,
                    format!(
                        "Cannot store second-class reference value of type '{ref_ty}' in struct field '{}'.",
                        field.name
                    ),
                    field.value.span,
                    format!("second-class reference '{ref_ty}' cannot be stored in a struct"),
                    None,
                    true,
                ));
            }
        }
    }
}

fn origin_to_patch_site(origin: BindingOrigin) -> ImmutableBindingPatchSite {
    match origin {
        BindingOrigin::Let { insert_mut_at } => {
            ImmutableBindingPatchSite::LetInsertMutAt(insert_mut_at)
        }
        BindingOrigin::Param { insert_mut_at } => {
            ImmutableBindingPatchSite::ParamInsertMutAt(insert_mut_at)
        }
    }
}
