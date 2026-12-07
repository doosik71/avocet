use std::collections::HashMap;
use std::time::Instant;

use avocet_diag::SourceFile;
use avocet_hir::{FnId, HirCallee, HirContract, HirExpr, HirExprKind, LocalId, LocalInfo, Ty};
use avocet_mir::{
    MirBlock, MirCallArg, MirCallee, MirExpr, MirExprKind, MirFn, MirProgram, MirStmt, MirTest,
};
use avocet_parser::{AssignOp, BinaryOp, ContractKind, UnaryOp};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    AbiParam, Block, FuncRef, InstBuilder, MemFlags, StackSlot, StackSlotData, StackSlotKind, Type,
    Value, types,
};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module};

use crate::TestOutcome;
use crate::TestRunReport;
use crate::runtime::{
    TrapTable, avocet_rt_has_trap, avocet_rt_set_call_site, avocet_rt_trap, clear_trap_state,
    take_trap,
};

struct RtFuncs {
    set_call_site: FuncId,
    trap: FuncId,
    has_trap: FuncId,
}

#[derive(Copy, Clone)]
enum LocalStorage {
    /// Owned value stored in an 8-byte stack slot (addressable for `mut` arg passing).
    Slot(StackSlot, Type),
    /// Mutable parameter passed by pointer; holds the pointer `Variable` and pointee Cranelift type.
    MutPtr(Variable, Type),
}

#[derive(Clone, Debug)]
enum ConstVal {
    Int(i64),
    F32(f32),
    F64(f64),
    Str,
}

fn clif_val_ty(ty: &Ty) -> Type {
    match ty {
        Ty::F32 => types::F32,
        Ty::F64 => types::F64,
        _ => types::I64,
    }
}

pub(crate) fn compile_and_run_tests(
    source: &SourceFile,
    mir: &MirProgram,
    filter: Option<&str>,
) -> Result<TestRunReport, String> {
    let total_start = Instant::now();

    let mut flag_builder = settings::builder();
    flag_builder
        .set("use_colocated_libcalls", "false")
        .map_err(|e| format!("cranelift flag error: {e}"))?;
    flag_builder
        .set("is_pic", "false")
        .map_err(|e| format!("cranelift flag error: {e}"))?;
    flag_builder
        .set("opt_level", "speed")
        .map_err(|e| format!("cranelift flag error: {e}"))?;

    let isa_builder =
        cranelift_native::builder().map_err(|e| format!("host ISA unavailable: {e}"))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| format!("failed to build host ISA: {e}"))?;

    let mut jit_builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    jit_builder.symbol(
        "avocet_rt_set_call_site",
        avocet_rt_set_call_site as *const u8,
    );
    jit_builder.symbol("avocet_rt_trap", avocet_rt_trap as *const u8);
    jit_builder.symbol("avocet_rt_has_trap", avocet_rt_has_trap as *const u8);

    let mut module = JITModule::new(jit_builder);
    let ptr_ty = module.target_config().pointer_type();
    let rt_funcs = declare_runtime_funcs(&mut module)?;

    // Evaluate top-level compile-time constants
    let const_values = eval_consts(mir)?;

    // Declare all user functions
    let mut fn_ids: Vec<FuncId> = Vec::with_capacity(mir.functions.len());
    for f in &mir.functions {
        let mut sig = module.make_signature();
        for p in &f.sig.params {
            let param_ty = if p.is_mut { ptr_ty } else { clif_val_ty(&p.ty) };
            sig.params.push(AbiParam::new(param_ty));
        }
        sig.returns
            .push(AbiParam::new(clif_val_ty(&f.sig.return_type)));
        let symbol = format!("avocet_fn_{}_{}", f.sig.id.0, f.sig.name);
        let id = module
            .declare_function(&symbol, Linkage::Local, &sig)
            .map_err(|e| format!("failed to declare function '{}': {e}", f.sig.name))?;
        fn_ids.push(id);
    }

    // Select matching tests
    let selected_tests: Vec<(usize, &MirTest)> = mir
        .tests
        .iter()
        .enumerate()
        .filter(|(_, t)| filter.is_none_or(|f| t.name.contains(f)))
        .collect();

    let mut test_func_ids: Vec<(String, FuncId)> = Vec::with_capacity(selected_tests.len());
    for (idx, test) in &selected_tests {
        let mut sig = module.make_signature();
        sig.returns.push(AbiParam::new(types::I64));
        let symbol = format!("avocet_test_{idx}");
        let id = module
            .declare_function(&symbol, Linkage::Local, &sig)
            .map_err(|e| format!("failed to declare test '{}': {e}", test.name))?;
        test_func_ids.push((test.name.clone(), id));
    }

    let mut traps = TrapTable::default();
    let mut builder_ctx = FunctionBuilderContext::new();
    let mut ctx = module.make_context();

    // Compile all user functions
    for (idx, f) in mir.functions.iter().enumerate() {
        compile_user_fn(
            &mut module,
            &mut ctx,
            &mut builder_ctx,
            fn_ids[idx],
            f,
            &fn_ids,
            &rt_funcs,
            &const_values,
            &mut traps,
            ptr_ty,
        )?;
    }

    // Compile selected tests
    for ((_, test), (_, func_id)) in selected_tests.iter().zip(test_func_ids.iter()) {
        compile_test_fn(
            &mut module,
            &mut ctx,
            &mut builder_ctx,
            *func_id,
            test,
            &fn_ids,
            &rt_funcs,
            &const_values,
            &mut traps,
            ptr_ty,
        )?;
    }

    module
        .finalize_definitions()
        .map_err(|e| format!("failed to finalize JIT definitions: {e}"))?;

    let compile_ms = total_start.elapsed().as_secs_f64() * 1000.0;

    // Execute every selected test natively
    let mut outcomes = Vec::with_capacity(test_func_ids.len());
    for (name, func_id) in test_func_ids {
        let code_ptr = module.get_finalized_function(func_id);
        #[allow(unsafe_code)]
        let test_fn: extern "C" fn() -> i64 = unsafe {
            // SAFETY: `func_id` was declared with signature `() -> I64` and finalized by `module`.
            std::mem::transmute(code_ptr)
        };

        clear_trap_state();
        let run_start = Instant::now();
        let _ = test_fn();
        let duration_ms = run_start.elapsed().as_secs_f64() * 1000.0;

        let diagnostic = take_trap().map(|(trap_id, cs)| traps.to_diagnostic(source, trap_id, cs));
        let passed = diagnostic.is_none();
        outcomes.push(TestOutcome {
            name,
            passed,
            duration_ms,
            diagnostic,
        });
    }

    let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;
    Ok(TestRunReport {
        outcomes,
        compile_ms,
        total_ms,
    })
}

