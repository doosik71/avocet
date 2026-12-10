//! Generic Monomorphization Pipeline (Week 21).
//!
//! Specializes every call to a generic function (`!sig.generic_params.is_empty()`)
//! into a concrete monomorphized `MirFn` with concrete parameter/return/local types
//! (e.g., `identity<i64>` -> `identity__i64`, `identity<f64>` -> `identity__f64`,
//! `render_item<Temperature>` -> `render_item__Temperature`), recursively specializing
//! transitive generic calls so Cranelift emits zero-overhead native code for each type.
//!
//! [`crate::lower_and_check`] runs this before Perceus and rebuilds every CFG body, so each
//! specialization gets ownership instructions for its concrete types.

use std::collections::HashMap;

use crate::mir::{
    MirBlock, MirCallee, MirExpr, MirExprKind, MirFn, MirProgram, MirStmt, MirStringPart,
};
use avocet_hir::{FnId, HirContract, HirExpr, HirExprKind, HirPattern, HirPatternKind, Ty};

/// Monomorphizes all reachable generic function instantiations in `program`, returning
/// a self-contained [`MirProgram`] where every concrete call targets a concrete `FnId`.
/// A program that is already monomorphized comes back unchanged.
pub fn monomorphize_program(program: &MirProgram) -> MirProgram {
    let mut out = program.clone();
    let templates: Vec<MirFn> = program.functions.clone();
    let mut cache: HashMap<(FnId, Vec<Ty>), FnId> = HashMap::new();
    let mut worklist: Vec<usize> = Vec::new();

    // Rewrite calls in all non-generic functions, impl methods, and inline tests.
    let orig_fn_count = out.functions.len();
    for idx in 0..orig_fn_count {
        if out.functions[idx].sig.generic_params.is_empty() {
            let mut body = out.functions[idx].body.clone();
            rewrite_block(
                &mut body,
                &templates,
                &mut out.functions,
                &mut cache,
                &mut worklist,
            );
            out.functions[idx].body = body;
        }
    }
    for imp in &mut out.impls {
        for m in &mut imp.methods {
            if m.sig.generic_params.is_empty() {
                rewrite_block(
                    &mut m.body,
                    &templates,
                    &mut out.functions,
                    &mut cache,
                    &mut worklist,
                );
            }
        }
    }
    for t in &mut out.tests {
        rewrite_block(
            &mut t.body,
            &templates,
            &mut out.functions,
            &mut cache,
            &mut worklist,
        );
    }

    // Drain worklist to monomorphize transitive generic calls inside specialized bodies.
    while let Some(spec_idx) = worklist.pop() {
        let mut body = out.functions[spec_idx].body.clone();
        rewrite_block(
            &mut body,
            &templates,
            &mut out.functions,
            &mut cache,
            &mut worklist,
        );
        out.functions[spec_idx].body = body;
    }

    out
}

fn rewrite_block(
    block: &mut MirBlock,
    templates: &[MirFn],
    functions: &mut Vec<MirFn>,
    cache: &mut HashMap<(FnId, Vec<Ty>), FnId>,
    worklist: &mut Vec<usize>,
) {
    for stmt in &mut block.stmts {
        rewrite_stmt(stmt, templates, functions, cache, worklist);
    }
    if let Some(tail) = &mut block.tail_expr {
        rewrite_expr(tail, templates, functions, cache, worklist);
    }
}

fn rewrite_stmt(
    stmt: &mut MirStmt,
    templates: &[MirFn],
    functions: &mut Vec<MirFn>,
    cache: &mut HashMap<(FnId, Vec<Ty>), FnId>,
    worklist: &mut Vec<usize>,
) {
    match stmt {
        MirStmt::Let { value, .. } | MirStmt::Defer { body: value, .. } | MirStmt::Expr(value) => {
            rewrite_expr(value, templates, functions, cache, worklist);
        }
        MirStmt::Assign { target, value, .. } => {
            rewrite_expr(target, templates, functions, cache, worklist);
            rewrite_expr(value, templates, functions, cache, worklist);
        }
        MirStmt::Return { value: Some(v), .. } => {
            rewrite_expr(v, templates, functions, cache, worklist);
        }
        MirStmt::Assert {
            condition, message, ..
        } => {
            rewrite_expr(condition, templates, functions, cache, worklist);
            if let Some(m) = message {
                rewrite_expr(m, templates, functions, cache, worklist);
            }
        }
        MirStmt::While {
            condition, body, ..
        } => {
            rewrite_expr(condition, templates, functions, cache, worklist);
            rewrite_block(body, templates, functions, cache, worklist);
        }
        MirStmt::For { iterable, body, .. } => {
            rewrite_expr(iterable, templates, functions, cache, worklist);
            rewrite_block(body, templates, functions, cache, worklist);
        }
        MirStmt::Const(_) | MirStmt::Return { value: None, .. } => {}
    }
}

