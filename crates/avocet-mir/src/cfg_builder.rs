//! CFG MIR builder: lowers typed HIR/MIR functions, impl methods, and inline tests
//! into explicit basic blocks with LIFO `defer` cleanup on all exit paths (normal
//! return, scope exit, and `?` early propagation) and `requires`/`ensures`/`invariant`
//! contract checks.

use std::collections::HashMap;

use avocet_diag::{ByteSpan, SourceFile};
use avocet_hir::{
    FnSig, HirContract, HirEnum, HirExpr, HirExprKind, HirInvariant, HirPattern, HirPatternKind,
    HirStruct, LocalId, LocalInfo, StructId, Ty,
};
use avocet_parser::{AssignOp, BinaryOp, ContractKind};

use crate::cfg::{
    BasicBlock, BlockId, ContractCheckKind, InvariantPhase, MirCfgArg, MirCfgBody, MirCfgLocal,
    MirCfgParam, MirInst, MirOperand, MirPlace, MirRvalue, MirTempInfo, MirTerminator,
    ParamOwnership, TempId,
};
use crate::mir::{MirBlock, MirCallee, MirExpr, MirExprKind, MirStmt, MirStringPart};

mod json;

#[derive(Clone)]
struct DeferEntry {
    scope_depth: usize,
    defer_index: usize,
    body: MirExpr,
    summary: String,
    span: ByteSpan,
}

#[derive(Clone)]
struct ScopeFrame {
    depth: usize,
    locals: Vec<(LocalId, String)>,
    defers: Vec<DeferEntry>,
}

struct ParamInvariants {
    param_name: String,
    struct_name: String,
    clauses: Vec<(String, ByteSpan)>,
}

/// Shared program metadata needed while lowering each function/method/test into CFG MIR.
pub(crate) struct CfgLoweringContext<'a> {
    pub(crate) source: &'a SourceFile,
    pub(crate) fn_names: Vec<String>,
    pub(crate) structs: &'a [HirStruct],
    pub(crate) enums: &'a [HirEnum],
    /// Structs and enums of imported modules, by their qualified names (`module.Type`).
    pub(crate) imported_structs: &'a [HirStruct],
    pub(crate) imported_enums: &'a [HirEnum],
    pub(crate) native_tasks: bool,
    struct_by_name: HashMap<String, StructId>,
}

impl<'a> CfgLoweringContext<'a> {
    pub(crate) fn new(
        source: &'a SourceFile,
        fn_sigs: &[FnSig],
        structs: &'a [HirStruct],
        enums: &'a [HirEnum],
        (imported_structs, imported_enums): (&'a [HirStruct], &'a [HirEnum]),
    ) -> Self {
        let fn_names = fn_sigs.iter().map(|s| s.name.clone()).collect();
        let mut struct_by_name = HashMap::new();
        for s in structs {
            struct_by_name.insert(s.name.clone(), s.id);
        }
        Self {
            source,
            fn_names,
            structs,
            enums,
            imported_structs,
            imported_enums,
            native_tasks: false,
            struct_by_name,
        }
    }

    fn struct_for_ty(&self, ty: &Ty) -> Option<&HirStruct> {
        match ty {
            Ty::Named { name, .. } => self
                .struct_by_name
                .get(name)
                .and_then(|id| self.structs.get(id.0))
                .or_else(|| self.imported_structs.iter().find(|s| s.name == *name)),
            _ => None,
        }
    }

    fn invariants_for_ty(&self, ty: &Ty) -> Option<(&str, &[HirInvariant])> {
        let s = self.struct_for_ty(ty)?;
        if s.invariants.is_empty() {
            None
        } else {
            Some((s.name.as_str(), s.invariants.as_slice()))
        }
    }

    pub(crate) fn build_fn_cfg(
        &self,
        display_name: String,
        sig: &FnSig,
        locals: &[LocalInfo],
        contracts: &[HirContract],
        body: &MirBlock,
    ) -> MirCfgBody {
        let mut params = Vec::new();
        for p in &sig.params {
            let local_id = p.local_id;
            params.push(MirCfgParam {
                local: local_id,
                name: p.name.clone(),
                ty: p.ty.clone(),
                is_mut: p.is_mut,
                ownership: if p.is_mut {
                    ParamOwnership::MutRef
                } else {
                    ParamOwnership::Borrowed
                },
            });
        }
        let mut builder = CfgFnBuilder::new(
            self,
            display_name,
            params,
            sig.return_type.clone(),
            locals,
            contracts,
        );
        builder.is_async = self.native_tasks && sig.is_async;
        builder.lower_function_body(body);
        builder.finish()
    }

    pub(crate) fn build_test_cfg(
        &self,
        test_name: &str,
        locals: &[LocalInfo],
        body: &MirBlock,
    ) -> MirCfgBody {
        let mut builder = CfgFnBuilder::new(
            self,
            format!("test \"{test_name}\""),
            Vec::new(),
            Ty::Unit,
            locals,
            &[],
        );
        builder.lower_function_body(body);
        builder.finish()
    }
}

type PatternPayload<'a> = Vec<(usize, &'a HirPattern, Ty)>;

struct CfgFnBuilder<'a> {
    ctx: &'a CfgLoweringContext<'a>,
    name: String,
    params: Vec<MirCfgParam>,
    return_type: Ty,
    locals: &'a [LocalInfo],
    contracts: &'a [HirContract],
    temps: Vec<MirTempInfo>,
    blocks: Vec<BasicBlock>,
    current_bb: BlockId,
    terminated: bool,
    scopes: Vec<ScopeFrame>,
    next_defer_index: usize,
    in_defer_unwind: bool,
    is_async: bool,
    /// `ffi.CStr` temps produced by `s.as_c_str()`, mapped to the borrowed `str` place that
    /// must stay pinned while a foreign call reads it (RFC-0004 rule 1).
    cstr_pin_sources: HashMap<TempId, MirPlace>,
}

impl<'a> CfgFnBuilder<'a> {
    fn new(
        ctx: &'a CfgLoweringContext<'a>,
        name: String,
        params: Vec<MirCfgParam>,
        return_type: Ty,
        locals: &'a [LocalInfo],
        contracts: &'a [HirContract],
    ) -> Self {
        let entry = BasicBlock {
            id: BlockId(0),
            label: "entry".to_string(),
            insts: Vec::new(),
            terminator: MirTerminator::Unreachable,
        };
        Self {
            ctx,
            name,
            params,
            return_type,
            locals,
            contracts,
            temps: Vec::new(),
            blocks: vec![entry],
            current_bb: BlockId(0),
            terminated: false,
            scopes: Vec::new(),
            next_defer_index: 0,
            in_defer_unwind: false,
            is_async: false,
            cstr_pin_sources: HashMap::new(),
        }
    }

    fn finish(self) -> MirCfgBody {
        let param_ids: std::collections::HashSet<LocalId> =
            self.params.iter().map(|p| p.local).collect();
        let cfg_locals = self
            .locals
            .iter()
            .map(|l| MirCfgLocal {
                id: l.id,
                name: l.name.clone(),
                ty: l.ty.clone(),
                is_mut: l.is_mut,
                is_param: param_ids.contains(&l.id),
                stack_promoted: false,
            })
            .collect();
        MirCfgBody {
            name: self.name,
            params: self.params,
            locals: cfg_locals,
            return_type: self.return_type,
            temps: self.temps,
            blocks: self.blocks,
            elided_rc_pairs: 0,
        }
    }

    fn new_block(&mut self, label: impl Into<String>) -> BlockId {
        let id = BlockId(self.blocks.len());
        self.blocks.push(BasicBlock {
            id,
            label: label.into(),
            insts: Vec::new(),
            terminator: MirTerminator::Unreachable,
        });
        id
    }

    fn switch_to(&mut self, bb: BlockId) {
        self.current_bb = bb;
        self.terminated = false;
    }

    fn new_temp(&mut self, ty: Ty) -> TempId {
        let id = TempId(self.temps.len());
        self.temps.push(MirTempInfo {
            id,
            ty,
            stack_promoted: false,
        });
        id
    }

    fn push_inst(&mut self, inst: MirInst) {
        if !self.terminated {
            self.blocks[self.current_bb.0].insts.push(inst);
        }
    }

    fn set_terminator(&mut self, term: MirTerminator) {
        if !self.terminated {
            self.blocks[self.current_bb.0].terminator = term;
            self.terminated = true;
        }
    }

    fn push_scope(&mut self) {
        let depth = self.scopes.len();
        self.scopes.push(ScopeFrame {
            depth,
            locals: Vec::new(),
            defers: Vec::new(),
        });
    }

    /// Pops the innermost lexical scope, emitting its `defer` cleanups in LIFO order
    /// followed by `StorageDead` markers when the current block is still live.
    fn pop_scope_normal(&mut self) {
        let Some(frame) = self.scopes.pop() else {
            return;
        };
        if self.terminated {
            return;
        }
        self.emit_defer_entries_lifo(&frame.defers);
        for (local, name) in frame.locals.into_iter().rev() {
            self.push_inst(MirInst::StorageDead { local, name });
        }
    }

    /// Emits all currently active `defer` cleanups from innermost scope to outermost scope
    /// in strict LIFO order, without destroying `self.scopes` (since other CFG branches
    /// remain inside those scopes).
    fn emit_all_active_defers_lifo(&mut self) {
        if self.in_defer_unwind {
            return;
        }
        let all_frames: Vec<ScopeFrame> = self.scopes.iter().rev().cloned().collect();
        for frame in &all_frames {
            self.emit_defer_entries_lifo(&frame.defers);
            for (local, name) in frame.locals.iter().rev() {
                self.push_inst(MirInst::StorageDead {
                    local: *local,
                    name: name.clone(),
                });
            }
        }
    }