fn declare_runtime_funcs(module: &mut JITModule) -> Result<RtFuncs, String> {
    let mut set_cs_sig = module.make_signature();
    set_cs_sig.params.push(AbiParam::new(types::I64));
    let set_call_site = module
        .declare_function("avocet_rt_set_call_site", Linkage::Import, &set_cs_sig)
        .map_err(|e| format!("failed to import avocet_rt_set_call_site: {e}"))?;

    let mut trap_sig = module.make_signature();
    trap_sig.params.push(AbiParam::new(types::I64));
    let trap = module
        .declare_function("avocet_rt_trap", Linkage::Import, &trap_sig)
        .map_err(|e| format!("failed to import avocet_rt_trap: {e}"))?;

    let mut has_trap_sig = module.make_signature();
    has_trap_sig.returns.push(AbiParam::new(types::I64));
    let has_trap = module
        .declare_function("avocet_rt_has_trap", Linkage::Import, &has_trap_sig)
        .map_err(|e| format!("failed to import avocet_rt_has_trap: {e}"))?;

    Ok(RtFuncs {
        set_call_site,
        trap,
        has_trap,
    })
}

#[allow(clippy::too_many_arguments)]
fn compile_user_fn(
    module: &mut JITModule,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    func_id: FuncId,
    mir_fn: &MirFn,
    fn_ids: &[FuncId],
    rt_funcs: &RtFuncs,
    const_values: &HashMap<String, ConstVal>,
    traps: &mut TrapTable,
    ptr_ty: Type,
) -> Result<(), String> {
    let ret_clif_ty = clif_val_ty(&mir_fn.sig.return_type);
    ctx.clear();
    ctx.func.signature = module.make_signature();
    for p in &mir_fn.sig.params {
        let param_ty = if p.is_mut { ptr_ty } else { clif_val_ty(&p.ty) };
        ctx.func.signature.params.push(AbiParam::new(param_ty));
    }
    ctx.func.signature.returns.push(AbiParam::new(ret_clif_ty));

    let rt_set_cs = module.declare_func_in_func(rt_funcs.set_call_site, &mut ctx.func);
    let rt_trap = module.declare_func_in_func(rt_funcs.trap, &mut ctx.func);
    let rt_has_trap = module.declare_func_in_func(rt_funcs.has_trap, &mut ctx.func);
    let local_fn_refs: Vec<FuncRef> = fn_ids
        .iter()
        .map(|&id| module.declare_func_in_func(id, &mut ctx.func))
        .collect();

    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, builder_ctx);
        let entry_block = builder.create_block();
        builder.append_block_params_for_function_params(entry_block);
        builder.switch_to_block(entry_block);

        let epilogue_block = builder.create_block();
        builder.append_block_param(epilogue_block, ret_clif_ty);

        let mut next_var = 0u32;
        let storage = allocate_locals(
            &mut builder,
            &mir_fn.locals,
            mir_fn.sig.params.len(),
            ptr_ty,
            &mut next_var,
        );

        // Bind incoming ABI parameters into local storage
        let entry_params: Vec<Value> = builder.block_params(entry_block).to_vec();
        for (idx, param) in mir_fn.sig.params.iter().enumerate() {
            let val = entry_params[idx];
            match storage[param.local_id.0] {
                LocalStorage::Slot(slot, _) => {
                    builder.ins().stack_store(val, slot, 0);
                }
                LocalStorage::MutPtr(var, _) => {
                    builder.def_var(var, val);
                }
            }
        }

        let mut tr = FnTranslator {
            builder,
            storage,
            fn_refs: local_fn_refs,
            rt_set_cs,
            rt_trap,
            rt_has_trap,
            const_values: const_values.clone(),
            traps,
            epilogue_block,
            ret_clif_ty,
            old_vars: Vec::new(),
            old_cursor: 0,
            result_val: None,
            test_name: None,
            ptr_ty,
            terminated: false,
        };

        let ctx_sym = mir_fn.sig.to_context_symbol();

        // 1. Check `requires` preconditions at entry
        for clause in &mir_fn.contracts {
            if clause.kind != ContractKind::Requires {
                continue;
            }
            let trap_id = tr.traps.register_precondition(
                mir_fn.sig.name.clone(),
                clause.raw_text.clone(),
                clause.span,
                ctx_sym.clone(),
            );
            let cond = tr.translate_hir_expr(&clause.condition)?;
            if !tr.terminated {
                tr.emit_check_or_trap(cond, trap_id);
            }
        }

        // 2. Snapshot all `old(...)` subexpressions in `ensures` clauses BEFORE body executes
        let mut old_exprs: Vec<&HirExpr> = Vec::new();
        for clause in &mir_fn.contracts {
            if clause.kind == ContractKind::Ensures {
                collect_old_exprs(&clause.condition, &mut old_exprs);
            }
        }
        for old_inner in old_exprs {
            let val = tr.translate_hir_expr(old_inner)?;
            let var_ty = clif_val_ty(&old_inner.ty);
            let var = Variable::from_u32(next_var);
            next_var += 1;
            tr.builder.declare_var(var, var_ty);
            tr.builder.def_var(var, val);
            tr.old_vars.push(var);
        }

        // 3. Translate function body
        let body_val = tr.translate_block(&mir_fn.body)?;
        if !tr.terminated {
            let ret_v = body_val.unwrap_or_else(|| tr.zero_val(tr.ret_clif_ty));
            tr.builder.ins().jump(tr.epilogue_block, &[ret_v]);
            tr.terminated = true;
        }

        // 4. Epilogue: verify `ensures` postconditions with `result` & `old(...)` snapshots
        tr.builder.switch_to_block(tr.epilogue_block);
        tr.terminated = false;
        let ret_val = tr.builder.block_params(tr.epilogue_block)[0];
        tr.result_val = Some(ret_val);
        tr.old_cursor = 0;

        for clause in &mir_fn.contracts {
            if clause.kind != ContractKind::Ensures {
                continue;
            }
            let trap_id = tr.traps.register_postcondition(
                mir_fn.sig.name.clone(),
                clause.raw_text.clone(),
                clause.span,
                mir_fn.sig.span,
                ctx_sym.clone(),
            );
            let cond = tr.translate_hir_expr(&clause.condition)?;
            if !tr.terminated {
                tr.emit_check_or_trap(cond, trap_id);
            }
        }

        if !tr.terminated {
            tr.builder.ins().return_(&[ret_val]);
        }

        tr.builder.seal_all_blocks();
        tr.builder.finalize();
    }

    module
        .define_function(func_id, ctx)
        .map_err(|e| format!("failed to JIT compile function '{}': {e}", mir_fn.sig.name))
}