fn rewrite_expr(
    expr: &mut MirExpr,
    templates: &[MirFn],
    functions: &mut Vec<MirFn>,
    cache: &mut HashMap<(FnId, Vec<Ty>), FnId>,
    worklist: &mut Vec<usize>,
) {
    let call_ret_ty = expr.ty.clone();
    match &mut expr.kind {
        MirExprKind::Call { callee, args } => {
            for a in args.iter_mut() {
                rewrite_expr(&mut a.expr, templates, functions, cache, worklist);
            }
            match callee {
                MirCallee::Method { receiver, .. } => {
                    rewrite_expr(receiver, templates, functions, cache, worklist);
                }
                MirCallee::Dynamic(inner) => {
                    rewrite_expr(inner, templates, functions, cache, worklist);
                }
                MirCallee::Function(fn_id) => {
                    if let Some(tmpl) = templates.get(fn_id.0)
                        && !tmpl.sig.generic_params.is_empty()
                    {
                        let subst = infer_call_subst(tmpl, args, &call_ret_ty);
                        let concrete_args: Vec<Ty> = tmpl
                            .sig
                            .generic_params
                            .iter()
                            .map(|gp| {
                                subst.get(gp).cloned().unwrap_or(Ty::Named {
                                    name: gp.clone(),
                                    args: Vec::new(),
                                })
                            })
                            .collect();
                        let key = (*fn_id, concrete_args.clone());
                        let spec_id = if let Some(&existing) = cache.get(&key) {
                            existing
                        } else {
                            let new_id = FnId(functions.len());
                            let spec_fn = instantiate_fn(tmpl, new_id, &concrete_args, &subst);
                            functions.push(spec_fn);
                            cache.insert(key, new_id);
                            worklist.push(new_id.0);
                            new_id
                        };
                        *fn_id = spec_id;
                    }
                }
                _ => {}
            }
        }
        MirExprKind::StringInterp(parts) => {
            for p in parts {
                if let MirStringPart::Expr { expr: inner, .. } = p {
                    rewrite_expr(inner, templates, functions, cache, worklist);
                }
            }
        }
        MirExprKind::ListLit(elems) | MirExprKind::TupleLit(elems) => {
            for e in elems {
                rewrite_expr(e, templates, functions, cache, worklist);
            }
        }
        MirExprKind::MapLit(entries) => {
            for e in entries {
                rewrite_expr(&mut e.key, templates, functions, cache, worklist);
                rewrite_expr(&mut e.value, templates, functions, cache, worklist);
            }
        }
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                rewrite_expr(&mut f.value, templates, functions, cache, worklist);
            }
        }
        MirExprKind::Lambda { body, .. }
        | MirExprKind::Unary { operand: body, .. }
        | MirExprKind::Try(body)
        | MirExprKind::Old { inner: body, .. } => {
            rewrite_expr(body, templates, functions, cache, worklist);
        }
        MirExprKind::Binary { left, right, .. } => {
            rewrite_expr(left, templates, functions, cache, worklist);
            rewrite_expr(right, templates, functions, cache, worklist);
        }
        MirExprKind::Field { base, .. } => {
            rewrite_expr(base, templates, functions, cache, worklist);
        }
        MirExprKind::Index { base, index } => {
            rewrite_expr(base, templates, functions, cache, worklist);
            rewrite_expr(index, templates, functions, cache, worklist);
        }
        MirExprKind::Match { scrutinee, arms } => {
            rewrite_expr(scrutinee, templates, functions, cache, worklist);
            for a in arms {
                if let Some(g) = &mut a.guard {
                    rewrite_expr(g, templates, functions, cache, worklist);
                }
                rewrite_expr(&mut a.body, templates, functions, cache, worklist);
            }
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            rewrite_expr(condition, templates, functions, cache, worklist);
            rewrite_block(then_branch, templates, functions, cache, worklist);
            if let Some(eb) = else_branch {
                rewrite_expr(eb, templates, functions, cache, worklist);
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
            rewrite_block(b, templates, functions, cache, worklist);
        }
        _ => {}
    }
}

