use std::collections::HashMap;

use avocet_diag::{ByteSpan, Diagnostic, ErrorCode, SourceFile, SpanRole};
use avocet_parser as ast;

use crate::hir::{
    BindingOrigin, EnumId, FnId, FnSig, HirBlock, HirCallee, HirConst, HirContract, HirEnum,
    HirEnumVariant, HirEnumVariantKind, HirExpr, HirExprKind, HirFn, HirInvariant, HirParam,
    HirProgram, HirStmt, HirStringPart, HirStruct, HirStructField, HirStructLitField, HirTest,
    LocalId, LocalInfo, StructId,
};
use crate::ty::Ty;

#[derive(Clone, Debug)]
struct ConstSymbol {
    ty: Ty,
    decl_span: ByteSpan,
}

#[derive(Clone, Debug)]
struct StructFieldMeta {
    name: String,
    ty: Ty,
    has_default: bool,
}

#[derive(Clone, Debug)]
struct StructMeta {
    id: StructId,
    name: String,
    fields: Vec<StructFieldMeta>,
    span: ByteSpan,
}

#[derive(Clone, Debug)]
enum EnumVariantMetaKind {
    Unit,
    Tuple(Vec<Ty>),
    Struct(Vec<StructFieldMeta>),
}

#[derive(Clone, Debug)]
struct EnumVariantMeta {
    name: String,
    kind: EnumVariantMetaKind,
}

#[derive(Clone, Debug)]
struct EnumMeta {
    id: EnumId,
    name: String,
    variants: Vec<EnumVariantMeta>,
    span: ByteSpan,
}

pub(crate) struct Lowerer<'a> {
    source: &'a SourceFile,
    fn_sigs: Vec<FnSig>,
    fn_map: HashMap<String, FnId>,
    const_map: HashMap<String, ConstSymbol>,
    structs: Vec<StructMeta>,
    struct_map: HashMap<String, StructId>,
    enums: Vec<EnumMeta>,
    enum_map: HashMap<String, EnumId>,
    pub(crate) diagnostics: Vec<Diagnostic>,
}

impl<'a> Lowerer<'a> {
    pub(crate) fn new(source: &'a SourceFile) -> Self {
        Self {
            source,
            fn_sigs: Vec::new(),
            fn_map: HashMap::new(),
            const_map: HashMap::new(),
            structs: Vec::new(),
            struct_map: HashMap::new(),
            enums: Vec::new(),
            enum_map: HashMap::new(),
            diagnostics: Vec::new(),
        }
    }

    pub(crate) fn lower_program(&mut self, program: &ast::Program) -> HirProgram {
        // Pass 1: collect all top-level const and function signatures into the symbol table.
        for item in &program.items {
            match item {
                ast::Item::Const(c) => {
                    let ty = self.resolve_type(&c.ty);
                    if let Some(prev) = self.const_map.get(&c.name.name) {
                        self.emit_duplicate(&c.name.name, c.name.span, prev.decl_span);
                    } else {
                        self.const_map.insert(
                            c.name.name.clone(),
                            ConstSymbol {
                                ty,
                                decl_span: c.name.span,
                            },
                        );
                    }
                }
                ast::Item::Fn(f) => {
                    let id = FnId(self.fn_sigs.len());
                    let mut params = Vec::with_capacity(f.params.len());
                    let mut seen_params: HashMap<String, ByteSpan> = HashMap::new();
                    for (idx, p) in f.params.iter().enumerate() {
                        if let Some(&prev_span) = seen_params.get(&p.name.name) {
                            self.emit_duplicate(&p.name.name, p.name.span, prev_span);
                        } else {
                            seen_params.insert(p.name.name.clone(), p.name.span);
                        }
                        let ty = self.resolve_type(&p.ty);
                        params.push(HirParam {
                            local_id: LocalId(idx),
                            name: p.name.name.clone(),
                            is_mut: p.is_mut,
                            ty,
                            has_default: p.default.is_some(),
                            span: p.span,
                            insert_mut_at: p.ty.span.start,
                        });
                    }
                    let return_type = f
                        .return_type
                        .as_ref()
                        .map_or(Ty::Unit, |t| self.resolve_type(t));
                    let contract_texts = f.contracts.iter().map(|c| c.raw_text.clone()).collect();
                    let sig = FnSig {
                        id,
                        is_pub: f.is_pub,
                        is_async: f.is_async,
                        name: f.name.name.clone(),
                        generic_params: f.generic_params.iter().map(|g| g.name.clone()).collect(),
                        params,
                        return_type,
                        contract_texts,
                        span: f.name.span,
                    };
                    if let Some(&prev_id) = self.fn_map.get(&sig.name) {
                        let prev_span = self.fn_sigs[prev_id.0].span;
                        self.emit_duplicate(&sig.name, sig.span, prev_span);
                    } else {
                        self.fn_map.insert(sig.name.clone(), id);
                    }
                    self.fn_sigs.push(sig);
                }
                ast::Item::Struct(s) => {
                    let id = StructId(self.structs.len());
                    let mut fields = Vec::with_capacity(s.fields.len());
                    let mut seen_fields: HashMap<String, ByteSpan> = HashMap::new();
                    for f in &s.fields {
                        if let Some(&prev_span) = seen_fields.get(&f.name.name) {
                            self.emit_duplicate(&f.name.name, f.name.span, prev_span);
                        } else {
                            seen_fields.insert(f.name.name.clone(), f.name.span);
                        }
                        fields.push(StructFieldMeta {
                            name: f.name.name.clone(),
                            ty: self.resolve_type(&f.ty),
                            has_default: f.default.is_some(),
                        });
                    }
                    if let Some(&prev_id) = self.struct_map.get(&s.name.name) {
                        let prev_span = self.structs[prev_id.0].span;
                        self.emit_duplicate(&s.name.name, s.name.span, prev_span);
                    } else {
                        self.struct_map.insert(s.name.name.clone(), id);
                    }
                    self.structs.push(StructMeta {
                        id,
                        name: s.name.name.clone(),
                        fields,
                        span: s.name.span,
                    });
                }
                ast::Item::Enum(e) => {
                    let id = EnumId(self.enums.len());
                    let mut variants = Vec::with_capacity(e.variants.len());
                    let mut seen_variants: HashMap<String, ByteSpan> = HashMap::new();
                    for v in &e.variants {
                        if let Some(&prev_span) = seen_variants.get(&v.name.name) {
                            self.emit_duplicate(&v.name.name, v.name.span, prev_span);
                        } else {
                            seen_variants.insert(v.name.name.clone(), v.name.span);
                        }
                        let kind = match &v.kind {
                            ast::EnumVariantKind::Unit => EnumVariantMetaKind::Unit,
                            ast::EnumVariantKind::Tuple(tys) => EnumVariantMetaKind::Tuple(
                                tys.iter().map(|t| self.resolve_type(t)).collect(),
                            ),
                            ast::EnumVariantKind::Struct(sfields) => {
                                let mut metas = Vec::with_capacity(sfields.len());
                                let mut seen_sf: HashMap<String, ByteSpan> = HashMap::new();
                                for f in sfields {
                                    if let Some(&prev_span) = seen_sf.get(&f.name.name) {
                                        self.emit_duplicate(&f.name.name, f.name.span, prev_span);
                                    } else {
                                        seen_sf.insert(f.name.name.clone(), f.name.span);
                                    }
                                    metas.push(StructFieldMeta {
                                        name: f.name.name.clone(),
                                        ty: self.resolve_type(&f.ty),
                                        has_default: f.default.is_some(),
                                    });
                                }
                                EnumVariantMetaKind::Struct(metas)
                            }
                        };
                        variants.push(EnumVariantMeta {
                            name: v.name.name.clone(),
                            kind,
                        });
                    }
                    if let Some(&prev_id) = self.enum_map.get(&e.name.name) {
                        let prev_span = self.enums[prev_id.0].span;
                        self.emit_duplicate(&e.name.name, e.name.span, prev_span);
                    } else {
                        self.enum_map.insert(e.name.name.clone(), id);
                    }
                    self.enums.push(EnumMeta {
                        id,
                        name: e.name.name.clone(),
                        variants,
                        span: e.name.span,
                    });
                }
                ast::Item::Use(_) | ast::Item::Test(_) => {}
            }
        }

        // Pass 2: type-check consts, structs/invariants, enums, function contracts/bodies, and tests.
        let mut consts = Vec::new();
        let mut structs = Vec::new();
        let mut enums = Vec::new();
        let mut functions = Vec::new();
        let mut tests = Vec::new();
        let mut fn_idx = 0usize;
        let mut struct_idx = 0usize;
        let mut enum_idx = 0usize;

        for item in &program.items {
            match item {
                ast::Item::Const(c) => {
                    let expected_ty = self.resolve_type(&c.ty);
                    let mut ctx = BodyChecker::new(self, Ty::Unit, false);
                    let value = ctx.check_expr(&c.value, Some(&expected_ty));
                    ctx.expect_assignable(&expected_ty, &value.ty, value.span, "constant value");
                    ctx.validate_const_expr(&value);
                    consts.push(HirConst {
                        is_pub: c.is_pub,
                        name: c.name.name.clone(),
                        ty: expected_ty,
                        value,
                        span: c.span,
                    });
                }
                ast::Item::Struct(s) => {
                    let id = self.structs[struct_idx].id;
                    struct_idx += 1;
                    structs.push(self.lower_struct(s, id));
                }
                ast::Item::Enum(e) => {
                    let id = self.enums[enum_idx].id;
                    enum_idx += 1;
                    enums.push(self.lower_enum(e, id));
                }
                ast::Item::Fn(f) => {
                    let sig = self.fn_sigs[fn_idx].clone();
                    fn_idx += 1;
                    let hir_fn = self.lower_fn(f, sig);
                    functions.push(hir_fn);
                }
                ast::Item::Test(t) => {
                    let hir_test = self.lower_test(t);
                    tests.push(hir_test);
                }
                ast::Item::Use(_) => {}
            }
        }

        HirProgram {
            consts,
            structs,
            enums,
            functions,
            tests,
        }
    }