#[allow(clippy::too_many_arguments)]
fn compile_test_fn(
    module: &mut JITModule,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    func_id: FuncId,
    test: &MirTest,
    fn_ids: &[FuncId],
    rt_funcs: &RtFuncs,
    const_values: &HashMap<String, ConstVal>,
    traps: &mut TrapTable,
    ptr_ty: Type,
) -> Result<(), String> {
    ctx.clear();
    ctx.func.signature = module.make_signature();
    ctx.func.signature.returns.push(AbiParam::new(types::I64));

    let rt_set_cs = module.declare_func_in_func(rt_funcs.set_call_site, &mut ctx.func);
    let rt_trap = module.declare_func_in_func(rt_funcs.trap, &mut ctx.func);
    let rt_has_trap = module.declare_func_in_func(rt_funcs.has_trap, &mut ctx.func);
    let local_fn_refs: Vec<FuncRef> = fn_ids
        .iter()
        .map(|&id| module.declare_func_in_func(id, &mut ctx.func))
        .collect();

    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, builder_ctx);
        let entry_block = builder.create_block();
        builder.switch_to_block(entry_block);

        let epilogue_block = builder.create_block();
        builder.append_block_param(epilogue_block, types::I64);

        let mut next_var = 0u32;
        let storage = allocate_locals(&mut builder, &test.locals, 0, ptr_ty, &mut next_var);

        let mut tr = FnTranslator {
            builder,
            storage,
            fn_refs: local_fn_refs,
            rt_set_cs,
            rt_trap,
            rt_has_trap,
            const_values: const_values.clone(),
            traps,
            epilogue_block,
            ret_clif_ty: types::I64,
            old_vars: Vec::new(),
            old_cursor: 0,
            result_val: None,
            test_name: Some(test.name.clone()),
            ptr_ty,
            terminated: false,
        };

        let _ = tr.translate_block(&test.body)?;
        if !tr.terminated {
            let zero = tr.builder.ins().iconst(types::I64, 0);
            tr.builder.ins().jump(tr.epilogue_block, &[zero]);
        }

        tr.builder.switch_to_block(tr.epilogue_block);
        let ret_val = tr.builder.block_params(tr.epilogue_block)[0];
        tr.builder.ins().return_(&[ret_val]);

        tr.builder.seal_all_blocks();
        tr.builder.finalize();
    }

    module
        .define_function(func_id, ctx)
        .map_err(|e| format!("failed to JIT compile test '{}': {e}", test.name))
}

fn allocate_locals(
    builder: &mut FunctionBuilder<'_>,
    locals: &[LocalInfo],
    param_count: usize,
    ptr_ty: Type,
    next_var: &mut u32,
) -> Vec<LocalStorage> {
    locals
        .iter()
        .enumerate()
        .map(|(idx, info)| {
            let val_ty = clif_val_ty(&info.ty);
            if idx < param_count && info.is_mut {
                let var = Variable::from_u32(*next_var);
                *next_var += 1;
                builder.declare_var(var, ptr_ty);
                LocalStorage::MutPtr(var, val_ty)
            } else {
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    8,
                    3,
                ));
                LocalStorage::Slot(slot, val_ty)
            }
        })
        .collect()
}

fn collect_old_exprs<'a>(expr: &'a HirExpr, out: &mut Vec<&'a HirExpr>) {
    match &expr.kind {
        HirExprKind::Old { inner, .. } => {
            out.push(inner);
        }
        HirExprKind::Unary { operand, .. } | HirExprKind::Try(operand) => {
            collect_old_exprs(operand, out);
        }
        HirExprKind::Binary { left, right, .. } => {
            collect_old_exprs(left, out);
            collect_old_exprs(right, out);
        }
        HirExprKind::Call { args, .. } => {
            for arg in args {
                collect_old_exprs(arg, out);
            }
        }
        HirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_old_exprs(condition, out);
            if let Some(t) = &then_branch.tail_expr {
                collect_old_exprs(t, out);
            }
            if let Some(e) = else_branch {
                collect_old_exprs(e, out);
            }
        }
        _ => {}
    }
}

struct FnTranslator<'a, 'b> {
    builder: FunctionBuilder<'a>,
    storage: Vec<LocalStorage>,
    fn_refs: Vec<FuncRef>,
    rt_set_cs: FuncRef,
    rt_trap: FuncRef,
    rt_has_trap: FuncRef,
    const_values: HashMap<String, ConstVal>,
    traps: &'b mut TrapTable,
    epilogue_block: Block,
    ret_clif_ty: Type,
    old_vars: Vec<Variable>,
    old_cursor: usize,
    result_val: Option<Value>,
    test_name: Option<String>,
    ptr_ty: Type,
    terminated: bool,
}

impl<'a, 'b> FnTranslator<'a, 'b> {
    fn zero_val(&mut self, ty: Type) -> Value {
        if ty == types::F32 {
            self.builder.ins().f32const(0.0)
        } else if ty == types::F64 {
            self.builder.ins().f64const(0.0)
        } else {
            self.builder.ins().iconst(types::I64, 0)
        }
    }

    fn local_clif_ty(&self, id: LocalId) -> Type {
        match self.storage[id.0] {
            LocalStorage::Slot(_, ty) | LocalStorage::MutPtr(_, ty) => ty,
        }
    }

    fn load_local(&mut self, id: LocalId) -> Value {
        match self.storage[id.0] {
            LocalStorage::Slot(slot, ty) => self.builder.ins().stack_load(ty, slot, 0),
            LocalStorage::MutPtr(var, ty) => {
                let ptr = self.builder.use_var(var);
                self.builder.ins().load(ty, MemFlags::new(), ptr, 0)
            }
        }
    }