fn infer_call_subst(
    tmpl: &MirFn,
    args: &[crate::mir::MirCallArg],
    call_ret_ty: &Ty,
) -> HashMap<String, Ty> {
    let mut subst = HashMap::new();
    for (p, a) in tmpl.sig.params.iter().zip(args.iter()) {
        unify_param_ty(&p.ty, &a.expr.ty, &tmpl.sig.generic_params, &mut subst);
    }
    unify_param_ty(
        &tmpl.sig.return_type,
        call_ret_ty,
        &tmpl.sig.generic_params,
        &mut subst,
    );
    subst
}

fn unify_param_ty(
    pattern: &Ty,
    concrete: &Ty,
    gparams: &[String],
    subst: &mut HashMap<String, Ty>,
) {
    match pattern {
        Ty::Named { name, args } if args.is_empty() && gparams.iter().any(|g| g == name) => {
            if *concrete != Ty::Error {
                subst
                    .entry(name.clone())
                    .or_insert_with(|| concrete.clone());
            }
        }
        Ty::Named { name, args } => {
            if let Ty::Named {
                name: cname,
                args: cargs,
            } = concrete
                && name == cname
            {
                for (p, c) in args.iter().zip(cargs.iter()) {
                    unify_param_ty(p, c, gparams, subst);
                }
            }
        }
        Ty::List(pe) => {
            if let Ty::List(ce) = concrete {
                unify_param_ty(pe, ce, gparams, subst);
            }
        }
        Ty::Optional(pe) => {
            if let Ty::Optional(ce) = concrete {
                unify_param_ty(pe, ce, gparams, subst);
            }
        }
        Ty::Result { ok, err } => {
            if let Ty::Result { ok: cok, err: cerr } = concrete {
                unify_param_ty(ok, cok, gparams, subst);
                unify_param_ty(err, cerr, gparams, subst);
            }
        }
        Ty::Tuple(pes) => {
            if let Ty::Tuple(ces) = concrete {
                for (p, c) in pes.iter().zip(ces.iter()) {
                    unify_param_ty(p, c, gparams, subst);
                }
            }
        }
        Ty::Map { key, value } => {
            if let Ty::Map {
                key: ckey,
                value: cval,
            } = concrete
            {
                unify_param_ty(key, ckey, gparams, subst);
                unify_param_ty(value, cval, gparams, subst);
            }
        }
        _ => {}
    }
}

fn mangle_ty(ty: &Ty) -> String {
    match ty {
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
        Ty::Str => "str".to_string(),
        Ty::Unit => "unit".to_string(),
        Ty::Named { name, args } => {
            if args.is_empty() {
                name.replace('.', "_")
            } else {
                let inner: Vec<String> = args.iter().map(mangle_ty).collect();
                format!("{}__{}", name.replace('.', "_"), inner.join("_"))
            }
        }
        Ty::List(e) => format!("list_{}", mangle_ty(e)),
        Ty::Optional(e) => format!("opt_{}", mangle_ty(e)),
        Ty::Result { ok, err } => format!("res_{}_{}", mangle_ty(ok), mangle_ty(err)),
        Ty::Tuple(es) => {
            let inner: Vec<String> = es.iter().map(mangle_ty).collect();
            format!("tup_{}", inner.join("_"))
        }
        Ty::Map { key, value } => format!("map_{}_{}", mangle_ty(key), mangle_ty(value)),
        Ty::Fn { .. } => "fn".to_string(),
        Ty::Error => "err".to_string(),
    }
}

