//! Cranelift `cranelift-object` AOT object file (`.o` / `.obj`) compiler (Week 23).
//!
//! Reuses 100% of the monomorphization, Perceus FBIP CFG, contract, and expression lowering
//! pipeline from `jit.rs` while emitting relocatable native machine code and `.rodata` string
//! sections ready for static linking against `avocet-rt`.

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use avocet_hir::{HirExpr, HirExprKind, HirPattern, HirPatternKind, Ty};
use avocet_mir::{
    MirBlock, MirCallee, MirExpr, MirExprKind, MirFn, MirInst, MirOperand, MirProgram, MirRvalue,
    MirStmt, MirStringPart, MirTerminator,
};
use cranelift_codegen::ir::{AbiParam, InstBuilder, types};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};

use crate::jit::{
    ConstVal, ProgramMeta, StringSource, clif_val_ty, compile_fbip_cfg_fn, compile_user_fn,
    declare_runtime_funcs, eval_consts, target_type_name,
};
use crate::monomorph::monomorphize_program;
use crate::runtime::TrapTable;

/// Options controlling native `.o` / `.obj` emission via `cranelift-object`.
#[derive(Clone, Debug)]
pub struct ObjectOptions {
    /// Object module name embedded in symbol metadata.
    pub module_name: String,
    /// Require a `fn main()` entry point and emit exported `avocet_user_main() -> i64`.
    pub require_main: bool,
    /// Also emit C-ABI `main() -> i32` calling `avocet_user_main()` (for direct `cc` linking).
    pub emit_c_main: bool,
}

impl Default for ObjectOptions {
    fn default() -> Self {
        Self {
            module_name: "avocet_aot".to_string(),
            require_main: true,
            emit_c_main: false,
        }
    }
}

/// Emitted native relocatable object file (`.o` / `.obj`) produced by `cranelift-object`.
#[derive(Clone, Debug)]
pub struct AotObjectArtifact {
    pub bytes: Vec<u8>,
    pub has_main: bool,
    pub compile_ms: f64,
}

