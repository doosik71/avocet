//! Outlines the inline callbacks of structured concurrency calls before ownership analysis.

use std::collections::{BTreeSet, HashSet};

use avocet_hir::{FnId, FnSig, HirParam, LocalInfo, Ty};

use crate::{
    MirBlock, MirCallArg, MirCallee, MirExpr, MirExprKind, MirFn, MirProgram, MirStmt,
    MirStringPart,
};

pub(crate) fn outline_tasks(program: &mut MirProgram) -> bool {
    let mut outliner = Outliner {
        first: program.functions.len(),
        outlined: Vec::new(),
        value_targets: program
            .functions
            .iter()
            .filter(|f| {
                !f.sig.is_async
                    && f.sig.generic_params.is_empty()
                    && f.sig.params.iter().all(|p| !p.is_mut)
            })
            .map(|f| (f.sig.id, f.sig.name.clone()))
            .collect(),
    };
    for f in program
        .functions
        .iter_mut()
        .chain(program.impls.iter_mut().flat_map(|imp| &mut imp.methods))
        .filter(|f| f.sig.generic_params.is_empty())
    {
        let before = outliner.outlined.len();
        outliner.block(&mut f.body, &f.locals, &f.cfg);
        if before != outliner.outlined.len() {
            keep_used_locals(&f.body, &mut f.locals, &f.sig.params);
        }
    }
    for test in &mut program.tests {
        let before = outliner.outlined.len();
        outliner.block(&mut test.body, &test.locals, &test.cfg);
        if before != outliner.outlined.len() {
            keep_used_locals(&test.body, &mut test.locals, &[]);
        }
    }
    let changed = !outliner.outlined.is_empty();
    program.functions.extend(outliner.outlined);
    changed
}

// Preserve HIR local IDs: the analyses that index by ID can keep using the original positions.
fn keep_used_locals(body: &MirBlock, locals: &mut [LocalInfo], params: &[HirParam]) {
    let mut defined = HashSet::new();
    let mut used = BTreeSet::new();
    crate::promote::collect_block_local_uses(body, &mut defined, &mut used);
    used.extend(defined.into_iter().map(|id| id.0));
    used.extend(params.iter().map(|p| p.local_id.0));
    for local in locals.iter_mut().filter(|l| !used.contains(&l.id.0)) {
        local.ty = Ty::Unit;
    }
}

struct Outliner {
    first: usize,
    outlined: Vec<MirFn>,
    value_targets: std::collections::HashMap<FnId, String>,
}

impl Outliner {
    fn block(&mut self, block: &mut MirBlock, locals: &[LocalInfo], cfg: &crate::MirCfgBody) {
        for stmt in &mut block.stmts {
            match stmt {
                MirStmt::Let { value, .. }
                | MirStmt::Expr(value)
                | MirStmt::Defer { body: value, .. } => {
                    self.expr(value, locals, cfg);
                }
                MirStmt::Assign { target, value, .. } => {
                    self.expr(target, locals, cfg);
                    self.expr(value, locals, cfg);
                }
                MirStmt::Return {
                    value: Some(value), ..
                } => self.expr(value, locals, cfg),
                MirStmt::Assert {
                    condition, message, ..
                } => {
                    self.expr(condition, locals, cfg);
                    if let Some(message) = message {
                        self.expr(message, locals, cfg);
                    }
                }
                MirStmt::While {
                    condition, body, ..
                }
                | MirStmt::For {
                    iterable: condition,
                    body,
                    ..
                } => {
                    self.expr(condition, locals, cfg);
                    self.block(body, locals, cfg);
                }
                _ => {}
            }
        }
        if let Some(tail) = &mut block.tail_expr {
            self.expr(tail, locals, cfg);
        }
    }