fn instantiate_fn(
    tmpl: &MirFn,
    new_id: FnId,
    concrete_args: &[Ty],
    subst: &HashMap<String, Ty>,
) -> MirFn {
    let mut spec = tmpl.clone();
    let suffix: Vec<String> = concrete_args.iter().map(mangle_ty).collect();
    spec.sig.id = new_id;
    spec.sig.name = format!("{}__{}", tmpl.sig.name, suffix.join("_"));
    spec.sig.generic_params.clear();
    spec.sig.generic_bounds.clear();
    for p in &mut spec.sig.params {
        p.ty = subst_ty(&p.ty, subst);
    }
    spec.sig.return_type = subst_ty(&spec.sig.return_type, subst);

    for l in &mut spec.locals {
        l.ty = subst_ty(&l.ty, subst);
    }
    for c in &mut spec.contracts {
        subst_contract(c, subst);
    }
    subst_block(&mut spec.body, subst);
    spec.cfg.name = spec.sig.name.clone();
    for p in &mut spec.cfg.params {
        p.ty = subst_ty(&p.ty, subst);
    }
    for l in &mut spec.cfg.locals {
        l.ty = subst_ty(&l.ty, subst);
    }
    for t in &mut spec.cfg.temps {
        t.ty = subst_ty(&t.ty, subst);
    }
    spec.cfg.return_type = subst_ty(&spec.cfg.return_type, subst);
    spec
}

fn subst_ty(ty: &Ty, subst: &HashMap<String, Ty>) -> Ty {
    match ty {
        Ty::Named { name, args } => {
            if args.is_empty()
                && let Some(rep) = subst.get(name)
            {
                return rep.clone();
            }
            Ty::Named {
                name: name.clone(),
                args: args.iter().map(|a| subst_ty(a, subst)).collect(),
            }
        }
        Ty::List(e) => Ty::List(Box::new(subst_ty(e, subst))),
        Ty::Optional(e) => Ty::Optional(Box::new(subst_ty(e, subst))),
        Ty::Map { key, value } => Ty::Map {
            key: Box::new(subst_ty(key, subst)),
            value: Box::new(subst_ty(value, subst)),
        },
        Ty::Result { ok, err } => Ty::Result {
            ok: Box::new(subst_ty(ok, subst)),
            err: Box::new(subst_ty(err, subst)),
        },
        Ty::Tuple(es) => Ty::Tuple(es.iter().map(|e| subst_ty(e, subst)).collect()),
        Ty::Fn { params, ret } => Ty::Fn {
            params: params.iter().map(|p| subst_ty(p, subst)).collect(),
            ret: Box::new(subst_ty(ret, subst)),
        },
        other => other.clone(),
    }
}

fn subst_contract(c: &mut HirContract, subst: &HashMap<String, Ty>) {
    subst_hir_expr(&mut c.condition, subst);
}

/// Substitutes type parameters in contract and invariant expressions.
pub fn subst_hir_expr(expr: &mut HirExpr, subst: &HashMap<String, Ty>) {
    expr.ty = subst_ty(&expr.ty, subst);
    match &mut expr.kind {
        HirExprKind::Unary { operand, .. }
        | HirExprKind::Try(operand)
        | HirExprKind::Old { inner: operand, .. } => subst_hir_expr(operand, subst),
        HirExprKind::Binary { left, right, .. } => {
            subst_hir_expr(left, subst);
            subst_hir_expr(right, subst);
        }
        HirExprKind::Call { args, .. } => {
            for a in args {
                subst_hir_expr(a, subst);
            }
        }
        HirExprKind::Field { base, .. } => subst_hir_expr(base, subst),
        HirExprKind::Index { base, index } => {
            subst_hir_expr(base, subst);
            subst_hir_expr(index, subst);
        }
        _ => {}
    }
}

fn subst_block(block: &mut MirBlock, subst: &HashMap<String, Ty>) {
    block.ty = subst_ty(&block.ty, subst);
    for stmt in &mut block.stmts {
        subst_stmt(stmt, subst);
    }
    if let Some(tail) = &mut block.tail_expr {
        subst_expr(tail, subst);
    }
}