/// Compiles `raw_mir` into a native relocatable object file (`.o` on Unix, `.obj` on Windows).
pub(crate) fn compile_to_object(
    raw_mir: &MirProgram,
    opts: &ObjectOptions,
) -> Result<AotObjectArtifact, String> {
    let start = Instant::now();
    let mir = monomorphize_program(raw_mir);

    let mut flag_builder = settings::builder();
    flag_builder
        .set("use_colocated_libcalls", "false")
        .map_err(|e| format!("cranelift flag error: {e}"))?;
    flag_builder
        .set("is_pic", "true")
        .map_err(|e| format!("cranelift flag error: {e}"))?;
    flag_builder
        .set("opt_level", "speed")
        .map_err(|e| format!("cranelift flag error: {e}"))?;

    let isa_builder =
        cranelift_native::builder().map_err(|e| format!("host ISA unavailable: {e}"))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| format!("failed to build host ISA: {e}"))?;

    let obj_builder = ObjectBuilder::new(
        isa,
        opts.module_name.clone(),
        cranelift_module::default_libcall_names(),
    )
    .map_err(|e| format!("failed to create Cranelift ObjectBuilder: {e}"))?;

    let mut module = ObjectModule::new(obj_builder);
    let ptr_ty = module.target_config().pointer_type();
    let rt_funcs = declare_runtime_funcs(&mut module, true)?;

    let const_values = eval_consts(&mir)?;

    // Pre-collect and emit every UTF-8 string literal into `.rodata` DataIds.
    let string_data_ids = emit_rodata_strings(&mut module, &mir, &const_values)?;

    // Build struct & enum lookup tables.
    let mut struct_by_name = HashMap::new();
    for (i, s) in mir.structs.iter().enumerate() {
        struct_by_name.insert(s.name.clone(), i);
    }
    let mut enum_by_name = HashMap::new();
    for (i, e) in mir.enums.iter().enumerate() {
        enum_by_name.insert(e.name.clone(), i);
    }

    // Declare all concrete (non-generic) user functions.
    let mut fn_ids: Vec<Option<FuncId>> = Vec::with_capacity(mir.functions.len());
    let mut main_fn_entry: Option<(FuncId, &MirFn)> = None;
    for f in &mir.functions {
        if !f.sig.generic_params.is_empty() {
            fn_ids.push(None);
            continue;
        }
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
            .map_err(|e| format!("failed to declare AOT function '{}': {e}", f.sig.name))?;
        if f.sig.name == "main" {
            if !f.sig.params.is_empty() {
                return Err("'fn main()' must not take parameters in AOT build".to_string());
            }
            main_fn_entry = Some((id, f));
        }
        fn_ids.push(Some(id));
    }

    if opts.require_main && main_fn_entry.is_none() {
        return Err(
            "cannot build executable: no 'fn main()' entry point found (use --emit-obj for library objects)"
                .to_string(),
        );
    }

    // Declare all concrete impl methods.
    let mut methods: HashMap<(String, String), (FuncId, Ty, bool)> = HashMap::new();
    let mut method_entries: Vec<(FuncId, &MirFn)> = Vec::new();
    for (imp_idx, imp) in mir.impls.iter().enumerate() {
        let tname = target_type_name(&imp.target_type);
        for (m_idx, m) in imp.methods.iter().enumerate() {
            if !m.sig.generic_params.is_empty() {
                continue;
            }
            let mut sig = module.make_signature();
            for p in &m.sig.params {
                let param_ty = if p.is_mut { ptr_ty } else { clif_val_ty(&p.ty) };
                sig.params.push(AbiParam::new(param_ty));
            }
            sig.returns
                .push(AbiParam::new(clif_val_ty(&m.sig.return_type)));
            let symbol = format!(
                "avocet_impl_{imp_idx}_{m_idx}_{}_{}",
                tname.replace('.', "_"),
                m.sig.name
            );
            let id = module
                .declare_function(&symbol, Linkage::Local, &sig)
                .map_err(|e| {
                    format!("failed to declare AOT method '{tname}.{}': {e}", m.sig.name)
                })?;
            let is_mut_self = m.sig.params.first().is_some_and(|p| p.is_self && p.is_mut);
            methods.insert(
                (tname.clone(), m.sig.name.clone()),
                (id, m.sig.return_type.clone(), is_mut_self),
            );
            method_entries.push((id, m));
        }
    }

    let meta = ProgramMeta {
        structs: &mir.structs,
        struct_by_name,
        enums: &mir.enums,
        enum_by_name,
        methods,
        fn_ids,
    };

    let mut traps = TrapTable::default();
    let mut builder_ctx = FunctionBuilderContext::new();
    let mut ctx = module.make_context();

    // Compile all concrete user functions (using native FBIP CFG codegen when reuse_sites > 0).
    for (idx, f) in mir.functions.iter().enumerate() {
        let Some(func_id) = meta.fn_ids[idx] else {
            continue;
        };
        if f.cfg.rc_stats().reuse_sites > 0 && f.contracts.is_empty() {
            compile_fbip_cfg_fn(
                &mut module,
                &mut ctx,
                &mut builder_ctx,
                func_id,
                f,
                &meta,
                &rt_funcs,
                StringSource::Aot(&string_data_ids),
                ptr_ty,
            )?;
        } else {
            compile_user_fn(
                &mut module,
                &mut ctx,
                &mut builder_ctx,
                func_id,
                f,
                &meta,
                &rt_funcs,
                &const_values,
                &mut traps,
                StringSource::Aot(&string_data_ids),
                ptr_ty,
            )?;
        }
    }

    // Compile all concrete impl methods.
    for (func_id, m) in method_entries {
        compile_user_fn(
            &mut module,
            &mut ctx,
            &mut builder_ctx,
            func_id,
            m,
            &meta,
            &rt_funcs,
            &const_values,
            &mut traps,
            StringSource::Aot(&string_data_ids),
            ptr_ty,
        )?;
    }

    // Emit exported `avocet_user_main() -> i64` (and optional C `main() -> i32`) when `fn main` exists.
    let has_main = main_fn_entry.is_some();
    if let Some((main_fid, main_fn)) = main_fn_entry {
        let user_main_id = emit_user_main_wrapper(
            &mut module,
            &mut ctx,
            &mut builder_ctx,
            main_fid,
            &main_fn.sig.return_type,
        )?;
        if opts.emit_c_main {
            emit_c_main_wrapper(&mut module, &mut ctx, &mut builder_ctx, user_main_id)?;
        }
    }

    let product = module.finish();
    let bytes = product
        .emit()
        .map_err(|e| format!("failed to emit native object file: {e}"))?;

    let compile_ms = start.elapsed().as_secs_f64() * 1000.0;
    Ok(AotObjectArtifact {
        bytes,
        has_main,
        compile_ms,
    })
}

