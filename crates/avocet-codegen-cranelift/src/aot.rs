//! Cranelift `cranelift-object` AOT object file (`.o` / `.obj`) compiler (Week 23).
//!
//! Reuses 100% of the monomorphization, Perceus FBIP CFG, contract, and expression lowering
//! pipeline from `jit.rs` while emitting relocatable native machine code and `.rodata` string
//! sections ready for static linking against `avocet-rt`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Instant;

use avocet_hir::{HirExpr, HirExprKind, HirPattern, HirPatternKind, Ty};
use avocet_mir::kernel_safety::kernel_arg_index;
use avocet_mir::{
    MirBlock, MirCallee, MirExpr, MirExprKind, MirFn, MirInst, MirOperand, MirProgram, MirRvalue,
    MirStmt, MirStringPart, MirTerminator,
};
use avocet_parser::ContractKind;
use cranelift_codegen::ir::{AbiParam, InstBuilder, types};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};

use crate::jit::{
    ConstVal, NativeExport, ProgramMeta, StringSource, clif_val_ty, compile_fbip_unique_leaf_fn,
    compile_native_cfg_fn, compile_tree_fn, compile_user_fn, declare_runtime_funcs, eval_consts,
    is_leaf_fbip_candidate, static_string_data, target_type_name, use_fbip_cfg_path,
};
use crate::runtime::TrapTable;

/// Separates entry checks from a unique-owner FBIP leaf. The wrapper checks the original
/// preconditions before the leaf can overwrite the first argument.
fn contracted_fbip_body(f: &MirFn, mir: &MirProgram) -> Option<MirFn> {
    if f.contracts.is_empty()
        || f.contracts.iter().any(|c| c.kind != ContractKind::Requires)
        || f.cfg.rc_stats().reuse_sites != 1
    {
        return None;
    }
    let name = target_type_name(&f.sig.params.first()?.ty);
    let def = mir.structs.iter().find(|s| s.name == name)?;
    if def.fields.iter().any(|f| avocet_mir::needs_rc(&f.ty)) {
        return None;
    }
    let mut body = f.clone();
    body.contracts.clear();
    for block in &mut body.cfg.blocks {
        block.insts.retain(|inst| {
            !matches!(
                inst,
                MirInst::ContractCheck {
                    kind: avocet_mir::cfg::ContractCheckKind::Requires,
                    ..
                }
            )
        });
    }
    (use_fbip_cfg_path(&body) && is_leaf_fbip_candidate(&body)).then_some(body)
}

/// Options controlling native `.o` / `.obj` emission via `cranelift-object`.
#[derive(Clone, Debug)]
pub struct ObjectOptions {
    /// Object module name embedded in symbol metadata.
    pub module_name: String,
    /// Require a `fn main()` entry point and emit exported `avocet_user_main() -> i64`.
    pub require_main: bool,
    /// Also emit C-ABI `main() -> i32` calling `avocet_user_main()` (for direct `cc` linking).
    pub emit_c_main: bool,
    /// Optional explicit Cranelift target triple for cross-compilation (e.g.
    /// `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`, `riscv64gc-unknown-linux-gnu`,
    /// `x86_64-unknown-linux-gnu`). Uses the host ISA when `None`.
    pub target_triple: Option<String>,
}

impl Default for ObjectOptions {
    fn default() -> Self {
        Self {
            module_name: "avocet_aot".to_string(),
            require_main: true,
            emit_c_main: false,
            target_triple: None,
        }
    }
}

fn build_target_isa(
    target_triple: Option<&str>,
    flag_builder: settings::Builder,
) -> Result<std::sync::Arc<dyn cranelift_codegen::isa::TargetIsa>, String> {
    let flags = settings::Flags::new(flag_builder);
    match target_triple {
        Some(triple) => {
            let isa_builder = cranelift_codegen::isa::lookup_by_name(triple)
                .map_err(|e| format!("Cranelift target ISA '{triple}' unavailable: {e}"))?;
            isa_builder
                .finish(flags)
                .map_err(|e| format!("failed to configure target ISA '{triple}': {e}"))
        }
        None => {
            let isa_builder =
                cranelift_native::builder().map_err(|e| format!("host ISA unavailable: {e}"))?;
            isa_builder
                .finish(flags)
                .map_err(|e| format!("failed to build host ISA: {e}"))
        }
    }
}

/// Emitted native relocatable object file (`.o` / `.obj`) produced by `cranelift-object`.
#[derive(Clone, Debug)]
pub struct AotObjectArtifact {
    pub bytes: Vec<u8>,
    pub has_main: bool,
    pub compile_ms: f64,
    /// The module's functions that native bodies of dependent modules may call
    /// (see `ProgramMeta::native_exports`).
    pub native_exports: HashMap<String, NativeExport>,
}

type ImportedFnSigs = HashMap<(String, String), (Vec<(Ty, bool)>, Ty)>;