    fn expr(&mut self, expr: &mut MirExpr, locals: &[LocalInfo], cfg: &crate::MirCfgBody) {
        match &mut expr.kind {
            MirExprKind::Call { callee, args } => {
                let kind = match callee {
                    MirCallee::ImportedFunction { module, name }
                        if module == "task" && name == "scope" =>
                    {
                        Some(("scope", None))
                    }
                    MirCallee::ImportedFunction { module, name }
                        if module == "task" && name == "timeout" && args.len() == 2 =>
                    {
                        Some(("timeout", Some(args[0].expr.clone())))
                    }
                    MirCallee::Method {
                        receiver, method, ..
                    } if receiver.ty.named_type_name() == Some("TaskScope")
                        && method == "spawn" =>
                    {
                        Some(("spawn", Some((**receiver).clone())))
                    }
                    _ => None,
                };
                if let Some((kind, receiver)) = kind
                    && let Some(arg) = args.last()
                    && let MirExprKind::Lambda { params, body } = &arg.expr.kind
                    && params.len() == usize::from(kind == "scope")
                    && let Some(captures) = self.outline(kind, params, body, locals, cfg)
                {
                    let target = self.outlined.last().unwrap().sig.name.clone();
                    *args = receiver
                        .into_iter()
                        .chain(captures)
                        .map(|expr| MirCallArg {
                            span: expr.span,
                            expr,
                            pass_by_mut: false,
                        })
                        .collect();
                    *callee = MirCallee::ImportedFunction {
                        module: "task".into(),
                        name: format!("__{kind}${target}"),
                    };
                    return;
                }
                match callee {
                    MirCallee::Method { receiver, .. } | MirCallee::Dynamic(receiver) => {
                        self.expr(receiver, locals, cfg)
                    }
                    _ => {}
                }
                let kernel = match callee {
                    MirCallee::ImportedFunction { module, name } => {
                        crate::kernel_safety::kernel_arg_index(module, name)
                    }
                    _ => None,
                };
                for (index, arg) in args.iter_mut().enumerate() {
                    if Some(index) != kernel {
                        self.expr(&mut arg.expr, locals, cfg);
                    }
                }
            }
            MirExprKind::Lambda { params, body } => {
                if let Some(captures) = self.outline("closure", params, body, locals, cfg) {
                    let target = &self.outlined.last().unwrap().sig.name;
                    expr.kind = MirExprKind::Call {
                        callee: MirCallee::ImportedFunction {
                            module: "value".into(),
                            name: format!("__closure${target}"),
                        },
                        args: captures
                            .into_iter()
                            .map(|expr| MirCallArg {
                                span: expr.span,
                                expr,
                                pass_by_mut: false,
                            })
                            .collect(),
                    };
                }
            }
            MirExprKind::FnRef(id) if self.value_targets.contains_key(id) => {
                expr.kind = MirExprKind::Call {
                    callee: MirCallee::ImportedFunction {
                        module: "value".into(),
                        name: format!("__closure${}", self.value_targets[id]),
                    },
                    args: Vec::new(),
                };
            }
            MirExprKind::MapLit(entries) => {
                for entry in entries {
                    self.expr(&mut entry.key, locals, cfg);
                    self.expr(&mut entry.value, locals, cfg);
                }
            }
            MirExprKind::Unary { operand, .. }
            | MirExprKind::Try(operand)
            | MirExprKind::Old { inner: operand, .. }
            | MirExprKind::Field { base: operand, .. } => self.expr(operand, locals, cfg),
            MirExprKind::Binary { left, right, .. }
            | MirExprKind::Index {
                base: left,
                index: right,
            } => {
                self.expr(left, locals, cfg);
                self.expr(right, locals, cfg);
            }
            MirExprKind::Block(block) => self.block(block, locals, cfg),
            MirExprKind::AsyncBlock(_) => {
                if let Some(captures) = self.outline("block", &[], expr, locals, cfg) {
                    let target = self.outlined.last().unwrap().sig.id;
                    expr.kind = MirExprKind::Call {
                        callee: MirCallee::Function(target),
                        args: captures
                            .into_iter()
                            .map(|expr| MirCallArg {
                                span: expr.span,
                                expr,
                                pass_by_mut: false,
                            })
                            .collect(),
                    };
                }
            }
            MirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.expr(condition, locals, cfg);
                self.block(then_branch, locals, cfg);
                if let Some(branch) = else_branch {
                    self.expr(branch, locals, cfg);
                }
            }
            MirExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee, locals, cfg);
                for arm in arms {
                    if let Some(guard) = &mut arm.guard {
                        self.expr(guard, locals, cfg);
                    }
                    self.expr(&mut arm.body, locals, cfg);
                }
            }
            MirExprKind::TupleLit(values) | MirExprKind::ListLit(values) => {
                for value in values {
                    self.expr(value, locals, cfg);
                }
            }
            MirExprKind::StructLit { fields, .. } => {
                for field in fields {
                    self.expr(&mut field.value, locals, cfg);
                }
            }
            MirExprKind::StringInterp(parts) => {
                for part in parts {
                    if let MirStringPart::Expr { expr, .. } = part {
                        self.expr(expr, locals, cfg);
                    }
                }
            }
            _ => {}
        }
    }

    fn outline(
        &mut self,
        kind: &str,
        params: &[avocet_hir::HirLambdaParam],
        expr: &MirExpr,
        locals: &[LocalInfo],
        cfg: &crate::MirCfgBody,
    ) -> Option<Vec<MirExpr>> {
        let mut defined = params.iter().map(|p| p.local_id).collect();
        let mut referenced = BTreeSet::new();
        crate::promote::collect_expr_local_uses(expr, &mut defined, &mut referenced);
        let captured: Vec<_> = referenced
            .into_iter()
            .filter(|id| !defined.contains(&avocet_hir::LocalId(*id)))
            .map(|id| &locals[id])
            .collect();
        // Outlined functions borrow their captures. Mutable bindings need a writable
        // capture representation, and scoped capabilities cannot outlive their scope.
        if captured
            .iter()
            .any(|l| l.is_mut || crate::ty_contains_task_capability(&l.ty).is_some())
        {
            return None;
        }
        if kind == "spawn" && matches!(expr.ty, Ty::F32 | Ty::F64) {
            return None;
        }
        let function_params: Vec<_> = params
            .iter()
            .map(|p| &locals[p.local_id.0])
            .chain(captured.iter().copied())
            .map(|local| HirParam {
                local_id: local.id,
                name: local.name.clone(),
                is_mut: false,
                is_self: false,
                ty: local.ty.clone(),
                has_default: false,
                span: local.decl_span,
                insert_mut_at: local.decl_span.start,
            })
            .collect();
        let mut body = match &expr.kind {
            MirExprKind::Block(block) | MirExprKind::AsyncBlock(block) => block.clone(),
            _ => MirBlock {
                stmts: Vec::new(),
                tail_expr: Some(Box::new(expr.clone())),
                ty: expr.ty.clone(),
                span: expr.span,
            },
        };
        self.block(&mut body, locals, cfg);
        let id = self.first + self.outlined.len();
        let mut function_locals = locals.to_vec();
        keep_used_locals(&body, &mut function_locals, &function_params);
        let name = format!("${kind}${id}");
        let mut cfg = cfg.clone();
        cfg.name.clone_from(&name);
        self.outlined.push(MirFn {
            sig: FnSig {
                id: FnId(id),
                is_pub: false,
                is_async: kind != "closure",
                name,
                generic_params: Vec::new(),
                generic_bounds: Vec::new(),
                params: function_params,
                return_type: expr.ty.clone(),
                contract_texts: Vec::new(),
                span: expr.span,
            },
            locals: function_locals,
            contracts: Vec::new(),
            body,
            cfg,
            async_sm: None,
        });
        Some(
            captured
                .into_iter()
                .map(|local| MirExpr {
                    kind: MirExprKind::Local(local.id),
                    ty: local.ty.clone(),
                    span: expr.span,
                })
                .collect(),
        )
    }
}