fn emit_user_main_wrapper(
    module: &mut ObjectModule,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    user_main_fid: FuncId,
    ret_ty: &Ty,
) -> Result<FuncId, String> {
    let mut sig = module.make_signature();
    sig.returns.push(AbiParam::new(types::I64));
    let wrapper_id = module
        .declare_function("avocet_user_main", Linkage::Export, &sig)
        .map_err(|e| format!("failed to declare avocet_user_main: {e}"))?;

    ctx.clear();
    ctx.func.signature = sig;
    let target_ref = module.declare_func_in_func(user_main_fid, &mut ctx.func);
    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, builder_ctx);
        let entry = builder.create_block();
        builder.switch_to_block(entry);
        let call = builder.ins().call(target_ref, &[]);
        let exit_code = match ret_ty {
            Ty::I64 | Ty::I32 | Ty::I16 | Ty::I8 | Ty::U64 | Ty::U32 | Ty::U16 | Ty::U8 => {
                builder.inst_results(call)[0]
            }
            _ => builder.ins().iconst(types::I64, 0),
        };
        builder.ins().return_(&[exit_code]);
        builder.seal_all_blocks();
        builder.finalize();
    }
    module
        .define_function(wrapper_id, ctx)
        .map_err(|e| format!("failed to define avocet_user_main: {e}"))?;
    Ok(wrapper_id)
}

fn emit_c_main_wrapper(
    module: &mut ObjectModule,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    user_main_wrapper: FuncId,
) -> Result<(), String> {
    let mut sig = module.make_signature();
    sig.returns.push(AbiParam::new(types::I32));
    let c_main_id = module
        .declare_function("main", Linkage::Export, &sig)
        .map_err(|e| format!("failed to declare C main: {e}"))?;

    ctx.clear();
    ctx.func.signature = sig;
    let target_ref = module.declare_func_in_func(user_main_wrapper, &mut ctx.func);
    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, builder_ctx);
        let entry = builder.create_block();
        builder.switch_to_block(entry);
        let call = builder.ins().call(target_ref, &[]);
        let code64 = builder.inst_results(call)[0];
        let code32 = builder.ins().ireduce(types::I32, code64);
        builder.ins().return_(&[code32]);
        builder.seal_all_blocks();
        builder.finalize();
    }
    module
        .define_function(c_main_id, ctx)
        .map_err(|e| format!("failed to define C main: {e}"))
}