    fn store_local(&mut self, id: LocalId, val: Value) {
        match self.storage[id.0] {
            LocalStorage::Slot(slot, _) => {
                self.builder.ins().stack_store(val, slot, 0);
            }
            LocalStorage::MutPtr(var, _) => {
                let ptr = self.builder.use_var(var);
                self.builder.ins().store(MemFlags::new(), val, ptr, 0);
            }
        }
    }

    fn addr_of_local(&mut self, id: LocalId) -> Value {
        match self.storage[id.0] {
            LocalStorage::Slot(slot, _) => self.builder.ins().stack_addr(self.ptr_ty, slot, 0),
            LocalStorage::MutPtr(var, _) => self.builder.use_var(var),
        }
    }

    fn emit_check_or_trap(&mut self, cond: Value, trap_id: u32) {
        let pass_block = self.builder.create_block();
        let fail_block = self.builder.create_block();
        self.builder
            .ins()
            .brif(cond, pass_block, &[], fail_block, &[]);

        self.builder.switch_to_block(fail_block);
        let id_val = self.builder.ins().iconst(types::I64, i64::from(trap_id));
        self.builder.ins().call(self.rt_trap, &[id_val]);
        let zero = self.zero_val(self.ret_clif_ty);
        self.builder.ins().return_(&[zero]);

        self.builder.switch_to_block(pass_block);
        self.terminated = false;
    }

    fn emit_trap_unwind_check(&mut self) {
        let call = self.builder.ins().call(self.rt_has_trap, &[]);
        let trapped = self.builder.inst_results(call)[0];
        let abort_block = self.builder.create_block();
        let cont_block = self.builder.create_block();
        self.builder
            .ins()
            .brif(trapped, abort_block, &[], cont_block, &[]);

        self.builder.switch_to_block(abort_block);
        let zero = self.zero_val(self.ret_clif_ty);
        self.builder.ins().return_(&[zero]);

        self.builder.switch_to_block(cont_block);
        self.terminated = false;
    }

    fn translate_block(&mut self, block: &MirBlock) -> Result<Option<Value>, String> {
        for stmt in &block.stmts {
            if self.terminated {
                break;
            }
            self.translate_stmt(stmt)?;
        }
        if self.terminated {
            return Ok(None);
        }
        if let Some(tail) = &block.tail_expr {
            let val = self.translate_expr(tail)?;
            Ok(Some(val))
        } else {
            Ok(None)
        }
    }

    fn translate_stmt(&mut self, stmt: &MirStmt) -> Result<(), String> {
        match stmt {
            MirStmt::Let {
                local_id, value, ..
            } => {
                let val = self.translate_expr(value)?;
                if !self.terminated {
                    self.store_local(*local_id, val);
                }
            }
            MirStmt::Const(c) => {
                let val = eval_const_expr(&c.value, &self.const_values)?;
                self.const_values.insert(c.name.clone(), val);
            }
            MirStmt::Assign {
                target, op, value, ..
            } => {
                let MirExprKind::Local(local_id) = target.kind else {
                    return Err(
                        "Cranelift JIT only supports assignments to local variables".to_string()
                    );
                };
                let rhs = self.translate_expr(value)?;
                if self.terminated {
                    return Ok(());
                }
                let local_ty = self.local_clif_ty(local_id);
                let is_float = local_ty == types::F32 || local_ty == types::F64;
                let new_val = match op {
                    AssignOp::Assign => rhs,
                    AssignOp::AddAssign => {
                        let lhs = self.load_local(local_id);
                        if is_float {
                            self.builder.ins().fadd(lhs, rhs)
                        } else {
                            self.builder.ins().iadd(lhs, rhs)
                        }
                    }
                    AssignOp::SubAssign => {
                        let lhs = self.load_local(local_id);
                        if is_float {
                            self.builder.ins().fsub(lhs, rhs)
                        } else {
                            self.builder.ins().isub(lhs, rhs)
                        }
                    }
                    AssignOp::MulAssign => {
                        let lhs = self.load_local(local_id);
                        if is_float {
                            self.builder.ins().fmul(lhs, rhs)
                        } else {
                            self.builder.ins().imul(lhs, rhs)
                        }
                    }
                    AssignOp::DivAssign => {
                        let lhs = self.load_local(local_id);
                        if is_float {
                            self.builder.ins().fdiv(lhs, rhs)
                        } else {
                            self.builder.ins().sdiv(lhs, rhs)
                        }
                    }
                };
                self.store_local(local_id, new_val);
            }
            MirStmt::Return { value, .. } => {
                let val = match value {
                    Some(expr) => self.translate_expr(expr)?,
                    None => self.zero_val(self.ret_clif_ty),
                };
                if !self.terminated {
                    self.builder.ins().jump(self.epilogue_block, &[val]);
                    self.terminated = true;
                }
            }
            MirStmt::Assert {
                condition,
                message,
                span,
            } => {
                let cond = self.translate_expr(condition)?;
                if self.terminated {
                    return Ok(());
                }
                let msg = message.as_ref().and_then(|m| match &m.kind {
                    MirExprKind::StringLit(s) => Some(s.clone()),
                    _ => None,
                });
                let test_name = self
                    .test_name
                    .clone()
                    .unwrap_or_else(|| "<function>".to_string());
                let trap_id = self.traps.register_assertion(test_name, *span, msg);
                self.emit_check_or_trap(cond, trap_id);
            }
            MirStmt::While {
                condition, body, ..
            } => {
                let header_block = self.builder.create_block();
                let body_block = self.builder.create_block();
                let exit_block = self.builder.create_block();

                self.builder.ins().jump(header_block, &[]);

                self.builder.switch_to_block(header_block);
                self.terminated = false;
                let cond = self.translate_expr(condition)?;
                if !self.terminated {
                    self.builder
                        .ins()
                        .brif(cond, body_block, &[], exit_block, &[]);
                }

                self.builder.switch_to_block(body_block);
                self.terminated = false;
                let _ = self.translate_block(body)?;
                if !self.terminated {
                    self.builder.ins().jump(header_block, &[]);
                }

                self.builder.switch_to_block(exit_block);
                self.terminated = false;
            }
            MirStmt::For { .. } => {
                return Err("'for' loops are not yet supported in Phase 1 JIT".to_string());
            }
            MirStmt::Defer { .. } => {
                return Err("'defer' statements are not yet supported in Phase 1 JIT".to_string());
            }
            MirStmt::Expr(e) => {
                let _ = self.translate_expr(e)?;
            }
        }
        Ok(())
    }