    fn emit_cancellation_checkpoint(&mut self, span: ByteSpan) {
        if !self.is_async || self.in_defer_unwind || self.terminated {
            return;
        }
        let cancelled = self.assign_temp(
            Ty::Bool,
            MirRvalue::Call {
                callee: "task.is_cancelled".into(),
                args: Vec::new(),
            },
            span,
        );
        let cleanup = self.new_block("await.cancelled");
        let resume = self.new_block("await.resume");
        self.set_terminator(MirTerminator::SwitchBool {
            cond: cancelled,
            then_bb: cleanup,
            else_bb: resume,
        });
        self.switch_to(cleanup);
        self.emit_all_active_defers_lifo();
        if !self.terminated {
            self.set_terminator(MirTerminator::Return { value: None });
        }
        self.switch_to(resume);
    }

    fn emit_defer_entries_lifo(&mut self, defers: &[DeferEntry]) {
        if defers.is_empty() || self.in_defer_unwind {
            return;
        }
        let prev = self.in_defer_unwind;
        self.in_defer_unwind = true;
        for entry in defers.iter().rev() {
            self.push_inst(MirInst::DeferCleanup {
                scope_depth: entry.scope_depth,
                defer_index: entry.defer_index,
                summary: entry.summary.clone(),
                span: entry.span,
            });
            let _ = self.lower_expr(&entry.body);
        }
        self.in_defer_unwind = prev;
    }

    fn emit_entry_contracts(&mut self) {
        // 1. Preconditions (`requires`)
        for contract in self.contracts {
            if contract.kind == ContractKind::Requires {
                self.push_inst(MirInst::ContractCheck {
                    kind: ContractCheckKind::Requires,
                    condition: strip_contract_keyword(&contract.raw_text, "requires"),
                    target: None,
                    operand: None,
                    message: None,
                    site: None,
                    span: contract.span,
                });
            }
        }

        // 2. Capture `old(...)` snapshots referenced in `ensures` clauses
        let mut old_exprs = Vec::new();
        for contract in self.contracts {
            if contract.kind == ContractKind::Ensures {
                collect_old_exprs(&contract.condition, &mut old_exprs);
            }
        }
        for (raw_text, ty, span) in old_exprs {
            let tmp = self.new_temp(ty);
            self.push_inst(MirInst::Assign {
                place: MirPlace::Temp(tmp),
                rvalue: MirRvalue::OldSnapshot(raw_text),
                span,
            });
        }

        // 3. Struct `invariant` entry checks on struct-typed parameters (including `self`/`mut self`)
        let param_invariants: Vec<ParamInvariants> = self
            .params
            .iter()
            .filter_map(|p| {
                let (struct_name, invs) = self.ctx.invariants_for_ty(&p.ty)?;
                let clauses = invs
                    .iter()
                    .map(|inv| (strip_contract_keyword(&inv.raw_text, "invariant"), inv.span))
                    .collect();
                Some(ParamInvariants {
                    param_name: p.name.clone(),
                    struct_name: struct_name.to_string(),
                    clauses,
                })
            })
            .collect();

        for item in param_invariants {
            for (cond, span) in item.clauses {
                self.push_inst(MirInst::ContractCheck {
                    kind: ContractCheckKind::Invariant {
                        struct_name: item.struct_name.clone(),
                        phase: InvariantPhase::Entry,
                    },
                    condition: cond,
                    target: Some(item.param_name.clone()),
                    operand: None,
                    message: None,
                    site: None,
                    span,
                });
            }
        }
    }

    fn emit_exit_invariants(&mut self, check_return_value: bool) {
        // Verify invariants of all `mut` struct parameters (including `mut self`) on every exit
        let mut_param_invariants: Vec<ParamInvariants> = self
            .params
            .iter()
            .filter(|p| p.is_mut)
            .filter_map(|p| {
                let (struct_name, invs) = self.ctx.invariants_for_ty(&p.ty)?;
                let clauses = invs
                    .iter()
                    .map(|inv| (strip_contract_keyword(&inv.raw_text, "invariant"), inv.span))
                    .collect();
                Some(ParamInvariants {
                    param_name: p.name.clone(),
                    struct_name: struct_name.to_string(),
                    clauses,
                })
            })
            .collect();

        for item in mut_param_invariants {
            for (cond, span) in item.clauses {
                self.push_inst(MirInst::ContractCheck {
                    kind: ContractCheckKind::Invariant {
                        struct_name: item.struct_name.clone(),
                        phase: InvariantPhase::Exit,
                    },
                    condition: cond,
                    target: Some(item.param_name.clone()),
                    operand: None,
                    message: None,
                    site: None,
                    span,
                });
            }
        }

        // Verify invariant of returned struct value on normal return
        if check_return_value
            && let Some((struct_name, invs)) = self.ctx.invariants_for_ty(&self.return_type)
        {
            let struct_name = struct_name.to_string();
            let clauses: Vec<(String, ByteSpan)> = invs
                .iter()
                .map(|inv| (strip_contract_keyword(&inv.raw_text, "invariant"), inv.span))
                .collect();
            for (cond, span) in clauses {
                self.push_inst(MirInst::ContractCheck {
                    kind: ContractCheckKind::Invariant {
                        struct_name: struct_name.clone(),
                        phase: InvariantPhase::Exit,
                    },
                    condition: cond,
                    target: Some("_ret".to_string()),
                    operand: None,
                    message: None,
                    site: None,
                    span,
                });
            }
        }
    }

    fn emit_ensures_contracts(&mut self) {
        for contract in self.contracts {
            if contract.kind == ContractKind::Ensures {
                self.push_inst(MirInst::ContractCheck {
                    kind: ContractCheckKind::Ensures,
                    condition: strip_contract_keyword(&contract.raw_text, "ensures"),
                    target: None,
                    operand: None,
                    message: None,
                    site: None,
                    span: contract.span,
                });
            }
        }
    }

    fn lower_function_body(&mut self, body: &MirBlock) {
        self.emit_entry_contracts();
        self.push_scope();
        let tail = self.lower_block_contents(body);
        if !self.terminated {
            if let Some(op) = tail {
                if self.return_type != Ty::Unit {
                    self.push_inst(MirInst::Assign {
                        place: MirPlace::ReturnSlot,
                        rvalue: MirRvalue::Use(op),
                        span: body.span,
                    });
                }
            }
            self.pop_scope_normal();
            self.emit_exit_invariants(true);
            self.emit_ensures_contracts();
            let ret_val = if self.return_type == Ty::Unit {
                None
            } else {
                Some(MirOperand::Place(MirPlace::ReturnSlot))
            };
            self.set_terminator(MirTerminator::Return { value: ret_val });
        } else {
            let _ = self.scopes.pop();
        }
    }

    fn lower_scoped_block(&mut self, block: &MirBlock) -> Option<MirOperand> {
        self.push_scope();
        let mut tail = self.lower_block_contents(block);
        // A tail that reads a binding of this block (`{ let out = []; ...; out }`) moves it
        // into a temp before the binding's `StorageDead`, so Perceus sees the value leave the
        // scope instead of dropping it there and reading it afterwards.
        if let (Some(MirOperand::Place(place)), Some(frame), Some(expr)) =
            (&tail, self.scopes.last(), block.tail_expr.as_deref())
            && !self.terminated
            && frame
                .locals
                .iter()
                .any(|(id, _)| crate::perceus::place_root_is_local(place, *id))
        {
            let temp = self.new_temp(expr.ty.clone());
            self.push_inst(MirInst::Assign {
                place: MirPlace::Temp(temp),
                rvalue: MirRvalue::Use(MirOperand::Place(place.clone())),
                span: expr.span,
            });
            tail = Some(MirOperand::Place(MirPlace::Temp(temp)));
        }
        self.pop_scope_normal();
        tail
    }

    fn lower_block_contents(&mut self, block: &MirBlock) -> Option<MirOperand> {
        for stmt in &block.stmts {
            if self.terminated {
                break;
            }
            self.lower_stmt(stmt);
        }
        if self.terminated {
            return None;
        }
        block.tail_expr.as_deref().map(|e| self.lower_expr(e))
    }