fn emit_rodata_strings(
    module: &mut ObjectModule,
    mir: &MirProgram,
    const_values: &HashMap<String, ConstVal>,
) -> Result<HashMap<String, DataId>, String> {
    let mut all_strings = BTreeSet::new();
    // Always include empty string (used as accumulator in `StringInterp`).
    all_strings.insert(String::new());

    for val in const_values.values() {
        if let ConstVal::Str(s) = val {
            all_strings.insert(s.clone());
        }
    }
    for s in &mir.structs {
        for f in &s.fields {
            if let Some(def) = &f.default {
                collect_hir_strings(def, &mut all_strings);
            }
        }
        for inv in &s.invariants {
            collect_hir_strings(&inv.condition, &mut all_strings);
        }
    }
    for f in &mir.functions {
        collect_fn_strings(f, &mut all_strings);
    }
    for imp in &mir.impls {
        for m in &imp.methods {
            collect_fn_strings(m, &mut all_strings);
        }
    }

    let mut out = HashMap::with_capacity(all_strings.len());
    for (idx, s) in all_strings.into_iter().enumerate() {
        let sym = format!("avocet_rostr_{idx}");
        let data_id = module
            .declare_data(&sym, Linkage::Local, false, false)
            .map_err(|e| format!("failed to declare rodata string '{sym}': {e}"))?;
        let mut desc = DataDescription::new();
        // Ensure non-zero byte payload in section even for empty string `""`.
        let bytes = if s.is_empty() {
            vec![0u8].into_boxed_slice()
        } else {
            s.as_bytes().to_vec().into_boxed_slice()
        };
        desc.define(bytes);
        module
            .define_data(data_id, &desc)
            .map_err(|e| format!("failed to define rodata string '{sym}': {e}"))?;
        out.insert(s, data_id);
    }
    Ok(out)
}

fn collect_fn_strings(f: &MirFn, out: &mut BTreeSet<String>) {
    collect_block_strings(&f.body, out);
    for c in &f.contracts {
        collect_hir_strings(&c.condition, out);
    }
    for bb in &f.cfg.blocks {
        for inst in &bb.insts {
            if let MirInst::Assign { rvalue, .. } = inst {
                match rvalue {
                    MirRvalue::Use(op) | MirRvalue::Unary { operand: op, .. } => {
                        collect_op_strings(op, out);
                    }
                    MirRvalue::Binary { left, right, .. } => {
                        collect_op_strings(left, out);
                        collect_op_strings(right, out);
                    }
                    MirRvalue::StructInit { fields, .. } | MirRvalue::AllocAt { fields, .. } => {
                        for (_, op) in fields {
                            collect_op_strings(op, out);
                        }
                    }
                    _ => {}
                }
            }
        }
        if let MirTerminator::Return { value: Some(op) } = &bb.terminator {
            collect_op_strings(op, out);
        }
    }
}

fn collect_op_strings(op: &MirOperand, out: &mut BTreeSet<String>) {
    if let MirOperand::ConstStr(s) = op {
        out.insert(s.clone());
    }
}

fn collect_block_strings(block: &MirBlock, out: &mut BTreeSet<String>) {
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let { value, .. } => collect_expr_strings(value, out),
            MirStmt::Assign { target, value, .. } => {
                collect_expr_strings(target, out);
                collect_expr_strings(value, out);
            }
            MirStmt::Expr(e) => collect_expr_strings(e, out),
            MirStmt::Defer { body, .. } => collect_expr_strings(body, out),
            MirStmt::Return { value, .. } => {
                if let Some(v) = value {
                    collect_expr_strings(v, out);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                collect_expr_strings(condition, out);
                collect_block_strings(body, out);
            }
            MirStmt::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                collect_pattern_strings(pattern, out);
                collect_expr_strings(iterable, out);
                collect_block_strings(body, out);
            }
            MirStmt::Assert { condition, .. } => collect_expr_strings(condition, out),
            MirStmt::Const(c) => collect_hir_strings(&c.value, out),
        }
    }
    if let Some(tail) = &block.tail_expr {
        collect_expr_strings(tail, out);
    }
}