/// Compiles `raw_mir` into a native relocatable object file (`.o` on Unix, `.obj` on Windows).
pub(crate) fn compile_to_object(
    raw_mir: &MirProgram,
    opts: &ObjectOptions,
    fat: Option<&avocet_hal::FatBinary>,
) -> Result<AotObjectArtifact, String> {
    let start = Instant::now();
    let mir = crate::jit::prepare_program(raw_mir);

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
    flag_builder
        .set("preserve_frame_pointers", "false")
        .map_err(|e| format!("cranelift flag error: {e}"))?;

    let isa = build_target_isa(opts.target_triple.as_deref(), flag_builder)?;

    let obj_builder = ObjectBuilder::new(
        isa,
        opts.module_name.clone(),
        cranelift_module::default_libcall_names(),
    )
    .map_err(|e| format!("failed to create Cranelift ObjectBuilder: {e}"))?;

    let mut module = ObjectModule::new(obj_builder);
    let ptr_ty = module.target_config().pointer_type();
    let rt_funcs = declare_runtime_funcs(&mut module, true, fat.is_some())?;

    let const_values = eval_consts(&mir)?;

    // Pre-collect and emit every UTF-8 string literal into `.rodata` DataIds.
    let string_data_ids = emit_rodata_strings(&mut module, &mir, &mir.structs, &const_values)?;

    // Build struct & enum lookup tables.
    let mut struct_by_name = HashMap::new();
    for (i, s) in mir.structs.iter().enumerate() {
        struct_by_name.insert(s.name.clone(), i);
    }
    let mut enum_by_name = HashMap::new();
    for (i, e) in mir.enums.iter().enumerate() {
        enum_by_name.insert(e.name.clone(), i);
    }

    // Declare all concrete (non-generic) user functions (plus zero-frame `$unique` leaf
    // specializations for pure FBIP updaters called with statically proven unique owners).
    let mut fn_ids: Vec<Option<FuncId>> = Vec::with_capacity(mir.functions.len());
    let mut unique_fbip_fns: HashMap<usize, FuncId> = HashMap::new();
    let mut contracted_fbip = HashMap::new();
    let mut main_fn_entry: Option<(FuncId, &MirFn)> = None;
    for (f_idx, f) in mir.functions.iter().enumerate() {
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
        let contracted_body = contracted_fbip_body(f, &mir);
        if f.sig.name != "main"
            && (contracted_body.is_some() || use_fbip_cfg_path(f) && is_leaf_fbip_candidate(f))
        {
            let uniq_sym = format!("avocet_fn_{}_{}_unique", f.sig.id.0, f.sig.name);
            let uniq_id = module
                .declare_function(&uniq_sym, Linkage::Local, &sig)
                .map_err(|e| {
                    format!("failed to declare AOT unique FBIP fn '{}': {e}", f.sig.name)
                })?;
            unique_fbip_fns.insert(f_idx, uniq_id);
            if let Some(body) = contracted_body {
                let body_id = module
                    .declare_anonymous_function(&sig)
                    .map_err(|e| e.to_string())?;
                contracted_fbip.insert(f_idx, (body_id, body));
            }
        }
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

    let mut meta = ProgramMeta {
        gpu_sites: gpu_sites(fat, None),
        structs: &mir.structs,
        struct_by_name,
        enums: &mir.enums,
        enum_by_name,
        methods,
        imported_fns: HashMap::new(),
        fn_ids,
        unique_fbip_fns: unique_fbip_fns.clone(),
        foreign_fns: crate::jit::declare_foreign_fns(&mut module, &mir, ptr_ty)?,
        owned_cfg_fns: HashSet::new(),
        cfg_callees: HashMap::new(),
        owned_params: Vec::new(),
        owned_method_params: HashMap::new(),
        imported_native: HashMap::new(),
        owned_imports: &mir.owned_imports,
    };
    meta.select_owned_cfg(&mir.functions, &mir.impls);

    let mut traps = TrapTable::default();
    let mut builder_ctx = FunctionBuilderContext::new();
    let mut ctx = module.make_context();

    // Compile all concrete user functions (using native FBIP CFG codegen when reuse_sites > 0).
    for (idx, f) in mir.functions.iter().enumerate() {
        let Some(func_id) = meta.fn_ids[idx] else {
            continue;
        };
        if let Some(&uniq_id) = unique_fbip_fns.get(&idx) {
            let (leaf_id, leaf) = contracted_fbip
                .get(&idx)
                .map_or((uniq_id, f), |(id, body)| (*id, body));
            compile_fbip_unique_leaf_fn(
                &mut module,
                &mut ctx,
                &mut builder_ctx,
                leaf_id,
                leaf,
                &meta,
                &string_data_ids,
                ptr_ty,
            )?;
            if leaf_id != uniq_id {
                compile_tree_fn(
                    &mut module,
                    &mut ctx,
                    &mut builder_ctx,
                    uniq_id,
                    f,
                    &meta,
                    &rt_funcs,
                    &const_values,
                    &mut traps,
                    StringSource::Aot(&string_data_ids),
                    ptr_ty,
                    Some(leaf_id),
                )?;
            }
        }
        if use_fbip_cfg_path(f) {
            compile_native_cfg_fn(
                &mut module,
                &mut ctx,
                &mut builder_ctx,
                func_id,
                f,
                &meta,
                &rt_funcs,
                &mut traps,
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
    let hal_data = emit_hal_sections(&mut module, fat)?;
    let has_main = main_fn_entry.is_some();
    if let Some((main_fid, main_fn)) = main_fn_entry {
        let user_main_id = emit_user_main_wrapper(
            &mut module,
            &mut ctx,
            &mut builder_ctx,
            main_fid,
            &main_fn.sig.return_type,
            hal_data,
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
        native_exports: HashMap::new(),
    })
}

fn safe_symbol_segment(name: &str) -> String {
    name.replace(['.', '-'], "_")
}

fn module_symbol_segment(name: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(name.len() * 2);
    for byte in name.bytes() {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

/// Compiles one module of a multi-package/multi-module project into a native `.o`/`.obj` file.
///
/// Exports every concrete function under `avocet_mod_<mod>_fn_<name>`, imports cross-module
/// calls (`MirCallee::ImportedFunction`) under the matching symbol convention, and emits
/// `avocet_user_main` (plus optional C `main`) only when `is_entry` is `true`.
/// `imported_native` holds the native exports of the modules compiled before this one.
/// `project` lists every module of the program, this one included: their records, constants
/// and impl methods are reachable under qualified names (`module.Type`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_module_object(
    module_name: &str,
    raw_mir: &MirProgram,
    project: &[(String, &MirProgram)],
    is_entry: bool,
    opts: &ObjectOptions,
    fat: Option<&avocet_hal::FatBinary>,
    imported_native: &HashMap<String, NativeExport>,
) -> Result<AotObjectArtifact, String> {
    let start = Instant::now();
    let raw_project: Vec<(&str, &MirProgram)> =
        project.iter().map(|(n, m)| (n.as_str(), *m)).collect();
    let mut mir = crate::jit::prepare_program(raw_mir);
    crate::jit::inline_imported_consts(&mut mir, module_name, &raw_project);
    let own = raw_project
        .iter()
        .position(|(n, _)| *n == module_name)
        .ok_or_else(|| format!("module '{module_name}' is not part of its project"))?;
    // This module's prepared program in place of its raw one.
    let view: Vec<(&str, &MirProgram)> = raw_project
        .iter()
        .enumerate()
        .map(|(i, &(n, m))| (n, if i == own { &mir } else { m }))
        .collect();
    let (project_structs, project_enums) = crate::jit::jit_project::project_types(own, &view);
    let foreign = crate::jit::jit_project::foreign_methods(own, &raw_project);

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
    flag_builder
        .set("preserve_frame_pointers", "false")
        .map_err(|e| format!("cranelift flag error: {e}"))?;

    let isa = build_target_isa(opts.target_triple.as_deref(), flag_builder)?;

    let safe_mod = module_symbol_segment(module_name);
    let obj_builder = ObjectBuilder::new(
        isa,
        format!("{}_{safe_mod}", opts.module_name),
        cranelift_module::default_libcall_names(),
    )
    .map_err(|e| format!("failed to create Cranelift ObjectBuilder: {e}"))?;

    let mut module = ObjectModule::new(obj_builder);
    let ptr_ty = module.target_config().pointer_type();
    let rt_funcs = declare_runtime_funcs(&mut module, true, fat.is_some())?;
    let const_values = crate::jit::jit_project::project_consts(own, &view)?;
    let string_data_ids = emit_rodata_strings(&mut module, &mir, &project_structs, &const_values)?;

    let struct_by_name = crate::jit::index_by_name(project_structs.iter().map(|s| s.name.as_str()));
    let enum_by_name = crate::jit::index_by_name(project_enums.iter().map(|e| e.name.as_str()));

    // Export all concrete functions so sibling/dependent modules can link against them.
    let mut fn_ids: Vec<Option<FuncId>> = Vec::with_capacity(mir.functions.len());
    let mut main_fn_entry: Option<(FuncId, &MirFn)> = None;
    let mut self_exported: HashMap<String, FuncId> = HashMap::new();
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
        let symbol = format!("avocet_mod_{safe_mod}_fn_{}", f.sig.name);
        let id = module
            .declare_function(&symbol, Linkage::Export, &sig)
            .map_err(|e| {
                format!(
                    "failed to declare AOT module fn '{module_name}.{}': {e}",
                    f.sig.name
                )
            })?;
        self_exported.insert(f.sig.name.clone(), id);
        if is_entry && f.sig.name == "main" {
            if !f.sig.params.is_empty() {
                return Err("'fn main()' must not take parameters in AOT build".to_string());
            }
            main_fn_entry = Some((id, f));
        }
        fn_ids.push(Some(id));
    }

    if is_entry && opts.require_main && main_fn_entry.is_none() {
        return Err(format!(
            "cannot build executable for package '{module_name}': no 'fn main()' entry point found"
        ));
    }

    // Declare all concrete impl methods locally with module-scoped symbols.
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
                "avocet_mod_{safe_mod}_impl_{imp_idx}_{m_idx}_{}_{}",
                safe_symbol_segment(&tname),
                m.sig.name
            );
            // Exported: modules that use this module's types call its methods.
            let id = module
                .declare_function(&symbol, Linkage::Export, &sig)
                .map_err(|e| {
                    format!(
                        "failed to declare AOT method '{module_name}::{tname}.{}': {e}",
                        m.sig.name
                    )
                })?;
            let is_mut_self = m.sig.params.first().is_some_and(|p| p.is_self && p.is_mut);
            methods.insert(
                (tname.clone(), m.sig.name.clone()),
                (id, m.sig.return_type.clone(), is_mut_self),
            );
            method_entries.push((id, m));
        }
    }

    // Collect and import all cross-module calls across all functions and impl methods.
    let mut imported_sigs: ImportedFnSigs = HashMap::new();
    for f in &mir.functions {
        if f.sig.generic_params.is_empty() {
            collect_imported_calls_in_block(&f.body, &mut imported_sigs);
        }
    }
    for (_, m) in &method_entries {
        collect_imported_calls_in_block(&m.body, &mut imported_sigs);
    }

    let mut imported_fns: HashMap<(String, String), FuncId> = HashMap::new();
    for ((dep_mod, dep_fn), (params, ret_ty)) in imported_sigs {
        if dep_mod == module_name
            && let Some(&fid) = self_exported.get(&dep_fn)
        {
            imported_fns.insert((dep_mod, dep_fn), fid);
            continue;
        }
        let mut sig = module.make_signature();
        for (pty, is_mut) in params {
            let ct = if is_mut { ptr_ty } else { clif_val_ty(&pty) };
            sig.params.push(AbiParam::new(ct));
        }
        sig.returns.push(AbiParam::new(clif_val_ty(&ret_ty)));
        let sym = format!("avocet_mod_{}_fn_{dep_fn}", module_symbol_segment(&dep_mod));
        let fid = module
            .declare_function(&sym, Linkage::Import, &sig)
            .map_err(|e| format!("failed to import cross-module fn '{dep_mod}.{dep_fn}': {e}"))?;
        imported_fns.insert((dep_mod, dep_fn), fid);
    }

    // Methods of other modules' types, under the symbols their modules export.
    let mut owned_method_params = HashMap::new();
    let mut foreign_ids = HashMap::new();
    for f in &foreign {
        let mut sig = module.make_signature();
        for p in &f.method.sig.params {
            let param_ty = if p.is_mut { ptr_ty } else { clif_val_ty(&p.ty) };
            sig.params.push(AbiParam::new(param_ty));
        }
        sig.returns
            .push(AbiParam::new(clif_val_ty(&f.method.sig.return_type)));
        let symbol = format!(
            "avocet_mod_{}_impl_{}_{}_{}_{}",
            module_symbol_segment(raw_project[f.module].0),
            f.imp_idx,
            f.meth_idx,
            safe_symbol_segment(&f.own_type_name),
            f.method.sig.name
        );
        let id = module
            .declare_function(&symbol, Linkage::Import, &sig)
            .map_err(|e| format!("failed to import method '{}::{}': {e}", f.key.0, f.key.1))?;
        foreign_ids.insert((f.module, f.imp_idx, f.meth_idx), id);
    }
    crate::jit::jit_project::add_foreign_methods(
        &foreign,
        |f| foreign_ids.get(&(f.module, f.imp_idx, f.meth_idx)).copied(),
        &mut methods,
        &mut owned_method_params,
    );

    let mut meta = ProgramMeta {
        gpu_sites: gpu_sites(fat, Some(module_name)),
        structs: &project_structs,
        struct_by_name,
        enums: &project_enums,
        enum_by_name,
        methods,
        imported_fns,
        fn_ids,
        unique_fbip_fns: HashMap::new(),
        foreign_fns: crate::jit::declare_foreign_fns(&mut module, &mir, ptr_ty)?,
        owned_cfg_fns: HashSet::new(),
        cfg_callees: HashMap::new(),
        owned_params: Vec::new(),
        owned_method_params,
        imported_native: imported_native.clone(),
        owned_imports: &mir.owned_imports,
    };
    meta.select_owned_cfg(&mir.functions, &mir.impls);
    let native_exports = meta.native_exports(module_name, &mir);

    let mut traps = TrapTable::default();
    let mut builder_ctx = FunctionBuilderContext::new();
    let mut ctx = module.make_context();

    for (idx, f) in mir.functions.iter().enumerate() {
        let Some(func_id) = meta.fn_ids[idx] else {
            continue;
        };
        let mut fn_imports = HashMap::new();
        collect_imported_calls_in_block(&f.body, &mut fn_imports);
        // An FBIP body calls only imports that follow the native calling convention.
        let imports_native = fn_imports
            .keys()
            .all(|(m, n)| meta.can_call_native_import(&format!("{m}.{n}")));
        if use_fbip_cfg_path(f) && imports_native {
            compile_native_cfg_fn(
                &mut module,
                &mut ctx,
                &mut builder_ctx,
                func_id,
                f,
                &meta,
                &rt_funcs,
                &mut traps,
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

    let hal_data = emit_hal_sections(&mut module, if is_entry { fat } else { None })?;
    let has_main = main_fn_entry.is_some();
    if let Some((main_fid, main_fn)) = main_fn_entry {
        let user_main_id = emit_user_main_wrapper(
            &mut module,
            &mut ctx,
            &mut builder_ctx,
            main_fid,
            &main_fn.sig.return_type,
            hal_data,
        )?;
        if opts.emit_c_main {
            emit_c_main_wrapper(&mut module, &mut ctx, &mut builder_ctx, user_main_id)?;
        }
    }

    let product = module.finish();
    let bytes = product
        .emit()
        .map_err(|e| format!("failed to emit native object for '{module_name}': {e}"))?;

    let compile_ms = start.elapsed().as_secs_f64() * 1000.0;
    Ok(AotObjectArtifact {
        bytes,
        has_main,
        compile_ms,
        native_exports,
    })
}

/// Compiles a **single** concrete function or `impl` method from `raw_mir` into a standalone
/// relocatable native `.o`/`.obj` unit (declaring sibling module functions as `Linkage::Import`).
///
/// Used by [`crate::IncrementalProject`] for function-level selective recompilation so editing
/// one function body in a 10,000-line project recompiles only that single function.
pub(crate) fn compile_single_unit_object(
    raw_mir: &MirProgram,
    module_name: &str,
    loc: avocet_mir::FnMirLoc,
) -> Result<Vec<u8>, String> {
    let mir = crate::jit::prepare_program(raw_mir);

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
    flag_builder
        .set("preserve_frame_pointers", "false")
        .map_err(|e| format!("cranelift flag error: {e}"))?;

    let isa_builder =
        cranelift_native::builder().map_err(|e| format!("host ISA unavailable: {e}"))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| format!("failed to build host ISA: {e}"))?;

    let unit_name = match loc {
        avocet_mir::FnMirLoc::Function(idx) => {
            let fname = mir
                .functions
                .get(idx)
                .map_or("unknown", |f| f.sig.name.as_str());
            format!("{module_name}__{fname}")
        }
        avocet_mir::FnMirLoc::ImplMethod {
            impl_idx,
            method_idx,
        } => format!("{module_name}__impl_{impl_idx}_{method_idx}"),
    };

    let obj_builder = ObjectBuilder::new(isa, unit_name, cranelift_module::default_libcall_names())
        .map_err(|e| format!("failed to create Cranelift ObjectBuilder: {e}"))?;

    let mut module = ObjectModule::new(obj_builder);
    let ptr_ty = module.target_config().pointer_type();
    let rt_funcs = declare_runtime_funcs(&mut module, true, false)?;
    let const_values = eval_consts(&mir)?;

    // Collect strings ONLY for the single target function/method + consts/struct defaults.
    let target_fn: &MirFn = match loc {
        avocet_mir::FnMirLoc::Function(idx) => mir
            .functions
            .get(idx)
            .ok_or_else(|| format!("function index {idx} out of bounds"))?,
        avocet_mir::FnMirLoc::ImplMethod {
            impl_idx,
            method_idx,
        } => mir
            .impls
            .get(impl_idx)
            .and_then(|imp| imp.methods.get(method_idx))
            .ok_or_else(|| format!("impl method ({impl_idx}, {method_idx}) out of bounds"))?,
    };
    let string_data_ids = emit_rodata_strings_for_fn(&mut module, target_fn, &mir, &const_values)?;

    let mut struct_by_name = HashMap::new();
    for (i, s) in mir.structs.iter().enumerate() {
        struct_by_name.insert(s.name.clone(), i);
    }
    let mut enum_by_name = HashMap::new();
    for (i, e) in mir.enums.iter().enumerate() {
        enum_by_name.insert(e.name.clone(), i);
    }

    let safe_mod = module_symbol_segment(module_name);
    let mut fn_ids: Vec<Option<FuncId>> = Vec::with_capacity(mir.functions.len());
    let mut target_func_id: Option<FuncId> = None;
    for (idx, f) in mir.functions.iter().enumerate() {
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
        let is_target = matches!(loc, avocet_mir::FnMirLoc::Function(i) if i == idx);
        let linkage = if is_target {
            Linkage::Export
        } else {
            Linkage::Import
        };
        let symbol = format!("avocet_mod_{safe_mod}_fn_{}", f.sig.name);
        let id = module
            .declare_function(&symbol, linkage, &sig)
            .map_err(|e| format!("failed to declare incremental fn '{}': {e}", f.sig.name))?;
        if is_target {
            target_func_id = Some(id);
        }
        fn_ids.push(Some(id));
    }

    let mut methods: HashMap<(String, String), (FuncId, Ty, bool)> = HashMap::new();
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
            let is_target = matches!(
                loc,
                avocet_mir::FnMirLoc::ImplMethod {
                    impl_idx: i,
                    method_idx: j
                } if i == imp_idx && j == m_idx
            );
            let linkage = if is_target {
                Linkage::Export
            } else {
                Linkage::Import
            };
            let symbol = format!(
                "avocet_{safe_mod}_impl_{imp_idx}_{m_idx}_{}_{}",
                tname.replace('.', "_"),
                m.sig.name
            );
            let id = module
                .declare_function(&symbol, linkage, &sig)
                .map_err(|e| {
                    format!(
                        "failed to declare incremental method '{tname}.{}': {e}",
                        m.sig.name
                    )
                })?;
            if is_target {
                target_func_id = Some(id);
            }
            let is_mut_self = m.sig.params.first().is_some_and(|p| p.is_self && p.is_mut);
            methods.insert(
                (tname.clone(), m.sig.name.clone()),
                (id, m.sig.return_type.clone(), is_mut_self),
            );
        }
    }

    let target_fid = target_func_id.ok_or_else(|| {
        "target function for incremental compilation was generic or missing".to_string()
    })?;

    let mut imported_sigs: ImportedFnSigs = HashMap::new();
    collect_imported_calls_in_block(&target_fn.body, &mut imported_sigs);
    let mut imported_fns: HashMap<(String, String), FuncId> = HashMap::new();
    for ((dep_mod, dep_fn), (params, ret_ty)) in imported_sigs {
        let mut sig = module.make_signature();
        for (pty, is_mut) in params {
            let ct = if is_mut { ptr_ty } else { clif_val_ty(&pty) };
            sig.params.push(AbiParam::new(ct));
        }
        sig.returns.push(AbiParam::new(clif_val_ty(&ret_ty)));
        let sym = format!("avocet_mod_{}_fn_{dep_fn}", module_symbol_segment(&dep_mod));
        let fid = module
            .declare_function(&sym, Linkage::Import, &sig)
            .map_err(|e| format!("failed to import cross-module fn '{dep_mod}.{dep_fn}': {e}"))?;
        imported_fns.insert((dep_mod, dep_fn), fid);
    }

    let mut meta = ProgramMeta {
        gpu_sites: HashMap::new(),
        structs: &mir.structs,
        struct_by_name,
        enums: &mir.enums,
        enum_by_name,
        methods,
        imported_fns,
        fn_ids,
        unique_fbip_fns: HashMap::new(),
        foreign_fns: crate::jit::declare_foreign_fns(&mut module, &mir, ptr_ty)?,
        owned_cfg_fns: HashSet::new(),
        cfg_callees: HashMap::new(),
        owned_params: Vec::new(),
        owned_method_params: HashMap::new(),
        imported_native: HashMap::new(),
        owned_imports: &mir.owned_imports,
    };
    meta.select_owned_cfg(&mir.functions, &mir.impls);

    let mut traps = TrapTable::default();
    let mut builder_ctx = FunctionBuilderContext::new();
    let mut ctx = module.make_context();

    if use_fbip_cfg_path(target_fn) {
        compile_native_cfg_fn(
            &mut module,
            &mut ctx,
            &mut builder_ctx,
            target_fid,
            target_fn,
            &meta,
            &rt_funcs,
            &mut traps,
            StringSource::Aot(&string_data_ids),
            ptr_ty,
        )?;
    } else {
        compile_user_fn(
            &mut module,
            &mut ctx,
            &mut builder_ctx,
            target_fid,
            target_fn,
            &meta,
            &rt_funcs,
            &const_values,
            &mut traps,
            StringSource::Aot(&string_data_ids),
            ptr_ty,
        )?;
    }

    let product = module.finish();
    product
        .emit()
        .map_err(|e| format!("failed to emit incremental function object: {e}"))
}

fn emit_rodata_strings_for_fn(
    module: &mut ObjectModule,
    target_fn: &MirFn,
    mir: &MirProgram,
    const_values: &HashMap<String, ConstVal>,
) -> Result<HashMap<String, DataId>, String> {
    let mut all_strings = BTreeSet::new();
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
    }
    collect_fn_strings(target_fn, &mut all_strings);
    collect_json_layouts(target_fn, &mir.structs, &mut all_strings)?;

    let mut out = HashMap::with_capacity(all_strings.len());
    for (idx, s) in all_strings.into_iter().enumerate() {
        let sym = format!("avocet_rostr_{idx}");
        let data_id = module
            .declare_data(&sym, Linkage::Local, false, false)
            .map_err(|e| format!("failed to declare rodata string '{sym}': {e}"))?;
        let mut desc = DataDescription::new();
        desc.set_align(8);
        desc.define(static_string_data(&s));
        module
            .define_data(data_id, &desc)
            .map_err(|e| format!("failed to define rodata string '{sym}': {e}"))?;
        out.insert(s, data_id);
    }
    Ok(out)
}