    fn lower_stmt(&mut self, stmt: &MirStmt) {
        match stmt {
            MirStmt::Let {
                local_id,
                value,
                span,
            } => {
                let name = self.local_name(*local_id);
                let val_op = self.lower_expr(value);
                if self.terminated {
                    return;
                }
                self.push_inst(MirInst::StorageLive {
                    local: *local_id,
                    name: name.clone(),
                });
                if let Some(scope) = self.scopes.last_mut() {
                    scope.locals.push((*local_id, name.clone()));
                }
                self.push_inst(MirInst::Assign {
                    place: MirPlace::Local {
                        id: *local_id,
                        name,
                    },
                    rvalue: MirRvalue::Use(val_op),
                    span: *span,
                });
            }
            MirStmt::Const(_) => {}
            MirStmt::Assign {
                target,
                op,
                value,
                span,
            } => {
                let place = self.lower_place(target);
                let val_op = self.lower_expr(value);
                if self.terminated {
                    return;
                }
                if *op == AssignOp::Assign {
                    self.push_inst(MirInst::Assign {
                        place: place.clone(),
                        rvalue: MirRvalue::Use(val_op),
                        span: *span,
                    });
                } else {
                    self.push_inst(MirInst::CompoundAssign {
                        place: place.clone(),
                        op: *op,
                        operand: val_op,
                        span: *span,
                    });
                }

                // If assigning to a field of a struct with invariants, verify invariant immediately.
                if let MirExprKind::Field { base, .. } = &target.kind
                    && let Some((struct_name, invs)) = self.ctx.invariants_for_ty(&base.ty)
                {
                    let record = match &place {
                        MirPlace::Field { base, .. } => Some(MirOperand::Place((**base).clone())),
                        _ => None,
                    };
                    let base_label = self.ctx.source.slice(base.span).trim().to_string();
                    let struct_name = struct_name.to_string();
                    let clauses: Vec<(String, ByteSpan)> = invs
                        .iter()
                        .map(|inv| (strip_contract_keyword(&inv.raw_text, "invariant"), inv.span))
                        .collect();
                    for (cond, inv_span) in clauses {
                        self.push_inst(MirInst::ContractCheck {
                            kind: ContractCheckKind::Invariant {
                                struct_name: struct_name.clone(),
                                phase: InvariantPhase::FieldAssign,
                            },
                            condition: cond,
                            target: Some(base_label.clone()),
                            operand: record.clone(),
                            message: None,
                            site: Some(target.span),
                            span: inv_span,
                        });
                    }
                }
            }
            MirStmt::Return { value, span } => {
                let ret_op = value.as_ref().map(|v| self.lower_expr(v));
                if self.terminated {
                    return;
                }
                if let Some(op) = ret_op {
                    self.push_inst(MirInst::Assign {
                        place: MirPlace::ReturnSlot,
                        rvalue: MirRvalue::Use(op),
                        span: *span,
                    });
                }
                self.emit_all_active_defers_lifo();
                self.emit_exit_invariants(true);
                self.emit_ensures_contracts();
                let ret_val = if value.is_some() && self.return_type != Ty::Unit {
                    Some(MirOperand::Place(MirPlace::ReturnSlot))
                } else {
                    None
                };
                self.set_terminator(MirTerminator::Return { value: ret_val });
            }
            MirStmt::Assert {
                condition,
                message,
                span,
            } => {
                let cond_op = self.lower_expr(condition);
                if self.terminated {
                    return;
                }
                let raw = self.ctx.source.slice(condition.span).trim().to_string();
                let desc = if raw.is_empty() {
                    cond_op.to_string()
                } else {
                    raw
                };
                self.push_inst(MirInst::ContractCheck {
                    kind: ContractCheckKind::Assert,
                    condition: desc,
                    target: None,
                    operand: Some(cond_op),
                    message: message.as_ref().and_then(|m| match &m.kind {
                        MirExprKind::StringLit(text) => Some(text.clone()),
                        _ => None,
                    }),
                    site: None,
                    span: *span,
                });
            }
            MirStmt::While {
                condition, body, ..
            } => {
                let cond_bb = self.new_block("while.cond");
                let body_bb = self.new_block("while.body");
                let exit_bb = self.new_block("while.exit");

                self.set_terminator(MirTerminator::Goto { target: cond_bb });

                self.switch_to(cond_bb);
                let cond_op = self.lower_expr(condition);
                if !self.terminated {
                    self.set_terminator(MirTerminator::SwitchBool {
                        cond: cond_op,
                        then_bb: body_bb,
                        else_bb: exit_bb,
                    });
                }

                self.switch_to(body_bb);
                let _ = self.lower_scoped_block(body);
                if !self.terminated {
                    self.set_terminator(MirTerminator::Goto { target: cond_bb });
                }

                self.switch_to(exit_bb);
            }
            MirStmt::For {
                pattern,
                iterable,
                body,
                span,
            } if matches!(&iterable.ty, Ty::List(elem)
                    if simple_for_pattern(pattern) || self.pattern_lowerable(pattern, elem))
                || iterable.ty == Ty::Str
                    && matches!(
                        pattern.kind,
                        HirPatternKind::Binding(_) | HirPatternKind::Wildcard
                    ) =>
            {
                self.lower_list_for(pattern, iterable, body, *span);
            }
            MirStmt::For {
                iterable,
                body,
                span,
                ..
            } => {
                let iter_op = self.lower_expr(iterable);
                if self.terminated {
                    return;
                }
                let header_bb = self.new_block("for.header");
                let body_bb = self.new_block("for.body");
                let exit_bb = self.new_block("for.exit");

                self.set_terminator(MirTerminator::Goto { target: header_bb });

                self.switch_to(header_bb);
                let next_tmp = self.new_temp(Ty::Bool);
                self.push_inst(MirInst::Assign {
                    place: MirPlace::Temp(next_tmp),
                    rvalue: MirRvalue::IterNext(iter_op),
                    span: *span,
                });
                self.set_terminator(MirTerminator::SwitchBool {
                    cond: MirOperand::Place(MirPlace::Temp(next_tmp)),
                    then_bb: body_bb,
                    else_bb: exit_bb,
                });

                self.switch_to(body_bb);
                let _ = self.lower_scoped_block(body);
                if !self.terminated {
                    self.set_terminator(MirTerminator::Goto { target: header_bb });
                }

                self.switch_to(exit_bb);
            }
            MirStmt::Defer { body, span } => {
                let summary = self
                    .ctx
                    .source
                    .slice(body.span)
                    .trim()
                    .lines()
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join(" ");
                let defer_index = self.next_defer_index;
                self.next_defer_index += 1;
                if let Some(scope) = self.scopes.last_mut() {
                    let scope_depth = scope.depth;
                    scope.defers.push(DeferEntry {
                        scope_depth,
                        defer_index,
                        body: body.clone(),
                        summary,
                        span: *span,
                    });
                }
            }
            MirStmt::Expr(expr) => {
                let _ = self.lower_expr(expr);
            }
        }
    }