    fn lower_struct(&mut self, s: &ast::StructDecl, id: StructId) -> HirStruct {
        let mut hir_fields = Vec::with_capacity(s.fields.len());
        for f in &s.fields {
            let field_ty = self.resolve_type(&f.ty);
            let default = f.default.as_ref().map(|expr| {
                let mut ctx = BodyChecker::new(self, Ty::Unit, false);
                let checked = ctx.check_expr(expr, Some(&field_ty));
                ctx.expect_assignable(&field_ty, &checked.ty, checked.span, "field default value");
                checked
            });
            hir_fields.push(HirStructField {
                is_pub: f.is_pub,
                name: f.name.name.clone(),
                ty: field_ty,
                default,
                span: f.span,
            });
        }

        let mut invariants = Vec::with_capacity(s.invariants.len());
        for inv in &s.invariants {
            let mut ctx = BodyChecker::new(self, Ty::Unit, false);
            ctx.push_scope();
            for field in &hir_fields {
                ctx.add_local(
                    field.name.clone(),
                    false,
                    field.ty.clone(),
                    field.span,
                    BindingOrigin::Let {
                        insert_mut_at: field.span.start,
                    },
                );
            }
            let cond = ctx.check_expr(&inv.condition, Some(&Ty::Bool));
            ctx.expect_assignable(&Ty::Bool, &cond.ty, cond.span, "struct invariant");
            ctx.pop_scope();
            invariants.push(HirInvariant {
                condition: cond,
                raw_text: inv.raw_text.clone(),
                span: inv.span,
            });
        }

        HirStruct {
            id,
            is_pub: s.is_pub,
            name: s.name.name.clone(),
            generic_params: s.generic_params.iter().map(|g| g.name.clone()).collect(),
            fields: hir_fields,
            invariants,
            span: s.span,
        }
    }

    fn lower_enum(&mut self, e: &ast::EnumDecl, id: EnumId) -> HirEnum {
        let mut variants = Vec::with_capacity(e.variants.len());
        for v in &e.variants {
            let kind = match &v.kind {
                ast::EnumVariantKind::Unit => HirEnumVariantKind::Unit,
                ast::EnumVariantKind::Tuple(tys) => {
                    HirEnumVariantKind::Tuple(tys.iter().map(|t| self.resolve_type(t)).collect())
                }
                ast::EnumVariantKind::Struct(fields) => {
                    let mut hir_fields = Vec::with_capacity(fields.len());
                    for f in fields {
                        let field_ty = self.resolve_type(&f.ty);
                        let default = f.default.as_ref().map(|expr| {
                            let mut ctx = BodyChecker::new(self, Ty::Unit, false);
                            let checked = ctx.check_expr(expr, Some(&field_ty));
                            ctx.expect_assignable(
                                &field_ty,
                                &checked.ty,
                                checked.span,
                                "variant field default value",
                            );
                            checked
                        });
                        hir_fields.push(HirStructField {
                            is_pub: f.is_pub,
                            name: f.name.name.clone(),
                            ty: field_ty,
                            default,
                            span: f.span,
                        });
                    }
                    HirEnumVariantKind::Struct(hir_fields)
                }
            };
            variants.push(HirEnumVariant {
                name: v.name.name.clone(),
                kind,
                span: v.span,
            });
        }

        HirEnum {
            id,
            is_pub: e.is_pub,
            name: e.name.name.clone(),
            generic_params: e.generic_params.iter().map(|g| g.name.clone()).collect(),
            variants,
            span: e.span,
        }
    }