type HalSections = [Option<(DataId, usize)>; 4];

fn gpu_sites<'a>(
    fat: Option<&'a avocet_hal::FatBinary>,
    module: Option<&str>,
) -> HashMap<avocet_diag::ByteSpan, (usize, &'a [usize])> {
    fat.into_iter()
        .flat_map(|fat| fat.sites.iter().enumerate())
        .filter_map(|(id, site)| {
            (site.start < site.end && module.is_none_or(|name| name == site.module)).then_some((
                avocet_diag::ByteSpan::new(site.start, site.end),
                (id, site.captures.as_slice()),
            ))
        })
        .collect()
}

fn emit_hal_sections(
    module: &mut ObjectModule,
    fat: Option<&avocet_hal::FatBinary>,
) -> Result<Option<HalSections>, String> {
    let Some(fat) = fat else { return Ok(None) };
    let format = module.isa().triple().binary_format.to_string();
    let (segment, names) = match format.as_str() {
        "coff" => ("", avocet_hal::PE_SECTIONS),
        "macho" => ("__TEXT", avocet_hal::MACHO_SECTIONS),
        _ => ("", avocet_hal::ELF_SECTIONS),
    };
    let mut sections = [None; 4];
    for (index, (name, bytes)) in names.into_iter().zip(fat.sections()).enumerate() {
        if bytes.is_empty() {
            continue;
        }
        let id = module
            .declare_data(
                &format!("avocet_hal_section_{index}"),
                Linkage::Local,
                false,
                false,
            )
            .map_err(|err| format!("declare HAL section {name}: {err}"))?;
        let mut desc = DataDescription::new();
        desc.define(bytes.into());
        desc.set_align(4);
        desc.set_segment_section(segment, name);
        module
            .define_data(id, &desc)
            .map_err(|err| format!("define HAL section {name}: {err}"))?;
        sections[index] = Some((id, bytes.len()));
    }
    Ok(Some(sections))
}