    /// `for x in xs` over a list, as the tree translator runs it: the list and its length are
    /// read once, then each pass binds element `idx` and advances `idx` before the body.
    /// `for c in s` walks the one-character strings of `s.chars()` the same way.
    fn lower_list_for(
        &mut self,
        pattern: &HirPattern,
        iterable: &MirExpr,
        body: &MirBlock,
        span: ByteSpan,
    ) {
        let iter_op = self.lower_expr(iterable);
        if self.terminated {
            return;
        }
        let (list_ty, rvalue) = if iterable.ty == Ty::Str {
            let call = MirRvalue::Call {
                callee: ".chars".to_string(),
                args: vec![MirCfgArg {
                    operand: iter_op,
                    pass_by_mut: false,
                }],
            };
            (Ty::List(Box::new(Ty::Str)), call)
        } else {
            (iterable.ty.clone(), MirRvalue::Use(iter_op))
        };
        let list = self.new_temp(list_ty.clone());
        self.push_inst(MirInst::Assign {
            place: MirPlace::Temp(list),
            rvalue,
            span,
        });
        let len = self.assign_temp(
            Ty::I64,
            MirRvalue::Use(MirOperand::Place(MirPlace::Field {
                base: Box::new(MirPlace::Temp(list)),
                field: "len".to_string(),
            })),
            span,
        );
        let idx = self.new_temp(Ty::I64);
        self.push_inst(MirInst::Assign {
            place: MirPlace::Temp(idx),
            rvalue: MirRvalue::Use(MirOperand::ConstInt("0".to_string())),
            span,
        });
        let header_bb = self.new_block("for.header");
        let body_bb = self.new_block("for.body");
        let exit_bb = self.new_block("for.exit");
        self.set_terminator(MirTerminator::Goto { target: header_bb });

        self.switch_to(header_bb);
        let more = self.assign_temp(
            Ty::Bool,
            MirRvalue::Binary {
                op: BinaryOp::Lt,
                left: MirOperand::Place(MirPlace::Temp(idx)),
                right: len,
            },
            span,
        );
        self.set_terminator(MirTerminator::SwitchBool {
            cond: more,
            then_bb: body_bb,
            else_bb: exit_bb,
        });

        self.switch_to(body_bb);
        let elem = MirOperand::Place(MirPlace::Index {
            base: Box::new(MirPlace::Temp(list)),
            index: Box::new(MirOperand::Place(MirPlace::Temp(idx))),
        });
        match (&pattern.kind, &list_ty) {
            (HirPatternKind::Binding(id), _) => {
                self.bind_pattern_local(*id, MirRvalue::Use(elem), span);
            }
            // `for Some(v) in xs` skips the items the pattern does not match: the test leaves
            // for the header, after the index has moved on.
            (_, Ty::List(elem_ty)) if !simple_for_pattern(pattern) => {
                let elem_ty = elem_ty.as_ref().clone();
                let item = self.assign_temp(elem_ty.clone(), MirRvalue::Use(elem), span);
                self.push_inst(MirInst::Assign {
                    place: MirPlace::Temp(idx),
                    rvalue: MirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: MirOperand::Place(MirPlace::Temp(idx)),
                        right: MirOperand::ConstInt("1".to_string()),
                    },
                    span,
                });
                self.lower_pattern_test(pattern, &item, &elem_ty, header_bb, span);
                self.lower_pattern_bindings(pattern, &item, &elem_ty, span);
                let _ = self.lower_scoped_block(body);
                if !self.terminated {
                    self.set_terminator(MirTerminator::Goto { target: header_bb });
                }
                self.switch_to(exit_bb);
                return;
            }
            // `for (a, b) in pairs` binds each tuple element of the current item.
            (HirPatternKind::Tuple(items), Ty::List(elem_ty)) => {
                let item = self.new_temp(elem_ty.as_ref().clone());
                self.push_inst(MirInst::Assign {
                    place: MirPlace::Temp(item),
                    rvalue: MirRvalue::Use(elem),
                    span,
                });
                for (index, sub) in items.iter().enumerate() {
                    if let HirPatternKind::Binding(id) = sub.kind {
                        let field = MirOperand::Place(MirPlace::Field {
                            base: Box::new(MirPlace::Temp(item)),
                            field: index.to_string(),
                        });
                        self.bind_pattern_local(id, MirRvalue::Use(field), span);
                    }
                }
            }
            _ => {}
        }
        self.push_inst(MirInst::Assign {
            place: MirPlace::Temp(idx),
            rvalue: MirRvalue::Binary {
                op: BinaryOp::Add,
                left: MirOperand::Place(MirPlace::Temp(idx)),
                right: MirOperand::ConstInt("1".to_string()),
            },
            span,
        });
        let _ = self.lower_scoped_block(body);
        if !self.terminated {
            self.set_terminator(MirTerminator::Goto { target: header_bb });
        }
        self.switch_to(exit_bb);
    }

    fn lower_place(&mut self, expr: &MirExpr) -> MirPlace {
        match &expr.kind {
            MirExprKind::Local(id) => MirPlace::Local {
                id: *id,
                name: self.local_name(*id),
            },
            MirExprKind::Field { base, field } => {
                let base_place = self.lower_place(base);
                MirPlace::Field {
                    base: Box::new(base_place),
                    field: field.clone(),
                }
            }
            MirExprKind::Index { base, index } => {
                let base_place = self.lower_place(base);
                let idx_op = self.lower_expr(index);
                MirPlace::Index {
                    base: Box::new(base_place),
                    index: Box::new(idx_op),
                }
            }
            _ => {
                let op = self.lower_expr(expr);
                match op {
                    MirOperand::Place(p) => p,
                    other => {
                        let tmp = self.new_temp(expr.ty.clone());
                        self.push_inst(MirInst::Assign {
                            place: MirPlace::Temp(tmp),
                            rvalue: MirRvalue::Use(other),
                            span: expr.span,
                        });
                        MirPlace::Temp(tmp)
                    }
                }
            }
        }
    }

    fn lower_expr(&mut self, expr: &MirExpr) -> MirOperand {
        if self.terminated {
            return MirOperand::ConstUnit;
        }
        match &expr.kind {
            MirExprKind::IntLit(v) => MirOperand::ConstInt(v.clone()),
            MirExprKind::FloatLit(v) => MirOperand::ConstFloat(v.clone()),
            MirExprKind::StringLit(v) => MirOperand::ConstStr(v.clone()),
            MirExprKind::BoolLit(b) => MirOperand::ConstBool(*b),
            MirExprKind::NoneLit => MirOperand::ConstNone,
            MirExprKind::Local(id) => MirOperand::Place(MirPlace::Local {
                id: *id,
                name: self.local_name(*id),
            }),
            MirExprKind::ConstRef { name, .. } => MirOperand::ConstRef(name.clone()),
            MirExprKind::FnRef(id) => {
                let name = self
                    .ctx
                    .fn_names
                    .get(id.0)
                    .cloned()
                    .unwrap_or_else(|| format!("fn#{}", id.0));
                MirOperand::FnRef { id: *id, name }
            }
            MirExprKind::ResultRef => MirOperand::Place(MirPlace::ReturnSlot),
            MirExprKind::EnumVariant { enum_id, variant } => {
                let enum_name = enum_name_of(self.ctx.enums, *enum_id, &expr.ty);
                let variant = MirOperand::EnumVariant {
                    enum_id: *enum_id,
                    name: format!("{enum_name}.{variant}"),
                };
                // A unit variant allocates a box: give it a temporary Perceus can release.
                if crate::perceus::needs_rc(&expr.ty) && !matches!(expr.ty, Ty::Fn { .. }) {
                    self.assign_temp(expr.ty.clone(), MirRvalue::Use(variant), expr.span)
                } else {
                    variant
                }
            }
            MirExprKind::StringInterp(parts) => {
                let mut ops = Vec::with_capacity(parts.len());
                let mut has_format_spec = false;
                for p in parts {
                    match p {
                        MirStringPart::Literal(lit) => ops.push(MirOperand::ConstStr(lit.clone())),
                        MirStringPart::Expr {
                            expr, format_spec, ..
                        } => {
                            has_format_spec |= format_spec.is_some();
                            ops.push(self.lower_expr(expr));
                        }
                    }
                }
                self.assign_temp(
                    expr.ty.clone(),
                    MirRvalue::StringInterp {
                        parts: ops,
                        has_format_spec,
                    },
                    expr.span,
                )
            }
            MirExprKind::ListLit(elems) => {
                let ops = elems.iter().map(|e| self.lower_expr(e)).collect();
                self.assign_temp(expr.ty.clone(), MirRvalue::ListInit(ops), expr.span)
            }
            MirExprKind::TupleLit(elems) => {
                let ops = elems.iter().map(|e| self.lower_expr(e)).collect();
                self.assign_temp(expr.ty.clone(), MirRvalue::TupleInit(ops), expr.span)
            }
            MirExprKind::MapLit(entries) => {
                let ops = entries
                    .iter()
                    .map(|e| (self.lower_expr(&e.key), self.lower_expr(&e.value)))
                    .collect();
                self.assign_temp(expr.ty.clone(), MirRvalue::MapInit(ops), expr.span)
            }
            MirExprKind::StructLit {
                struct_id,
                enum_variant,
                fields,
            } => {
                let mut lowered_fields = Vec::with_capacity(fields.len());
                for f in fields {
                    lowered_fields.push((f.name.clone(), self.lower_expr(&f.value)));
                }
                // Omitted fields take their declared default. Scalar literal defaults become
                // explicit constant operands, so the record is complete in the CFG.
                // By the type's name: a record of another module carries that module's id.
                let def = struct_id.and_then(|sid| {
                    self.ctx
                        .struct_for_ty(&expr.ty)
                        .or_else(|| self.ctx.structs.get(sid.0))
                });
                if enum_variant.is_none()
                    && let Some(def) = def
                {
                    for field in &def.fields {
                        if fields.iter().any(|f| f.name == field.name) {
                            continue;
                        }
                        let constant = match field.default.as_ref().map(|d| &d.kind) {
                            Some(HirExprKind::IntLit(raw)) => MirOperand::ConstInt(raw.clone()),
                            Some(HirExprKind::FloatLit(raw)) => MirOperand::ConstFloat(raw.clone()),
                            Some(HirExprKind::BoolLit(b)) => MirOperand::ConstBool(*b),
                            _ => continue,
                        };
                        lowered_fields.push((field.name.clone(), constant));
                    }
                }
                // The type's name first: a record of another module carries that module's id.
                let type_name = if let (Some(_), Ty::Named { name, .. }) = (struct_id, &expr.ty) {
                    name.clone()
                } else if let Some(sid) = struct_id {
                    self.ctx
                        .structs
                        .get(sid.0)
                        .map_or_else(|| expr.ty.to_string(), |s| s.name.clone())
                } else if let Some((eid, vname)) = enum_variant {
                    let ename = enum_name_of(self.ctx.enums, *eid, &expr.ty);
                    format!("{ename}.{vname}")
                } else {
                    expr.ty.to_string()
                };

                let result_op = self.assign_temp(
                    expr.ty.clone(),
                    MirRvalue::StructInit {
                        struct_id: *struct_id,
                        type_name: type_name.clone(),
                        fields: lowered_fields,
                    },
                    expr.span,
                );

                // Emit struct `invariant` checks immediately after construction
                if let Some(s) = def
                    && !s.invariants.is_empty()
                {
                    let target_name = result_op.to_string();
                    for inv in &s.invariants {
                        self.push_inst(MirInst::ContractCheck {
                            kind: ContractCheckKind::Invariant {
                                struct_name: s.name.clone(),
                                phase: InvariantPhase::Construct,
                            },
                            condition: strip_contract_keyword(&inv.raw_text, "invariant"),
                            target: Some(target_name.clone()),
                            operand: Some(result_op.clone()),
                            message: None,
                            site: None,
                            span: inv.span,
                        });
                    }
                }
                result_op
            }
            MirExprKind::Lambda { params, .. } => {
                let names = params.iter().map(|p| p.name.clone()).collect();
                self.assign_temp(
                    expr.ty.clone(),
                    MirRvalue::Lambda { params: names },
                    expr.span,
                )
            }
            MirExprKind::Unary { op, operand } => {
                let operand_op = self.lower_expr(operand);
                if self.ctx.native_tasks && *op == avocet_parser::UnaryOp::Await {
                    let result = if operand.ty.named_type_name() == Some("TaskHandle") {
                        self.assign_temp(
                            expr.ty.clone(),
                            MirRvalue::Call {
                                callee: "task.__await".into(),
                                args: vec![MirCfgArg {
                                    operand: operand_op,
                                    pass_by_mut: false,
                                }],
                            },
                            expr.span,
                        )
                    } else {
                        operand_op
                    };
                    self.emit_cancellation_checkpoint(expr.span);
                    return result;
                }
                self.assign_temp(
                    expr.ty.clone(),
                    MirRvalue::Unary {
                        op: *op,
                        operand: operand_op,
                    },
                    expr.span,
                )
            }
            // `opt ?? return Err(e)`: a diverging fallback must only run on the `none` / `Err`
            // path, so branch exactly like `?` instead of evaluating both operands eagerly.
            MirExprKind::Binary {
                op: BinaryOp::Coalesce,
                left,
                right,
            } if expr_diverges(right) => {
                let scrutinee = self.lower_expr(left);
                if self.terminated {
                    return MirOperand::ConstUnit;
                }
                let some_bb = self.new_block("coalesce.some");
                let none_bb = self.new_block("coalesce.none");
                self.set_terminator(MirTerminator::SwitchTry {
                    scrutinee: scrutinee.clone(),
                    ok_bb: some_bb,
                    err_bb: none_bb,
                });
                self.switch_to(none_bb);
                let _ = self.lower_expr(right);
                self.switch_to(some_bb);
                self.assign_temp(expr.ty.clone(), MirRvalue::UnwrapTry(scrutinee), expr.span)
            }
            // `and`/`or` evaluate their right operand only when it decides the result.
            MirExprKind::Binary {
                op: op @ (BinaryOp::And | BinaryOp::Or),
                left,
                right,
            } => {
                let lhs = self.lower_expr(left);
                if self.terminated {
                    return MirOperand::ConstUnit;
                }
                let result = self.new_temp(Ty::Bool);
                self.push_inst(MirInst::Assign {
                    place: MirPlace::Temp(result),
                    rvalue: MirRvalue::Use(lhs.clone()),
                    span: expr.span,
                });
                let rhs_bb = self.new_block("logic.rhs");
                // The short-circuit edge gets its own block, so a value whose last use is in the
                // right operand is released there on the path that skips it.
                let short_bb = self.new_block("logic.short");
                let merge_bb = self.new_block("logic.merge");
                let (then_bb, else_bb) = if *op == BinaryOp::And {
                    (rhs_bb, short_bb)
                } else {
                    (short_bb, rhs_bb)
                };
                self.set_terminator(MirTerminator::SwitchBool {
                    cond: lhs,
                    then_bb,
                    else_bb,
                });
                self.switch_to(short_bb);
                self.set_terminator(MirTerminator::Goto { target: merge_bb });
                self.switch_to(rhs_bb);
                let rhs = self.lower_expr(right);
                if !self.terminated {
                    self.push_inst(MirInst::Assign {
                        place: MirPlace::Temp(result),
                        rvalue: MirRvalue::Use(rhs),
                        span: expr.span,
                    });
                    self.set_terminator(MirTerminator::Goto { target: merge_bb });
                }
                self.switch_to(merge_bb);
                MirOperand::Place(MirPlace::Temp(result))
            }
            MirExprKind::Binary { op, left, right } => {
                let lhs = self.lower_expr(left);
                let rhs = self.lower_expr(right);
                self.assign_temp(
                    expr.ty.clone(),
                    MirRvalue::Binary {
                        op: *op,
                        left: lhs,
                        right: rhs,
                    },
                    expr.span,
                )
            }
            MirExprKind::Call { callee, args } => {
                let (callee_name, mut lowered_args) = match callee {
                    MirCallee::Function(id) => {
                        let name = self
                            .ctx
                            .fn_names
                            .get(id.0)
                            .cloned()
                            .unwrap_or_else(|| format!("fn#{}", id.0));
                        (name, Vec::with_capacity(args.len()))
                    }
                    MirCallee::ImportedFunction { module, name } => {
                        let callee = if self.ctx.native_tasks
                            && let Some(module) = module.strip_prefix(avocet_ffi::PY_MODULE_PREFIX)
                        {
                            format!("py.__call${module}${name}")
                        } else {
                            format!("{module}.{name}")
                        };
                        (callee, Vec::with_capacity(args.len()))
                    }
                    MirCallee::Method {
                        receiver,
                        method,
                        is_mut_self,
                    } => {
                        let recv_op = self.lower_expr(receiver);
                        let mut v = Vec::with_capacity(args.len() + 1);
                        v.push(MirCfgArg {
                            operand: recv_op,
                            pass_by_mut: *is_mut_self,
                        });
                        let imported_type = receiver.ty.named_type_name().filter(|name| {
                            self.ctx.imported_structs.iter().any(|s| s.name == *name)
                                || self.ctx.imported_enums.iter().any(|e| e.name == *name)
                        });
                        let callee = match imported_type {
                            Some(name) => format!("{name}::{method}"),
                            None => format!(".{method}"),
                        };
                        if receiver.ty.named_type_name() == Some("TaskScope") && method == "cancel"
                        {
                            ("task.__cancel".to_string(), v)
                        } else {
                            (callee, v)
                        }
                    }
                    MirCallee::BuiltinCast(ty) => (ty.to_string(), Vec::with_capacity(args.len())),
                    MirCallee::BuiltinPrint => {
                        ("print".to_string(), Vec::with_capacity(args.len()))
                    }
                    MirCallee::BuiltinOk => ("Ok".to_string(), Vec::with_capacity(args.len())),
                    MirCallee::BuiltinErr => ("Err".to_string(), Vec::with_capacity(args.len())),
                    MirCallee::BuiltinSome => ("Some".to_string(), Vec::with_capacity(args.len())),
                    MirCallee::Dynamic(inner) => {
                        let op = self.lower_expr(inner);
                        if self.ctx.native_tasks
                            && matches!(inner.ty, Ty::Fn { .. })
                            && !matches!(
                                inner.kind,
                                MirExprKind::EnumVariant { .. } | MirExprKind::Field { .. }
                            )
                        {
                            (
                                "value.__invoke".into(),
                                vec![MirCfgArg {
                                    operand: op,
                                    pass_by_mut: false,
                                }],
                            )
                        } else {
                            (op.to_string(), Vec::with_capacity(args.len()))
                        }
                    }
                };
                for arg in args {
                    let op = self.lower_expr(&arg.expr);
                    lowered_args.push(MirCfgArg {
                        operand: op,
                        pass_by_mut: arg.pass_by_mut,
                    });
                }

                // RFC-0004 rule 1: pin every heap buffer handed to a foreign call for exactly
                // the duration of the call.
                let pins = if avocet_ffi::is_foreign_callee(&callee_name) {
                    self.foreign_call_pin_targets(&lowered_args)
                } else {
                    Vec::new()
                };
                for (place, ty) in &pins {
                    self.push_inst(MirInst::FfiPin {
                        place: place.clone(),
                        ty: ty.clone(),
                        callee: callee_name.clone(),
                    });
                }

                // Remember `s.as_c_str()` temps so a later foreign call pins the source `str`.
                let cstr_source = match (callee, lowered_args.first()) {
                    (
                        MirCallee::Method { method, .. },
                        Some(MirCfgArg {
                            operand: MirOperand::Place(recv),
                            ..
                        }),
                    ) if method == "as_c_str" => Some(recv.clone()),
                    _ => None,
                };

                if callee_name.starts_with("task.__spawn$")
                    || callee_name.starts_with("task.__timeout$")
                {
                    for (arg, param) in lowered_args.iter().zip(args).skip(1) {
                        if crate::needs_rc(&param.expr.ty)
                            && let MirOperand::Place(place) = &arg.operand
                        {
                            self.push_inst(MirInst::PromoteAtomic {
                                place: place.clone(),
                                ty: param.expr.ty.clone(),
                                promote_fn: crate::promote_fn_name_for_ty(&param.expr.ty),
                            });
                        }
                    }
                }
                // Keep the concrete JSON type before the native ABI widens small integers.
                let json_ty = match (callee_name.as_str(), &expr.ty) {
                    ("std.json.encode", _) => Some(&args[0].expr.ty),
                    ("std.json.decode" | "std.http.get_json", Ty::Result { ok, .. }) => {
                        Some(ok.as_ref())
                    }
                    _ => None,
                };
                let rvalue = MirRvalue::Call {
                    callee: if let Some(ty) = json_ty {
                        format!(
                            "{callee_name}${}",
                            serde_json::to_string(ty).expect("serializable MIR type")
                        )
                    } else {
                        callee_name.clone()
                    },
                    args: lowered_args,
                };
                let result = if expr.ty == Ty::Unit {
                    self.push_inst(MirInst::Eval {
                        rvalue,
                        span: expr.span,
                    });
                    MirOperand::ConstUnit
                } else {
                    self.assign_temp(expr.ty.clone(), rvalue, expr.span)
                };

                if matches!(
                    callee_name.as_str(),
                    "std.json.decode" | "std.http.get_json"
                ) {
                    self.check_decoded_json(&result, &expr.ty, expr.span);
                }
                if let (Some(src), MirOperand::Place(MirPlace::Temp(t))) = (cstr_source, &result) {
                    self.cstr_pin_sources.insert(*t, src);
                }
                for (place, ty) in pins.into_iter().rev() {
                    self.push_inst(MirInst::FfiUnpin {
                        place,
                        ty,
                        callee: callee_name.clone(),
                    });
                }
                if callee_name == "task.sleep_ms" {
                    self.emit_cancellation_checkpoint(expr.span);
                }
                result
            }
            MirExprKind::Field { base, field } => {
                let base_place = self.lower_place(base);
                MirOperand::Place(MirPlace::Field {
                    base: Box::new(base_place),
                    field: field.clone(),
                })
            }
            MirExprKind::Index { base, index } => {
                if self.ctx.native_tasks && matches!(base.ty, Ty::Map { .. }) {
                    let base = self.lower_expr(base);
                    let index = self.lower_expr(index);
                    return self.assign_temp(
                        expr.ty.clone(),
                        MirRvalue::Call {
                            callee: "value.__map_get".into(),
                            args: [base, index]
                                .into_iter()
                                .map(|operand| MirCfgArg {
                                    operand,
                                    pass_by_mut: false,
                                })
                                .collect(),
                        },
                        expr.span,
                    );
                }
                let base_place = self.lower_place(base);
                let idx_op = self.lower_expr(index);
                MirOperand::Place(MirPlace::Index {
                    base: Box::new(base_place),
                    index: Box::new(idx_op),
                })
            }
            MirExprKind::Try(inner) => {
                let scrutinee = self.lower_expr(inner);
                if self.terminated {
                    return MirOperand::ConstUnit;
                }
                let ok_bb = self.new_block("try.ok");
                let err_bb = self.new_block("try.err");
                self.set_terminator(MirTerminator::SwitchTry {
                    scrutinee: scrutinee.clone(),
                    ok_bb,
                    err_bb,
                });

                // Early-return error/none path: unwind all active `defer`s in LIFO order
                // and verify invariants of mutated struct parameters before returning!
                self.switch_to(err_bb);
                self.push_inst(MirInst::Assign {
                    place: MirPlace::ReturnSlot,
                    rvalue: MirRvalue::PropagateTry(scrutinee.clone()),
                    span: expr.span,
                });
                self.emit_all_active_defers_lifo();
                self.emit_exit_invariants(false);
                self.set_terminator(MirTerminator::Return {
                    value: Some(MirOperand::Place(MirPlace::ReturnSlot)),
                });

                // Happy path: unwrap value and continue execution
                self.switch_to(ok_bb);
                self.assign_temp(expr.ty.clone(), MirRvalue::UnwrapTry(scrutinee), expr.span)
            }
            MirExprKind::Old { raw_text, .. } => self.assign_temp(
                expr.ty.clone(),
                MirRvalue::OldSnapshot(raw_text.clone()),
                expr.span,
            ),
            MirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let cond_op = self.lower_expr(condition);
                if self.terminated {
                    return MirOperand::ConstUnit;
                }
                let result_tmp = if expr.ty != Ty::Unit {
                    Some(self.new_temp(expr.ty.clone()))
                } else {
                    None
                };
                let then_bb = self.new_block("if.then");
                let else_bb = self.new_block("if.else");
                let merge_bb = self.new_block("if.merge");

                self.set_terminator(MirTerminator::SwitchBool {
                    cond: cond_op,
                    then_bb,
                    else_bb,
                });

                // Then branch
                self.switch_to(then_bb);
                let then_val = self.lower_scoped_block(then_branch);
                let then_fell_through = !self.terminated;
                if then_fell_through {
                    if let (Some(tmp), Some(val)) = (result_tmp, then_val) {
                        self.push_inst(MirInst::Assign {
                            place: MirPlace::Temp(tmp),
                            rvalue: MirRvalue::Use(val),
                            span: then_branch.span,
                        });
                    }
                    self.set_terminator(MirTerminator::Goto { target: merge_bb });
                }

                // Else branch
                self.switch_to(else_bb);
                let else_val = else_branch.as_deref().map(|e| self.lower_expr(e));
                let else_fell_through = !self.terminated;
                if else_fell_through {
                    if let (Some(tmp), Some(val)) = (result_tmp, else_val) {
                        self.push_inst(MirInst::Assign {
                            place: MirPlace::Temp(tmp),
                            rvalue: MirRvalue::Use(val),
                            span: expr.span,
                        });
                    }
                    self.set_terminator(MirTerminator::Goto { target: merge_bb });
                }

                // Merge block
                self.switch_to(merge_bb);
                if !then_fell_through && !else_fell_through {
                    self.set_terminator(MirTerminator::Unreachable);
                    return MirOperand::ConstUnit;
                }
                result_tmp.map_or(MirOperand::ConstUnit, |t| {
                    MirOperand::Place(MirPlace::Temp(t))
                })
            }
            // Patterns over literals, optionals, `Result`s and enum variants lower to an
            // explicit test chain whose bindings are real assignments, so ownership passes and
            // native emitters see every read of the scrutinee.
            MirExprKind::Match { scrutinee, arms }
                if arms
                    .iter()
                    .all(|arm| self.pattern_lowerable(&arm.pattern, &scrutinee.ty)) =>
            {
                let scr_op = self.lower_expr(scrutinee);
                if self.terminated {
                    return MirOperand::ConstUnit;
                }
                let result_tmp = (expr.ty != Ty::Unit).then(|| self.new_temp(expr.ty.clone()));
                let merge_bb = self.new_block("match.merge");
                let mut any_fell_through = false;
                for (i, arm) in arms.iter().enumerate() {
                    let next_bb = self.new_block(format!("match.arm{i}.next"));
                    self.lower_pattern_test(
                        &arm.pattern,
                        &scr_op,
                        &scrutinee.ty,
                        next_bb,
                        arm.span,
                    );
                    self.push_scope();
                    self.lower_pattern_bindings(&arm.pattern, &scr_op, &scrutinee.ty, arm.span);
                    if let Some(guard) = &arm.guard {
                        let guard_op = self.lower_expr(guard);
                        if !self.terminated {
                            let body_bb = self.new_block(format!("match.arm{i}.body"));
                            let miss = self.miss_block(next_bb);
                            self.set_terminator(MirTerminator::SwitchBool {
                                cond: guard_op,
                                then_bb: body_bb,
                                else_bb: miss,
                            });
                            self.switch_to(body_bb);
                        }
                    }
                    let val = self.lower_expr(&arm.body);
                    self.pop_scope_normal();
                    if !self.terminated {
                        any_fell_through = true;
                        if let Some(tmp) = result_tmp {
                            self.push_inst(MirInst::Assign {
                                place: MirPlace::Temp(tmp),
                                rvalue: MirRvalue::Use(val),
                                span: arm.span,
                            });
                        }
                        self.set_terminator(MirTerminator::Goto { target: merge_bb });
                    }
                    self.switch_to(next_bb);
                }
                // The checker proved the match exhaustive.
                self.set_terminator(MirTerminator::Unreachable);
                self.switch_to(merge_bb);
                if !any_fell_through {
                    self.set_terminator(MirTerminator::Unreachable);
                    return MirOperand::ConstUnit;
                }
                result_tmp.map_or(MirOperand::ConstUnit, |t| {
                    MirOperand::Place(MirPlace::Temp(t))
                })
            }
            MirExprKind::Match { scrutinee, arms } => {
                let scr_op = self.lower_expr(scrutinee);
                if self.terminated {
                    return MirOperand::ConstUnit;
                }
                let result_tmp = if expr.ty != Ty::Unit {
                    Some(self.new_temp(expr.ty.clone()))
                } else {
                    None
                };
                let merge_bb = self.new_block("match.merge");
                let mut arm_targets = Vec::with_capacity(arms.len());
                let mut arm_bbs = Vec::with_capacity(arms.len());
                let mut otherwise_bb = None;

                for (i, arm) in arms.iter().enumerate() {
                    let bb = self.new_block(format!("match.arm{i}"));
                    arm_bbs.push(bb);
                    let pat_label = format_pattern_label(&arm.pattern, self.locals);
                    if arm.guard.is_none()
                        && matches!(
                            arm.pattern.kind,
                            HirPatternKind::Wildcard | HirPatternKind::Binding(_)
                        )
                        && otherwise_bb.is_none()
                    {
                        otherwise_bb = Some(bb);
                    } else {
                        arm_targets.push((pat_label, bb));
                    }
                }

                self.set_terminator(MirTerminator::SwitchMatch {
                    scrutinee: scr_op,
                    arms: arm_targets,
                    otherwise: otherwise_bb,
                });

                let mut any_fell_through = false;
                for (i, arm) in arms.iter().enumerate() {
                    let bb = arm_bbs[i];
                    self.switch_to(bb);
                    if let Some(guard) = &arm.guard {
                        let guard_op = self.lower_expr(guard);
                        if !self.terminated {
                            let body_bb = self.new_block(format!("match.arm{i}.body"));
                            let next_bb = arm_bbs.get(i + 1).copied().unwrap_or(merge_bb);
                            self.set_terminator(MirTerminator::SwitchBool {
                                cond: guard_op,
                                then_bb: body_bb,
                                else_bb: next_bb,
                            });
                            self.switch_to(body_bb);
                        }
                    }
                    self.push_scope();
                    let val = self.lower_expr(&arm.body);
                    self.pop_scope_normal();
                    if !self.terminated {
                        any_fell_through = true;
                        if let Some(tmp) = result_tmp {
                            self.push_inst(MirInst::Assign {
                                place: MirPlace::Temp(tmp),
                                rvalue: MirRvalue::Use(val),
                                span: arm.span,
                            });
                        }
                        self.set_terminator(MirTerminator::Goto { target: merge_bb });
                    }
                }

                self.switch_to(merge_bb);
                if !any_fell_through {
                    self.set_terminator(MirTerminator::Unreachable);
                    return MirOperand::ConstUnit;
                }
                result_tmp.map_or(MirOperand::ConstUnit, |t| {
                    MirOperand::Place(MirPlace::Temp(t))
                })
            }
            MirExprKind::Block(block) => self
                .lower_scoped_block(block)
                .unwrap_or(MirOperand::ConstUnit),
            MirExprKind::AsyncBlock(block) => {
                let raw = format!("{} stmts", block.stmts.len());
                self.assign_temp(expr.ty.clone(), MirRvalue::AsyncSpawn(raw), expr.span)
            }
            MirExprKind::Error => MirOperand::ConstUnit,
        }
    }

    /// Match the fields selected by a pattern to their positions in the enum payload.
    fn pattern_variant_layout<'p>(
        &self,
        pattern: &'p HirPatternKind,
        ty: &Ty,
    ) -> Option<(i64, PatternPayload<'p>)> {
        let (enum_name, variant) = match pattern {
            HirPatternKind::EnumVariant {
                enum_name, variant, ..
            }
            | HirPatternKind::StructVariant {
                enum_name, variant, ..
            } => (enum_name, variant),
            _ => return None,
        };
        if ty.named_type_name()? != enum_name {
            return None;
        }
        let def = self
            .ctx
            .enums
            .iter()
            .chain(self.ctx.imported_enums)
            .find(|e| e.name == enum_name.as_str())?;
        let subst: HashMap<String, Ty> = if def.generic_params.is_empty() {
            HashMap::new()
        } else {
            match ty {
                Ty::Named { name, args }
                    if name == enum_name && args.len() == def.generic_params.len() =>
                {
                    def.generic_params
                        .iter()
                        .cloned()
                        .zip(args.iter().cloned())
                        .collect()
                }
                _ => return None,
            }
        };
        let (tag, v) = def
            .variants
            .iter()
            .enumerate()
            .find(|(_, v)| v.name == variant.as_str())?;
        let fields = match (&v.kind, pattern) {
            (avocet_hir::HirEnumVariantKind::Unit, HirPatternKind::EnumVariant { args, .. })
                if args.is_empty() =>
            {
                Vec::new()
            }
            (
                avocet_hir::HirEnumVariantKind::Tuple(tys),
                HirPatternKind::EnumVariant { args, .. },
            ) if tys.len() == args.len() => args
                .iter()
                .zip(tys)
                .enumerate()
                .map(|(index, (pat, ty))| (index, pat, ty.substitute(&subst)))
                .collect(),
            (
                avocet_hir::HirEnumVariantKind::Struct(fields),
                HirPatternKind::StructVariant {
                    fields: patterns, ..
                },
            ) => patterns
                .iter()
                .map(|(name, pat)| {
                    let (index, field) = fields
                        .iter()
                        .enumerate()
                        .find(|(_, field)| &field.name == name)?;
                    Some((index, pat, field.ty.substitute(&subst)))
                })
                .collect::<Option<Vec<_>>>()?,
            _ => return None,
        };
        Some((tag as i64, fields))
    }

    /// Whether `pat`, matched against a value of type `ty`, can be lowered to an explicit test.
    fn pattern_lowerable(&self, pat: &HirPattern, ty: &Ty) -> bool {
        match (&pat.kind, ty) {
            (HirPatternKind::Wildcard | HirPatternKind::Binding(_), _)
            | (HirPatternKind::IntLit(_), Ty::I64)
            | (HirPatternKind::BoolLit(_), Ty::Bool)
            | (HirPatternKind::StringLit(_), Ty::Str)
            | (HirPatternKind::NoneLit, Ty::Optional(_)) => true,
            (HirPatternKind::Some(inner), Ty::Optional(inner_ty)) => {
                self.pattern_lowerable(inner, inner_ty)
            }
            (HirPatternKind::Ok(inner), Ty::Result { ok, .. }) => self.pattern_lowerable(inner, ok),
            (HirPatternKind::Err(inner), Ty::Result { err, .. }) => {
                self.pattern_lowerable(inner, err)
            }
            (
                pat @ (HirPatternKind::EnumVariant { .. } | HirPatternKind::StructVariant { .. }),
                _,
            ) => self
                .pattern_variant_layout(pat, ty)
                .is_some_and(|(_, fields)| {
                    fields
                        .iter()
                        .all(|(_, pat, ty)| self.pattern_lowerable(pat, ty))
                }),
            _ => false,
        }
    }

    /// A block that only jumps to `target`, so a failed test leaves through a block with a
    /// single predecessor (where Perceus releases values that are dead on that path).
    fn miss_block(&mut self, target: BlockId) -> BlockId {
        let miss = self.new_block("match.miss");
        self.blocks[miss.0].terminator = MirTerminator::Goto { target };
        miss
    }

    /// Emits the tests of `pat` against `value`, continuing in a block reached only on a match
    /// and branching to `fail` otherwise. Requires [`Self::pattern_lowerable`].
    fn lower_pattern_test(
        &mut self,
        pat: &HirPattern,
        value: &MirOperand,
        ty: &Ty,
        fail: BlockId,
        span: ByteSpan,
    ) {
        if self.terminated {
            return;
        }
        let literal = match &pat.kind {
            HirPatternKind::IntLit(raw) => Some(MirOperand::ConstInt(raw.clone())),
            HirPatternKind::BoolLit(b) => Some(MirOperand::ConstBool(*b)),
            HirPatternKind::StringLit(text) => Some(MirOperand::ConstStr(text.clone())),
            _ => None,
        };
        if let Some(literal) = literal {
            let cond = self.assign_temp(
                Ty::Bool,
                MirRvalue::Binary {
                    op: BinaryOp::Eq,
                    left: value.clone(),
                    right: literal,
                },
                span,
            );
            self.branch_on(cond, fail);
            return;
        }
        let (present, payload) = match (&pat.kind, ty) {
            (HirPatternKind::NoneLit, _) => (false, None),
            (HirPatternKind::Some(inner), Ty::Optional(inner_ty)) => {
                (true, Some((inner.as_ref(), inner_ty.as_ref().clone())))
            }
            (HirPatternKind::Ok(inner), Ty::Result { ok, .. }) => {
                (true, Some((inner.as_ref(), ok.as_ref().clone())))
            }
            (HirPatternKind::Err(inner), Ty::Result { err, .. }) => {
                (false, Some((inner.as_ref(), err.as_ref().clone())))
            }
            (
                pat @ (HirPatternKind::EnumVariant { .. } | HirPatternKind::StructVariant { .. }),
                _,
            ) => {
                let Some((tag, fields)) = self.pattern_variant_layout(pat, ty) else {
                    return;
                };
                let tag_v = self.assign_temp(Ty::I64, MirRvalue::VariantTag(value.clone()), span);
                let cond = self.assign_temp(
                    Ty::Bool,
                    MirRvalue::Binary {
                        op: BinaryOp::Eq,
                        left: tag_v,
                        right: MirOperand::ConstInt(tag.to_string()),
                    },
                    span,
                );
                self.branch_on(cond, fail);
                for (index, pat, ty) in fields {
                    self.lower_payload_test(pat, value, index, &ty, fail, span);
                }
                return;
            }
            _ => return,
        };
        // `SwitchTry` takes its `ok` edge for `Some`/`Ok` and its `err` edge for `none`/`Err`.
        let pass = self.new_block("match.case");
        let miss = self.miss_block(fail);
        let (ok_bb, err_bb) = if present { (pass, miss) } else { (miss, pass) };
        self.set_terminator(MirTerminator::SwitchTry {
            scrutinee: value.clone(),
            ok_bb,
            err_bb,
        });
        self.switch_to(pass);
        if let Some((inner, inner_ty)) = payload {
            self.lower_payload_test(inner, value, 0, &inner_ty, fail, span);
        }
    }

    /// Continues in a fresh block when `cond` holds and leaves for `fail` otherwise.
    fn branch_on(&mut self, cond: MirOperand, fail: BlockId) {
        let pass = self.new_block("match.test");
        let miss = self.miss_block(fail);
        self.set_terminator(MirTerminator::SwitchBool {
            cond,
            then_bb: pass,
            else_bb: miss,
        });
        self.switch_to(pass);
    }

    fn lower_payload_test(
        &mut self,
        pat: &HirPattern,
        parent: &MirOperand,
        index: usize,
        ty: &Ty,
        fail: BlockId,
        span: ByteSpan,
    ) {
        if matches!(
            pat.kind,
            HirPatternKind::Wildcard | HirPatternKind::Binding(_)
        ) {
            return;
        }
        let payload = self.assign_temp(
            ty.clone(),
            MirRvalue::VariantField {
                operand: parent.clone(),
                index,
            },
            span,
        );
        self.lower_pattern_test(pat, &payload, ty, fail, span);
    }

    /// Binds the variables of an already matched `pat`.
    fn lower_pattern_bindings(
        &mut self,
        pat: &HirPattern,
        value: &MirOperand,
        ty: &Ty,
        span: ByteSpan,
    ) {
        match (&pat.kind, ty) {
            (HirPatternKind::Binding(id), _) => {
                self.bind_pattern_local(*id, MirRvalue::Use(value.clone()), span);
            }
            (HirPatternKind::Some(inner), Ty::Optional(payload_ty))
            | (HirPatternKind::Ok(inner), Ty::Result { ok: payload_ty, .. })
            | (
                HirPatternKind::Err(inner),
                Ty::Result {
                    err: payload_ty, ..
                },
            ) => {
                let payload_ty = payload_ty.as_ref().clone();
                self.lower_payload_bindings(inner, value, 0, &payload_ty, span);
            }
            (
                pat @ (HirPatternKind::EnumVariant { .. } | HirPatternKind::StructVariant { .. }),
                _,
            ) => {
                let Some((_, fields)) = self.pattern_variant_layout(pat, ty) else {
                    return;
                };
                for (index, pat, ty) in fields {
                    self.lower_payload_bindings(pat, value, index, &ty, span);
                }
            }
            _ => {}
        }
    }

    fn lower_payload_bindings(
        &mut self,
        pat: &HirPattern,
        parent: &MirOperand,
        index: usize,
        ty: &Ty,
        span: ByteSpan,
    ) {
        let field = MirRvalue::VariantField {
            operand: parent.clone(),
            index,
        };
        match &pat.kind {
            HirPatternKind::Binding(id) => self.bind_pattern_local(*id, field, span),
            HirPatternKind::Some(_)
            | HirPatternKind::Ok(_)
            | HirPatternKind::Err(_)
            | HirPatternKind::EnumVariant { .. }
            | HirPatternKind::StructVariant { .. }
                if pattern_binds(pat) =>
            {
                let payload = self.assign_temp(ty.clone(), field, span);
                self.lower_pattern_bindings(pat, &payload, ty, span);
            }
            _ => {}
        }
    }

    fn bind_pattern_local(&mut self, id: LocalId, rvalue: MirRvalue, span: ByteSpan) {
        let name = self.local_name(id);
        self.push_inst(MirInst::StorageLive {
            local: id,
            name: name.clone(),
        });
        if let Some(scope) = self.scopes.last_mut() {
            scope.locals.push((id, name.clone()));
        }
        self.push_inst(MirInst::Assign {
            place: MirPlace::Local { id, name },
            rvalue,
            span,
        });
    }

    fn assign_temp(&mut self, ty: Ty, rvalue: MirRvalue, span: ByteSpan) -> MirOperand {
        let tmp = self.new_temp(ty);
        self.push_inst(MirInst::Assign {
            place: MirPlace::Temp(tmp),
            rvalue,
            span,
        });
        MirOperand::Place(MirPlace::Temp(tmp))
    }

    fn local_name(&self, id: LocalId) -> String {
        self.locals
            .get(id.0)
            .map_or_else(|| format!("_local{}", id.0), |l| l.name.clone())
    }

    fn place_ty(&self, place: &MirPlace) -> Option<Ty> {
        match place {
            MirPlace::Local { id, .. } => self.locals.get(id.0).map(|l| l.ty.clone()),
            MirPlace::Temp(t) => self.temps.get(t.0).map(|t| t.ty.clone()),
            _ => None,
        }
    }

    /// Collects the Perceus-managed buffers a foreign call can observe: RC-typed arguments
    /// (`[f32]`, `str`, structs) and the source `str` of every `s.as_c_str()` argument.
    fn foreign_call_pin_targets(&self, args: &[MirCfgArg]) -> Vec<(MirPlace, Ty)> {
        let mut out: Vec<(MirPlace, Ty)> = Vec::new();
        for arg in args {
            let MirOperand::Place(place) = &arg.operand else {
                continue;
            };
            let target = match place {
                MirPlace::Temp(t) => self.cstr_pin_sources.get(t).cloned().or_else(|| {
                    self.place_ty(place)
                        .filter(crate::perceus::needs_rc)
                        .map(|_| place.clone())
                }),
                MirPlace::Local { .. } => self
                    .place_ty(place)
                    .filter(crate::perceus::needs_rc)
                    .map(|_| place.clone()),
                _ => None,
            };
            if let Some(target) = target
                && let Some(ty) = self.place_ty(&target)
                && crate::perceus::needs_rc(&ty)
                && !matches!(ty, Ty::Fn { .. })
                && !out.iter().any(|(p, _)| *p == target)
            {
                out.push((target, ty));
            }
        }
        out
    }
}