fn collect_expr_strings(expr: &MirExpr, out: &mut BTreeSet<String>) {
    match &expr.kind {
        MirExprKind::StringLit(s) => {
            out.insert(s.clone());
        }
        MirExprKind::StringInterp(parts) => {
            for part in parts {
                match part {
                    MirStringPart::Literal(s) => {
                        out.insert(s.clone());
                    }
                    MirStringPart::Expr { expr, .. } => collect_expr_strings(expr, out),
                }
            }
        }
        MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
            collect_expr_strings(operand, out);
        }
        MirExprKind::Binary { left, right, .. } => {
            collect_expr_strings(left, out);
            collect_expr_strings(right, out);
        }
        MirExprKind::Call { callee, args } => {
            match callee {
                MirCallee::Method { receiver, .. } => collect_expr_strings(receiver, out),
                MirCallee::Dynamic(inner) => collect_expr_strings(inner, out),
                _ => {}
            }
            for a in args {
                collect_expr_strings(&a.expr, out);
            }
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_expr_strings(condition, out);
            collect_block_strings(then_branch, out);
            if let Some(eb) = else_branch {
                collect_expr_strings(eb, out);
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => collect_block_strings(b, out),
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                collect_expr_strings(&f.value, out);
            }
        }
        MirExprKind::Field { base, .. } => collect_expr_strings(base, out),
        MirExprKind::ListLit(elems) | MirExprKind::TupleLit(elems) => {
            for e in elems {
                collect_expr_strings(e, out);
            }
        }
        MirExprKind::MapLit(entries) => {
            for entry in entries {
                collect_expr_strings(&entry.key, out);
                collect_expr_strings(&entry.value, out);
            }
        }
        MirExprKind::Index { base, index } => {
            collect_expr_strings(base, out);
            collect_expr_strings(index, out);
        }
        MirExprKind::Match { scrutinee, arms } => {
            collect_expr_strings(scrutinee, out);
            for arm in arms {
                collect_pattern_strings(&arm.pattern, out);
                if let Some(g) = &arm.guard {
                    collect_expr_strings(g, out);
                }
                collect_expr_strings(&arm.body, out);
            }
        }
        MirExprKind::Lambda { body, .. } => collect_expr_strings(body, out),
        _ => {}
    }
}

fn collect_pattern_strings(pat: &HirPattern, out: &mut BTreeSet<String>) {
    match &pat.kind {
        HirPatternKind::StringLit(s) => {
            out.insert(s.clone());
        }
        HirPatternKind::Tuple(ps) | HirPatternKind::EnumVariant { args: ps, .. } => {
            for p in ps {
                collect_pattern_strings(p, out);
            }
        }
        HirPatternKind::StructVariant { fields, .. } => {
            for (_, p) in fields {
                collect_pattern_strings(p, out);
            }
        }
        HirPatternKind::Some(inner) | HirPatternKind::Ok(inner) | HirPatternKind::Err(inner) => {
            collect_pattern_strings(inner, out);
        }
        _ => {}
    }
}

fn collect_hir_strings(expr: &HirExpr, out: &mut BTreeSet<String>) {
    match &expr.kind {
        HirExprKind::StringLit(s) => {
            out.insert(s.clone());
        }
        HirExprKind::Unary { operand, .. }
        | HirExprKind::Try(operand)
        | HirExprKind::Old { inner: operand, .. } => collect_hir_strings(operand, out),
        HirExprKind::Binary { left, right, .. } => {
            collect_hir_strings(left, out);
            collect_hir_strings(right, out);
        }
        HirExprKind::Call { args, .. } => {
            for a in args {
                collect_hir_strings(a, out);
            }
        }
        HirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_hir_strings(condition, out);
            if let Some(t) = &then_branch.tail_expr {
                collect_hir_strings(t, out);
            }
            if let Some(e) = else_branch {
                collect_hir_strings(e, out);
            }
        }
        HirExprKind::Field { base, .. } => collect_hir_strings(base, out),
        _ => {}
    }
}