fn subst_stmt(stmt: &mut MirStmt, subst: &HashMap<String, Ty>) {
    match stmt {
        MirStmt::Let { value, .. } | MirStmt::Defer { body: value, .. } | MirStmt::Expr(value) => {
            subst_expr(value, subst);
        }
        MirStmt::Assign { target, value, .. } => {
            subst_expr(target, subst);
            subst_expr(value, subst);
        }
        MirStmt::Return { value: Some(v), .. } => subst_expr(v, subst),
        MirStmt::Assert {
            condition, message, ..
        } => {
            subst_expr(condition, subst);
            if let Some(m) = message {
                subst_expr(m, subst);
            }
        }
        MirStmt::While {
            condition, body, ..
        } => {
            subst_expr(condition, subst);
            subst_block(body, subst);
        }
        MirStmt::For {
            pattern,
            iterable,
            body,
            ..
        } => {
            subst_pattern(pattern, subst);
            subst_expr(iterable, subst);
            subst_block(body, subst);
        }
        MirStmt::Const(_) | MirStmt::Return { value: None, .. } => {}
    }
}

fn subst_pattern(pat: &mut HirPattern, subst: &HashMap<String, Ty>) {
    pat.ty = subst_ty(&pat.ty, subst);
    match &mut pat.kind {
        HirPatternKind::Some(inner) | HirPatternKind::Ok(inner) | HirPatternKind::Err(inner) => {
            subst_pattern(inner, subst)
        }
        HirPatternKind::Tuple(elems) | HirPatternKind::EnumVariant { args: elems, .. } => {
            for e in elems {
                subst_pattern(e, subst);
            }
        }
        HirPatternKind::StructVariant { fields, .. } => {
            for (_, p) in fields {
                subst_pattern(p, subst);
            }
        }
        _ => {}
    }
}

fn subst_expr(expr: &mut MirExpr, subst: &HashMap<String, Ty>) {
    expr.ty = subst_ty(&expr.ty, subst);
    match &mut expr.kind {
        MirExprKind::Call { callee, args } => {
            match callee {
                MirCallee::Method { receiver, .. } => subst_expr(receiver, subst),
                MirCallee::Dynamic(inner) => subst_expr(inner, subst),
                MirCallee::BuiltinCast(t) => *t = subst_ty(t, subst),
                _ => {}
            }
            for a in args {
                subst_expr(&mut a.expr, subst);
            }
        }
        MirExprKind::StringInterp(parts) => {
            for p in parts {
                if let MirStringPart::Expr { expr: inner, .. } = p {
                    subst_expr(inner, subst);
                }
            }
        }
        MirExprKind::ListLit(elems) | MirExprKind::TupleLit(elems) => {
            for e in elems {
                subst_expr(e, subst);
            }
        }
        MirExprKind::MapLit(entries) => {
            for e in entries {
                subst_expr(&mut e.key, subst);
                subst_expr(&mut e.value, subst);
            }
        }
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                subst_expr(&mut f.value, subst);
            }
        }
        MirExprKind::Lambda { body, .. }
        | MirExprKind::Unary { operand: body, .. }
        | MirExprKind::Try(body)
        | MirExprKind::Old { inner: body, .. } => subst_expr(body, subst),
        MirExprKind::Binary { left, right, .. } => {
            subst_expr(left, subst);
            subst_expr(right, subst);
        }
        MirExprKind::Field { base, .. } => subst_expr(base, subst),
        MirExprKind::Index { base, index } => {
            subst_expr(base, subst);
            subst_expr(index, subst);
        }
        MirExprKind::Match { scrutinee, arms } => {
            subst_expr(scrutinee, subst);
            for a in arms {
                subst_pattern(&mut a.pattern, subst);
                if let Some(g) = &mut a.guard {
                    subst_expr(g, subst);
                }
                subst_expr(&mut a.body, subst);
            }
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            subst_expr(condition, subst);
            subst_block(then_branch, subst);
            if let Some(eb) = else_branch {
                subst_expr(eb, subst);
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => subst_block(b, subst),
        _ => {}
    }
}