/// Returns `true` if evaluating `expr` never falls through (`return ...` in expression
/// position, lowered from HIR as a block whose statements end in `return`).
fn expr_diverges(expr: &MirExpr) -> bool {
    match &expr.kind {
        MirExprKind::Block(b) => {
            b.stmts.iter().any(|s| matches!(s, MirStmt::Return { .. }))
                || b.tail_expr.as_deref().is_some_and(expr_diverges)
        }
        _ => false,
    }
}

fn strip_contract_keyword(raw: &str, keyword: &str) -> String {
    raw.trim()
        .strip_prefix(keyword)
        .map_or_else(|| raw.trim().to_string(), |rest| rest.trim().to_string())
}

fn collect_old_exprs(expr: &HirExpr, out: &mut Vec<(String, Ty, ByteSpan)>) {
    match &expr.kind {
        HirExprKind::Old { raw_text, .. } => {
            if !out.iter().any(|(r, _, _)| r == raw_text) {
                out.push((raw_text.clone(), expr.ty.clone(), expr.span));
            }
        }
        HirExprKind::Unary { operand, .. } => collect_old_exprs(operand, out),
        HirExprKind::Binary { left, right, .. } => {
            collect_old_exprs(left, out);
            collect_old_exprs(right, out);
        }
        HirExprKind::Call { args, .. } => {
            for a in args {
                collect_old_exprs(a, out);
            }
        }
        HirExprKind::Field { base, .. } => collect_old_exprs(base, out),
        HirExprKind::Index { base, index } => {
            collect_old_exprs(base, out);
            collect_old_exprs(index, out);
        }
        HirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_old_exprs(condition, out);
            if let Some(tail) = &then_branch.tail_expr {
                collect_old_exprs(tail, out);
            }
            if let Some(eb) = else_branch {
                collect_old_exprs(eb, out);
            }
        }
        _ => {}
    }
}

