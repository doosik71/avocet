use std::collections::{HashMap, HashSet};
use std::time::Instant;

use avocet_diag::{ByteSpan, SourceFile};
use avocet_hir::{
    EnumId, FnId, HirCallee, HirContract, HirEnum, HirEnumVariantKind, HirExpr, HirExprKind,
    HirPattern, HirPatternKind, HirStruct, LocalId, LocalInfo, StructId, Ty,
};
use avocet_mir::{
    MirBlock, MirCallArg, MirCallee, MirCfgBody, MirExpr, MirExprKind, MirFn, MirInst, MirMatchArm,
    MirOperand, MirPlace, MirProgram, MirRvalue, MirStmt, MirStringPart, MirTerminator, MirTest,
};
use avocet_parser::{AssignOp, BinaryOp, ContractKind, UnaryOp};
use avocet_rt::{
    avocet_alloc, avocet_alloc_at, avocet_drop, avocet_drop_reuse, avocet_dup, avocet_list_get,
    avocet_list_len, avocet_list_new, avocet_list_push, avocet_list_set, avocet_par_alloc_list,
    avocet_par_dot_f64, avocet_par_map_affine_f64, avocet_par_reduce_sum_f32,
    avocet_par_reduce_sum_f64, avocet_par_reduce_sum_i64, avocet_par_scale_add_f32,
    avocet_par_scale_add_f64, avocet_par_zip_binop_f64, avocet_promote_atomic, avocet_str_concat,
    avocet_str_contains, avocet_str_eq, avocet_str_from_bool, avocet_str_from_f64,
    avocet_str_from_i64, avocet_str_len, avocet_str_new, avocet_str_starts_with,
    avocet_tagged_alloc, avocet_tagged_field, avocet_tagged_new1, avocet_tagged_tag,
};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    AbiParam, Block, FuncRef, GlobalValue, InstBuilder, MemFlags, StackSlot, StackSlotData,
    StackSlotKind, Type, Value, types,
};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{DataId, FuncId, Linkage, Module};

#[path = "jit_core.rs"]
mod jit_core;
#[path = "jit_cow.rs"]
mod jit_cow;
#[path = "jit_ffi.rs"]
pub mod jit_ffi;
#[path = "jit_ownership.rs"]
mod jit_ownership;
#[path = "jit_project.rs"]
pub(crate) mod jit_project;
#[path = "jit_task.rs"]
mod jit_task;
#[path = "jit_values.rs"]
mod jit_values;

/// The program Cranelift compiles: generic instances are monomorphized, and CFG bindings of
/// every integer width are typed `i64`. Both translators compute integers of every width as
/// signed 64-bit words, so the native path can treat them as `i64`. A reference to a
/// constant whose value is an integer, `f64`, `bool` or string becomes that literal.
/// The constants of `mir` whose value is an integer, `f64`, `bool` or string, as literals.
pub(crate) fn const_literals(mir: &MirProgram) -> HashMap<String, avocet_mir::MirOperand> {
    eval_consts(mir)
        .map(|values| {
            mir.consts
                .iter()
                .filter_map(|c| {
                    let literal = match (values.get(&c.name)?, &c.ty) {
                        (ConstVal::Int(n), Ty::Bool) => avocet_mir::MirOperand::ConstBool(*n != 0),
                        (ConstVal::Int(n), ty) if ty.is_int() && *ty != Ty::U64 => {
                            avocet_mir::MirOperand::ConstInt(n.to_string())
                        }
                        (ConstVal::F64(f), Ty::F64) if f.is_finite() => {
                            avocet_mir::MirOperand::ConstFloat(format!("{f:?}"))
                        }
                        (ConstVal::Str(s), Ty::Str) => avocet_mir::MirOperand::ConstStr(s.clone()),
                        _ => return None,
                    };
                    Some((c.name.clone(), literal))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Replaces each reference in `mir` to a literal constant of another module of `project`
/// (`module.NAME`) with the literal, as `prepare_program` does for the module's own.
pub(crate) fn inline_imported_consts(
    mir: &mut MirProgram,
    own: &str,
    project: &[(&str, &MirProgram)],
) {
    let literals: HashMap<String, avocet_mir::MirOperand> = project
        .iter()
        .filter(|(module, _)| *module != own)
        .flat_map(|(module, other)| {
            const_literals(other)
                .into_iter()
                .map(move |(name, literal)| (format!("{module}.{name}"), literal))
        })
        .collect();
    if literals.is_empty() {
        return;
    }
    let bodies = mir
        .functions
        .iter_mut()
        .chain(mir.impls.iter_mut().flat_map(|i| i.methods.iter_mut()))
        .map(|f| &mut f.cfg)
        .chain(mir.tests.iter_mut().map(|t| &mut t.cfg));
    for cfg in bodies {
        jit_ownership::for_each_operand_mut(cfg, &mut |op| {
            if let avocet_mir::MirOperand::ConstRef(name) = op
                && let Some(literal) = literals.get(name.as_str())
            {
                *op = literal.clone();
            }
        });
    }
}

pub(crate) fn prepare_program(raw: &MirProgram) -> MirProgram {
    let mut mir = monomorphize_program(raw);
    jit_ownership::specialize_cfg_records(&mut mir);
    mir.structs.extend(
        mir.imported_structs
            .iter()
            .filter(|def| matches!(def.name.as_str(), "std.json.JsonError" | "std.io.IoError"))
            .cloned(),
    );
    let literals = const_literals(&mir);
    let structs = mir.structs.clone();
    let params: HashMap<String, Vec<Ty>> = mir
        .functions
        .iter()
        .map(|f| {
            (
                f.cfg.name.clone(),
                f.cfg.params.iter().map(|p| p.ty.clone()).collect(),
            )
        })
        .collect();
    let bodies = mir
        .functions
        .iter_mut()
        .chain(mir.impls.iter_mut().flat_map(|i| i.methods.iter_mut()))
        .map(|f| &mut f.cfg)
        .chain(mir.tests.iter_mut().map(|t| &mut t.cfg));
    for cfg in bodies {
        jit_py::preserve_buffer_element_kinds(cfg, &structs, &mir.imported_structs);
        jit_ownership::widen_int_types(cfg);
        jit_ownership::resolve_shadowed_receivers(cfg);
        jit_ownership::type_f32_literals(cfg, &structs, &params);
        jit_ownership::for_each_operand_mut(cfg, &mut |op| {
            if let avocet_mir::MirOperand::ConstRef(name) = op
                && let Some(literal) = literals.get(name.as_str())
            {
                *op = literal.clone();
            }
        });
    }
    mir
}
use jit_ownership::{compile_record_scanners, optional_inner, stack_object};
#[path = "jit_json.rs"]
pub(crate) mod jit_json;
#[path = "jit_py.rs"]
mod jit_py;
#[path = "jit_sys.rs"]
mod jit_sys;
pub(crate) use jit_ffi::{
    FfiLinkOptions, ForeignFnTable, declare_foreign_fns, load_foreign_symbols,
};

use crate::TestOutcome;
use crate::TestRunReport;
use crate::runtime::{
    TrapTable, avocet_rt_has_trap, avocet_rt_set_call_site, avocet_rt_trap, clear_trap_state,
    take_trap,
};
use avocet_mir::monomorphize_program;

pub(crate) struct RtFuncs {
    set_call_site: FuncId,
    trap: FuncId,
    has_trap: FuncId,
    print_str: Option<FuncId>,
    print_i64: Option<FuncId>,
    print_f64: Option<FuncId>,
    print_bool: Option<FuncId>,
    alloc: FuncId,
    dup: FuncId,
    drop: FuncId,
    str_drop: FuncId,
    list_drop: FuncId,
    list_drop_str: FuncId,
    list_drop_lists: FuncId,
    list_drop_boxed: FuncId,
    list_dup_elems: FuncId,
    list_replace: FuncId,
    drop_deferred: FuncId,
    enqueue_deferred_child: FuncId,
    drop_reuse: FuncId,
    alloc_at: FuncId,
    promote_atomic: FuncId,
    str_new: FuncId,
    str_len: FuncId,
    str_eq: FuncId,
    str_concat: FuncId,
    str_from_i64: FuncId,
    str_from_f64: FuncId,
    str_from_bool: FuncId,
    str_contains: FuncId,
    str_starts_with: FuncId,
    list_new: FuncId,
    list_push: FuncId,
    list_len: FuncId,
    list_get: FuncId,
    list_set: FuncId,
    tagged_alloc: FuncId,
    tagged_new1: FuncId,
    tagged_tag: FuncId,
    tagged_field: FuncId,
    par_alloc_list: FuncId,
    gpu_dispatch: Option<FuncId>,
    gpu_scale_add_f64: Option<FuncId>,
    gpu_scale_add_f32: Option<FuncId>,
    gpu_map_affine_f64: Option<FuncId>,
    par_scale_add_f64: FuncId,
    par_scale_add_f32: FuncId,
    par_map_affine_f64: FuncId,
    par_zip_binop_f64: FuncId,
    par_reduce_sum_f64: FuncId,
    par_reduce_sum_f32: FuncId,
    par_reduce_sum_i64: FuncId,
    par_dot_f64: FuncId,
    // RFC-0004 C FFI runtime (Week 42)
    str_from_c: FuncId,
    c_strlen: FuncId,
    // RFC-0004 §3 Python FFI (Week 43).
    py_arg: FuncId,
    py_call: FuncId,
    py_getattr: FuncId,
    py_convert: FuncId,
    py_len: FuncId,
    py_as_buffer: FuncId,
    py_as_writable_buffer: FuncId,
    py_to_dlpack: FuncId,
    py_from_dlpack: FuncId,
    py_dlpack_to_list: FuncId,
    py_available: FuncId,
    py_free_threaded: FuncId,
    py_version: FuncId,
    py_err_message: FuncId,
    py_err_type: FuncId,
    pin_enter: FuncId,
    pin_exit: FuncId,
    /// `std.core` / `std.collections` entry points, indexed like `avocet_rt::CORE_FNS`.
    core: Vec<FuncId>,
}

#[derive(Copy, Clone)]
#[allow(dead_code)]
struct LocalRtRefs {
    set_cs: FuncRef,
    trap: FuncRef,
    has_trap: FuncRef,
    print_str: Option<FuncRef>,
    print_i64: Option<FuncRef>,
    print_f64: Option<FuncRef>,
    print_bool: Option<FuncRef>,
    alloc: FuncRef,
    dup: FuncRef,
    drop: FuncRef,
    str_drop: FuncRef,
    list_drop: FuncRef,
    list_drop_str: FuncRef,
    list_drop_lists: FuncRef,
    list_drop_boxed: FuncRef,
    list_dup_elems: FuncRef,
    list_replace: FuncRef,
    drop_deferred: FuncRef,
    drop_reuse: FuncRef,
    alloc_at: FuncRef,
    promote_atomic: FuncRef,
    str_new: FuncRef,
    str_len: FuncRef,
    str_eq: FuncRef,
    str_concat: FuncRef,
    str_from_i64: FuncRef,
    str_from_f64: FuncRef,
    str_from_bool: FuncRef,
    str_contains: FuncRef,
    str_starts_with: FuncRef,
    list_new: FuncRef,
    list_push: FuncRef,
    list_len: FuncRef,
    list_get: FuncRef,
    list_set: FuncRef,
    tagged_alloc: FuncRef,
    tagged_new1: FuncRef,
    tagged_tag: FuncRef,
    tagged_field: FuncRef,
    par_alloc_list: FuncRef,
    gpu_dispatch: Option<FuncRef>,
    gpu_scale_add_f64: Option<FuncRef>,
    gpu_scale_add_f32: Option<FuncRef>,
    gpu_map_affine_f64: Option<FuncRef>,
    par_scale_add_f64: FuncRef,
    par_scale_add_f32: FuncRef,
    par_map_affine_f64: FuncRef,
    par_zip_binop_f64: FuncRef,
    par_reduce_sum_f64: FuncRef,
    par_reduce_sum_f32: FuncRef,
    par_reduce_sum_i64: FuncRef,
    par_dot_f64: FuncRef,
    str_from_c: FuncRef,
    c_strlen: FuncRef,
    py_arg: FuncRef,
    py_call: FuncRef,
    py_getattr: FuncRef,
    py_convert: FuncRef,
    py_len: FuncRef,
    py_as_buffer: FuncRef,
    py_as_writable_buffer: FuncRef,
    py_to_dlpack: FuncRef,
    py_from_dlpack: FuncRef,
    py_dlpack_to_list: FuncRef,
    py_available: FuncRef,
    py_free_threaded: FuncRef,
    py_version: FuncRef,
    py_err_message: FuncRef,
    py_err_type: FuncRef,
    pin_enter: FuncRef,
    pin_exit: FuncRef,
}

impl RtFuncs {
    fn import_core<M: Module>(
        &self,
        module: &mut M,
        func: &mut cranelift_codegen::ir::Function,
    ) -> Vec<FuncRef> {
        self.core
            .iter()
            .map(|id| module.declare_func_in_func(*id, func))
            .collect()
    }

    fn import_into<M: Module>(
        &self,
        module: &mut M,
        func: &mut cranelift_codegen::ir::Function,
    ) -> LocalRtRefs {
        LocalRtRefs {
            set_cs: module.declare_func_in_func(self.set_call_site, func),
            trap: module.declare_func_in_func(self.trap, func),
            has_trap: module.declare_func_in_func(self.has_trap, func),
            print_str: self
                .print_str
                .map(|id| module.declare_func_in_func(id, func)),
            print_i64: self
                .print_i64
                .map(|id| module.declare_func_in_func(id, func)),
            print_f64: self
                .print_f64
                .map(|id| module.declare_func_in_func(id, func)),
            print_bool: self
                .print_bool
                .map(|id| module.declare_func_in_func(id, func)),
            alloc: module.declare_func_in_func(self.alloc, func),
            dup: module.declare_func_in_func(self.dup, func),
            drop: module.declare_func_in_func(self.drop, func),
            str_drop: module.declare_func_in_func(self.str_drop, func),
            list_drop: module.declare_func_in_func(self.list_drop, func),
            list_drop_str: module.declare_func_in_func(self.list_drop_str, func),
            list_drop_lists: module.declare_func_in_func(self.list_drop_lists, func),
            list_drop_boxed: module.declare_func_in_func(self.list_drop_boxed, func),
            list_dup_elems: module.declare_func_in_func(self.list_dup_elems, func),
            list_replace: module.declare_func_in_func(self.list_replace, func),
            drop_deferred: module.declare_func_in_func(self.drop_deferred, func),
            drop_reuse: module.declare_func_in_func(self.drop_reuse, func),
            alloc_at: module.declare_func_in_func(self.alloc_at, func),
            promote_atomic: module.declare_func_in_func(self.promote_atomic, func),
            str_new: module.declare_func_in_func(self.str_new, func),
            str_len: module.declare_func_in_func(self.str_len, func),
            str_eq: module.declare_func_in_func(self.str_eq, func),
            str_concat: module.declare_func_in_func(self.str_concat, func),
            str_from_i64: module.declare_func_in_func(self.str_from_i64, func),
            str_from_f64: module.declare_func_in_func(self.str_from_f64, func),
            str_from_bool: module.declare_func_in_func(self.str_from_bool, func),
            str_contains: module.declare_func_in_func(self.str_contains, func),
            str_starts_with: module.declare_func_in_func(self.str_starts_with, func),
            list_new: module.declare_func_in_func(self.list_new, func),
            list_push: module.declare_func_in_func(self.list_push, func),
            list_len: module.declare_func_in_func(self.list_len, func),
            list_get: module.declare_func_in_func(self.list_get, func),
            list_set: module.declare_func_in_func(self.list_set, func),
            tagged_alloc: module.declare_func_in_func(self.tagged_alloc, func),
            tagged_new1: module.declare_func_in_func(self.tagged_new1, func),
            tagged_tag: module.declare_func_in_func(self.tagged_tag, func),
            tagged_field: module.declare_func_in_func(self.tagged_field, func),
            par_alloc_list: module.declare_func_in_func(self.par_alloc_list, func),
            gpu_dispatch: self
                .gpu_dispatch
                .map(|id| module.declare_func_in_func(id, func)),
            gpu_scale_add_f64: self
                .gpu_scale_add_f64
                .map(|id| module.declare_func_in_func(id, func)),
            gpu_scale_add_f32: self
                .gpu_scale_add_f32
                .map(|id| module.declare_func_in_func(id, func)),
            gpu_map_affine_f64: self
                .gpu_map_affine_f64
                .map(|id| module.declare_func_in_func(id, func)),
            par_scale_add_f64: module.declare_func_in_func(self.par_scale_add_f64, func),
            par_scale_add_f32: module.declare_func_in_func(self.par_scale_add_f32, func),
            par_map_affine_f64: module.declare_func_in_func(self.par_map_affine_f64, func),
            par_zip_binop_f64: module.declare_func_in_func(self.par_zip_binop_f64, func),
            par_reduce_sum_f64: module.declare_func_in_func(self.par_reduce_sum_f64, func),
            par_reduce_sum_f32: module.declare_func_in_func(self.par_reduce_sum_f32, func),
            par_reduce_sum_i64: module.declare_func_in_func(self.par_reduce_sum_i64, func),
            par_dot_f64: module.declare_func_in_func(self.par_dot_f64, func),
            str_from_c: module.declare_func_in_func(self.str_from_c, func),
            c_strlen: module.declare_func_in_func(self.c_strlen, func),
            py_arg: module.declare_func_in_func(self.py_arg, func),
            py_call: module.declare_func_in_func(self.py_call, func),
            py_getattr: module.declare_func_in_func(self.py_getattr, func),
            py_convert: module.declare_func_in_func(self.py_convert, func),
            py_len: module.declare_func_in_func(self.py_len, func),
            py_as_buffer: module.declare_func_in_func(self.py_as_buffer, func),
            py_as_writable_buffer: module.declare_func_in_func(self.py_as_writable_buffer, func),
            py_to_dlpack: module.declare_func_in_func(self.py_to_dlpack, func),
            py_from_dlpack: module.declare_func_in_func(self.py_from_dlpack, func),
            py_dlpack_to_list: module.declare_func_in_func(self.py_dlpack_to_list, func),
            py_available: module.declare_func_in_func(self.py_available, func),
            py_free_threaded: module.declare_func_in_func(self.py_free_threaded, func),
            py_version: module.declare_func_in_func(self.py_version, func),
            py_err_message: module.declare_func_in_func(self.py_err_message, func),
            py_err_type: module.declare_func_in_func(self.py_err_type, func),
            pin_enter: module.declare_func_in_func(self.pin_enter, func),
            pin_exit: module.declare_func_in_func(self.pin_exit, func),
        }
    }
}

/// Stable backing buffer for UTF-8 string literals embedded in JIT-compiled code.
#[derive(Default)]
pub(crate) struct StringPool {
    buffers: Vec<Box<[u64]>>,
}

impl StringPool {
    fn intern(&mut self, s: &str) -> *const u64 {
        let boxed: Box<[u64]> = static_string_data(s)
            .chunks_exact(8)
            .map(|word| u64::from_le_bytes(word.try_into().unwrap()))
            .collect();
        let ptr = boxed.as_ptr();
        self.buffers.push(boxed);
        ptr
    }
}

/// String literal storage shared by JIT and AOT: static header, byte length, and UTF-8 with a NUL.
pub(crate) fn static_string_data(s: &str) -> Box<[u8]> {
    let header = avocet_rt::ObjHeader::new_static_const().load_raw();
    let mut bytes = Vec::with_capacity((17 + s.len()).next_multiple_of(8));
    bytes.extend_from_slice(&header.to_le_bytes());
    bytes.extend_from_slice(&(s.len() as u64).to_le_bytes());
    bytes.extend_from_slice(s.as_bytes());
    bytes.resize((bytes.len() + 1).next_multiple_of(8), 0);
    bytes.into_boxed_slice()
}

/// Strategy for emitting UTF-8 string literal pointers in JIT (host heap pool) vs AOT (`.rodata` `DataId`).
pub(crate) enum StringSource<'b> {
    Jit(&'b mut StringPool),
    Aot(&'b HashMap<String, DataId>),
}

enum LocalStringSource<'b> {
    Jit(&'b mut StringPool),
    Aot(HashMap<String, GlobalValue>),
}

impl<'b> StringSource<'b> {
    fn reborrow(&mut self) -> StringSource<'_> {
        match self {
            StringSource::Jit(pool) => StringSource::Jit(pool),
            StringSource::Aot(ids) => StringSource::Aot(ids),
        }
    }

    fn bind_in_func<M: Module>(
        self,
        module: &mut M,
        func: &mut cranelift_codegen::ir::Function,
    ) -> LocalStringSource<'b> {
        match self {
            StringSource::Jit(pool) => LocalStringSource::Jit(pool),
            StringSource::Aot(ids) => {
                let mut gvs = HashMap::with_capacity(ids.len());
                for (s, &data_id) in ids {
                    let gv = module.declare_data_in_func(data_id, func);
                    gvs.insert(s.clone(), gv);
                }
                LocalStringSource::Aot(gvs)
            }
        }
    }
}

impl LocalStringSource<'_> {
    fn emit_static_string(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        ptr_ty: Type,
        s: &str,
    ) -> Result<Value, String> {
        let base = match self {
            LocalStringSource::Jit(pool) => {
                let ptr = pool.intern(s);
                builder.ins().iconst(ptr_ty, ptr as i64)
            }
            LocalStringSource::Aot(gvs) => {
                let &gv = gvs
                    .get(s)
                    .ok_or_else(|| format!("missing AOT .rodata entry for string literal {s:?}"))?;
                builder.ins().symbol_value(ptr_ty, gv)
            }
        };
        Ok(builder.ins().iadd_imm(base, 8))
    }
}

#[derive(Copy, Clone)]
enum LocalStorage {
    /// SSA register-promoted local variable (zero stack loads/stores in tight loops).
    Reg(Variable, Type),
    /// Owned value stored in an 8-byte stack slot (only when address-taken for `mut` arg passing).
    Slot(StackSlot, Type),
    /// Mutable parameter passed by pointer; holds the pointer `Variable` and pointee Cranelift type.
    MutPtr(Variable, Type),
}

#[derive(Clone, Debug)]
pub(crate) enum ConstVal {
    Int(i64),
    F32(f32),
    F64(f64),
    Str(String),
}

#[derive(Clone, Debug)]
pub struct NativeExport {
    pub return_type: Ty,
    pub owned_params: Vec<bool>,
}

/// Metadata table for struct/enum layouts and compiled impl methods shared across the module.
pub(crate) struct ProgramMeta<'a> {
    pub(crate) gpu_sites: HashMap<ByteSpan, (usize, &'a [usize])>,
    pub(crate) structs: &'a [HirStruct],
    pub(crate) struct_by_name: HashMap<String, usize>,
    pub(crate) enums: &'a [HirEnum],
    pub(crate) enum_by_name: HashMap<String, usize>,
    /// `(type_name, method_name) -> (FuncId, return_ty, is_mut_self)`
    pub(crate) methods: HashMap<(String, String), (FuncId, Ty, bool)>,
    /// Cross-module imported functions: `(module_name, fn_name) -> FuncId`
    pub(crate) imported_fns: HashMap<(String, String), FuncId>,
    pub(crate) fn_ids: Vec<Option<FuncId>>,
    /// Zero-branch leaf `$unique` specializations for single-site FBIP updaters (`fn_idx -> FuncId`).
    pub(crate) unique_fbip_fns: HashMap<usize, FuncId>,
    /// C functions imported through `use c` (Week 42).
    pub(crate) foreign_fns: ForeignFnTable,
    /// Functions emitted from ownership-annotated CFG MIR (filled by [`Self::select_owned_cfg`]).
    pub(crate) owned_cfg_fns: HashSet<FuncId>,
    /// Functions a native CFG body may call: `name -> (FuncId, return type)`.
    pub(crate) cfg_callees: HashMap<String, (FuncId, Ty)>,
    /// Per function index: which parameters Perceus made `owned` heap parameters. The callee
    /// consumes such an argument, so a tree-MIR caller passes it a reference of its own.
    pub(crate) owned_params: Vec<Vec<bool>>,
    /// The same for impl methods, by `(type name, method name)`; the receiver comes first.
    pub(crate) owned_method_params: HashMap<(String, String), Vec<bool>>,
    /// Functions of modules compiled earlier that follow the native calling convention (see
    /// [`ProgramMeta::native_exports`]), by their call spelling `module.fn`, with their return
    /// types. Native bodies of this module may call them.
    pub(crate) imported_native: HashMap<String, NativeExport>,
    pub(crate) owned_imports: &'a std::collections::BTreeSet<String>,
}

impl<'a> ProgramMeta<'a> {
    pub(crate) fn can_call_native_import(&self, name: &str) -> bool {
        self.imported_native.get(name).is_some_and(|export| {
            !export.owned_params.contains(&true) || self.owned_imports.contains(name)
        })
    }

    /// Chooses which concrete functions and impl methods take the native ownership-lowering
    /// CFG path. Generic templates keep CFGs typed by their parameters; `lower_and_check`
    /// rebuilt each specialization's CFG with concrete types before Perceus, so instances are
    /// candidates. Overloaded names are left out because a callee name must pick one body.
    pub(crate) fn select_owned_cfg(&mut self, functions: &[MirFn], impls: &[avocet_mir::MirImpl]) {
        let owned_flags = |f: &MirFn| -> Vec<bool> {
            f.cfg
                .params
                .iter()
                .map(|p| {
                    p.ownership == avocet_mir::ParamOwnership::Owned && avocet_mir::needs_rc(&p.ty)
                })
                .collect()
        };
        let own_method_params: Vec<_> = impls
            .iter()
            .flat_map(|imp| {
                let tname = target_type_name(&imp.target_type);
                imp.methods
                    .iter()
                    .map(move |m| ((tname.clone(), m.sig.name.clone()), owned_flags(m)))
            })
            .collect();
        // Methods of other modules' types (`jit_project::add_foreign_methods`) keep theirs.
        self.owned_method_params.extend(own_method_params);
        self.owned_params = functions.iter().map(owned_flags).collect();
        let mut candidates: Vec<(String, FuncId, &MirFn)> = Vec::new();
        for (idx, f) in functions.iter().enumerate() {
            if let Some(id) = self.fn_ids.get(idx).copied().flatten()
                && f.sig.generic_params.is_empty()
            {
                candidates.push((f.sig.name.clone(), id, f));
            }
        }
        // Perceus gives every `.m(...)` call site the parameter modes of the first method
        // named `m`; a method whose own modes differ would be called with the wrong protocol.
        let mut call_modes: HashMap<&str, Vec<avocet_mir::ParamOwnership>> = HashMap::new();
        for m in impls.iter().flat_map(|imp| &imp.methods) {
            call_modes
                .entry(m.sig.name.as_str())
                .or_insert_with(|| m.cfg.params.iter().map(|p| p.ownership).collect());
        }
        for imp in impls.iter().filter(|imp| imp.generic_params.is_empty()) {
            let tname = target_type_name(&imp.target_type);
            for m in imp
                .methods
                .iter()
                .filter(|m| m.sig.generic_params.is_empty())
            {
                let modes: Vec<_> = m.cfg.params.iter().map(|p| p.ownership).collect();
                if call_modes.get(m.sig.name.as_str()) != Some(&modes) {
                    continue;
                }
                if let Some(&(id, ..)) = self.methods.get(&(tname.clone(), m.sig.name.clone())) {
                    candidates.push((jit_ownership::method_key(&tname, &m.sig.name), id, m));
                }
            }
        }
        let mut seen = HashMap::new();
        for (name, ..) in &candidates {
            *seen.entry(name.clone()).or_insert(0) += 1;
        }
        // Two trait impls on one type share a `methods` entry; skip such names too.
        let mut ids = HashMap::new();
        for (_, id, _) in &candidates {
            *ids.entry(*id).or_insert(0) += 1;
        }
        candidates.retain(|(name, id, _)| seen[name] == 1 && ids[id] == 1);
        let (selected, callees) = jit_ownership::owned_cfg_functions(&candidates, self);
        self.owned_cfg_fns = selected;
        self.cfg_callees = callees;
    }

    /// The functions of `module_name` that a native body in another module may call, by their
    /// call spelling `module.fn`. They return a value the caller owns, and an FBIP body can
    /// consume an argument when the caller transfers its reference.
    pub(crate) fn native_exports(
        &self,
        module_name: &str,
        mir: &MirProgram,
    ) -> HashMap<String, NativeExport> {
        let local_types = jit_project::local_types(mir);
        let qualify = |ty| jit_project::qualify_ty(ty, module_name, &local_types);
        mir.functions
            .iter()
            .zip(&self.fn_ids)
            .zip(&self.owned_params)
            .filter_map(|((f, id), owned)| {
                let id = (*id)?;
                let callable = self
                    .cfg_callees
                    .get(&f.sig.name)
                    .is_some_and(|(callee, _)| *callee == id);
                (callable && f.sig.is_pub).then(|| {
                    (
                        format!("{module_name}.{}", f.sig.name),
                        NativeExport {
                            return_type: qualify(&f.sig.return_type),
                            owned_params: owned.clone(),
                        },
                    )
                })
            })
            .chain(
                self.methods
                    .iter()
                    .filter_map(|((tname, method), (id, ret, _))| {
                        // A method of a type of this module, by the key an importer calls it with.
                        let local = !tname.contains('.')
                            && (self.struct_by_name.contains_key(tname)
                                || self.enum_by_name.contains_key(tname));
                        let key = jit_ownership::method_key(tname, method);
                        let callable = self
                            .cfg_callees
                            .get(&key)
                            .is_some_and(|(callee, _)| callee == id);
                        let owned = self
                            .owned_method_params
                            .get(&(tname.clone(), method.clone()))
                            .cloned()
                            .unwrap_or_default();
                        (local && callable).then(|| {
                            (
                                jit_ownership::method_key(
                                    &format!("{module_name}.{tname}"),
                                    method,
                                ),
                                NativeExport {
                                    return_type: qualify(ret),
                                    owned_params: owned,
                                },
                            )
                        })
                    }),
            )
            .collect()
    }

    fn struct_def(&self, ty: &Ty) -> Option<&'a HirStruct> {
        if let Ty::Named { name, .. } = ty {
            self.struct_by_name
                .get(name)
                .and_then(|&idx| self.structs.get(idx))
        } else {
            None
        }
    }

    /// The name of the enum a variant expression of type `ty` (or a constructor returning
    /// it) belongs to. An enum of another module carries that module's `enum_id`, so the
    /// type's name decides when it names a known enum.
    fn enum_name_of(&self, enum_id: EnumId, ty: &Ty) -> &'a str {
        let named = match ty {
            Ty::Fn { ret, .. } => ret.as_ref(),
            other => other,
        };
        if let Ty::Named { name, .. } = named
            && let Some(e) = self.enum_by_name.get(name).and_then(|&i| self.enums.get(i))
        {
            return &e.name;
        }
        self.enums.get(enum_id.0).map_or("", |e| e.name.as_str())
    }

    fn struct_by_id(&self, id: StructId) -> Option<&'a HirStruct> {
        self.structs.get(id.0)
    }

    fn struct_payload_size(&self, name: &str) -> usize {
        self.struct_by_name
            .get(name)
            .and_then(|&idx| self.structs.get(idx))
            .map_or(8, |s| (s.fields.len().max(1)) * 8)
    }

    fn struct_field_index(&self, name: &str, field: &str) -> Option<(usize, &'a Ty)> {
        let idx = *self.struct_by_name.get(name)?;
        let s = self.structs.get(idx)?;
        s.fields
            .iter()
            .enumerate()
            .find(|(_, f)| f.name == field)
            .map(|(i, f)| (i, &f.ty))
    }

    /// The slot of `field` in a value of type `record`: a struct field or a tuple element
    /// (`t.0`), with the type it holds. Both keep one 8-byte word per slot.
    fn record_slot(&self, record: &Ty, field: &str) -> Option<(usize, Ty)> {
        match record {
            Ty::Tuple(elems) => {
                let idx = field.parse::<usize>().ok()?;
                elems.get(idx).map(|ty| (idx, ty.clone()))
            }
            ty => self
                .struct_field_index(&target_type_name(ty), field)
                .map(|(i, ty)| (i, ty.clone())),
        }
    }

    fn enum_variant_tag(
        &self,
        enum_id: Option<EnumId>,
        enum_name: &str,
        variant: &str,
    ) -> Option<(i64, usize)> {
        // By name first: an enum of another module carries that module's id.
        let e = self
            .enum_by_name
            .get(enum_name)
            .and_then(|&idx| self.enums.get(idx))
            .or_else(|| enum_id.and_then(|eid| self.enums.get(eid.0)))?;
        e.variants
            .iter()
            .enumerate()
            .find(|(_, v)| v.name == variant)
            .map(|(i, v)| {
                let arity = match &v.kind {
                    HirEnumVariantKind::Unit => 0,
                    HirEnumVariantKind::Tuple(tys) => tys.len(),
                    HirEnumVariantKind::Struct(fields) => fields.len(),
                };
                (i as i64, arity)
            })
    }

    fn enum_struct_variant_field_index(
        &self,
        enum_id: Option<EnumId>,
        enum_name: &str,
        variant: &str,
        field: &str,
    ) -> Option<(usize, &'a Ty)> {
        let e = if let Some(eid) = enum_id {
            self.enums.get(eid.0)
        } else {
            self.enum_by_name
                .get(enum_name)
                .and_then(|&idx| self.enums.get(idx))
        }?;
        let v = e.variants.iter().find(|v| v.name == variant)?;
        if let HirEnumVariantKind::Struct(fields) = &v.kind {
            fields
                .iter()
                .enumerate()
                .find(|(_, f)| f.name == field)
                .map(|(i, f)| (i, &f.ty))
        } else {
            None
        }
    }
}

/// Computes Granlund–Montgomery `(magic, shift, add_lhs)` for exact signed 64-bit
/// division by any positive constant `d >= 2` (Hacker's Delight §10-3).
pub(crate) fn signed_magic_i64(d: i64) -> (i64, u32, bool) {
    debug_assert!(d >= 2);
    let ad = d as u128;
    let two63: u128 = 1u128 << 63;
    let anc = two63 - 1 - (two63 % ad);
    let mut p: u32 = 63;
    let mut q1 = two63 / anc;
    let mut r1 = two63 % anc;
    let mut q2 = two63 / ad;
    let mut r2 = two63 % ad;
    loop {
        p += 1;
        q1 <<= 1;
        r1 <<= 1;
        if r1 >= anc {
            q1 += 1;
            r1 -= anc;
        }
        q2 <<= 1;
        r2 <<= 1;
        if r2 >= ad {
            q2 += 1;
            r2 -= ad;
        }
        let delta = ad - r2;
        if !(q1 < delta || (q1 == delta && r1 == 0)) {
            break;
        }
    }
    let m = q2 + 1;
    let shift = p - 64;
    let add_lhs = m >= two63;
    (m as i64, shift, add_lhs)
}

/// `v` as the 64-bit word lists, tagged boxes and runtime helpers store: an `f64` as its bit
/// pattern and an `f32` as its zero-extended bit pattern, as in the tree translator.
pub(crate) fn float_to_word(builder: &mut FunctionBuilder<'_>, v: Value) -> Value {
    match builder.func.dfg.value_type(v) {
        types::F64 => builder.ins().bitcast(types::I64, MemFlags::new(), v),
        types::F32 => {
            let bits = builder.ins().bitcast(types::I32, MemFlags::new(), v);
            builder.ins().uextend(types::I64, bits)
        }
        _ => v,
    }
}

/// The value of type `ty` stored in the 64-bit word `bits` (see [`float_to_word`]).
pub(crate) fn word_to_value(builder: &mut FunctionBuilder<'_>, bits: Value, ty: &Ty) -> Value {
    match ty {
        Ty::F64 => builder.ins().bitcast(types::F64, MemFlags::new(), bits),
        Ty::F32 => {
            let low = builder.ins().ireduce(types::I32, bits);
            builder.ins().bitcast(types::F32, MemFlags::new(), low)
        }
        _ => bits,
    }
}

pub(crate) fn clif_val_ty(ty: &Ty) -> Type {
    match ty {
        Ty::F32 => types::F32,
        Ty::F64 => types::F64,
        _ => types::I64,
    }
}

/// Does `==` on `ty` need a structural comparison rather than comparing the 8-byte value?
pub(crate) fn needs_structural_eq(ty: &Ty) -> bool {
    match ty {
        Ty::Optional(_) => !jit_ffi::is_niche_optional(ty),
        Ty::Result { .. } | Ty::List(_) => true,
        _ => false,
    }
}

/// `1` when two values of type `ty`, in their boxed 8-byte form, are equal: strings by
/// content, floats numerically, `T?` / `Result<T, E>` by variant and payload, lists element
/// by element, and everything else by its 8-byte value. Shared by both translators.
pub(crate) fn emit_boxed_eq(
    builder: &mut FunctionBuilder<'_>,
    str_eq: FuncRef,
    list_eq: FuncRef,
    lhs: Value,
    rhs: Value,
    ty: &Ty,
) -> Value {
    match ty {
        Ty::Str => {
            let c = builder.ins().call(str_eq, &[lhs, rhs]);
            builder.inst_results(c)[0]
        }
        t if t.is_float() => {
            let unbox = |builder: &mut FunctionBuilder<'_>, v: Value| {
                if *t == Ty::F32 {
                    let b32 = builder.ins().ireduce(types::I32, v);
                    builder.ins().bitcast(types::F32, MemFlags::new(), b32)
                } else {
                    builder.ins().bitcast(types::F64, MemFlags::new(), v)
                }
            };
            let l = unbox(builder, lhs);
            let r = unbox(builder, rhs);
            let c = builder.ins().fcmp(FloatCC::Equal, l, r);
            builder.ins().uextend(types::I64, c)
        }
        Ty::Optional(inner) if !jit_ffi::is_niche_optional(ty) => {
            let inner = inner.as_ref().clone();
            emit_tagged_eq(builder, str_eq, list_eq, lhs, rhs, true, &|_| inner.clone())
        }
        Ty::Result { ok, err } => {
            let (ok, err) = (ok.as_ref().clone(), err.as_ref().clone());
            emit_tagged_eq(builder, str_eq, list_eq, lhs, rhs, false, &move |tag| {
                if tag == 0 { ok.clone() } else { err.clone() }
            })
        }
        Ty::List(elem) => {
            // 0: 8-byte values, 1: strings, 2: f64, 3: f32. Nested containers compare by
            // their 8-byte value.
            let kind = match elem.as_ref() {
                Ty::Str => 1,
                Ty::F64 => 2,
                Ty::F32 => 3,
                _ => 0,
            };
            let k = builder.ins().iconst(types::I64, kind);
            let c = builder.ins().call(list_eq, &[lhs, rhs, k]);
            builder.inst_results(c)[0]
        }
        _ => {
            let c = builder.ins().icmp(IntCC::Equal, lhs, rhs);
            builder.ins().uextend(types::I64, c)
        }
    }
}

/// The heap fields `(index, type)` a record reused through the token `tok` releases: those
/// no `alloc_at` on the token keeps in place.
fn reuse_released_fields(
    cfg: &MirCfgBody,
    meta: &ProgramMeta<'_>,
    tok: &MirPlace,
    type_name: &str,
) -> Vec<(usize, Ty)> {
    let preserved: HashSet<&str> = cfg
        .blocks
        .iter()
        .flat_map(|bb| &bb.insts)
        .filter_map(|inst| match inst {
            MirInst::Assign {
                rvalue:
                    MirRvalue::AllocAt {
                        token: Some(MirOperand::Place(t)),
                        preserved_fields,
                        ..
                    },
                ..
            } if t == tok => Some(preserved_fields),
            _ => None,
        })
        .flatten()
        .map(String::as_str)
        .collect();
    meta.struct_by_name
        .get(type_name)
        .map(|&id| {
            meta.structs[id]
                .fields
                .iter()
                .enumerate()
                .filter(|(_, f)| {
                    avocet_mir::needs_rc(&f.ty) && !preserved.contains(f.name.as_str())
                })
                .map(|(i, f)| (i, f.ty.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Equality of two tagged boxes `[tag][payload]`. With `nullable`, `0` is a payload-less
/// variant (`none`). Payloads compare at `payload_ty(tag)` for tags 0 and 1.
fn emit_tagged_eq(
    builder: &mut FunctionBuilder<'_>,
    str_eq: FuncRef,
    list_eq: FuncRef,
    lhs: Value,
    rhs: Value,
    nullable: bool,
    payload_ty: &dyn Fn(i64) -> Ty,
) -> Value {
    let tags_bb = builder.create_block();
    let tag0_bb = builder.create_block();
    let tag1_bb = builder.create_block();
    let merge_bb = builder.create_block();
    builder.append_block_param(merge_bb, types::I64);
    let same = builder.ins().icmp(IntCC::Equal, lhs, rhs);
    let done = if nullable {
        let lz = builder.ins().icmp_imm(IntCC::Equal, lhs, 0);
        let rz = builder.ins().icmp_imm(IntCC::Equal, rhs, 0);
        let any_null = builder.ins().bor(lz, rz);
        builder.ins().bor(same, any_null)
    } else {
        same
    };
    let same64 = builder.ins().uextend(types::I64, same);
    builder.ins().brif(done, merge_bb, &[same64], tags_bb, &[]);

    builder.switch_to_block(tags_bb);
    builder.seal_block(tags_bb);
    let lt = builder.ins().load(types::I64, MemFlags::new(), lhs, 0);
    let rt_tag = builder.ins().load(types::I64, MemFlags::new(), rhs, 0);
    let tags_differ = builder.ins().icmp(IntCC::NotEqual, lt, rt_tag);
    let zero = builder.ins().iconst(types::I64, 0);
    let check_bb = builder.create_block();
    builder
        .ins()
        .brif(tags_differ, merge_bb, &[zero], check_bb, &[]);
    builder.switch_to_block(check_bb);
    builder.seal_block(check_bb);
    let is_tag0 = builder.ins().icmp_imm(IntCC::Equal, lt, 0);
    builder.ins().brif(is_tag0, tag0_bb, &[], tag1_bb, &[]);

    for (bb, tag) in [(tag0_bb, 0), (tag1_bb, 1)] {
        builder.switch_to_block(bb);
        builder.seal_block(bb);
        let lp = builder.ins().load(types::I64, MemFlags::new(), lhs, 8);
        let rp = builder.ins().load(types::I64, MemFlags::new(), rhs, 8);
        let eq = emit_boxed_eq(builder, str_eq, list_eq, lp, rp, &payload_ty(tag));
        builder.ins().jump(merge_bb, &[eq]);
    }
    builder.switch_to_block(merge_bb);
    builder.seal_block(merge_bb);
    builder.block_params(merge_bb)[0]
}

/// Positions of `names`, by name.
pub(crate) fn index_by_name<'n>(names: impl Iterator<Item = &'n str>) -> HashMap<String, usize> {
    names.enumerate().map(|(i, n)| (n.to_string(), i)).collect()
}

pub(crate) fn target_type_name(ty: &Ty) -> String {
    match ty {
        Ty::Named { name, .. } => name.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn compile_and_run_tests(
    source: &SourceFile,
    raw_mir: &MirProgram,
    filter: Option<&str>,
    ffi: &FfiLinkOptions,
) -> Result<TestRunReport, String> {
    let total_start = Instant::now();

    // Week 21: Monomorphize all generic function instantiations before Cranelift codegen.
    let mir = prepare_program(raw_mir);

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
    register_runtime_symbols(&mut jit_builder);
    // Kept alive until the tests below have run: JIT code calls into these libraries.
    let _ffi_libs = load_foreign_symbols(&mut jit_builder, &mir, ffi)?;

    let mut module = JITModule::new(jit_builder);
    let ptr_ty = module.target_config().pointer_type();
    let rt_funcs = declare_runtime_funcs(&mut module, false, false)?;
    let foreign_fns = declare_foreign_fns(&mut module, &mir, ptr_ty)?;

    // Evaluate top-level compile-time constants
    let const_values = eval_consts(&mir)?;

    // Build struct & enum lookup tables
    let mut struct_by_name = HashMap::new();
    for (i, s) in mir.structs.iter().enumerate() {
        struct_by_name.insert(s.name.clone(), i);
    }
    let mut enum_by_name = HashMap::new();
    for (i, e) in mir.enums.iter().enumerate() {
        enum_by_name.insert(e.name.clone(), i);
    }

    // Declare all concrete (non-generic) user functions
    let mut fn_ids: Vec<Option<FuncId>> = Vec::with_capacity(mir.functions.len());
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
            .map_err(|e| format!("failed to declare function '{}': {e}", f.sig.name))?;
        fn_ids.push(Some(id));
    }

    // Declare all concrete impl methods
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
                .map_err(|e| format!("failed to declare method '{tname}.{}': {e}", m.sig.name))?;
            let is_mut_self = m.sig.params.first().is_some_and(|p| p.is_self && p.is_mut);
            methods.insert(
                (tname.clone(), m.sig.name.clone()),
                (id, m.sig.return_type.clone(), is_mut_self),
            );
            method_entries.push((id, m));
        }
    }

    let mut meta = ProgramMeta {
        gpu_sites: HashMap::new(),
        structs: &mir.structs,
        struct_by_name,
        enums: &mir.enums,
        enum_by_name,
        methods,
        imported_fns: HashMap::new(),
        fn_ids,
        unique_fbip_fns: HashMap::new(),
        foreign_fns,
        owned_cfg_fns: HashSet::new(),
        cfg_callees: HashMap::new(),
        owned_params: Vec::new(),
        owned_method_params: HashMap::new(),
        imported_native: HashMap::new(),
        owned_imports: &mir.owned_imports,
    };
    meta.select_owned_cfg(&mir.functions, &mir.impls);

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
    let mut string_pool = StringPool::default();
    let mut builder_ctx = FunctionBuilderContext::new();
    let mut ctx = module.make_context();

    // Compile all concrete user functions (using native FBIP CFG codegen when reuse_sites > 0!)
    for (idx, f) in mir.functions.iter().enumerate() {
        let Some(func_id) = meta.fn_ids[idx] else {
            continue;
        };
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
                StringSource::Jit(&mut string_pool),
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
                StringSource::Jit(&mut string_pool),
                ptr_ty,
            )?;
        }
    }

    // Compile all impl methods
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
            StringSource::Jit(&mut string_pool),
            ptr_ty,
        )?;
    }

    // Compile selected tests
    let mut native_tests = Vec::with_capacity(test_func_ids.len());
    for ((_, test), (_, func_id)) in selected_tests.iter().zip(test_func_ids.iter()) {
        let native = compile_test_fn(
            &mut module,
            &mut ctx,
            &mut builder_ctx,
            *func_id,
            test,
            &meta,
            &rt_funcs,
            &const_values,
            &mut traps,
            &mut string_pool,
            ptr_ty,
        )
        .map_err(|err| {
            builder_ctx = FunctionBuilderContext::new();
            test_compile_failure(source, test, &err)
        });
        native_tests.push(native);
    }

    module
        .finalize_definitions()
        .map_err(|e| format!("failed to finalize JIT definitions: {e}"))?;

    let compile_ms = total_start.elapsed().as_secs_f64() * 1000.0;

    // Execute every selected test natively (keeping `string_pool` alive throughout execution!)
    let _args = ProgramArgs::set(source.name());
    let mut outcomes = Vec::with_capacity(test_func_ids.len());
    for ((name, func_id), native) in test_func_ids.into_iter().zip(native_tests) {
        // A test that did not compile fails alone; the others still run (LANG-10).
        let native = match native {
            Ok(native) => native,
            Err(diagnostic) => {
                outcomes.push(TestOutcome {
                    name,
                    passed: false,
                    duration_ms: 0.0,
                    diagnostic: Some(diagnostic),
                });
                continue;
            }
        };
        let code_ptr = module.get_finalized_function(func_id);
        #[allow(unsafe_code)]
        let test_fn: extern "C" fn() -> i64 = unsafe {
            // SAFETY: `func_id` was declared with signature `() -> I64` and finalized by `module`.
            std::mem::transmute(code_ptr)
        };

        clear_trap_state();
        let jit_scope = avocet_rt::JitAllocScope::enter();
        let run_start = Instant::now();
        let _ = test_fn();
        let duration_ms = run_start.elapsed().as_secs_f64() * 1000.0;
        let audit = jit_scope.reclaim_and_finish();
        let trap = take_trap();
        check_jit_audit(&name, &audit, trap.is_some(), native)?;

        let diagnostic = trap.map(|(trap_id, cs)| traps.to_diagnostic(source, trap_id, cs));
        let passed = diagnostic.is_none();
        outcomes.push(TestOutcome {
            name,
            passed,
            duration_ms,
            diagnostic,
        });
    }

    // Keep string pool alive until all JIT test calls complete.
    drop(string_pool);
    // Every test has returned and its allocation scope reclaimed its objects, so no code
    // pointer from this module is used again.
    #[allow(unsafe_code)]
    unsafe {
        module.free_memory()
    };

    let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;
    Ok(TestRunReport {
        outcomes,
        compile_ms,
        total_ms,
    })
}

/// The diagnostic of a test whose body code generation rejected: `E4017` at the test.
fn test_compile_failure(source: &SourceFile, test: &MirTest, err: &str) -> avocet_diag::Diagnostic {
    avocet_diag::Diagnostic::builder(
        avocet_diag::ErrorCode::E4017,
        format!("Native code generation does not support this test yet: {err}."),
    )
    .with_span(source.diagnostic_span(
        test.span,
        avocet_diag::SpanRole::Primary,
        Some("this test was not compiled; the other tests still run".to_string()),
        true,
    ))
    .build()
}

/// While alive, `std.env.args()` in JIT-run code reports `[program]`: a test sees its source
/// file as the program rather than the `avocet` command line that runs it.
struct ProgramArgs;

impl ProgramArgs {
    fn set(program: &str) -> Self {
        avocet_rt::sys::set_program_args(Some(vec![program.to_string()]));
        ProgramArgs
    }
}

impl Drop for ProgramArgs {
    fn drop(&mut self) {
        avocet_rt::sys::set_program_args(None);
    }
}

/// A test whose body is emitted natively releases every value it allocates: it calls only
/// native, FBIP, scalar-only and `std.par` kernel functions, none of which leaks. Any
/// allocation reclaimed at teardown is then a leak, so the strict gate is the default for it.
/// A tree-MIR test body counts no references by design and is checked only on request.
/// `AVOCET_STRICT_ALLOC_AUDIT=1` applies the gate to every test and `=0` to none.
///
/// A trapped test unwinds without running its remaining `drop`s, so the values it still held
/// are reclaimed at teardown by design; the strict gate only applies to tests that finished.
fn check_jit_audit(
    name: &str,
    audit: &avocet_rt::AuditReport,
    trapped: bool,
    native: bool,
) -> Result<(), String> {
    let requested = std::env::var_os("AVOCET_STRICT_ALLOC_AUDIT");
    let strict = strict_alloc_gate(
        requested.as_ref().and_then(|value| value.to_str()),
        trapped,
        native,
    );
    if audit.double_free_attempts > 0
        || audit.layout_mismatches > 0
        || (strict && audit.reclaimed_on_teardown > 0)
    {
        return Err(format!(
            "avocet-rt memory audit failed in test '{name}': double_free={}, layout_mismatch={}, reclaimed_on_teardown={}",
            audit.double_free_attempts, audit.layout_mismatches, audit.reclaimed_on_teardown,
        ));
    }
    Ok(())
}

/// Whether a finished test must reclaim nothing at teardown (see `check_jit_audit`).
fn strict_alloc_gate(requested: Option<&str>, trapped: bool, native: bool) -> bool {
    !trapped
        && match requested {
            Some("1") => true,
            Some("0") => false,
            _ => native,
        }
}

/// Compiles a multi-module/multi-package Avocet project in a single Cranelift `JITModule`
/// and runs all matching inline `test` blocks across all modules with cross-module calls resolved.
pub(crate) fn compile_and_run_project_tests(
    modules: &[(String, &SourceFile, &MirProgram)],
    filter: Option<&str>,
    ffi: &FfiLinkOptions,
) -> Result<TestRunReport, String> {
    if modules.len() == 1 {
        let (_, src, mir) = &modules[0];
        return compile_and_run_tests(src, mir, filter, ffi);
    }

    let total_start = Instant::now();
    let mut mono_mirs: Vec<MirProgram> = modules
        .iter()
        .map(|(_, _, raw)| prepare_program(raw))
        .collect();
    {
        let raw: Vec<(&str, &MirProgram)> = modules
            .iter()
            .map(|(name, _, mir)| (name.as_str(), *mir))
            .collect();
        for ((name, _, _), mir) in modules.iter().zip(mono_mirs.iter_mut()) {
            inline_imported_consts(mir, name, &raw);
        }
    }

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
    register_runtime_symbols(&mut jit_builder);
    let mut _ffi_libs = Vec::with_capacity(modules.len());
    for (_, _, m) in modules {
        _ffi_libs.push(load_foreign_symbols(&mut jit_builder, m, ffi)?);
    }

    let mut jit_mod = JITModule::new(jit_builder);
    let ptr_ty = jit_mod.target_config().pointer_type();
    let rt_funcs = declare_runtime_funcs(&mut jit_mod, false, false)?;

    struct DeclaredModule<'a> {
        mod_name: &'a str,
        const_values: HashMap<String, ConstVal>,
        fn_ids: Vec<Option<FuncId>>,
        methods: HashMap<(String, String), (FuncId, Ty, bool)>,
        method_entries: Vec<(FuncId, &'a MirFn)>,
        selected_tests: Vec<(String, FuncId, &'a MirTest)>,
    }

    let mut all_exported_fns: HashMap<(String, String), FuncId> = HashMap::new();
    // Every concrete impl method by `(module, impl, method)` index, for importers.
    let mut all_method_ids: HashMap<(usize, usize, usize), FuncId> = HashMap::new();
    // Each module sees the records, constants and methods of the others under qualified names.
    let project: Vec<(&str, &MirProgram)> = modules
        .iter()
        .zip(mono_mirs.iter())
        .map(|((name, _, _), mir)| (name.as_str(), mir))
        .collect();
    let mut declared_modules: Vec<DeclaredModule<'_>> = Vec::with_capacity(modules.len());

    // Pass 1: Declare all functions, impl methods, and tests across every module.
    for (m_idx, ((mod_name, _, _), mir)) in modules.iter().zip(mono_mirs.iter()).enumerate() {
        let safe_mod = mod_name.replace(['.', '-'], "_");
        let const_values = jit_project::project_consts(m_idx, &project)?;

        let mut fn_ids: Vec<Option<FuncId>> = Vec::with_capacity(mir.functions.len());
        for f in &mir.functions {
            if !f.sig.generic_params.is_empty() {
                fn_ids.push(None);
                continue;
            }
            let mut sig = jit_mod.make_signature();
            for p in &f.sig.params {
                let param_ty = if p.is_mut { ptr_ty } else { clif_val_ty(&p.ty) };
                sig.params.push(AbiParam::new(param_ty));
            }
            sig.returns
                .push(AbiParam::new(clif_val_ty(&f.sig.return_type)));
            let symbol = format!("avocet_jit_m{m_idx}_{safe_mod}_fn_{}", f.sig.name);
            let id = jit_mod
                .declare_function(&symbol, Linkage::Local, &sig)
                .map_err(|e| {
                    format!(
                        "failed to declare project function '{mod_name}.{}': {e}",
                        f.sig.name
                    )
                })?;
            all_exported_fns.insert((mod_name.clone(), f.sig.name.clone()), id);
            fn_ids.push(Some(id));
        }

        let mut methods: HashMap<(String, String), (FuncId, Ty, bool)> = HashMap::new();
        let mut method_entries: Vec<(FuncId, &MirFn)> = Vec::new();
        for (imp_idx, imp) in mir.impls.iter().enumerate() {
            let tname = target_type_name(&imp.target_type);
            for (meth_idx, m) in imp.methods.iter().enumerate() {
                if !m.sig.generic_params.is_empty() {
                    continue;
                }
                let mut sig = jit_mod.make_signature();
                for p in &m.sig.params {
                    let param_ty = if p.is_mut { ptr_ty } else { clif_val_ty(&p.ty) };
                    sig.params.push(AbiParam::new(param_ty));
                }
                sig.returns
                    .push(AbiParam::new(clif_val_ty(&m.sig.return_type)));
                let symbol = format!(
                    "avocet_jit_m{m_idx}_{safe_mod}_impl_{imp_idx}_{meth_idx}_{}_{}",
                    tname.replace(['.', '-'], "_"),
                    m.sig.name
                );
                let id = jit_mod
                    .declare_function(&symbol, Linkage::Local, &sig)
                    .map_err(|e| {
                        format!(
                            "failed to declare project method '{mod_name}::{tname}.{}': {e}",
                            m.sig.name
                        )
                    })?;
                let is_mut_self = m.sig.params.first().is_some_and(|p| p.is_self && p.is_mut);
                methods.insert(
                    (tname.clone(), m.sig.name.clone()),
                    (id, m.sig.return_type.clone(), is_mut_self),
                );
                all_method_ids.insert((m_idx, imp_idx, meth_idx), id);
                method_entries.push((id, m));
            }
        }

        let mut selected_tests: Vec<(String, FuncId, &MirTest)> = Vec::new();
        for (t_idx, test) in mir.tests.iter().enumerate() {
            let display_name = format!("{mod_name}::{}", test.name);
            if filter.is_some_and(|f| !display_name.contains(f) && !test.name.contains(f)) {
                continue;
            }
            let mut sig = jit_mod.make_signature();
            sig.returns.push(AbiParam::new(types::I64));
            let symbol = format!("avocet_jit_m{m_idx}_test_{t_idx}");
            let id = jit_mod
                .declare_function(&symbol, Linkage::Local, &sig)
                .map_err(|e| format!("failed to declare test '{display_name}': {e}"))?;
            selected_tests.push((display_name, id, test));
        }

        declared_modules.push(DeclaredModule {
            mod_name: mod_name.as_str(),
            const_values,
            fn_ids,
            methods,
            method_entries,
            selected_tests,
        });
    }

    let mut traps = TrapTable::default();
    let mut string_pool = StringPool::default();
    let mut builder_ctx = FunctionBuilderContext::new();
    let mut ctx = jit_mod.make_context();
    let mut test_func_ids: Vec<(String, FuncId)> = Vec::new();
    let mut native_tests: Vec<Result<bool, avocet_diag::Diagnostic>> = Vec::new();
    // Modules arrive dependencies first, so each sees the native exports of what it imports.
    let mut native_exports = HashMap::new();
    let project_types: Vec<_> = (0..project.len())
        .map(|i| jit_project::project_types(i, &project))
        .collect();

    // Pass 2: Compile every module's functions, impl methods, and selected tests.
    for (m_idx, (decl, mir)) in declared_modules
        .into_iter()
        .zip(mono_mirs.iter())
        .enumerate()
    {
        traps.set_current_module(m_idx);
        let (structs, enums) = &project_types[m_idx];
        let mut meta = ProgramMeta {
            gpu_sites: HashMap::new(),
            structs,
            struct_by_name: index_by_name(structs.iter().map(|s| s.name.as_str())),
            enums,
            enum_by_name: index_by_name(enums.iter().map(|e| e.name.as_str())),
            methods: decl.methods,
            imported_fns: all_exported_fns.clone(),
            fn_ids: decl.fn_ids,
            unique_fbip_fns: HashMap::new(),
            foreign_fns: declare_foreign_fns(&mut jit_mod, mir, ptr_ty)?,
            owned_cfg_fns: HashSet::new(),
            cfg_callees: HashMap::new(),
            owned_params: Vec::new(),
            owned_method_params: HashMap::new(),
            imported_native: native_exports.clone(),
            owned_imports: &mir.owned_imports,
        };
        jit_project::add_foreign_methods(
            &jit_project::foreign_methods(m_idx, &project),
            |f| {
                all_method_ids
                    .get(&(f.module, f.imp_idx, f.meth_idx))
                    .copied()
            },
            &mut meta.methods,
            &mut meta.owned_method_params,
        );
        meta.select_owned_cfg(&mir.functions, &mir.impls);
        native_exports.extend(meta.native_exports(decl.mod_name, mir));

        for (idx, f) in mir.functions.iter().enumerate() {
            let Some(func_id) = meta.fn_ids[idx] else {
                continue;
            };
            compile_user_fn(
                &mut jit_mod,
                &mut ctx,
                &mut builder_ctx,
                func_id,
                f,
                &meta,
                &rt_funcs,
                &decl.const_values,
                &mut traps,
                StringSource::Jit(&mut string_pool),
                ptr_ty,
            )?;
        }

        for (func_id, m) in decl.method_entries {
            compile_user_fn(
                &mut jit_mod,
                &mut ctx,
                &mut builder_ctx,
                func_id,
                m,
                &meta,
                &rt_funcs,
                &decl.const_values,
                &mut traps,
                StringSource::Jit(&mut string_pool),
                ptr_ty,
            )?;
        }

        for (display_name, func_id, test) in decl.selected_tests {
            let native = compile_test_fn(
                &mut jit_mod,
                &mut ctx,
                &mut builder_ctx,
                func_id,
                test,
                &meta,
                &rt_funcs,
                &decl.const_values,
                &mut traps,
                &mut string_pool,
                ptr_ty,
            )
            .map_err(|err| {
                builder_ctx = FunctionBuilderContext::new();
                test_compile_failure(modules[m_idx].1, test, &err)
            });
            test_func_ids.push((display_name, func_id));
            native_tests.push(native);
        }
    }

    jit_mod
        .finalize_definitions()
        .map_err(|e| format!("failed to finalize multi-module JIT definitions: {e}"))?;

    let compile_ms = total_start.elapsed().as_secs_f64() * 1000.0;
    let sources: Vec<&SourceFile> = modules.iter().map(|(_, s, _)| *s).collect();
    // Modules arrive dependencies first: the entry module is the program.
    let _args = ProgramArgs::set(sources.last().map_or("", |s| s.name()));

    let mut outcomes = Vec::with_capacity(test_func_ids.len());
    for ((name, func_id), native) in test_func_ids.into_iter().zip(native_tests) {
        // A test that did not compile fails alone; the others still run (LANG-10).
        let native = match native {
            Ok(native) => native,
            Err(diagnostic) => {
                outcomes.push(TestOutcome {
                    name,
                    passed: false,
                    duration_ms: 0.0,
                    diagnostic: Some(diagnostic),
                });
                continue;
            }
        };
        let code_ptr = jit_mod.get_finalized_function(func_id);
        #[allow(unsafe_code)]
        let test_fn: extern "C" fn() -> i64 = unsafe {
            // SAFETY: `func_id` was declared with signature `() -> I64` and finalized by `jit_mod`.
            std::mem::transmute(code_ptr)
        };

        clear_trap_state();
        let jit_scope = avocet_rt::JitAllocScope::enter();
        let run_start = Instant::now();
        let _ = test_fn();
        let duration_ms = run_start.elapsed().as_secs_f64() * 1000.0;
        let audit = jit_scope.reclaim_and_finish();
        let trap = take_trap();
        check_jit_audit(&name, &audit, trap.is_some(), native)?;

        let diagnostic = trap.map(|(trap_id, cs)| traps.to_diagnostic_multi(&sources, trap_id, cs));
        let passed = diagnostic.is_none();
        outcomes.push(TestOutcome {
            name,
            passed,
            duration_ms,
            diagnostic,
        });
    }

    drop(string_pool);
    // Every test has returned and its allocation scope reclaimed its objects.
    #[allow(unsafe_code)]
    unsafe {
        jit_mod.free_memory()
    };

    let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;
    Ok(TestRunReport {
        outcomes,
        compile_ms,
        total_ms,
    })
}

fn register_runtime_symbols(jit_builder: &mut JITBuilder) {
    jit_builder.symbol(
        "avocet_rt_set_call_site",
        avocet_rt_set_call_site as *const u8,
    );
    jit_builder.symbol("avocet_rt_trap", avocet_rt_trap as *const u8);
    jit_builder.symbol("avocet_rt_has_trap", avocet_rt_has_trap as *const u8);

    // Perceus `avocet-rt` core allocator & RC / FBIP symbols
    jit_builder.symbol("avocet_alloc", avocet_alloc as *const u8);
    jit_builder.symbol("avocet_dup", avocet_dup as *const u8);
    jit_builder.symbol("avocet_drop", avocet_drop as *const u8);
    jit_builder.symbol("avocet_str_drop", avocet_rt::avocet_str_drop as *const u8);
    jit_builder.symbol("avocet_list_drop", avocet_rt::avocet_list_drop as *const u8);
    jit_builder.symbol(
        "avocet_list_drop_str",
        avocet_rt::avocet_list_drop_str as *const u8,
    );
    jit_builder.symbol(
        "avocet_list_drop_lists",
        avocet_rt::avocet_list_drop_lists as *const u8,
    );
    jit_builder.symbol(
        "avocet_list_drop_boxed",
        avocet_rt::avocet_list_drop_boxed as *const u8,
    );
    jit_builder.symbol(
        "avocet_list_dup_elems",
        avocet_rt::avocet_list_dup_elems as *const u8,
    );
    jit_builder.symbol(
        "avocet_list_replace",
        avocet_rt::avocet_list_replace as *const u8,
    );
    jit_builder.symbol(
        "avocet_drop_deferred",
        avocet_rt::avocet_drop_deferred as *const u8,
    );
    jit_builder.symbol(
        "avocet_enqueue_deferred_child",
        avocet_rt::avocet_enqueue_deferred_child as *const u8,
    );
    jit_builder.symbol("avocet_drop_reuse", avocet_drop_reuse as *const u8);
    jit_builder.symbol("avocet_alloc_at", avocet_alloc_at as *const u8);
    jit_builder.symbol("avocet_promote_atomic", avocet_promote_atomic as *const u8);

    // Perceus `avocet-rt` strings, lists, and tagged unions
    jit_builder.symbol("avocet_str_new", avocet_str_new as *const u8);
    jit_builder.symbol("avocet_str_len", avocet_str_len as *const u8);
    jit_builder.symbol("avocet_str_eq", avocet_str_eq as *const u8);
    jit_builder.symbol("avocet_str_concat", avocet_str_concat as *const u8);
    jit_builder.symbol("avocet_str_from_i64", avocet_str_from_i64 as *const u8);
    jit_builder.symbol("avocet_str_from_f64", avocet_str_from_f64 as *const u8);
    jit_builder.symbol("avocet_str_from_bool", avocet_str_from_bool as *const u8);
    jit_builder.symbol("avocet_str_contains", avocet_str_contains as *const u8);
    jit_builder.symbol(
        "avocet_str_starts_with",
        avocet_str_starts_with as *const u8,
    );
    jit_builder.symbol("avocet_list_new", avocet_list_new as *const u8);
    jit_builder.symbol("avocet_list_push", avocet_list_push as *const u8);
    jit_builder.symbol("avocet_list_len", avocet_list_len as *const u8);
    jit_builder.symbol("avocet_list_get", avocet_list_get as *const u8);
    jit_builder.symbol("avocet_list_set", avocet_list_set as *const u8);
    jit_builder.symbol("avocet_tagged_alloc", avocet_tagged_alloc as *const u8);
    jit_builder.symbol("avocet_tagged_new1", avocet_tagged_new1 as *const u8);
    jit_builder.symbol("avocet_tagged_tag", avocet_tagged_tag as *const u8);
    jit_builder.symbol("avocet_tagged_field", avocet_tagged_field as *const u8);
    // Hardware SIMD `std.par` kernels (Week 37)
    jit_builder.symbol("avocet_par_alloc_list", avocet_par_alloc_list as *const u8);
    jit_builder.symbol(
        "avocet_par_scale_add_f64",
        avocet_par_scale_add_f64 as *const u8,
    );
    jit_builder.symbol(
        "avocet_par_scale_add_f32",
        avocet_par_scale_add_f32 as *const u8,
    );
    jit_builder.symbol(
        "avocet_par_map_affine_f64",
        avocet_par_map_affine_f64 as *const u8,
    );
    jit_builder.symbol(
        "avocet_par_zip_binop_f64",
        avocet_par_zip_binop_f64 as *const u8,
    );
    jit_builder.symbol(
        "avocet_par_reduce_sum_f64",
        avocet_par_reduce_sum_f64 as *const u8,
    );
    jit_builder.symbol(
        "avocet_par_reduce_sum_f32",
        avocet_par_reduce_sum_f32 as *const u8,
    );
    jit_builder.symbol(
        "avocet_par_reduce_sum_i64",
        avocet_par_reduce_sum_i64 as *const u8,
    );
    jit_builder.symbol("avocet_par_dot_f64", avocet_par_dot_f64 as *const u8);
    // RFC-0004 C FFI runtime (Week 42)
    jit_builder.symbol(
        "avocet_str_from_c",
        avocet_rt::avocet_str_from_c as *const u8,
    );
    jit_builder.symbol("avocet_c_strlen", avocet_rt::avocet_c_strlen as *const u8);
    jit_builder.symbol("avocet_py_arg", avocet_rt::avocet_py_arg as *const u8);
    jit_builder.symbol("avocet_py_call", avocet_rt::avocet_py_call as *const u8);
    jit_builder.symbol(
        "avocet_py_getattr",
        avocet_rt::avocet_py_getattr as *const u8,
    );
    jit_builder.symbol(
        "avocet_py_convert",
        avocet_rt::avocet_py_convert as *const u8,
    );
    jit_builder.symbol("avocet_py_len", avocet_rt::avocet_py_len as *const u8);
    jit_builder.symbol(
        "avocet_py_as_buffer",
        avocet_rt::avocet_py_as_buffer as *const u8,
    );
    jit_builder.symbol(
        "avocet_py_as_writable_buffer",
        avocet_rt::avocet_py_as_writable_buffer as *const u8,
    );
    jit_builder.symbol(
        "avocet_py_to_dlpack",
        avocet_rt::avocet_py_to_dlpack as *const u8,
    );
    jit_builder.symbol(
        "avocet_py_from_dlpack",
        avocet_rt::avocet_py_from_dlpack as *const u8,
    );
    jit_builder.symbol(
        "avocet_py_dlpack_to_list",
        avocet_rt::avocet_py_dlpack_to_list as *const u8,
    );
    jit_builder.symbol(
        "avocet_py_available",
        avocet_rt::avocet_py_available as *const u8,
    );
    jit_builder.symbol(
        "avocet_py_free_threaded",
        avocet_rt::avocet_py_free_threaded as *const u8,
    );
    jit_builder.symbol(
        "avocet_py_version",
        avocet_rt::avocet_py_version as *const u8,
    );
    jit_builder.symbol(
        "avocet_py_err_message",
        avocet_rt::avocet_py_err_message as *const u8,
    );
    jit_builder.symbol(
        "avocet_py_err_type",
        avocet_rt::avocet_py_err_type as *const u8,
    );
    jit_builder.symbol("avocet_pin_enter", avocet_rt::avocet_pin_enter as *const u8);
    jit_builder.symbol("avocet_pin_exit", avocet_rt::avocet_pin_exit as *const u8);
    for f in avocet_rt::CORE_FNS {
        jit_builder.symbol(f.name, f.addr);
    }
    jit_builder.symbol(
        "avocet_task_take_trap",
        crate::runtime::take_task_trap as *const u8,
    );
    jit_builder.symbol(
        "avocet_task_restore_trap",
        crate::runtime::restore_task_trap as *const u8,
    );
}

fn declare_import<M: Module>(
    module: &mut M,
    name: &str,
    params: &[Type],
    ret: Option<Type>,
) -> Result<FuncId, String> {
    let mut sig = module.make_signature();
    for &p in params {
        sig.params.push(AbiParam::new(p));
    }
    if let Some(r) = ret {
        sig.returns.push(AbiParam::new(r));
    }
    module
        .declare_function(name, Linkage::Import, &sig)
        .map_err(|e| format!("failed to import {name}: {e}"))
}

pub(crate) fn declare_runtime_funcs<M: Module>(
    module: &mut M,
    is_aot: bool,
    enable_gpu: bool,
) -> Result<RtFuncs, String> {
    let i64t = types::I64;
    let f64t = types::F64;
    let (set_cs_name, trap_name, has_trap_name) = if is_aot {
        (
            "avocet_aot_set_call_site",
            "avocet_aot_trap",
            "avocet_aot_has_trap",
        )
    } else {
        (
            "avocet_rt_set_call_site",
            "avocet_rt_trap",
            "avocet_rt_has_trap",
        )
    };
    let (print_str, print_i64, print_f64, print_bool) = if is_aot {
        (
            Some(declare_import(
                module,
                "avocet_aot_print_str",
                &[i64t],
                None,
            )?),
            Some(declare_import(
                module,
                "avocet_aot_print_i64",
                &[i64t],
                None,
            )?),
            Some(declare_import(
                module,
                "avocet_aot_print_f64",
                &[f64t],
                None,
            )?),
            Some(declare_import(
                module,
                "avocet_aot_print_bool",
                &[i64t],
                None,
            )?),
        )
    } else {
        (None, None, None, None)
    };
    Ok(RtFuncs {
        set_call_site: declare_import(module, set_cs_name, &[i64t], None)?,
        trap: declare_import(module, trap_name, &[i64t], None)?,
        has_trap: declare_import(module, has_trap_name, &[], Some(i64t))?,
        print_str,
        print_i64,
        print_f64,
        print_bool,
        alloc: declare_import(module, "avocet_alloc", &[i64t, i64t], Some(i64t))?,
        dup: declare_import(module, "avocet_dup", &[i64t], None)?,
        drop: declare_import(module, "avocet_drop", &[i64t, i64t, i64t], Some(types::I8))?,
        str_drop: declare_import(module, "avocet_str_drop", &[i64t], Some(types::I8))?,
        list_drop: declare_import(module, "avocet_list_drop", &[i64t], Some(types::I8))?,
        list_drop_str: declare_import(module, "avocet_list_drop_str", &[i64t], Some(types::I8))?,
        list_drop_lists: declare_import(
            module,
            "avocet_list_drop_lists",
            &[i64t, types::I8],
            Some(types::I8),
        )?,
        list_drop_boxed: declare_import(
            module,
            "avocet_list_drop_boxed",
            &[i64t, i64t, i64t],
            Some(types::I8),
        )?,
        list_dup_elems: declare_import(module, "avocet_list_dup_elems", &[i64t], None)?,
        list_replace: declare_import(
            module,
            "avocet_list_replace",
            &[i64t, i64t, i64t],
            Some(i64t),
        )?,
        drop_deferred: declare_import(
            module,
            "avocet_drop_deferred",
            &[i64t, i64t, i64t, i64t],
            Some(types::I8),
        )?,
        enqueue_deferred_child: declare_import(
            module,
            "avocet_enqueue_deferred_child",
            &[i64t, i64t, i64t, i64t],
            None,
        )?,
        drop_reuse: declare_import(module, "avocet_drop_reuse", &[i64t], Some(i64t))?,
        alloc_at: declare_import(module, "avocet_alloc_at", &[i64t, i64t, i64t], Some(i64t))?,
        promote_atomic: declare_import(module, "avocet_promote_atomic", &[i64t], None)?,
        str_new: declare_import(module, "avocet_str_new", &[i64t, i64t], Some(i64t))?,
        str_len: declare_import(module, "avocet_str_len", &[i64t], Some(i64t))?,
        str_eq: declare_import(module, "avocet_str_eq", &[i64t, i64t], Some(i64t))?,
        str_concat: declare_import(module, "avocet_str_concat", &[i64t, i64t], Some(i64t))?,
        str_from_i64: declare_import(module, "avocet_str_from_i64", &[i64t], Some(i64t))?,
        str_from_f64: declare_import(module, "avocet_str_from_f64", &[f64t], Some(i64t))?,
        str_from_bool: declare_import(module, "avocet_str_from_bool", &[i64t], Some(i64t))?,
        str_contains: declare_import(module, "avocet_str_contains", &[i64t, i64t], Some(i64t))?,
        str_starts_with: declare_import(
            module,
            "avocet_str_starts_with",
            &[i64t, i64t],
            Some(i64t),
        )?,
        list_new: declare_import(module, "avocet_list_new", &[i64t], Some(i64t))?,
        list_push: declare_import(module, "avocet_list_push", &[i64t, i64t], None)?,
        list_len: declare_import(module, "avocet_list_len", &[i64t], Some(i64t))?,
        list_get: declare_import(module, "avocet_list_get", &[i64t, i64t], Some(i64t))?,
        list_set: declare_import(module, "avocet_list_set", &[i64t, i64t, i64t], None)?,
        tagged_alloc: declare_import(module, "avocet_tagged_alloc", &[i64t, i64t], Some(i64t))?,
        tagged_new1: declare_import(module, "avocet_tagged_new1", &[i64t, i64t], Some(i64t))?,
        tagged_tag: declare_import(module, "avocet_tagged_tag", &[i64t], Some(i64t))?,
        tagged_field: declare_import(module, "avocet_tagged_field", &[i64t, i64t], Some(i64t))?,
        par_alloc_list: declare_import(module, "avocet_par_alloc_list", &[i64t], Some(i64t))?,
        gpu_dispatch: if enable_gpu {
            Some(declare_import(
                module,
                "avocet_aot_gpu_dispatch",
                &[i64t; 4],
                Some(i64t),
            )?)
        } else {
            None
        },
        gpu_scale_add_f64: enable_gpu
            .then(|| {
                declare_import(
                    module,
                    "avocet_aot_par_scale_add_f64",
                    &[i64t, i64t, f64t],
                    Some(i64t),
                )
            })
            .transpose()?,
        gpu_scale_add_f32: enable_gpu
            .then(|| {
                declare_import(
                    module,
                    "avocet_aot_par_scale_add_f32",
                    &[i64t, i64t, types::F32],
                    Some(i64t),
                )
            })
            .transpose()?,
        gpu_map_affine_f64: enable_gpu
            .then(|| {
                declare_import(
                    module,
                    "avocet_aot_par_map_affine_f64",
                    &[i64t, f64t, f64t],
                    Some(i64t),
                )
            })
            .transpose()?,
        par_scale_add_f64: declare_import(
            module,
            "avocet_par_scale_add_f64",
            &[i64t, i64t, f64t],
            Some(i64t),
        )?,
        par_scale_add_f32: declare_import(
            module,
            "avocet_par_scale_add_f32",
            &[i64t, i64t, types::F32],
            Some(i64t),
        )?,
        par_map_affine_f64: declare_import(
            module,
            "avocet_par_map_affine_f64",
            &[i64t, f64t, f64t],
            Some(i64t),
        )?,
        par_zip_binop_f64: declare_import(
            module,
            "avocet_par_zip_binop_f64",
            &[i64t, i64t, i64t],
            Some(i64t),
        )?,
        par_reduce_sum_f64: declare_import(
            module,
            "avocet_par_reduce_sum_f64",
            &[i64t, f64t],
            Some(f64t),
        )?,
        par_reduce_sum_f32: declare_import(
            module,
            "avocet_par_reduce_sum_f32",
            &[i64t, types::F32],
            Some(types::F32),
        )?,
        par_reduce_sum_i64: declare_import(
            module,
            "avocet_par_reduce_sum_i64",
            &[i64t, i64t],
            Some(i64t),
        )?,
        par_dot_f64: declare_import(
            module,
            "avocet_par_dot_f64",
            &[i64t, i64t, f64t],
            Some(f64t),
        )?,
        str_from_c: declare_import(module, "avocet_str_from_c", &[i64t], Some(i64t))?,
        c_strlen: declare_import(module, "avocet_c_strlen", &[i64t], Some(i64t))?,
        py_arg: declare_import(module, "avocet_py_arg", &[i64t, i64t], Some(i64t))?,
        py_call: declare_import(
            module,
            "avocet_py_call",
            &[i64t, i64t, i64t, i64t, i64t],
            Some(i64t),
        )?,
        py_getattr: declare_import(module, "avocet_py_getattr", &[i64t, i64t], Some(i64t))?,
        py_convert: declare_import(module, "avocet_py_convert", &[i64t, i64t], Some(i64t))?,
        py_len: declare_import(module, "avocet_py_len", &[i64t], Some(i64t))?,
        py_as_buffer: declare_import(module, "avocet_py_as_buffer", &[i64t, i64t], Some(i64t))?,
        py_as_writable_buffer: declare_import(
            module,
            "avocet_py_as_writable_buffer",
            &[i64t, i64t],
            Some(i64t),
        )?,
        py_to_dlpack: declare_import(module, "avocet_py_to_dlpack", &[i64t, i64t], Some(i64t))?,
        py_from_dlpack: declare_import(module, "avocet_py_from_dlpack", &[i64t], Some(i64t))?,
        py_dlpack_to_list: declare_import(
            module,
            "avocet_py_dlpack_to_list",
            &[i64t, i64t],
            Some(i64t),
        )?,
        py_available: declare_import(module, "avocet_py_available", &[], Some(types::I8))?,
        py_free_threaded: declare_import(module, "avocet_py_free_threaded", &[], Some(types::I8))?,
        py_version: declare_import(module, "avocet_py_version", &[], Some(i64t))?,
        py_err_message: declare_import(module, "avocet_py_err_message", &[i64t], Some(i64t))?,
        py_err_type: declare_import(module, "avocet_py_err_type", &[i64t], Some(i64t))?,
        pin_enter: declare_import(module, "avocet_pin_enter", &[i64t], None)?,
        pin_exit: declare_import(module, "avocet_pin_exit", &[i64t], Some(types::I8))?,
        core: avocet_rt::CORE_FNS
            .iter()
            .map(|f| {
                let abi = |a: &avocet_rt::CoreAbi| match a {
                    avocet_rt::CoreAbi::I64 => i64t,
                    avocet_rt::CoreAbi::F64 => f64t,
                };
                let params: Vec<Type> = f.params.iter().map(abi).collect();
                declare_import(module, f.name, &params, f.ret.as_ref().map(abi))
            })
            .collect::<Result<_, _>>()?,
    })
}

/// Returns `true` when `mir_fn` is a pure single-site FBIP functional updater on parameter 0
/// whose fast path contains zero calls, allowing AOT codegen to emit a zero-frame `$unique`
/// leaf specialization (`avocet_fn_<id>_<name>_unique`) for uniquely-owned callers.
pub(crate) fn is_leaf_fbip_candidate(mir_fn: &MirFn) -> bool {
    if !mir_fn.contracts.is_empty()
        || mir_fn.sig.params.is_empty()
        || mir_fn.sig.params.iter().any(|p| p.is_mut)
        || mir_fn.cfg.rc_stats().reuse_sites != 1
        || mir_fn.cfg.blocks.len() != 4
    {
        return false;
    }
    let Some(param0) = mir_fn.cfg.params.first() else {
        return false;
    };
    let bb0 = &mir_fn.cfg.blocks[0];
    let Some(MirInst::Assign {
        place: tok_place,
        rvalue:
            MirRvalue::DropReuse {
                place: MirPlace::Local { id: old_id, .. },
                ..
            },
        ..
    }) = bb0.insts.last()
    else {
        return false;
    };
    if *old_id != param0.local {
        return false;
    }
    let MirTerminator::SwitchReuse {
        token: MirOperand::Place(sw_place),
        reuse_bb,
        ..
    } = &bb0.terminator
    else {
        return false;
    };
    if sw_place != tok_place {
        return false;
    }
    let fast_bb = &mir_fn.cfg.blocks[reuse_bb.0];
    let MirTerminator::Goto { target: merge_id } = fast_bb.terminator else {
        return false;
    };
    let merge_bb = &mir_fn.cfg.blocks[merge_id.0];
    if !matches!(merge_bb.terminator, MirTerminator::Return { .. }) {
        return false;
    }
    let block_is_call_free = |insts: &[MirInst]| {
        insts.iter().all(|inst| {
            matches!(
                inst,
                MirInst::Assign {
                    rvalue: MirRvalue::Use(_)
                        | MirRvalue::Binary { .. }
                        | MirRvalue::Unary { .. }
                        | MirRvalue::DropReuse { .. }
                        | MirRvalue::AllocAt { token: Some(_), .. },
                    ..
                }
            )
        })
    };
    block_is_call_free(&bb0.insts)
        && block_is_call_free(&fast_bb.insts)
        && block_is_call_free(&merge_bb.insts)
}

/// Compiles a zero-call, zero-branch, zero-frame `$unique` leaf specialization of a validated
/// single-site FBIP updater (`is_leaf_fbip_candidate`). Dispatched only when the caller statically
/// proves parameter 0 has unique ownership (`rc == 0`, `ThreadLocal`, unpinned).
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_fbip_unique_leaf_fn<M: Module>(
    module: &mut M,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    func_id: FuncId,
    mir_fn: &MirFn,
    meta: &ProgramMeta<'_>,
    string_data_ids: &HashMap<String, DataId>,
    ptr_ty: Type,
) -> Result<(), String> {
    let cfg: &MirCfgBody = &mir_fn.cfg;
    let ret_clif_ty = clif_val_ty(&cfg.return_type);

    ctx.clear();
    ctx.func.signature = module.make_signature();
    for p in &mir_fn.sig.params {
        let param_ty = if p.is_mut { ptr_ty } else { clif_val_ty(&p.ty) };
        ctx.func.signature.params.push(AbiParam::new(param_ty));
    }
    ctx.func.signature.returns.push(AbiParam::new(ret_clif_ty));

    let mut local_strings = StringSource::Aot(string_data_ids).bind_in_func(module, &mut ctx.func);

    let bb0 = &cfg.blocks[0];
    let MirInst::Assign {
        place: tok_place,
        rvalue: MirRvalue::DropReuse { place: old_p, .. },
        ..
    } = bb0.insts.last().expect("validated leaf FBIP")
    else {
        unreachable!();
    };
    let MirTerminator::SwitchReuse { reuse_bb, .. } = &bb0.terminator else {
        unreachable!();
    };
    let fast_cfg_bb = &cfg.blocks[reuse_bb.0];
    let MirTerminator::Goto { target: merge_id } = fast_cfg_bb.terminator else {
        unreachable!();
    };
    let merge_cfg_bb = &cfg.blocks[merge_id.0];

    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, builder_ctx);
        let entry_bb = builder.create_block();
        builder.append_block_params_for_function_params(entry_bb);

        let mut next_var = 0u32;
        let mut local_vars: HashMap<usize, (Variable, Type, Ty)> = HashMap::new();
        let mut temp_vars: HashMap<usize, (Variable, Type, Ty)> = HashMap::new();
        for l in &cfg.locals {
            let v = Variable::from_u32(next_var);
            next_var += 1;
            let ct = clif_val_ty(&l.ty);
            builder.declare_var(v, ct);
            local_vars.insert(l.id.0, (v, ct, l.ty.clone()));
        }
        for p in &cfg.params {
            local_vars.entry(p.local.0).or_insert_with(|| {
                let v = Variable::from_u32(next_var);
                next_var += 1;
                let ct = clif_val_ty(&p.ty);
                builder.declare_var(v, ct);
                (v, ct, p.ty.clone())
            });
        }
        for t in &cfg.temps {
            let v = Variable::from_u32(next_var);
            next_var += 1;
            let ct = clif_val_ty(&t.ty);
            builder.declare_var(v, ct);
            temp_vars.insert(t.id.0, (v, ct, t.ty.clone()));
        }
        let ret_var = Variable::from_u32(next_var);
        builder.declare_var(ret_var, ret_clif_ty);

        builder.switch_to_block(entry_bb);
        let entry_params: Vec<Value> = builder.block_params(entry_bb).to_vec();
        for (idx, p) in cfg.params.iter().enumerate() {
            if let Some(&(v, _, _)) = local_vars.get(&p.local.0) {
                builder.def_var(v, entry_params[idx]);
            }
        }

        let eval_place = |builder: &mut FunctionBuilder<'_>,
                          place: &MirPlace,
                          local_vars: &HashMap<usize, (Variable, Type, Ty)>,
                          temp_vars: &HashMap<usize, (Variable, Type, Ty)>|
         -> Result<(Value, Ty), String> {
            match place {
                MirPlace::Local { id, .. } => {
                    let (v, _, ref ty) = local_vars[&id.0];
                    Ok((builder.use_var(v), ty.clone()))
                }
                MirPlace::Temp(tid) => {
                    let (v, _, ref ty) = temp_vars[&tid.0];
                    Ok((builder.use_var(v), ty.clone()))
                }
                MirPlace::ReturnSlot => Ok((builder.use_var(ret_var), cfg.return_type.clone())),
                MirPlace::Field { base, field } => {
                    let (base_ptr, base_ty) = match base.as_ref() {
                        MirPlace::Local { id, .. } => {
                            let (v, _, ref ty) = local_vars[&id.0];
                            (builder.use_var(v), ty.clone())
                        }
                        MirPlace::Temp(tid) => {
                            let (v, _, ref ty) = temp_vars[&tid.0];
                            (builder.use_var(v), ty.clone())
                        }
                        other => {
                            return Err(format!("nested FBIP field base unsupported: {other}"));
                        }
                    };
                    let sname = target_type_name(&base_ty);
                    let (fidx, fty) = meta
                        .struct_field_index(&sname, field)
                        .ok_or_else(|| format!("unknown field '{sname}.{field}' in FBIP"))?;
                    let offset = (fidx * 8) as i32;
                    let val =
                        builder
                            .ins()
                            .load(clif_val_ty(fty), MemFlags::new(), base_ptr, offset);
                    Ok((val, fty.clone()))
                }
                MirPlace::Index { .. } => Err("index place unsupported in FBIP CFG".to_string()),
            }
        };

        let eval_op = |builder: &mut FunctionBuilder<'_>,
                       op: &MirOperand,
                       strings: &mut LocalStringSource<'_>,
                       local_vars: &HashMap<usize, (Variable, Type, Ty)>,
                       temp_vars: &HashMap<usize, (Variable, Type, Ty)>|
         -> Result<(Value, Ty), String> {
            match op {
                MirOperand::Place(p) => eval_place(builder, p, local_vars, temp_vars),
                MirOperand::ConstInt(s) => Ok((
                    builder.ins().iconst(types::I64, parse_int_literal(s)?),
                    Ty::I64,
                )),
                MirOperand::ConstFloat(s) => {
                    Ok((builder.ins().f64const(parse_float_literal(s)?), Ty::F64))
                }
                MirOperand::ConstBool(b) => {
                    Ok((builder.ins().iconst(types::I64, i64::from(*b)), Ty::Bool))
                }
                MirOperand::ConstNone | MirOperand::ConstUnit => {
                    Ok((builder.ins().iconst(types::I64, 0), Ty::I64))
                }
                MirOperand::ConstStr(s) => {
                    let pv = strings.emit_static_string(builder, ptr_ty, s)?;
                    Ok((pv, Ty::Str))
                }
                other => Err(format!("unsupported operand in unique FBIP leaf: {other}")),
            }
        };

        // Zero calls, zero branches, zero stack frame: mutate changed fields in-place and `ret`!
        let (old_ptr, _) = eval_place(&mut builder, old_p, &local_vars, &temp_vars)?;
        if let MirPlace::Temp(tid) = tok_place {
            builder.def_var(temp_vars[&tid.0].0, old_ptr);
        }
        for inst in bb0.insts[..bb0.insts.len() - 1]
            .iter()
            .chain(fast_cfg_bb.insts.iter())
            .chain(merge_cfg_bb.insts.iter())
        {
            if let MirInst::Assign { place, rvalue, .. } = inst {
                let val = match rvalue {
                    MirRvalue::Use(op) => {
                        eval_op(
                            &mut builder,
                            op,
                            &mut local_strings,
                            &local_vars,
                            &temp_vars,
                        )?
                        .0
                    }
                    MirRvalue::Binary { op, left, right } => {
                        let (lv, lty) = eval_op(
                            &mut builder,
                            left,
                            &mut local_strings,
                            &local_vars,
                            &temp_vars,
                        )?;
                        let (rv, _) = eval_op(
                            &mut builder,
                            right,
                            &mut local_strings,
                            &local_vars,
                            &temp_vars,
                        )?;
                        emit_cfg_binop(&mut builder, *op, lv, rv, lty.is_float())?
                    }
                    MirRvalue::AllocAt {
                        type_name, fields, ..
                    } => {
                        for (fname, fop) in fields {
                            let (fval, _) = eval_op(
                                &mut builder,
                                fop,
                                &mut local_strings,
                                &local_vars,
                                &temp_vars,
                            )?;
                            if let Some((fidx, _)) = meta.struct_field_index(type_name, fname) {
                                builder.ins().store(
                                    MemFlags::new(),
                                    fval,
                                    old_ptr,
                                    (fidx * 8) as i32,
                                );
                            }
                        }
                        old_ptr
                    }
                    other => {
                        return Err(format!("unexpected rvalue in unique FBIP leaf: {other}"));
                    }
                };
                match place {
                    MirPlace::Local { id, .. } => builder.def_var(local_vars[&id.0].0, val),
                    MirPlace::Temp(tid) => builder.def_var(temp_vars[&tid.0].0, val),
                    MirPlace::ReturnSlot => builder.def_var(ret_var, val),
                    other => {
                        return Err(format!("unexpected target in unique FBIP leaf: {other}"));
                    }
                }
            }
        }
        match &merge_cfg_bb.terminator {
            MirTerminator::Return { value: Some(v) } => {
                let (rv, _) =
                    eval_op(&mut builder, v, &mut local_strings, &local_vars, &temp_vars)?;
                builder.ins().return_(&[rv]);
            }
            _ => {
                builder.ins().return_(&[old_ptr]);
            }
        }

        builder.seal_all_blocks();
        builder.finalize();
    }

    module.define_function(func_id, ctx).map_err(|e| {
        format!(
            "failed to compile AOT unique FBIP leaf '{}': {e}",
            mir_fn.sig.name
        )
    })
}

/// Compiles a function whose Week 19 CFG MIR contains Perceus FBIP reuse sites
/// (`DropReuse` + `SwitchReuse` + `AllocAt`) directly to native Cranelift machine code,
/// fusing `DropReuse` + `SwitchReuse` into a single header branch with cold CoW blocks in AOT mode.
/// Whether [`compile_native_cfg_fn`] handles every instruction of `f`, and so whether `f` should
/// take the native FBIP CFG path: it needs reuse sites, no contracts or struct invariant checks, and only the leaf
/// constructs that path implements (scalar arithmetic, struct init/reuse, branches). Anything
/// else — calls, list literals, comparisons — goes through the general tree-MIR translator,
/// which allocates fresh instead of reusing in place but supports the whole language.
/// The FBIP body of a function whose only contracts are `requires`: the function without its
/// `requires` checks, when that takes the FBIP CFG path. A tree wrapper checks the clauses and
/// calls it with the arguments it received (see `compile_user_fn`).
pub(crate) fn contracted_fbip_general(f: &MirFn) -> Option<MirFn> {
    if f.contracts.is_empty()
        || f.contracts
            .iter()
            .any(|c| c.kind != avocet_parser::ContractKind::Requires)
    {
        return None;
    }
    let mut body = f.clone();
    body.contracts.clear();
    for block in &mut body.cfg.blocks {
        block.insts.retain(|inst| {
            !matches!(
                inst,
                MirInst::ContractCheck {
                    kind: avocet_mir::ContractCheckKind::Requires,
                    ..
                }
            )
        });
    }
    use_fbip_cfg_path(&body).then_some(body)
}

pub(crate) fn use_fbip_cfg_path(f: &MirFn) -> bool {
    fn place_ok(p: &MirPlace) -> bool {
        match p {
            MirPlace::Local { .. } | MirPlace::Temp(_) | MirPlace::ReturnSlot => true,
            MirPlace::Field { base, .. } => {
                matches!(**base, MirPlace::Local { .. } | MirPlace::Temp(_))
            }
            MirPlace::Index { .. } => false,
        }
    }
    fn operand_ok(o: &MirOperand) -> bool {
        match o {
            MirOperand::Place(p) => place_ok(p),
            MirOperand::ConstInt(_)
            | MirOperand::ConstFloat(_)
            | MirOperand::ConstStr(_)
            | MirOperand::ConstBool(_)
            | MirOperand::ConstNone
            | MirOperand::ConstUnit => true,
            _ => false,
        }
    }
    fn rvalue_ok(r: &MirRvalue) -> bool {
        match r {
            MirRvalue::Use(op) => operand_ok(op),
            MirRvalue::Binary { op, left, right } => {
                // `/` and `%` need the general translator's divide-by-zero trap (E3020) and
                // `i64::MIN / -1` wrap unless the divisor is a constant other than 0 and -1.
                let divisor_safe = || match right {
                    MirOperand::ConstInt(v) => v
                        .replace('_', "")
                        .parse::<i64>()
                        .is_ok_and(|n| n != 0 && n != -1),
                    MirOperand::ConstFloat(_) => true,
                    _ => false,
                };
                let op_ok = match op {
                    BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul => true,
                    BinaryOp::Div | BinaryOp::Mod => divisor_safe(),
                    _ => false,
                };
                op_ok && operand_ok(left) && operand_ok(right)
            }
            MirRvalue::DropReuse { place, .. } => place_ok(place),
            MirRvalue::StructInit { fields, .. } => fields.iter().all(|(_, op)| operand_ok(op)),
            MirRvalue::AllocAt { token, fields, .. } => {
                token.as_ref().is_none_or(operand_ok) && fields.iter().all(|(_, op)| operand_ok(op))
            }
            _ => false,
        }
    }
    let cfg = &f.cfg;
    if cfg.rc_stats().reuse_sites == 0 || !f.contracts.is_empty() {
        return false;
    }
    // Sized integers narrower than 64 bits need the general translator's range check (E3021).
    let excluded = |ty: &Ty| {
        matches!(ty, Ty::Tuple(elems) if !elems.is_empty()) || ty.narrow_int_range().is_some()
    };
    if excluded(&cfg.return_type)
        || cfg.params.iter().any(|p| excluded(&p.ty))
        || cfg.locals.iter().any(|l| excluded(&l.ty))
        || cfg.temps.iter().any(|t| excluded(&t.ty))
    {
        return false;
    }
    cfg.blocks.iter().all(|bb| {
        let insts_ok = bb.insts.iter().all(|inst| match inst {
            MirInst::StorageLive { .. }
            | MirInst::StorageDead { .. }
            | MirInst::DeferCleanup { .. } => true,
            // Struct `invariant` checks run only in the general translator.
            MirInst::ContractCheck { .. } => false,
            MirInst::Dup { place, .. }
            | MirInst::Drop { place, .. }
            | MirInst::PromoteAtomic { place, .. } => place_ok(place),
            MirInst::Assign { place, rvalue, .. } => {
                matches!(
                    place,
                    MirPlace::Local { .. } | MirPlace::Temp(_) | MirPlace::ReturnSlot
                ) && rvalue_ok(rvalue)
            }
            _ => false,
        });
        let term_ok = match &bb.terminator {
            MirTerminator::Goto { .. }
            | MirTerminator::Unreachable
            | MirTerminator::Return { value: None } => true,
            MirTerminator::Return { value: Some(v) } => operand_ok(v),
            MirTerminator::SwitchReuse { token, .. } => operand_ok(token),
            MirTerminator::SwitchBool { cond, .. } => operand_ok(cond),
            _ => false,
        };
        insts_ok && term_ok
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_native_cfg_fn<M: Module>(
    module: &mut M,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    func_id: FuncId,
    mir_fn: &MirFn,
    meta: &ProgramMeta<'_>,
    rt_funcs: &RtFuncs,
    traps: &mut TrapTable,
    string_src: StringSource<'_>,
    ptr_ty: Type,
) -> Result<(), String> {
    if mir_fn.sig.is_async {
        let cfg = &mir_fn.cfg;
        let mut poll_sig = module.make_signature();
        poll_sig.params.push(AbiParam::new(ptr_ty));
        poll_sig.returns.push(AbiParam::new(types::I64));
        let poll = module
            .declare_anonymous_function(&poll_sig)
            .map_err(|e| e.to_string())?;
        compile_native_cfg_body(
            module,
            ctx,
            builder_ctx,
            poll,
            cfg,
            meta,
            rt_funcs,
            traps,
            string_src,
            ptr_ty,
            true,
        )?;

        ctx.clear();
        ctx.func.signature = module.make_signature();
        for param in &mir_fn.sig.params {
            ctx.func
                .signature
                .params
                .push(AbiParam::new(clif_val_ty(&param.ty)));
        }
        ctx.func
            .signature
            .returns
            .push(AbiParam::new(clif_val_ty(&mir_fn.sig.return_type)));
        let run_idx = avocet_rt::core_fn_index("avocet_task_run").expect("task run is declared");
        let run = module.declare_func_in_func(rt_funcs.core[run_idx], &mut ctx.func);
        let poll = module.declare_func_in_func(poll, &mut ctx.func);
        let mut builder = FunctionBuilder::new(&mut ctx.func, builder_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let frame_size = 8 * (2 + cfg.locals.len() + cfg.temps.len());
        let slot = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            u32::try_from(frame_size).map_err(|_| "async frame is too large")?,
            3,
        ));
        let zero = builder.ins().iconst(types::I64, 0);
        for offset in (0..frame_size).step_by(8) {
            builder.ins().stack_store(zero, slot, offset as i32);
        }
        let args = builder.block_params(entry).to_vec();
        for (param, arg) in cfg.params.iter().zip(args) {
            let index = cfg
                .locals
                .iter()
                .position(|local| local.id == param.local)
                .ok_or("missing async parameter slot")?;
            builder
                .ins()
                .stack_store(arg, slot, frame_var_offset(index as u32));
        }
        let addr = builder.ins().stack_addr(ptr_ty, slot, 0);
        let poll_addr = builder.ins().func_addr(ptr_ty, poll);
        let call = builder.ins().call(run, &[poll_addr, addr]);
        let completed = builder.inst_results(call)[0];
        let result = builder.ins().stack_load(types::I64, slot, 0);
        let result = builder.ins().select(completed, result, zero);
        builder.ins().return_(&[result]);
        builder.seal_all_blocks();
        builder.finalize();
        return module
            .define_function(func_id, ctx)
            .map_err(|e| e.to_string());
    }
    compile_native_cfg_body(
        module,
        ctx,
        builder_ctx,
        func_id,
        &mir_fn.cfg,
        meta,
        rt_funcs,
        traps,
        string_src,
        ptr_ty,
        false,
    )
}

// The frame starts with the result and the resume state, followed by locals and temporaries.
fn frame_var_offset(index: u32) -> i32 {
    16 + (index as i32) * 8
}

/// Emits one CFG body (a function or an inline `test`) with native ownership lowering.
#[allow(clippy::too_many_arguments)]
fn compile_native_cfg_body<M: Module>(
    module: &mut M,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    func_id: FuncId,
    cfg: &MirCfgBody,
    meta: &ProgramMeta<'_>,
    rt_funcs: &RtFuncs,
    traps: &mut TrapTable,
    mut string_src: StringSource<'_>,
    ptr_ty: Type,
    polling: bool,
) -> Result<(), String> {
    let mut spawn_adapters = HashMap::new();
    let mut closure_adapters = HashMap::new();
    for inst in cfg.blocks.iter().flat_map(|bb| &bb.insts) {
        if let MirInst::Assign {
            place,
            rvalue: MirRvalue::Call { callee, args },
            ..
        } = inst
            && let Some(target) = jit_values::closure_target(callee)
            && !closure_adapters.contains_key(callee)
        {
            let (id, _) = meta
                .cfg_callees
                .get(target)
                .ok_or("missing native closure body")?;
            let ty = jit_ownership::cfg_place_ty(cfg, meta, place).ok_or("closure has no type")?;
            let captures = args
                .iter()
                .map(|arg| {
                    let MirOperand::Place(place) = &arg.operand else {
                        return None;
                    };
                    jit_ownership::cfg_place_ty(cfg, meta, place)
                })
                .collect::<Option<Vec<_>>>()
                .ok_or("closure capture has no type")?;
            closure_adapters.insert(
                callee.clone(),
                jit_values::compile_adapter(
                    module,
                    rt_funcs,
                    *id,
                    &ty,
                    &captures,
                    meta.fn_ids
                        .iter()
                        .position(|candidate| *candidate == Some(*id))
                        .and_then(|index| meta.owned_params.get(index))
                        .map_or(&[], Vec::as_slice),
                )?,
            );
        }
        let (MirInst::Assign {
            rvalue: MirRvalue::Call { callee, args },
            ..
        }
        | MirInst::Eval {
            rvalue: MirRvalue::Call { callee, args },
            ..
        }) = inst
        else {
            continue;
        };
        let Some(("spawn" | "timeout", target)) = jit_task::closure_call(callee) else {
            continue;
        };
        if !spawn_adapters.contains_key(callee) {
            let captures = args
                .iter()
                .skip(1)
                .map(|arg| {
                    match &arg.operand {
                        MirOperand::Place(place) => jit_ownership::cfg_place_ty(cfg, meta, place),
                        _ => None,
                    }
                    .ok_or("spawn capture has no typed slot")
                })
                .collect::<Result<Vec<_>, _>>()?;
            let (target_id, result_ty) = meta
                .cfg_callees
                .get(target)
                .ok_or("missing native spawn body")?;
            let adapters = jit_task::compile_adapters(
                module,
                *target_id,
                result_ty,
                &captures,
                meta,
                rt_funcs,
                traps,
                string_src.reborrow(),
                ptr_ty,
            )?;
            spawn_adapters.insert(callee.clone(), adapters);
        }
    }
    let ret_clif_ty = clif_val_ty(&cfg.return_type);
    // A failed `assert` names its test, like the tree translator's assertion traps. The trap
    // operands are registered up front, keyed by instruction address, because calls borrow
    // the trap table while the body is emitted.
    let assert_owner = cfg
        .name
        .strip_prefix("test \"")
        .and_then(|name| name.strip_suffix('"'))
        .unwrap_or("<function>");
    let is_aot_src = matches!(string_src, StringSource::Aot(_));
    let mut assert_traps: HashMap<*const MirInst, i64> = HashMap::new();
    // Sized integer arithmetic and conversions: the trap operand and the type's range.
    let mut narrow_checks: HashMap<*const MirInst, (i64, i64, i64)> = HashMap::new();
    // A violated `invariant` names the struct literal that built the value, like the tree
    // translator's `construct` traps.
    let mut invariant_checks: HashMap<
        *const MirInst,
        (i64, &HirStruct, &avocet_hir::HirInvariant),
    > = HashMap::new();
    let mut struct_sites: HashMap<String, ByteSpan> = HashMap::new();
    for inst in cfg.blocks.iter().flat_map(|bb| &bb.insts) {
        if let MirInst::Assign {
            place,
            rvalue: MirRvalue::StructInit { .. } | MirRvalue::StackStructInit { .. },
            span,
        } = inst
        {
            struct_sites.insert(place.to_string(), *span);
        }
        if let MirInst::ContractCheck {
            kind:
                avocet_mir::ContractCheckKind::Invariant {
                    struct_name,
                    phase:
                        phase @ (avocet_mir::InvariantPhase::Construct
                        | avocet_mir::InvariantPhase::FieldAssign),
                },
            target: Some(target),
            site,
            span,
            ..
        } = inst
        {
            let def = meta
                .struct_by_name
                .get(struct_name)
                .and_then(|&idx| meta.structs.get(idx))
                .ok_or_else(|| format!("unknown struct '{struct_name}' in invariant"))?;
            let inv = def
                .invariants
                .iter()
                .find(|inv| inv.span == *span)
                .ok_or_else(|| format!("unknown invariant of '{struct_name}'"))?;
            // A field assignment names its target, as the tree translator's `field_assign` traps.
            let (site, phase) = if *phase == avocet_mir::InvariantPhase::FieldAssign {
                (site.unwrap_or(*span), "field_assign")
            } else {
                (
                    site.or_else(|| struct_sites.get(target).copied())
                        .unwrap_or(*span),
                    "construct",
                )
            };
            let trap_id = traps.register_invariant(
                def.name.clone(),
                inv.raw_text.clone(),
                inv.span,
                site,
                phase.to_string(),
            );
            let operand = if is_aot_src {
                traps.aot_operand(trap_id)
            } else {
                i64::from(trap_id)
            };
            invariant_checks.insert(inst as *const MirInst, (operand, def, inv));
        }
        if let MirInst::ContractCheck {
            kind: avocet_mir::ContractCheckKind::Assert,
            message,
            span,
            ..
        } = inst
        {
            let trap_id =
                traps.register_assertion(assert_owner.to_string(), *span, message.clone());
            let operand = if is_aot_src {
                traps.aot_operand(trap_id)
            } else {
                i64::from(trap_id)
            };
            assert_traps.insert(inst as *const MirInst, operand);
        }
        // A conversion to a sized integer narrower than 64 bits (`u8(n)`, also inserted after
        // narrow arithmetic by `check_narrow_results`) and a compound assignment to a narrow
        // struct field raise `E3021` for a value outside the type's range.
        let checked: Option<(Ty, ByteSpan)> = match inst {
            MirInst::Assign {
                rvalue: MirRvalue::Call { callee, .. },
                span,
                ..
            } => Ty::from_primitive_name(callee).map(|ty| (ty, *span)),
            MirInst::CompoundAssign { place, span, .. } => {
                jit_ownership::cfg_place_ty(cfg, meta, place).map(|ty| (ty, *span))
            }
            _ => None,
        };
        if let Some((ty, span)) = checked
            && let Some((min, max)) = ty.narrow_int_range()
        {
            let trap_id = traps.register_integer_overflow(span, ty.to_string());
            let operand = if is_aot_src {
                traps.aot_operand(trap_id)
            } else {
                i64::from(trap_id)
            };
            narrow_checks.insert(inst as *const MirInst, (operand, min, max));
        }
    }

    ctx.clear();
    ctx.func.signature = module.make_signature();
    if polling {
        ctx.func.signature.params.push(AbiParam::new(ptr_ty));
    } else {
        for p in &cfg.params {
            let param_ty = if p.is_mut { ptr_ty } else { clif_val_ty(&p.ty) };
            ctx.func.signature.params.push(AbiParam::new(param_ty));
        }
    }
    ctx.func.signature.returns.push(AbiParam::new(ret_clif_ty));

    let rt = rt_funcs.import_into(module, &mut ctx.func);
    let is_aot = matches!(string_src, StringSource::Aot(_));
    let mut local_strings = string_src.bind_in_func(module, &mut ctx.func);
    let mut struct_scanners = HashMap::new();
    // Tuples with `str` elements: a child scanner per tuple type. Lists of tuples or records
    // release each element with its box scanner (`None`: no heap children).
    let mut tuple_scanners: HashMap<String, FuncRef> = HashMap::new();
    let mut list_elems: HashMap<String, (i64, Option<FuncRef>)> = HashMap::new();
    for inst in cfg.blocks.iter().flat_map(|bb| &bb.insts) {
        let MirInst::Drop { ty, .. } = inst else {
            continue;
        };
        match ty {
            Ty::Tuple(elems)
                if jit_ownership::tuple_needs_scanner(elems)
                    && !tuple_scanners.contains_key(&ty.to_string()) =>
            {
                let id = jit_ownership::compile_tuple_scanner(module, rt_funcs, elems, ptr_ty)?;
                tuple_scanners.insert(
                    ty.to_string(),
                    module.declare_func_in_func(id, &mut ctx.func),
                );
            }
            Ty::List(elem) if !list_elems.contains_key(&ty.to_string()) => {
                let layout = match elem.as_ref() {
                    Ty::Tuple(tys) => {
                        let scan = if jit_ownership::tuple_needs_scanner(tys) {
                            Some(jit_ownership::compile_tuple_scanner(
                                module, rt_funcs, tys, ptr_ty,
                            )?)
                        } else {
                            None
                        };
                        Some(((tys.len() * 8) as i64, scan))
                    }
                    // `Some`/`Ok`/`Err` boxes are one tag and one payload slot.
                    tagged @ (Ty::Optional(_) | Ty::Result { .. })
                        if !jit_ffi::is_niche_optional(tagged)
                            && jit_ownership::tagged_variants(meta, tagged).is_some() =>
                    {
                        let scan = jit_ownership::compile_tagged_scanner(
                            module, rt_funcs, meta, tagged, ptr_ty,
                        )?;
                        Some((16, scan))
                    }
                    other => match meta.struct_def(other) {
                        Some(def) => {
                            let scan = if def.fields.iter().any(|f| avocet_mir::needs_rc(&f.ty)) {
                                Some(
                                    compile_record_scanners(module, rt_funcs, meta, def, ptr_ty)?.0,
                                )
                            } else {
                                None
                            };
                            Some((meta.struct_payload_size(&def.name) as i64, scan))
                        }
                        None => None,
                    },
                };
                if let Some((size, scan)) = layout {
                    let scan = scan.map(|id| module.declare_func_in_func(id, &mut ctx.func));
                    list_elems.insert(ty.to_string(), (size, scan));
                }
            }
            _ => {}
        }
    }
    // Records released through their scanners: the types of `drop`s, and optional records,
    // whose boxes `unwrap_try` releases. A reused record's heap fields were released when it
    // was reused (see `MirRvalue::DropReuse`).
    let drop_types: Vec<&Ty> = cfg
        .blocks
        .iter()
        .flat_map(|bb| &bb.insts)
        .filter_map(|inst| match inst {
            MirInst::Drop { ty, .. } => Some(ty),
            _ => None,
        })
        .chain(
            cfg.locals
                .iter()
                .map(|l| &l.ty)
                .chain(cfg.temps.iter().map(|t| &t.ty))
                .filter(|ty| matches!(ty, Ty::Optional(_))),
        )
        // The optional record fields a reused record releases (`next: Node?`).
        .chain(
            cfg.blocks
                .iter()
                .flat_map(|bb| &bb.insts)
                .filter_map(|inst| match inst {
                    MirInst::Assign {
                        rvalue: MirRvalue::DropReuse { type_name, .. },
                        ..
                    } => meta.struct_by_name.get(type_name.as_str()),
                    _ => None,
                })
                .flat_map(|&id| &meta.structs[id].fields)
                .map(|f| &f.ty)
                .filter(|ty| matches!(ty, Ty::Optional(_))),
        )
        .collect();
    for ty in drop_types {
        let Some(s) = meta.struct_def(optional_inner(ty)) else {
            continue;
        };
        if (matches!(ty, Ty::Optional(_)) || s.fields.iter().any(|f| avocet_mir::needs_rc(&f.ty)))
            && !struct_scanners.contains_key(&s.name)
        {
            let (record, optional) = compile_record_scanners(module, rt_funcs, meta, s, ptr_ty)?;
            struct_scanners.insert(
                s.name.clone(),
                (
                    module.declare_func_in_func(record, &mut ctx.func),
                    module.declare_func_in_func(optional, &mut ctx.func),
                ),
            );
        }
    }
    // Optional, `Result` and leaf enum boxes: payload layout and child scanner per type.
    type TaggedLayout = (
        Option<FuncRef>,
        Vec<(i64, Vec<jit_ownership::Payload>)>,
        bool,
    );
    let mut tagged_layouts: HashMap<String, TaggedLayout> = HashMap::new();
    for ty in cfg
        .locals
        .iter()
        .map(|l| &l.ty)
        .chain(cfg.temps.iter().map(|t| &t.ty))
        .chain(std::iter::once(&cfg.return_type))
    {
        let key = ty.to_string();
        if tagged_layouts.contains_key(&key) {
            continue;
        }
        let Some(variants) = jit_ownership::tagged_variants(meta, ty) else {
            continue;
        };
        let scanner = jit_ownership::compile_tagged_scanner(module, rt_funcs, meta, ty, ptr_ty)?
            .map(|id| module.declare_func_in_func(id, &mut ctx.func));
        tagged_layouts.insert(key, (scanner, variants, matches!(ty, Ty::Named { .. })));
    }
    let mut callee_refs: HashMap<String, FuncRef> = HashMap::new();
    let mut core_refs: HashMap<&'static str, FuncRef> = HashMap::new();
    let mut callback_bridges = HashMap::new();
    let closure_refs: HashMap<_, _> = closure_adapters
        .into_iter()
        .map(|(name, id)| (name, module.declare_func_in_func(id, &mut ctx.func)))
        .collect();
    let spawn_refs: HashMap<_, _> = spawn_adapters
        .into_iter()
        .map(|(name, (poll, cleanup))| {
            (
                name,
                (
                    module.declare_func_in_func(poll, &mut ctx.func),
                    module.declare_func_in_func(cleanup, &mut ctx.func),
                ),
            )
        })
        .collect();
    for symbol in [
        "avocet_py_object_drop",
        "avocet_invoke_i64_callback",
        "avocet_py_error_drop",
        "avocet_map_new",
        "avocet_map_insert",
        "avocet_map_get",
        "avocet_map_len",
        "avocet_map_drop",
        "avocet_json_encode",
        "avocet_json_decode",
        "avocet_http_get_json",
        "avocet_net_drop",
        "avocet_db_drop",
        "avocet_tensor_drop",
        "avocet_list_drop_optional_str_lists",
        "avocet_closure_new",
        "avocet_closure_entry",
        "avocet_closure_drop",
        "avocet_task_scope_enter",
        "avocet_task_scope_close",
        "avocet_task_scope_cancel",
        "avocet_task_spawn_words",
        "avocet_task_await_words",
        "avocet_task_timeout_words",
        "avocet_task_timeout_message",
        "avocet_task_restore_trap",
        "avocet_promote_list",
    ] {
        let index = avocet_rt::core_fn_index(symbol).unwrap();
        core_refs.insert(
            symbol,
            module.declare_func_in_func(rt_funcs.core[index], &mut ctx.func),
        );
    }
    let list_eq = {
        let idx = avocet_rt::core_fn_index("avocet_list_eq")
            .ok_or("runtime symbol 'avocet_list_eq' is not in CORE_FNS")?;
        module.declare_func_in_func(rt_funcs.core[idx], &mut ctx.func)
    };
    let cow = jit_cow::CowRefs::from_core(|symbol| {
        let idx = avocet_rt::core_fn_index(symbol)?;
        Some(module.declare_func_in_func(rt_funcs.core[idx], &mut ctx.func))
    })?;
    for inst in cfg.blocks.iter().flat_map(|bb| &bb.insts) {
        let (MirInst::Assign {
            rvalue: MirRvalue::Call { callee, args },
            ..
        }
        | MirInst::Eval {
            rvalue: MirRvalue::Call { callee, args },
            ..
        }) = inst
        else {
            continue;
        };
        let (normalized, _) = jit_ownership::native_call_parts(cfg, meta, callee, args);
        if args.len() == 2
            && let Some((namespace, name)) = avocet_ffi::split_foreign_callee(callee)
            && let Some((id, signature)) = meta
                .foreign_fns
                .get(&(namespace.to_string(), name.to_string()))
            && signature.is_i64_callback_bridge()
        {
            callback_bridges.insert(
                callee.clone(),
                module.declare_func_in_func(*id, &mut ctx.func),
            );
            continue;
        }
        if let Some(("scope", target)) = jit_task::closure_call(callee) {
            let &(id, _) = meta
                .cfg_callees
                .get(target)
                .ok_or("missing native scope body")?;
            callee_refs.insert(
                target.to_string(),
                module.declare_func_in_func(id, &mut ctx.func),
            );
            continue;
        }
        let symbols: Vec<&'static str> = if normalized == "task.is_cancelled" {
            vec!["avocet_task_current_cancelled"]
        } else if let Some(method) = normalized.strip_prefix('.') {
            jit_ownership::CORE_RECEIVERS
                .iter()
                .filter_map(|recv| jit_ownership::native_method(recv, method))
                .filter_map(|(kind, ..)| kind.symbol())
                .collect()
        } else {
            jit_ownership::native_sys_call(&normalized)
                .and_then(|op| op.symbol())
                .into_iter()
                .collect()
        };
        if normalized.starts_with('.') || !symbols.is_empty() {
            for symbol in symbols {
                if !core_refs.contains_key(symbol) {
                    let idx = avocet_rt::core_fn_index(symbol)
                        .ok_or_else(|| format!("runtime symbol '{symbol}' is not in CORE_FNS"))?;
                    let id = rt_funcs.core[idx];
                    core_refs.insert(symbol, module.declare_func_in_func(id, &mut ctx.func));
                }
            }
        } else if let Some(&(id, _)) = meta.cfg_callees.get(&normalized)
            && !callee_refs.contains_key(&normalized)
        {
            let func_ref = module.declare_func_in_func(id, &mut ctx.func);
            callee_refs.insert(normalized, func_ref);
        }
    }

    // A native pool records how it releases its values: `(kind, size, scanner)` per value type
    // (see `avocet_arena_new_owned`).
    let mut pool_layouts: HashMap<String, (i64, i64, Option<FuncRef>)> = HashMap::new();
    let pool_types = cfg
        .locals
        .iter()
        .map(|l| &l.ty)
        .chain(cfg.temps.iter().map(|t| &t.ty))
        .chain(cfg.params.iter().map(|p| &p.ty));
    let mut uses_pools = false;
    for ty in pool_types {
        let Some(elem) = jit_ownership::pool_elem(ty) else {
            continue;
        };
        uses_pools = true;
        if pool_layouts.contains_key(&elem.to_string()) {
            continue;
        }
        let layout = if elem == Ty::Str {
            (1, 0, None)
        } else if let Ty::Tuple(tys) = &elem {
            let scan = if jit_ownership::tuple_needs_scanner(tys) {
                Some(jit_ownership::compile_tuple_scanner(
                    module, rt_funcs, tys, ptr_ty,
                )?)
            } else {
                None
            };
            (2, (tys.len() * 8) as i64, scan)
        } else if matches!(elem, Ty::Optional(_) | Ty::Result { .. })
            && !jit_ffi::is_niche_optional(&elem)
            && jit_ownership::tagged_variants(meta, &elem).is_some()
        {
            let scan =
                jit_ownership::compile_tagged_scanner(module, rt_funcs, meta, &elem, ptr_ty)?;
            (2, 16, scan)
        } else if let Some(def) = meta.struct_def(&elem) {
            let scan = if def.fields.iter().any(|f| avocet_mir::needs_rc(&f.ty)) {
                Some(compile_record_scanners(module, rt_funcs, meta, def, ptr_ty)?.0)
            } else {
                None
            };
            (2, meta.struct_payload_size(&def.name) as i64, scan)
        } else {
            (0, 0, None)
        };
        let (kind, size, scan) = layout;
        let scan = scan.map(|id| module.declare_func_in_func(id, &mut ctx.func));
        pool_layouts.insert(elem.to_string(), (kind, size, scan));
    }
    if uses_pools {
        for symbol in [
            "avocet_arena_new_owned",
            "avocet_arena_drop",
            "avocet_arena_set",
            "avocet_arena_contains",
            "avocet_arena_owns",
        ] {
            if !core_refs.contains_key(symbol) {
                let idx = avocet_rt::core_fn_index(symbol)
                    .ok_or_else(|| format!("runtime symbol '{symbol}' is not in CORE_FNS"))?;
                core_refs.insert(
                    symbol,
                    module.declare_func_in_func(rt_funcs.core[idx], &mut ctx.func),
                );
            }
        }
    }

    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, builder_ctx);
        let blocks: Vec<Block> = (0..cfg.blocks.len())
            .map(|_| builder.create_block())
            .collect();
        let entry = if polling {
            builder.create_block()
        } else {
            blocks[0]
        };
        builder.append_block_params_for_function_params(entry);

        // Declare Cranelift variables for locals, temps, and `_ret`.
        let mut next_var = 0u32;
        let mut local_vars: HashMap<usize, (Variable, Type, Ty)> = HashMap::new();
        for l in &cfg.locals {
            let v = Variable::from_u32(next_var);
            next_var += 1;
            let ct = clif_val_ty(&l.ty);
            builder.declare_var(v, ct);
            local_vars.insert(l.id.0, (v, ct, l.ty.clone()));
        }
        let mut temp_vars: HashMap<usize, (Variable, Type, Ty)> = HashMap::new();
        for t in &cfg.temps {
            let v = Variable::from_u32(next_var);
            next_var += 1;
            let ct = clif_val_ty(&t.ty);
            builder.declare_var(v, ct);
            temp_vars.insert(t.id.0, (v, ct, t.ty.clone()));
        }
        let ret_var = Variable::from_u32(next_var);
        builder.declare_var(ret_var, ret_clif_ty);

        // Bind incoming parameters in bb0. A `mut` parameter arrives as the address of the
        // caller's slot: the body works on a copy that every `return` writes back.
        builder.switch_to_block(entry);
        let entry_params: Vec<Value> = builder.block_params(entry).to_vec();
        let frame = polling.then(|| entry_params[0]);
        let mut resume_sites = HashMap::new();
        let reload_frame = |builder: &mut FunctionBuilder<'_>, frame| {
            for index in 0..next_var {
                let value =
                    builder
                        .ins()
                        .load(types::I64, MemFlags::new(), frame, frame_var_offset(index));
                builder.def_var(Variable::from_u32(index), value);
            }
        };
        let mut mut_params: Vec<(Variable, Value)> = Vec::new();
        if let Some(frame) = frame {
            let state = builder.ins().load(types::I64, MemFlags::new(), frame, 8);
            let mut dispatch = Switch::new();
            for (index, inst) in cfg
                .blocks
                .iter()
                .flat_map(|bb| &bb.insts)
                .filter(|inst| {
                    matches!(inst, MirInst::Eval { rvalue: MirRvalue::Call { callee, .. }, .. }
                    if callee == "task.sleep_ms")
                })
                .enumerate()
            {
                let resume = builder.create_block();
                let state = index + 1;
                dispatch.set_entry(state as u128, resume);
                resume_sites.insert(inst as *const MirInst, (state as i64, resume));
            }
            dispatch.emit(&mut builder, state, blocks[0]);
            builder.switch_to_block(blocks[0]);
            reload_frame(&mut builder, frame);
            let zero = builder.ins().iconst(types::I64, 0);
            builder.def_var(ret_var, zero);
        }
        for (idx, p) in cfg.params.iter().enumerate().filter(|_| !polling) {
            if let Some(&(v, ct, _)) = local_vars.get(&p.local.0) {
                if p.is_mut {
                    let value = builder
                        .ins()
                        .load(ct, MemFlags::new(), entry_params[idx], 0);
                    builder.def_var(v, value);
                    mut_params.push((v, entry_params[idx]));
                } else {
                    builder.def_var(v, entry_params[idx]);
                }
            }
        }
        let write_back = |builder: &mut FunctionBuilder<'_>| {
            for &(v, ptr) in &mut_params {
                let value = builder.use_var(v);
                builder.ins().store(MemFlags::new(), value, ptr, 0);
            }
        };

        // `list[index]` of a list value already loaded, such as the field in `r.items[0]`.
        let index_list = |builder: &mut FunctionBuilder<'_>,
                          list: Value,
                          ty: &Ty,
                          index: &MirOperand,
                          local_vars: &HashMap<usize, (Variable, Type, Ty)>,
                          temp_vars: &HashMap<usize, (Variable, Type, Ty)>|
         -> Result<(Value, Ty), String> {
            let Ty::List(elem) = ty else {
                return Err("unsupported CFG list index".to_string());
            };
            let index = match index {
                MirOperand::ConstInt(raw) => {
                    builder.ins().iconst(types::I64, parse_int_literal(raw)?)
                }
                MirOperand::Place(MirPlace::Local { id, .. }) => {
                    builder.use_var(local_vars[&id.0].0)
                }
                MirOperand::Place(MirPlace::Temp(id)) => builder.use_var(temp_vars[&id.0].0),
                other => return Err(format!("unsupported CFG list index {other}")),
            };
            let call = builder.ins().call(rt.list_get, &[list, index]);
            let bits = builder.inst_results(call)[0];
            let value = word_to_value(builder, bits, elem);
            Ok((value, elem.as_ref().clone()))
        };

        // `xs[i]`: out-of-range reads yield 0 on both paths (`avocet_list_get`).
        let eval_index = |builder: &mut FunctionBuilder<'_>,
                          base: &MirPlace,
                          index: &MirOperand,
                          local_vars: &HashMap<usize, (Variable, Type, Ty)>,
                          temp_vars: &HashMap<usize, (Variable, Type, Ty)>|
         -> Result<(Value, Ty), String> {
            let (var, _, ty) = match base {
                MirPlace::Local { id, .. } => &local_vars[&id.0],
                MirPlace::Temp(id) => &temp_vars[&id.0],
                _ => return Err("unsupported CFG list base".to_string()),
            };
            let list = builder.use_var(*var);
            index_list(builder, list, ty, index, local_vars, temp_vars)
        };

        // `r.size.x`, `xs[i].name`: a field at the end of a path of records.
        let eval_field = |builder: &mut FunctionBuilder<'_>,
                          base: &MirPlace,
                          field: &String,
                          local_vars: &HashMap<usize, (Variable, Type, Ty)>,
                          temp_vars: &HashMap<usize, (Variable, Type, Ty)>|
         -> Result<(Value, Ty), String> {
            // `r.size.x`: load each record on the path from the root binding.
            let mut path = Vec::new();
            let mut root = base;
            while let MirPlace::Field { base, field } = root {
                path.push(field.as_str());
                root = base.as_ref();
            }
            let (mut base_ptr, mut base_ty) = match root {
                MirPlace::Local { id, .. } => {
                    let (v, _, ref ty) = local_vars[&id.0];
                    (builder.use_var(v), ty.clone())
                }
                MirPlace::Temp(tid) => {
                    let (v, _, ref ty) = temp_vars[&tid.0];
                    (builder.use_var(v), ty.clone())
                }
                // `xs[i].name`: a field of a record element.
                MirPlace::Index { base, index } => {
                    eval_index(builder, base.as_ref(), index, local_vars, temp_vars)?
                }
                other => {
                    return Err(format!("unsupported CFG field base: {other}"));
                }
            };
            for step in path.into_iter().rev() {
                let sname = target_type_name(&base_ty);
                let (idx, fty) = meta
                    .struct_field_index(&sname, step)
                    .ok_or_else(|| format!("unknown field '{sname}.{step}' in CFG"))?;
                base_ptr = builder
                    .ins()
                    .load(ptr_ty, MemFlags::new(), base_ptr, (idx * 8) as i32);
                base_ty = fty.clone();
            }
            let sname = target_type_name(&base_ty);
            // `Id<T>` packs `(generation << 32) | index`.
            if jit_ownership::arena_id(&base_ty) {
                let val = match field.as_str() {
                    "index" => builder.ins().band_imm(base_ptr, 0xffff_ffff),
                    "generation" => builder.ins().ushr_imm(base_ptr, 32),
                    other => return Err(format!("unknown arena handle field '{other}'")),
                };
                return Ok((val, Ty::I64));
            }
            if field == "len" {
                let function = match base_ty {
                    Ty::Str => Some(rt.str_len),
                    Ty::List(_) => Some(rt.list_len),
                    Ty::Map { .. } => Some(core_refs["avocet_map_len"]),
                    _ => None,
                };
                if let Some(function) = function {
                    let call = builder.ins().call(function, &[base_ptr]);
                    return Ok((builder.inst_results(call)[0], Ty::I64));
                }
            }
            if let Ty::Tuple(elems) = &base_ty
                && let Some(ety) = field
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| elems.get(i).map(|ety| (i, ety)))
            {
                let (index, ety) = ety;
                let val = builder.ins().load(
                    clif_val_ty(ety),
                    MemFlags::new(),
                    base_ptr,
                    (index * 8) as i32,
                );
                return Ok((val, ety.clone()));
            }
            let (fidx, fty) = meta
                .struct_field_index(&sname, field)
                .ok_or_else(|| format!("unknown field '{sname}.{field}' in FBIP"))?;
            let offset = (fidx * 8) as i32;
            let val = builder
                .ins()
                .load(clif_val_ty(fty), MemFlags::new(), base_ptr, offset);
            Ok((val, fty.clone()))
        };

        let eval_place = |builder: &mut FunctionBuilder<'_>,
                          place: &MirPlace,
                          local_vars: &HashMap<usize, (Variable, Type, Ty)>,
                          temp_vars: &HashMap<usize, (Variable, Type, Ty)>|
         -> Result<(Value, Ty), String> {
            match place {
                MirPlace::Local { id, .. } => {
                    let (v, _, ref ty) = local_vars[&id.0];
                    Ok((builder.use_var(v), ty.clone()))
                }
                MirPlace::Temp(tid) => {
                    let (v, _, ref ty) = temp_vars[&tid.0];
                    Ok((builder.use_var(v), ty.clone()))
                }
                MirPlace::ReturnSlot => Ok((builder.use_var(ret_var), cfg.return_type.clone())),
                MirPlace::Field { base, field } => {
                    eval_field(builder, base, field, local_vars, temp_vars)
                }
                // `r.items[i]`: an element of a list field.
                MirPlace::Index { base, index } => match base.as_ref() {
                    MirPlace::Field {
                        base: record,
                        field,
                    } => {
                        let (list, ty) = eval_field(builder, record, field, local_vars, temp_vars)?;
                        index_list(builder, list, &ty, index, local_vars, temp_vars)
                    }
                    // `xss[i][j]`: an element of an inner list.
                    MirPlace::Index {
                        base: outer,
                        index: outer_index,
                    } => {
                        let (list, ty) =
                            eval_index(builder, outer, outer_index, local_vars, temp_vars)?;
                        index_list(builder, list, &ty, index, local_vars, temp_vars)
                    }
                    _ => eval_index(builder, base, index, local_vars, temp_vars),
                },
            }
        };

        let eval_op = |builder: &mut FunctionBuilder<'_>,
                       op: &MirOperand,
                       strings: &mut LocalStringSource<'_>,
                       local_vars: &HashMap<usize, (Variable, Type, Ty)>,
                       temp_vars: &HashMap<usize, (Variable, Type, Ty)>|
         -> Result<(Value, Ty), String> {
            match op {
                MirOperand::Place(p) => eval_place(builder, p, local_vars, temp_vars),
                MirOperand::ConstInt(s) => Ok((
                    builder.ins().iconst(types::I64, parse_int_literal(s)?),
                    Ty::I64,
                )),
                MirOperand::ConstFloat(s) => {
                    Ok((builder.ins().f64const(parse_float_literal(s)?), Ty::F64))
                }
                MirOperand::ConstBool(b) => {
                    Ok((builder.ins().iconst(types::I64, i64::from(*b)), Ty::Bool))
                }
                MirOperand::ConstNone | MirOperand::ConstUnit => {
                    Ok((builder.ins().iconst(types::I64, 0), Ty::I64))
                }
                MirOperand::ConstStr(s) => {
                    Ok((strings.emit_static_string(builder, ptr_ty, s)?, Ty::Str))
                }
                // Only reaches here as the owned argument of `Some`/`Ok`/`Err`.
                MirOperand::EnumVariant { name, .. } => {
                    let (enum_name, variant) = name
                        .rsplit_once('.')
                        .ok_or_else(|| format!("malformed enum variant '{name}'"))?;
                    let (tag, _) = meta
                        .enum_variant_tag(None, enum_name, variant)
                        .ok_or_else(|| format!("unknown enum variant '{name}'"))?;
                    let tag = builder.ins().iconst(types::I64, tag);
                    let arity = builder.ins().iconst(types::I64, 0);
                    let call = builder.ins().call(rt.tagged_alloc, &[tag, arity]);
                    let ty = Ty::Named {
                        name: enum_name.to_string(),
                        args: Vec::new(),
                    };
                    Ok((builder.inst_results(call)[0], ty))
                }
                other => Err(format!("unsupported operand in FBIP CFG: {other}")),
            }
        };

        // Releases one reference to a tagged box; returns `false` if `ty` is not a tagged type.
        let emit_tagged_drop = |builder: &mut FunctionBuilder<'_>, val: Value, ty: &Ty| {
            let Some((scanner, variants, is_enum)) = tagged_layouts.get(&ty.to_string()) else {
                return false;
            };
            let size = jit_ownership::emit_tagged_size(builder, variants, *is_enum, val);
            let align = builder.ins().iconst(types::I64, 8);
            match scanner {
                Some(scanner) => {
                    let scanner = builder.ins().func_addr(ptr_ty, *scanner);
                    builder
                        .ins()
                        .call(rt.drop_deferred, &[val, size, align, scanner]);
                }
                None => {
                    builder.ins().call(rt.drop, &[val, size, align]);
                }
            }
            true
        };

        // Releases one reference to `val`, a heap value of type `ty`, through its layout.
        let emit_value_drop = |builder: &mut FunctionBuilder<'_>, val: Value, ty: &Ty| {
            if let Some(symbol) = jit_values::drop_symbol(ty) {
                builder.ins().call(core_refs[symbol], &[val]);
                return;
            }
            if jit_ownership::pool_elem(ty).is_some() {
                let drop = core_refs["avocet_arena_drop"];
                builder.ins().call(drop, &[val]);
                return;
            }
            if emit_tagged_drop(builder, val, ty) {
                return;
            }
            if let Some(&(size, scan)) = list_elems.get(&ty.to_string()) {
                let size = builder.ins().iconst(types::I64, size);
                let scan = match scan {
                    Some(scan) => builder.ins().func_addr(ptr_ty, scan),
                    None => builder.ins().iconst(ptr_ty, 0),
                };
                builder.ins().call(rt.list_drop_boxed, &[val, size, scan]);
                return;
            }
            // `[[i64]]` / `[[str]]`: each inner list loses the outer list's reference.
            if let Ty::List(elem) = ty
                && let Ty::List(inner) = elem.as_ref()
            {
                let strings = builder
                    .ins()
                    .iconst(types::I8, i64::from(**inner == Ty::Str));
                builder.ins().call(rt.list_drop_lists, &[val, strings]);
                return;
            }
            if *ty == Ty::Str || matches!(ty, Ty::List(_)) {
                let drop = match ty {
                    Ty::Str => rt.str_drop,
                    Ty::List(elem) if **elem == Ty::Str => rt.list_drop_str,
                    _ => rt.list_drop,
                };
                builder.ins().call(drop, &[val]);
                return;
            }
            if let Ty::Tuple(elems) = ty {
                let sz_v = builder.ins().iconst(types::I64, (elems.len() * 8) as i64);
                let al_v = builder.ins().iconst(types::I64, 8);
                if let Some(&scanner) = tuple_scanners.get(&ty.to_string()) {
                    let scanner = builder.ins().func_addr(ptr_ty, scanner);
                    builder
                        .ins()
                        .call(rt.drop_deferred, &[val, sz_v, al_v, scanner]);
                } else {
                    builder.ins().call(rt.drop, &[val, sz_v, al_v]);
                }
                return;
            }
            let name = target_type_name(optional_inner(ty));
            let is_optional = matches!(ty, Ty::Optional(_));
            let size = if is_optional {
                16
            } else {
                meta.struct_payload_size(&name)
            } as i64;
            let sz_v = builder.ins().iconst(types::I64, size);
            let al_v = builder.ins().iconst(types::I64, 8);
            if let Some(&(record, optional)) = struct_scanners.get(&name) {
                let scanner = if is_optional { optional } else { record };
                let scanner = builder.ins().func_addr(ptr_ty, scanner);
                builder
                    .ins()
                    .call(rt.drop_deferred, &[val, sz_v, al_v, scanner]);
            } else {
                builder.ins().call(rt.drop, &[val, sz_v, al_v]);
            }
        };

        // MVS copy-on-write: before an in-place update writes into the record, tuple, list or
        // pool in `place`, a shared one is replaced by a copy of its own
        // (`avocet_mir::uniqueness`).
        let emit_make_unique = |builder: &mut FunctionBuilder<'_>,
                                place: &MirPlace,
                                local_vars: &HashMap<usize, (Variable, Type, Ty)>,
                                temp_vars: &HashMap<usize, (Variable, Type, Ty)>|
         -> Result<(), String> {
            let (old, ty) = eval_place(builder, place, local_vars, temp_vars)?;
            let (_, done) = jit_cow::branch_if_shared(builder, old);
            let copy = jit_cow::copy_value(builder, &rt, &cow, meta, old, &ty)?;
            emit_value_drop(builder, old, &ty);
            match place {
                MirPlace::Local { id, .. } => builder.def_var(local_vars[&id.0].0, copy),
                MirPlace::Temp(id) => builder.def_var(temp_vars[&id.0].0, copy),
                MirPlace::Field { base, field } => {
                    let (record, record_ty) = eval_place(builder, base, local_vars, temp_vars)?;
                    let index = match &record_ty {
                        Ty::Tuple(_) => field.parse::<usize>().ok(),
                        _ => meta
                            .struct_field_index(&target_type_name(&record_ty), field)
                            .map(|(i, _)| i),
                    }
                    .ok_or_else(|| format!("unknown field '{field}' of {record_ty}"))?;
                    builder
                        .ins()
                        .store(MemFlags::new(), copy, record, (index * 8) as i32);
                }
                MirPlace::Index { base, index } => {
                    let (list, _) = eval_place(builder, base, local_vars, temp_vars)?;
                    let index = match index.as_ref() {
                        MirOperand::ConstInt(raw) => {
                            builder.ins().iconst(types::I64, parse_int_literal(raw)?)
                        }
                        MirOperand::Place(p) => eval_place(builder, p, local_vars, temp_vars)?.0,
                        other => return Err(format!("unsupported copy-on-write index {other}")),
                    };
                    builder.ins().call(rt.list_set, &[list, index, copy]);
                }
                MirPlace::ReturnSlot => {
                    return Err("copy-on-write of the return slot".to_string());
                }
            }
            builder.ins().jump(done, &[]);
            builder.switch_to_block(done);
            Ok(())
        };

        // Callees borrow or consume heap arguments and return an owned result. Perceus has
        // already inserted the `dup`/`drop` instructions for each argument's mode.
        // In the JIT a callee reports a contract violation through the trap state; unwind
        // like the tree translator does, leaving teardown to reclaim the live values.
        let mut emit_call = |builder: &mut FunctionBuilder<'_>,
                             strings: &mut LocalStringSource<'_>,
                             callee: &str,
                             args: &[(Value, Ty)],
                             result_ty: &Ty,
                             span: ByteSpan|
         -> Result<Value, String> {
            if let Some((module, path)) = jit_py::module_call(callee) {
                let attr = path.strip_prefix('.');
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    (args.len().max(1) * 8) as u32,
                    3,
                ));
                for (index, (value, ty)) in args.iter().enumerate() {
                    let kind = builder.ins().iconst(types::I64, jit_py::py_kind(ty));
                    let value = float_to_word(builder, *value);
                    let arg = builder.ins().call(rt.py_arg, &[value, kind]);
                    let arg = builder.inst_results(arg)[0];
                    builder.ins().stack_store(arg, slot, (index * 8) as i32);
                }
                let args_ptr = builder.ins().stack_addr(ptr_ty, slot, 0);
                let module = strings.emit_static_string(builder, ptr_ty, module)?;
                let path = strings.emit_static_string(builder, ptr_ty, attr.unwrap_or(path))?;
                let len = builder.ins().iconst(
                    types::I64,
                    if attr.is_some() {
                        -1
                    } else {
                        args.len() as i64
                    },
                );
                let kind = builder
                    .ins()
                    .iconst(types::I64, jit_py::py_kind(jit_py::result_ok(result_ty)));
                let call = builder
                    .ins()
                    .call(rt.py_call, &[module, path, args_ptr, len, kind]);
                return Ok(builder.inst_results(call)[0]);
            }
            if let Some((receiver, ty)) = args.first()
                && let Some((symbol, kind)) = jit_py::method(ty, callee)
            {
                let func = match symbol {
                    "avocet_py_err_type" => rt.py_err_type,
                    "avocet_py_err_message" => rt.py_err_message,
                    "avocet_py_getattr" => rt.py_getattr,
                    "avocet_py_len" => rt.py_len,
                    _ => rt.py_convert,
                };
                let mut values = vec![*receiver];
                if let Some(kind) = kind {
                    values.push(builder.ins().iconst(types::I64, kind));
                } else {
                    values.extend(args.iter().skip(1).map(|(v, _)| *v));
                }
                let call = builder.ins().call(func, &values);
                return Ok(builder.inst_results(call)[0]);
            }
            if matches!(callee, "py.available" | "py.free_threaded" | "py.version") {
                let func = match callee {
                    "py.available" => rt.py_available,
                    "py.free_threaded" => rt.py_free_threaded,
                    _ => rt.py_version,
                };
                let call = builder.ins().call(func, &[]);
                let result = builder.inst_results(call)[0];
                return Ok(if callee == "py.version" {
                    result
                } else {
                    builder.ins().uextend(types::I64, result)
                });
            }
            if matches!(callee, "py.as_buffer" | "py.as_writable_buffer") {
                let [(arg, _), (kind, _)] = args else {
                    return Err("invalid Python buffer arguments".into());
                };
                let func = if callee == "py.as_buffer" {
                    rt.py_as_buffer
                } else {
                    rt.py_as_writable_buffer
                };
                let call = builder.ins().call(func, &[*arg, *kind]);
                return Ok(builder.inst_results(call)[0]);
            }
            if matches!(
                callee,
                "py.to_dlpack" | "py.from_dlpack" | "py.dlpack_to_list"
            ) {
                let [(arg, ty)] = args else {
                    return Err("invalid Python buffer argument".into());
                };
                let func = match callee {
                    "py.to_dlpack" => rt.py_to_dlpack,
                    "py.from_dlpack" => rt.py_from_dlpack,
                    _ => rt.py_dlpack_to_list,
                };
                let ty = if callee == "py.dlpack_to_list" {
                    jit_py::result_ok(result_ty)
                } else {
                    ty
                };
                let call = if callee == "py.from_dlpack" {
                    builder.ins().call(func, &[*arg])
                } else {
                    let kind = match ty {
                        Ty::List(inner) => jit_py::py_kind(inner),
                        _ => avocet_rt::PY_KIND_OBJECT,
                    };
                    let kind = builder.ins().iconst(types::I64, kind);
                    builder.ins().call(func, &[*arg, kind])
                };
                return Ok(builder.inst_results(call)[0]);
            }
            if let Some(&adapter) = closure_refs.get(callee) {
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    (args.len().max(1) * 16) as u32,
                    3,
                ));
                for (index, (word, ty)) in args.iter().enumerate() {
                    let kind =
                        jit_values::value_kind(ty).ok_or("unsupported closure capture type")?;
                    let word = float_to_word(builder, *word);
                    if avocet_mir::needs_rc(ty) {
                        builder.ins().call(rt.dup, &[word]);
                    }
                    let kind = builder.ins().iconst(types::I64, kind as i64);
                    builder.ins().stack_store(word, slot, (index * 16) as i32);
                    builder
                        .ins()
                        .stack_store(kind, slot, (index * 16 + 8) as i32);
                }
                let ptr = builder.ins().stack_addr(ptr_ty, slot, 0);
                let code = builder.ins().func_addr(ptr_ty, adapter);
                let count = builder.ins().iconst(types::I64, args.len() as i64);
                let call = builder
                    .ins()
                    .call(core_refs["avocet_closure_new"], &[code, ptr, count]);
                return Ok(builder.inst_results(call)[0]);
            }
            if callee == "value.__invoke" || callback_bridges.contains_key(callee) {
                let [(closure, Ty::Fn { params, ret }), rest @ ..] = args else {
                    return Err("invalid closure invocation".into());
                };
                let call = if let Some(&bridge) = callback_bridges.get(callee) {
                    let address = builder.ins().func_addr(ptr_ty, bridge);
                    builder.ins().call(
                        core_refs["avocet_invoke_i64_callback"],
                        &[address, *closure, rest[0].0],
                    )
                } else {
                    let entry = builder
                        .ins()
                        .call(core_refs["avocet_closure_entry"], &[*closure]);
                    let address = builder.inst_results(entry)[0];
                    let abi =
                        cranelift_codegen::ir::Signature::new(builder.func.signature.call_conv);
                    let sig = builder.import_signature(jit_values::signature(abi, params, ret));
                    let mut values = vec![*closure];
                    for ((value, _), ty) in rest.iter().zip(params) {
                        values.push(jit_values::coerce_float(builder, *value, ty));
                    }
                    builder.ins().call_indirect(sig, address, &values)
                };
                let result = builder.inst_results(call)[0];
                if !is_aot {
                    let call = builder.ins().call(rt.has_trap, &[]);
                    let trapped = builder.inst_results(call)[0];
                    let abort = builder.create_block();
                    let done = builder.create_block();
                    builder.ins().brif(trapped, abort, &[], done, &[]);
                    builder.switch_to_block(abort);
                    let zero = zero_value(builder, ret_clif_ty);
                    builder.ins().return_(&[zero]);
                    builder.switch_to_block(done);
                }
                return Ok(result);
            }
            if callee == "value.__map_get" {
                let [(map, _), (key, _)] = args else {
                    return Err("invalid map lookup".into());
                };
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    8,
                    3,
                ));
                let out = builder.ins().stack_addr(ptr_ty, slot, 0);
                let call = builder
                    .ins()
                    .call(core_refs["avocet_map_get"], &[*map, *key, out]);
                let found = builder.inst_results(call)[0];
                let present = builder.create_block();
                let absent = builder.create_block();
                builder.ins().brif(found, present, &[], absent, &[]);
                builder.switch_to_block(absent);
                let id = traps.register_assertion(
                    assert_owner.to_string(),
                    span,
                    Some("map key not found".into()),
                );
                let trap = if is_aot {
                    traps.aot_operand(id)
                } else {
                    i64::from(id)
                };
                let trap = builder.ins().iconst(types::I64, trap);
                builder.ins().call(rt.trap, &[trap]);
                let zero = zero_value(builder, ret_clif_ty);
                builder.ins().return_(&[zero]);
                builder.switch_to_block(present);
                let word = builder.ins().stack_load(types::I64, slot, 0);
                return Ok(jit_values::from_word(builder, word, result_ty));
            }
            if let Some((kind @ ("spawn" | "timeout"), target)) = jit_task::closure_call(callee) {
                let (poll, cleanup) = spawn_refs[callee];
                let poll = builder.ins().func_addr(ptr_ty, poll);
                let cleanup = builder.ins().func_addr(ptr_ty, cleanup);
                let count = args.len() - 1;
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    (8 * count.max(1)) as u32,
                    3,
                ));
                for (i, (value, ty)) in args.iter().skip(1).enumerate() {
                    if avocet_mir::needs_rc(ty) {
                        builder.ins().call(rt.dup, &[*value]);
                    }
                    builder.ins().stack_store(*value, slot, (8 * i) as i32);
                }
                let addr = builder.ins().stack_addr(ptr_ty, slot, 0);
                let count = builder.ins().iconst(types::I64, count as i64);
                let timeout_scope = (kind == "timeout").then(|| {
                    let opened = builder
                        .ins()
                        .call(core_refs["avocet_task_scope_enter"], &[]);
                    builder.inst_results(opened)[0]
                });
                let scope = timeout_scope.unwrap_or(args[0].0);
                let call = builder.ins().call(
                    core_refs["avocet_task_spawn_words"],
                    &[scope, poll, cleanup, addr, count],
                );
                let handle = builder.inst_results(call)[0];
                if timeout_scope.is_none() {
                    return Ok(handle);
                }
                let (_, target_ret) = &meta.cfg_callees[target];
                let variant = jit_task::timeout_variant(meta, target_ret)
                    .ok_or("timeout requires str or an error enum with Timeout(str)")?;
                let output = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    16,
                    3,
                ));
                let zero = builder.ins().iconst(types::I64, 0);
                builder.ins().stack_store(zero, output, 0);
                builder.ins().stack_store(zero, output, 8);
                let out = builder.ins().stack_addr(ptr_ty, output, 0);
                let waited = builder.ins().call(
                    core_refs["avocet_task_timeout_words"],
                    &[scope, handle, args[0].0, out],
                );
                let ready = builder.inst_results(waited)[0];
                let value = builder.ins().stack_load(types::I64, output, 0);
                if avocet_mir::needs_rc(target_ret) {
                    builder.ins().call(rt.dup, &[value]);
                }
                let closed = builder
                    .ins()
                    .call(core_refs["avocet_task_scope_close"], &[scope]);
                let trap = builder.inst_results(closed)[0];
                builder
                    .ins()
                    .call(core_refs["avocet_task_restore_trap"], &[trap]);

                let completed = builder.create_block();
                let expired = builder.create_block();
                let done = builder.create_block();
                builder.append_block_param(done, types::I64);
                builder.ins().brif(ready, completed, &[], expired, &[]);
                builder.switch_to_block(completed);
                let value = if matches!(target_ret, Ty::Result { .. }) {
                    value
                } else {
                    let call = builder.ins().call(rt.tagged_new1, &[zero, value]);
                    builder.inst_results(call)[0]
                };
                builder.ins().jump(done, &[value]);
                builder.switch_to_block(expired);
                let message = builder
                    .ins()
                    .call(core_refs["avocet_task_timeout_message"], &[]);
                let mut error = builder.inst_results(message)[0];
                if let Some(tag) = variant {
                    let tag = builder.ins().iconst(types::I64, tag);
                    let call = builder.ins().call(rt.tagged_new1, &[tag, error]);
                    error = builder.inst_results(call)[0];
                }
                let tag = builder.ins().iconst(types::I64, 1);
                let call = builder.ins().call(rt.tagged_new1, &[tag, error]);
                let error = builder.inst_results(call)[0];
                builder.ins().jump(done, &[error]);
                builder.switch_to_block(done);
                return Ok(builder.block_params(done)[0]);
            }
            if callee == "task.__cancel" {
                builder
                    .ins()
                    .call(core_refs["avocet_task_scope_cancel"], &[args[0].0]);
                return Ok(builder.ins().iconst(types::I64, 0));
            }
            if callee == "task.__await" {
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    16,
                    3,
                ));
                let output = builder.ins().stack_addr(ptr_ty, slot, 0);
                let call = builder
                    .ins()
                    .call(core_refs["avocet_task_await_words"], &[args[0].0, output]);
                let completed = builder.inst_results(call)[0];
                let trap = builder.ins().stack_load(types::I64, slot, 8);
                builder
                    .ins()
                    .call(core_refs["avocet_task_restore_trap"], &[trap]);
                let ready = builder.create_block();
                let joined = builder.create_block();
                builder.append_block_param(joined, types::I64);
                let cancelled = builder.create_block();
                let abort = builder.create_block();
                let worker_failed = builder.ins().icmp_imm(IntCC::NotEqual, trap, 0);
                let check = builder.create_block();
                builder.ins().brif(worker_failed, abort, &[], check, &[]);
                builder.switch_to_block(check);
                builder.ins().brif(completed, ready, &[], cancelled, &[]);
                builder.switch_to_block(cancelled);
                let current = builder
                    .ins()
                    .call(core_refs["avocet_task_current_cancelled"], &[]);
                let current = builder.inst_results(current)[0];
                let zero = builder.ins().iconst(types::I64, 0);
                let unexpected = builder.create_block();
                builder
                    .ins()
                    .brif(current, joined, &[zero], unexpected, &[]);
                builder.switch_to_block(unexpected);
                let id = traps.register_assertion(
                    assert_owner.to_string(),
                    span,
                    Some("awaited task was cancelled".into()),
                );
                let trap = if is_aot {
                    traps.aot_operand(id)
                } else {
                    i64::from(id)
                };
                let trap = builder.ins().iconst(types::I64, trap);
                builder.ins().call(rt.trap, &[trap]);
                builder.ins().jump(abort, &[]);
                builder.switch_to_block(abort);
                let zero = zero_value(builder, ret_clif_ty);
                builder.ins().return_(&[zero]);
                builder.switch_to_block(ready);
                let result = builder.ins().stack_load(types::I64, slot, 0);
                if avocet_mir::needs_rc(result_ty) {
                    builder.ins().call(rt.dup, &[result]);
                }
                builder.ins().jump(joined, &[result]);
                builder.switch_to_block(joined);
                return Ok(builder.block_params(joined)[0]);
            }
            if callee == "task.is_cancelled" {
                let call = builder
                    .ins()
                    .call(core_refs["avocet_task_current_cancelled"], &[]);
                return Ok(builder.inst_results(call)[0]);
            }
            if callee == "print" {
                let [(value, ty)] = args else {
                    return Err("print expects one argument in native CFG".to_string());
                };
                let print = match ty {
                    Ty::Str => rt.print_str,
                    Ty::Bool => rt.print_bool,
                    Ty::F64 | Ty::F32 => rt.print_f64,
                    _ => rt.print_i64,
                };
                // The tree translator prints an `f32` through its `f64` value.
                let value = if *ty == Ty::F32 {
                    builder.ins().fpromote(types::F64, *value)
                } else {
                    *value
                };
                if let Some(print) = print {
                    builder.ins().call(print, &[value]);
                }
                return Ok(builder.ins().iconst(types::I64, 0));
            }
            if let Some(symbol) = jit_json::runtime_symbol(callee) {
                let [(value, _)] = args else {
                    return Err("JSON expects one argument".into());
                };
                let (_, encoded_ty) = callee.split_once('$').expect("typed JSON call");
                let ty = serde_json::from_str(encoded_ty).map_err(|error| error.to_string())?;
                let schema = jit_json::descriptor(callee, meta.structs)?.expect("typed JSON call");
                let schema = strings.emit_static_string(builder, ptr_ty, &schema)?;
                let value = match (&ty, builder.func.dfg.value_type(*value)) {
                    (Ty::F32, types::F64) => builder.ins().fdemote(types::F32, *value),
                    (Ty::F64, types::F32) => builder.ins().fpromote(types::F64, *value),
                    _ => *value,
                };
                let word = float_to_word(builder, value);
                let call = builder.ins().call(core_refs[symbol], &[word, schema]);
                return Ok(builder.inst_results(call)[0]);
            }
            let sys_ref = |op: jit_ownership::SysOp| match op.symbol() {
                Some(symbol) => core_refs
                    .get(symbol)
                    .copied()
                    .map(Some)
                    .ok_or_else(|| format!("runtime symbol '{symbol}' was not imported")),
                None => Ok(None),
            };
            if let Some(op) = jit_ownership::native_sys_call(callee) {
                let values: Vec<Value> = args.iter().map(|(value, _)| *value).collect();
                return jit_sys::emit_sys_op(builder, op, &values, sys_ref(op)?);
            }
            if let Some(method) = callee.strip_prefix('.') {
                use jit_ownership::NativeMethod;
                let (kind, ..) = args
                    .first()
                    .and_then(|(_, recv_ty)| jit_ownership::native_method(recv_ty, method))
                    .ok_or_else(|| format!("unsupported native CFG method '{method}'"))?;
                if let NativeMethod::Sys(op) = kind {
                    let values: Vec<Value> = args.iter().map(|(value, _)| *value).collect();
                    return jit_sys::emit_sys_op(builder, op, &values, sys_ref(op)?);
                }
                if let NativeMethod::Arena(op) = kind {
                    use jit_ownership::ArenaOp;
                    let elem = jit_ownership::pool_elem(&args[0].1)
                        .ok_or("arena method without a pool receiver")?;
                    let rc = avocet_mir::needs_rc(&elem);
                    let runtime = |symbol: &str| {
                        core_refs
                            .get(symbol)
                            .copied()
                            .ok_or_else(|| format!("runtime symbol '{symbol}' was not imported"))
                    };
                    let call = |builder: &mut FunctionBuilder<'_>, f: FuncRef, vals: &[Value]| {
                        let call = builder.ins().call(f, vals);
                        builder.inst_results(call).first().copied()
                    };
                    // Pools store 64-bit words; floats travel as their bit patterns.
                    let word =
                        |builder: &mut FunctionBuilder<'_>, v: Value| float_to_word(builder, v);
                    let pool = args[0].0;
                    let zero = builder.ins().iconst(types::I64, 0);
                    return Ok(match op {
                        ArenaOp::Insert => {
                            let value = word(builder, args[1].0);
                            if rc {
                                builder.ins().call(rt.dup, &[value]);
                            }
                            call(builder, runtime(op.symbol())?, &[pool, value]).unwrap_or(zero)
                        }
                        ArenaOp::Set if rc => {
                            let id = args[1].0;
                            let value = args[2].0;
                            let live =
                                call(builder, runtime("avocet_arena_contains")?, &[pool, id])
                                    .unwrap_or(zero);
                            builder.ins().call(rt.dup, &[value]);
                            let old = call(builder, runtime(op.symbol())?, &[pool, id, value])
                                .unwrap_or(zero);
                            // A stale handle hands `value` back; a pool that does not own its
                            // values (one from tree code) keeps the old value's reference.
                            let owns = call(builder, runtime("avocet_arena_owns")?, &[pool])
                                .unwrap_or(zero);
                            let owns = builder.ins().icmp_imm(IntCC::NotEqual, owns, 0);
                            let stale = builder.ins().icmp_imm(IntCC::Equal, live, 0);
                            let release = builder.ins().bor(owns, stale);
                            let release_bb = builder.create_block();
                            let done_bb = builder.create_block();
                            builder.ins().brif(release, release_bb, &[], done_bb, &[]);
                            builder.switch_to_block(release_bb);
                            emit_value_drop(builder, old, &elem);
                            builder.ins().jump(done_bb, &[]);
                            builder.switch_to_block(done_bb);
                            live
                        }
                        ArenaOp::Set => {
                            let value = word(builder, args[2].0);
                            call(
                                builder,
                                runtime("avocet_arena_set")?,
                                &[pool, args[1].0, value],
                            )
                            .unwrap_or(zero)
                        }
                        ArenaOp::Get | ArenaOp::Remove => {
                            let slot = builder.create_sized_stack_slot(StackSlotData::new(
                                StackSlotKind::ExplicitSlot,
                                8,
                                3,
                            ));
                            let out = builder.ins().stack_addr(ptr_ty, slot, 0);
                            let live =
                                call(builder, runtime(op.symbol())?, &[pool, args[1].0, out])
                                    .unwrap_or(zero);
                            let raw = builder.ins().stack_load(types::I64, slot, 0);
                            let optional = Ty::Optional(Box::new(elem.clone()));
                            if jit_ffi::is_niche_optional(&optional) {
                                builder.ins().select(live, raw, zero)
                            } else {
                                let some_bb = builder.create_block();
                                let merge_bb = builder.create_block();
                                builder.append_block_param(merge_bb, types::I64);
                                builder.ins().brif(live, some_bb, &[], merge_bb, &[zero]);
                                builder.switch_to_block(some_bb);
                                // `get` shares the pool's value; `remove` moves it out of a pool
                                // that owns it and shares it with one that does not.
                                if rc && op == ArenaOp::Get {
                                    builder.ins().call(rt.dup, &[raw]);
                                } else if rc {
                                    let owns =
                                        call(builder, runtime("avocet_arena_owns")?, &[pool])
                                            .unwrap_or(zero);
                                    let share_bb = builder.create_block();
                                    let boxed_bb = builder.create_block();
                                    builder.ins().brif(owns, boxed_bb, &[], share_bb, &[]);
                                    builder.switch_to_block(share_bb);
                                    builder.ins().call(rt.dup, &[raw]);
                                    builder.ins().jump(boxed_bb, &[]);
                                    builder.switch_to_block(boxed_bb);
                                }
                                let tag = builder.ins().iconst(types::I64, 1);
                                let boxed = builder.ins().call(rt.tagged_new1, &[tag, raw]);
                                let boxed = builder.inst_results(boxed)[0];
                                builder.ins().jump(merge_bb, &[boxed]);
                                builder.switch_to_block(merge_bb);
                                builder.block_params(merge_bb)[0]
                            }
                        }
                        ArenaOp::Contains => {
                            call(builder, runtime(op.symbol())?, &[pool, args[1].0]).unwrap_or(zero)
                        }
                        ArenaOp::Len => {
                            call(builder, runtime(op.symbol())?, &[pool]).unwrap_or(zero)
                        }
                        ArenaOp::IsEmpty => {
                            let len = call(builder, runtime(op.symbol())?, &[pool]).unwrap_or(zero);
                            let empty = builder.ins().icmp_imm(IntCC::Equal, len, 0);
                            builder.ins().uextend(types::I64, empty)
                        }
                        ArenaOp::Clear => {
                            builder.ins().call(runtime(op.symbol())?, &[pool]);
                            zero
                        }
                    });
                }
                let function = match kind {
                    NativeMethod::StrLen => rt.str_len,
                    NativeMethod::StrContains => rt.str_contains,
                    NativeMethod::StrStartsWith => rt.str_starts_with,
                    NativeMethod::ListLen => rt.list_len,
                    NativeMethod::ListPush => rt.list_push,
                    NativeMethod::Core(symbol) | NativeMethod::CoreShared(symbol) => *core_refs
                        .get(symbol)
                        .ok_or_else(|| format!("runtime symbol '{symbol}' was not imported"))?,
                    NativeMethod::Sys(_) | NativeMethod::Arena(_) => {
                        unreachable!("handled above")
                    }
                };
                // `f64` parameters of a runtime function take the float itself.
                let float_params: &[avocet_rt::CoreAbi] = match kind {
                    NativeMethod::Core(symbol) | NativeMethod::CoreShared(symbol) => {
                        avocet_rt::core_fn_index(symbol)
                            .map_or(&[], |idx| avocet_rt::CORE_FNS[idx].params)
                    }
                    _ => &[],
                };
                // A list keeps its own reference to a pushed string; the caller's stays its own.
                if kind == NativeMethod::ListPush
                    && let [_, (element, element_ty)] = args
                    && avocet_mir::needs_rc(element_ty)
                {
                    builder.ins().call(rt.dup, &[*element]);
                }
                // Runtime helpers take every other argument as a 64-bit word.
                let values: Vec<Value> = args
                    .iter()
                    .enumerate()
                    .map(|(i, &(value, ref ty))| {
                        let float_abi =
                            matches!(float_params.get(i), Some(avocet_rt::CoreAbi::F64));
                        if float_abi && *ty == Ty::F32 {
                            builder.ins().fpromote(types::F64, value)
                        } else if float_abi {
                            value
                        } else {
                            float_to_word(builder, value)
                        }
                    })
                    .collect();
                let call = builder.ins().call(function, &values);
                let result = match builder.inst_results(call).first() {
                    Some(&result) => result,
                    None => builder.ins().iconst(types::I64, 0),
                };
                // A copied list of heap values shares its elements with the receiver.
                if let NativeMethod::CoreShared(_) = kind
                    && let Some((_, Ty::List(elem))) = args.first()
                    && avocet_mir::needs_rc(elem)
                {
                    builder.ins().call(rt.list_dup_elems, &[result]);
                }
                return Ok(result);
            }
            let scope_target = jit_task::closure_call(callee).map(|(_, target)| target);
            let callee_ref = *callee_refs
                .get(scope_target.unwrap_or(callee))
                .ok_or_else(|| format!("unsupported native CFG callee '{callee}'"))?;
            let scope = scope_target.map(|_| {
                let call = builder
                    .ins()
                    .call(core_refs["avocet_task_scope_enter"], &[]);
                builder.inst_results(call)[0]
            });
            let values: Vec<Value> = scope
                .into_iter()
                .chain(args.iter().map(|(value, _)| *value))
                .collect();
            if !is_aot {
                let site = traps.register_call_site(span);
                let site = builder.ins().iconst(types::I64, i64::from(site));
                builder.ins().call(rt.set_cs, &[site]);
            }
            let call = builder.ins().call(callee_ref, &values);
            let result = builder.inst_results(call)[0];
            if let Some(scope) = scope {
                let finished = builder
                    .ins()
                    .call(core_refs["avocet_task_scope_close"], &[scope]);
                let trap = builder.inst_results(finished)[0];
                builder
                    .ins()
                    .call(core_refs["avocet_task_restore_trap"], &[trap]);
            }
            if !is_aot {
                let trapped = builder.ins().call(rt.has_trap, &[]);
                let trapped = builder.inst_results(trapped)[0];
                let abort = builder.create_block();
                builder.set_cold_block(abort);
                let resume = builder.create_block();
                builder.ins().brif(trapped, abort, &[], resume, &[]);
                builder.switch_to_block(abort);
                let zero = zero_value(builder, ret_clif_ty);
                builder.ins().return_(&[zero]);
                builder.switch_to_block(resume);
            }
            Ok(result)
        };

        for (bb_idx, bb) in cfg.blocks.iter().enumerate() {
            if bb_idx > 0 {
                builder.switch_to_block(blocks[bb_idx]);
            }
            // In AOT mode, fuse `tok = DropReuse(old_p)` + `SwitchReuse(tok, reuse_bb, cow_bb)`
            // into a SINGLE header check (`*(old_ptr - 8) == 0 -> reuse_bb`) and mark CoW cold!
            let fused_reuse = if is_aot {
                if let (
                    Some(MirInst::Assign {
                        place: tok_place,
                        rvalue:
                            MirRvalue::DropReuse {
                                place: old_p,
                                type_name,
                            },
                        ..
                    }),
                    MirTerminator::SwitchReuse {
                        token: MirOperand::Place(sw_place),
                        reuse_bb,
                        cow_bb,
                    },
                ) = (bb.insts.last(), &bb.terminator)
                {
                    // A reused record releases the heap fields it does not keep, which the
                    // unfused `DropReuse` emission does.
                    if sw_place == tok_place
                        && reuse_released_fields(cfg, meta, tok_place, type_name).is_empty()
                    {
                        Some((tok_place, old_p, *reuse_bb, *cow_bb))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let inst_limit = if fused_reuse.is_some() {
                bb.insts.len() - 1
            } else {
                bb.insts.len()
            };
            for inst in &bb.insts[..inst_limit] {
                match inst {
                    MirInst::ContractCheck {
                        kind: avocet_mir::ContractCheckKind::Assert,
                        operand: Some(condition),
                        ..
                    } => {
                        let (cond, _) = eval_op(
                            &mut builder,
                            condition,
                            &mut local_strings,
                            &local_vars,
                            &temp_vars,
                        )?;
                        let operand = assert_traps[&(inst as *const MirInst)];
                        let pass = builder.create_block();
                        let fail = builder.create_block();
                        builder.set_cold_block(fail);
                        builder.ins().brif(cond, pass, &[], fail, &[]);
                        builder.switch_to_block(fail);
                        let id = builder.ins().iconst(types::I64, operand);
                        builder.ins().call(rt.trap, &[id]);
                        let zero = zero_value(&mut builder, ret_clif_ty);
                        builder.ins().return_(&[zero]);
                        builder.switch_to_block(pass);
                    }
                    MirInst::ContractCheck {
                        target: Some(target),
                        operand: record,
                        ..
                    } if invariant_checks.contains_key(&(inst as *const MirInst)) => {
                        let (operand, def, inv) = invariant_checks[&(inst as *const MirInst)];
                        // `field_assign` checks name the changed record; `construct` checks the
                        // temp the struct literal built.
                        let ptr = if let Some(MirOperand::Place(record)) = record {
                            eval_place(&mut builder, record, &local_vars, &temp_vars)?.0
                        } else {
                            let temp: usize = target
                                .strip_prefix("_t")
                                .and_then(|n| n.parse().ok())
                                .ok_or_else(|| {
                                    format!("invariant target '{target}' is not a temp")
                                })?;
                            builder.use_var(temp_vars[&temp].0)
                        };
                        let fields: Vec<(Value, Ty)> = def
                            .fields
                            .iter()
                            .enumerate()
                            .map(|(i, f)| {
                                let ty = clif_val_ty(&f.ty);
                                let value =
                                    builder.ins().load(ty, MemFlags::new(), ptr, (i * 8) as i32);
                                (value, f.ty.clone())
                            })
                            .collect();
                        let (cond, _) = emit_invariant_condition(
                            &mut builder,
                            &inv.condition,
                            &fields,
                            &rt,
                            &mut local_strings,
                            ptr_ty,
                        )?;
                        let pass = builder.create_block();
                        let fail = builder.create_block();
                        builder.set_cold_block(fail);
                        builder.ins().brif(cond, pass, &[], fail, &[]);
                        builder.switch_to_block(fail);
                        let id = builder.ins().iconst(types::I64, operand);
                        builder.ins().call(rt.trap, &[id]);
                        let zero = zero_value(&mut builder, ret_clif_ty);
                        builder.ins().return_(&[zero]);
                        builder.switch_to_block(pass);
                    }
                    MirInst::StorageLive { .. }
                    | MirInst::StorageDead { .. }
                    | MirInst::ContractCheck { .. }
                    | MirInst::DeferCleanup { .. } => {}
                    MirInst::Dup { place, .. } => {
                        let (val, _) = eval_place(&mut builder, place, &local_vars, &temp_vars)?;
                        builder.ins().call(rt.dup, &[val]);
                    }
                    MirInst::Drop { place, ty } => {
                        let (val, _) = eval_place(&mut builder, place, &local_vars, &temp_vars)?;
                        emit_value_drop(&mut builder, val, ty);
                    }
                    MirInst::MakeUnique { place, .. } => {
                        emit_make_unique(&mut builder, place, &local_vars, &temp_vars)?;
                    }
                    MirInst::CompoundAssign {
                        place:
                            MirPlace::Field {
                                base: field_base,
                                field,
                            },
                        op,
                        operand,
                        ..
                    } => {
                        let (base_ptr, base_ty) =
                            eval_place(&mut builder, field_base, &local_vars, &temp_vars)?;
                        let (idx, fty) = meta
                            .record_slot(&base_ty, field)
                            .ok_or_else(|| format!("unknown field '{field}' of {base_ty}"))?;
                        let offset = (idx * 8) as i32;
                        let lhs = builder.ins().load(
                            clif_val_ty(&fty),
                            MemFlags::new(),
                            base_ptr,
                            offset,
                        );
                        let (rhs, _) = eval_op(
                            &mut builder,
                            operand,
                            &mut local_strings,
                            &local_vars,
                            &temp_vars,
                        )?;
                        let op = match op {
                            AssignOp::AddAssign => BinaryOp::Add,
                            AssignOp::SubAssign => BinaryOp::Sub,
                            AssignOp::MulAssign => BinaryOp::Mul,
                            _ => {
                                return Err(
                                    "unsupported CFG compound assignment operator".to_string()
                                );
                            }
                        };
                        let mut result =
                            emit_cfg_binop(&mut builder, op, lhs, rhs, fty.is_float())?;
                        if let Some(&check) = narrow_checks.get(&(inst as *const MirInst)) {
                            emit_native_narrow_check(
                                &mut builder,
                                rt.trap,
                                ret_clif_ty,
                                result,
                                check,
                            );
                        }
                        if matches!(base_ty, Ty::Tuple(_)) {
                            result = float_to_word(&mut builder, result);
                        }
                        builder
                            .ins()
                            .store(MemFlags::new(), result, base_ptr, offset);
                    }
                    MirInst::CompoundAssign {
                        place: place @ MirPlace::Index { base, index },
                        op,
                        operand,
                        ..
                    } => {
                        let (lhs, elem_ty) =
                            eval_place(&mut builder, place, &local_vars, &temp_vars)?;
                        let (rhs, _) = eval_op(
                            &mut builder,
                            operand,
                            &mut local_strings,
                            &local_vars,
                            &temp_vars,
                        )?;
                        let op = match op {
                            AssignOp::AddAssign => BinaryOp::Add,
                            AssignOp::SubAssign => BinaryOp::Sub,
                            AssignOp::MulAssign => BinaryOp::Mul,
                            _ => {
                                return Err(
                                    "unsupported CFG compound assignment operator".to_string()
                                );
                            }
                        };
                        let is_float = elem_ty.is_float();
                        let result = emit_cfg_binop(&mut builder, op, lhs, rhs, is_float)?;
                        if let Some(&check) = narrow_checks.get(&(inst as *const MirInst)) {
                            emit_native_narrow_check(
                                &mut builder,
                                rt.trap,
                                ret_clif_ty,
                                result,
                                check,
                            );
                        }
                        let (list, _) = eval_place(&mut builder, base, &local_vars, &temp_vars)?;
                        let (index, _) = eval_op(
                            &mut builder,
                            index,
                            &mut local_strings,
                            &local_vars,
                            &temp_vars,
                        )?;
                        let bits = float_to_word(&mut builder, result);
                        builder.ins().call(rt.list_set, &[list, index, bits]);
                    }
                    MirInst::CompoundAssign {
                        place, op, operand, ..
                    } => {
                        let MirPlace::Local { id, .. } = place else {
                            return Err("unsupported CFG compound assignment target".to_string());
                        };
                        let (dst, _, ref dst_ty) = local_vars[&id.0];
                        let is_float = dst_ty.is_float();
                        let lhs = builder.use_var(dst);
                        let (rhs, _) = eval_op(
                            &mut builder,
                            operand,
                            &mut local_strings,
                            &local_vars,
                            &temp_vars,
                        )?;
                        let op = match op {
                            AssignOp::AddAssign => BinaryOp::Add,
                            AssignOp::SubAssign => BinaryOp::Sub,
                            AssignOp::MulAssign => BinaryOp::Mul,
                            _ => {
                                return Err(
                                    "unsupported CFG compound assignment operator".to_string()
                                );
                            }
                        };
                        let result = emit_cfg_binop(&mut builder, op, lhs, rhs, is_float)?;
                        if let Some(&check) = narrow_checks.get(&(inst as *const MirInst)) {
                            emit_native_narrow_check(
                                &mut builder,
                                rt.trap,
                                ret_clif_ty,
                                result,
                                check,
                            );
                        }
                        builder.def_var(dst, result);
                    }
                    MirInst::PromoteAtomic { place, ty, .. } => {
                        let (val, _) = eval_place(&mut builder, place, &local_vars, &temp_vars)?;
                        jit_task::promote_capture(
                            meta,
                            &mut builder,
                            val,
                            ty,
                            rt.promote_atomic,
                            core_refs["avocet_promote_list"],
                            ptr_ty,
                        );
                    }
                    MirInst::Eval {
                        rvalue: MirRvalue::Call { callee, args },
                        span,
                    } => {
                        if let Some(&(state, resume)) = resume_sites.get(&(inst as *const MirInst))
                        {
                            let frame = frame.expect("a resume site has a frame");
                            let (delay, _) = eval_op(
                                &mut builder,
                                &args[0].operand,
                                &mut local_strings,
                                &local_vars,
                                &temp_vars,
                            )?;
                            for index in 0..next_var {
                                let value = builder.use_var(Variable::from_u32(index));
                                builder.ins().store(
                                    MemFlags::new(),
                                    value,
                                    frame,
                                    frame_var_offset(index),
                                );
                            }
                            let state = builder.ins().iconst(types::I64, state);
                            builder.ins().store(MemFlags::new(), state, frame, 8);
                            let suspend = builder.create_block();
                            let positive =
                                builder.ins().icmp_imm(IntCC::SignedGreaterThan, delay, 0);
                            builder.ins().brif(positive, suspend, &[], resume, &[]);
                            builder.switch_to_block(suspend);
                            builder.ins().return_(&[delay]);
                            builder.switch_to_block(resume);
                            reload_frame(&mut builder, frame);
                            continue;
                        }
                        let (callee, args) =
                            jit_ownership::native_call_parts(cfg, meta, callee, args);
                        if let Some(receiver) = jit_cow::updated_receiver(
                            &callee,
                            |p| jit_ownership::cfg_place_ty(cfg, meta, p),
                            &args,
                        ) {
                            for step in jit_cow::place_path(receiver) {
                                emit_make_unique(&mut builder, step, &local_vars, &temp_vars)?;
                            }
                        }
                        let mut values = Vec::with_capacity(args.len());
                        for arg in &args {
                            values.push(eval_op(
                                &mut builder,
                                &arg.operand,
                                &mut local_strings,
                                &local_vars,
                                &temp_vars,
                            )?);
                        }
                        let spills =
                            spill_mut_args(&mut builder, &args, &mut values, &local_vars, ptr_ty)?;
                        emit_call(
                            &mut builder,
                            &mut local_strings,
                            &callee,
                            &values,
                            &Ty::Unit,
                            *span,
                        )?;
                        reload_mut_args(&mut builder, &spills);
                    }
                    MirInst::Assign {
                        place,
                        rvalue,
                        span,
                    } => {
                        let val = match rvalue {
                            MirRvalue::Use(MirOperand::EnumVariant { name, .. }) => {
                                let (enum_name, variant) = name
                                    .rsplit_once('.')
                                    .ok_or_else(|| format!("malformed enum variant '{name}'"))?;
                                let (tag, _) = meta
                                    .enum_variant_tag(None, enum_name, variant)
                                    .ok_or_else(|| format!("unknown enum variant '{name}'"))?;
                                let tag = builder.ins().iconst(types::I64, tag);
                                let arity = builder.ins().iconst(types::I64, 0);
                                let call = builder.ins().call(rt.tagged_alloc, &[tag, arity]);
                                builder.inst_results(call)[0]
                            }
                            MirRvalue::Use(op) => {
                                eval_op(
                                    &mut builder,
                                    op,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?
                                .0
                            }
                            // `Some`/`Ok`/`Err` own their argument (Perceus passes it owned).
                            MirRvalue::Call { callee, args }
                                if matches!(callee.as_str(), "Some" | "Ok" | "Err") =>
                            {
                                let (value, _) = eval_op(
                                    &mut builder,
                                    &args[0].operand,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                let value = float_to_word(&mut builder, value);
                                let dest_ty = match place {
                                    MirPlace::Local { id, .. } => Some(&local_vars[&id.0].2),
                                    MirPlace::Temp(id) => Some(&temp_vars[&id.0].2),
                                    _ => None,
                                };
                                if dest_ty.is_some_and(jit_ffi::is_niche_optional) {
                                    value
                                } else {
                                    let tag = i64::from(callee != "Ok");
                                    let tag = builder.ins().iconst(types::I64, tag);
                                    let call = builder.ins().call(rt.tagged_new1, &[tag, value]);
                                    builder.inst_results(call)[0]
                                }
                            }
                            // Enum constructors borrow their arguments, so heap payloads are
                            // duplicated into the new box.
                            MirRvalue::Call { callee, args }
                                if callee.rsplit_once('.').is_some_and(|(enum_name, _)| {
                                    jit_ownership::leaf_enum(meta, enum_name).is_some()
                                }) =>
                            {
                                let (enum_name, variant) =
                                    callee.rsplit_once('.').unwrap_or_default();
                                let (tag, _) = meta
                                    .enum_variant_tag(None, enum_name, variant)
                                    .ok_or_else(|| format!("unknown enum variant '{callee}'"))?;
                                let tag = builder.ins().iconst(types::I64, tag);
                                let arity = builder.ins().iconst(types::I64, args.len() as i64);
                                let call = builder.ins().call(rt.tagged_alloc, &[tag, arity]);
                                let boxed = builder.inst_results(call)[0];
                                for (slot, arg) in args.iter().enumerate() {
                                    let (value, ty) = eval_op(
                                        &mut builder,
                                        &arg.operand,
                                        &mut local_strings,
                                        &local_vars,
                                        &temp_vars,
                                    )?;
                                    if avocet_mir::needs_rc(&ty) {
                                        builder.ins().call(rt.dup, &[value]);
                                    }
                                    let offset = ((1 + slot) * 8) as i32;
                                    builder.ins().store(MemFlags::new(), value, boxed, offset);
                                }
                                boxed
                            }
                            // Perceus hands the box to an `UnwrapTry` with a heap destination:
                            // keep the payload alive and release the box.
                            MirRvalue::UnwrapTry(op) => {
                                let (boxed, box_ty) = eval_op(
                                    &mut builder,
                                    op,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                let payload_ty = match &box_ty {
                                    Ty::Optional(inner) => inner.as_ref().clone(),
                                    Ty::Result { ok, .. } => ok.as_ref().clone(),
                                    other => return Err(format!("cannot unwrap {other}")),
                                };
                                if jit_ffi::is_niche_optional(&box_ty) {
                                    boxed
                                } else {
                                    let payload = builder.ins().load(
                                        clif_val_ty(&payload_ty),
                                        MemFlags::new(),
                                        boxed,
                                        8,
                                    );
                                    if avocet_mir::needs_rc(&payload_ty) {
                                        builder.ins().call(rt.dup, &[payload]);
                                        emit_value_drop(&mut builder, boxed, &box_ty);
                                    }
                                    payload
                                }
                            }
                            MirRvalue::VariantTag(op) => {
                                let (boxed, _) = eval_op(
                                    &mut builder,
                                    op,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                builder.ins().load(types::I64, MemFlags::new(), boxed, 0)
                            }
                            MirRvalue::VariantField { operand, index } => {
                                let (boxed, boxed_ty) = eval_op(
                                    &mut builder,
                                    operand,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                let dest_ty = match place {
                                    MirPlace::Local { id, .. } => local_vars[&id.0].1,
                                    MirPlace::Temp(id) => temp_vars[&id.0].1,
                                    _ => clif_val_ty(&cfg.return_type),
                                };
                                if jit_ffi::is_niche_optional(&boxed_ty) {
                                    boxed
                                } else {
                                    let offset = ((1 + index) * 8) as i32;
                                    builder.ins().load(dest_ty, MemFlags::new(), boxed, offset)
                                }
                            }
                            // The `none`/`Err` box becomes the caller's result unchanged.
                            MirRvalue::PropagateTry(op) => {
                                eval_op(
                                    &mut builder,
                                    op,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?
                                .0
                            }
                            MirRvalue::Unary { op, operand } => {
                                let (value, _) = eval_op(
                                    &mut builder,
                                    operand,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                match op {
                                    UnaryOp::Neg
                                        if builder.func.dfg.value_type(value).is_float() =>
                                    {
                                        builder.ins().fneg(value)
                                    }
                                    UnaryOp::Neg => builder.ins().ineg(value),
                                    UnaryOp::Not => builder.ins().bxor_imm(value, 1),
                                    UnaryOp::Await if polling => value,
                                    UnaryOp::Await => {
                                        return Err("'await' in native CFG".to_string());
                                    }
                                }
                            }
                            MirRvalue::Binary {
                                op: BinaryOp::Coalesce,
                                left,
                                right,
                            } => {
                                let (boxed, box_ty) = eval_op(
                                    &mut builder,
                                    left,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                let (fallback, fallback_ty) = eval_op(
                                    &mut builder,
                                    right,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                let present = if matches!(box_ty, Ty::Result { .. }) {
                                    let tag =
                                        builder.ins().load(types::I64, MemFlags::new(), boxed, 0);
                                    builder.ins().icmp_imm(IntCC::Equal, tag, 0)
                                } else {
                                    builder.ins().icmp_imm(IntCC::NotEqual, boxed, 0)
                                };
                                let clif_ty = clif_val_ty(&fallback_ty);
                                let some_bb = builder.create_block();
                                let merge_bb = builder.create_block();
                                builder.append_block_param(merge_bb, clif_ty);
                                builder
                                    .ins()
                                    .brif(present, some_bb, &[], merge_bb, &[fallback]);
                                builder.switch_to_block(some_bb);
                                let payload = if jit_ffi::is_niche_optional(&box_ty) {
                                    boxed
                                } else {
                                    builder.ins().load(clif_ty, MemFlags::new(), boxed, 8)
                                };
                                builder.ins().jump(merge_bb, &[payload]);
                                builder.switch_to_block(merge_bb);
                                let result = builder.block_params(merge_bb)[0];
                                // Both operands are borrowed; the destination owns its value.
                                if avocet_mir::needs_rc(&fallback_ty) {
                                    builder.ins().call(rt.dup, &[result]);
                                }
                                result
                            }
                            MirRvalue::Binary {
                                op: op @ (BinaryOp::And | BinaryOp::Or),
                                left,
                                right,
                            } => {
                                let (lv, _) = eval_op(
                                    &mut builder,
                                    left,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                let (rv, _) = eval_op(
                                    &mut builder,
                                    right,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                if *op == BinaryOp::And {
                                    builder.ins().band(lv, rv)
                                } else {
                                    builder.ins().bor(lv, rv)
                                }
                            }
                            MirRvalue::Call { callee, args }
                                if jit_ownership::pool_ctor(callee).is_some() =>
                            {
                                let dest_ty = match place {
                                    MirPlace::Local { id, .. } => local_vars[&id.0].2.clone(),
                                    MirPlace::Temp(id) => temp_vars[&id.0].2.clone(),
                                    _ => cfg.return_type.clone(),
                                };
                                let elem = jit_ownership::pool_elem(&dest_ty)
                                    .ok_or("Pool constructor outside a Pool binding")?;
                                let (kind, size, scan) = pool_layouts[&elem.to_string()];
                                // A negative capacity request is treated as "no pre-allocation".
                                let cap = match args.first() {
                                    Some(arg) => {
                                        let (v, _) = eval_op(
                                            &mut builder,
                                            &arg.operand,
                                            &mut local_strings,
                                            &local_vars,
                                            &temp_vars,
                                        )?;
                                        let zero = builder.ins().iconst(types::I64, 0);
                                        let neg =
                                            builder.ins().icmp(IntCC::SignedLessThan, v, zero);
                                        builder.ins().select(neg, zero, v)
                                    }
                                    None => builder.ins().iconst(types::I64, 0),
                                };
                                let kind = builder.ins().iconst(types::I64, kind);
                                let size = builder.ins().iconst(types::I64, size);
                                let scan = match scan {
                                    Some(f) => builder.ins().func_addr(ptr_ty, f),
                                    None => builder.ins().iconst(ptr_ty, 0),
                                };
                                let call = builder.ins().call(
                                    core_refs["avocet_arena_new_owned"],
                                    &[cap, kind, size, scan],
                                );
                                builder.inst_results(call)[0]
                            }
                            MirRvalue::Call { callee, args }
                                if jit_ownership::numeric_cast(callee).is_some() =>
                            {
                                // As `emit_numeric_cast`: integers convert to floats exactly and
                                // floats to integers with saturation.
                                let target = jit_ownership::numeric_cast(callee).unwrap_or(Ty::I64);
                                let (v, from) = eval_op(
                                    &mut builder,
                                    &args[0].operand,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                let converted = match (from, target) {
                                    (Ty::I64, Ty::F64) => {
                                        builder.ins().fcvt_from_sint(types::F64, v)
                                    }
                                    (Ty::I64, Ty::F32) => {
                                        builder.ins().fcvt_from_sint(types::F32, v)
                                    }
                                    (Ty::F64 | Ty::F32, Ty::I64) => {
                                        builder.ins().fcvt_to_sint_sat(types::I64, v)
                                    }
                                    (Ty::F64, Ty::F32) => builder.ins().fdemote(types::F32, v),
                                    (Ty::F32, Ty::F64) => builder.ins().fpromote(types::F64, v),
                                    _ => v,
                                };
                                if let Some(&check) = narrow_checks.get(&(inst as *const MirInst)) {
                                    emit_native_narrow_check(
                                        &mut builder,
                                        rt.trap,
                                        ret_clif_ty,
                                        converted,
                                        check,
                                    );
                                }
                                converted
                            }
                            MirRvalue::Call { callee, args } => {
                                let (callee, args) =
                                    jit_ownership::native_call_parts(cfg, meta, callee, args);
                                if let Some(receiver) = jit_cow::updated_receiver(
                                    &callee,
                                    |p| jit_ownership::cfg_place_ty(cfg, meta, p),
                                    &args,
                                ) {
                                    for step in jit_cow::place_path(receiver) {
                                        emit_make_unique(
                                            &mut builder,
                                            step,
                                            &local_vars,
                                            &temp_vars,
                                        )?;
                                    }
                                }
                                let mut values = Vec::with_capacity(args.len());
                                for arg in &args {
                                    values.push(eval_op(
                                        &mut builder,
                                        &arg.operand,
                                        &mut local_strings,
                                        &local_vars,
                                        &temp_vars,
                                    )?);
                                }
                                let spills = spill_mut_args(
                                    &mut builder,
                                    &args,
                                    &mut values,
                                    &local_vars,
                                    ptr_ty,
                                )?;
                                let result_ty = jit_ownership::cfg_place_ty(cfg, meta, place)
                                    .unwrap_or(Ty::Unit);
                                let result = emit_call(
                                    &mut builder,
                                    &mut local_strings,
                                    &callee,
                                    &values,
                                    &result_ty,
                                    *span,
                                )?;
                                reload_mut_args(&mut builder, &spills);
                                result
                            }
                            MirRvalue::Binary { op, left, right } => {
                                let (lv, lty) = eval_op(
                                    &mut builder,
                                    left,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                let (rv, _) = eval_op(
                                    &mut builder,
                                    right,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                if matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                                    && needs_structural_eq(&lty)
                                {
                                    let eq = emit_boxed_eq(
                                        &mut builder,
                                        rt.str_eq,
                                        list_eq,
                                        lv,
                                        rv,
                                        &lty,
                                    );
                                    if *op == BinaryOp::Ne {
                                        builder.ins().bxor_imm(eq, 1)
                                    } else {
                                        eq
                                    }
                                } else if lty == Ty::Str {
                                    let function = match op {
                                        BinaryOp::Add => rt.str_concat,
                                        BinaryOp::Eq | BinaryOp::Ne => rt.str_eq,
                                        _ => {
                                            return Err(
                                                "unsupported CFG string operator".to_string()
                                            );
                                        }
                                    };
                                    let call = builder.ins().call(function, &[lv, rv]);
                                    let result = builder.inst_results(call)[0];
                                    if *op == BinaryOp::Ne {
                                        builder.ins().bxor_imm(result, 1)
                                    } else {
                                        result
                                    }
                                } else {
                                    emit_cfg_binop(&mut builder, *op, lv, rv, lty.is_float())?
                                }
                            }
                            MirRvalue::DropReuse {
                                place: old_p,
                                type_name,
                            } => {
                                let (old_ptr, _) =
                                    eval_place(&mut builder, old_p, &local_vars, &temp_vars)?;
                                let heap_fields =
                                    reuse_released_fields(cfg, meta, place, type_name);
                                let token = if is_aot {
                                    // Inline RFC-0001 §4.1 Perceus uniqueness check:
                                    // `*(old_ptr - 8) == 0` iff `rc == 0 && kind == ThreadLocal && !pinned`.
                                    let fast_bb = builder.create_block();
                                    let slow_bb = builder.create_block();
                                    let merge_bb = builder.create_block();
                                    builder.append_block_param(merge_bb, types::I64);

                                    let hdr = builder.ins().load(
                                        types::I64,
                                        MemFlags::new(),
                                        old_ptr,
                                        -8,
                                    );
                                    let zero = builder.ins().iconst(types::I64, 0);
                                    let is_unique = builder.ins().icmp(IntCC::Equal, hdr, zero);
                                    builder.ins().brif(is_unique, fast_bb, &[], slow_bb, &[]);

                                    builder.switch_to_block(fast_bb);
                                    builder.ins().jump(merge_bb, &[old_ptr]);

                                    builder.switch_to_block(slow_bb);
                                    let call = builder.ins().call(rt.drop_reuse, &[old_ptr]);
                                    let slow_tok = builder.inst_results(call)[0];
                                    builder.ins().jump(merge_bb, &[slow_tok]);

                                    builder.switch_to_block(merge_bb);
                                    builder.block_params(merge_bb)[0]
                                } else {
                                    let call = builder.ins().call(rt.drop_reuse, &[old_ptr]);
                                    builder.inst_results(call)[0]
                                };
                                if !heap_fields.is_empty() {
                                    let release_bb = builder.create_block();
                                    let done_bb = builder.create_block();
                                    builder.ins().brif(token, release_bb, &[], done_bb, &[]);
                                    builder.switch_to_block(release_bb);
                                    for (index, ty) in &heap_fields {
                                        let child = builder.ins().load(
                                            ptr_ty,
                                            MemFlags::new(),
                                            token,
                                            (index * 8) as i32,
                                        );
                                        emit_value_drop(&mut builder, child, ty);
                                    }
                                    builder.ins().jump(done_bb, &[]);
                                    builder.switch_to_block(done_bb);
                                }
                                token
                            }
                            MirRvalue::StructInit {
                                type_name, fields, ..
                            }
                            | MirRvalue::StackStructInit {
                                type_name, fields, ..
                            } => {
                                let sz = meta.struct_payload_size(type_name);
                                let ptr = if matches!(rvalue, MirRvalue::StackStructInit { .. }) {
                                    stack_object(&mut builder, ptr_ty, sz)
                                } else {
                                    let sz_v = builder.ins().iconst(types::I64, sz as i64);
                                    let al_v = builder.ins().iconst(types::I64, 8);
                                    let call = builder.ins().call(rt.alloc, &[sz_v, al_v]);
                                    builder.inst_results(call)[0]
                                };
                                for (fname, fop) in fields {
                                    let (fval, _) = eval_op(
                                        &mut builder,
                                        fop,
                                        &mut local_strings,
                                        &local_vars,
                                        &temp_vars,
                                    )?;
                                    if let Some((fidx, _)) =
                                        meta.struct_field_index(type_name, fname)
                                    {
                                        builder.ins().store(
                                            MemFlags::new(),
                                            fval,
                                            ptr,
                                            (fidx * 8) as i32,
                                        );
                                    }
                                }
                                ptr
                            }
                            MirRvalue::TupleInit(items) => {
                                let sz_v =
                                    builder.ins().iconst(types::I64, (items.len() * 8) as i64);
                                let al_v = builder.ins().iconst(types::I64, 8);
                                let call = builder.ins().call(rt.alloc, &[sz_v, al_v]);
                                let ptr = builder.inst_results(call)[0];
                                for (i, operand) in items.iter().enumerate() {
                                    let (value, _) = eval_op(
                                        &mut builder,
                                        operand,
                                        &mut local_strings,
                                        &local_vars,
                                        &temp_vars,
                                    )?;
                                    builder.ins().store(
                                        MemFlags::new(),
                                        value,
                                        ptr,
                                        (i * 8) as i32,
                                    );
                                }
                                ptr
                            }
                            MirRvalue::MapInit(entries) => {
                                let Ty::Map { key, value } =
                                    jit_ownership::cfg_place_ty(cfg, meta, place)
                                        .ok_or("untyped map")?
                                else {
                                    return Err("invalid map type".into());
                                };
                                let key = jit_values::value_kind(&key)
                                    .ok_or("unsupported map key type")?;
                                let value_kind = jit_values::value_kind(&value)
                                    .ok_or("unsupported map value type")?;
                                let key = builder.ins().iconst(types::I64, key as i64);
                                let value_kind =
                                    builder.ins().iconst(types::I64, value_kind as i64);
                                let call = builder
                                    .ins()
                                    .call(core_refs["avocet_map_new"], &[key, value_kind]);
                                let map = builder.inst_results(call)[0];
                                for (key, entry) in entries {
                                    let (key, _) = eval_op(
                                        &mut builder,
                                        key,
                                        &mut local_strings,
                                        &local_vars,
                                        &temp_vars,
                                    )?;
                                    let (word, _) = eval_op(
                                        &mut builder,
                                        entry,
                                        &mut local_strings,
                                        &local_vars,
                                        &temp_vars,
                                    )?;
                                    let word = jit_values::coerce_float(&mut builder, word, &value);
                                    let word = float_to_word(&mut builder, word);
                                    builder
                                        .ins()
                                        .call(core_refs["avocet_map_insert"], &[map, key, word]);
                                }
                                map
                            }
                            MirRvalue::ListInit(items) | MirRvalue::StackListInit(items) => {
                                let len = builder.ins().iconst(types::I64, items.len() as i64);
                                let stack = matches!(rvalue, MirRvalue::StackListInit(_));
                                let (list, data) = if stack {
                                    let list =
                                        stack_object(&mut builder, ptr_ty, 32 + items.len() * 8);
                                    let data = builder.ins().iadd_imm(list, 32);
                                    let zero = builder.ins().iconst(types::I64, 0);
                                    for (offset, value) in
                                        [(0, len), (8, len), (16, data), (24, zero)]
                                    {
                                        builder.ins().store(MemFlags::new(), value, list, offset);
                                    }
                                    (list, data)
                                } else {
                                    let call = builder.ins().call(rt.par_alloc_list, &[len]);
                                    let list = builder.inst_results(call)[0];
                                    let data =
                                        builder.ins().load(ptr_ty, MemFlags::new(), list, 16);
                                    (list, data)
                                };
                                for (i, operand) in items.iter().enumerate() {
                                    let (value, _) = eval_op(
                                        &mut builder,
                                        operand,
                                        &mut local_strings,
                                        &local_vars,
                                        &temp_vars,
                                    )?;
                                    let value = if builder.func.dfg.value_type(value) == types::F32
                                    {
                                        float_to_word(&mut builder, value)
                                    } else {
                                        value
                                    };
                                    builder.ins().store(
                                        MemFlags::new(),
                                        value,
                                        data,
                                        (i * 8) as i32,
                                    );
                                }
                                list
                            }
                            MirRvalue::StringInterp {
                                parts,
                                has_format_spec: false,
                            } => {
                                let mut result = builder.ins().iconst(ptr_ty, 0);
                                for part in parts {
                                    let (value, ty) = eval_op(
                                        &mut builder,
                                        part,
                                        &mut local_strings,
                                        &local_vars,
                                        &temp_vars,
                                    )?;
                                    // The tree translator formats an `f32` through its `f64` value.
                                    let value = if ty == Ty::F32 {
                                        builder.ins().fpromote(types::F64, value)
                                    } else {
                                        value
                                    };
                                    let conversion = match ty {
                                        Ty::Str => None,
                                        Ty::I64 => Some(rt.str_from_i64),
                                        Ty::F64 | Ty::F32 => Some(rt.str_from_f64),
                                        Ty::Bool => Some(rt.str_from_bool),
                                        _ => {
                                            return Err(
                                                "unsupported CFG interpolation type".to_string()
                                            );
                                        }
                                    };
                                    let text = if let Some(conversion) = conversion {
                                        let call = builder.ins().call(conversion, &[value]);
                                        builder.inst_results(call)[0]
                                    } else {
                                        value
                                    };
                                    let call = builder.ins().call(rt.str_concat, &[result, text]);
                                    let next = builder.inst_results(call)[0];
                                    builder.ins().call(rt.str_drop, &[result]);
                                    if conversion.is_some() {
                                        builder.ins().call(rt.str_drop, &[text]);
                                    }
                                    result = next;
                                }
                                result
                            }
                            MirRvalue::AllocAt {
                                token,
                                type_name,
                                fields,
                                ..
                            } => {
                                let ptr = match token {
                                    Some(tok_op) if is_aot => {
                                        // On `fbip.fast` in AOT mode, `tok_op` is already verified
                                        // non-null and unique — reuse memory in-place with 0 calls!
                                        eval_op(
                                            &mut builder,
                                            tok_op,
                                            &mut local_strings,
                                            &local_vars,
                                            &temp_vars,
                                        )?
                                        .0
                                    }
                                    Some(tok_op) => {
                                        let tok_v = eval_op(
                                            &mut builder,
                                            tok_op,
                                            &mut local_strings,
                                            &local_vars,
                                            &temp_vars,
                                        )?
                                        .0;
                                        let sz = meta.struct_payload_size(type_name) as i64;
                                        let sz_v = builder.ins().iconst(types::I64, sz);
                                        let al_v = builder.ins().iconst(types::I64, 8);
                                        let call =
                                            builder.ins().call(rt.alloc_at, &[tok_v, sz_v, al_v]);
                                        builder.inst_results(call)[0]
                                    }
                                    None => {
                                        let tok_v = builder.ins().iconst(types::I64, 0);
                                        let sz = meta.struct_payload_size(type_name) as i64;
                                        let sz_v = builder.ins().iconst(types::I64, sz);
                                        let al_v = builder.ins().iconst(types::I64, 8);
                                        let call =
                                            builder.ins().call(rt.alloc_at, &[tok_v, sz_v, al_v]);
                                        builder.inst_results(call)[0]
                                    }
                                };
                                // In `fbip.fast`, `fields` contains ONLY changed fields (preserved
                                // fields stay untouched in-place!). In `fbip.cow`, `fields` has all fields.
                                // Every operand is read before any store: on `fbip.fast` an operand
                                // may read a field of the record being overwritten.
                                let mut values = Vec::with_capacity(fields.len());
                                for (fname, fop) in fields {
                                    let (fval, _) = eval_op(
                                        &mut builder,
                                        fop,
                                        &mut local_strings,
                                        &local_vars,
                                        &temp_vars,
                                    )?;
                                    values.push((fname, fval));
                                }
                                for (fname, fval) in values {
                                    if let Some((fidx, _)) =
                                        meta.struct_field_index(type_name, fname)
                                    {
                                        builder.ins().store(
                                            MemFlags::new(),
                                            fval,
                                            ptr,
                                            (fidx * 8) as i32,
                                        );
                                    }
                                }
                                ptr
                            }
                            other => return Err(format!("unsupported FBIP CFG rvalue: {other}")),
                        };

                        match place {
                            MirPlace::Local { id, .. } => {
                                builder.def_var(local_vars[&id.0].0, val);
                            }
                            MirPlace::Temp(tid) => {
                                builder.def_var(temp_vars[&tid.0].0, val);
                            }
                            MirPlace::ReturnSlot => {
                                builder.def_var(ret_var, val);
                            }
                            // A field of a heap record (see `cfg_body_supported`): a heap field
                            // takes the owned value and releases the one it displaces.
                            MirPlace::Field { base, field } => {
                                let (base_ptr, base_ty) =
                                    eval_place(&mut builder, base, &local_vars, &temp_vars)?;
                                let (idx, field_ty) =
                                    meta.record_slot(&base_ty, field).ok_or_else(|| {
                                        format!("unknown field '{field}' of {base_ty}")
                                    })?;
                                let offset = (idx * 8) as i32;
                                let displaced = avocet_mir::needs_rc(&field_ty).then(|| {
                                    builder
                                        .ins()
                                        .load(ptr_ty, MemFlags::new(), base_ptr, offset)
                                });
                                // Tuple elements are whole words (see `float_to_word`).
                                let val = if matches!(base_ty, Ty::Tuple(_)) {
                                    float_to_word(&mut builder, val)
                                } else {
                                    val
                                };
                                builder.ins().store(MemFlags::new(), val, base_ptr, offset);
                                if let Some(old) = displaced {
                                    emit_value_drop(&mut builder, old, &field_ty);
                                }
                            }
                            // An element of a list (see `cfg_body_supported`).
                            MirPlace::Index { base, index } => {
                                let (list, list_ty) =
                                    eval_place(&mut builder, base, &local_vars, &temp_vars)?;
                                let (index, key_ty) = eval_op(
                                    &mut builder,
                                    index,
                                    &mut local_strings,
                                    &local_vars,
                                    &temp_vars,
                                )?;
                                if let Ty::Map { value, .. } = &list_ty {
                                    if key_ty == Ty::Str {
                                        builder.ins().call(rt.dup, &[index]);
                                    }
                                    let val = jit_values::coerce_float(&mut builder, val, value);
                                    let val = float_to_word(&mut builder, val);
                                    builder
                                        .ins()
                                        .call(core_refs["avocet_map_insert"], &[list, index, val]);
                                    continue;
                                }
                                match &list_ty {
                                    // The list takes the new element, which Perceus made owned,
                                    // and the displaced one is released.
                                    Ty::List(e) if avocet_mir::needs_rc(e) => {
                                        let call = builder
                                            .ins()
                                            .call(rt.list_replace, &[list, index, val]);
                                        let old = builder.inst_results(call)[0];
                                        emit_value_drop(&mut builder, old, e);
                                    }
                                    Ty::List(e) if e.is_float() => {
                                        let bits = float_to_word(&mut builder, val);
                                        builder.ins().call(rt.list_set, &[list, index, bits]);
                                    }
                                    _ => {
                                        builder.ins().call(rt.list_set, &[list, index, val]);
                                    }
                                }
                            }
                        }
                    }
                    other => return Err(format!("unsupported FBIP CFG inst: {other}")),
                }
            }

            if let Some((tok_place, old_p, reuse_bb, cow_bb)) = fused_reuse {
                let (old_ptr, _) = eval_place(&mut builder, old_p, &local_vars, &temp_vars)?;
                let hdr = builder.ins().load(types::I64, MemFlags::new(), old_ptr, -8);
                let zero = builder.ins().iconst(types::I64, 0);
                let is_unique = builder.ins().icmp(IntCC::Equal, hdr, zero);
                let fast_tramp = builder.create_block();
                let slow_tramp = builder.create_block();
                builder.set_cold_block(slow_tramp);
                builder.set_cold_block(blocks[cow_bb.0]);
                builder
                    .ins()
                    .brif(is_unique, fast_tramp, &[], slow_tramp, &[]);

                builder.switch_to_block(fast_tramp);
                match tok_place {
                    MirPlace::Local { id, .. } => builder.def_var(local_vars[&id.0].0, old_ptr),
                    MirPlace::Temp(tid) => builder.def_var(temp_vars[&tid.0].0, old_ptr),
                    MirPlace::ReturnSlot => builder.def_var(ret_var, old_ptr),
                    other => {
                        return Err(format!("unsupported FBIP assign target: {other}"));
                    }
                }
                builder.ins().jump(blocks[reuse_bb.0], &[]);

                builder.switch_to_block(slow_tramp);
                let call = builder.ins().call(rt.drop_reuse, &[old_ptr]);
                let slow_tok = builder.inst_results(call)[0];
                match tok_place {
                    MirPlace::Local { id, .. } => builder.def_var(local_vars[&id.0].0, slow_tok),
                    MirPlace::Temp(tid) => builder.def_var(temp_vars[&tid.0].0, slow_tok),
                    MirPlace::ReturnSlot => builder.def_var(ret_var, slow_tok),
                    other => {
                        return Err(format!("unsupported FBIP assign target: {other}"));
                    }
                }
                builder
                    .ins()
                    .brif(slow_tok, blocks[reuse_bb.0], &[], blocks[cow_bb.0], &[]);
                continue;
            }

            match &bb.terminator {
                MirTerminator::Goto { target } => {
                    builder.ins().jump(blocks[target.0], &[]);
                }
                MirTerminator::SwitchReuse {
                    token,
                    reuse_bb,
                    cow_bb,
                } => {
                    let (tok_v, _) = eval_op(
                        &mut builder,
                        token,
                        &mut local_strings,
                        &local_vars,
                        &temp_vars,
                    )?;
                    builder
                        .ins()
                        .brif(tok_v, blocks[reuse_bb.0], &[], blocks[cow_bb.0], &[]);
                }
                MirTerminator::SwitchBool {
                    cond,
                    then_bb,
                    else_bb,
                } => {
                    let (cv, _) = eval_op(
                        &mut builder,
                        cond,
                        &mut local_strings,
                        &local_vars,
                        &temp_vars,
                    )?;
                    builder
                        .ins()
                        .brif(cv, blocks[then_bb.0], &[], blocks[else_bb.0], &[]);
                }
                MirTerminator::SwitchTry {
                    scrutinee,
                    ok_bb,
                    err_bb,
                } => {
                    let (boxed, box_ty) = eval_op(
                        &mut builder,
                        scrutinee,
                        &mut local_strings,
                        &local_vars,
                        &temp_vars,
                    )?;
                    let ok = if matches!(box_ty, Ty::Result { .. }) {
                        let tag = builder.ins().load(types::I64, MemFlags::new(), boxed, 0);
                        builder.ins().icmp_imm(IntCC::Equal, tag, 0)
                    } else {
                        builder.ins().icmp_imm(IntCC::NotEqual, boxed, 0)
                    };
                    builder
                        .ins()
                        .brif(ok, blocks[ok_bb.0], &[], blocks[err_bb.0], &[]);
                }
                MirTerminator::Return { value: Some(v) } => {
                    let (rv, _) =
                        eval_op(&mut builder, v, &mut local_strings, &local_vars, &temp_vars)?;
                    write_back(&mut builder);
                    if let Some(frame) = frame {
                        builder.ins().store(MemFlags::new(), rv, frame, 0);
                        let done = builder.ins().iconst(types::I64, 0);
                        builder.ins().return_(&[done]);
                    } else {
                        builder.ins().return_(&[rv]);
                    }
                }
                MirTerminator::Return { value: None } | MirTerminator::Unreachable => {
                    write_back(&mut builder);
                    let z = if polling {
                        let call = builder
                            .ins()
                            .call(core_refs["avocet_task_current_cancelled"], &[]);
                        let cancelled = builder.inst_results(call)[0];
                        builder.ins().ineg(cancelled)
                    } else {
                        zero_value(&mut builder, ret_clif_ty)
                    };
                    builder.ins().return_(&[z]);
                }
                other => return Err(format!("unsupported FBIP terminator: {other}")),
            }
        }

        builder.seal_all_blocks();
        builder.finalize();
    }

    module
        .define_function(func_id, ctx)
        .map_err(|e| format!("failed to compile native CFG function '{}': {e}", cfg.name))
}

/// Evaluates a struct `invariant` condition in a native body; `fields` are the struct's field
/// values in declaration order. [`jit_ownership::native_invariants`] admits the conditions.
fn emit_invariant_condition(
    builder: &mut FunctionBuilder<'_>,
    expr: &HirExpr,
    fields: &[(Value, Ty)],
    rt: &LocalRtRefs,
    strings: &mut LocalStringSource<'_>,
    ptr_ty: Type,
) -> Result<(Value, Ty), String> {
    let mut eval = |e: &HirExpr| emit_invariant_condition(builder, e, fields, rt, strings, ptr_ty);
    Ok(match &expr.kind {
        HirExprKind::Local(id) => fields
            .get(id.0)
            .cloned()
            .ok_or_else(|| format!("invariant field #{} out of range", id.0))?,
        HirExprKind::IntLit(s) => (
            builder.ins().iconst(types::I64, parse_int_literal(s)?),
            Ty::I64,
        ),
        HirExprKind::FloatLit(s) => (builder.ins().f64const(parse_float_literal(s)?), Ty::F64),
        HirExprKind::BoolLit(b) => (builder.ins().iconst(types::I64, i64::from(*b)), Ty::Bool),
        HirExprKind::StringLit(s) => (strings.emit_static_string(builder, ptr_ty, s)?, Ty::Str),
        HirExprKind::Unary { op, operand } => {
            let (value, ty) = eval(operand)?;
            let value = match op {
                UnaryOp::Neg if ty == Ty::F64 => builder.ins().fneg(value),
                UnaryOp::Neg => builder.ins().ineg(value),
                UnaryOp::Not => builder.ins().bxor_imm(value, 1),
                UnaryOp::Await => return Err("'await' in invariant".to_string()),
            };
            (value, ty)
        }
        HirExprKind::Binary { op, left, right } => {
            let (lv, lty) = eval(left)?;
            let (rv, _) = eval(right)?;
            let comparison = matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge
            );
            let value = match op {
                BinaryOp::And => builder.ins().band(lv, rv),
                BinaryOp::Or => builder.ins().bor(lv, rv),
                _ if lty == Ty::Str => {
                    let call = builder.ins().call(rt.str_eq, &[lv, rv]);
                    let eq = builder.inst_results(call)[0];
                    match op {
                        BinaryOp::Eq => eq,
                        BinaryOp::Ne => builder.ins().bxor_imm(eq, 1),
                        _ => return Err("unsupported string operator in invariant".to_string()),
                    }
                }
                _ => emit_cfg_binop(builder, *op, lv, rv, lty == Ty::F64)?,
            };
            (value, if comparison { Ty::Bool } else { lty })
        }
        HirExprKind::Field { base, field, .. } if field == "len" => {
            let (value, _) = eval(base)?;
            let call = builder.ins().call(rt.str_len, &[value]);
            (builder.inst_results(call)[0], Ty::I64)
        }
        _ => return Err("unsupported invariant expression in native CFG".to_string()),
    })
}

/// Passes `mut` arguments by address: each one, a local, is copied into a fresh stack slot
/// whose address replaces its value. [`reload_mut_args`] copies the callee's writes back;
/// MVS gives the callee exclusive access, so nothing observes the copy in between.
fn spill_mut_args(
    builder: &mut FunctionBuilder<'_>,
    args: &[avocet_mir::MirCfgArg],
    values: &mut [(Value, Ty)],
    local_vars: &HashMap<usize, (Variable, Type, Ty)>,
    ptr_ty: Type,
) -> Result<Vec<(Variable, StackSlot, Type)>, String> {
    let mut spills = Vec::new();
    for (arg, value) in args.iter().zip(values.iter_mut()) {
        if !arg.pass_by_mut {
            continue;
        }
        let MirOperand::Place(MirPlace::Local { id, .. }) = &arg.operand else {
            return Err(format!("unsupported native 'mut' argument {}", arg.operand));
        };
        let (var, ct, _) = local_vars[&id.0];
        let slot =
            builder.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));
        builder.ins().stack_store(value.0, slot, 0);
        value.0 = builder.ins().stack_addr(ptr_ty, slot, 0);
        spills.push((var, slot, ct));
    }
    Ok(spills)
}

/// Reads back the `mut` arguments [`spill_mut_args`] passed by address.
fn reload_mut_args(builder: &mut FunctionBuilder<'_>, spills: &[(Variable, StackSlot, Type)]) {
    for &(var, slot, ct) in spills {
        let value = builder.ins().stack_load(ct, slot, 0);
        builder.def_var(var, value);
    }
}

/// The zero of a Cranelift value type: what an aborted or valueless return yields.
/// Traps with `E3021` (the pre-registered operand of `check`) when `val` lies outside the
/// sized integer range `check` carries, then returns a zero of `ret_ty` from the cold path.
fn emit_native_narrow_check(
    builder: &mut FunctionBuilder<'_>,
    trap: FuncRef,
    ret_ty: Type,
    val: Value,
    (operand, min, max): (i64, i64, i64),
) {
    let offset = builder.ins().iadd_imm(val, min.wrapping_neg());
    let fits = builder
        .ins()
        .icmp_imm(IntCC::UnsignedLessThanOrEqual, offset, max - min);
    let pass = builder.create_block();
    let fail = builder.create_block();
    builder.set_cold_block(fail);
    builder.ins().brif(fits, pass, &[], fail, &[]);
    builder.switch_to_block(fail);
    let id = builder.ins().iconst(types::I64, operand);
    builder.ins().call(trap, &[id]);
    let zero = zero_value(builder, ret_ty);
    builder.ins().return_(&[zero]);
    builder.switch_to_block(pass);
}

fn zero_value(builder: &mut FunctionBuilder<'_>, ty: Type) -> Value {
    match ty {
        types::F64 => builder.ins().f64const(0.0),
        types::F32 => builder.ins().f32const(0.0),
        _ => builder.ins().iconst(ty, 0),
    }
}

fn emit_cfg_binop(
    builder: &mut FunctionBuilder<'_>,
    op: BinaryOp,
    lhs: Value,
    rhs: Value,
    is_float: bool,
) -> Result<Value, String> {
    if is_float {
        Ok(match op {
            BinaryOp::Add => builder.ins().fadd(lhs, rhs),
            BinaryOp::Sub => builder.ins().fsub(lhs, rhs),
            BinaryOp::Mul => builder.ins().fmul(lhs, rhs),
            BinaryOp::Div => builder.ins().fdiv(lhs, rhs),
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge => {
                let cc = match op {
                    BinaryOp::Eq => FloatCC::Equal,
                    BinaryOp::Ne => FloatCC::NotEqual,
                    BinaryOp::Lt => FloatCC::LessThan,
                    BinaryOp::Le => FloatCC::LessThanOrEqual,
                    BinaryOp::Gt => FloatCC::GreaterThan,
                    _ => FloatCC::GreaterThanOrEqual,
                };
                let cmp = builder.ins().fcmp(cc, lhs, rhs);
                builder.ins().uextend(types::I64, cmp)
            }
            _ => return Err(format!("unsupported float op in FBIP CFG: {op:?}")),
        })
    } else {
        Ok(match op {
            BinaryOp::Add => builder.ins().iadd(lhs, rhs),
            BinaryOp::Sub => builder.ins().isub(lhs, rhs),
            BinaryOp::Mul => builder.ins().imul(lhs, rhs),
            BinaryOp::Div => builder.ins().sdiv(lhs, rhs),
            BinaryOp::Mod => builder.ins().srem(lhs, rhs),
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge => {
                let cc = match op {
                    BinaryOp::Eq => IntCC::Equal,
                    BinaryOp::Ne => IntCC::NotEqual,
                    BinaryOp::Lt => IntCC::SignedLessThan,
                    BinaryOp::Le => IntCC::SignedLessThanOrEqual,
                    BinaryOp::Gt => IntCC::SignedGreaterThan,
                    BinaryOp::Ge => IntCC::SignedGreaterThanOrEqual,
                    _ => unreachable!(),
                };
                let cmp = builder.ins().icmp(cc, lhs, rhs);
                builder.ins().uextend(types::I64, cmp)
            }
            _ => return Err(format!("unsupported int op in FBIP CFG: {op:?}")),
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_user_fn<M: Module>(
    module: &mut M,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    func_id: FuncId,
    mir_fn: &MirFn,
    meta: &ProgramMeta<'_>,
    rt_funcs: &RtFuncs,
    const_values: &HashMap<String, ConstVal>,
    traps: &mut TrapTable,
    mut string_src: StringSource<'_>,
    ptr_ty: Type,
) -> Result<(), String> {
    // An FBIP method that native bodies may call releases its values like an FBIP function;
    // the tree body counts no references and would leak the receiver it reuses.
    if mir_fn.sig.is_async && !meta.owned_cfg_fns.contains(&func_id) {
        return Err(format!(
            "async function '{}' needs a native poll frame",
            mir_fn.sig.name
        ));
    }
    if use_fbip_cfg_path(mir_fn) && meta.cfg_callees.values().any(|(id, _)| *id == func_id) {
        return compile_native_cfg_fn(
            module,
            ctx,
            builder_ctx,
            func_id,
            mir_fn,
            meta,
            rt_funcs,
            traps,
            string_src,
            ptr_ty,
        );
    }
    let mut native_body = None;
    // `requires` around an FBIP body that consumes the arguments it is passed, like any FBIP
    // function.
    if let Some(body) = contracted_fbip_general(mir_fn) {
        let mut sig = module.make_signature();
        for p in &mir_fn.sig.params {
            let param_ty = if p.is_mut { ptr_ty } else { clif_val_ty(&p.ty) };
            sig.params.push(AbiParam::new(param_ty));
        }
        sig.returns
            .push(AbiParam::new(clif_val_ty(&mir_fn.sig.return_type)));
        let body_id = module
            .declare_anonymous_function(&sig)
            .map_err(|e| e.to_string())?;
        compile_native_cfg_fn(
            module,
            ctx,
            builder_ctx,
            body_id,
            &body,
            meta,
            rt_funcs,
            traps,
            string_src.reborrow(),
            ptr_ty,
        )?;
        native_body = Some(body_id);
    } else if meta.owned_cfg_fns.contains(&func_id) {
        if mir_fn.contracts.is_empty() {
            return compile_native_cfg_fn(
                module,
                ctx,
                builder_ctx,
                func_id,
                mir_fn,
                meta,
                rt_funcs,
                traps,
                string_src,
                ptr_ty,
            );
        }
        // Contracts are HIR expressions that only the tree translator evaluates. It checks
        // `requires`, snapshots `old(...)` and checks `ensures` around a call to the native
        // body, which borrows the same arguments and returns the owned result.
        // A `mut` parameter is forwarded as the address the wrapper received.
        let mut sig = module.make_signature();
        for p in &mir_fn.sig.params {
            let param_ty = if p.is_mut { ptr_ty } else { clif_val_ty(&p.ty) };
            sig.params.push(AbiParam::new(param_ty));
        }
        sig.returns
            .push(AbiParam::new(clif_val_ty(&mir_fn.sig.return_type)));
        let body_id = module
            .declare_anonymous_function(&sig)
            .map_err(|e| e.to_string())?;
        compile_native_cfg_fn(
            module,
            ctx,
            builder_ctx,
            body_id,
            mir_fn,
            meta,
            rt_funcs,
            traps,
            string_src.reborrow(),
            ptr_ty,
        )?;
        native_body = Some(body_id);
    }
    compile_tree_fn(
        module,
        ctx,
        builder_ctx,
        func_id,
        mir_fn,
        meta,
        rt_funcs,
        const_values,
        traps,
        string_src,
        ptr_ty,
        native_body,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_tree_fn<M: Module>(
    module: &mut M,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    func_id: FuncId,
    mir_fn: &MirFn,
    meta: &ProgramMeta<'_>,
    rt_funcs: &RtFuncs,
    const_values: &HashMap<String, ConstVal>,
    traps: &mut TrapTable,
    string_src: StringSource<'_>,
    ptr_ty: Type,
    unique_body: Option<FuncId>,
) -> Result<(), String> {
    let ret_clif_ty = clif_val_ty(&mir_fn.sig.return_type);
    ctx.clear();
    ctx.func.signature = module.make_signature();
    for p in &mir_fn.sig.params {
        let param_ty = if p.is_mut { ptr_ty } else { clif_val_ty(&p.ty) };
        ctx.func.signature.params.push(AbiParam::new(param_ty));
    }
    ctx.func.signature.returns.push(AbiParam::new(ret_clif_ty));

    let rt = rt_funcs.import_into(module, &mut ctx.func);
    let core_rt = rt_funcs.import_core(module, &mut ctx.func);
    let local_strings = string_src.bind_in_func(module, &mut ctx.func);
    let unique_body = unique_body.map(|id| module.declare_func_in_func(id, &mut ctx.func));
    let local_fn_refs: Vec<Option<FuncRef>> = meta
        .fn_ids
        .iter()
        .map(|opt| opt.map(|id| module.declare_func_in_func(id, &mut ctx.func)))
        .collect();
    let local_method_refs: HashMap<(String, String), (FuncRef, Ty, bool)> = meta
        .methods
        .iter()
        .map(|(k, (fid, rty, is_mut))| {
            (
                k.clone(),
                (
                    module.declare_func_in_func(*fid, &mut ctx.func),
                    rty.clone(),
                    *is_mut,
                ),
            )
        })
        .collect();
    let local_imported_refs: HashMap<(String, String), FuncRef> = meta
        .imported_fns
        .iter()
        .map(|(k, fid)| (k.clone(), module.declare_func_in_func(*fid, &mut ctx.func)))
        .collect();
    let local_foreign_refs: HashMap<(String, String), (FuncRef, avocet_ffi::CFnSig)> = meta
        .foreign_fns
        .iter()
        .map(|(k, (fid, sig))| {
            (
                k.clone(),
                (
                    module.declare_func_in_func(*fid, &mut ctx.func),
                    sig.clone(),
                ),
            )
        })
        .collect();
    let local_unique_fbip_refs: HashMap<usize, FuncRef> = meta
        .unique_fbip_fns
        .iter()
        .map(|(&fn_idx, &fid)| (fn_idx, module.declare_func_in_func(fid, &mut ctx.func)))
        .collect();

    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, builder_ctx);
        let entry_block = builder.create_block();
        builder.append_block_params_for_function_params(entry_block);
        builder.switch_to_block(entry_block);

        let epilogue_block = builder.create_block();
        builder.append_block_param(epilogue_block, ret_clif_ty);

        let mut next_var = 0u32;
        let mut addr_taken = HashSet::new();
        collect_addr_taken_in_block(&mir_fn.body, &mut addr_taken);
        let storage = allocate_locals(
            &mut builder,
            &mir_fn.locals,
            mir_fn.sig.params.len(),
            &addr_taken,
            ptr_ty,
            &mut next_var,
        );

        // Bind incoming ABI parameters into local storage
        let entry_params: Vec<Value> = builder.block_params(entry_block).to_vec();
        for (idx, param) in mir_fn.sig.params.iter().enumerate() {
            let val = entry_params[idx];
            match storage[param.local_id.0] {
                LocalStorage::Reg(var, _) | LocalStorage::MutPtr(var, _) => {
                    builder.def_var(var, val);
                }
                LocalStorage::Slot(slot, _) => {
                    builder.ins().stack_store(val, slot, 0);
                }
            }
        }

        let cow = jit_cow::CowRefs::from_core(|symbol| {
            avocet_rt::core_fn_index(symbol).map(|idx| core_rt[idx])
        })?;
        let cached_list_params =
            hoist_stable_list_params(&mut builder, mir_fn, &storage, ptr_ty, (&rt, &cow, meta))?;

        let (non_neg_locals, list_le_len, list_lt_len, entry_in_bounds) =
            extract_contract_bce_facts(mir_fn, &cached_list_params);

        let is_aot = matches!(local_strings, LocalStringSource::Aot(_));
        let unique_owned_locals = if is_aot && !meta.unique_fbip_fns.is_empty() {
            find_unique_owned_fbip_locals(mir_fn, &addr_taken, &meta.unique_fbip_fns)
        } else {
            HashSet::new()
        };
        let mut tr = FnTranslator {
            builder,
            storage,
            cached_list_params,
            fn_refs: local_fn_refs,
            unique_fbip_refs: local_unique_fbip_refs,
            unique_owned_locals,
            method_refs: local_method_refs,
            imported_fn_refs: local_imported_refs,
            foreign_fn_refs: local_foreign_refs,
            meta,
            rt,
            cow,
            core_rt,
            const_values: const_values.clone(),
            traps,
            strings: local_strings,
            is_aot,
            epilogue_block,
            ret_clif_ty,
            old_vars: Vec::new(),
            old_cursor: 0,
            result_val: None,
            test_name: None,
            ptr_ty,
            terminated: false,
            defer_scopes: vec![Vec::new()],
            in_defer_unwind: false,
            known_true_flags: HashSet::new(),
            loop_exit_flags: HashMap::new(),
            non_neg_locals,
            list_le_len,
            list_lt_len,
            proven_in_bounds: entry_in_bounds,
            invariant_fields: None,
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
        let body_val = if let Some(body) = unique_body {
            let call = tr.builder.ins().call(body, &entry_params);
            Some(tr.builder.inst_results(call)[0])
        } else {
            let value = tr.translate_block(&mir_fn.body)?;
            // The result is stored by the caller: it takes a reference (`translate_stored`).
            if let (Some(value), Some(tail)) = (value, &mir_fn.body.tail_expr)
                && !tr.terminated
                && tr.shareable(&tail.ty)
                && !fresh_value(tail)
            {
                tr.builder.ins().call(tr.rt.dup, &[value]);
            }
            value
        };
        if !tr.terminated {
            let ret_v = body_val.unwrap_or_else(|| tr.zero_val(tr.ret_clif_ty));
            tr.emit_all_defers_lifo()?;
            if !tr.terminated {
                tr.builder.ins().jump(tr.epilogue_block, &[ret_v]);
                tr.terminated = true;
            }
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

/// Compiles one inline `test` and returns whether its body was emitted natively (see
/// `check_jit_audit`).
#[allow(clippy::too_many_arguments)]
fn compile_test_fn(
    module: &mut JITModule,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    func_id: FuncId,
    test: &MirTest,
    meta: &ProgramMeta<'_>,
    rt_funcs: &RtFuncs,
    const_values: &HashMap<String, ConstVal>,
    traps: &mut TrapTable,
    string_pool: &mut StringPool,
    ptr_ty: Type,
) -> Result<bool, String> {
    let native = jit_ownership::use_owned_cfg_test(&test.cfg, meta);
    compile_test_body(
        module,
        ctx,
        builder_ctx,
        func_id,
        test,
        meta,
        rt_funcs,
        const_values,
        traps,
        string_pool,
        ptr_ty,
    )?;
    Ok(native)
}

#[allow(clippy::too_many_arguments)]
fn compile_test_body(
    module: &mut JITModule,
    ctx: &mut cranelift_codegen::Context,
    builder_ctx: &mut FunctionBuilderContext,
    func_id: FuncId,
    test: &MirTest,
    meta: &ProgramMeta<'_>,
    rt_funcs: &RtFuncs,
    const_values: &HashMap<String, ConstVal>,
    traps: &mut TrapTable,
    string_pool: &mut StringPool,
    ptr_ty: Type,
) -> Result<(), String> {
    // A test body that only calls natively lowered functions releases its own heap values.
    if jit_ownership::use_owned_cfg_test(&test.cfg, meta) {
        return compile_native_cfg_body(
            module,
            ctx,
            builder_ctx,
            func_id,
            &test.cfg,
            meta,
            rt_funcs,
            traps,
            StringSource::Jit(string_pool),
            ptr_ty,
            false,
        );
    }
    ctx.clear();
    ctx.func.signature = module.make_signature();
    ctx.func.signature.returns.push(AbiParam::new(types::I64));

    let rt = rt_funcs.import_into(module, &mut ctx.func);
    let core_rt = rt_funcs.import_core(module, &mut ctx.func);
    let local_strings = StringSource::Jit(string_pool).bind_in_func(module, &mut ctx.func);
    let local_fn_refs: Vec<Option<FuncRef>> = meta
        .fn_ids
        .iter()
        .map(|opt| opt.map(|id| module.declare_func_in_func(id, &mut ctx.func)))
        .collect();
    let local_method_refs: HashMap<(String, String), (FuncRef, Ty, bool)> = meta
        .methods
        .iter()
        .map(|(k, (fid, rty, is_mut))| {
            (
                k.clone(),
                (
                    module.declare_func_in_func(*fid, &mut ctx.func),
                    rty.clone(),
                    *is_mut,
                ),
            )
        })
        .collect();
    let local_imported_refs: HashMap<(String, String), FuncRef> = meta
        .imported_fns
        .iter()
        .map(|(k, fid)| (k.clone(), module.declare_func_in_func(*fid, &mut ctx.func)))
        .collect();
    let local_foreign_refs: HashMap<(String, String), (FuncRef, avocet_ffi::CFnSig)> = meta
        .foreign_fns
        .iter()
        .map(|(k, (fid, sig))| {
            (
                k.clone(),
                (
                    module.declare_func_in_func(*fid, &mut ctx.func),
                    sig.clone(),
                ),
            )
        })
        .collect();
    let local_unique_fbip_refs: HashMap<usize, FuncRef> = meta
        .unique_fbip_fns
        .iter()
        .map(|(&fn_idx, &fid)| (fn_idx, module.declare_func_in_func(fid, &mut ctx.func)))
        .collect();

    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, builder_ctx);
        let entry_block = builder.create_block();
        builder.switch_to_block(entry_block);

        let epilogue_block = builder.create_block();
        builder.append_block_param(epilogue_block, types::I64);

        let mut next_var = 0u32;
        let mut addr_taken = HashSet::new();
        collect_addr_taken_in_block(&test.body, &mut addr_taken);
        let storage = allocate_locals(
            &mut builder,
            &test.locals,
            0,
            &addr_taken,
            ptr_ty,
            &mut next_var,
        );
        let cow = jit_cow::CowRefs::from_core(|symbol| {
            avocet_rt::core_fn_index(symbol).map(|idx| core_rt[idx])
        })?;

        let mut tr = FnTranslator {
            builder,
            storage,
            cached_list_params: HashMap::new(),
            fn_refs: local_fn_refs,
            unique_fbip_refs: local_unique_fbip_refs,
            unique_owned_locals: HashSet::new(),
            method_refs: local_method_refs,
            imported_fn_refs: local_imported_refs,
            foreign_fn_refs: local_foreign_refs,
            meta,
            rt,
            cow,
            core_rt,
            const_values: const_values.clone(),
            traps,
            strings: local_strings,
            is_aot: false,
            epilogue_block,
            ret_clif_ty: types::I64,
            old_vars: Vec::new(),
            old_cursor: 0,
            result_val: None,
            test_name: Some(test.name.clone()),
            ptr_ty,
            terminated: false,
            defer_scopes: vec![Vec::new()],
            in_defer_unwind: false,
            known_true_flags: HashSet::new(),
            loop_exit_flags: HashMap::new(),
            non_neg_locals: HashSet::new(),
            list_le_len: HashMap::new(),
            list_lt_len: HashMap::new(),
            proven_in_bounds: HashSet::new(),
            invariant_fields: None,
        };

        let _ = tr.translate_block(&test.body)?;
        if !tr.terminated {
            tr.emit_all_defers_lifo()?;
            if !tr.terminated {
                let zero = tr.builder.ins().iconst(types::I64, 0);
                tr.builder.ins().jump(tr.epilogue_block, &[zero]);
            }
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
    addr_taken: &HashSet<usize>,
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
            } else if addr_taken.contains(&idx) {
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    8,
                    3,
                ));
                LocalStorage::Slot(slot, val_ty)
            } else {
                let var = Variable::from_u32(*next_var);
                *next_var += 1;
                builder.declare_var(var, val_ty);
                if idx >= param_count {
                    let zero = if val_ty == types::F32 {
                        builder.ins().f32const(0.0)
                    } else if val_ty == types::F64 {
                        builder.ins().f64const(0.0)
                    } else {
                        builder.ins().iconst(types::I64, 0)
                    };
                    builder.def_var(var, zero);
                }
                LocalStorage::Reg(var, val_ty)
            }
        })
        .collect()
}

fn collect_addr_taken_in_block(block: &MirBlock, out: &mut HashSet<usize>) {
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let { value, .. } => collect_addr_taken_in_expr(value, out),
            MirStmt::Assign { target, value, .. } => {
                collect_addr_taken_in_expr(target, out);
                collect_addr_taken_in_expr(value, out);
            }
            MirStmt::Return { value: Some(v), .. } | MirStmt::Expr(v) => {
                collect_addr_taken_in_expr(v, out);
            }
            MirStmt::Assert {
                condition, message, ..
            } => {
                collect_addr_taken_in_expr(condition, out);
                if let Some(m) = message {
                    collect_addr_taken_in_expr(m, out);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                collect_addr_taken_in_expr(condition, out);
                collect_addr_taken_in_block(body, out);
            }
            MirStmt::For { iterable, body, .. } => {
                collect_addr_taken_in_expr(iterable, out);
                collect_addr_taken_in_block(body, out);
            }
            MirStmt::Defer { body, .. } => collect_addr_taken_in_expr(body, out),
            MirStmt::Return { value: None, .. } | MirStmt::Const(_) => {}
        }
    }
    if let Some(tail) = &block.tail_expr {
        collect_addr_taken_in_expr(tail, out);
    }
}

fn collect_addr_taken_in_expr(expr: &MirExpr, out: &mut HashSet<usize>) {
    match &expr.kind {
        MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
            collect_addr_taken_in_expr(operand, out);
        }
        MirExprKind::Binary { left, right, .. } => {
            collect_addr_taken_in_expr(left, out);
            collect_addr_taken_in_expr(right, out);
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_addr_taken_in_expr(condition, out);
            collect_addr_taken_in_block(then_branch, out);
            if let Some(eb) = else_branch {
                collect_addr_taken_in_expr(eb, out);
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
            collect_addr_taken_in_block(b, out);
        }
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                collect_addr_taken_in_expr(&f.value, out);
            }
        }
        MirExprKind::Field { base, .. } => collect_addr_taken_in_expr(base, out),
        MirExprKind::ListLit(es) | MirExprKind::TupleLit(es) => {
            for e in es {
                collect_addr_taken_in_expr(e, out);
            }
        }
        MirExprKind::MapLit(entries) => {
            for e in entries {
                collect_addr_taken_in_expr(&e.key, out);
                collect_addr_taken_in_expr(&e.value, out);
            }
        }
        MirExprKind::Index { base, index } => {
            collect_addr_taken_in_expr(base, out);
            collect_addr_taken_in_expr(index, out);
        }
        MirExprKind::Match { scrutinee, arms } => {
            collect_addr_taken_in_expr(scrutinee, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_addr_taken_in_expr(g, out);
                }
                collect_addr_taken_in_expr(&arm.body, out);
            }
        }
        MirExprKind::StringInterp(parts) => {
            for p in parts {
                if let MirStringPart::Expr { expr: e, .. } = p {
                    collect_addr_taken_in_expr(e, out);
                }
            }
        }
        MirExprKind::Lambda { body, .. } => collect_addr_taken_in_expr(body, out),
        MirExprKind::Call { callee, args } => {
            match callee {
                MirCallee::Method {
                    receiver,
                    is_mut_self,
                    ..
                } => {
                    if *is_mut_self && let MirExprKind::Local(id) = receiver.kind {
                        out.insert(id.0);
                    }
                    collect_addr_taken_in_expr(receiver, out);
                }
                MirCallee::Dynamic(inner) => collect_addr_taken_in_expr(inner, out),
                _ => {}
            }
            for a in args {
                if a.pass_by_mut
                    && let MirExprKind::Local(id) = a.expr.kind
                {
                    out.insert(id.0);
                }
                collect_addr_taken_in_expr(&a.expr, out);
            }
        }
        _ => {}
    }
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

/// Hoists `(len, data_ptr)` of stable list parameters (`xs: [T]` or `xs: mut [T]` that are
/// never reassigned, never `.push(...)`-ed, and never forwarded as `mut` arguments) into
/// entry-block SSA registers so tight sorting/parsing/numerical loops avoid reloading
/// `AvocetList` header fields on every element access.
///
/// A cached list whose elements the body assigns is made unique once, at entry (MVS
/// copy-on-write), so its element writes need no check of their own. It is cached only if the
/// body never hands the list itself on (to a binding, a call or a field): no other binding can
/// then come to share it.
fn hoist_stable_list_params(
    builder: &mut FunctionBuilder<'_>,
    mir_fn: &MirFn,
    storage: &[LocalStorage],
    ptr_ty: Type,
    (rt, cow, meta): (&LocalRtRefs, &jit_cow::CowRefs, &ProgramMeta<'_>),
) -> Result<HashMap<usize, (Value, Value)>, String> {
    let mut candidate_ids: HashMap<usize, Ty> = HashMap::new();
    for p in &mir_fn.sig.params {
        if matches!(p.ty, Ty::List(_)) {
            candidate_ids.insert(p.local_id.0, p.ty.clone());
        }
    }
    if candidate_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut invalidated: HashSet<usize> = HashSet::new();
    find_invalidated_lists_in_block(&mir_fn.body, &mut invalidated);
    let (written, handed_on) = list_param_uses(&mir_fn.body);

    let mut cached = HashMap::new();
    for (id, ty) in candidate_ids {
        if invalidated.contains(&id) || written.contains(&id) && handed_on.contains(&id) {
            continue;
        }
        let load = |builder: &mut FunctionBuilder<'_>| match storage[id] {
            LocalStorage::Reg(var, _) => builder.use_var(var),
            LocalStorage::Slot(slot, ty) => builder.ins().stack_load(ty, slot, 0),
            LocalStorage::MutPtr(var, ty) => {
                let p = builder.use_var(var);
                builder.ins().load(ty, MemFlags::new(), p, 0)
            }
        };
        let mut list_ptr = load(builder);
        if written.contains(&id) {
            let (_, done) = jit_cow::branch_if_shared(builder, list_ptr);
            let copy = jit_cow::copy_value(builder, rt, cow, meta, list_ptr, &ty)?;
            jit_cow::release_shared(builder, rt, meta, list_ptr, &ty);
            match storage[id] {
                LocalStorage::Reg(var, _) => builder.def_var(var, copy),
                LocalStorage::Slot(slot, _) => {
                    builder.ins().stack_store(copy, slot, 0);
                }
                LocalStorage::MutPtr(var, _) => {
                    let p = builder.use_var(var);
                    builder.ins().store(MemFlags::new(), copy, p, 0);
                }
            }
            builder.ins().jump(done, &[]);
            builder.switch_to_block(done);
            list_ptr = load(builder);
        }
        let len = builder.ins().load(types::I64, MemFlags::new(), list_ptr, 0);
        let data = builder.ins().load(ptr_ty, MemFlags::new(), list_ptr, 16);
        cached.insert(id, (len, data));
    }
    Ok(cached)
}

/// `(written, handed_on)` locals of a body: those an element assignment writes into
/// (`xs[i] = v`), and those used as a value other than the list an element or the length is
/// read from.
fn list_param_uses(body: &MirBlock) -> (HashSet<usize>, HashSet<usize>) {
    let mut written = HashSet::new();
    let mut all: HashMap<usize, usize> = HashMap::new();
    let mut read_through: HashMap<usize, usize> = HashMap::new();
    fn path_root(expr: &MirExpr) -> Option<usize> {
        match &expr.kind {
            MirExprKind::Local(id) => Some(id.0),
            MirExprKind::Field { base, .. } | MirExprKind::Index { base, .. } => path_root(base),
            _ => None,
        }
    }
    // An update below the list (`xs[i] = v`, `xs[i].x = v`) may replace it by a copy.
    avocet_mir::visit_block_stmts(body, &mut |stmt| {
        if let MirStmt::Assign { target, .. } = stmt
            && matches!(
                target.kind,
                MirExprKind::Index { .. } | MirExprKind::Field { .. }
            )
            && let Some(id) = path_root(target)
        {
            written.insert(id);
        }
    });
    avocet_mir::visit_block_exprs(body, &mut |e| {
        if let MirExprKind::Call {
            callee: MirCallee::Method { receiver, .. },
            ..
        } = &e.kind
            && let Some(id) = path_root(receiver)
        {
            written.insert(id);
        }
    });
    avocet_mir::visit_block_exprs(body, &mut |e| {
        let base = match &e.kind {
            MirExprKind::Local(id) => {
                *all.entry(id.0).or_default() += 1;
                return;
            }
            MirExprKind::Index { base, .. } | MirExprKind::Field { base, .. } => base,
            MirExprKind::Call {
                callee:
                    MirCallee::Method {
                        receiver, method, ..
                    },
                ..
            } if method == "len" => receiver,
            _ => return,
        };
        if let MirExprKind::Local(id) = base.kind {
            *read_through.entry(id.0).or_default() += 1;
        }
    });
    let handed_on = all
        .into_iter()
        .filter(|(id, n)| read_through.get(id).copied().unwrap_or(0) < *n)
        .map(|(id, _)| id)
        .collect();
    (written, handed_on)
}

/// A value no binding holds yet: a construction, or the result of a call (which returns a
/// value of its own: see `translate_stored`).
fn fresh_value(expr: &MirExpr) -> bool {
    matches!(
        expr.kind,
        MirExprKind::StructLit { .. }
            | MirExprKind::ListLit(_)
            | MirExprKind::TupleLit(_)
            | MirExprKind::Call {
                callee: MirCallee::Function(_) | MirCallee::ImportedFunction { .. },
                ..
            }
    )
}

fn find_invalidated_lists_in_block(block: &MirBlock, out: &mut HashSet<usize>) {
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let { value, .. } => find_invalidated_lists_in_expr(value, out),
            MirStmt::Assign { target, value, .. } => {
                if let MirExprKind::Local(id) = target.kind {
                    out.insert(id.0);
                }
                find_invalidated_lists_in_expr(target, out);
                find_invalidated_lists_in_expr(value, out);
            }
            MirStmt::Return { value: Some(v), .. } | MirStmt::Expr(v) => {
                find_invalidated_lists_in_expr(v, out);
            }
            MirStmt::Assert {
                condition, message, ..
            } => {
                find_invalidated_lists_in_expr(condition, out);
                if let Some(m) = message {
                    find_invalidated_lists_in_expr(m, out);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                find_invalidated_lists_in_expr(condition, out);
                find_invalidated_lists_in_block(body, out);
            }
            MirStmt::For { iterable, body, .. } => {
                find_invalidated_lists_in_expr(iterable, out);
                find_invalidated_lists_in_block(body, out);
            }
            MirStmt::Defer { body, .. } => find_invalidated_lists_in_expr(body, out),
            MirStmt::Return { value: None, .. } | MirStmt::Const(_) => {}
        }
    }
    if let Some(tail) = &block.tail_expr {
        find_invalidated_lists_in_expr(tail, out);
    }
}

fn find_invalidated_lists_in_expr(expr: &MirExpr, out: &mut HashSet<usize>) {
    match &expr.kind {
        MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
            find_invalidated_lists_in_expr(operand, out);
        }
        MirExprKind::Binary { left, right, .. } => {
            find_invalidated_lists_in_expr(left, out);
            find_invalidated_lists_in_expr(right, out);
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            find_invalidated_lists_in_expr(condition, out);
            find_invalidated_lists_in_block(then_branch, out);
            if let Some(eb) = else_branch {
                find_invalidated_lists_in_expr(eb, out);
            }
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
            find_invalidated_lists_in_block(b, out);
        }
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                find_invalidated_lists_in_expr(&f.value, out);
            }
        }
        MirExprKind::Field { base, .. } => find_invalidated_lists_in_expr(base, out),
        MirExprKind::ListLit(es) | MirExprKind::TupleLit(es) => {
            for e in es {
                find_invalidated_lists_in_expr(e, out);
            }
        }
        MirExprKind::MapLit(entries) => {
            for e in entries {
                find_invalidated_lists_in_expr(&e.key, out);
                find_invalidated_lists_in_expr(&e.value, out);
            }
        }
        MirExprKind::Index { base, index } => {
            find_invalidated_lists_in_expr(base, out);
            find_invalidated_lists_in_expr(index, out);
        }
        MirExprKind::Match { scrutinee, arms } => {
            find_invalidated_lists_in_expr(scrutinee, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    find_invalidated_lists_in_expr(g, out);
                }
                find_invalidated_lists_in_expr(&arm.body, out);
            }
        }
        MirExprKind::Call { callee, args } => {
            match callee {
                MirCallee::Method {
                    receiver,
                    method,
                    is_mut_self,
                } => {
                    if (*is_mut_self || method == "push")
                        && let MirExprKind::Local(id) = receiver.kind
                    {
                        out.insert(id.0);
                    }
                    find_invalidated_lists_in_expr(receiver, out);
                }
                MirCallee::Dynamic(inner) => {
                    // Method-style calls on list locals lowered as `Dynamic(Field { base, .. })`
                    // (e.g. `log.push(0)` on a `mut [T]` parameter) may mutate the list header.
                    if let MirExprKind::Field { base, .. } = &inner.kind
                        && let MirExprKind::Local(id) = base.kind
                    {
                        out.insert(id.0);
                    }
                    find_invalidated_lists_in_expr(inner, out);
                }
                _ => {}
            }
            for a in args {
                if a.pass_by_mut
                    && let MirExprKind::Local(id) = a.expr.kind
                {
                    out.insert(id.0);
                }
                find_invalidated_lists_in_expr(&a.expr, out);
            }
        }
        _ => {}
    }
}

struct FnTranslator<'a, 'b, 'c> {
    builder: FunctionBuilder<'a>,
    storage: Vec<LocalStorage>,
    cached_list_params: HashMap<usize, (Value, Value)>,
    fn_refs: Vec<Option<FuncRef>>,
    unique_fbip_refs: HashMap<usize, FuncRef>,
    unique_owned_locals: HashSet<usize>,
    method_refs: HashMap<(String, String), (FuncRef, Ty, bool)>,
    imported_fn_refs: HashMap<(String, String), FuncRef>,
    /// RFC-0004 `use c` functions: `(module, name) -> (FuncRef, C prototype)` (Week 42).
    foreign_fn_refs: HashMap<(String, String), (FuncRef, avocet_ffi::CFnSig)>,
    meta: &'c ProgramMeta<'c>,
    rt: LocalRtRefs,
    /// Per-function refs to `avocet_rt::CORE_FNS` (Week 49 `std.core` / `std.collections`).
    core_rt: Vec<FuncRef>,
    /// The runtime copies of MVS copy-on-write (see [`FnTranslator::unique_path`]).
    cow: jit_cow::CowRefs,
    const_values: HashMap<String, ConstVal>,
    traps: &'b mut TrapTable,
    strings: LocalStringSource<'b>,
    is_aot: bool,
    epilogue_block: Block,
    ret_clif_ty: Type,
    old_vars: Vec<Variable>,
    old_cursor: usize,
    result_val: Option<Value>,
    test_name: Option<String>,
    ptr_ty: Type,
    terminated: bool,
    defer_scopes: Vec<Vec<MirExpr>>,
    in_defer_unwind: bool,
    /// Locals currently known to hold boolean `true` at the current straight-line point
    /// (enables flag-loop jump threading without needing a `break` keyword).
    known_true_flags: HashSet<usize>,
    /// Active loop-exit flag locals mapped directly to their enclosing `while` exit block.
    loop_exit_flags: HashMap<usize, Block>,
    /// Locals proven `>= 0` across the function (via `requires` contracts or monotone non-neg defs).
    non_neg_locals: HashSet<usize>,
    /// Stable list parameters paired with locals proven `<= list.len` (via `requires` contracts).
    list_le_len: HashMap<usize, HashSet<usize>>,
    /// Stable list parameters paired with locals proven `< list.len` (via `requires` contracts).
    list_lt_len: HashMap<usize, HashSet<usize>>,
    /// `(list_local_id, idx_local_id)` pairs currently proven `0 <= idx < list.len` at this point.
    proven_in_bounds: HashSet<(usize, usize)>,
    /// Field values of the struct whose `invariant` is being evaluated: inside an invariant,
    /// `HirExprKind::Local(i)` names field `i` (see [`Self::emit_invariant_checks`]).
    invariant_fields: Option<Vec<Value>>,
}

impl<'a, 'b, 'c> FnTranslator<'a, 'b, 'c> {
    fn zero_val(&mut self, ty: Type) -> Value {
        if ty == types::F32 {
            self.builder.ins().f32const(0.0)
        } else if ty == types::F64 {
            self.builder.ins().f64const(0.0)
        } else {
            self.builder.ins().iconst(types::I64, 0)
        }
    }

    fn box_to_i64(&mut self, val: Value, ty: &Ty) -> Value {
        match clif_val_ty(ty) {
            types::F64 => self.builder.ins().bitcast(types::I64, MemFlags::new(), val),
            types::F32 => {
                let b32 = self.builder.ins().bitcast(types::I32, MemFlags::new(), val);
                self.builder.ins().uextend(types::I64, b32)
            }
            _ => val,
        }
    }

    fn unbox_from_i64(&mut self, val: Value, ty: &Ty) -> Value {
        match clif_val_ty(ty) {
            types::F64 => self.builder.ins().bitcast(types::F64, MemFlags::new(), val),
            types::F32 => {
                let b32 = self.builder.ins().ireduce(types::I32, val);
                self.builder.ins().bitcast(types::F32, MemFlags::new(), b32)
            }
            _ => val,
        }
    }

    fn emit_list_len_inline(&mut self, list_ptr: Value) -> Value {
        let non_null_bb = self.builder.create_block();
        let null_bb = self.builder.create_block();
        let merge_bb = self.builder.create_block();
        self.builder.append_block_param(merge_bb, types::I64);

        let zero = self.builder.ins().iconst(types::I64, 0);
        let is_valid = self.builder.ins().icmp(IntCC::NotEqual, list_ptr, zero);
        self.builder
            .ins()
            .brif(is_valid, non_null_bb, &[], null_bb, &[]);

        self.builder.switch_to_block(non_null_bb);
        let len = self
            .builder
            .ins()
            .load(types::I64, MemFlags::new(), list_ptr, 0);
        self.builder.ins().jump(merge_bb, &[len]);

        self.builder.switch_to_block(null_bb);
        let z = self.builder.ins().iconst(types::I64, 0);
        self.builder.ins().jump(merge_bb, &[z]);

        self.builder.switch_to_block(merge_bb);
        self.builder.block_params(merge_bb)[0]
    }

    /// Inline fast-path for `list.push(val)`: when `len < cap`, writes `data[len] = val`
    /// and increments `list.len` directly without a C-ABI call; calls `avocet_list_push`
    /// only on geometric capacity growth (`O(log N)` calls total).
    fn emit_list_push_inline(&mut self, list_ptr: Value, boxed_val: Value) {
        let fast_bb = self.builder.create_block();
        let grow_bb = self.builder.create_block();
        self.builder.set_cold_block(grow_bb);
        let done_bb = self.builder.create_block();

        let len = self
            .builder
            .ins()
            .load(types::I64, MemFlags::new(), list_ptr, 0);
        let cap = self
            .builder
            .ins()
            .load(types::I64, MemFlags::new(), list_ptr, 8);
        let has_cap = self.builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
        self.builder.ins().brif(has_cap, fast_bb, &[], grow_bb, &[]);

        self.builder.switch_to_block(fast_bb);
        let data_ptr = self
            .builder
            .ins()
            .load(self.ptr_ty, MemFlags::new(), list_ptr, 16);
        let byte_off = self.builder.ins().ishl_imm(len, 3);
        let elem_ptr = self.builder.ins().iadd(data_ptr, byte_off);
        self.builder
            .ins()
            .store(MemFlags::new(), boxed_val, elem_ptr, 0);
        let new_len = self.builder.ins().iadd_imm(len, 1);
        self.builder
            .ins()
            .store(MemFlags::new(), new_len, list_ptr, 0);
        self.builder.ins().jump(done_bb, &[]);

        self.builder.switch_to_block(grow_bb);
        self.builder
            .ins()
            .call(self.rt.list_push, &[list_ptr, boxed_val]);
        self.builder.ins().jump(done_bb, &[]);

        self.builder.switch_to_block(done_bb);
    }

    /// Branchless unchecked element load used ONLY when contract/control-flow BCE has
    /// statically proven `0 <= idx < list.len` (zero merge blocks -> enables Cranelift GVN!).
    fn emit_list_get_unchecked(&mut self, data_ptr: Value, idx_val: Value) -> Value {
        let byte_off = self.builder.ins().ishl_imm(idx_val, 3);
        let elem_ptr = self.builder.ins().iadd(data_ptr, byte_off);
        self.builder
            .ins()
            .load(types::I64, MemFlags::new(), elem_ptr, 0)
    }

    /// Branchless unchecked element store used ONLY when `0 <= idx < list.len` is proven.
    fn emit_list_set_unchecked(&mut self, data_ptr: Value, idx_val: Value, boxed_val: Value) {
        let byte_off = self.builder.ins().ishl_imm(idx_val, 3);
        let elem_ptr = self.builder.ins().iadd(data_ptr, byte_off);
        self.builder
            .ins()
            .store(MemFlags::new(), boxed_val, elem_ptr, 0);
    }

    fn emit_list_get_cached(&mut self, len: Value, data_ptr: Value, idx_val: Value) -> Value {
        let fast_bb = self.builder.create_block();
        let oob_bb = self.builder.create_block();
        self.builder.set_cold_block(oob_bb);
        let merge_bb = self.builder.create_block();
        self.builder.append_block_param(merge_bb, types::I64);

        let in_bounds = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, idx_val, len);
        self.builder
            .ins()
            .brif(in_bounds, fast_bb, &[], oob_bb, &[]);

        self.builder.switch_to_block(fast_bb);
        let byte_off = self.builder.ins().ishl_imm(idx_val, 3);
        let elem_ptr = self.builder.ins().iadd(data_ptr, byte_off);
        let val = self
            .builder
            .ins()
            .load(types::I64, MemFlags::new(), elem_ptr, 0);
        self.builder.ins().jump(merge_bb, &[val]);

        self.builder.switch_to_block(oob_bb);
        let fallback = self.builder.ins().iconst(types::I64, 0);
        self.builder.ins().jump(merge_bb, &[fallback]);

        self.builder.switch_to_block(merge_bb);
        self.builder.block_params(merge_bb)[0]
    }

    fn emit_list_set_cached(
        &mut self,
        len: Value,
        data_ptr: Value,
        idx_val: Value,
        boxed_val: Value,
    ) {
        let fast_bb = self.builder.create_block();
        let done_bb = self.builder.create_block();

        let in_bounds = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, idx_val, len);
        self.builder
            .ins()
            .brif(in_bounds, fast_bb, &[], done_bb, &[]);

        self.builder.switch_to_block(fast_bb);
        let byte_off = self.builder.ins().ishl_imm(idx_val, 3);
        let elem_ptr = self.builder.ins().iadd(data_ptr, byte_off);
        self.builder
            .ins()
            .store(MemFlags::new(), boxed_val, elem_ptr, 0);
        self.builder.ins().jump(done_bb, &[]);

        self.builder.switch_to_block(done_bb);
    }

    /// Inline fast-path for `list[idx]` directly accessing `AvocetList { len@0, cap@8, data@16 }`
    /// with a single unsigned bounds check (0 C-ABI calls in hot sorting/parsing/numeric loops).
    fn emit_list_get_inline(&mut self, list_ptr: Value, idx_val: Value) -> Value {
        let fast_bb = self.builder.create_block();
        let oob_bb = self.builder.create_block();
        self.builder.set_cold_block(oob_bb);
        let merge_bb = self.builder.create_block();
        self.builder.append_block_param(merge_bb, types::I64);

        let len = self
            .builder
            .ins()
            .load(types::I64, MemFlags::new(), list_ptr, 0);
        let in_bounds = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, idx_val, len);
        self.builder
            .ins()
            .brif(in_bounds, fast_bb, &[], oob_bb, &[]);

        self.builder.switch_to_block(fast_bb);
        let data_ptr = self
            .builder
            .ins()
            .load(self.ptr_ty, MemFlags::new(), list_ptr, 16);
        let byte_off = self.builder.ins().ishl_imm(idx_val, 3);
        let elem_ptr = self.builder.ins().iadd(data_ptr, byte_off);
        let val = self
            .builder
            .ins()
            .load(types::I64, MemFlags::new(), elem_ptr, 0);
        self.builder.ins().jump(merge_bb, &[val]);

        self.builder.switch_to_block(oob_bb);
        let fallback = self.builder.ins().iconst(types::I64, 0);
        self.builder.ins().jump(merge_bb, &[fallback]);

        self.builder.switch_to_block(merge_bb);
        self.builder.block_params(merge_bb)[0]
    }

    /// Inline fast-path for `list[idx] = val` directly writing `AvocetList.data[idx]`.
    fn emit_list_set_inline(&mut self, list_ptr: Value, idx_val: Value, boxed_val: Value) {
        let fast_bb = self.builder.create_block();
        let done_bb = self.builder.create_block();

        let len = self
            .builder
            .ins()
            .load(types::I64, MemFlags::new(), list_ptr, 0);
        let in_bounds = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, idx_val, len);
        self.builder
            .ins()
            .brif(in_bounds, fast_bb, &[], done_bb, &[]);

        self.builder.switch_to_block(fast_bb);
        let data_ptr = self
            .builder
            .ins()
            .load(self.ptr_ty, MemFlags::new(), list_ptr, 16);
        let byte_off = self.builder.ins().ishl_imm(idx_val, 3);
        let elem_ptr = self.builder.ins().iadd(data_ptr, byte_off);
        self.builder
            .ins()
            .store(MemFlags::new(), boxed_val, elem_ptr, 0);
        self.builder.ins().jump(done_bb, &[]);

        self.builder.switch_to_block(done_bb);
    }

    fn emit_string_literal(&mut self, s: &str) -> Result<Value, String> {
        let payload = self
            .strings
            .emit_static_string(&mut self.builder, self.ptr_ty, s)?;
        let pv = self.builder.ins().iadd_imm(payload, 8);
        let lv = self.builder.ins().iconst(types::I64, s.len() as i64);
        let call = self.builder.ins().call(self.rt.str_new, &[pv, lv]);
        Ok(self.builder.inst_results(call)[0])
    }

    fn local_clif_ty(&self, id: LocalId) -> Type {
        match self.storage[id.0] {
            LocalStorage::Reg(_, ty) | LocalStorage::Slot(_, ty) | LocalStorage::MutPtr(_, ty) => {
                ty
            }
        }
    }

    fn load_local(&mut self, id: LocalId) -> Value {
        match self.storage[id.0] {
            LocalStorage::Reg(var, _) => self.builder.use_var(var),
            LocalStorage::Slot(slot, ty) => self.builder.ins().stack_load(ty, slot, 0),
            LocalStorage::MutPtr(var, ty) => {
                let ptr = self.builder.use_var(var);
                self.builder.ins().load(ty, MemFlags::new(), ptr, 0)
            }
        }
    }

    fn store_local(&mut self, id: LocalId, val: Value) {
        match self.storage[id.0] {
            LocalStorage::Reg(var, _) => {
                self.builder.def_var(var, val);
            }
            LocalStorage::Slot(slot, _) => {
                self.builder.ins().stack_store(val, slot, 0);
            }
            LocalStorage::MutPtr(var, _) => {
                let ptr = self.builder.use_var(var);
                self.builder.ins().store(MemFlags::new(), val, ptr, 0);
            }
        }
    }

    /// Whether a value of type `ty` is a record, tuple, list or pool: an object an in-place
    /// update may write into, which MVS copy-on-write must see shared when it is.
    fn shareable(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::List(_))
            || matches!(ty, Ty::Tuple(elems) if !elems.is_empty())
            || self.meta.struct_def(ty).is_some()
            || jit_ownership::pool_elem(ty).is_some()
    }

    /// Translates a value that is stored: in a binding, a field, an element, a constructor or
    /// the result. The tree translator counts no other references, so a stored value that some
    /// other binding may also hold (anything but a fresh construction or a call result) takes a
    /// reference here, and copy-on-write ([`Self::unique_path`]) sees it shared.
    fn translate_stored(&mut self, expr: &MirExpr) -> Result<Value, String> {
        let value = self.translate_expr(expr)?;
        if !self.terminated && self.shareable(&expr.ty) && !fresh_value(expr) {
            self.builder.ins().call(self.rt.dup, &[value]);
        }
        Ok(value)
    }

    /// MVS copy-on-write of the target of an in-place update: makes each record, tuple, list or
    /// pool on the path of `expr` unique, root first (`o`, `o.inner`, `o.inner.items` for
    /// `o.inner.items[i] = v`). A shared one is replaced, where the path holds it, by a copy of
    /// its own. Returns the value of `expr`, each sub-expression evaluated once.
    fn unique_path(&mut self, expr: &MirExpr) -> Result<Value, String> {
        match &expr.kind {
            MirExprKind::Local(id) => {
                let id = *id;
                let value = self.load_local(id);
                if !self.shareable(&expr.ty) {
                    return Ok(value);
                }
                let (copy, done) = self.begin_copy(value, &expr.ty)?;
                self.store_local(id, copy);
                self.finish_copy(done);
                Ok(self.load_local(id))
            }
            MirExprKind::Field { base, field } => {
                let record = self.unique_path(base)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let index = match &base.ty {
                    Ty::Tuple(_) => field.parse::<usize>().ok(),
                    ty => self
                        .meta
                        .struct_field_index(&target_type_name(ty), field)
                        .map(|(i, _)| i),
                }
                .ok_or_else(|| format!("unknown field '{field}' of {}", base.ty))?;
                let offset = (index * 8) as i32;
                let clif = clif_val_ty(&expr.ty);
                let value = self
                    .builder
                    .ins()
                    .load(clif, MemFlags::new(), record, offset);
                if !self.shareable(&expr.ty) {
                    return Ok(value);
                }
                let (copy, done) = self.begin_copy(value, &expr.ty)?;
                self.builder
                    .ins()
                    .store(MemFlags::new(), copy, record, offset);
                self.finish_copy(done);
                Ok(self
                    .builder
                    .ins()
                    .load(clif, MemFlags::new(), record, offset))
            }
            MirExprKind::Index { base, index } => {
                let list = self.unique_path(base)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let idx = self.translate_expr(index)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let raw = self.emit_list_get_inline(list, idx);
                if !self.shareable(&expr.ty) {
                    return Ok(self.unbox_from_i64(raw, &expr.ty));
                }
                let (copy, done) = self.begin_copy(raw, &expr.ty)?;
                self.emit_list_set_inline(list, idx, copy);
                self.finish_copy(done);
                Ok(self.emit_list_get_inline(list, idx))
            }
            _ => self.translate_expr(expr),
        }
    }

    /// Starts the copy of `value` if it is shared: returns the copy, in a block that the caller
    /// ends by storing the copy where `value` was and calling [`Self::finish_copy`].
    fn begin_copy(&mut self, value: Value, ty: &Ty) -> Result<(Value, Block), String> {
        let (_, done) = jit_cow::branch_if_shared(&mut self.builder, value);
        let copy =
            jit_cow::copy_value(&mut self.builder, &self.rt, &self.cow, self.meta, value, ty)?;
        jit_cow::release_shared(&mut self.builder, &self.rt, self.meta, value, ty);
        Ok((copy, done))
    }

    fn finish_copy(&mut self, done: Block) {
        self.builder.ins().jump(done, &[]);
        self.builder.switch_to_block(done);
    }

    fn addr_of_local(&mut self, id: LocalId) -> Value {
        match self.storage[id.0] {
            LocalStorage::Slot(slot, _) => self.builder.ins().stack_addr(self.ptr_ty, slot, 0),
            LocalStorage::MutPtr(var, _) => self.builder.use_var(var),
            LocalStorage::Reg(_, _) => {
                unreachable!("address-taken local must be allocated as Slot or MutPtr")
            }
        }
    }

    fn emit_scope_defers_lifo(&mut self, defers: Vec<MirExpr>) -> Result<(), String> {
        if defers.is_empty() || self.in_defer_unwind {
            return Ok(());
        }
        let prev = self.in_defer_unwind;
        self.in_defer_unwind = true;
        for expr in defers.into_iter().rev() {
            if self.terminated {
                break;
            }
            let _ = self.translate_expr(&expr)?;
        }
        self.in_defer_unwind = prev;
        Ok(())
    }

    fn emit_all_defers_lifo(&mut self) -> Result<(), String> {
        if self.in_defer_unwind {
            return Ok(());
        }
        let all: Vec<MirExpr> = self
            .defer_scopes
            .iter()
            .rev()
            .flat_map(|s| s.iter().rev().cloned())
            .collect();
        if all.is_empty() {
            return Ok(());
        }
        let prev = self.in_defer_unwind;
        self.in_defer_unwind = true;
        for expr in all {
            if self.terminated {
                break;
            }
            let _ = self.translate_expr(&expr)?;
        }
        self.in_defer_unwind = prev;
        Ok(())
    }

    /// Evaluates every `invariant` of struct `struct_name` against the value at `ptr` and traps
    /// with `E3014` on the first false one. `site_span` is the construction or assignment that
    /// produced the value; `phase` is `"construct"` or `"field_assign"`.
    fn emit_invariant_checks(
        &mut self,
        struct_name: &str,
        ptr: Value,
        site_span: ByteSpan,
        phase: &str,
    ) -> Result<(), String> {
        let meta = self.meta;
        let Some(sdef) = meta
            .struct_by_name
            .get(struct_name)
            .and_then(|&idx| meta.structs.get(idx))
        else {
            return Ok(());
        };
        if sdef.invariants.is_empty() {
            return Ok(());
        }
        let fields: Vec<Value> = sdef
            .fields
            .iter()
            .enumerate()
            .map(|(i, f)| {
                self.builder
                    .ins()
                    .load(clif_val_ty(&f.ty), MemFlags::new(), ptr, (i * 8) as i32)
            })
            .collect();
        let outer = self.invariant_fields.replace(fields);
        let mut result = Ok(());
        for inv in &sdef.invariants {
            let trap_id = self.traps.register_invariant(
                sdef.name.clone(),
                inv.raw_text.clone(),
                inv.span,
                site_span,
                phase.to_string(),
            );
            match self.translate_hir_expr(&inv.condition) {
                Ok(cond) if !self.terminated => self.emit_check_or_trap(cond, trap_id),
                Ok(_) => break,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        self.invariant_fields = outer;
        result
    }

    /// Integer `/` and `%` with run-time checks: a zero divisor raises `E3020`, and
    /// `i64::MIN / -1` wraps (quotient `i64::MIN`, remainder `0`) instead of faulting the CPU.
    fn emit_checked_idiv(&mut self, lhs: Value, rhs: Value, is_rem: bool, span: ByteSpan) -> Value {
        let trap_id = self.traps.register_division_by_zero(span);
        let nonzero = self.builder.ins().icmp_imm(IntCC::NotEqual, rhs, 0);
        self.emit_check_or_trap(nonzero, trap_id);
        let ty = self.builder.func.dfg.value_type(rhs);
        let is_neg1 = self.builder.ins().icmp_imm(IntCC::Equal, rhs, -1);
        let one = self.builder.ins().iconst(ty, 1);
        let safe = self.builder.ins().select(is_neg1, one, rhs);
        if is_rem {
            let r = self.builder.ins().srem(lhs, safe);
            let zero = self.builder.ins().iconst(ty, 0);
            self.builder.ins().select(is_neg1, zero, r)
        } else {
            let q = self.builder.ins().sdiv(lhs, safe);
            let neg = self.builder.ins().ineg(lhs);
            self.builder.ins().select(is_neg1, neg, q)
        }
    }

    /// Raises `E3021` unless `val`, the exact result of arithmetic on `ty`, lies in its range.
    /// Values of a sized integer type narrower than 64 bits live in 64-bit registers, where
    /// `+`, `-`, `*`, `/` and negation of in-range operands never wrap (an unsigned 32-bit
    /// product is exact as an unsigned 64-bit value), so one unsigned comparison of
    /// `val - min` against `max - min` decides it. Other types are left alone.
    fn emit_narrow_int_check(&mut self, val: Value, ty: &Ty, span: ByteSpan) {
        let Some((min, max)) = ty.narrow_int_range() else {
            return;
        };
        if self.terminated {
            return;
        }
        let trap_id = self.traps.register_integer_overflow(span, ty.to_string());
        let offset = self.builder.ins().iadd_imm(val, min.wrapping_neg());
        let in_range =
            self.builder
                .ins()
                .icmp_imm(IntCC::UnsignedLessThanOrEqual, offset, max - min);
        self.emit_check_or_trap(in_range, trap_id);
    }

    /// [`Self::apply_assign_op`] for statement sites that know the right-hand side's span, so
    /// an integer `/=` gets the divide-by-zero check of [`Self::emit_checked_idiv`]. `target`
    /// is the assigned place's type and the statement's span: a compound assignment to a sized
    /// integer gets the range check of [`Self::emit_narrow_int_check`].
    fn apply_assign_op_at(
        &mut self,
        op: AssignOp,
        lhs: Value,
        rhs: Value,
        is_float: bool,
        rhs_span: ByteSpan,
        target: (&Ty, ByteSpan),
    ) -> Value {
        let val = if op == AssignOp::DivAssign && !is_float {
            self.emit_checked_idiv(lhs, rhs, false, rhs_span)
        } else {
            self.apply_assign_op(op, lhs, rhs, is_float)
        };
        if op != AssignOp::Assign {
            self.emit_narrow_int_check(val, target.0, target.1);
        }
        val
    }

    fn emit_check_or_trap(&mut self, cond: Value, trap_id: u32) {
        let pass_block = self.builder.create_block();
        let fail_block = self.builder.create_block();
        self.builder.set_cold_block(fail_block);
        self.builder
            .ins()
            .brif(cond, pass_block, &[], fail_block, &[]);

        self.builder.switch_to_block(fail_block);
        let operand = if self.is_aot {
            self.traps.aot_operand(trap_id)
        } else {
            i64::from(trap_id)
        };
        let id_val = self.builder.ins().iconst(types::I64, operand);
        self.builder.ins().call(self.rt.trap, &[id_val]);
        let zero = self.zero_val(self.ret_clif_ty);
        self.builder.ins().return_(&[zero]);

        self.builder.switch_to_block(pass_block);
        self.terminated = false;
    }

    fn emit_trap_unwind_check(&mut self) {
        let call = self.builder.ins().call(self.rt.has_trap, &[]);
        let trapped = self.builder.inst_results(call)[0];
        let abort_block = self.builder.create_block();
        self.builder.set_cold_block(abort_block);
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
        self.defer_scopes.push(Vec::new());
        for (idx, stmt) in block.stmts.iter().enumerate() {
            if self.terminated {
                break;
            }
            let remaining = &block.stmts[idx + 1..];
            self.translate_stmt_with_rest(stmt, remaining, block.tail_expr.as_deref())?;
        }
        let tail = if self.terminated {
            None
        } else if let Some(tail) = &block.tail_expr {
            Some(self.translate_expr(tail)?)
        } else {
            None
        };
        let scope_defers = self.defer_scopes.pop().unwrap_or_default();
        if !self.terminated {
            self.emit_scope_defers_lifo(scope_defers)?;
        }
        Ok(tail)
    }

    fn translate_stmt_with_rest(
        &mut self,
        stmt: &MirStmt,
        remaining_stmts: &[MirStmt],
        tail_expr: Option<&MirExpr>,
    ) -> Result<(), String> {
        match stmt {
            MirStmt::Let {
                local_id, value, ..
            } => {
                let val = self.translate_stored(value)?;
                if !self.terminated {
                    if matches!(value.kind, MirExprKind::BoolLit(true)) {
                        self.known_true_flags.insert(local_id.0);
                    } else {
                        self.known_true_flags.remove(&local_id.0);
                    }
                    self.update_in_bounds_on_write(local_id.0, AssignOp::Assign, value);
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
                // Flag-loop jump threading: `flag = false` inside an active flag-threaded `while`
                // jumps directly to the loop exit block (zero flag write, zero header re-check!).
                if *op == AssignOp::Assign
                    && matches!(value.kind, MirExprKind::BoolLit(false))
                    && let MirExprKind::Local(local_id) = target.kind
                    && let Some(&exit_bb) = self.loop_exit_flags.get(&local_id.0)
                {
                    self.builder.ins().jump(exit_bb, &[]);
                    self.terminated = true;
                    return Ok(());
                }
                if let MirExprKind::Local(local_id) = target.kind {
                    if *op == AssignOp::Assign && matches!(value.kind, MirExprKind::BoolLit(true)) {
                        self.known_true_flags.insert(local_id.0);
                    } else {
                        self.known_true_flags.remove(&local_id.0);
                    }
                }
                let rhs = if *op == AssignOp::Assign {
                    self.translate_stored(value)?
                } else {
                    self.translate_expr(value)?
                };
                if self.terminated {
                    return Ok(());
                }
                if let MirExprKind::Local(local_id) = target.kind {
                    self.update_in_bounds_on_write(local_id.0, *op, value);
                }
                match &target.kind {
                    MirExprKind::Local(local_id) => {
                        let local_ty = self.local_clif_ty(*local_id);
                        let is_float = local_ty == types::F32 || local_ty == types::F64;
                        let lhs = if *op == AssignOp::Assign {
                            rhs
                        } else {
                            self.load_local(*local_id)
                        };
                        let new_val = self.apply_assign_op_at(
                            *op,
                            lhs,
                            rhs,
                            is_float,
                            value.span,
                            (&target.ty, target.span.merge(value.span)),
                        );
                        self.store_local(*local_id, new_val);
                    }
                    MirExprKind::Field { base, field } => {
                        let base_ptr = self.unique_path(base)?;
                        if self.terminated {
                            return Ok(());
                        }
                        let sname = target_type_name(&base.ty);
                        let (fidx, fty) =
                            self.meta.record_slot(&base.ty, field).ok_or_else(|| {
                                format!("unknown field '{sname}.{field}' in JIT assign")
                            })?;
                        let offset = (fidx * 8) as i32;
                        let fclif = clif_val_ty(&fty);
                        let is_float = fclif == types::F32 || fclif == types::F64;
                        let lhs = if *op == AssignOp::Assign {
                            rhs
                        } else {
                            self.builder
                                .ins()
                                .load(fclif, MemFlags::new(), base_ptr, offset)
                        };
                        let new_val = self.apply_assign_op_at(
                            *op,
                            lhs,
                            rhs,
                            is_float,
                            value.span,
                            (&target.ty, target.span.merge(value.span)),
                        );
                        if matches!(base.ty, Ty::Tuple(_)) {
                            // Tuple elements are whole words (see `box_to_i64`).
                            let word = self.box_to_i64(new_val, &fty);
                            self.builder
                                .ins()
                                .store(MemFlags::new(), word, base_ptr, offset);
                        } else {
                            self.builder
                                .ins()
                                .store(MemFlags::new(), new_val, base_ptr, offset);
                            self.emit_invariant_checks(
                                &sname,
                                base_ptr,
                                target.span,
                                "field_assign",
                            )?;
                        }
                    }
                    MirExprKind::Index { base, index } => {
                        let cached = if let MirExprKind::Local(id) = base.kind {
                            self.cached_list_params.get(&id.0).copied()
                        } else {
                            None
                        };
                        let list_ptr = if cached.is_some() {
                            Value::from_u32(0)
                        } else {
                            let lp = self.unique_path(base)?;
                            if self.terminated {
                                return Ok(());
                            }
                            lp
                        };
                        let idx_val = self.translate_expr(index)?;
                        if self.terminated {
                            return Ok(());
                        }
                        let elem_ty = match &base.ty {
                            Ty::List(e) => e.as_ref().clone(),
                            _ => Ty::I64,
                        };
                        let is_float = elem_ty.is_float();
                        let is_proven_oob_free = matches!(
                            (&base.kind, &index.kind),
                            (MirExprKind::Local(lid), MirExprKind::Local(iid))
                                if self.proven_in_bounds.contains(&(lid.0, iid.0))
                        );
                        let new_val = if *op == AssignOp::Assign {
                            rhs
                        } else {
                            let raw = if let Some((len, data)) = cached {
                                if is_proven_oob_free {
                                    self.emit_list_get_unchecked(data, idx_val)
                                } else {
                                    self.emit_list_get_cached(len, data, idx_val)
                                }
                            } else {
                                self.emit_list_get_inline(list_ptr, idx_val)
                            };
                            let cur = self.unbox_from_i64(raw, &elem_ty);
                            self.apply_assign_op_at(
                                *op,
                                cur,
                                rhs,
                                is_float,
                                value.span,
                                (&target.ty, target.span.merge(value.span)),
                            )
                        };
                        let boxed = self.box_to_i64(new_val, &elem_ty);
                        if let Some((len, data)) = cached {
                            if is_proven_oob_free {
                                self.emit_list_set_unchecked(data, idx_val, boxed);
                            } else {
                                self.emit_list_set_cached(len, data, idx_val, boxed);
                            }
                        } else {
                            self.emit_list_set_inline(list_ptr, idx_val, boxed);
                        }
                    }
                    _ => {
                        return Err(
                            "Cranelift JIT only supports assignments to locals, fields, and list elements"
                                .to_string(),
                        );
                    }
                }
            }
            MirStmt::Return { value, .. } => {
                let val = match value {
                    Some(expr) => self.translate_stored(expr)?,
                    None => self.zero_val(self.ret_clif_ty),
                };
                if !self.terminated {
                    self.emit_all_defers_lifo()?;
                    if !self.terminated {
                        self.builder.ins().jump(self.epilogue_block, &[val]);
                        self.terminated = true;
                    }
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

                // Flag-loop jump threading: detect `while flag` or `while flag and rest`
                // where `flag` starts `true`, is only ever set to `false` inside `body`,
                // and is never read elsewhere.
                let threaded = detect_flag_loop_exit(condition).and_then(|(flag_id, rest)| {
                    if self.known_true_flags.contains(&flag_id)
                        && !block_has_defer(body)
                        && flag_only_assigned_false_in_block(flag_id, body)
                        && !local_is_read_in_stmts(flag_id, remaining_stmts)
                        && tail_expr.is_none_or(|t| !local_is_read_in_expr(flag_id, t))
                    {
                        Some((flag_id, rest))
                    } else {
                        None
                    }
                });

                self.known_true_flags.clear();
                let mutated_in_loop = collect_assigned_locals_in_block(body);
                // Keep proven-in-bounds facts across loop backedge only for locals NOT mutated
                // in the loop, OR locals whose loop writes are all bounded (`root = swap_idx`).
                let pre_loop_bounds = self.proven_in_bounds.clone();
                let preserved_loop_bounds: HashSet<(usize, usize)> = pre_loop_bounds
                    .iter()
                    .copied()
                    .filter(|&(list_id, idx_id)| {
                        !mutated_in_loop.contains(&idx_id)
                            || loop_writes_stay_in_bounds(
                                list_id,
                                idx_id,
                                body,
                                &self.non_neg_locals,
                                &self.list_lt_len,
                            )
                    })
                    .collect();
                self.proven_in_bounds = preserved_loop_bounds.clone();

                self.builder.ins().jump(header_block, &[]);

                self.builder.switch_to_block(header_block);
                self.terminated = false;
                if let Some((flag_id, rest_cond)) = threaded {
                    if let Some(rest) = rest_cond {
                        self.translate_cond(rest, body_block, exit_block)?;
                    } else {
                        self.builder.ins().jump(body_block, &[]);
                    }
                    let prev_flag = self.loop_exit_flags.insert(flag_id, exit_block);
                    self.builder.switch_to_block(body_block);
                    self.terminated = false;
                    self.proven_in_bounds = preserved_loop_bounds.clone();
                    if let Some(rest) = rest_cond {
                        self.apply_cond_true_bounds(rest);
                    }
                    let _ = self.translate_block(body)?;
                    if let Some(old_bb) = prev_flag {
                        self.loop_exit_flags.insert(flag_id, old_bb);
                    } else {
                        self.loop_exit_flags.remove(&flag_id);
                    }
                } else {
                    self.translate_cond(condition, body_block, exit_block)?;
                    self.builder.switch_to_block(body_block);
                    self.terminated = false;
                    self.proven_in_bounds = preserved_loop_bounds.clone();
                    self.apply_cond_true_bounds(condition);
                    let _ = self.translate_block(body)?;
                }

                if !self.terminated {
                    self.builder.ins().jump(header_block, &[]);
                }

                self.builder.switch_to_block(exit_block);
                self.terminated = false;
                self.known_true_flags.clear();
                self.proven_in_bounds = preserved_loop_bounds;
            }
            MirStmt::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                let list_ptr = self.translate_expr(iterable)?;
                if self.terminated {
                    return Ok(());
                }
                // `for c in s` walks the one-character strings of `s.chars()`.
                let list_ptr = if iterable.ty == Ty::Str {
                    self.call_core("avocet_str_chars", &[list_ptr])?
                } else {
                    list_ptr
                };
                let len_call = self.builder.ins().call(self.rt.list_len, &[list_ptr]);
                let len_val = self.builder.inst_results(len_call)[0];
                let idx_slot = self.builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    8,
                    3,
                ));
                let zero = self.builder.ins().iconst(types::I64, 0);
                self.builder.ins().stack_store(zero, idx_slot, 0);

                let header_block = self.builder.create_block();
                let body_block = self.builder.create_block();
                let exit_block = self.builder.create_block();
                self.builder.ins().jump(header_block, &[]);

                self.builder.switch_to_block(header_block);
                self.terminated = false;
                let idx_cur = self.builder.ins().stack_load(types::I64, idx_slot, 0);
                let cmp = self
                    .builder
                    .ins()
                    .icmp(IntCC::SignedLessThan, idx_cur, len_val);
                self.builder
                    .ins()
                    .brif(cmp, body_block, &[], exit_block, &[]);

                self.builder.switch_to_block(body_block);
                self.terminated = false;
                let elem_raw = self.emit_list_get_inline(list_ptr, idx_cur);
                let elem_ty = match &iterable.ty {
                    Ty::List(e) => e.as_ref().clone(),
                    Ty::Str => Ty::Str,
                    _ => Ty::I64,
                };
                let elem_val = self.unbox_from_i64(elem_raw, &elem_ty);
                let next_block = self.builder.create_block();
                if let HirPatternKind::Binding(local_id) = pattern.kind {
                    self.store_local(local_id, elem_val);
                } else {
                    // Destructuring (`for (a, b) in pairs`) binds through the `match` pattern
                    // code; an element a refutable pattern does not match is skipped.
                    let matched = self.emit_pattern_match(pattern, elem_val, &elem_ty)?;
                    let bound_block = self.builder.create_block();
                    self.builder
                        .ins()
                        .brif(matched, bound_block, &[], next_block, &[]);
                    self.builder.switch_to_block(bound_block);
                }
                let _ = self.translate_block(body)?;
                if !self.terminated {
                    self.builder.ins().jump(next_block, &[]);
                }
                self.builder.switch_to_block(next_block);
                self.terminated = false;
                let one = self.builder.ins().iconst(types::I64, 1);
                let next_idx = self.builder.ins().iadd(idx_cur, one);
                self.builder.ins().stack_store(next_idx, idx_slot, 0);
                self.builder.ins().jump(header_block, &[]);

                self.builder.switch_to_block(exit_block);
                self.terminated = false;
            }
            MirStmt::Defer { body, .. } => {
                if let Some(scope) = self.defer_scopes.last_mut() {
                    scope.push(body.clone());
                }
            }
            MirStmt::Expr(e) => {
                let _ = self.translate_expr(e)?;
            }
        }
        Ok(())
    }

    fn apply_assign_op(&mut self, op: AssignOp, lhs: Value, rhs: Value, is_float: bool) -> Value {
        match op {
            AssignOp::Assign => rhs,
            AssignOp::AddAssign => {
                if is_float {
                    self.builder.ins().fadd(lhs, rhs)
                } else {
                    self.builder.ins().iadd(lhs, rhs)
                }
            }
            AssignOp::SubAssign => {
                if is_float {
                    self.builder.ins().fsub(lhs, rhs)
                } else {
                    self.builder.ins().isub(lhs, rhs)
                }
            }
            AssignOp::MulAssign => {
                if is_float {
                    self.builder.ins().fmul(lhs, rhs)
                } else {
                    self.builder.ins().imul(lhs, rhs)
                }
            }
            AssignOp::DivAssign => {
                if is_float {
                    self.builder.ins().fdiv(lhs, rhs)
                } else {
                    self.builder.ins().sdiv(lhs, rhs)
                }
            }
        }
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
            MirExprKind::StringLit(s) => self.emit_string_literal(s),
            MirExprKind::StringInterp(parts) => {
                let mut acc = self.emit_string_literal("")?;
                for part in parts {
                    let piece = match part {
                        MirStringPart::Literal(lit) => self.emit_string_literal(lit)?,
                        MirStringPart::Expr { expr: inner, .. } => {
                            let val = self.translate_expr(inner)?;
                            if self.terminated {
                                return Ok(Value::from_u32(0));
                            }
                            match inner.ty {
                                Ty::Str => val,
                                Ty::F64 => {
                                    let c = self.builder.ins().call(self.rt.str_from_f64, &[val]);
                                    self.builder.inst_results(c)[0]
                                }
                                Ty::F32 => {
                                    let d = self.builder.ins().fpromote(types::F64, val);
                                    let c = self.builder.ins().call(self.rt.str_from_f64, &[d]);
                                    self.builder.inst_results(c)[0]
                                }
                                Ty::Bool => {
                                    let c = self.builder.ins().call(self.rt.str_from_bool, &[val]);
                                    self.builder.inst_results(c)[0]
                                }
                                _ => {
                                    let c = self.builder.ins().call(self.rt.str_from_i64, &[val]);
                                    self.builder.inst_results(c)[0]
                                }
                            }
                        }
                    };
                    let call = self.builder.ins().call(self.rt.str_concat, &[acc, piece]);
                    acc = self.builder.inst_results(call)[0];
                }
                Ok(acc)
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
                    ConstVal::Str(s) => self.emit_string_literal(&s)?,
                })
            }
            MirExprKind::ResultRef => self
                .result_val
                .ok_or_else(|| "'result' is only valid inside 'ensures' clauses".to_string()),
            MirExprKind::StructLit {
                struct_id,
                enum_variant,
                fields,
            } => {
                if let Some((eid, vname)) = enum_variant {
                    let ename = self.meta.enum_name_of(*eid, &expr.ty);
                    let (tag, arity) = self
                        .meta
                        .enum_variant_tag(Some(*eid), ename, vname)
                        .ok_or_else(|| format!("unknown enum struct variant '{ename}.{vname}'"))?;
                    let tag_v = self.builder.ins().iconst(types::I64, tag);
                    let ar_v = self.builder.ins().iconst(types::I64, arity as i64);
                    let call = self
                        .builder
                        .ins()
                        .call(self.rt.tagged_alloc, &[tag_v, ar_v]);
                    let ptr = self.builder.inst_results(call)[0];
                    for f in fields {
                        let fval = self.translate_stored(&f.value)?;
                        if self.terminated {
                            return Ok(Value::from_u32(0));
                        }
                        if let Some((fidx, fty)) = self.meta.enum_struct_variant_field_index(
                            Some(*eid),
                            ename,
                            vname,
                            &f.name,
                        ) {
                            let boxed = self.box_to_i64(fval, fty);
                            self.builder.ins().store(
                                MemFlags::new(),
                                boxed,
                                ptr,
                                ((1 + fidx) * 8) as i32,
                            );
                        }
                    }
                    return Ok(ptr);
                }

                // By name first: the id of another module's struct indexes that module's table.
                let sdef = self
                    .meta
                    .struct_def(&expr.ty)
                    .or_else(|| struct_id.and_then(|sid| self.meta.struct_by_id(sid)))
                    .ok_or_else(|| format!("unknown struct '{}' in JIT", expr.ty))?;
                let payload_size = (sdef.fields.len().max(1) * 8) as i64;
                let sz_v = self.builder.ins().iconst(types::I64, payload_size);
                let al_v = self.builder.ins().iconst(types::I64, 8);
                let call = self.builder.ins().call(self.rt.alloc, &[sz_v, al_v]);
                let ptr = self.builder.inst_results(call)[0];

                // Store defaults for omitted fields, then explicit field values.
                let provided: HashMap<&str, &MirExpr> =
                    fields.iter().map(|f| (f.name.as_str(), &f.value)).collect();
                for (fidx, fdef) in sdef.fields.iter().enumerate() {
                    let fval = if let Some(val_expr) = provided.get(fdef.name.as_str()) {
                        self.translate_stored(val_expr)?
                    } else if let Some(def_hir) = &fdef.default {
                        self.translate_hir_expr(def_hir)?
                    } else {
                        self.zero_val(clif_val_ty(&fdef.ty))
                    };
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    self.builder
                        .ins()
                        .store(MemFlags::new(), fval, ptr, (fidx * 8) as i32);
                }
                if !sdef.invariants.is_empty() {
                    let sname = sdef.name.clone();
                    self.emit_invariant_checks(&sname, ptr, expr.span, "construct")?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                }
                Ok(ptr)
            }
            MirExprKind::EnumVariant { enum_id, variant } => {
                let ename = self.meta.enum_name_of(*enum_id, &expr.ty);
                let (tag, arity) = self
                    .meta
                    .enum_variant_tag(Some(*enum_id), ename, variant)
                    .ok_or_else(|| format!("unknown enum variant '{ename}.{variant}'"))?;
                let tag_v = self.builder.ins().iconst(types::I64, tag);
                let ar_v = self.builder.ins().iconst(types::I64, arity as i64);
                let call = self
                    .builder
                    .ins()
                    .call(self.rt.tagged_alloc, &[tag_v, ar_v]);
                Ok(self.builder.inst_results(call)[0])
            }
            MirExprKind::ListLit(elems) => {
                let cap_v = self.builder.ins().iconst(types::I64, elems.len() as i64);
                let call = self.builder.ins().call(self.rt.list_new, &[cap_v]);
                let list_ptr = self.builder.inst_results(call)[0];
                for e in elems {
                    let v = self.translate_stored(e)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    let boxed = self.box_to_i64(v, &e.ty);
                    self.builder
                        .ins()
                        .call(self.rt.list_push, &[list_ptr, boxed]);
                }
                Ok(list_ptr)
            }
            // `()` is the unit value 0, like the result of a unit-returning call.
            MirExprKind::TupleLit(elems) if elems.is_empty() => {
                Ok(self.builder.ins().iconst(types::I64, 0))
            }
            MirExprKind::TupleLit(elems) => {
                let sz = (elems.len() * 8) as i64;
                let sz_v = self.builder.ins().iconst(types::I64, sz);
                let al_v = self.builder.ins().iconst(types::I64, 8);
                let call = self.builder.ins().call(self.rt.alloc, &[sz_v, al_v]);
                let ptr = self.builder.inst_results(call)[0];
                for (i, e) in elems.iter().enumerate() {
                    let v = self.translate_stored(e)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    let boxed = self.box_to_i64(v, &e.ty);
                    self.builder
                        .ins()
                        .store(MemFlags::new(), boxed, ptr, (i * 8) as i32);
                }
                Ok(ptr)
            }
            MirExprKind::Field { base, field } => {
                let base_val = self.translate_expr(base)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                if field == "len" {
                    if base.ty == Ty::Str {
                        let c = self.builder.ins().call(self.rt.str_len, &[base_val]);
                        return Ok(self.builder.inst_results(c)[0]);
                    }
                    if matches!(base.ty, Ty::List(_)) {
                        if let MirExprKind::Local(id) = base.kind
                            && let Some((len, _)) = self.cached_list_params.get(&id.0).copied()
                        {
                            return Ok(len);
                        }
                        return Ok(self.emit_list_len_inline(base_val));
                    }
                }
                if matches!(&base.ty, Ty::Named { name, .. } if name == jit_core::ARENA_ID)
                    && let Some(v) = self.translate_arena_id_field(base_val, field)
                {
                    return Ok(v);
                }
                if let Ty::Tuple(elems) = &base.ty
                    && let Ok(idx) = field.parse::<usize>()
                    && let Some(ety) = elems.get(idx)
                {
                    let raw = self.builder.ins().load(
                        types::I64,
                        MemFlags::new(),
                        base_val,
                        (idx * 8) as i32,
                    );
                    return Ok(self.unbox_from_i64(raw, ety));
                }
                let sname = target_type_name(&base.ty);
                let (fidx, fty) = self
                    .meta
                    .struct_field_index(&sname, field)
                    .ok_or_else(|| format!("unknown field '{sname}.{field}' in JIT"))?;
                Ok(self.builder.ins().load(
                    clif_val_ty(fty),
                    MemFlags::new(),
                    base_val,
                    (fidx * 8) as i32,
                ))
            }
            MirExprKind::Index { base, index } => {
                if let MirExprKind::Local(id) = base.kind
                    && let Some((len, data)) = self.cached_list_params.get(&id.0).copied()
                {
                    let idx_val = self.translate_expr(index)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    let is_proven = matches!(
                        index.kind,
                        MirExprKind::Local(iid) if self.proven_in_bounds.contains(&(id.0, iid.0))
                    );
                    let raw = if is_proven {
                        self.emit_list_get_unchecked(data, idx_val)
                    } else {
                        self.emit_list_get_cached(len, data, idx_val)
                    };
                    return Ok(self.unbox_from_i64(raw, &expr.ty));
                }
                let list_ptr = self.translate_expr(base)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let idx_val = self.translate_expr(index)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let raw = self.emit_list_get_inline(list_ptr, idx_val);
                Ok(self.unbox_from_i64(raw, &expr.ty))
            }
            MirExprKind::Try(inner) => {
                let scr = self.translate_expr(inner)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let ok_block = self.builder.create_block();
                let err_block = self.builder.create_block();
                match &inner.ty {
                    Ty::Optional(_) => {
                        let zero = self.builder.ins().iconst(types::I64, 0);
                        let is_some = self.builder.ins().icmp(IntCC::NotEqual, scr, zero);
                        self.builder
                            .ins()
                            .brif(is_some, ok_block, &[], err_block, &[]);

                        self.builder.switch_to_block(err_block);
                        self.terminated = false;
                        self.emit_all_defers_lifo()?;
                        if !self.terminated {
                            let none_v = self.builder.ins().iconst(types::I64, 0);
                            self.builder.ins().jump(self.epilogue_block, &[none_v]);
                            self.terminated = true;
                        }

                        self.builder.switch_to_block(ok_block);
                        self.terminated = false;
                        if jit_ffi::is_niche_optional(&inner.ty) {
                            return Ok(scr);
                        }
                        let f0 = self.builder.ins().iconst(types::I64, 0);
                        let call = self.builder.ins().call(self.rt.tagged_field, &[scr, f0]);
                        let raw = self.builder.inst_results(call)[0];
                        Ok(self.unbox_from_i64(raw, &expr.ty))
                    }
                    Ty::Result { .. } => {
                        let tag_call = self.builder.ins().call(self.rt.tagged_tag, &[scr]);
                        let tag = self.builder.inst_results(tag_call)[0];
                        let zero = self.builder.ins().iconst(types::I64, 0);
                        let is_ok = self.builder.ins().icmp(IntCC::Equal, tag, zero);
                        self.builder
                            .ins()
                            .brif(is_ok, ok_block, &[], err_block, &[]);

                        self.builder.switch_to_block(err_block);
                        self.terminated = false;
                        self.emit_all_defers_lifo()?;
                        if !self.terminated {
                            // Propagate the `Err(...)` box directly to the function epilogue!
                            self.builder.ins().jump(self.epilogue_block, &[scr]);
                            self.terminated = true;
                        }

                        self.builder.switch_to_block(ok_block);
                        self.terminated = false;
                        let f0 = self.builder.ins().iconst(types::I64, 0);
                        let call = self.builder.ins().call(self.rt.tagged_field, &[scr, f0]);
                        let raw = self.builder.inst_results(call)[0];
                        Ok(self.unbox_from_i64(raw, &expr.ty))
                    }
                    _ => Err(format!("'?' unsupported on type '{}'", inner.ty)),
                }
            }
            MirExprKind::Match { scrutinee, arms } => {
                self.translate_match(scrutinee, arms, &expr.ty)
            }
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
                            let neg = self.builder.ins().ineg(val);
                            self.emit_narrow_int_check(neg, &operand.ty, expr.span);
                            Ok(neg)
                        }
                    }
                    UnaryOp::Not => {
                        let zero = self.builder.ins().iconst(types::I64, 0);
                        let cmp = self.builder.ins().icmp(IntCC::Equal, val, zero);
                        Ok(self.builder.ins().uextend(types::I64, cmp))
                    }
                    UnaryOp::Await => Err("'await' is not yet supported in sync JIT".to_string()),
                }
            }
            MirExprKind::Binary { op, left, right } => {
                self.translate_binary(*op, left, right, &expr.ty)
            }
            MirExprKind::Call { callee, args } => {
                self.translate_call(callee, args, &expr.ty, expr.span)
            }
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
                "unsupported MIR expression in Cranelift JIT: {other:?}"
            )),
        }
    }

    fn translate_match(
        &mut self,
        scrutinee: &MirExpr,
        arms: &[MirMatchArm],
        result_ty: &Ty,
    ) -> Result<Value, String> {
        let scr_val = self.translate_expr(scrutinee)?;
        if self.terminated {
            return Ok(Value::from_u32(0));
        }

        let merge_ty = clif_val_ty(result_ty);
        let merge_block = self.builder.create_block();
        self.builder.append_block_param(merge_block, merge_ty);

        let mut any_fell_through = false;

        for arm in arms {
            let body_block = self.builder.create_block();
            let next_block = self.builder.create_block();

            let matched = self.emit_pattern_match(&arm.pattern, scr_val, &scrutinee.ty)?;
            if let Some(guard) = &arm.guard {
                let guard_block = self.builder.create_block();
                self.builder
                    .ins()
                    .brif(matched, guard_block, &[], next_block, &[]);
                self.builder.switch_to_block(guard_block);
                self.terminated = false;
                let gv = self.translate_expr(guard)?;
                if !self.terminated {
                    self.builder
                        .ins()
                        .brif(gv, body_block, &[], next_block, &[]);
                }
            } else {
                self.builder
                    .ins()
                    .brif(matched, body_block, &[], next_block, &[]);
            }

            self.builder.switch_to_block(body_block);
            self.terminated = false;
            let body_val = self.translate_expr(&arm.body)?;
            if !self.terminated {
                any_fell_through = true;
                self.builder.ins().jump(merge_block, &[body_val]);
            }

            self.builder.switch_to_block(next_block);
            self.terminated = false;
        }

        // Fallthrough if no arm matched (unreachable in exhaustive matches)
        let default_v = self.zero_val(merge_ty);
        self.builder.ins().jump(merge_block, &[default_v]);

        self.builder.switch_to_block(merge_block);
        self.terminated = false;
        if !any_fell_through && arms.is_empty() {
            return Ok(self.zero_val(merge_ty));
        }
        Ok(self.builder.block_params(merge_block)[0])
    }

    /// Emits pattern matching + variable bindings for `pat` against `(val, ty)`, returning
    /// an `I64` boolean (`1` = matched, `0` = did not match).
    fn emit_pattern_match(
        &mut self,
        pat: &HirPattern,
        val: Value,
        ty: &Ty,
    ) -> Result<Value, String> {
        let one = self.builder.ins().iconst(types::I64, 1);
        let zero = self.builder.ins().iconst(types::I64, 0);
        match &pat.kind {
            HirPatternKind::Wildcard | HirPatternKind::Error => Ok(one),
            HirPatternKind::Binding(local_id) => {
                self.store_local(*local_id, val);
                Ok(one)
            }
            HirPatternKind::IntLit(raw) => {
                let n = parse_int_literal(raw)?;
                let c = self.builder.ins().iconst(types::I64, n);
                let eq = self.builder.ins().icmp(IntCC::Equal, val, c);
                Ok(self.builder.ins().uextend(types::I64, eq))
            }
            HirPatternKind::BoolLit(b) => {
                let c = self.builder.ins().iconst(types::I64, i64::from(*b));
                let eq = self.builder.ins().icmp(IntCC::Equal, val, c);
                Ok(self.builder.ins().uextend(types::I64, eq))
            }
            HirPatternKind::StringLit(s) => {
                let lit = self.emit_string_literal(s)?;
                let call = self.builder.ins().call(self.rt.str_eq, &[val, lit]);
                Ok(self.builder.inst_results(call)[0])
            }
            HirPatternKind::NoneLit => {
                let eq = self.builder.ins().icmp(IntCC::Equal, val, zero);
                Ok(self.builder.ins().uextend(types::I64, eq))
            }
            HirPatternKind::Some(inner_pat) => {
                let inner_ty = match ty {
                    Ty::Optional(t) => t.as_ref().clone(),
                    _ => Ty::I64,
                };
                let is_some = self.builder.ins().icmp(IntCC::NotEqual, val, zero);
                if jit_ffi::is_niche_optional(ty) {
                    return self.emit_niche_inner_match(is_some, val, inner_pat, &inner_ty);
                }
                self.emit_tagged_inner_match(is_some, val, 0, inner_pat, &inner_ty)
            }
            HirPatternKind::Ok(inner_pat) => {
                let inner_ty = match ty {
                    Ty::Result { ok, .. } => ok.as_ref().clone(),
                    _ => Ty::I64,
                };
                let tag_call = self.builder.ins().call(self.rt.tagged_tag, &[val]);
                let tag = self.builder.inst_results(tag_call)[0];
                let is_ok = self.builder.ins().icmp(IntCC::Equal, tag, zero);
                self.emit_tagged_inner_match(is_ok, val, 0, inner_pat, &inner_ty)
            }
            HirPatternKind::Err(inner_pat) => {
                let inner_ty = match ty {
                    Ty::Result { err, .. } => err.as_ref().clone(),
                    _ => Ty::I64,
                };
                let tag_call = self.builder.ins().call(self.rt.tagged_tag, &[val]);
                let tag = self.builder.inst_results(tag_call)[0];
                let is_err = self.builder.ins().icmp(IntCC::Equal, tag, one);
                self.emit_tagged_inner_match(is_err, val, 0, inner_pat, &inner_ty)
            }
            HirPatternKind::EnumVariant {
                enum_id,
                enum_name,
                variant,
                args,
            } => {
                let (expected_tag, _) = self
                    .meta
                    .enum_variant_tag(*enum_id, enum_name, variant)
                    .ok_or_else(|| {
                        format!("unknown enum variant '{enum_name}.{variant}' in match")
                    })?;
                let tag_call = self.builder.ins().call(self.rt.tagged_tag, &[val]);
                let tag = self.builder.inst_results(tag_call)[0];
                let exp_v = self.builder.ins().iconst(types::I64, expected_tag);
                let tag_ok = self.builder.ins().icmp(IntCC::Equal, tag, exp_v);

                if args.is_empty() {
                    return Ok(self.builder.ins().uextend(types::I64, tag_ok));
                }

                let check_args_bb = self.builder.create_block();
                let done_bb = self.builder.create_block();
                self.builder.append_block_param(done_bb, types::I64);
                self.builder
                    .ins()
                    .brif(tag_ok, check_args_bb, &[], done_bb, &[zero]);

                self.builder.switch_to_block(check_args_bb);
                let mut acc = one;
                for (i, sub_pat) in args.iter().enumerate() {
                    let fidx = self.builder.ins().iconst(types::I64, i as i64);
                    let fcall = self.builder.ins().call(self.rt.tagged_field, &[val, fidx]);
                    let raw = self.builder.inst_results(fcall)[0];
                    let sub_val = self.unbox_from_i64(raw, &sub_pat.ty);
                    let sub_ok = self.emit_pattern_match(sub_pat, sub_val, &sub_pat.ty)?;
                    acc = self.builder.ins().band(acc, sub_ok);
                }
                self.builder.ins().jump(done_bb, &[acc]);
                self.builder.switch_to_block(done_bb);
                Ok(self.builder.block_params(done_bb)[0])
            }
            HirPatternKind::StructVariant {
                enum_id,
                enum_name,
                variant,
                fields,
            } => {
                let (expected_tag, _) = self
                    .meta
                    .enum_variant_tag(*enum_id, enum_name, variant)
                    .ok_or_else(|| {
                        format!("unknown struct variant '{enum_name}.{variant}' in match")
                    })?;
                let tag_call = self.builder.ins().call(self.rt.tagged_tag, &[val]);
                let tag = self.builder.inst_results(tag_call)[0];
                let exp_v = self.builder.ins().iconst(types::I64, expected_tag);
                let tag_ok = self.builder.ins().icmp(IntCC::Equal, tag, exp_v);

                let check_bb = self.builder.create_block();
                let done_bb = self.builder.create_block();
                self.builder.append_block_param(done_bb, types::I64);
                self.builder
                    .ins()
                    .brif(tag_ok, check_bb, &[], done_bb, &[zero]);

                self.builder.switch_to_block(check_bb);
                let mut acc = one;
                for (fname, sub_pat) in fields {
                    if let Some((fidx, fty)) = self
                        .meta
                        .enum_struct_variant_field_index(*enum_id, enum_name, variant, fname)
                    {
                        let idx_v = self.builder.ins().iconst(types::I64, fidx as i64);
                        let fcall = self.builder.ins().call(self.rt.tagged_field, &[val, idx_v]);
                        let raw = self.builder.inst_results(fcall)[0];
                        let sub_val = self.unbox_from_i64(raw, fty);
                        let sub_ok = self.emit_pattern_match(sub_pat, sub_val, fty)?;
                        acc = self.builder.ins().band(acc, sub_ok);
                    }
                }
                self.builder.ins().jump(done_bb, &[acc]);
                self.builder.switch_to_block(done_bb);
                Ok(self.builder.block_params(done_bb)[0])
            }
            HirPatternKind::Tuple(elems) => {
                let mut acc = one;
                let elem_tys: Vec<Ty> = match ty {
                    Ty::Tuple(ts) => ts.clone(),
                    _ => elems.iter().map(|p| p.ty.clone()).collect(),
                };
                for (i, sub_pat) in elems.iter().enumerate() {
                    let ety = elem_tys.get(i).unwrap_or(&sub_pat.ty);
                    let raw =
                        self.builder
                            .ins()
                            .load(types::I64, MemFlags::new(), val, (i * 8) as i32);
                    let sub_val = self.unbox_from_i64(raw, ety);
                    let sub_ok = self.emit_pattern_match(sub_pat, sub_val, ety)?;
                    acc = self.builder.ins().band(acc, sub_ok);
                }
                Ok(acc)
            }
            HirPatternKind::FloatLit(raw) => {
                let f = parse_float_literal(raw)?;
                let c = self.builder.ins().f64const(f);
                let eq = self.builder.ins().fcmp(FloatCC::Equal, val, c);
                Ok(self.builder.ins().uextend(types::I64, eq))
            }
        }
    }

    fn emit_tagged_inner_match(
        &mut self,
        tag_cond: Value,
        box_ptr: Value,
        field_idx: i64,
        inner_pat: &HirPattern,
        inner_ty: &Ty,
    ) -> Result<Value, String> {
        let zero = self.builder.ins().iconst(types::I64, 0);
        let check_bb = self.builder.create_block();
        let done_bb = self.builder.create_block();
        self.builder.append_block_param(done_bb, types::I64);
        self.builder
            .ins()
            .brif(tag_cond, check_bb, &[], done_bb, &[zero]);

        self.builder.switch_to_block(check_bb);
        let idx_v = self.builder.ins().iconst(types::I64, field_idx);
        let fcall = self
            .builder
            .ins()
            .call(self.rt.tagged_field, &[box_ptr, idx_v]);
        let raw = self.builder.inst_results(fcall)[0];
        let inner_val = self.unbox_from_i64(raw, inner_ty);
        let ok = self.emit_pattern_match(inner_pat, inner_val, inner_ty)?;
        self.builder.ins().jump(done_bb, &[ok]);

        self.builder.switch_to_block(done_bb);
        Ok(self.builder.block_params(done_bb)[0])
    }

    fn translate_binary(
        &mut self,
        op: BinaryOp,
        left: &MirExpr,
        right: &MirExpr,
        result_ty: &Ty,
    ) -> Result<Value, String> {
        // Short-circuit `??` coalescing on `Option<T>` / `Result<T, E>`
        if op == BinaryOp::Coalesce {
            let lhs = self.translate_expr(left)?;
            if self.terminated {
                return Ok(Value::from_u32(0));
            }
            let ok_bb = self.builder.create_block();
            let fallback_bb = self.builder.create_block();
            let merge_bb = self.builder.create_block();
            let res_clif = clif_val_ty(result_ty);
            self.builder.append_block_param(merge_bb, res_clif);

            let zero = self.builder.ins().iconst(types::I64, 0);
            let is_present = match &left.ty {
                Ty::Optional(_) => self.builder.ins().icmp(IntCC::NotEqual, lhs, zero),
                Ty::Result { .. } => {
                    let tc = self.builder.ins().call(self.rt.tagged_tag, &[lhs]);
                    let tag = self.builder.inst_results(tc)[0];
                    self.builder.ins().icmp(IntCC::Equal, tag, zero)
                }
                _ => self.builder.ins().icmp(IntCC::NotEqual, lhs, zero),
            };
            self.builder
                .ins()
                .brif(is_present, ok_bb, &[], fallback_bb, &[]);

            self.builder.switch_to_block(ok_bb);
            self.terminated = false;
            let unwrapped = if jit_ffi::is_niche_optional(&left.ty) {
                lhs
            } else {
                let f0 = self.builder.ins().iconst(types::I64, 0);
                let fc = self.builder.ins().call(self.rt.tagged_field, &[lhs, f0]);
                self.unbox_from_i64(self.builder.inst_results(fc)[0], result_ty)
            };
            self.builder.ins().jump(merge_bb, &[unwrapped]);

            self.builder.switch_to_block(fallback_bb);
            self.terminated = false;
            let rhs = self.translate_expr(right)?;
            if !self.terminated {
                self.builder.ins().jump(merge_bb, &[rhs]);
            }

            self.builder.switch_to_block(merge_bb);
            self.terminated = false;
            return Ok(self.builder.block_params(merge_bb)[0]);
        }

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

        // Week 31: Strength-reduce signed integer `/` and `%` by positive constant divisors
        // using Granlund-Montgomery magic multiplication (replaces 35-cycle `idiv` with ~5 cycles).
        if !left.ty.is_float()
            && matches!(op, BinaryOp::Div | BinaryOp::Mod)
            && let MirExprKind::IntLit(raw) = &right.kind
            && let Ok(d) = raw.replace('_', "").parse::<i64>()
            && d >= 2
        {
            let lhs = self.translate_expr(left)?;
            if self.terminated {
                return Ok(Value::from_u32(0));
            }
            return Ok(self.emit_sdiv_srem_by_const(lhs, d, op == BinaryOp::Mod));
        }

        let lhs = self.translate_expr(left)?;
        if self.terminated {
            return Ok(Value::from_u32(0));
        }
        let rhs = self.translate_expr(right)?;
        if self.terminated {
            return Ok(Value::from_u32(0));
        }

        let op_span = left.span.merge(right.span);
        self.emit_binary_values(op, lhs, rhs, &left.ty, right.span, op_span)
    }

    fn emit_binary_values(
        &mut self,
        op: BinaryOp,
        lhs: Value,
        rhs: Value,
        left_ty: &Ty,
        divisor_span: ByteSpan,
        op_span: ByteSpan,
    ) -> Result<Value, String> {
        // String equality / inequality / concatenation
        if *left_ty == Ty::Str {
            return match op {
                BinaryOp::Eq => {
                    let c = self.builder.ins().call(self.rt.str_eq, &[lhs, rhs]);
                    Ok(self.builder.inst_results(c)[0])
                }
                BinaryOp::Ne => {
                    let c = self.builder.ins().call(self.rt.str_eq, &[lhs, rhs]);
                    let eq = self.builder.inst_results(c)[0];
                    let zero = self.builder.ins().iconst(types::I64, 0);
                    let ne = self.builder.ins().icmp(IntCC::Equal, eq, zero);
                    Ok(self.builder.ins().uextend(types::I64, ne))
                }
                BinaryOp::Add => {
                    let c = self.builder.ins().call(self.rt.str_concat, &[lhs, rhs]);
                    Ok(self.builder.inst_results(c)[0])
                }
                _ => Err(format!("unsupported string binary op {op:?}")),
            };
        }

        // Structural `==` / `!=` on boxed optionals, results and lists
        // (`s.find(x) == Some(7)`, `fs.write_text(p, t) == Ok(())`, `xs == [1, 2]`).
        if matches!(op, BinaryOp::Eq | BinaryOp::Ne) && Self::needs_structural_eq(left_ty) {
            let eq = self.emit_boxed_eq(lhs, rhs, left_ty);
            if op == BinaryOp::Eq {
                return Ok(eq);
            }
            let ne = self.builder.ins().icmp_imm(IntCC::Equal, eq, 0);
            return Ok(self.builder.ins().uextend(types::I64, ne));
        }

        let val = self.emit_scalar_binary(op, lhs, rhs, left_ty.is_float(), divisor_span)?;
        if matches!(
            op,
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div
        ) {
            self.emit_narrow_int_check(val, left_ty, op_span);
        }
        Ok(val)
    }

    /// Does `==` on `ty` need a structural comparison rather than comparing the 8-byte value?
    fn needs_structural_eq(ty: &Ty) -> bool {
        needs_structural_eq(ty)
    }

    /// See [`emit_boxed_eq`].
    fn emit_boxed_eq(&mut self, lhs: Value, rhs: Value, ty: &Ty) -> Value {
        let idx =
            avocet_rt::core_fn_index("avocet_list_eq").expect("avocet_list_eq is in CORE_FNS");
        let list_eq = self.core_rt[idx];
        emit_boxed_eq(&mut self.builder, self.rt.str_eq, list_eq, lhs, rhs, ty)
    }

    fn emit_scalar_binary(
        &mut self,
        op: BinaryOp,
        lhs: Value,
        rhs: Value,
        is_float: bool,
        divisor_span: ByteSpan,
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
                BinaryOp::Div => self.emit_checked_idiv(lhs, rhs, false, divisor_span),
                BinaryOp::Mod => self.emit_checked_idiv(lhs, rhs, true, divisor_span),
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
                BinaryOp::Coalesce | BinaryOp::And | BinaryOp::Or => unreachable!(),
            }
        };
        Ok(val)
    }

    /// Emits exact signed division or remainder by positive constant `d >= 2` using
    /// Granlund–Montgomery magic multiplication (Hacker's Delight §10-3), avoiding x86 `idiv`.
    fn emit_sdiv_srem_by_const(&mut self, lhs: Value, d: i64, is_rem: bool) -> Value {
        let q = if d > 0 && (d & (d - 1)) == 0 {
            let k = d.trailing_zeros() as i64;
            let sign = self.builder.ins().sshr_imm(lhs, 63);
            let bias = self.builder.ins().ushr_imm(sign, 64 - k);
            let adj = self.builder.ins().iadd(lhs, bias);
            self.builder.ins().sshr_imm(adj, k)
        } else {
            let (magic, shift, add_lhs) = signed_magic_i64(d);
            let mval = self.builder.ins().iconst(types::I64, magic);
            let mut q = self.builder.ins().smulhi(lhs, mval);
            if add_lhs {
                q = self.builder.ins().iadd(q, lhs);
            }
            if shift > 0 {
                q = self.builder.ins().sshr_imm(q, i64::from(shift));
            }
            let sign = self.builder.ins().ushr_imm(q, 63);
            self.builder.ins().iadd(q, sign)
        };
        if is_rem {
            let prod = self.builder.ins().imul_imm(q, d);
            self.builder.ins().isub(lhs, prod)
        } else {
            q
        }
    }

    /// `u8(n)`, `f64(n)`, …: integers convert to floats exactly and floats to integers with
    /// saturation. A value that does not fit a sized integer target narrower than 64 bits
    /// raises `E3021`, so such values always lie in their type's range.
    fn emit_numeric_cast(&mut self, val: Value, from_ty: &Ty, to_ty: &Ty, span: ByteSpan) -> Value {
        let converted = self.emit_numeric_conversion(val, from_ty, to_ty);
        if from_ty != to_ty {
            self.emit_narrow_int_check(converted, to_ty, span);
        }
        converted
    }

    fn emit_numeric_conversion(&mut self, val: Value, from_ty: &Ty, to_ty: &Ty) -> Value {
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
        _ret_ty: &Ty,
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

                if !self.is_aot {
                    let cs_id = self.traps.register_call_site(call_span);
                    let cs_val = self.builder.ins().iconst(types::I64, i64::from(cs_id));
                    self.builder.ins().call(self.rt.set_cs, &[cs_val]);
                }

                let use_unique_leaf = self.is_aot
                    && args
                        .first()
                        .is_some_and(|a| !a.pass_by_mut && matches!(a.expr.kind, MirExprKind::Local(id) if self.unique_owned_locals.contains(&id.0)));
                let func_ref = if use_unique_leaf
                    && let Some(&uniq_ref) = self.unique_fbip_refs.get(idx)
                {
                    uniq_ref
                } else {
                    // An `owned` parameter consumes its argument; this caller counts no
                    // references, so it hands the callee one of its own.
                    if let Some(owned) = self.meta.owned_params.get(*idx) {
                        for (value, _) in arg_vals.iter().zip(owned).filter(|(_, owned)| **owned) {
                            self.builder.ins().call(self.rt.dup, &[*value]);
                        }
                    }
                    self.fn_refs[*idx].ok_or_else(|| {
                        format!("attempted to call unmonomorphized generic function #{idx}")
                    })?
                };
                let call = self.builder.ins().call(func_ref, &arg_vals);
                let result = self.builder.inst_results(call)[0];

                if !self.is_aot {
                    self.emit_trap_unwind_check();
                }
                Ok(result)
            }
            MirCallee::Method {
                receiver,
                method,
                is_mut_self,
            } => {
                if let Some(v) = self.try_translate_py_method(receiver, method, args)? {
                    return Ok(v);
                }
                // 0. RFC-0004 FFI methods (`as_c_str`, `View.to_owned`, `PinGuard.release`)
                if let Some(v) = self.try_translate_ffi_method(receiver, method)? {
                    return Ok(v);
                }
                // 0b. Week 49 `std.core` / `std.collections` runtime methods and `std.arena.Pool`
                if let Some(v) = self.try_translate_core_method(receiver, method, args)? {
                    return Ok(v);
                }
                if let Some(v) = self.try_translate_time_method(receiver, method, args)? {
                    return Ok(v);
                }
                // 1. Built-in string & list methods
                if receiver.ty == Ty::Str {
                    let recv_val = self.translate_expr(receiver)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    match method.as_str() {
                        "len" => {
                            let c = self.builder.ins().call(self.rt.str_len, &[recv_val]);
                            return Ok(self.builder.inst_results(c)[0]);
                        }
                        "contains" => {
                            let a0 = self.translate_expr(&args[0].expr)?;
                            let c = self
                                .builder
                                .ins()
                                .call(self.rt.str_contains, &[recv_val, a0]);
                            return Ok(self.builder.inst_results(c)[0]);
                        }
                        "starts_with" => {
                            let a0 = self.translate_expr(&args[0].expr)?;
                            let c = self
                                .builder
                                .ins()
                                .call(self.rt.str_starts_with, &[recv_val, a0]);
                            return Ok(self.builder.inst_results(c)[0]);
                        }
                        "clone" => {
                            self.builder.ins().call(self.rt.dup, &[recv_val]);
                            return Ok(recv_val);
                        }
                        _ => {}
                    }
                }
                if let Ty::List(elem_ty) = &receiver.ty {
                    // `push` updates the list in place: MVS copy-on-write first.
                    let recv_val = if method == "push" {
                        self.unique_path(receiver)?
                    } else {
                        self.translate_expr(receiver)?
                    };
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    match method.as_str() {
                        "len" => {
                            return Ok(self.emit_list_len_inline(recv_val));
                        }
                        "push" => {
                            let v = self.translate_stored(&args[0].expr)?;
                            let boxed = self.box_to_i64(v, elem_ty);
                            self.emit_list_push_inline(recv_val, boxed);
                            return Ok(self.builder.ins().iconst(types::I64, 0));
                        }
                        _ => {}
                    }
                }
                if method == "clone" {
                    let recv_val = self.translate_expr(receiver)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    if avocet_mir::needs_rc(&receiver.ty) {
                        self.builder.ins().call(self.rt.dup, &[recv_val]);
                    }
                    return Ok(recv_val);
                }

                // 2. Compiled `impl` / `trait` methods
                let tname = target_type_name(&receiver.ty);
                let (func_ref, _, method_is_mut_self) = self
                    .method_refs
                    .get(&(tname.clone(), method.clone()))
                    .cloned()
                    .ok_or_else(|| format!("unresolved method '{tname}.{method}' in JIT"))?;

                let mut arg_vals = Vec::with_capacity(args.len() + 1);
                if *is_mut_self || method_is_mut_self {
                    let MirExprKind::Local(local_id) = receiver.kind else {
                        return Err(format!(
                            "'mut self' method '{tname}.{method}' requires a local variable receiver"
                        ));
                    };
                    arg_vals.push(self.addr_of_local(local_id));
                } else {
                    let rv = self.translate_expr(receiver)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    arg_vals.push(rv);
                }

                for arg in args {
                    if arg.pass_by_mut {
                        let MirExprKind::Local(local_id) = arg.expr.kind else {
                            return Err("mut method argument must be a local variable".to_string());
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

                // An `owned` parameter consumes its argument; hand it a reference of its own.
                if let Some(owned) = self.meta.owned_method_params.get(&(tname, method.clone())) {
                    for (value, _) in arg_vals.iter().zip(owned).filter(|(_, owned)| **owned) {
                        self.builder.ins().call(self.rt.dup, &[*value]);
                    }
                }

                if !self.is_aot {
                    let cs_id = self.traps.register_call_site(call_span);
                    let cs_val = self.builder.ins().iconst(types::I64, i64::from(cs_id));
                    self.builder.ins().call(self.rt.set_cs, &[cs_val]);
                }

                let call = self.builder.ins().call(func_ref, &arg_vals);
                let result = self.builder.inst_results(call)[0];
                if !self.is_aot {
                    self.emit_trap_unwind_check();
                }
                Ok(result)
            }
            MirCallee::BuiltinCast(target_ty) => {
                if let Some(arg) = args.first() {
                    let val = self.translate_expr(&arg.expr)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    Ok(self.emit_numeric_cast(val, &arg.expr.ty, target_ty, call_span))
                } else {
                    Ok(self.zero_val(clif_val_ty(target_ty)))
                }
            }
            MirCallee::BuiltinPrint => {
                if let Some(arg) = args.first() {
                    let val = self.translate_expr(&arg.expr)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    match arg.expr.ty {
                        Ty::Str => {
                            if let Some(f) = self.rt.print_str {
                                self.builder.ins().call(f, &[val]);
                            }
                        }
                        Ty::F64 => {
                            if let Some(f) = self.rt.print_f64 {
                                self.builder.ins().call(f, &[val]);
                            }
                        }
                        Ty::F32 => {
                            if let Some(f) = self.rt.print_f64 {
                                let d = self.builder.ins().fpromote(types::F64, val);
                                self.builder.ins().call(f, &[d]);
                            }
                        }
                        Ty::Bool => {
                            if let Some(f) = self.rt.print_bool {
                                self.builder.ins().call(f, &[val]);
                            }
                        }
                        _ => {
                            if let Some(f) = self.rt.print_i64 {
                                self.builder.ins().call(f, &[val]);
                            }
                        }
                    }
                }
                Ok(self.builder.ins().iconst(types::I64, 0))
            }
            MirCallee::BuiltinOk => {
                let v = self.translate_stored(&args[0].expr)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let boxed = self.box_to_i64(v, &args[0].expr.ty);
                let tag = self.builder.ins().iconst(types::I64, 0);
                let c = self.builder.ins().call(self.rt.tagged_new1, &[tag, boxed]);
                Ok(self.builder.inst_results(c)[0])
            }
            MirCallee::BuiltinErr => {
                let v = self.translate_stored(&args[0].expr)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let boxed = self.box_to_i64(v, &args[0].expr.ty);
                let tag = self.builder.ins().iconst(types::I64, 1);
                let c = self.builder.ins().call(self.rt.tagged_new1, &[tag, boxed]);
                Ok(self.builder.inst_results(c)[0])
            }
            MirCallee::BuiltinSome => {
                let v = self.translate_stored(&args[0].expr)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                if jit_ffi::is_niche_optional(_ret_ty) {
                    return Ok(v);
                }
                let boxed = self.box_to_i64(v, &args[0].expr.ty);
                let tag = self.builder.ins().iconst(types::I64, 1);
                let c = self.builder.ins().call(self.rt.tagged_new1, &[tag, boxed]);
                Ok(self.builder.inst_results(c)[0])
            }
            MirCallee::Dynamic(callee_expr) => {
                // Tuple enum variant constructor: `ConfigError.NotFound(msg)`
                if let MirExprKind::EnumVariant { enum_id, variant } = &callee_expr.kind {
                    let ename = self.meta.enum_name_of(*enum_id, &callee_expr.ty);
                    let (tag, arity) = self
                        .meta
                        .enum_variant_tag(Some(*enum_id), ename, variant)
                        .ok_or_else(|| {
                        format!("unknown enum tuple variant '{ename}.{variant}'")
                    })?;
                    let tag_v = self.builder.ins().iconst(types::I64, tag);
                    let ar_v = self.builder.ins().iconst(types::I64, arity as i64);
                    let call = self
                        .builder
                        .ins()
                        .call(self.rt.tagged_alloc, &[tag_v, ar_v]);
                    let ptr = self.builder.inst_results(call)[0];
                    for (i, arg) in args.iter().enumerate() {
                        let v = self.translate_stored(&arg.expr)?;
                        if self.terminated {
                            return Ok(Value::from_u32(0));
                        }
                        let boxed = self.box_to_i64(v, &arg.expr.ty);
                        self.builder
                            .ins()
                            .store(MemFlags::new(), boxed, ptr, ((1 + i) * 8) as i32);
                    }
                    return Ok(ptr);
                }
                // Built-in or dynamic method call lowered as `Dynamic(Field { base, field })`
                // (e.g., `s.starts_with(...)`, `s.contains(...)`, `list.push(...)`).
                if let MirExprKind::Field { base, field } = &callee_expr.kind {
                    return self.translate_call(
                        &MirCallee::Method {
                            receiver: base.clone(),
                            method: field.clone(),
                            is_mut_self: false,
                        },
                        args,
                        _ret_ty,
                        call_span,
                    );
                }
                Err("indirect closure calls are not yet supported in Cranelift JIT".to_string())
            }
            MirCallee::ImportedFunction { module, name } => {
                if let Some(v) = self.try_translate_arena_call(module, name, args)? {
                    return Ok(v);
                }
                if let Some(v) = self.try_translate_std_sys_call(module, name, args)? {
                    return Ok(v);
                }
                if let Some(v) = self.try_translate_ffi_call(module, name, args, _ret_ty)? {
                    return Ok(v);
                }
                if let Some(v) = self.try_translate_py_call(module, name, args, _ret_ty)? {
                    return Ok(v);
                }
                if avocet_mir::kernel_safety::kernel_arg_index(module, name).is_some() {
                    return self.translate_std_par_call(name, args, _ret_ty, call_span);
                }
                let Some(&func_ref) = self.imported_fn_refs.get(&(module.clone(), name.clone()))
                else {
                    return Err(format!(
                        "unresolved cross-module call '{module}.{name}' in Cranelift codegen"
                    ));
                };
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
                if let Some(export) = self.meta.imported_native.get(&format!("{module}.{name}")) {
                    for (value, _) in arg_vals
                        .iter()
                        .zip(&export.owned_params)
                        .filter(|(_, owned)| **owned)
                    {
                        self.builder.ins().call(self.rt.dup, &[*value]);
                    }
                }
                if !self.is_aot {
                    let cs_id = self.traps.register_call_site(call_span);
                    let cs_val = self.builder.ins().iconst(types::I64, i64::from(cs_id));
                    self.builder.ins().call(self.rt.set_cs, &[cs_val]);
                }

                let call = self.builder.ins().call(func_ref, &arg_vals);
                let result = self.builder.inst_results(call)[0];
                if !self.is_aot {
                    self.emit_trap_unwind_check();
                }
                Ok(result)
            }
        }
    }

    /// Lowers `std.par.map`, `std.par.zip_map`, and `std.par.reduce` to hardware SIMD kernels
    /// (`avocet-rt::simd` AVX2+FMA / NEON) for canonical numerical patterns, with a zero-growth
    /// inline native loop fallback for arbitrary lambdas (Week 37).
    fn begin_gpu_dispatch(&mut self, span: ByteSpan, a: Value, b: Option<Value>) -> Option<Block> {
        let (id, captures) = *self.meta.gpu_sites.get(&span)?;
        let dispatch = self.rt.gpu_dispatch?;
        let null = self.builder.ins().iconst(self.ptr_ty, 0);
        let ptr = if captures.is_empty() {
            null
        } else {
            let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                (captures.len() * 8) as u32,
                3,
            ));
            for (idx, &local) in captures.iter().enumerate() {
                let value = self.load_local(LocalId(local));
                let value = match self.builder.func.dfg.value_type(value) {
                    types::F32 => {
                        let bits = self
                            .builder
                            .ins()
                            .bitcast(types::I32, MemFlags::new(), value);
                        self.builder.ins().uextend(types::I64, bits)
                    }
                    types::F64 => self
                        .builder
                        .ins()
                        .bitcast(types::I64, MemFlags::new(), value),
                    _ => value,
                };
                self.builder
                    .ins()
                    .stack_store(value, slot, (idx * 8) as i32);
            }
            self.builder.ins().stack_addr(self.ptr_ty, slot, 0)
        };
        let id = self.builder.ins().iconst(types::I64, id as i64);
        let call = self
            .builder
            .ins()
            .call(dispatch, &[id, a, b.unwrap_or(null), ptr]);
        let result = self.builder.inst_results(call)[0];
        let gpu_succeeded = self.builder.ins().icmp_imm(IntCC::NotEqual, result, 0);
        let cpu = self.builder.create_block();
        let join = self.builder.create_block();
        self.builder.append_block_param(join, self.ptr_ty);
        self.builder
            .ins()
            .brif(gpu_succeeded, join, &[result], cpu, &[]);
        self.builder.switch_to_block(cpu);
        Some(join)
    }

    fn finish_gpu_dispatch(&mut self, join: Option<Block>, result: Value) -> Value {
        if let Some(join) = join {
            self.builder.ins().jump(join, &[result]);
            self.builder.switch_to_block(join);
            self.builder.block_params(join)[0]
        } else {
            result
        }
    }

    fn translate_std_par_call(
        &mut self,
        name: &str,
        args: &[MirCallArg],
        ret_ty: &Ty,
        span: ByteSpan,
    ) -> Result<Value, String> {
        match name {
            "zip_map" => {
                if args.len() != 3 {
                    return Err(format!(
                        "std.par.zip_map expects 3 arguments, got {}",
                        args.len()
                    ));
                }
                let a_ptr = self.translate_expr(&args[0].expr)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let b_ptr = self.translate_expr(&args[1].expr)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let MirExprKind::Lambda { params, body } = &args[2].expr.kind else {
                    return Err("std.par.zip_map requires an inline lambda kernel".to_string());
                };
                if params.len() != 2 {
                    return Err("std.par.zip_map lambda must take 2 parameters".to_string());
                }
                let x_id = params[0].local_id;
                let y_id = params[1].local_id;
                let a_elem = match &args[0].expr.ty {
                    Ty::List(e) => e.as_ref().clone(),
                    _ => Ty::I64,
                };
                let b_elem = match &args[1].expr.ty {
                    Ty::List(e) => e.as_ref().clone(),
                    _ => Ty::I64,
                };
                let out_elem = match ret_ty {
                    Ty::List(e) => e.as_ref().clone(),
                    _ => a_elem.clone(),
                };
                let gpu = self.begin_gpu_dispatch(span, a_ptr, Some(b_ptr));

                // SIMD Fast-Path 1: `scale_add` (`alpha * x + y` on `[f64]` or `[f32]`)
                if a_elem == b_elem
                    && a_elem == out_elem
                    && matches!(a_elem, Ty::F64 | Ty::F32)
                    && let Some((alpha_expr, swapped)) = match_scale_add_expr(body, x_id, y_id)
                {
                    let alpha_val = self.translate_expr(alpha_expr)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    let (first, second) = if swapped {
                        (b_ptr, a_ptr)
                    } else {
                        (a_ptr, b_ptr)
                    };
                    let func = match (a_elem, gpu.is_some()) {
                        (Ty::F64, true) => self.rt.gpu_scale_add_f64.expect("fat AOT"),
                        (Ty::F64, false) => self.rt.par_scale_add_f64,
                        (_, true) => self.rt.gpu_scale_add_f32.expect("fat AOT"),
                        (_, false) => self.rt.par_scale_add_f32,
                    };
                    let call = self.builder.ins().call(func, &[first, second, alpha_val]);
                    return Ok(self.finish_gpu_dispatch(gpu, self.builder.inst_results(call)[0]));
                }

                // SIMD Fast-Path 2: `zip_map(a, b, |x, y| x <op> y)` on `[f64]`
                if a_elem == Ty::F64
                    && b_elem == Ty::F64
                    && out_elem == Ty::F64
                    && let Some(op_code) = match_zip_binop_expr(body, x_id, y_id)
                {
                    let op_v = self.builder.ins().iconst(types::I64, op_code);
                    let call = self
                        .builder
                        .ins()
                        .call(self.rt.par_zip_binop_f64, &[a_ptr, b_ptr, op_v]);
                    return Ok(self.finish_gpu_dispatch(gpu, self.builder.inst_results(call)[0]));
                }

                // General zero-growth inline loop fallback for any lambda `|x, y| body`
                self.ensure_lambda_local_storage(x_id, &a_elem);
                self.ensure_lambda_local_storage(y_id, &b_elem);
                let len_a = self.emit_list_len_inline(a_ptr);
                let len_b = self.emit_list_len_inline(b_ptr);
                let a_lt_b = self.builder.ins().icmp(IntCC::SignedLessThan, len_a, len_b);
                let n = self.builder.ins().select(a_lt_b, len_a, len_b);
                let alloc_call = self.builder.ins().call(self.rt.par_alloc_list, &[n]);
                let out_ptr = self.builder.inst_results(alloc_call)[0];
                let a_data = self
                    .builder
                    .ins()
                    .load(self.ptr_ty, MemFlags::new(), a_ptr, 16);
                let b_data = self
                    .builder
                    .ins()
                    .load(self.ptr_ty, MemFlags::new(), b_ptr, 16);
                let out_data = self
                    .builder
                    .ins()
                    .load(self.ptr_ty, MemFlags::new(), out_ptr, 16);

                let hdr_bb = self.builder.create_block();
                let body_bb = self.builder.create_block();
                let exit_bb = self.builder.create_block();
                self.builder.append_block_param(hdr_bb, types::I64);

                let zero = self.builder.ins().iconst(types::I64, 0);
                self.builder.ins().jump(hdr_bb, &[zero]);

                self.builder.switch_to_block(hdr_bb);
                let idx = self.builder.block_params(hdr_bb)[0];
                let cond = self.builder.ins().icmp(IntCC::SignedLessThan, idx, n);
                self.builder.ins().brif(cond, body_bb, &[], exit_bb, &[]);

                self.builder.switch_to_block(body_bb);
                let raw_x = self.emit_list_get_unchecked(a_data, idx);
                let raw_y = self.emit_list_get_unchecked(b_data, idx);
                let vx = self.unbox_from_i64(raw_x, &a_elem);
                let vy = self.unbox_from_i64(raw_y, &b_elem);
                self.store_local(x_id, vx);
                self.store_local(y_id, vy);
                let out_v = self.translate_expr(body)?;
                if !self.terminated {
                    let boxed = self.box_to_i64(out_v, &out_elem);
                    self.emit_list_set_unchecked(out_data, idx, boxed);
                    let next = self.builder.ins().iadd_imm(idx, 1);
                    self.builder.ins().jump(hdr_bb, &[next]);
                }

                self.builder.switch_to_block(exit_bb);
                self.terminated = false;
                Ok(self.finish_gpu_dispatch(gpu, out_ptr))
            }
            "map" => {
                if args.len() != 2 {
                    return Err(format!(
                        "std.par.map expects 2 arguments, got {}",
                        args.len()
                    ));
                }
                let xs_ptr = self.translate_expr(&args[0].expr)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let MirExprKind::Lambda { params, body } = &args[1].expr.kind else {
                    return Err("std.par.map requires an inline lambda kernel".to_string());
                };
                if params.len() != 1 {
                    return Err("std.par.map lambda must take 1 parameter".to_string());
                }
                let x_id = params[0].local_id;
                let in_elem = match &args[0].expr.ty {
                    Ty::List(e) => e.as_ref().clone(),
                    _ => Ty::I64,
                };
                let owns_input = !avocet_mir::needs_rc(&in_elem)
                    && matches!(&args[0].expr.kind, MirExprKind::Call {
                        callee: MirCallee::ImportedFunction { module, name }, ..
                    } if module == "std.par" && name == "map");
                let out_elem = match ret_ty {
                    Ty::List(e) => e.as_ref().clone(),
                    _ => in_elem.clone(),
                };
                let gpu = self.begin_gpu_dispatch(span, xs_ptr, None);

                // SIMD Fast-Path: affine map `alpha * x + beta` on `[f64]`
                if in_elem == Ty::F64
                    && out_elem == Ty::F64
                    && let Some((alpha_opt, beta_opt)) = match_map_affine_expr(body, x_id)
                    && (gpu.is_none() || (alpha_opt.is_some() && beta_opt.is_some()))
                {
                    let alpha_v = match alpha_opt {
                        Some(ae) => self.translate_expr(ae)?,
                        None => self.builder.ins().f64const(1.0),
                    };
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    let beta_v = match beta_opt {
                        Some(be) => self.translate_expr(be)?,
                        None => self.builder.ins().f64const(0.0),
                    };
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    let func = if gpu.is_some() {
                        self.rt.gpu_map_affine_f64.expect("fat AOT")
                    } else {
                        self.rt.par_map_affine_f64
                    };
                    let call = self.builder.ins().call(func, &[xs_ptr, alpha_v, beta_v]);
                    let value = self.finish_gpu_dispatch(gpu, self.builder.inst_results(call)[0]);
                    if owns_input {
                        self.builder.ins().call(self.rt.list_drop, &[xs_ptr]);
                    }
                    return Ok(value);
                }

                // General zero-growth inline loop fallback for any lambda `|x| body`
                self.ensure_lambda_local_storage(x_id, &in_elem);
                let n = self.emit_list_len_inline(xs_ptr);
                let alloc_call = self.builder.ins().call(self.rt.par_alloc_list, &[n]);
                let out_ptr = self.builder.inst_results(alloc_call)[0];
                let xs_data = self
                    .builder
                    .ins()
                    .load(self.ptr_ty, MemFlags::new(), xs_ptr, 16);
                let out_data = self
                    .builder
                    .ins()
                    .load(self.ptr_ty, MemFlags::new(), out_ptr, 16);

                let hdr_bb = self.builder.create_block();
                let body_bb = self.builder.create_block();
                let exit_bb = self.builder.create_block();
                self.builder.append_block_param(hdr_bb, types::I64);

                let zero = self.builder.ins().iconst(types::I64, 0);
                self.builder.ins().jump(hdr_bb, &[zero]);

                self.builder.switch_to_block(hdr_bb);
                let idx = self.builder.block_params(hdr_bb)[0];
                let cond = self.builder.ins().icmp(IntCC::SignedLessThan, idx, n);
                self.builder.ins().brif(cond, body_bb, &[], exit_bb, &[]);

                self.builder.switch_to_block(body_bb);
                let raw_x = self.emit_list_get_unchecked(xs_data, idx);
                let vx = self.unbox_from_i64(raw_x, &in_elem);
                self.store_local(x_id, vx);
                let out_v = self.translate_expr(body)?;
                if !self.terminated {
                    let boxed = self.box_to_i64(out_v, &out_elem);
                    self.emit_list_set_unchecked(out_data, idx, boxed);
                    let next = self.builder.ins().iadd_imm(idx, 1);
                    self.builder.ins().jump(hdr_bb, &[next]);
                }

                self.builder.switch_to_block(exit_bb);
                self.terminated = false;
                let value = self.finish_gpu_dispatch(gpu, out_ptr);
                if owns_input {
                    self.builder.ins().call(self.rt.list_drop, &[xs_ptr]);
                }
                Ok(value)
            }
            "reduce" => {
                if args.len() != 3 {
                    return Err(format!(
                        "std.par.reduce expects 3 arguments, got {}",
                        args.len()
                    ));
                }
                let MirExprKind::Lambda { params, body } = &args[2].expr.kind else {
                    return Err("std.par.reduce requires an inline lambda kernel".to_string());
                };
                if params.len() != 2 {
                    return Err("std.par.reduce lambda must take 2 parameters".to_string());
                }
                let acc_id = params[0].local_id;
                let x_id = params[1].local_id;
                let elem_ty = match &args[0].expr.ty {
                    Ty::List(e) => e.as_ref().clone(),
                    _ => ret_ty.clone(),
                };
                let is_add = match_reduce_add_expr(body, acc_id, x_id);

                // SIMD Fast-Path 1: Fused dot product `reduce(zip_map(a, b, |x, y| x * y), init, |acc, v| acc + v)`
                if is_add
                    && *ret_ty == Ty::F64
                    && let MirExprKind::Call {
                        callee: MirCallee::ImportedFunction { module, name },
                        args: zargs,
                    } = &args[0].expr.kind
                    && module == "std.par"
                    && name == "zip_map"
                    && zargs.len() == 3
                    && let MirExprKind::Lambda {
                        params: zp,
                        body: zb,
                    } = &zargs[2].expr.kind
                    && zp.len() == 2
                    && match_zip_binop_expr(zb, zp[0].local_id, zp[1].local_id) == Some(2)
                {
                    let a_ptr = self.translate_expr(&zargs[0].expr)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    let b_ptr = self.translate_expr(&zargs[1].expr)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    let init_v = self.translate_expr(&args[1].expr)?;
                    if self.terminated {
                        return Ok(Value::from_u32(0));
                    }
                    let call = self
                        .builder
                        .ins()
                        .call(self.rt.par_dot_f64, &[a_ptr, b_ptr, init_v]);
                    return Ok(self.builder.inst_results(call)[0]);
                }

                let xs_ptr = self.translate_expr(&args[0].expr)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }
                let init_v = self.translate_expr(&args[1].expr)?;
                if self.terminated {
                    return Ok(Value::from_u32(0));
                }

                // SIMD Fast-Path 2: Sum reduction `|acc, x| acc + x` on `[f64]` / `[f32]` / `[i64]`
                if is_add && elem_ty == *ret_ty {
                    let rt_fn = match ret_ty {
                        Ty::F64 => Some(self.rt.par_reduce_sum_f64),
                        Ty::F32 => Some(self.rt.par_reduce_sum_f32),
                        Ty::I64 => Some(self.rt.par_reduce_sum_i64),
                        _ => None,
                    };
                    if let Some(func) = rt_fn {
                        let call = self.builder.ins().call(func, &[xs_ptr, init_v]);
                        return Ok(self.builder.inst_results(call)[0]);
                    }
                }

                // General inline reduction loop fallback
                self.ensure_lambda_local_storage(acc_id, ret_ty);
                self.ensure_lambda_local_storage(x_id, &elem_ty);
                let n = self.emit_list_len_inline(xs_ptr);
                let xs_data = self
                    .builder
                    .ins()
                    .load(self.ptr_ty, MemFlags::new(), xs_ptr, 16);
                let acc_clif_ty = clif_val_ty(ret_ty);

                let hdr_bb = self.builder.create_block();
                let body_bb = self.builder.create_block();
                let exit_bb = self.builder.create_block();
                self.builder.append_block_param(hdr_bb, types::I64);
                self.builder.append_block_param(hdr_bb, acc_clif_ty);

                let zero = self.builder.ins().iconst(types::I64, 0);
                self.builder.ins().jump(hdr_bb, &[zero, init_v]);

                self.builder.switch_to_block(hdr_bb);
                let idx = self.builder.block_params(hdr_bb)[0];
                let cur_acc = self.builder.block_params(hdr_bb)[1];
                let cond = self.builder.ins().icmp(IntCC::SignedLessThan, idx, n);
                self.builder.ins().brif(cond, body_bb, &[], exit_bb, &[]);

                self.builder.switch_to_block(body_bb);
                let raw_x = self.emit_list_get_unchecked(xs_data, idx);
                let vx = self.unbox_from_i64(raw_x, &elem_ty);
                self.store_local(acc_id, cur_acc);
                self.store_local(x_id, vx);
                let next_acc = self.translate_expr(body)?;
                if !self.terminated {
                    let next_idx = self.builder.ins().iadd_imm(idx, 1);
                    self.builder.ins().jump(hdr_bb, &[next_idx, next_acc]);
                }

                self.builder.switch_to_block(exit_bb);
                self.terminated = false;
                Ok(cur_acc)
            }
            other => Err(format!("unknown std.par function '{other}'")),
        }
    }

    fn ensure_lambda_local_storage(&mut self, id: LocalId, ty: &Ty) {
        let cty = clif_val_ty(ty);
        while self.storage.len() <= id.0 {
            let var = Variable::from_u32((self.storage.len() + self.old_vars.len() + 1024) as u32);
            self.builder.declare_var(var, cty);
            self.storage.push(LocalStorage::Reg(var, cty));
        }
    }

    /// Directly lowers a boolean condition expression into control flow (`brif` / `jump`)
    /// without materializing `i64` booleans via `uextend` or short-circuit block parameters.
    ///
    /// Includes the unsigned range-check peephole:
    /// `x >= a and x <= b` (or `x >= a and x < b`) → `(x - a) <=u (b - a)` (single compare!).
    fn translate_cond(
        &mut self,
        expr: &MirExpr,
        true_bb: Block,
        false_bb: Block,
    ) -> Result<(), String> {
        match &expr.kind {
            MirExprKind::BoolLit(true) => {
                self.builder.ins().jump(true_bb, &[]);
                return Ok(());
            }
            MirExprKind::BoolLit(false) => {
                self.builder.ins().jump(false_bb, &[]);
                return Ok(());
            }
            MirExprKind::Unary {
                op: UnaryOp::Not,
                operand,
            } => {
                return self.translate_cond(operand, false_bb, true_bb);
            }
            MirExprKind::Block(block) if block.tail_expr.is_some() => {
                self.defer_scopes.push(Vec::new());
                for (idx, stmt) in block.stmts.iter().enumerate() {
                    if self.terminated {
                        break;
                    }
                    let rest = &block.stmts[idx + 1..];
                    self.translate_stmt_with_rest(stmt, rest, block.tail_expr.as_deref())?;
                }
                let scope_defers = self.defer_scopes.pop().unwrap_or_default();
                if self.terminated {
                    return Ok(());
                }
                if scope_defers.is_empty()
                    && let Some(tail) = &block.tail_expr
                {
                    return self.translate_cond(tail, true_bb, false_bb);
                }
                let val = if let Some(tail) = &block.tail_expr {
                    self.translate_expr(tail)?
                } else {
                    self.builder.ins().iconst(types::I64, 0)
                };
                if !self.terminated {
                    self.emit_scope_defers_lifo(scope_defers)?;
                }
                if !self.terminated {
                    self.builder.ins().brif(val, true_bb, &[], false_bb, &[]);
                }
                return Ok(());
            }
            MirExprKind::Binary {
                op: BinaryOp::And,
                left,
                right,
            } => {
                // Range-check peephole: `x >= lo and x <= hi` → `(x - lo) <=u (hi - lo)`.
                if let Some((local_id, lo, span_u)) = match_int_range_and(left, right) {
                    let v = self.load_local(local_id);
                    let shifted = if lo == 0 {
                        v
                    } else {
                        let lo_v = self.builder.ins().iconst(types::I64, lo);
                        self.builder.ins().isub(v, lo_v)
                    };
                    let limit = self.builder.ins().iconst(types::I64, span_u as i64);
                    let cmp =
                        self.builder
                            .ins()
                            .icmp(IntCC::UnsignedLessThanOrEqual, shifted, limit);
                    self.builder.ins().brif(cmp, true_bb, &[], false_bb, &[]);
                    return Ok(());
                }
                let rhs_bb = self.builder.create_block();
                let pre_bounds = self.proven_in_bounds.clone();
                self.translate_cond(left, rhs_bb, false_bb)?;
                self.builder.switch_to_block(rhs_bb);
                self.terminated = false;
                self.apply_cond_true_bounds(left);
                let res = self.translate_cond(right, true_bb, false_bb);
                self.proven_in_bounds = pre_bounds;
                return res;
            }
            MirExprKind::Binary {
                op: BinaryOp::Or,
                left,
                right,
            } => {
                let rhs_bb = self.builder.create_block();
                self.translate_cond(left, true_bb, rhs_bb)?;
                self.builder.switch_to_block(rhs_bb);
                self.terminated = false;
                return self.translate_cond(right, true_bb, false_bb);
            }
            _ => {}
        }

        if let Some(cmp_i1) = self.try_translate_cond_i1(expr)? {
            if !self.terminated {
                self.builder.ins().brif(cmp_i1, true_bb, &[], false_bb, &[]);
            }
            return Ok(());
        }

        let cond = self.translate_expr(expr)?;
        if !self.terminated {
            self.builder.ins().brif(cond, true_bb, &[], false_bb, &[]);
        }
        Ok(())
    }

    /// Evaluates a scalar comparison (or range-check peephole) directly into a Cranelift `i8`
    /// (`b1` predicate) suitable for `brif` or `select` (`cmov`) without `uextend`.
    fn try_translate_cond_i1(&mut self, expr: &MirExpr) -> Result<Option<Value>, String> {
        if let MirExprKind::Binary { op, left, right } = &expr.kind {
            if *op == BinaryOp::And
                && let Some((local_id, lo, span_u)) = match_int_range_and(left, right)
            {
                let v = self.load_local(local_id);
                let shifted = if lo == 0 {
                    v
                } else {
                    let lo_v = self.builder.ins().iconst(types::I64, lo);
                    self.builder.ins().isub(v, lo_v)
                };
                let limit = self.builder.ins().iconst(types::I64, span_u as i64);
                let cmp = self
                    .builder
                    .ins()
                    .icmp(IntCC::UnsignedLessThanOrEqual, shifted, limit);
                return Ok(Some(cmp));
            }
            // Strings, optionals, results and lists compare structurally (`emit_binary_values`).
            if left.ty != Ty::Str
                && !Self::needs_structural_eq(&left.ty)
                && matches!(
                    op,
                    BinaryOp::Eq
                        | BinaryOp::Ne
                        | BinaryOp::Lt
                        | BinaryOp::Le
                        | BinaryOp::Gt
                        | BinaryOp::Ge
                )
            {
                let lhs = self.translate_expr(left)?;
                if self.terminated {
                    return Ok(Some(Value::from_u32(0)));
                }
                let rhs = self.translate_expr(right)?;
                if self.terminated {
                    return Ok(Some(Value::from_u32(0)));
                }
                let cmp = if left.ty.is_float() {
                    let cc = match op {
                        BinaryOp::Eq => FloatCC::Equal,
                        BinaryOp::Ne => FloatCC::NotEqual,
                        BinaryOp::Lt => FloatCC::LessThan,
                        BinaryOp::Le => FloatCC::LessThanOrEqual,
                        BinaryOp::Gt => FloatCC::GreaterThan,
                        BinaryOp::Ge => FloatCC::GreaterThanOrEqual,
                        _ => unreachable!(),
                    };
                    self.builder.ins().fcmp(cc, lhs, rhs)
                } else {
                    let cc = match op {
                        BinaryOp::Eq => IntCC::Equal,
                        BinaryOp::Ne => IntCC::NotEqual,
                        BinaryOp::Lt => IntCC::SignedLessThan,
                        BinaryOp::Le => IntCC::SignedLessThanOrEqual,
                        BinaryOp::Gt => IntCC::SignedGreaterThan,
                        BinaryOp::Ge => IntCC::SignedGreaterThanOrEqual,
                        _ => unreachable!(),
                    };
                    self.builder.ins().icmp(cc, lhs, rhs)
                };
                return Ok(Some(cmp));
            }
        }
        Ok(None)
    }

    /// If-conversion (`cmov` / `select`): lowers simple branchless scalar assignments
    /// (`if cond { v = rhs }` or `if cond { v op1= rhs1 } else { v op2= rhs2 }`) into
    /// a single Cranelift `select` instruction to avoid unpredictable branch mispredictions.
    fn try_translate_if_as_select(
        &mut self,
        condition: &MirExpr,
        then_branch: &MirBlock,
        else_branch: Option<&MirExpr>,
    ) -> Result<bool, String> {
        let Some((dst_then, op_then, rhs_then)) = extract_simple_scalar_assign(then_branch) else {
            return Ok(false);
        };
        if !matches!(self.storage[dst_then.0], LocalStorage::Reg(_, _))
            || self.loop_exit_flags.contains_key(&dst_then.0)
        {
            return Ok(false);
        }

        match else_branch {
            None => {
                // `if cond { dst op= rhs }` -> `dst = select(cond, new_val, old_val)`
                if !is_pure_cheap_scalar_expr(rhs_then) {
                    return Ok(false);
                }
                let Some(cond_i1) = self.try_translate_cond_i1(condition)? else {
                    return Ok(false);
                };
                if self.terminated {
                    return Ok(true);
                }
                let old_val = self.load_local(dst_then);
                let rhs_val = self.translate_expr(rhs_then)?;
                if self.terminated {
                    return Ok(true);
                }
                let ty = self.local_clif_ty(dst_then);
                let is_float = ty == types::F32 || ty == types::F64;
                let new_val = self.apply_assign_op(op_then, old_val, rhs_val, is_float);
                let selected = self.builder.ins().select(cond_i1, new_val, old_val);
                self.store_local(dst_then, selected);
                self.known_true_flags.remove(&dst_then.0);
                // Preserve `proven_in_bounds` for `dst` if the conditional update assigns
                // another local that is ALSO proven in-bounds (e.g. `swap_idx = left`).
                if op_then == AssignOp::Assign
                    && let MirExprKind::Local(src_id) = rhs_then.kind
                {
                    let preserved: HashSet<(usize, usize)> = self
                        .proven_in_bounds
                        .iter()
                        .copied()
                        .filter(|&(lid, iid)| {
                            iid != dst_then.0 || self.proven_in_bounds.contains(&(lid, src_id.0))
                        })
                        .collect();
                    self.proven_in_bounds = preserved;
                } else {
                    self.proven_in_bounds.retain(|&(_, iid)| iid != dst_then.0);
                }
                Ok(true)
            }
            Some(else_expr) => {
                let MirExprKind::Block(else_block) = &else_expr.kind else {
                    return Ok(false);
                };
                let Some((dst_else, op_else, rhs_else)) = extract_simple_scalar_assign(else_block)
                else {
                    return Ok(false);
                };
                if dst_else != dst_then
                    || !is_pure_cheap_scalar_expr(rhs_then)
                    || !is_pure_cheap_scalar_expr(rhs_else)
                {
                    return Ok(false);
                }
                let Some(cond_i1) = self.try_translate_cond_i1(condition)? else {
                    return Ok(false);
                };
                if self.terminated {
                    return Ok(true);
                }
                let old_val = self.load_local(dst_then);
                let r1 = self.translate_expr(rhs_then)?;
                let r2 = self.translate_expr(rhs_else)?;
                if self.terminated {
                    return Ok(true);
                }
                let ty = self.local_clif_ty(dst_then);
                let is_float = ty == types::F32 || ty == types::F64;
                let v1 = self.apply_assign_op(op_then, old_val, r1, is_float);
                let v2 = self.apply_assign_op(op_else, old_val, r2, is_float);
                let selected = self.builder.ins().select(cond_i1, v1, v2);
                self.store_local(dst_then, selected);
                self.known_true_flags.remove(&dst_then.0);
                self.proven_in_bounds.retain(|&(_, iid)| iid != dst_then.0);
                Ok(true)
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
        // Attempt branchless `select` (`cmov`) lowering for pure scalar assignments.
        if *result_ty == Ty::Unit
            && self.try_translate_if_as_select(condition, then_branch, else_branch)?
        {
            return Ok(self.zero_val(types::I64));
        }

        // Statement-style `if cond { ... }` with no `else`: branch directly to `merge_block`
        // without creating an empty `else_block` or block parameter!
        if *result_ty == Ty::Unit && else_branch.is_none() {
            let then_block = self.builder.create_block();
            let merge_block = self.builder.create_block();

            let pre_bounds = self.proven_in_bounds.clone();
            self.translate_cond(condition, then_block, merge_block)?;
            self.known_true_flags.clear();

            self.builder.switch_to_block(then_block);
            self.terminated = false;
            self.proven_in_bounds = pre_bounds.clone();
            self.apply_cond_true_bounds(condition);
            let _ = self.translate_block(then_branch)?;
            let then_bounds = self.proven_in_bounds.clone();
            let then_fell_through = !self.terminated;
            if then_fell_through {
                self.builder.ins().jump(merge_block, &[]);
            }

            self.builder.switch_to_block(merge_block);
            self.terminated = false;
            self.known_true_flags.clear();
            // Intersect bounds across the taken and not-taken paths into merge_block!
            let mut else_bounds = pre_bounds;
            self.proven_in_bounds = else_bounds.clone();
            self.apply_cond_false_bounds(condition);
            else_bounds = self.proven_in_bounds.clone();
            if then_fell_through {
                self.proven_in_bounds = then_bounds.intersection(&else_bounds).copied().collect();
            } else {
                self.proven_in_bounds = else_bounds;
            }
            return Ok(self.zero_val(types::I64));
        }

        let merge_ty = clif_val_ty(result_ty);
        let then_block = self.builder.create_block();
        let else_block = self.builder.create_block();
        let merge_block = self.builder.create_block();
        self.builder.append_block_param(merge_block, merge_ty);

        let pre_bounds = self.proven_in_bounds.clone();
        self.translate_cond(condition, then_block, else_block)?;
        self.known_true_flags.clear();

        // Then branch
        self.builder.switch_to_block(then_block);
        self.terminated = false;
        self.proven_in_bounds = pre_bounds.clone();
        self.apply_cond_true_bounds(condition);
        let then_val = self.translate_block(then_branch)?;
        let then_bounds = self.proven_in_bounds.clone();
        let then_fell_through = !self.terminated;
        if then_fell_through {
            let v = then_val.unwrap_or_else(|| self.zero_val(merge_ty));
            self.builder.ins().jump(merge_block, &[v]);
        }

        // Else branch
        self.builder.switch_to_block(else_block);
        self.terminated = false;
        self.proven_in_bounds = pre_bounds;
        self.apply_cond_false_bounds(condition);
        let else_val = match else_branch {
            Some(expr) => Some(self.translate_expr(expr)?),
            None => None,
        };
        let else_bounds = self.proven_in_bounds.clone();
        let else_fell_through = !self.terminated;
        if else_fell_through {
            let v = else_val.unwrap_or_else(|| self.zero_val(merge_ty));
            self.builder.ins().jump(merge_block, &[v]);
        }

        self.known_true_flags.clear();
        self.proven_in_bounds = match (then_fell_through, else_fell_through) {
            (true, true) => then_bounds.intersection(&else_bounds).copied().collect(),
            (true, false) => then_bounds,
            (false, true) => else_bounds,
            (false, false) => HashSet::new(),
        };
        if then_fell_through || else_fell_through {
            self.builder.switch_to_block(merge_block);
            self.terminated = false;
            Ok(self.builder.block_params(merge_block)[0])
        } else {
            self.builder.switch_to_block(merge_block);
            let zero = self.zero_val(self.ret_clif_ty);
            self.builder.ins().return_(&[zero]);
            self.terminated = true;
            Ok(Value::from_u32(0))
        }
    }

    fn update_in_bounds_on_write(&mut self, dst: usize, op: AssignOp, value: &MirExpr) {
        if op == AssignOp::Assign
            && let MirExprKind::Local(src) = value.kind
        {
            let copied: Vec<(usize, usize)> = self
                .proven_in_bounds
                .iter()
                .filter(|&&(_, iid)| iid == src.0)
                .map(|&(lid, _)| (lid, dst))
                .collect();
            self.proven_in_bounds.retain(|&(_, iid)| iid != dst);
            self.proven_in_bounds.extend(copied);
        } else {
            self.proven_in_bounds.retain(|&(_, iid)| iid != dst);
        }
    }

    fn apply_cond_true_bounds(&mut self, cond: &MirExpr) {
        match &cond.kind {
            MirExprKind::Binary {
                op: BinaryOp::And,
                left,
                right,
            } => {
                self.apply_cond_true_bounds(left);
                self.apply_cond_true_bounds(right);
            }
            MirExprKind::Binary {
                op: BinaryOp::Lt,
                left,
                right,
            } => {
                if let (MirExprKind::Local(idx), MirExprKind::Local(bound)) =
                    (&left.kind, &right.kind)
                    && self.non_neg_locals.contains(&idx.0)
                {
                    let lists: Vec<usize> = self
                        .list_le_len
                        .iter()
                        .filter(|(_, bs)| bs.contains(&bound.0))
                        .map(|(&lid, _)| lid)
                        .chain(
                            self.list_lt_len
                                .iter()
                                .filter(|(_, bs)| bs.contains(&bound.0))
                                .map(|(&lid, _)| lid),
                        )
                        .collect();
                    for lid in lists {
                        self.proven_in_bounds.insert((lid, idx.0));
                    }
                }
            }
            MirExprKind::Binary {
                op: BinaryOp::Le,
                left,
                right,
            } => {
                if let (MirExprKind::Local(idx), MirExprKind::Local(bound)) =
                    (&left.kind, &right.kind)
                    && self.non_neg_locals.contains(&idx.0)
                {
                    let lists: Vec<usize> = self
                        .list_lt_len
                        .iter()
                        .filter(|(_, bs)| bs.contains(&bound.0))
                        .map(|(&lid, _)| lid)
                        .collect();
                    for lid in lists {
                        self.proven_in_bounds.insert((lid, idx.0));
                    }
                }
            }
            _ => {}
        }
    }

    fn apply_cond_false_bounds(&mut self, cond: &MirExpr) {
        // When `if idx > bound` is FALSE, we know `idx <= bound`!
        if let MirExprKind::Binary {
            op: BinaryOp::Gt,
            left,
            right,
        } = &cond.kind
            && let (MirExprKind::Local(idx), MirExprKind::Local(bound)) = (&left.kind, &right.kind)
            && self.non_neg_locals.contains(&idx.0)
        {
            let lists: Vec<usize> = self
                .list_lt_len
                .iter()
                .filter(|(_, bs)| bs.contains(&bound.0))
                .map(|(&lid, _)| lid)
                .collect();
            for lid in lists {
                self.proven_in_bounds.insert((lid, idx.0));
            }
        }
    }

    /// Translates an HIR contract expression (`requires` / `ensures`, supporting `old(...)`, `result`, and field access).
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
            HirExprKind::StringLit(s) => self.emit_string_literal(s),
            HirExprKind::NoneLit => Ok(self.builder.ins().iconst(types::I64, 0)),
            HirExprKind::Local(id) => match &self.invariant_fields {
                Some(fields) => fields
                    .get(id.0)
                    .copied()
                    .ok_or_else(|| format!("invariant field #{} out of range", id.0)),
                None => Ok(self.load_local(*id)),
            },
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
                    ConstVal::Str(s) => self.emit_string_literal(&s)?,
                })
            }
            HirExprKind::ResultRef => self
                .result_val
                .ok_or_else(|| "'result' is only valid inside 'ensures' clauses".to_string()),
            HirExprKind::Field { base, field, .. } => {
                if field == "len" {
                    if matches!(base.ty, Ty::List(_)) {
                        if self.invariant_fields.is_none()
                            && let HirExprKind::Local(id) = base.kind
                            && let Some((len, _)) = self.cached_list_params.get(&id.0).copied()
                        {
                            return Ok(len);
                        }
                        let base_val = self.translate_hir_expr(base)?;
                        return Ok(self.emit_list_len_inline(base_val));
                    }
                    if base.ty == Ty::Str {
                        let base_val = self.translate_hir_expr(base)?;
                        let c = self.builder.ins().call(self.rt.str_len, &[base_val]);
                        return Ok(self.builder.inst_results(c)[0]);
                    }
                }
                let base_val = self.translate_hir_expr(base)?;
                let sname = target_type_name(&base.ty);
                let (fidx, fty) = self
                    .meta
                    .struct_field_index(&sname, field)
                    .ok_or_else(|| format!("unknown field '{sname}.{field}' in contract"))?;
                Ok(self.builder.ins().load(
                    clif_val_ty(fty),
                    MemFlags::new(),
                    base_val,
                    (fidx * 8) as i32,
                ))
            }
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
                Ok(self.emit_numeric_cast(val, &arg.ty, target_ty, arg.span))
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
        let op_span = left.span.merge(right.span);
        self.emit_binary_values(op, lhs, rhs, &left.ty, right.span, op_span)
    }
}

pub(crate) fn eval_consts(mir: &MirProgram) -> Result<HashMap<String, ConstVal>, String> {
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
        HirExprKind::StringLit(s) => Ok(ConstVal::Str(s.clone())),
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
                    BinaryOp::Div | BinaryOp::Mod if b == 0 => {
                        return Err("integer division by zero in const expression".to_string());
                    }
                    BinaryOp::Div => a.wrapping_div(b),
                    BinaryOp::Mod => a.wrapping_rem(b),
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
                .ok_or_else(|| "cast in contract requires 1 argument".to_string())?;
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

/// The 64-bit word of an integer literal: `i64::MIN..=u64::MAX`, with `u64` values above
/// `i64::MAX` as their bit pattern (HIR has checked the literal against its type).
pub(crate) fn parse_int_literal(raw: &str) -> Result<i64, String> {
    match avocet_hir::int_literal_value(raw) {
        Some(v) if i64::try_from(v).is_ok() => Ok(v as i64),
        Some(v) if u64::try_from(v).is_ok() => Ok(v as u64 as i64),
        _ => Err(format!(
            "invalid integer literal '{raw}': outside i64::MIN..=u64::MAX"
        )),
    }
}

fn parse_float_literal(raw: &str) -> Result<f64, String> {
    let cleaned = raw.replace('_', "");
    cleaned
        .parse::<f64>()
        .map_err(|e| format!("invalid float literal '{raw}': {e}"))
}

/// Matches integer range checks `x >= lo and x <= hi` (or `x >= lo and x < hi`, in either
/// operand order) where `x` is the same local variable and `lo <= hi`, returning
/// `(local_id, lo, hi - lo)` so Cranelift emits a single unsigned `(x - lo) <=u (hi - lo)`.
fn match_int_range_and(left: &MirExpr, right: &MirExpr) -> Option<(LocalId, i64, u64)> {
    fn extract_bound(expr: &MirExpr) -> Option<(LocalId, i64, bool)> {
        // Returns `(local_id, inclusive_bound, is_lower_bound)`
        let MirExprKind::Binary {
            op,
            left: l,
            right: r,
        } = &expr.kind
        else {
            return None;
        };
        if l.ty.is_float() || l.ty == Ty::Str {
            return None;
        }
        match (&l.kind, *op, &r.kind) {
            (MirExprKind::Local(id), BinaryOp::Ge, MirExprKind::IntLit(s)) => {
                Some((*id, parse_int_literal(s).ok()?, true))
            }
            (MirExprKind::Local(id), BinaryOp::Gt, MirExprKind::IntLit(s)) => {
                Some((*id, parse_int_literal(s).ok()?.checked_add(1)?, true))
            }
            (MirExprKind::Local(id), BinaryOp::Le, MirExprKind::IntLit(s)) => {
                Some((*id, parse_int_literal(s).ok()?, false))
            }
            (MirExprKind::Local(id), BinaryOp::Lt, MirExprKind::IntLit(s)) => {
                Some((*id, parse_int_literal(s).ok()?.checked_sub(1)?, false))
            }
            (MirExprKind::IntLit(s), BinaryOp::Le, MirExprKind::Local(id)) => {
                Some((*id, parse_int_literal(s).ok()?, true))
            }
            (MirExprKind::IntLit(s), BinaryOp::Lt, MirExprKind::Local(id)) => {
                Some((*id, parse_int_literal(s).ok()?.checked_add(1)?, true))
            }
            (MirExprKind::IntLit(s), BinaryOp::Ge, MirExprKind::Local(id)) => {
                Some((*id, parse_int_literal(s).ok()?, false))
            }
            (MirExprKind::IntLit(s), BinaryOp::Gt, MirExprKind::Local(id)) => {
                Some((*id, parse_int_literal(s).ok()?.checked_sub(1)?, false))
            }
            _ => None,
        }
    }

    let (id1, b1, is_lo1) = extract_bound(left)?;
    let (id2, b2, is_lo2) = extract_bound(right)?;
    if id1 != id2 || is_lo1 == is_lo2 {
        return None;
    }
    let (lo, hi) = if is_lo1 { (b1, b2) } else { (b2, b1) };
    if lo > hi {
        return None;
    }
    let span = (i128::from(hi) - i128::from(lo)) as u64;
    if span <= i64::MAX as u64 {
        Some((id1, lo, span))
    } else {
        None
    }
}

fn extract_simple_scalar_assign(block: &MirBlock) -> Option<(LocalId, AssignOp, &MirExpr)> {
    if block.tail_expr.is_some() || block.stmts.len() != 1 {
        return None;
    }
    if let MirStmt::Assign {
        target, op, value, ..
    } = &block.stmts[0]
        && let MirExprKind::Local(id) = target.kind
        && *op != AssignOp::DivAssign
        // A sized integer's range check traps, so it must not run speculatively.
        && (*op == AssignOp::Assign || target.ty.narrow_int_range().is_none())
    {
        return Some((id, *op, value));
    }
    None
}

fn is_pure_cheap_scalar_expr(expr: &MirExpr) -> bool {
    match &expr.kind {
        MirExprKind::Local(_)
        | MirExprKind::IntLit(_)
        | MirExprKind::FloatLit(_)
        | MirExprKind::BoolLit(_) => true,
        // Arithmetic on a sized integer may trap (`E3021`), so it is not speculated.
        MirExprKind::Unary { operand, .. } => {
            operand.ty.narrow_int_range().is_none() && is_pure_cheap_scalar_expr(operand)
        }
        MirExprKind::Binary { op, left, right } => {
            !matches!(
                op,
                BinaryOp::Div | BinaryOp::Mod | BinaryOp::And | BinaryOp::Or | BinaryOp::Coalesce
            ) && left.ty != Ty::Str
                && left.ty.narrow_int_range().is_none()
                && is_pure_cheap_scalar_expr(left)
                && is_pure_cheap_scalar_expr(right)
        }
        _ => false,
    }
}

/// Detects `while flag` or `while flag and rest` (or `while rest and flag`).
fn detect_flag_loop_exit(cond: &MirExpr) -> Option<(usize, Option<&MirExpr>)> {
    match &cond.kind {
        MirExprKind::Local(id) => Some((id.0, None)),
        MirExprKind::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            if let MirExprKind::Local(id) = left.kind {
                Some((id.0, Some(right)))
            } else if let MirExprKind::Local(id) = right.kind {
                Some((id.0, Some(left)))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn block_has_defer(block: &MirBlock) -> bool {
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Defer { .. } => return true,
            MirStmt::While { body, .. } | MirStmt::For { body, .. } if block_has_defer(body) => {
                return true;
            }
            MirStmt::Expr(e) if expr_has_defer(e) => {
                return true;
            }
            _ => {}
        }
    }
    block.tail_expr.as_deref().is_some_and(expr_has_defer)
}

fn expr_has_defer(expr: &MirExpr) -> bool {
    match &expr.kind {
        MirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => block_has_defer(then_branch) || else_branch.as_deref().is_some_and(expr_has_defer),
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => block_has_defer(b),
        _ => false,
    }
}

/// Verifies that inside `block`, `flag_id` is NEVER read anywhere and every assignment to
/// `flag_id` is `flag = false` (and there are no statements executing after `flag = false`
/// inside the same block that could depend on control continuing until the header).
fn flag_only_assigned_false_in_block(flag_id: usize, block: &MirBlock) -> bool {
    for (idx, stmt) in block.stmts.iter().enumerate() {
        match stmt {
            MirStmt::Assign {
                target, op, value, ..
            } => {
                if let MirExprKind::Local(id) = target.kind
                    && id.0 == flag_id
                {
                    if *op != AssignOp::Assign || !matches!(value.kind, MirExprKind::BoolLit(false))
                    {
                        return false;
                    }
                    // Safe to immediately `jump exit_block` only if nothing follows in this block.
                    if idx + 1 != block.stmts.len() || block.tail_expr.is_some() {
                        return false;
                    }
                    continue;
                }
                if local_is_read_in_expr(flag_id, target) || local_is_read_in_expr(flag_id, value) {
                    return false;
                }
            }
            MirStmt::Let { value, .. } => {
                if local_is_read_in_expr(flag_id, value) {
                    return false;
                }
            }
            MirStmt::Return { value, .. } => {
                if value
                    .as_ref()
                    .is_some_and(|v| local_is_read_in_expr(flag_id, v))
                {
                    return false;
                }
            }
            MirStmt::Assert {
                condition, message, ..
            } => {
                if local_is_read_in_expr(flag_id, condition)
                    || message
                        .as_ref()
                        .is_some_and(|m| local_is_read_in_expr(flag_id, m))
                {
                    return false;
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                // Only allow nested loops if they don't touch `flag_id` at all.
                if local_is_read_in_expr(flag_id, condition)
                    || local_is_mentioned_in_block(flag_id, body)
                {
                    return false;
                }
            }
            MirStmt::For { iterable, body, .. } => {
                if local_is_read_in_expr(flag_id, iterable)
                    || local_is_mentioned_in_block(flag_id, body)
                {
                    return false;
                }
            }
            MirStmt::Expr(e) => {
                if !flag_only_assigned_false_in_expr(
                    flag_id,
                    e,
                    idx + 1 == block.stmts.len() && block.tail_expr.is_none(),
                ) {
                    return false;
                }
            }
            MirStmt::Defer { .. } => return false,
            MirStmt::Const(_) => {}
        }
    }
    block
        .tail_expr
        .as_deref()
        .is_none_or(|t| flag_only_assigned_false_in_expr(flag_id, t, true))
}

fn flag_only_assigned_false_in_expr(flag_id: usize, expr: &MirExpr, at_block_end: bool) -> bool {
    match &expr.kind {
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            if local_is_read_in_expr(flag_id, condition) {
                return false;
            }
            if !at_block_end {
                // If statements follow this `if` in the enclosing block, only allow if neither
                // branch assigns `flag_id` at all!
                return !local_is_mentioned_in_block(flag_id, then_branch)
                    && else_branch
                        .as_deref()
                        .is_none_or(|e| !local_is_mentioned_in_expr(flag_id, e));
            }
            flag_only_assigned_false_in_block(flag_id, then_branch)
                && else_branch
                    .as_deref()
                    .is_none_or(|e| flag_only_assigned_false_in_expr(flag_id, e, true))
        }
        MirExprKind::Block(b) => {
            if !at_block_end {
                !local_is_mentioned_in_block(flag_id, b)
            } else {
                flag_only_assigned_false_in_block(flag_id, b)
            }
        }
        _ => !local_is_read_in_expr(flag_id, expr),
    }
}

fn local_is_mentioned_in_block(local_id: usize, block: &MirBlock) -> bool {
    local_is_read_in_stmts(local_id, &block.stmts)
        || block
            .tail_expr
            .as_deref()
            .is_some_and(|e| local_is_mentioned_in_expr(local_id, e))
}

fn local_is_mentioned_in_expr(local_id: usize, expr: &MirExpr) -> bool {
    local_is_read_in_expr(local_id, expr)
}

fn local_is_read_in_stmts(local_id: usize, stmts: &[MirStmt]) -> bool {
    for stmt in stmts {
        match stmt {
            MirStmt::Let { value, .. } => {
                if local_is_read_in_expr(local_id, value) {
                    return true;
                }
            }
            MirStmt::Assign { target, value, .. } => {
                if local_is_read_in_expr(local_id, target) || local_is_read_in_expr(local_id, value)
                {
                    return true;
                }
            }
            MirStmt::Return { value: Some(v), .. } | MirStmt::Expr(v) => {
                if local_is_read_in_expr(local_id, v) {
                    return true;
                }
            }
            MirStmt::Assert {
                condition, message, ..
            } => {
                if local_is_read_in_expr(local_id, condition)
                    || message
                        .as_ref()
                        .is_some_and(|m| local_is_read_in_expr(local_id, m))
                {
                    return true;
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                if local_is_read_in_expr(local_id, condition)
                    || local_is_mentioned_in_block(local_id, body)
                {
                    return true;
                }
            }
            MirStmt::For { iterable, body, .. } => {
                if local_is_read_in_expr(local_id, iterable)
                    || local_is_mentioned_in_block(local_id, body)
                {
                    return true;
                }
            }
            MirStmt::Defer { body, .. } => {
                if local_is_read_in_expr(local_id, body) {
                    return true;
                }
            }
            MirStmt::Return { value: None, .. } | MirStmt::Const(_) => {}
        }
    }
    false
}

fn local_is_read_in_expr(local_id: usize, expr: &MirExpr) -> bool {
    match &expr.kind {
        MirExprKind::Local(id) => id.0 == local_id,
        MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
            local_is_read_in_expr(local_id, operand)
        }
        MirExprKind::Binary { left, right, .. } => {
            local_is_read_in_expr(local_id, left) || local_is_read_in_expr(local_id, right)
        }
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            local_is_read_in_expr(local_id, condition)
                || local_is_mentioned_in_block(local_id, then_branch)
                || else_branch
                    .as_deref()
                    .is_some_and(|e| local_is_read_in_expr(local_id, e))
        }
        MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
            local_is_mentioned_in_block(local_id, b)
        }
        MirExprKind::StructLit { fields, .. } => fields
            .iter()
            .any(|f| local_is_read_in_expr(local_id, &f.value)),
        MirExprKind::Field { base, .. } => local_is_read_in_expr(local_id, base),
        MirExprKind::ListLit(es) | MirExprKind::TupleLit(es) => {
            es.iter().any(|e| local_is_read_in_expr(local_id, e))
        }
        MirExprKind::MapLit(entries) => entries.iter().any(|e| {
            local_is_read_in_expr(local_id, &e.key) || local_is_read_in_expr(local_id, &e.value)
        }),
        MirExprKind::Index { base, index } => {
            local_is_read_in_expr(local_id, base) || local_is_read_in_expr(local_id, index)
        }
        MirExprKind::Match { scrutinee, arms } => {
            local_is_read_in_expr(local_id, scrutinee)
                || arms.iter().any(|a| {
                    a.guard
                        .as_ref()
                        .is_some_and(|g| local_is_read_in_expr(local_id, g))
                        || local_is_read_in_expr(local_id, &a.body)
                })
        }
        MirExprKind::StringInterp(parts) => parts.iter().any(|p| match p {
            MirStringPart::Expr { expr: e, .. } => local_is_read_in_expr(local_id, e),
            MirStringPart::Literal(_) => false,
        }),
        MirExprKind::Lambda { body, .. } => local_is_read_in_expr(local_id, body),
        MirExprKind::Call { callee, args } => {
            let callee_reads = match callee {
                MirCallee::Method { receiver, .. } => local_is_read_in_expr(local_id, receiver),
                MirCallee::Dynamic(inner) => local_is_read_in_expr(local_id, inner),
                _ => false,
            };
            callee_reads
                || args
                    .iter()
                    .any(|a| local_is_read_in_expr(local_id, &a.expr))
        }
        _ => false,
    }
}

/// Extracts verified bounds facts from a function's `requires` contracts and monotone non-negative
/// local definitions so Cranelift can eliminate redundant bounds checks & merge blocks.
#[allow(clippy::type_complexity)]
fn extract_contract_bce_facts(
    mir_fn: &MirFn,
    cached_lists: &HashMap<usize, (Value, Value)>,
) -> (
    HashSet<usize>,
    HashMap<usize, HashSet<usize>>,
    HashMap<usize, HashSet<usize>>,
    HashSet<(usize, usize)>,
) {
    let mut non_neg: HashSet<usize> = HashSet::new();
    let mut list_le_len: HashMap<usize, HashSet<usize>> = HashMap::new();
    let mut list_lt_len: HashMap<usize, HashSet<usize>> = HashMap::new();
    let mut entry_in_bounds: HashSet<(usize, usize)> = HashSet::new();

    if cached_lists.is_empty() {
        return (non_neg, list_le_len, list_lt_len, entry_in_bounds);
    }

    let mutated = collect_assigned_locals_in_block(&mir_fn.body);

    // 1. Harvest facts from runtime-checked `requires` preconditions.
    let mut param_le_pairs: Vec<(usize, usize)> = Vec::new();
    for clause in &mir_fn.contracts {
        if clause.kind != ContractKind::Requires {
            continue;
        }
        if let HirExprKind::Binary { op, left, right } = &clause.condition.kind {
            match (&left.kind, *op, &right.kind) {
                (HirExprKind::Local(id), BinaryOp::Ge | BinaryOp::Gt, HirExprKind::IntLit(s))
                    if parse_int_literal(s).is_ok_and(|v| v >= 0) =>
                {
                    if !mutated.contains(&id.0) {
                        non_neg.insert(id.0);
                    }
                }
                (
                    HirExprKind::Local(bound_id),
                    BinaryOp::Le | BinaryOp::Eq,
                    HirExprKind::Field { base, field, .. },
                ) if field == "len" => {
                    if let HirExprKind::Local(list_id) = base.kind
                        && cached_lists.contains_key(&list_id.0)
                        && !mutated.contains(&bound_id.0)
                    {
                        list_le_len.entry(list_id.0).or_default().insert(bound_id.0);
                    }
                }
                (
                    HirExprKind::Local(bound_id),
                    BinaryOp::Lt,
                    HirExprKind::Field { base, field, .. },
                ) if field == "len" => {
                    if let HirExprKind::Local(list_id) = base.kind
                        && cached_lists.contains_key(&list_id.0)
                        && !mutated.contains(&bound_id.0)
                    {
                        list_lt_len.entry(list_id.0).or_default().insert(bound_id.0);
                        list_le_len.entry(list_id.0).or_default().insert(bound_id.0);
                    }
                }
                (HirExprKind::Local(a), BinaryOp::Le, HirExprKind::Local(b)) => {
                    param_le_pairs.push((a.0, b.0));
                }
                _ => {}
            }
        }
    }

    // Propagate `non_neg` across `requires a <= b` when `a >= 0` and `b` is immutable.
    for &(a, b) in &param_le_pairs {
        if non_neg.contains(&a) && !mutated.contains(&b) {
            non_neg.insert(b);
        }
    }

    // 2. Greatest-fixpoint `non_neg` inference over non-parameter integer locals.
    //    Handles mutually-dependent cycles like `root = start | swap_idx`,
    //    `left = root * 2 + 1`, `right = left + 1`, `swap_idx = root | left | right`!
    let mut writes: HashMap<usize, Vec<(AssignOp, &MirExpr)>> = HashMap::new();
    collect_local_writes_in_block(&mir_fn.body, &mut writes);
    let param_count = mir_fn.sig.params.len();
    let mut candidate_non_neg: Vec<usize> = Vec::new();
    for (idx, info) in mir_fn.locals.iter().enumerate() {
        if idx >= param_count
            && matches!(
                info.ty,
                Ty::I64 | Ty::I32 | Ty::I16 | Ty::I8 | Ty::U64 | Ty::U32 | Ty::U16 | Ty::U8
            )
            && writes.get(&idx).is_some_and(|w| !w.is_empty())
        {
            non_neg.insert(idx);
            candidate_non_neg.push(idx);
        }
    }
    loop {
        let mut removed = false;
        for &lid in &candidate_non_neg {
            if !non_neg.contains(&lid) {
                continue;
            }
            let wlist = &writes[&lid];
            let all_non_neg = wlist.iter().all(|(op, expr)| match op {
                AssignOp::Assign | AssignOp::AddAssign => expr_is_non_neg(expr, &non_neg, lid),
                _ => false,
            });
            if !all_non_neg {
                non_neg.remove(&lid);
                removed = true;
            }
        }
        if !removed {
            break;
        }
    }

    // 3. Seed `entry_in_bounds` from `requires start >= 0`, `requires start <= end`, `requires end < xs.len`.
    for (&list_id, lt_vars) in &list_lt_len {
        for &v in lt_vars {
            if non_neg.contains(&v) {
                entry_in_bounds.insert((list_id, v));
            }
        }
        for &(a, b) in &param_le_pairs {
            if non_neg.contains(&a) && lt_vars.contains(&b) {
                entry_in_bounds.insert((list_id, a));
            }
        }
    }

    (non_neg, list_le_len, list_lt_len, entry_in_bounds)
}

fn expr_is_non_neg(expr: &MirExpr, non_neg: &HashSet<usize>, self_id: usize) -> bool {
    match &expr.kind {
        MirExprKind::IntLit(s) => parse_int_literal(s).is_ok_and(|v| v >= 0),
        MirExprKind::Local(id) => id.0 == self_id || non_neg.contains(&id.0),
        MirExprKind::Binary {
            op: BinaryOp::Add | BinaryOp::Mul,
            left,
            right,
        } => expr_is_non_neg(left, non_neg, self_id) && expr_is_non_neg(right, non_neg, self_id),
        _ => false,
    }
}

fn collect_assigned_locals_in_block(block: &MirBlock) -> HashSet<usize> {
    let mut out = HashSet::new();
    fn visit_block(block: &MirBlock, out: &mut HashSet<usize>) {
        for stmt in &block.stmts {
            match stmt {
                MirStmt::Assign { target, value, .. } => {
                    if let MirExprKind::Local(id) = target.kind {
                        out.insert(id.0);
                    }
                    visit_expr(value, out);
                }
                MirStmt::Let { value, .. } => visit_expr(value, out),
                MirStmt::While { body, .. } | MirStmt::For { body, .. } => visit_block(body, out),
                MirStmt::Expr(e) => visit_expr(e, out),
                _ => {}
            }
        }
        if let Some(t) = &block.tail_expr {
            visit_expr(t, out);
        }
    }
    fn visit_expr(expr: &MirExpr, out: &mut HashSet<usize>) {
        match &expr.kind {
            MirExprKind::If {
                then_branch,
                else_branch,
                ..
            } => {
                visit_block(then_branch, out);
                if let Some(e) = else_branch {
                    visit_expr(e, out);
                }
            }
            MirExprKind::Block(b) => visit_block(b, out),
            _ => {}
        }
    }
    visit_block(block, &mut out);
    out
}

fn collect_local_writes_in_block<'a>(
    block: &'a MirBlock,
    out: &mut HashMap<usize, Vec<(AssignOp, &'a MirExpr)>>,
) {
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let {
                local_id, value, ..
            } => {
                out.entry(local_id.0)
                    .or_default()
                    .push((AssignOp::Assign, value));
                collect_local_writes_in_expr(value, out);
            }
            MirStmt::Assign {
                target, op, value, ..
            } => {
                if let MirExprKind::Local(id) = target.kind {
                    out.entry(id.0).or_default().push((*op, value));
                }
                collect_local_writes_in_expr(value, out);
            }
            MirStmt::While { body, .. } | MirStmt::For { body, .. } => {
                collect_local_writes_in_block(body, out);
            }
            MirStmt::Expr(e) => collect_local_writes_in_expr(e, out),
            _ => {}
        }
    }
    if let Some(t) = &block.tail_expr {
        collect_local_writes_in_expr(t, out);
    }
}

fn collect_local_writes_in_expr<'a>(
    expr: &'a MirExpr,
    out: &mut HashMap<usize, Vec<(AssignOp, &'a MirExpr)>>,
) {
    match &expr.kind {
        MirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            collect_local_writes_in_block(then_branch, out);
            if let Some(e) = else_branch {
                collect_local_writes_in_expr(e, out);
            }
        }
        MirExprKind::Block(b) => collect_local_writes_in_block(b, out),
        _ => {}
    }
}

/// Verifies whether every reassignment to `var_id` inside `body` assigns a local that is
/// itself proven `0 <= x <= end < list.len` (e.g. `root = swap_idx` in Heapsort `sift_down`!).
fn loop_writes_stay_in_bounds(
    list_id: usize,
    var_id: usize,
    body: &MirBlock,
    non_neg: &HashSet<usize>,
    list_lt_len: &HashMap<usize, HashSet<usize>>,
) -> bool {
    let Some(lt_vars) = list_lt_len.get(&list_id) else {
        return false;
    };
    let mut writes: HashMap<usize, Vec<(AssignOp, &MirExpr)>> = HashMap::new();
    collect_local_writes_in_block(body, &mut writes);
    let Some(var_writes) = writes.get(&var_id) else {
        return true;
    };
    // Check if every write to `var_id` is `var = src` where every write to `src` inside `body`
    // is either `var_id` itself OR guarded by `src <= end` (i.e. inside an `if src <= end` or
    // `else` of `if src > end`).
    var_writes.iter().all(|(op, expr)| {
        if *op != AssignOp::Assign {
            return false;
        }
        let MirExprKind::Local(src_id) = expr.kind else {
            return false;
        };
        let mut bounded_here = HashSet::new();
        bounded_here.insert(var_id);
        verify_local_writes_bounded_in_block(src_id.0, body, &bounded_here, non_neg, lt_vars)
    })
}

fn verify_local_writes_bounded_in_block(
    target_id: usize,
    block: &MirBlock,
    bounded: &HashSet<usize>,
    non_neg: &HashSet<usize>,
    lt_vars: &HashSet<usize>,
) -> bool {
    let mut cur = bounded.clone();
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let {
                local_id, value, ..
            } => {
                let ok_src = matches!(value.kind, MirExprKind::Local(s) if cur.contains(&s.0));
                if local_id.0 == target_id && !ok_src {
                    return false;
                }
                if ok_src {
                    cur.insert(local_id.0);
                } else {
                    cur.remove(&local_id.0);
                }
            }
            MirStmt::Assign {
                target, op, value, ..
            } => {
                if let MirExprKind::Local(id) = target.kind {
                    let ok_src = *op == AssignOp::Assign
                        && matches!(value.kind, MirExprKind::Local(s) if cur.contains(&s.0));
                    if id.0 == target_id && !ok_src {
                        return false;
                    }
                    if ok_src {
                        cur.insert(id.0);
                    } else {
                        cur.remove(&id.0);
                    }
                }
            }
            MirStmt::Expr(e)
                if !verify_local_writes_bounded_in_expr(target_id, e, &cur, non_neg, lt_vars) =>
            {
                return false;
            }
            MirStmt::While { body, .. } | MirStmt::For { body, .. }
                if !verify_local_writes_bounded_in_block(
                    target_id, body, &cur, non_neg, lt_vars,
                ) =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
}

fn verify_local_writes_bounded_in_expr(
    target_id: usize,
    expr: &MirExpr,
    bounded: &HashSet<usize>,
    non_neg: &HashSet<usize>,
    lt_vars: &HashSet<usize>,
) -> bool {
    match &expr.kind {
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            let mut then_b = bounded.clone();
            let mut else_b = bounded.clone();
            if let MirExprKind::Binary { op, left, right } = &condition.kind
                && let (MirExprKind::Local(idx), MirExprKind::Local(bound)) =
                    (&left.kind, &right.kind)
                && non_neg.contains(&idx.0)
                && lt_vars.contains(&bound.0)
            {
                if matches!(op, BinaryOp::Le | BinaryOp::Lt) {
                    then_b.insert(idx.0);
                } else if *op == BinaryOp::Gt {
                    else_b.insert(idx.0);
                }
            }
            verify_local_writes_bounded_in_block(target_id, then_branch, &then_b, non_neg, lt_vars)
                && else_branch.as_deref().is_none_or(|e| {
                    verify_local_writes_bounded_in_expr(target_id, e, &else_b, non_neg, lt_vars)
                })
        }
        MirExprKind::Block(b) => {
            verify_local_writes_bounded_in_block(target_id, b, bounded, non_neg, lt_vars)
        }
        _ => true,
    }
}

// Keep unused import check satisfied
const _: Option<HirContract> = None;

/// Finds non-parameter struct locals in `mir_fn` statically proven to have unique ownership
/// (`rc == 0`, `ThreadLocal`, unpinned) at every call site `x = fbip_fn(x, ...)`:
/// - initialized once via `StructLit` (freshly allocated with `rc == 0`)
/// - never address-taken, never aliased/escaped/copied/returned
/// - only mutated via `x = fbip_fn(x, ...)` for `fbip_fn in unique_fbip_fns`
/// - only otherwise read via scalar primitive field projections (e.g. `x.val`)
fn find_unique_owned_fbip_locals(
    mir_fn: &MirFn,
    addr_taken: &HashSet<usize>,
    unique_fbip_fns: &HashMap<usize, FuncId>,
) -> HashSet<usize> {
    let param_count = mir_fn.sig.params.len();
    let mut candidates: HashSet<usize> = HashSet::new();
    let mut disqualified: HashSet<usize> = HashSet::new();
    for (idx, info) in mir_fn.locals.iter().enumerate() {
        if idx >= param_count && !addr_taken.contains(&idx) && matches!(info.ty, Ty::Named { .. }) {
            candidates.insert(idx);
        }
    }
    if candidates.is_empty() {
        return HashSet::new();
    }

    let mut initialized_fresh: HashSet<usize> = HashSet::new();

    fn is_scalar_ty(ty: &Ty) -> bool {
        matches!(
            ty,
            Ty::I8
                | Ty::I16
                | Ty::I32
                | Ty::I64
                | Ty::U8
                | Ty::U16
                | Ty::U32
                | Ty::U64
                | Ty::F32
                | Ty::F64
                | Ty::Bool
                | Ty::Unit
        )
    }

    fn visit_block(
        block: &MirBlock,
        candidates: &HashSet<usize>,
        unique_fbip_fns: &HashMap<usize, FuncId>,
        initialized_fresh: &mut HashSet<usize>,
        disqualified: &mut HashSet<usize>,
    ) {
        for stmt in &block.stmts {
            match stmt {
                MirStmt::Let {
                    local_id, value, ..
                } => {
                    if candidates.contains(&local_id.0) {
                        if matches!(value.kind, MirExprKind::StructLit { .. }) {
                            initialized_fresh.insert(local_id.0);
                        } else {
                            disqualified.insert(local_id.0);
                        }
                    }
                    visit_expr(
                        value,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
                MirStmt::Assign {
                    target, op, value, ..
                } => {
                    if *op == AssignOp::Assign
                        && let MirExprKind::Local(dst) = target.kind
                        && candidates.contains(&dst.0)
                        && let MirExprKind::Call {
                            callee: MirCallee::Function(FnId(fid)),
                            args,
                        } = &value.kind
                        && unique_fbip_fns.contains_key(fid)
                        && let Some(first_arg) = args.first()
                        && !first_arg.pass_by_mut
                        && matches!(first_arg.expr.kind, MirExprKind::Local(a0) if a0 == dst)
                    {
                        for extra in &args[1..] {
                            visit_expr(
                                &extra.expr,
                                candidates,
                                unique_fbip_fns,
                                initialized_fresh,
                                disqualified,
                            );
                        }
                        continue;
                    }
                    visit_expr(
                        target,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                    visit_expr(
                        value,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
                MirStmt::While {
                    condition, body, ..
                } => {
                    visit_expr(
                        condition,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                    visit_block(
                        body,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
                MirStmt::For { iterable, body, .. } => {
                    visit_expr(
                        iterable,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                    visit_block(
                        body,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
                MirStmt::Return { value: Some(v), .. } | MirStmt::Expr(v) => {
                    visit_expr(
                        v,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
                MirStmt::Assert {
                    condition, message, ..
                } => {
                    visit_expr(
                        condition,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                    if let Some(m) = message {
                        visit_expr(
                            m,
                            candidates,
                            unique_fbip_fns,
                            initialized_fresh,
                            disqualified,
                        );
                    }
                }
                MirStmt::Defer { body, .. } => {
                    visit_expr(
                        body,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
                MirStmt::Return { value: None, .. } | MirStmt::Const(_) => {}
            }
        }
        if let Some(tail) = &block.tail_expr {
            visit_expr(
                tail,
                candidates,
                unique_fbip_fns,
                initialized_fresh,
                disqualified,
            );
        }
    }

    fn visit_expr(
        expr: &MirExpr,
        candidates: &HashSet<usize>,
        unique_fbip_fns: &HashMap<usize, FuncId>,
        initialized_fresh: &mut HashSet<usize>,
        disqualified: &mut HashSet<usize>,
    ) {
        match &expr.kind {
            MirExprKind::Local(id) => {
                if candidates.contains(&id.0) {
                    disqualified.insert(id.0);
                }
            }
            MirExprKind::Field { base, .. } => {
                if matches!(base.kind, MirExprKind::Local(id) if candidates.contains(&id.0))
                    && is_scalar_ty(&expr.ty)
                {
                    return;
                }
                visit_expr(
                    base,
                    candidates,
                    unique_fbip_fns,
                    initialized_fresh,
                    disqualified,
                );
            }
            MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
                visit_expr(
                    operand,
                    candidates,
                    unique_fbip_fns,
                    initialized_fresh,
                    disqualified,
                );
            }
            MirExprKind::Binary { left, right, .. } => {
                visit_expr(
                    left,
                    candidates,
                    unique_fbip_fns,
                    initialized_fresh,
                    disqualified,
                );
                visit_expr(
                    right,
                    candidates,
                    unique_fbip_fns,
                    initialized_fresh,
                    disqualified,
                );
            }
            MirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                visit_expr(
                    condition,
                    candidates,
                    unique_fbip_fns,
                    initialized_fresh,
                    disqualified,
                );
                visit_block(
                    then_branch,
                    candidates,
                    unique_fbip_fns,
                    initialized_fresh,
                    disqualified,
                );
                if let Some(eb) = else_branch {
                    visit_expr(
                        eb,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
            }
            MirExprKind::Block(b) | MirExprKind::AsyncBlock(b) => {
                visit_block(
                    b,
                    candidates,
                    unique_fbip_fns,
                    initialized_fresh,
                    disqualified,
                );
            }
            MirExprKind::StructLit { fields, .. } => {
                for f in fields {
                    visit_expr(
                        &f.value,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
            }
            MirExprKind::ListLit(es) | MirExprKind::TupleLit(es) => {
                for e in es {
                    visit_expr(
                        e,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
            }
            MirExprKind::MapLit(entries) => {
                for e in entries {
                    visit_expr(
                        &e.key,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                    visit_expr(
                        &e.value,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
            }
            MirExprKind::Index { base, index } => {
                visit_expr(
                    base,
                    candidates,
                    unique_fbip_fns,
                    initialized_fresh,
                    disqualified,
                );
                visit_expr(
                    index,
                    candidates,
                    unique_fbip_fns,
                    initialized_fresh,
                    disqualified,
                );
            }
            MirExprKind::Match { scrutinee, arms } => {
                visit_expr(
                    scrutinee,
                    candidates,
                    unique_fbip_fns,
                    initialized_fresh,
                    disqualified,
                );
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        visit_expr(
                            g,
                            candidates,
                            unique_fbip_fns,
                            initialized_fresh,
                            disqualified,
                        );
                    }
                    visit_expr(
                        &arm.body,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
            }
            MirExprKind::StringInterp(parts) => {
                for p in parts {
                    if let MirStringPart::Expr { expr: e, .. } = p {
                        visit_expr(
                            e,
                            candidates,
                            unique_fbip_fns,
                            initialized_fresh,
                            disqualified,
                        );
                    }
                }
            }
            MirExprKind::Lambda { body, .. } => {
                visit_expr(
                    body,
                    candidates,
                    unique_fbip_fns,
                    initialized_fresh,
                    disqualified,
                );
            }
            MirExprKind::Call { callee, args } => {
                match callee {
                    MirCallee::Method { receiver, .. } => {
                        visit_expr(
                            receiver,
                            candidates,
                            unique_fbip_fns,
                            initialized_fresh,
                            disqualified,
                        );
                    }
                    MirCallee::Dynamic(inner) => {
                        visit_expr(
                            inner,
                            candidates,
                            unique_fbip_fns,
                            initialized_fresh,
                            disqualified,
                        );
                    }
                    _ => {}
                }
                for a in args {
                    visit_expr(
                        &a.expr,
                        candidates,
                        unique_fbip_fns,
                        initialized_fresh,
                        disqualified,
                    );
                }
            }
            _ => {}
        }
    }

    visit_block(
        &mir_fn.body,
        &candidates,
        unique_fbip_fns,
        &mut initialized_fresh,
        &mut disqualified,
    );
    initialized_fresh
        .difference(&disqualified)
        .copied()
        .collect()
}

fn expr_uses_local(expr: &MirExpr, id: LocalId) -> bool {
    match &expr.kind {
        MirExprKind::Local(lid) => *lid == id,
        MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
            expr_uses_local(operand, id)
        }
        MirExprKind::Binary { left, right, .. } => {
            expr_uses_local(left, id) || expr_uses_local(right, id)
        }
        MirExprKind::Call { args, .. } => args.iter().any(|a| expr_uses_local(&a.expr, id)),
        MirExprKind::Field { base, .. } => expr_uses_local(base, id),
        MirExprKind::Index { base, index } => {
            expr_uses_local(base, id) || expr_uses_local(index, id)
        }
        MirExprKind::Block(blk) => blk
            .tail_expr
            .as_ref()
            .is_some_and(|t| expr_uses_local(t, id)),
        _ => false,
    }
}

fn unwrap_tail_expr(expr: &MirExpr) -> &MirExpr {
    match &expr.kind {
        MirExprKind::Block(blk) if blk.stmts.is_empty() => blk
            .tail_expr
            .as_deref()
            .map(unwrap_tail_expr)
            .unwrap_or(expr),
        _ => expr,
    }
}

/// Matches `alpha * x + y` (or any commutative arrangement) returning `(alpha_expr, swapped)`.
fn match_scale_add_expr<'a>(
    body: &'a MirExpr,
    x_id: LocalId,
    y_id: LocalId,
) -> Option<(&'a MirExpr, bool)> {
    let body = unwrap_tail_expr(body);
    let MirExprKind::Binary {
        op: BinaryOp::Add,
        left,
        right,
    } = &body.kind
    else {
        return None;
    };
    let check_mul_and_other =
        |mul_side: &'a MirExpr, add_side: &'a MirExpr| -> Option<(&'a MirExpr, bool)> {
            let MirExprKind::Local(add_lid) = add_side.kind else {
                return None;
            };
            let MirExprKind::Binary {
                op: BinaryOp::Mul,
                left: ml,
                right: mr,
            } = &mul_side.kind
            else {
                return None;
            };
            let (target_mul_id, swapped) = if add_lid == y_id {
                (x_id, false)
            } else if add_lid == x_id {
                (y_id, true)
            } else {
                return None;
            };
            if matches!(mr.kind, MirExprKind::Local(lid) if lid == target_mul_id)
                && !expr_uses_local(ml, x_id)
                && !expr_uses_local(ml, y_id)
            {
                return Some((ml, swapped));
            }
            if matches!(ml.kind, MirExprKind::Local(lid) if lid == target_mul_id)
                && !expr_uses_local(mr, x_id)
                && !expr_uses_local(mr, y_id)
            {
                return Some((mr, swapped));
            }
            None
        };
    check_mul_and_other(left, right).or_else(|| check_mul_and_other(right, left))
}

/// Matches `x <op> y` returning `0:add, 1:sub, 2:mul, 3:div`.
fn match_zip_binop_expr(body: &MirExpr, x_id: LocalId, y_id: LocalId) -> Option<i64> {
    let body = unwrap_tail_expr(body);
    let MirExprKind::Binary { op, left, right } = &body.kind else {
        return None;
    };
    let (MirExprKind::Local(l), MirExprKind::Local(r)) = (&left.kind, &right.kind) else {
        return None;
    };
    if *l == x_id && *r == y_id {
        match op {
            BinaryOp::Add => Some(0),
            BinaryOp::Sub => Some(1),
            BinaryOp::Mul => Some(2),
            BinaryOp::Div => Some(3),
            _ => None,
        }
    } else if *l == y_id && *r == x_id {
        match op {
            BinaryOp::Add => Some(0),
            BinaryOp::Mul => Some(2),
            _ => None,
        }
    } else {
        None
    }
}

/// Matches `alpha * x + beta`, `alpha * x`, or `x + beta`.
fn match_map_affine_expr(
    body: &MirExpr,
    x_id: LocalId,
) -> Option<(Option<&MirExpr>, Option<&MirExpr>)> {
    let body = unwrap_tail_expr(body);
    match &body.kind {
        MirExprKind::Binary {
            op: BinaryOp::Mul,
            left,
            right,
        } => {
            if matches!(right.kind, MirExprKind::Local(lid) if lid == x_id)
                && !expr_uses_local(left, x_id)
            {
                Some((Some(left), None))
            } else if matches!(left.kind, MirExprKind::Local(lid) if lid == x_id)
                && !expr_uses_local(right, x_id)
            {
                Some((Some(right), None))
            } else {
                None
            }
        }
        MirExprKind::Binary {
            op: BinaryOp::Add,
            left,
            right,
        } => {
            if matches!(left.kind, MirExprKind::Local(lid) if lid == x_id)
                && !expr_uses_local(right, x_id)
            {
                return Some((None, Some(right)));
            }
            if matches!(right.kind, MirExprKind::Local(lid) if lid == x_id)
                && !expr_uses_local(left, x_id)
            {
                return Some((None, Some(left)));
            }
            if let Some((alpha, None)) = match_map_affine_expr(left, x_id)
                && !expr_uses_local(right, x_id)
            {
                return Some((alpha, Some(right)));
            }
            if let Some((alpha, None)) = match_map_affine_expr(right, x_id)
                && !expr_uses_local(left, x_id)
            {
                return Some((alpha, Some(left)));
            }
            None
        }
        _ => None,
    }
}

/// Matches `acc + x` or `x + acc`.
fn match_reduce_add_expr(body: &MirExpr, acc_id: LocalId, x_id: LocalId) -> bool {
    let body = unwrap_tail_expr(body);
    matches!(
        &body.kind,
        MirExprKind::Binary {
            op: BinaryOp::Add,
            left,
            right,
        } if matches!(
            (&left.kind, &right.kind),
            (MirExprKind::Local(l), MirExprKind::Local(r))
                if (*l == acc_id && *r == x_id) || (*l == x_id && *r == acc_id)
        )
    )
}

#[cfg(test)]
mod strict_gate_tests {
    use super::strict_alloc_gate;

    #[test]
    fn native_tests_are_strict_by_default() {
        assert!(strict_alloc_gate(None, false, true));
        assert!(!strict_alloc_gate(None, false, false));
        assert!(!strict_alloc_gate(None, true, true));
    }

    #[test]
    fn the_environment_overrides_the_default() {
        assert!(strict_alloc_gate(Some("1"), false, false));
        assert!(!strict_alloc_gate(Some("0"), false, true));
        assert!(!strict_alloc_gate(Some("1"), true, false));
    }
}