    fn lower_fn(&mut self, f: &ast::FnDecl, sig: FnSig) -> HirFn {
        let mut ctx = BodyChecker::new(self, sig.return_type.clone(), false);
        ctx.push_scope();
        for p in &sig.params {
            ctx.add_local(
                p.name.clone(),
                p.is_mut,
                p.ty.clone(),
                p.span,
                BindingOrigin::Param {
                    insert_mut_at: p.insert_mut_at,
                },
            );
        }

        // Check default parameter initializers if present
        for (ast_p, hir_p) in f.params.iter().zip(sig.params.iter()) {
            if let Some(default_expr) = &ast_p.default {
                let lowered = ctx.check_expr(default_expr, Some(&hir_p.ty));
                ctx.expect_assignable(&hir_p.ty, &lowered.ty, lowered.span, "default argument");
            }
        }

        // Check contracts (`requires` / `ensures`)
        let mut contracts = Vec::with_capacity(f.contracts.len());
        for clause in &f.contracts {
            ctx.in_ensures = matches!(clause.kind, ast::ContractKind::Ensures);
            let cond = ctx.check_expr(&clause.condition, Some(&Ty::Bool));
            ctx.expect_assignable(&Ty::Bool, &cond.ty, cond.span, "contract condition");
            contracts.push(HirContract {
                kind: clause.kind,
                condition: cond,
                raw_text: clause.raw_text.clone(),
                span: clause.span,
            });
        }
        ctx.in_ensures = false;

        let expected_body_ty = if sig.return_type == Ty::Unit {
            None
        } else {
            Some(sig.return_type.clone())
        };
        let body = ctx.check_block(&f.body, expected_body_ty.as_ref());

        // Check implicit tail return value against function return type
        if let Some(tail) = &body.tail_expr {
            if sig.return_type != Ty::Unit && !expr_always_returns(tail) {
                ctx.expect_assignable(&sig.return_type, &tail.ty, tail.span, "return value");
            }
        } else if sig.return_type != Ty::Unit && !block_always_returns(&body) {
            ctx.lowerer.emit_error(
                ErrorCode::E4006,
                format!(
                    "Function '{}' must return a value of type '{}'.",
                    sig.name, sig.return_type
                ),
                f.body.span,
                format!("missing return value of type '{}'", sig.return_type),
            );
        }

        ctx.pop_scope();
        let locals = ctx.locals;

        HirFn {
            sig,
            locals,
            contracts,
            body,
        }
    }

    fn lower_test(&mut self, t: &ast::TestDecl) -> HirTest {
        let mut ctx = BodyChecker::new(self, Ty::Unit, false);
        ctx.push_scope();
        let body = ctx.check_block(&t.body, None);
        ctx.pop_scope();
        HirTest {
            name: t.name.clone(),
            locals: ctx.locals,
            body,
            span: t.span,
        }
    }

    fn resolve_type(&self, ty: &ast::TypeExpr) -> Ty {
        match &ty.kind {
            ast::TypeKind::Named { path, generic_args } => {
                let full_name = path
                    .segments
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                if generic_args.is_empty()
                    && let Some(prim) = Ty::from_primitive_name(&full_name)
                {
                    return prim;
                }
                let args = generic_args.iter().map(|a| self.resolve_type(a)).collect();
                Ty::Named {
                    name: full_name,
                    args,
                }
            }
            ast::TypeKind::List(elem) => Ty::List(Box::new(self.resolve_type(elem))),
            ast::TypeKind::Map { key, value } => Ty::Map {
                key: Box::new(self.resolve_type(key)),
                value: Box::new(self.resolve_type(value)),
            },
            ast::TypeKind::Tuple(elems) => {
                if elems.is_empty() {
                    Ty::Unit
                } else {
                    Ty::Tuple(elems.iter().map(|e| self.resolve_type(e)).collect())
                }
            }
            ast::TypeKind::Optional(inner) => Ty::Optional(Box::new(self.resolve_type(inner))),
            ast::TypeKind::Fn {
                params,
                return_type,
            } => Ty::Fn {
                params: params.iter().map(|p| self.resolve_type(p)).collect(),
                ret: Box::new(
                    return_type
                        .as_deref()
                        .map_or(Ty::Unit, |r| self.resolve_type(r)),
                ),
            },
            ast::TypeKind::Error => Ty::Error,
        }
    }

    fn emit_duplicate(&mut self, name: &str, span: ByteSpan, prev_span: ByteSpan) {
        self.diagnostics.push(
            Diagnostic::builder(
                ErrorCode::E4004,
                format!("Duplicate definition of symbol '{name}'."),
            )
            .with_span(self.source.diagnostic_span(
                span,
                SpanRole::Primary,
                Some(format!("'{name}' is redefined here")),
                true,
            ))
            .with_span(self.source.diagnostic_span(
                prev_span,
                SpanRole::Secondary,
                Some(format!("previous definition of '{name}' is here")),
                false,
            ))
            .build(),
        );
    }

    fn emit_error(
        &mut self,
        code: ErrorCode,
        message: impl Into<String>,
        span: ByteSpan,
        label: impl Into<String>,
    ) {
        self.diagnostics.push(
            Diagnostic::builder(code, message)
                .with_span(self.source.diagnostic_span(
                    span,
                    SpanRole::Primary,
                    Some(label.into()),
                    true,
                ))
                .build(),
        );
    }
}

struct BodyChecker<'a, 'b> {
    lowerer: &'b mut Lowerer<'a>,
    return_type: Ty,
    in_ensures: bool,
    locals: Vec<LocalInfo>,
    scopes: Vec<HashMap<String, LocalId>>,
    local_consts: Vec<HashMap<String, ConstSymbol>>,
}

impl<'a, 'b> BodyChecker<'a, 'b> {
    fn new(lowerer: &'b mut Lowerer<'a>, return_type: Ty, in_ensures: bool) -> Self {
        Self {
            lowerer,
            return_type,
            in_ensures,
            locals: Vec::new(),
            scopes: Vec::new(),
            local_consts: Vec::new(),
        }
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
        self.local_consts.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
        self.local_consts.pop();
    }

    fn lookup_local_const(&self, name: &str) -> Option<&ConstSymbol> {
        for scope in self.local_consts.iter().rev() {
            if let Some(c) = scope.get(name) {
                return Some(c);
            }
        }
        None
    }