/// Whether `pat` introduces any variable.
/// A list `for` pattern that `lower_list_for` binds: a name, `_`, or a tuple of names
/// and `_` over a list of tuples.
fn simple_for_pattern(pattern: &HirPattern) -> bool {
    match &pattern.kind {
        HirPatternKind::Binding(_) | HirPatternKind::Wildcard => true,
        HirPatternKind::Tuple(items) => items.iter().all(|p| {
            matches!(
                p.kind,
                HirPatternKind::Binding(_) | HirPatternKind::Wildcard
            )
        }),
        _ => false,
    }
}

fn pattern_binds(pat: &HirPattern) -> bool {
    match &pat.kind {
        HirPatternKind::Binding(_) => true,
        HirPatternKind::Some(inner) | HirPatternKind::Ok(inner) | HirPatternKind::Err(inner) => {
            pattern_binds(inner)
        }
        HirPatternKind::EnumVariant { args, .. } => args.iter().any(pattern_binds),
        HirPatternKind::Tuple(items) => items.iter().any(pattern_binds),
        HirPatternKind::StructVariant { fields, .. } => {
            fields.iter().any(|(_, p)| pattern_binds(p))
        }
        _ => false,
    }
}

fn format_pattern_label(pat: &HirPattern, locals: &[LocalInfo]) -> String {
    match &pat.kind {
        HirPatternKind::Wildcard => "_".to_string(),
        HirPatternKind::Binding(id) => locals
            .get(id.0)
            .map_or_else(|| format!("_local{}", id.0), |l| l.name.clone()),
        HirPatternKind::IntLit(v) | HirPatternKind::FloatLit(v) => v.clone(),
        HirPatternKind::StringLit(s) => format!("{s:?}"),
        HirPatternKind::BoolLit(b) => b.to_string(),
        HirPatternKind::NoneLit => "none".to_string(),
        HirPatternKind::Some(inner) => format!("Some({})", format_pattern_label(inner, locals)),
        HirPatternKind::Ok(inner) => format!("Ok({})", format_pattern_label(inner, locals)),
        HirPatternKind::Err(inner) => format!("Err({})", format_pattern_label(inner, locals)),
        HirPatternKind::EnumVariant {
            enum_name,
            variant,
            args,
            ..
        } => {
            if args.is_empty() {
                format!("{enum_name}.{variant}")
            } else {
                let inner: Vec<String> = args
                    .iter()
                    .map(|p| format_pattern_label(p, locals))
                    .collect();
                format!("{enum_name}.{variant}({})", inner.join(", "))
            }
        }
        HirPatternKind::StructVariant {
            enum_name,
            variant,
            fields,
            ..
        } => {
            let inner: Vec<String> = fields
                .iter()
                .map(|(k, p)| format!("{k}: {}", format_pattern_label(p, locals)))
                .collect();
            format!("{enum_name}.{variant} {{ {} }}", inner.join(", "))
        }
        HirPatternKind::Tuple(elems) => {
            let inner: Vec<String> = elems
                .iter()
                .map(|p| format_pattern_label(p, locals))
                .collect();
            format!("({})", inner.join(", "))
        }
        HirPatternKind::Error => "<error>".to_string(),
    }
}

/// The name of the enum a variant expression of type `ty` (or a constructor returning it)
/// belongs to: the type's name, since an enum of another module carries that module's
/// `enum_id`; otherwise the local enum `enum_id` names.
fn enum_name_of(enums: &[HirEnum], enum_id: avocet_hir::EnumId, ty: &Ty) -> String {
    let named = match ty {
        Ty::Fn { ret, .. } => ret.as_ref(),
        other => other,
    };
    if let Ty::Named { name, .. } = named {
        return name.clone();
    }
    enums
        .get(enum_id.0)
        .map_or_else(|| "Enum".to_string(), |e| e.name.clone())
}