    fn translate_expr(&mut self, expr: &MirExpr) -> Result<Value, String> {
        match &expr.kind {
            MirExprKind::IntLit(raw) => {
                let n = parse_int_literal(raw)?;
                Ok(self.builder.ins().iconst(types::I64, n))
            }
            MirExprKind::FloatLit(raw) => {
                let f = parse_float_literal(raw)?;
                if expr.ty == Ty::F32 {
                    Ok(self.builder.ins().f32const(f as f32))
                } else {
                    Ok(self.builder.ins().f64const(f))
                }
            }
            MirExprKind::BoolLit(b) => Ok(self.builder.ins().iconst(types::I64, i64::from(*b))),
            MirExprKind::NoneLit => Ok(self.builder.ins().iconst(types::I64, 0)),
            MirExprKind::StringLit(_) => Ok(self.builder.ins().iconst(types::I64, 0)),
            MirExprKind::StringInterp(parts) => {
                for part in parts {
                    if let avocet_mir::MirStringPart::Expr { expr: inner, .. } = part {
                        let _ = self.translate_expr(inner)?;
                        if self.terminated {
                            return Ok(Value::from_u32(0));
                        }
                    }
                }
                Ok(self.builder.ins().iconst(types::I64, 0))
            }
            MirExprKind::Local(id) => Ok(self.load_local(*id)),
            MirExprKind::ConstRef { name, .. } => {
                let val = self
                    .const_values
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("unresolved constant '{name}' in JIT"))?;
                Ok(match val {
                    ConstVal::Int(n) => self.builder.ins().iconst(types::I64, n),
                    ConstVal::F32(f) => self.builder.ins().f32const(f),
                    ConstVal::F64(f) => self.builder.ins().f64const(f),
                    ConstVal::Str => self.builder.ins().iconst(types::I64, 0),
                })
            }
            MirExprKind::ResultRef => self
                .result_val
                .ok_or_else(|| "'result' is only valid inside 'ensures' clauses".to_string()),
            MirExprKind::Unary { op, operand } => {
                let val = self.translate_expr(operand)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                match op {
                    UnaryOp::Neg => {
                        if operand.ty.is_float() {
                            Ok(self.builder.ins().fneg(val))
                        } else {
                            Ok(self.builder.ins().ineg(val))
                        }
                    }
                    UnaryOp::Not => {
                        let zero = self.builder.ins().iconst(types::I64, 0);
                        let cmp = self.builder.ins().icmp(IntCC::Equal, val, zero);
                        Ok(self.builder.ins().uextend(types::I64, cmp))
                    }
                    UnaryOp::Await => Err("'await' is not supported in Phase 1 JIT".to_string()),
                }
            }
            MirExprKind::Binary { op, left, right } => self.translate_binary(*op, left, right),
            MirExprKind::Call { callee, args } => self.translate_call(callee, args, expr.span),
            MirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => self.translate_if(condition, then_branch, else_branch.as_deref(), &expr.ty),
            MirExprKind::Block(block) => {
                let val = self.translate_block(block)?;
                if self.terminated {
                    Ok(Value::from_u32(0))
                } else {
                    let bty = clif_val_ty(&block.ty);
                    Ok(val.unwrap_or_else(|| self.zero_val(bty)))
                }
            }
            other => Err(format!(
                "unsupported MIR expression in Phase 1 Cranelift JIT: {other:?}"
            )),
        }
    }

    fn translate_binary(
        &mut self,
        op: BinaryOp,
        left: &MirExpr,
        right: &MirExpr,
    ) -> Result<Value, String> {
        // Short-circuit logical `and` / `or`
        if matches!(op, BinaryOp::And | BinaryOp::Or) {
            let lhs = self.translate_expr(left)?;
            if self.terminated {
                return Ok(Value::from_u32(0));
            }
            let rhs_block = self.builder.create_block();
            let merge_block = self.builder.create_block();
            self.builder.append_block_param(merge_block, types::I64);

            match op {
                BinaryOp::And => {
                    let zero = self.builder.ins().iconst(types::I64, 0);
                    self.builder
                        .ins()
                        .brif(lhs, rhs_block, &[], merge_block, &[zero]);
                }
                BinaryOp::Or => {
                    let one = self.builder.ins().iconst(types::I64, 1);
                    self.builder
                        .ins()
                        .brif(lhs, merge_block, &[one], rhs_block, &[]);
                }
                _ => unreachable!(),
            }

            self.builder.switch_to_block(rhs_block);
            self.terminated = false;
            let rhs = self.translate_expr(right)?;
            if !self.terminated {
                let zero = self.builder.ins().iconst(types::I64, 0);
                let rhs_b = self.builder.ins().icmp(IntCC::NotEqual, rhs, zero);
                let rhs_i64 = self.builder.ins().uextend(types::I64, rhs_b);
                self.builder.ins().jump(merge_block, &[rhs_i64]);
            }

            self.builder.switch_to_block(merge_block);
            self.terminated = false;
            return Ok(self.builder.block_params(merge_block)[0]);
        }

        let lhs = self.translate_expr(left)?;
        if self.terminated {
            return Ok(Value::from_u32(0));
        }
        let rhs = self.translate_expr(right)?;
        if self.terminated {
            return Ok(Value::from_u32(0));
        }

        self.emit_scalar_binary(op, lhs, rhs, left.ty.is_float())
    }

    fn emit_scalar_binary(
        &mut self,
        op: BinaryOp,
        lhs: Value,
        rhs: Value,
        is_float: bool,
    ) -> Result<Value, String> {
        let val = if is_float {
            match op {
                BinaryOp::Add => self.builder.ins().fadd(lhs, rhs),
                BinaryOp::Sub => self.builder.ins().fsub(lhs, rhs),
                BinaryOp::Mul => self.builder.ins().fmul(lhs, rhs),
                BinaryOp::Div => self.builder.ins().fdiv(lhs, rhs),
                BinaryOp::Eq => {
                    let c = self.builder.ins().fcmp(FloatCC::Equal, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Ne => {
                    let c = self.builder.ins().fcmp(FloatCC::NotEqual, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Lt => {
                    let c = self.builder.ins().fcmp(FloatCC::LessThan, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Le => {
                    let c = self.builder.ins().fcmp(FloatCC::LessThanOrEqual, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Gt => {
                    let c = self.builder.ins().fcmp(FloatCC::GreaterThan, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Ge => {
                    let c = self
                        .builder
                        .ins()
                        .fcmp(FloatCC::GreaterThanOrEqual, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Mod => return Err("modulo '%' is not supported on floats".to_string()),
                BinaryOp::Coalesce | BinaryOp::And | BinaryOp::Or => {
                    return Err("invalid binary op on floats".to_string());
                }
            }
        } else {
            match op {
                BinaryOp::Add => self.builder.ins().iadd(lhs, rhs),
                BinaryOp::Sub => self.builder.ins().isub(lhs, rhs),
                BinaryOp::Mul => self.builder.ins().imul(lhs, rhs),
                BinaryOp::Div => self.builder.ins().sdiv(lhs, rhs),
                BinaryOp::Mod => self.builder.ins().srem(lhs, rhs),
                BinaryOp::Eq => {
                    let c = self.builder.ins().icmp(IntCC::Equal, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Ne => {
                    let c = self.builder.ins().icmp(IntCC::NotEqual, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Lt => {
                    let c = self.builder.ins().icmp(IntCC::SignedLessThan, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Le => {
                    let c = self
                        .builder
                        .ins()
                        .icmp(IntCC::SignedLessThanOrEqual, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Gt => {
                    let c = self.builder.ins().icmp(IntCC::SignedGreaterThan, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Ge => {
                    let c = self
                        .builder
                        .ins()
                        .icmp(IntCC::SignedGreaterThanOrEqual, lhs, rhs);
                    self.builder.ins().uextend(types::I64, c)
                }
                BinaryOp::Coalesce => {
                    return Err("'??' operator is not yet supported in Phase 1 JIT".to_string());
                }
                BinaryOp::And | BinaryOp::Or => unreachable!(),
            }
        };
        Ok(val)
    }

    fn emit_numeric_cast(&mut self, val: Value, from_ty: &Ty, to_ty: &Ty) -> Value {
        let from_clif = clif_val_ty(from_ty);
        let to_clif = clif_val_ty(to_ty);
        match (from_clif, to_clif) {
            (a, b) if a == b => val,
            (types::I64, types::F64) => self.builder.ins().fcvt_from_sint(types::F64, val),
            (types::I64, types::F32) => self.builder.ins().fcvt_from_sint(types::F32, val),
            (types::F64, types::I64) | (types::F32, types::I64) => {
                self.builder.ins().fcvt_to_sint_sat(types::I64, val)
            }
            (types::F32, types::F64) => self.builder.ins().fpromote(types::F64, val),
            (types::F64, types::F32) => self.builder.ins().fdemote(types::F32, val),
            _ => val,
        }
    }

    fn translate_call(
        &mut self,
        callee: &MirCallee,
        args: &[MirCallArg],
        call_span: avocet_diag::ByteSpan,
    ) -> Result<Value, String> {
        match callee {
            MirCallee::Function(FnId(idx)) => {
                let mut arg_vals = Vec::with_capacity(args.len());
                for arg in args {
                    if arg.pass_by_mut {
                        let MirExprKind::Local(local_id) = arg.expr.kind else {
                            return Err("mut call argument must be a local variable".to_string());
                        };
                        arg_vals.push(self.addr_of_local(local_id));
                    } else {
                        let v = self.translate_expr(&arg.expr)?;
                        if self.terminated {
                            return Ok(Value::from_u32(0));
                        }
                        arg_vals.push(v);
                    }
                }

                // Record call site for accurate E3012 precondition diagnostics
                let cs_id = self.traps.register_call_site(call_span);
                let cs_val = self.builder.ins().iconst(types::I64, i64::from(cs_id));
                self.builder.ins().call(self.rt_set_cs, &[cs_val]);

                let func_ref = self.fn_refs[*idx];
                let call = self.builder.ins().call(func_ref, &arg_vals);
                let result = self.builder.inst_results(call)[0];

                // Unwind cleanly if callee triggered a contract/assertion trap
                self.emit_trap_unwind_check();
                Ok(result)
            }
            MirCallee::BuiltinCast(target_ty) => {
                if let Some(arg) = args.first() {
                    let val = self.translate_expr(&arg.expr)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    Ok(self.emit_numeric_cast(val, &arg.expr.ty, target_ty))
                } else {
                    Ok(self.zero_val(clif_val_ty(target_ty)))
                }
            }
            MirCallee::BuiltinPrint => Ok(self.builder.ins().iconst(types::I64, 0)),
            MirCallee::BuiltinOk | MirCallee::BuiltinErr | MirCallee::BuiltinSome => {
                Err("Option/Result constructors are not yet supported in Phase 1 JIT".to_string())
            }
            MirCallee::ImportedFunction { .. } => {
                Err("cross-module function calls are not yet supported in Phase 1 JIT".to_string())
            }
            MirCallee::Method { .. } => {
                Err("method calls are not yet supported in Phase 1 JIT".to_string())
            }
            MirCallee::Dynamic(_) => {
                Err("indirect function calls are not yet supported in Phase 1 JIT".to_string())
            }
        }
    }

    fn translate_if(
        &mut self,
        condition: &MirExpr,
        then_branch: &MirBlock,
        else_branch: Option<&MirExpr>,
        result_ty: &Ty,
    ) -> Result<Value, String> {
        let cond = self.translate_expr(condition)?;
        if self.terminated {
            return Ok(Value::from_u32(0));
        }

        let merge_ty = clif_val_ty(result_ty);
        let then_block = self.builder.create_block();
        let else_block = self.builder.create_block();
        let merge_block = self.builder.create_block();
        self.builder.append_block_param(merge_block, merge_ty);

        self.builder
            .ins()
            .brif(cond, then_block, &[], else_block, &[]);

        // Then branch
        self.builder.switch_to_block(then_block);
        self.terminated = false;
        let then_val = self.translate_block(then_branch)?;
        let then_fell_through = !self.terminated;
        if then_fell_through {
            let v = then_val.unwrap_or_else(|| self.zero_val(merge_ty));
            self.builder.ins().jump(merge_block, &[v]);
        }

        // Else branch
        self.builder.switch_to_block(else_block);
        self.terminated = false;
        let else_val = match else_branch {
            Some(expr) => Some(self.translate_expr(expr)?),
            None => None,
        };
        let else_fell_through = !self.terminated;
        if else_fell_through {
            let v = else_val.unwrap_or_else(|| self.zero_val(merge_ty));
            self.builder.ins().jump(merge_block, &[v]);
        }

        if then_fell_through || else_fell_through {
            self.builder.switch_to_block(merge_block);
            self.terminated = false;
            Ok(self.builder.block_params(merge_block)[0])
        } else {
            // Both branches terminated (e.g. returned); terminate unreachable merge block cleanly.
            self.builder.switch_to_block(merge_block);
            let zero = self.zero_val(self.ret_clif_ty);
            self.builder.ins().return_(&[zero]);
            self.terminated = true;
            Ok(Value::from_u32(0))
        }
    }

    /// Translates an HIR contract expression (`requires` / `ensures`, supporting `old(...)` and `result`).
    fn translate_hir_expr(&mut self, expr: &HirExpr) -> Result<Value, String> {
        match &expr.kind {
            HirExprKind::IntLit(raw) => {
                let n = parse_int_literal(raw)?;
                Ok(self.builder.ins().iconst(types::I64, n))
            }
            HirExprKind::FloatLit(raw) => {
                let f = parse_float_literal(raw)?;
                if expr.ty == Ty::F32 {
                    Ok(self.builder.ins().f32const(f as f32))
                } else {
                    Ok(self.builder.ins().f64const(f))
                }
            }
            HirExprKind::BoolLit(b) => Ok(self.builder.ins().iconst(types::I64, i64::from(*b))),
            HirExprKind::Local(id) => Ok(self.load_local(*id)),
            HirExprKind::ConstRef { name, .. } => {
                let val = self
                    .const_values
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("unresolved constant '{name}' in contract"))?;
                Ok(match val {
                    ConstVal::Int(n) => self.builder.ins().iconst(types::I64, n),
                    ConstVal::F32(f) => self.builder.ins().f32const(f),
                    ConstVal::F64(f) => self.builder.ins().f64const(f),
                    ConstVal::Str => self.builder.ins().iconst(types::I64, 0),
                })
            }
            HirExprKind::ResultRef => self
                .result_val
                .ok_or_else(|| "'result' is only valid inside 'ensures' clauses".to_string()),
            HirExprKind::Old { .. } => {
                let var = self
                    .old_vars
                    .get(self.old_cursor)
                    .copied()
                    .ok_or_else(|| "missing pre-evaluated 'old(...)' snapshot".to_string())?;
                self.old_cursor += 1;
                Ok(self.builder.use_var(var))
            }
            HirExprKind::Unary { op, operand } => {
                let val = self.translate_hir_expr(operand)?;
                match op {
                    UnaryOp::Neg => {
                        if operand.ty.is_float() {
                            Ok(self.builder.ins().fneg(val))
                        } else {
                            Ok(self.builder.ins().ineg(val))
                        }
                    }
                    UnaryOp::Not => {
                        let zero = self.builder.ins().iconst(types::I64, 0);
                        let cmp = self.builder.ins().icmp(IntCC::Equal, val, zero);
                        Ok(self.builder.ins().uextend(types::I64, cmp))
                    }
                    UnaryOp::Await => Err("'await' is not allowed inside contracts".to_string()),
                }
            }
            HirExprKind::Binary { op, left, right } => self.translate_hir_binary(*op, left, right),
            HirExprKind::Call {
                callee: HirCallee::BuiltinCast(target_ty),
                args,
            } => {
                let arg = args
                    .first()
                    .ok_or_else(|| "cast in contract requires 1 argument".to_string())?;
                let val = self.translate_hir_expr(arg)?;
                Ok(self.emit_numeric_cast(val, &arg.ty, target_ty))
            }
            other => Err(format!(
                "unsupported expression in contract clause: {other:?}"
            )),
        }
    }

    fn translate_hir_binary(
        &mut self,
        op: BinaryOp,
        left: &HirExpr,
        right: &HirExpr,
    ) -> Result<Value, String> {
        if matches!(op, BinaryOp::And | BinaryOp::Or) {
            let lhs = self.translate_hir_expr(left)?;
            let rhs_block = self.builder.create_block();
            let merge_block = self.builder.create_block();
            self.builder.append_block_param(merge_block, types::I64);
            match op {
                BinaryOp::And => {
                    let zero = self.builder.ins().iconst(types::I64, 0);
                    self.builder
                        .ins()
                        .brif(lhs, rhs_block, &[], merge_block, &[zero]);
                }
                BinaryOp::Or => {
                    let one = self.builder.ins().iconst(types::I64, 1);
                    self.builder
                        .ins()
                        .brif(lhs, merge_block, &[one], rhs_block, &[]);
                }
                _ => unreachable!(),
            }
            self.builder.switch_to_block(rhs_block);
            let rhs = self.translate_hir_expr(right)?;
            let zero = self.builder.ins().iconst(types::I64, 0);
            let rhs_b = self.builder.ins().icmp(IntCC::NotEqual, rhs, zero);
            let rhs_i64 = self.builder.ins().uextend(types::I64, rhs_b);
            self.builder.ins().jump(merge_block, &[rhs_i64]);
            self.builder.switch_to_block(merge_block);
            return Ok(self.builder.block_params(merge_block)[0]);
        }

        let lhs = self.translate_hir_expr(left)?;
        let rhs = self.translate_hir_expr(right)?;
        self.emit_scalar_binary(op, lhs, rhs, left.ty.is_float())
    }
}

fn eval_consts(mir: &MirProgram) -> Result<HashMap<String, ConstVal>, String> {
    let mut map = HashMap::new();
    for c in &mir.consts {
        let val = eval_const_expr(&c.value, &map)?;
        map.insert(c.name.clone(), val);
    }
    Ok(map)
}

fn eval_const_expr(expr: &HirExpr, env: &HashMap<String, ConstVal>) -> Result<ConstVal, String> {
    match &expr.kind {
        HirExprKind::IntLit(raw) => Ok(ConstVal::Int(parse_int_literal(raw)?)),
        HirExprKind::FloatLit(raw) => {
            let f = parse_float_literal(raw)?;
            if expr.ty == Ty::F32 {
                Ok(ConstVal::F32(f as f32))
            } else {
                Ok(ConstVal::F64(f))
            }
        }
        HirExprKind::BoolLit(b) => Ok(ConstVal::Int(i64::from(*b))),
        HirExprKind::StringLit(_) => Ok(ConstVal::Str),
        HirExprKind::ConstRef { name, .. } => env
            .get(name)
            .cloned()
            .ok_or_else(|| format!("unknown constant '{name}' in const expression")),
        HirExprKind::Unary { op, operand } => {
            let v = eval_const_expr(operand, env)?;
            match (op, v) {
                (UnaryOp::Neg, ConstVal::Int(n)) => Ok(ConstVal::Int(-n)),
                (UnaryOp::Neg, ConstVal::F32(f)) => Ok(ConstVal::F32(-f)),
                (UnaryOp::Neg, ConstVal::F64(f)) => Ok(ConstVal::F64(-f)),
                (UnaryOp::Not, ConstVal::Int(n)) => Ok(ConstVal::Int(i64::from(n == 0))),
                _ => Err("unsupported unary op in const expression".to_string()),
            }
        }
        HirExprKind::Binary { op, left, right } => {
            let l = eval_const_expr(left, env)?;
            let r = eval_const_expr(right, env)?;
            match (l, r) {
                (ConstVal::Int(a), ConstVal::Int(b)) => Ok(ConstVal::Int(match op {
                    BinaryOp::Add => a.wrapping_add(b),
                    BinaryOp::Sub => a.wrapping_sub(b),
                    BinaryOp::Mul => a.wrapping_mul(b),
                    BinaryOp::Div => a / b,
                    BinaryOp::Mod => a % b,
                    BinaryOp::Eq => i64::from(a == b),
                    BinaryOp::Ne => i64::from(a != b),
                    BinaryOp::Lt => i64::from(a < b),
                    BinaryOp::Le => i64::from(a <= b),
                    BinaryOp::Gt => i64::from(a > b),
                    BinaryOp::Ge => i64::from(a >= b),
                    BinaryOp::And => i64::from(a != 0 && b != 0),
                    BinaryOp::Or => i64::from(a != 0 || b != 0),
                    BinaryOp::Coalesce => return Err("'??' not valid in const".to_string()),
                })),
                (ConstVal::F64(a), ConstVal::F64(b)) => Ok(match op {
                    BinaryOp::Add => ConstVal::F64(a + b),
                    BinaryOp::Sub => ConstVal::F64(a - b),
                    BinaryOp::Mul => ConstVal::F64(a * b),
                    BinaryOp::Div => ConstVal::F64(a / b),
                    BinaryOp::Eq => ConstVal::Int(i64::from(a == b)),
                    BinaryOp::Ne => ConstVal::Int(i64::from(a != b)),
                    BinaryOp::Lt => ConstVal::Int(i64::from(a < b)),
                    BinaryOp::Le => ConstVal::Int(i64::from(a <= b)),
                    BinaryOp::Gt => ConstVal::Int(i64::from(a > b)),
                    BinaryOp::Ge => ConstVal::Int(i64::from(a >= b)),
                    _ => return Err("unsupported float op in const".to_string()),
                }),
                (ConstVal::F32(a), ConstVal::F32(b)) => Ok(match op {
                    BinaryOp::Add => ConstVal::F32(a + b),
                    BinaryOp::Sub => ConstVal::F32(a - b),
                    BinaryOp::Mul => ConstVal::F32(a * b),
                    BinaryOp::Div => ConstVal::F32(a / b),
                    BinaryOp::Eq => ConstVal::Int(i64::from(a == b)),
                    BinaryOp::Ne => ConstVal::Int(i64::from(a != b)),
                    BinaryOp::Lt => ConstVal::Int(i64::from(a < b)),
                    BinaryOp::Le => ConstVal::Int(i64::from(a <= b)),
                    BinaryOp::Gt => ConstVal::Int(i64::from(a > b)),
                    BinaryOp::Ge => ConstVal::Int(i64::from(a >= b)),
                    _ => return Err("unsupported f32 op in const".to_string()),
                }),
                _ => Err("mismatched operand types in const expression".to_string()),
            }
        }
        HirExprKind::Call {
            callee: HirCallee::BuiltinCast(target_ty),
            args,
        } => {
            let arg = args
                .first()
                .ok_or_else(|| "cast in const requires 1 argument".to_string())?;
            let val = eval_const_expr(arg, env)?;
            Ok(match (val, target_ty) {
                (ConstVal::Int(n), Ty::F64) => ConstVal::F64(n as f64),
                (ConstVal::Int(n), Ty::F32) => ConstVal::F32(n as f32),
                (ConstVal::F64(f), t) if t.is_int() => ConstVal::Int(f as i64),
                (ConstVal::F32(f), t) if t.is_int() => ConstVal::Int(f as i64),
                (ConstVal::F32(f), Ty::F64) => ConstVal::F64(f64::from(f)),
                (ConstVal::F64(f), Ty::F32) => ConstVal::F32(f as f32),
                (v, _) => v,
            })
        }
        other => Err(format!("unsupported const expression: {other:?}")),
    }
}

fn parse_int_literal(raw: &str) -> Result<i64, String> {
    let cleaned = raw.replace('_', "");
    let parsed = if let Some(hex) = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
    {
        i64::from_str_radix(hex, 16)
    } else if let Some(bin) = cleaned
        .strip_prefix("0b")
        .or_else(|| cleaned.strip_prefix("0B"))
    {
        i64::from_str_radix(bin, 2)
    } else if let Some(oct) = cleaned
        .strip_prefix("0o")
        .or_else(|| cleaned.strip_prefix("0O"))
    {
        i64::from_str_radix(oct, 8)
    } else {
        cleaned.parse::<i64>()
    };
    parsed.map_err(|e| format!("invalid integer literal '{raw}': {e}"))
}

fn parse_float_literal(raw: &str) -> Result<f64, String> {
    let cleaned = raw.replace('_', "");
    cleaned
        .parse::<f64>()
        .map_err(|e| format!("invalid float literal '{raw}': {e}"))
}

// Keep unused import check satisfied if HirContract is only referenced via MirFn
const _: Option<HirContract> = None;