    fn validate_const_expr(&mut self, expr: &HirExpr) {
        match &expr.kind {
            HirExprKind::IntLit(_)
            | HirExprKind::FloatLit(_)
            | HirExprKind::StringLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::NoneLit
            | HirExprKind::ConstRef { .. }
            | HirExprKind::Error => {}
            HirExprKind::Unary { op, operand } => {
                if matches!(op, ast::UnaryOp::Await) {
                    self.lowerer.emit_error(
                        ErrorCode::E4007,
                        "'await' cannot be used inside a compile-time 'const' initializer.",
                        expr.span,
                        "non-constant expression",
                    );
                } else {
                    self.validate_const_expr(operand);
                }
            }
            HirExprKind::Binary { left, right, .. } => {
                self.validate_const_expr(left);
                self.validate_const_expr(right);
            }
            HirExprKind::Call {
                callee: HirCallee::BuiltinCast(_),
                args,
            } => {
                for a in args {
                    self.validate_const_expr(a);
                }
            }
            _ => {
                self.lowerer.emit_error(
                    ErrorCode::E4007,
                    "Initializer of 'const' must be a compile-time constant expression.",
                    expr.span,
                    "not a compile-time constant expression",
                );
            }
        }
    }

    fn add_local(
        &mut self,
        name: String,
        is_mut: bool,
        ty: Ty,
        decl_span: ByteSpan,
        origin: BindingOrigin,
    ) -> LocalId {
        let id = LocalId(self.locals.len());
        self.locals.push(LocalInfo {
            id,
            name: name.clone(),
            is_mut,
            ty,
            decl_span,
            origin,
        });
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name, id);
        }
        id
    }

    fn lookup_local(&self, name: &str) -> Option<&LocalInfo> {
        for scope in self.scopes.iter().rev() {
            if let Some(&id) = scope.get(name) {
                return Some(&self.locals[id.0]);
            }
        }
        None
    }

    fn expect_assignable(&mut self, expected: &Ty, actual: &Ty, span: ByteSpan, context: &str) {
        if expected.is_assignable_from(actual) {
            return;
        }
        let mut msg =
            format!("Type mismatch in {context}: expected '{expected}', found '{actual}'.");
        if expected.is_numeric() && actual.is_numeric() {
            msg.push_str(&format!(
                " Avocet forbids implicit numeric casts; convert explicitly with '{expected}(...)'."
            ));
        }
        self.lowerer.emit_error(
            ErrorCode::E4001,
            msg,
            span,
            format!("expected '{expected}', found '{actual}'"),
        );
    }

    fn check_block(&mut self, block: &ast::Block, expect_ty: Option<&Ty>) -> HirBlock {
        self.push_scope();
        let mut stmts = Vec::with_capacity(block.stmts.len());
        for stmt in &block.stmts {
            stmts.push(self.check_stmt(stmt));
        }
        let tail_expr = block
            .tail_expr
            .as_deref()
            .map(|e| Box::new(self.check_expr(e, expect_ty)));
        self.pop_scope();

        let ty = tail_expr.as_ref().map_or(Ty::Unit, |e| e.ty.clone());
        HirBlock {
            stmts,
            tail_expr,
            ty,
            span: block.span,
        }
    }

    fn check_stmt(&mut self, stmt: &ast::Stmt) -> HirStmt {
        match stmt {
            ast::Stmt::Let(l) => {
                let annotated = l.ty.as_ref().map(|t| self.lowerer.resolve_type(t));
                let value = self.check_expr(&l.value, annotated.as_ref());
                let final_ty = if let Some(ann) = annotated {
                    self.expect_assignable(&ann, &value.ty, value.span, "variable initializer");
                    ann
                } else {
                    value.ty.clone()
                };
                let local_id = self.add_local(
                    l.name.name.clone(),
                    l.is_mut,
                    final_ty,
                    l.span,
                    BindingOrigin::Let {
                        insert_mut_at: l.name.span.start,
                    },
                );
                HirStmt::Let {
                    local_id,
                    value,
                    span: l.span,
                }
            }
            ast::Stmt::Const(c) => {
                let expected_ty = self.lowerer.resolve_type(&c.ty);
                let value = self.check_expr(&c.value, Some(&expected_ty));
                self.expect_assignable(&expected_ty, &value.ty, value.span, "constant value");
                self.validate_const_expr(&value);
                if let Some(scope) = self.local_consts.last_mut() {
                    scope.insert(
                        c.name.name.clone(),
                        ConstSymbol {
                            ty: expected_ty.clone(),
                            decl_span: c.name.span,
                        },
                    );
                }
                HirStmt::Const(HirConst {
                    is_pub: c.is_pub,
                    name: c.name.name.clone(),
                    ty: expected_ty,
                    value,
                    span: c.span,
                })
            }
            ast::Stmt::Return(r) => {
                let expected = self.return_type.clone();
                let value = match &r.value {
                    Some(expr) => {
                        let checked = self.check_expr(expr, Some(&expected));
                        if expected == Ty::Unit {
                            self.lowerer.emit_error(
                                ErrorCode::E4001,
                                format!(
                                    "Cannot return a value of type '{}' from a function with no return type.",
                                    checked.ty
                                ),
                                checked.span,
                                "unexpected return value",
                            );
                        } else {
                            self.expect_assignable(
                                &expected,
                                &checked.ty,
                                checked.span,
                                "return statement",
                            );
                        }
                        Some(checked)
                    }
                    None => {
                        if expected != Ty::Unit && !expected.is_error() {
                            self.lowerer.emit_error(
                                ErrorCode::E4001,
                                format!(
                                    "Expected return value of type '{expected}', found bare 'return'."
                                ),
                                r.span,
                                format!("expected expression of type '{expected}'"),
                            );
                        }
                        None
                    }
                };
                HirStmt::Return {
                    value,
                    span: r.span,
                }
            }
            ast::Stmt::Assert(a) => {
                let condition = self.check_expr(&a.condition, Some(&Ty::Bool));
                self.expect_assignable(
                    &Ty::Bool,
                    &condition.ty,
                    condition.span,
                    "assert condition",
                );
                let message = a.message.as_ref().map(|m| {
                    let checked = self.check_expr(m, Some(&Ty::Str));
                    self.expect_assignable(&Ty::Str, &checked.ty, checked.span, "assert message");
                    checked
                });
                HirStmt::Assert {
                    condition,
                    message,
                    span: a.span,
                }
            }
            ast::Stmt::While(w) => {
                let condition = self.check_expr(&w.condition, Some(&Ty::Bool));
                self.expect_assignable(&Ty::Bool, &condition.ty, condition.span, "while condition");
                let body = self.check_block(&w.body, None);
                HirStmt::While {
                    condition,
                    body,
                    span: w.span,
                }
            }
            ast::Stmt::Assign(a) => {
                let target = self.check_expr(&a.target, None);
                let value = self.check_expr(&a.value, Some(&target.ty));
                match a.op {
                    ast::AssignOp::Assign => {
                        self.expect_assignable(&target.ty, &value.ty, value.span, "assignment");
                    }
                    ast::AssignOp::AddAssign
                    | ast::AssignOp::SubAssign
                    | ast::AssignOp::MulAssign
                    | ast::AssignOp::DivAssign => {
                        if !target.ty.is_error() && !target.ty.is_numeric() {
                            self.lowerer.emit_error(
                                ErrorCode::E4001,
                                format!(
                                    "Compound arithmetic assignment requires a numeric target, found '{}'.",
                                    target.ty
                                ),
                                target.span,
                                "expected numeric type",
                            );
                        }
                        self.expect_assignable(
                            &target.ty,
                            &value.ty,
                            value.span,
                            "compound assignment",
                        );
                    }
                }
                HirStmt::Assign {
                    target,
                    op: a.op,
                    value,
                    span: a.span,
                }
            }
            ast::Stmt::Expr(e) => HirStmt::Expr(self.check_expr(e, None)),
        }
    }

    fn check_expr(&mut self, expr: &ast::Expr, expect_ty: Option<&Ty>) -> HirExpr {
        match &expr.kind {
            ast::ExprKind::IntLit(s) => {
                let ty = match expect_ty {
                    Some(t) if t.is_int() => t.clone(),
                    _ => Ty::I64,
                };
                HirExpr {
                    kind: HirExprKind::IntLit(s.clone()),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::FloatLit(s) => {
                let ty = match expect_ty {
                    Some(t) if t.is_float() => t.clone(),
                    _ => Ty::F64,
                };
                HirExpr {
                    kind: HirExprKind::FloatLit(s.clone()),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::StringLit(s) => HirExpr {
                kind: HirExprKind::StringLit(s.clone()),
                ty: Ty::Str,
                span: expr.span,
            },
            ast::ExprKind::StringInterp(parts) => {
                let mut lowered = Vec::with_capacity(parts.len());
                for part in parts {
                    match part {
                        ast::StringPart::Literal(lit) => {
                            lowered.push(HirStringPart::Literal(lit.clone()));
                        }
                        ast::StringPart::Expr {
                            expr: inner,
                            format_spec,
                            span: pspan,
                        } => {
                            let checked = self.check_expr(inner, None);
                            lowered.push(HirStringPart::Expr {
                                expr: Box::new(checked),
                                format_spec: format_spec.clone(),
                                span: *pspan,
                            });
                        }
                    }
                }
                HirExpr {
                    kind: HirExprKind::StringInterp(lowered),
                    ty: Ty::Str,
                    span: expr.span,
                }
            }
            ast::ExprKind::BoolLit(b) => HirExpr {
                kind: HirExprKind::BoolLit(*b),
                ty: Ty::Bool,
                span: expr.span,
            },
            ast::ExprKind::NoneLit => {
                let ty = match expect_ty {
                    Some(Ty::Optional(inner)) => Ty::Optional(inner.clone()),
                    _ => Ty::Optional(Box::new(Ty::Error)),
                };
                HirExpr {
                    kind: HirExprKind::NoneLit,
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::Ident(id) => self.check_ident(id),
            ast::ExprKind::ListLit(elems) => {
                let elem_expect = match expect_ty {
                    Some(Ty::List(inner)) => Some(inner.as_ref()),
                    _ => None,
                };
                let mut lowered = Vec::with_capacity(elems.len());
                let mut inferred_elem: Option<Ty> = elem_expect.cloned();
                for e in elems {
                    let checked = self.check_expr(e, inferred_elem.as_ref());
                    if let Some(expected_elem) = &inferred_elem {
                        self.expect_assignable(
                            expected_elem,
                            &checked.ty,
                            checked.span,
                            "list element",
                        );
                    } else if !checked.ty.is_error() {
                        inferred_elem = Some(checked.ty.clone());
                    }
                    lowered.push(checked);
                }
                let ty = Ty::List(Box::new(inferred_elem.unwrap_or(Ty::Error)));
                HirExpr {
                    kind: HirExprKind::ListLit(lowered),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::TupleLit(elems) => {
                let mut lowered = Vec::with_capacity(elems.len());
                let mut tys = Vec::with_capacity(elems.len());
                for (i, e) in elems.iter().enumerate() {
                    let elem_expect = match expect_ty {
                        Some(Ty::Tuple(ts)) => ts.get(i),
                        _ => None,
                    };
                    let checked = self.check_expr(e, elem_expect);
                    tys.push(checked.ty.clone());
                    lowered.push(checked);
                }
                let ty = if tys.is_empty() {
                    Ty::Unit
                } else {
                    Ty::Tuple(tys)
                };
                HirExpr {
                    kind: HirExprKind::TupleLit(lowered),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::StructLit { path, fields } => {
                self.check_struct_lit(path, fields, expr.span)
            }
            ast::ExprKind::Unary { op, operand } => match op {
                ast::UnaryOp::Not => {
                    let inner = self.check_expr(operand, Some(&Ty::Bool));
                    self.expect_assignable(&Ty::Bool, &inner.ty, inner.span, "'not' operand");
                    HirExpr {
                        kind: HirExprKind::Unary {
                            op: *op,
                            operand: Box::new(inner),
                        },
                        ty: Ty::Bool,
                        span: expr.span,
                    }
                }
                ast::UnaryOp::Neg => {
                    let inner = self.check_expr(operand, expect_ty);
                    if !inner.ty.is_error() && !inner.ty.is_numeric() {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!(
                                "Unary negation '-' requires a numeric operand, found '{}'.",
                                inner.ty
                            ),
                            inner.span,
                            "expected numeric operand",
                        );
                    }
                    let ty = inner.ty.clone();
                    HirExpr {
                        kind: HirExprKind::Unary {
                            op: *op,
                            operand: Box::new(inner),
                        },
                        ty,
                        span: expr.span,
                    }
                }
                ast::UnaryOp::Await => {
                    let inner = self.check_expr(operand, expect_ty);
                    let ty = inner.ty.clone();
                    HirExpr {
                        kind: HirExprKind::Unary {
                            op: *op,
                            operand: Box::new(inner),
                        },
                        ty,
                        span: expr.span,
                    }
                }
            },
            ast::ExprKind::Binary { op, left, right } => {
                self.check_binary(*op, left, right, expect_ty, expr.span)
            }
            ast::ExprKind::Call { callee, args } => self.check_call(callee, args, expr.span),
            ast::ExprKind::Field { base, field } => self.check_field_access(base, field, expr.span),
            ast::ExprKind::Index { base, index } => {
                let checked_base = self.check_expr(base, None);
                let checked_index = self.check_expr(index, Some(&Ty::I64));
                let elem_ty = match &checked_base.ty {
                    Ty::List(inner) => inner.as_ref().clone(),
                    Ty::Map { value, .. } => value.as_ref().clone(),
                    _ => Ty::Error,
                };
                HirExpr {
                    kind: HirExprKind::Index {
                        base: Box::new(checked_base),
                        index: Box::new(checked_index),
                    },
                    ty: elem_ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::Try(inner) => {
                let checked = self.check_expr(inner, None);
                let ty = match &checked.ty {
                    Ty::Optional(t) => t.as_ref().clone(),
                    _ => Ty::Error,
                };
                HirExpr {
                    kind: HirExprKind::Try(Box::new(checked)),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::Old { inner, raw_text } => {
                let checked = self.check_expr(inner, expect_ty);
                let ty = checked.ty.clone();
                HirExpr {
                    kind: HirExprKind::Old {
                        inner: Box::new(checked),
                        raw_text: raw_text.clone(),
                    },
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let cond = self.check_expr(condition, Some(&Ty::Bool));
                self.expect_assignable(&Ty::Bool, &cond.ty, cond.span, "'if' condition");
                let then_hir = self.check_block(then_branch, expect_ty);
                let else_hir = else_branch.as_ref().map(|eb| match eb {
                    ast::ElseBranch::Block(b) => {
                        let blk = self.check_block(b, Some(&then_hir.ty));
                        let ty = blk.ty.clone();
                        let span = blk.span;
                        Box::new(HirExpr {
                            kind: HirExprKind::Block(blk),
                            ty,
                            span,
                        })
                    }
                    ast::ElseBranch::If(e) => Box::new(self.check_expr(e, Some(&then_hir.ty))),
                });

                let ty = if let Some(el) = &else_hir {
                    if then_hir.ty != Ty::Unit && el.ty != Ty::Unit {
                        self.expect_assignable(&then_hir.ty, &el.ty, el.span, "'if'/'else' branch");
                    }
                    if then_hir.ty == Ty::Unit {
                        Ty::Unit
                    } else {
                        then_hir.ty.clone()
                    }
                } else {
                    Ty::Unit
                };

                HirExpr {
                    kind: HirExprKind::If {
                        condition: Box::new(cond),
                        then_branch: then_hir,
                        else_branch: else_hir,
                    },
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::Block(b) => {
                let blk = self.check_block(b, expect_ty);
                let ty = blk.ty.clone();
                HirExpr {
                    kind: HirExprKind::Block(blk),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::Error => HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span: expr.span,
            },
        }
    }

    fn check_ident(&mut self, id: &ast::Ident) -> HirExpr {
        if let Some(local) = self.lookup_local(&id.name) {
            return HirExpr {
                kind: HirExprKind::Local(local.id),
                ty: local.ty.clone(),
                span: id.span,
            };
        }
        if let Some(c) = self.lookup_local_const(&id.name).cloned() {
            return HirExpr {
                kind: HirExprKind::ConstRef {
                    name: id.name.clone(),
                    decl_span: c.decl_span,
                },
                ty: c.ty,
                span: id.span,
            };
        }
        if self.in_ensures && id.name == "result" {
            return HirExpr {
                kind: HirExprKind::ResultRef,
                ty: self.return_type.clone(),
                span: id.span,
            };
        }
        if let Some(c) = self.lowerer.const_map.get(&id.name) {
            return HirExpr {
                kind: HirExprKind::ConstRef {
                    name: id.name.clone(),
                    decl_span: c.decl_span,
                },
                ty: c.ty.clone(),
                span: id.span,
            };
        }
        if let Some(&fn_id) = self.lowerer.fn_map.get(&id.name) {
            let sig = &self.lowerer.fn_sigs[fn_id.0];
            let fn_ty = Ty::Fn {
                params: sig.params.iter().map(|p| p.ty.clone()).collect(),
                ret: Box::new(sig.return_type.clone()),
            };
            return HirExpr {
                kind: HirExprKind::FnRef(fn_id),
                ty: fn_ty,
                span: id.span,
            };
        }
        self.lowerer.emit_error(
            ErrorCode::E4002,
            format!("Undefined symbol '{}'.", id.name),
            id.span,
            format!("'{}' is not defined in this scope", id.name),
        );
        HirExpr {
            kind: HirExprKind::Error,
            ty: Ty::Error,
            span: id.span,
        }
    }

    fn check_field_access(
        &mut self,
        base: &ast::Expr,
        field: &ast::Ident,
        span: ByteSpan,
    ) -> HirExpr {
        // Check enum variant access (`Unit.Kelvin`, `ConfigError.NotFound(path)`)
        if let ast::ExprKind::Ident(base_id) = &base.kind
            && self.lookup_local(&base_id.name).is_none()
            && let Some(&enum_id) = self.lowerer.enum_map.get(&base_id.name)
        {
            let emeta = self.lowerer.enums[enum_id.0].clone();
            let Some(variant) = emeta.variants.iter().find(|v| v.name == field.name) else {
                self.lowerer.emit_error(
                    ErrorCode::E4008,
                    format!("Unknown variant '{}' on enum '{}'.", field.name, emeta.name),
                    field.span,
                    format!("no variant '{}' on enum '{}'", field.name, emeta.name),
                );
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            };
            let enum_ty = Ty::Named {
                name: emeta.name.clone(),
                args: Vec::new(),
            };
            let ty = match &variant.kind {
                EnumVariantMetaKind::Unit => enum_ty,
                EnumVariantMetaKind::Tuple(params) => Ty::Fn {
                    params: params.clone(),
                    ret: Box::new(enum_ty),
                },
                EnumVariantMetaKind::Struct(_) => {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Struct variant '{}.{}' must be constructed with '{{ ... }}'.",
                            emeta.name, variant.name
                        ),
                        span,
                        "expected struct literal fields '{ ... }'",
                    );
                    enum_ty
                }
            };
            return HirExpr {
                kind: HirExprKind::EnumVariant {
                    enum_id,
                    variant: variant.name.clone(),
                },
                ty,
                span,
            };
        }

        let checked_base = self.check_expr(base, None);
        let field_ty = match &checked_base.ty {
            Ty::Named { name, .. } => {
                if let Some(&struct_id) = self.lowerer.struct_map.get(name) {
                    let smeta = self.lowerer.structs[struct_id.0].clone();
                    if let Some(fmeta) = smeta.fields.iter().find(|f| f.name == field.name) {
                        fmeta.ty.clone()
                    } else {
                        self.lowerer.emit_error(
                            ErrorCode::E4008,
                            format!("Unknown field '{}' on struct '{}'.", field.name, smeta.name),
                            field.span,
                            format!("no field '{}' on struct '{}'", field.name, smeta.name),
                        );
                        Ty::Error
                    }
                } else {
                    Ty::Error
                }
            }
            Ty::List(_) | Ty::Str if field.name == "len" => Ty::I64,
            _ => Ty::Error,
        };

        HirExpr {
            kind: HirExprKind::Field {
                base: Box::new(checked_base),
                field: field.name.clone(),
                field_span: field.span,
            },
            ty: field_ty,
            span,
        }
    }

    fn check_struct_lit(
        &mut self,
        path: &ast::Path,
        fields: &[ast::StructLitField],
        span: ByteSpan,
    ) -> HirExpr {
        // Resolve either `StructName { ... }` or `EnumName.VariantName { ... }`
        let (struct_id, enum_variant, type_name, expected_fields) = match path.segments.as_slice() {
            [single] => {
                if let Some(&sid) = self.lowerer.struct_map.get(&single.name) {
                    let smeta = self.lowerer.structs[sid.0].clone();
                    (Some(sid), None, smeta.name, smeta.fields)
                } else {
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined struct '{}'.", single.name),
                        single.span,
                        format!("struct '{}' is not defined", single.name),
                    );
                    for f in fields {
                        let _ = self.check_expr(&f.value, None);
                    }
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
            }
            [enum_seg, var_seg] => {
                if let Some(&eid) = self.lowerer.enum_map.get(&enum_seg.name) {
                    let emeta = self.lowerer.enums[eid.0].clone();
                    let Some(vmeta) = emeta.variants.iter().find(|v| v.name == var_seg.name) else {
                        self.lowerer.emit_error(
                            ErrorCode::E4008,
                            format!(
                                "Unknown variant '{}' on enum '{}'.",
                                var_seg.name, emeta.name
                            ),
                            var_seg.span,
                            format!("no variant '{}' on enum '{}'", var_seg.name, emeta.name),
                        );
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
                    };
                    match &vmeta.kind {
                        EnumVariantMetaKind::Struct(sfields) => (
                            None,
                            Some((eid, vmeta.name.clone())),
                            emeta.name,
                            sfields.clone(),
                        ),
                        _ => {
                            self.lowerer.emit_error(
                                ErrorCode::E4001,
                                format!(
                                    "Enum variant '{}.{}' is not a struct variant.",
                                    emeta.name, vmeta.name
                                ),
                                span,
                                "variant does not take named '{ ... }' fields",
                            );
                            return HirExpr {
                                kind: HirExprKind::Error,
                                ty: Ty::Error,
                                span,
                            };
                        }
                    }
                } else {
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined enum '{}'.", enum_seg.name),
                        enum_seg.span,
                        format!("enum '{}' is not defined", enum_seg.name),
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
            }
            _ => {
                self.lowerer.emit_error(
                    ErrorCode::E4002,
                    "Unsupported multi-segment struct literal path.",
                    path.span,
                    "expected 'StructName' or 'EnumName.Variant'",
                );
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
        };

        let mut seen: HashMap<String, ByteSpan> = HashMap::new();
        let mut lowered_fields = Vec::with_capacity(fields.len());

        for f in fields {
            if let Some(&prev) = seen.get(&f.name.name) {
                self.lowerer.emit_duplicate(&f.name.name, f.name.span, prev);
            } else {
                seen.insert(f.name.name.clone(), f.name.span);
            }

            if let Some(meta) = expected_fields.iter().find(|ef| ef.name == f.name.name) {
                let checked = self.check_expr(&f.value, Some(&meta.ty));
                self.expect_assignable(
                    &meta.ty,
                    &checked.ty,
                    checked.span,
                    &format!("field '{}' of '{}'", f.name.name, type_name),
                );
                lowered_fields.push(HirStructLitField {
                    name: f.name.name.clone(),
                    value: checked,
                    span: f.span,
                });
            } else {
                self.lowerer.emit_error(
                    ErrorCode::E4008,
                    format!("Unknown field '{}' on '{}'.", f.name.name, type_name),
                    f.name.span,
                    format!("'{}' has no field '{}'", type_name, f.name.name),
                );
                let checked = self.check_expr(&f.value, None);
                lowered_fields.push(HirStructLitField {
                    name: f.name.name.clone(),
                    value: checked,
                    span: f.span,
                });
            }
        }

        // Verify all required fields (those without defaults) are initialized
        for meta in &expected_fields {
            if !meta.has_default && !seen.contains_key(&meta.name) {
                self.lowerer.emit_error(
                    ErrorCode::E4009,
                    format!(
                        "Missing required field '{}' (type '{}') in '{}' literal.",
                        meta.name, meta.ty, type_name
                    ),
                    span,
                    format!("missing required field '{}: {}'", meta.name, meta.ty),
                );
            }
        }

        HirExpr {
            kind: HirExprKind::StructLit {
                struct_id,
                enum_variant,
                fields: lowered_fields,
            },
            ty: Ty::Named {
                name: type_name,
                args: Vec::new(),
            },
            span,
        }
    }

    fn check_binary(
        &mut self,
        op: ast::BinaryOp,
        left: &ast::Expr,
        right: &ast::Expr,
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> HirExpr {
        match op {
            ast::BinaryOp::And | ast::BinaryOp::Or => {
                let l = self.check_expr(left, Some(&Ty::Bool));
                let r = self.check_expr(right, Some(&Ty::Bool));
                self.expect_assignable(&Ty::Bool, &l.ty, l.span, "logical operator LHS");
                self.expect_assignable(&Ty::Bool, &r.ty, r.span, "logical operator RHS");
                HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                    ty: Ty::Bool,
                    span,
                }
            }
            ast::BinaryOp::Coalesce => {
                let l = self.check_expr(left, None);
                let inner_expect = match &l.ty {
                    Ty::Optional(inner) if !inner.is_error() => Some(inner.as_ref()),
                    _ => expect_ty,
                };
                let r = self.check_expr(right, inner_expect);
                let ty = match &l.ty {
                    Ty::Optional(inner) if !inner.is_error() => {
                        self.expect_assignable(inner, &r.ty, r.span, "'??' fallback");
                        inner.as_ref().clone()
                    }
                    _ => r.ty.clone(),
                };
                HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                    ty,
                    span,
                }
            }
            ast::BinaryOp::Eq | ast::BinaryOp::Ne => {
                let l = self.check_expr(left, None);
                let r = self.check_expr(right, Some(&l.ty));
                self.expect_assignable(&l.ty, &r.ty, r.span, "equality comparison");
                HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                    ty: Ty::Bool,
                    span,
                }
            }
            ast::BinaryOp::Lt | ast::BinaryOp::Le | ast::BinaryOp::Gt | ast::BinaryOp::Ge => {
                let l = self.check_expr(left, None);
                let r = self.check_expr(right, Some(&l.ty));
                if !l.ty.is_error() && !l.ty.is_numeric() {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Ordering comparison requires numeric operands, found '{}'.",
                            l.ty
                        ),
                        l.span,
                        "expected numeric type",
                    );
                }
                self.expect_assignable(&l.ty, &r.ty, r.span, "ordering comparison");
                HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                    ty: Ty::Bool,
                    span,
                }
            }
            ast::BinaryOp::Add
            | ast::BinaryOp::Sub
            | ast::BinaryOp::Mul
            | ast::BinaryOp::Div
            | ast::BinaryOp::Mod => {
                let l = self.check_expr(left, expect_ty);
                let r = self.check_expr(right, Some(&l.ty));
                if matches!(op, ast::BinaryOp::Mod) && !l.ty.is_error() && !l.ty.is_int() {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Modulo operator '%' requires integer operands, found '{}'.",
                            l.ty
                        ),
                        l.span,
                        "expected integer type",
                    );
                } else if !l.ty.is_error() && !l.ty.is_numeric() {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Arithmetic operator requires numeric operands, found '{}'.",
                            l.ty
                        ),
                        l.span,
                        "expected numeric type",
                    );
                }
                self.expect_assignable(&l.ty, &r.ty, r.span, "arithmetic operation");
                let ty = l.ty.clone();
                HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                    ty,
                    span,
                }
            }
        }
    }

    fn check_call(&mut self, callee: &ast::Expr, args: &[ast::Expr], span: ByteSpan) -> HirExpr {
        // Direct named call (user function, built-in numeric cast, or print)
        if let ast::ExprKind::Ident(id) = &callee.kind {
            if let Some(target_ty) = Ty::from_primitive_name(&id.name)
                && target_ty.is_numeric()
                && self.lookup_local(&id.name).is_none()
                && !self.lowerer.fn_map.contains_key(&id.name)
            {
                let lowered_args: Vec<HirExpr> =
                    args.iter().map(|a| self.check_expr(a, None)).collect();
                if lowered_args.len() != 1 {
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "Type conversion '{}' expects 1 argument, found {}.",
                            id.name,
                            lowered_args.len()
                        ),
                        span,
                        "expected 1 argument",
                    );
                } else if !lowered_args[0].ty.is_error() && !lowered_args[0].ty.is_numeric() {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Cannot convert '{}' to numeric type '{}'; expected a numeric operand.",
                            lowered_args[0].ty, target_ty
                        ),
                        lowered_args[0].span,
                        format!("expected numeric value for '{target_ty}(...)'"),
                    );
                }
                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::BuiltinCast(target_ty.clone()),
                        args: lowered_args,
                    },
                    ty: target_ty,
                    span,
                };
            }

            if id.name == "print"
                && self.lookup_local("print").is_none()
                && !self.lowerer.fn_map.contains_key("print")
            {
                let lowered_args: Vec<HirExpr> =
                    args.iter().map(|a| self.check_expr(a, None)).collect();
                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::BuiltinPrint,
                        args: lowered_args,
                    },
                    ty: Ty::Unit,
                    span,
                };
            }

            if self.lookup_local(&id.name).is_none()
                && let Some(&fn_id) = self.lowerer.fn_map.get(&id.name)
            {
                let sig = self.lowerer.fn_sigs[fn_id.0].clone();
                if args.len() < sig.min_arity() || args.len() > sig.max_arity() {
                    let expected_desc = if sig.min_arity() == sig.max_arity() {
                        format!("{}", sig.max_arity())
                    } else {
                        format!("{}..={}", sig.min_arity(), sig.max_arity())
                    };
                    self.lowerer.diagnostics.push(
                        Diagnostic::builder(
                            ErrorCode::E4003,
                            format!(
                                "Function '{}' expects {} argument(s), found {}.",
                                sig.name,
                                expected_desc,
                                args.len()
                            ),
                        )
                        .with_span(self.lowerer.source.diagnostic_span(
                            span,
                            SpanRole::Primary,
                            Some(format!("expected {expected_desc} argument(s)")),
                            true,
                        ))
                        .with_context_symbol(sig.to_context_symbol())
                        .build(),
                    );
                }

                let mut lowered_args = Vec::with_capacity(args.len());
                for (i, arg) in args.iter().enumerate() {
                    let param_ty = sig.params.get(i).map(|p| &p.ty);
                    let checked = self.check_expr(arg, param_ty);
                    if let Some(expected_ty) = param_ty {
                        self.expect_assignable(
                            expected_ty,
                            &checked.ty,
                            checked.span,
                            &format!("argument {} to '{}'", i + 1, sig.name),
                        );
                    }
                    lowered_args.push(checked);
                }

                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::Function(fn_id),
                        args: lowered_args,
                    },
                    ty: sig.return_type,
                    span,
                };
            }
        }

        // Indirect / function-value call
        let checked_callee = self.check_expr(callee, None);
        let mut lowered_args = Vec::with_capacity(args.len());
        match checked_callee.ty.clone() {
            Ty::Fn { params, ret } => {
                if args.len() != params.len() {
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "Expected {} argument(s), found {}.",
                            params.len(),
                            args.len()
                        ),
                        span,
                        format!("expected {} argument(s)", params.len()),
                    );
                }
                for (i, arg) in args.iter().enumerate() {
                    let expected = params.get(i);
                    let checked = self.check_expr(arg, expected);
                    if let Some(exp) = expected {
                        self.expect_assignable(exp, &checked.ty, checked.span, "call argument");
                    }
                    lowered_args.push(checked);
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::Dynamic(Box::new(checked_callee)),
                        args: lowered_args,
                    },
                    ty: *ret,
                    span,
                }
            }
            Ty::Error => {
                for arg in args {
                    lowered_args.push(self.check_expr(arg, None));
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::Dynamic(Box::new(checked_callee)),
                        args: lowered_args,
                    },
                    ty: Ty::Error,
                    span,
                }
            }
            other => {
                self.lowerer.emit_error(
                    ErrorCode::E4005,
                    format!("Expression of type '{other}' is not callable."),
                    checked_callee.span,
                    "not a function",
                );
                for arg in args {
                    lowered_args.push(self.check_expr(arg, None));
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::Dynamic(Box::new(checked_callee)),
                        args: lowered_args,
                    },
                    ty: Ty::Error,
                    span,
                }
            }
        }
    }
}

fn block_always_returns(block: &HirBlock) -> bool {
    for stmt in &block.stmts {
        match stmt {
            HirStmt::Return { .. } => return true,
            HirStmt::Expr(e) if expr_always_returns(e) => return true,
            _ => {}
        }
    }
    block.tail_expr.as_deref().is_some_and(expr_always_returns)
}

fn expr_always_returns(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::If {
            then_branch,
            else_branch: Some(el),
            ..
        } => block_always_returns(then_branch) && expr_always_returns(el),
        HirExprKind::Block(b) => block_always_returns(b),
        _ => false,
    }
}