fn emit_user_main_wrapper(
    module: &mut ObjectModule,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    user_main_fid: FuncId,
    ret_ty: &Ty,
    hal_data: Option<HalSections>,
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
        if let Some(sections) = hal_data {
            let ptr_ty = module.target_config().pointer_type();
            let mut init_sig = module.make_signature();
            init_sig.params.extend([AbiParam::new(ptr_ty); 8]);
            let init = module
                .declare_function("avocet_aot_hal_init", Linkage::Import, &init_sig)
                .map_err(|err| format!("declare HAL initialization: {err}"))?;
            let init = module.declare_func_in_func(init, builder.func);
            let mut args = Vec::with_capacity(8);
            for section in sections {
                let (ptr, size) = match section {
                    Some((id, size)) => {
                        let data = module.declare_data_in_func(id, builder.func);
                        (builder.ins().global_value(ptr_ty, data), size as i64)
                    }
                    None => (builder.ins().iconst(ptr_ty, 0), 0),
                };
                args.push(ptr);
                args.push(builder.ins().iconst(ptr_ty, size));
            }
            builder.ins().call(init, &args);
        }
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
    structs: &[avocet_hir::HirStruct],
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
    for s in structs {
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
        collect_json_layouts(f, structs, &mut all_strings)?;
    }
    for imp in &mir.impls {
        for m in &imp.methods {
            collect_fn_strings(m, &mut all_strings);
            collect_json_layouts(m, structs, &mut all_strings)?;
        }
    }

    let mut out = HashMap::with_capacity(all_strings.len());
    for (idx, s) in all_strings.into_iter().enumerate() {
        let sym = format!("avocet_rostr_{idx}");
        let data_id = module
            .declare_data(&sym, Linkage::Local, false, false)
            .map_err(|e| format!("failed to declare rodata string '{sym}': {e}"))?;
        let mut desc = DataDescription::new();
        desc.set_align(8);
        desc.define(static_string_data(&s));
        module
            .define_data(data_id, &desc)
            .map_err(|e| format!("failed to define rodata string '{sym}': {e}"))?;
        out.insert(s, data_id);
    }
    Ok(out)
}

fn collect_json_layouts(
    f: &MirFn,
    structs: &[avocet_hir::HirStruct],
    out: &mut BTreeSet<String>,
) -> Result<(), String> {
    if f.sig.generic_params.is_empty() {
        for inst in f.cfg.blocks.iter().flat_map(|block| &block.insts) {
            if let MirInst::Assign {
                rvalue: MirRvalue::Call { callee, .. },
                ..
            }
            | MirInst::Eval {
                rvalue: MirRvalue::Call { callee, .. },
                ..
            } = inst
                && let Some(schema) = crate::jit::jit_json::descriptor(callee, structs)?
            {
                out.insert(schema);
            }
        }
    }
    Ok(())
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
                // RFC-0004 §3: Python calls pass the module and attribute path as strings.
                MirCallee::ImportedFunction { module, name } => {
                    if let Some(py_module) = module.strip_prefix(avocet_ffi::PY_MODULE_PREFIX) {
                        out.insert(py_module.to_string());
                        out.insert(name.trim_start_matches('.').to_string());
                    } else if module == avocet_ffi::PY_BUILTIN_MODULE && name == "eval" {
                        out.insert("builtins".to_string());
                        out.insert("eval".to_string());
                    }
                }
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

fn collect_imported_calls_in_block(block: &MirBlock, out: &mut ImportedFnSigs) {
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let { value, .. } => collect_imported_calls_in_expr(value, out),
            MirStmt::Assign { target, value, .. } => {
                collect_imported_calls_in_expr(target, out);
                collect_imported_calls_in_expr(value, out);
            }
            MirStmt::Expr(e) => collect_imported_calls_in_expr(e, out),
            MirStmt::Defer { body, .. } => collect_imported_calls_in_expr(body, out),
            MirStmt::Return { value, .. } => {
                if let Some(v) = value {
                    collect_imported_calls_in_expr(v, out);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                collect_imported_calls_in_expr(condition, out);
                collect_imported_calls_in_block(body, out);
            }
            MirStmt::For { iterable, body, .. } => {
                collect_imported_calls_in_expr(iterable, out);
                collect_imported_calls_in_block(body, out);
            }
            MirStmt::Assert { condition, .. } => collect_imported_calls_in_expr(condition, out),
            MirStmt::Const(_) => {}
        }
    }
    if let Some(tail) = &block.tail_expr {
        collect_imported_calls_in_expr(tail, out);
    }
}

fn collect_imported_calls_in_expr(expr: &MirExpr, out: &mut ImportedFnSigs) {
    match &expr.kind {
        MirExprKind::Call { callee, args } => {
            if let MirCallee::ImportedFunction { module, name } = callee
                && kernel_arg_index(module, name).is_none()
                && !matches!(
                    module.as_str(),
                    "std.json" | "std.net" | "std.http" | "std.db" | "std.tensor"
                )
                && module != avocet_ffi::PY_BUILTIN_MODULE
                && !module.starts_with(avocet_ffi::PY_MODULE_PREFIX)
            {
                let params: Vec<(Ty, bool)> = args
                    .iter()
                    .map(|a| (a.expr.ty.clone(), a.pass_by_mut))
                    .collect();
                out.entry((module.clone(), name.clone()))
                    .or_insert_with(|| (params, expr.ty.clone()));
            }
            match callee {
                MirCallee::Method { receiver, .. } => {
                    collect_imported_calls_in_expr(receiver, out);
                }
                MirCallee::Dynamic(inner) => collect_imported_calls_in_expr(inner, out),
                _ => {}
            }
            for a in args {
                collect_imported_calls_in_expr(&a.expr, out);
            }
        }
        MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
            collect_imported_calls_in_expr(operand, out);
        }
        MirExprKind::Binary { left, right, .. } => {
            collect_imported_calls_in_expr(left, out);
            collect_imported_calls_in_expr(right, out);
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_imported_calls_in_expr(condition, out);
            collect_imported_calls_in_block(then_branch, out);
            if let Some(eb) = else_branch {
                collect_imported_calls_in_expr(eb, out);
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
            collect_imported_calls_in_block(b, out);
        }
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                collect_imported_calls_in_expr(&f.value, out);
            }
        }
        MirExprKind::Field { base, .. } => collect_imported_calls_in_expr(base, out),
        MirExprKind::ListLit(es) | MirExprKind::TupleLit(es) => {
            for e in es {
                collect_imported_calls_in_expr(e, out);
            }
        }
        MirExprKind::MapLit(entries) => {
            for e in entries {
                collect_imported_calls_in_expr(&e.key, out);
                collect_imported_calls_in_expr(&e.value, out);
            }
        }
        MirExprKind::Index { base, index } => {
            collect_imported_calls_in_expr(base, out);
            collect_imported_calls_in_expr(index, out);
        }
        MirExprKind::Match { scrutinee, arms } => {
            collect_imported_calls_in_expr(scrutinee, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_imported_calls_in_expr(g, out);
                }
                collect_imported_calls_in_expr(&arm.body, out);
            }
        }
        MirExprKind::StringInterp(parts) => {
            for p in parts {
                if let MirStringPart::Expr { expr, .. } = p {
                    collect_imported_calls_in_expr(expr, out);
                }
            }
        }
        MirExprKind::Lambda { body, .. } => collect_imported_calls_in_expr(body, out),
        _ => {}
    }
}
