//! Week 44 — cross-vendor path: `gpu` → `spirv` (Vulkan / WebGPU) plus Metal Shading Language.
//!
//! Each outlined [`GpuKernel`] becomes a self-contained SPIR-V 1.3 module (Vulkan 1.1 compute):
//!
//! - entry point `GLCompute` named after the kernel, `LocalSize 256 1 1`;
//! - descriptor set 0: binding `i` = input buffer `i` (`NonWritable`), the last binding = output,
//!   each a `Block` struct wrapping a runtime array in the `StorageBuffer` storage class;
//! - push constants: `{ u32 n; captures... }` (scalar alignment, see [`push_constant_layout`]);
//! - `gid = gl_GlobalInvocationID.x`, guarded by `gid < n`;
//! - float results carry `NoContraction`, so drivers never fuse `a * b + c` into an FMA and the
//!   results stay bit-identical to the CPU path.
//!
//! [`emit_msl`] writes the same kernels as Metal Shading Language (Metal has no `double`, so
//! `f64` kernels are reported as skipped for Metal).

use std::collections::HashMap;
use std::fmt::Write as _;

use serde::Serialize;

use crate::dialect::{ArithFloatBinOp, ArithIntBinOp, CmpFPred, CmpIPred, MlirOp, MlirValue};
use crate::gpu_nvptx::parse_float_literal;
use crate::gpu_outline::{GPU_BLOCK_SIZE, GpuKernel, GpuModule, GpuScalar};

pub const SPIRV_MAGIC: u32 = 0x0723_0203;
/// SPIR-V 1.3 (Vulkan 1.1): `StorageBuffer` storage class is core.
pub const SPIRV_VERSION: u32 = 0x0001_0300;

// Opcodes.
const OP_NAME: u16 = 5;
const OP_MEMORY_MODEL: u16 = 14;
const OP_ENTRY_POINT: u16 = 15;
const OP_EXECUTION_MODE: u16 = 16;
const OP_CAPABILITY: u16 = 17;
const OP_TYPE_VOID: u16 = 19;
const OP_TYPE_BOOL: u16 = 20;
const OP_TYPE_INT: u16 = 21;
const OP_TYPE_FLOAT: u16 = 22;
const OP_TYPE_VECTOR: u16 = 23;
const OP_TYPE_RUNTIME_ARRAY: u16 = 29;
const OP_TYPE_STRUCT: u16 = 30;
const OP_TYPE_POINTER: u16 = 32;
const OP_TYPE_FUNCTION: u16 = 33;
const OP_CONSTANT: u16 = 43;
const OP_FUNCTION: u16 = 54;
const OP_FUNCTION_END: u16 = 56;
const OP_VARIABLE: u16 = 59;
const OP_LOAD: u16 = 61;
const OP_STORE: u16 = 62;
const OP_ACCESS_CHAIN: u16 = 65;
const OP_DECORATE: u16 = 71;
const OP_MEMBER_DECORATE: u16 = 72;
const OP_COMPOSITE_EXTRACT: u16 = 81;
const OP_CONVERT_S_TO_F: u16 = 111;
const OP_S_CONVERT: u16 = 114;
const OP_F_CONVERT: u16 = 115;
const OP_IADD: u16 = 128;
const OP_FADD: u16 = 129;
const OP_ISUB: u16 = 130;
const OP_FSUB: u16 = 131;
const OP_IMUL: u16 = 132;
const OP_FMUL: u16 = 133;
const OP_SDIV: u16 = 135;
const OP_FDIV: u16 = 136;
const OP_SREM: u16 = 138;
const OP_SELECT: u16 = 169;
const OP_I_EQUAL: u16 = 170;
const OP_I_NOT_EQUAL: u16 = 171;
const OP_S_GREATER_THAN: u16 = 173;
const OP_S_GREATER_THAN_EQUAL: u16 = 175;
const OP_ULESS_THAN: u16 = 176;
const OP_S_LESS_THAN: u16 = 177;
const OP_S_LESS_THAN_EQUAL: u16 = 179;
const OP_F_ORD_EQUAL: u16 = 180;
const OP_F_ORD_NOT_EQUAL: u16 = 182;
const OP_F_UNORD_NOT_EQUAL: u16 = 183;
const OP_F_ORD_LESS_THAN: u16 = 184;
const OP_F_ORD_GREATER_THAN: u16 = 186;
const OP_F_ORD_LESS_THAN_EQUAL: u16 = 188;
const OP_F_ORD_GREATER_THAN_EQUAL: u16 = 190;
const OP_BITWISE_OR: u16 = 197;
const OP_BITWISE_XOR: u16 = 198;
const OP_BITWISE_AND: u16 = 199;
const OP_SELECTION_MERGE: u16 = 247;
const OP_LABEL: u16 = 248;
const OP_BRANCH: u16 = 249;
const OP_BRANCH_CONDITIONAL: u16 = 250;
const OP_RETURN: u16 = 253;

// Enumerants.
const CAP_SHADER: u32 = 1;
const CAP_FLOAT64: u32 = 10;
const CAP_INT64: u32 = 11;
const ADDRESSING_LOGICAL: u32 = 0;
const MEMORY_GLSL450: u32 = 1;
const EXEC_GLCOMPUTE: u32 = 5;
const MODE_LOCAL_SIZE: u32 = 17;
const SC_INPUT: u32 = 1;
const SC_PUSH_CONSTANT: u32 = 9;
const SC_STORAGE_BUFFER: u32 = 12;
const DEC_BLOCK: u32 = 2;
const DEC_ARRAY_STRIDE: u32 = 6;
const DEC_BUILTIN: u32 = 11;
const DEC_NON_WRITABLE: u32 = 24;
const DEC_BINDING: u32 = 33;
const DEC_DESCRIPTOR_SET: u32 = 34;
const DEC_OFFSET: u32 = 35;
const DEC_NO_CONTRACTION: u32 = 42;
const BUILTIN_GLOBAL_INVOCATION_ID: u32 = 28;

/// One kernel compiled to a SPIR-V module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SpirvKernelBinary {
    pub kernel: String,
    /// SPIR-V words (little-endian when written with [`SpirvKernelBinary::to_bytes`]).
    pub words: Vec<u32>,
    /// Push-constant block size in bytes (`n` + captures).
    pub push_constant_size: u32,
    /// Number of storage-buffer bindings in descriptor set 0 (inputs + output).
    pub bindings: u32,
}

impl SpirvKernelBinary {
    pub fn to_bytes(&self) -> Vec<u8> {
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
}

/// Byte offsets of the push-constant members (`n` first, then captures) and the block size.
/// Every member is aligned to its own size (std430 scalar layout).
pub fn push_constant_layout(kernel: &GpuKernel) -> (Vec<u32>, u32) {
    let mut offsets = vec![0u32];
    let mut cursor = 4u32;
    for (_, t) in &kernel.captures {
        let size = t.size_bytes();
        cursor = cursor.div_ceil(size) * size;
        offsets.push(cursor);
        cursor += size;
    }
    (offsets, cursor.div_ceil(8) * 8)
}

#[derive(Default)]
struct Builder {
    bound: u32,
    capabilities: Vec<u32>,
    entry: Vec<u32>,
    debug: Vec<u32>,
    annotations: Vec<u32>,
    globals: Vec<u32>,
    function: Vec<u32>,
    type_ids: HashMap<String, u32>,
}

fn push_inst(section: &mut Vec<u32>, opcode: u16, operands: &[u32]) {
    let count = u32::try_from(operands.len() + 1).expect("instruction too long");
    section.push((count << 16) | u32::from(opcode));
    section.extend_from_slice(operands);
}

fn string_words(s: &str) -> Vec<u32> {
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
    bytes
        .chunks(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

impl Builder {
    fn id(&mut self) -> u32 {
        self.bound += 1;
        self.bound
    }

    /// Returns the id for a deduplicated type / constant keyed by `key`, emitting it once.
    fn interned(
        &mut self,
        key: String,
        opcode: u16,
        operands: impl FnOnce(u32) -> Vec<u32>,
    ) -> u32 {
        if let Some(&id) = self.type_ids.get(&key) {
            return id;
        }
        let id = self.id();
        let ops = operands(id);
        push_inst(&mut self.globals, opcode, &ops);
        self.type_ids.insert(key, id);
        id
    }

    fn void(&mut self) -> u32 {
        self.interned("void".into(), OP_TYPE_VOID, |id| vec![id])
    }

    fn bool_ty(&mut self) -> u32 {
        self.interned("bool".into(), OP_TYPE_BOOL, |id| vec![id])
    }

    fn u32_ty(&mut self) -> u32 {
        self.interned("u32".into(), OP_TYPE_INT, |id| vec![id, 32, 0])
    }

    fn scalar(&mut self, t: GpuScalar) -> u32 {
        match t {
            GpuScalar::I32 => self.interned("i32".into(), OP_TYPE_INT, |id| vec![id, 32, 1]),
            GpuScalar::I64 => self.interned("i64".into(), OP_TYPE_INT, |id| vec![id, 64, 1]),
            GpuScalar::F32 => self.interned("f32".into(), OP_TYPE_FLOAT, |id| vec![id, 32]),
            GpuScalar::F64 => self.interned("f64".into(), OP_TYPE_FLOAT, |id| vec![id, 64]),
        }
    }

    fn pointer(&mut self, storage: u32, pointee: u32) -> u32 {
        self.interned(format!("ptr{storage}_{pointee}"), OP_TYPE_POINTER, |id| {
            vec![id, storage, pointee]
        })
    }

    fn const_u32(&mut self, v: u32) -> u32 {
        let ty = self.u32_ty();
        self.interned(format!("cu32_{v}"), OP_CONSTANT, |id| vec![ty, id, v])
    }

    fn const_scalar(&mut self, t: GpuScalar, words: Vec<u32>) -> u32 {
        let ty = self.scalar(t);
        let key = format!("c{t:?}_{words:?}");
        self.interned(key, OP_CONSTANT, |id| {
            let mut ops = vec![ty, id];
            ops.extend(words);
            ops
        })
    }

    fn name(&mut self, id: u32, name: &str) {
        let mut ops = vec![id];
        ops.extend(string_words(name));
        push_inst(&mut self.debug, OP_NAME, &ops);
    }

    fn decorate(&mut self, id: u32, decoration: u32, extra: &[u32]) {
        let mut ops = vec![id, decoration];
        ops.extend_from_slice(extra);
        push_inst(&mut self.annotations, OP_DECORATE, &ops);
    }

    fn member_decorate(&mut self, id: u32, member: u32, decoration: u32, extra: &[u32]) {
        let mut ops = vec![id, member, decoration];
        ops.extend_from_slice(extra);
        push_inst(&mut self.annotations, OP_MEMBER_DECORATE, &ops);
    }

    fn finish(self) -> Vec<u32> {
        let mut words = vec![SPIRV_MAGIC, SPIRV_VERSION, 0, self.bound + 1, 0];
        for cap in &self.capabilities {
            push_inst(&mut words, OP_CAPABILITY, &[*cap]);
        }
        push_inst(
            &mut words,
            OP_MEMORY_MODEL,
            &[ADDRESSING_LOGICAL, MEMORY_GLSL450],
        );
        words.extend(self.entry);
        words.extend(self.debug);
        words.extend(self.annotations);
        words.extend(self.globals);
        words.extend(self.function);
        words
    }
}

fn kernel_scalars(k: &GpuKernel) -> Vec<GpuScalar> {
    let mut all: Vec<GpuScalar> = k.inputs.iter().map(|(_, t)| *t).collect();
    all.push(k.output);
    all.extend(k.captures.iter().map(|(_, t)| *t));
    for op in &k.body_ops {
        if let MlirOp::ConstInt { ty, .. }
        | MlirOp::ConstFloat { ty, .. }
        | MlirOp::ArithIntBin { ty, .. }
        | MlirOp::ArithFloatBin { ty, .. }
        | MlirOp::CmpI { ty, .. }
        | MlirOp::CmpF { ty, .. }
        | MlirOp::AvocetGeneric {
            result: Some((_, ty)),
            ..
        } = op
            && let Some(s) = GpuScalar::from_mlir(ty)
        {
            all.push(s);
        }
    }
    all
}

/// Compiles every kernel of `module` to its own SPIR-V module.
pub fn emit_spirv(module: &GpuModule) -> Result<Vec<SpirvKernelBinary>, String> {
    module.kernels.iter().map(emit_spirv_kernel).collect()
}

/// Compiles one kernel to a SPIR-V 1.3 `GLCompute` module.
pub fn emit_spirv_kernel(k: &GpuKernel) -> Result<SpirvKernelBinary, String> {
    let mut b = Builder::default();
    let scalars = kernel_scalars(k);
    b.capabilities.push(CAP_SHADER);
    if scalars.contains(&GpuScalar::F64) {
        b.capabilities.push(CAP_FLOAT64);
    }
    if scalars.contains(&GpuScalar::I64) {
        b.capabilities.push(CAP_INT64);
    }

    let void = b.void();
    let fn_ty = b.interned("fn_void".into(), OP_TYPE_FUNCTION, |id| vec![id, void]);
    let bool_ty = b.bool_ty();
    let u32_ty = b.u32_ty();
    let v3u32 = b.interned("v3u32".into(), OP_TYPE_VECTOR, |id| vec![id, u32_ty, 3]);
    let ptr_in_v3 = b.pointer(SC_INPUT, v3u32);
    let c0 = b.const_u32(0);

    // gl_GlobalInvocationID.
    let gid_var = b.id();
    push_inst(&mut b.globals, OP_VARIABLE, &[ptr_in_v3, gid_var, SC_INPUT]);
    b.decorate(gid_var, DEC_BUILTIN, &[BUILTIN_GLOBAL_INVOCATION_ID]);
    b.name(gid_var, "gl_GlobalInvocationID");

    // Storage buffers: inputs, then output.
    let mut buffers: Vec<(u32, GpuScalar)> = Vec::new();
    let buf_specs: Vec<(String, GpuScalar, bool)> = k
        .inputs
        .iter()
        .enumerate()
        .map(|(i, (_, t))| (format!("in{i}"), *t, false))
        .chain(std::iter::once(("out".to_string(), k.output, true)))
        .collect();
    for (binding, (name, t, writable)) in buf_specs.iter().enumerate() {
        let elem = b.scalar(*t);
        let rta_key = format!("rta_{t:?}");
        let fresh_rta = !b.type_ids.contains_key(&rta_key);
        let rta = b.interned(rta_key, OP_TYPE_RUNTIME_ARRAY, |id| vec![id, elem]);
        if fresh_rta {
            b.decorate(rta, DEC_ARRAY_STRIDE, &[t.size_bytes()]);
        }
        let st = b.id();
        push_inst(&mut b.globals, OP_TYPE_STRUCT, &[st, rta]);
        b.decorate(st, DEC_BLOCK, &[]);
        b.member_decorate(st, 0, DEC_OFFSET, &[0]);
        if !writable {
            b.member_decorate(st, 0, DEC_NON_WRITABLE, &[]);
        }
        let ptr = b.pointer(SC_STORAGE_BUFFER, st);
        let var = b.id();
        push_inst(&mut b.globals, OP_VARIABLE, &[ptr, var, SC_STORAGE_BUFFER]);
        b.decorate(var, DEC_DESCRIPTOR_SET, &[0]);
        b.decorate(var, DEC_BINDING, &[u32::try_from(binding).unwrap_or(0)]);
        b.name(var, name);
        buffers.push((var, *t));
    }

    // Push constants: { u32 n; captures... }.
    let (offsets, pc_size) = push_constant_layout(k);
    let mut members = vec![u32_ty];
    for (_, t) in &k.captures {
        members.push(b.scalar(*t));
    }
    let pc_struct = b.id();
    let mut st_ops = vec![pc_struct];
    st_ops.extend(&members);
    push_inst(&mut b.globals, OP_TYPE_STRUCT, &st_ops);
    b.decorate(pc_struct, DEC_BLOCK, &[]);
    for (i, off) in offsets.iter().enumerate() {
        b.member_decorate(
            pc_struct,
            u32::try_from(i).unwrap_or(0),
            DEC_OFFSET,
            &[*off],
        );
    }
    let pc_ptr = b.pointer(SC_PUSH_CONSTANT, pc_struct);
    let pc_var = b.id();
    push_inst(
        &mut b.globals,
        OP_VARIABLE,
        &[pc_ptr, pc_var, SC_PUSH_CONSTANT],
    );
    b.name(pc_var, "params");

    // Pre-intern every constant and pointer type the body needs (globals precede the function).
    let ptr_pc_u32 = b.pointer(SC_PUSH_CONSTANT, u32_ty);
    let mut cap_ptrs = Vec::new();
    for (i, (_, t)) in k.captures.iter().enumerate() {
        let ty = b.scalar(*t);
        let ptr = b.pointer(SC_PUSH_CONSTANT, ty);
        let idx = b.const_u32(u32::try_from(i + 1).unwrap_or(0));
        cap_ptrs.push((ptr, ty, idx));
    }
    let mut buf_ptrs = Vec::new();
    for (_, t) in &buffers {
        let ty = b.scalar(*t);
        buf_ptrs.push((b.pointer(SC_STORAGE_BUFFER, ty), ty));
    }
    let mut consts: HashMap<String, u32> = HashMap::new();
    for op in &k.body_ops {
        match op {
            MlirOp::ConstInt { result, value, ty } => {
                let t = GpuScalar::from_mlir(ty).ok_or("SPIR-V: bad int constant type")?;
                let words = if t.is_64bit() {
                    let v = *value as u64;
                    vec![v as u32, (v >> 32) as u32]
                } else {
                    vec![(*value as i32) as u32]
                };
                consts.insert(result.0.clone(), b.const_scalar(t, words));
            }
            MlirOp::ConstFloat { result, raw, ty } => {
                let t = GpuScalar::from_mlir(ty).ok_or("SPIR-V: bad float constant type")?;
                let v = parse_float_literal(raw);
                let words = if t == GpuScalar::F32 {
                    vec![(v as f32).to_bits()]
                } else {
                    let bits = v.to_bits();
                    vec![bits as u32, (bits >> 32) as u32]
                };
                consts.insert(result.0.clone(), b.const_scalar(t, words));
            }
            _ => {}
        }
    }

    // Entry point and execution mode.
    let main = b.id();
    let mut ep = vec![EXEC_GLCOMPUTE, main];
    ep.extend(string_words(&k.name));
    ep.push(gid_var);
    push_inst(&mut b.entry, OP_ENTRY_POINT, &ep);
    push_inst(
        &mut b.entry,
        OP_EXECUTION_MODE,
        &[main, MODE_LOCAL_SIZE, GPU_BLOCK_SIZE, 1, 1],
    );
    b.name(main, &k.name);

    // Function body.
    let mut f: Vec<u32> = Vec::new();
    let mut ssa: HashMap<String, u32> = consts;
    push_inst(&mut f, OP_FUNCTION, &[void, main, 0, fn_ty]);
    let entry = b.id();
    push_inst(&mut f, OP_LABEL, &[entry]);
    let gid_vec = b.id();
    push_inst(&mut f, OP_LOAD, &[v3u32, gid_vec, gid_var]);
    let gid = b.id();
    push_inst(&mut f, OP_COMPOSITE_EXTRACT, &[u32_ty, gid, gid_vec, 0]);
    let n_ptr = b.id();
    push_inst(&mut f, OP_ACCESS_CHAIN, &[ptr_pc_u32, n_ptr, pc_var, c0]);
    let n = b.id();
    push_inst(&mut f, OP_LOAD, &[u32_ty, n, n_ptr]);
    let inb = b.id();
    push_inst(&mut f, OP_ULESS_THAN, &[bool_ty, inb, gid, n]);
    let (body, merge) = (b.id(), b.id());
    push_inst(&mut f, OP_SELECTION_MERGE, &[merge, 0]);
    push_inst(&mut f, OP_BRANCH_CONDITIONAL, &[inb, body, merge]);
    push_inst(&mut f, OP_LABEL, &[body]);

    for (i, (v, _)) in k.inputs.iter().enumerate() {
        let (ptr_ty, elem_ty) = buf_ptrs[i];
        let p = b.id();
        push_inst(&mut f, OP_ACCESS_CHAIN, &[ptr_ty, p, buffers[i].0, c0, gid]);
        let x = b.id();
        push_inst(&mut f, OP_LOAD, &[elem_ty, x, p]);
        ssa.insert(v.0.clone(), x);
    }
    for (i, (v, _)) in k.captures.iter().enumerate() {
        let (ptr_ty, ty, idx) = cap_ptrs[i];
        let p = b.id();
        push_inst(&mut f, OP_ACCESS_CHAIN, &[ptr_ty, p, pc_var, idx]);
        let x = b.id();
        push_inst(&mut f, OP_LOAD, &[ty, x, p]);
        ssa.insert(v.0.clone(), x);
    }
    let get = |ssa: &HashMap<String, u32>, v: &MlirValue| {
        ssa.get(&v.0)
            .copied()
            .ok_or_else(|| format!("SPIR-V: SSA value {v} used before definition"))
    };
    for op in &k.body_ops {
        match op {
            MlirOp::ConstInt { .. } | MlirOp::ConstFloat { .. } => {}
            MlirOp::ArithFloatBin {
                result,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let t = GpuScalar::from_mlir(ty).ok_or("SPIR-V: bad float type")?;
                let ty_id = b.scalar(t);
                let opcode = match op {
                    ArithFloatBinOp::AddF => OP_FADD,
                    ArithFloatBinOp::SubF => OP_FSUB,
                    ArithFloatBinOp::MulF => OP_FMUL,
                    ArithFloatBinOp::DivF => OP_FDIV,
                };
                let r = b.id();
                push_inst(
                    &mut f,
                    opcode,
                    &[ty_id, r, get(&ssa, lhs)?, get(&ssa, rhs)?],
                );
                b.decorate(r, DEC_NO_CONTRACTION, &[]);
                ssa.insert(result.0.clone(), r);
            }
            MlirOp::ArithIntBin {
                result,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let t = GpuScalar::from_mlir(ty).ok_or("SPIR-V: bad int type")?;
                let ty_id = b.scalar(t);
                let opcode = match op {
                    ArithIntBinOp::AddI => OP_IADD,
                    ArithIntBinOp::SubI => OP_ISUB,
                    ArithIntBinOp::MulI => OP_IMUL,
                    ArithIntBinOp::DivSI => OP_SDIV,
                    ArithIntBinOp::RemSI => OP_SREM,
                    ArithIntBinOp::AndI => OP_BITWISE_AND,
                    ArithIntBinOp::OrI => OP_BITWISE_OR,
                    ArithIntBinOp::XorI => OP_BITWISE_XOR,
                };
                let r = b.id();
                push_inst(
                    &mut f,
                    opcode,
                    &[ty_id, r, get(&ssa, lhs)?, get(&ssa, rhs)?],
                );
                ssa.insert(result.0.clone(), r);
            }
            MlirOp::CmpI {
                result,
                pred,
                lhs,
                rhs,
                ..
            } => {
                let opcode = match pred {
                    CmpIPred::Eq => OP_I_EQUAL,
                    CmpIPred::Ne => OP_I_NOT_EQUAL,
                    CmpIPred::Slt => OP_S_LESS_THAN,
                    CmpIPred::Sle => OP_S_LESS_THAN_EQUAL,
                    CmpIPred::Sgt => OP_S_GREATER_THAN,
                    CmpIPred::Sge => OP_S_GREATER_THAN_EQUAL,
                };
                let r = b.id();
                push_inst(
                    &mut f,
                    opcode,
                    &[b.bool_ty(), r, get(&ssa, lhs)?, get(&ssa, rhs)?],
                );
                ssa.insert(result.0.clone(), r);
            }
            MlirOp::CmpF {
                result,
                pred,
                lhs,
                rhs,
                ..
            } => {
                let opcode = match pred {
                    CmpFPred::Oeq => OP_F_ORD_EQUAL,
                    CmpFPred::One => OP_F_ORD_NOT_EQUAL,
                    CmpFPred::Une => OP_F_UNORD_NOT_EQUAL,
                    CmpFPred::Olt => OP_F_ORD_LESS_THAN,
                    CmpFPred::Ole => OP_F_ORD_LESS_THAN_EQUAL,
                    CmpFPred::Ogt => OP_F_ORD_GREATER_THAN,
                    CmpFPred::Oge => OP_F_ORD_GREATER_THAN_EQUAL,
                };
                let r = b.id();
                push_inst(
                    &mut f,
                    opcode,
                    &[b.bool_ty(), r, get(&ssa, lhs)?, get(&ssa, rhs)?],
                );
                ssa.insert(result.0.clone(), r);
            }
            MlirOp::AvocetGeneric {
                op_name,
                result: Some((result, ty)),
                operands,
                ..
            } => {
                let ty = b.scalar(GpuScalar::from_mlir(ty).ok_or("SPIR-V: bad scalar type")?);
                let r = b.id();
                let opcode = match op_name.as_str() {
                    "arith.select" => OP_SELECT,
                    "arith.extf" | "arith.truncf" => OP_F_CONVERT,
                    "arith.extsi" => OP_S_CONVERT,
                    "arith.sitofp" => OP_CONVERT_S_TO_F,
                    _ => return Err(format!("SPIR-V: unsupported operation '{op_name}'")),
                };
                let mut words = vec![ty, r];
                for (value, _) in operands {
                    words.push(get(&ssa, value)?);
                }
                push_inst(&mut f, opcode, &words);
                ssa.insert(result.0.clone(), r);
            }
            other => return Err(format!("SPIR-V: no lowering for {other:?}")),
        }
    }
    let out_idx = k.inputs.len();
    let (ptr_ty, _) = buf_ptrs[out_idx];
    let p = b.id();
    push_inst(
        &mut f,
        OP_ACCESS_CHAIN,
        &[ptr_ty, p, buffers[out_idx].0, c0, gid],
    );
    push_inst(&mut f, OP_STORE, &[p, get(&ssa, &k.yield_val)?]);
    push_inst(&mut f, OP_BRANCH, &[merge]);
    push_inst(&mut f, OP_LABEL, &[merge]);
    push_inst(&mut f, OP_RETURN, &[]);
    push_inst(&mut f, OP_FUNCTION_END, &[]);
    b.function = f;

    Ok(SpirvKernelBinary {
        kernel: k.name.clone(),
        words: b.finish(),
        push_constant_size: pc_size,
        bindings: u32::try_from(buffers.len()).unwrap_or(0),
    })
}

/// Structural summary returned by [`validate_spirv`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpirvSummary {
    pub version: (u32, u32),
    pub bound: u32,
    pub instructions: usize,
    pub entry_points: Vec<String>,
    pub capabilities: Vec<u32>,
}

/// Position of the result id in the operands of the opcodes this backend emits.
fn result_id_position(opcode: u16) -> Result<Option<usize>, String> {
    Ok(match opcode {
        OP_NAME
        | OP_MEMORY_MODEL
        | OP_ENTRY_POINT
        | OP_EXECUTION_MODE
        | OP_CAPABILITY
        | OP_DECORATE
        | OP_MEMBER_DECORATE
        | OP_STORE
        | OP_SELECTION_MERGE
        | OP_BRANCH
        | OP_BRANCH_CONDITIONAL
        | OP_RETURN
        | OP_FUNCTION_END => None,
        OP_TYPE_VOID
        | OP_TYPE_BOOL
        | OP_TYPE_INT
        | OP_TYPE_FLOAT
        | OP_TYPE_VECTOR
        | OP_TYPE_RUNTIME_ARRAY
        | OP_TYPE_STRUCT
        | OP_TYPE_POINTER
        | OP_TYPE_FUNCTION
        | OP_LABEL => Some(0),
        OP_CONSTANT
        | OP_FUNCTION
        | OP_VARIABLE
        | OP_LOAD
        | OP_ACCESS_CHAIN
        | OP_COMPOSITE_EXTRACT
        | OP_IADD
        | OP_FADD
        | OP_ISUB
        | OP_FSUB
        | OP_IMUL
        | OP_FMUL
        | OP_SDIV
        | OP_FDIV
        | OP_SREM
        | OP_ULESS_THAN
        | OP_BITWISE_OR
        | OP_BITWISE_XOR
        | OP_BITWISE_AND
        | OP_SELECT
        | OP_CONVERT_S_TO_F
        | OP_S_CONVERT
        | OP_F_CONVERT
        | OP_I_EQUAL
        | OP_I_NOT_EQUAL
        | OP_S_LESS_THAN
        | OP_S_LESS_THAN_EQUAL
        | OP_S_GREATER_THAN
        | OP_S_GREATER_THAN_EQUAL
        | OP_F_ORD_EQUAL
        | OP_F_ORD_NOT_EQUAL
        | OP_F_UNORD_NOT_EQUAL
        | OP_F_ORD_LESS_THAN
        | OP_F_ORD_LESS_THAN_EQUAL
        | OP_F_ORD_GREATER_THAN
        | OP_F_ORD_GREATER_THAN_EQUAL => Some(1),
        other => return Err(format!("unexpected opcode {other}")),
    })
}

/// Structural SPIR-V validation (header, instruction framing, unique result ids below the
/// bound, entry points naming defined functions). Full semantic validation is done by
/// `spirv-val` / naga / the Vulkan driver when available.
pub fn validate_spirv(words: &[u32]) -> Result<SpirvSummary, String> {
    if words.len() < 5 {
        return Err("SPIR-V module shorter than its 5-word header".into());
    }
    if words[0] != SPIRV_MAGIC {
        return Err(format!("bad SPIR-V magic {:#010x}", words[0]));
    }
    let version = ((words[1] >> 16) & 0xff, (words[1] >> 8) & 0xff);
    if words[1] & 0xff00_00ff != 0 || version.0 != 1 {
        return Err(format!("bad SPIR-V version word {:#010x}", words[1]));
    }
    let bound = words[3];
    let mut defined = std::collections::HashSet::new();
    let mut functions = std::collections::HashSet::new();
    let mut entry_refs = Vec::new();
    let mut summary = SpirvSummary {
        version,
        bound,
        instructions: 0,
        entry_points: Vec::new(),
        capabilities: Vec::new(),
    };
    let mut pc = 5;
    while pc < words.len() {
        let count = (words[pc] >> 16) as usize;
        let opcode = (words[pc] & 0xffff) as u16;
        if count == 0 || pc + count > words.len() {
            return Err(format!("malformed instruction at word {pc}"));
        }
        let ops = &words[pc + 1..pc + count];
        if let Some(pos) = result_id_position(opcode)? {
            let id = *ops
                .get(pos)
                .ok_or(format!("opcode {opcode} missing result id"))?;
            if id == 0 || id >= bound {
                return Err(format!("result id {id} outside bound {bound}"));
            }
            if !defined.insert(id) {
                return Err(format!("result id {id} defined twice"));
            }
            if opcode == OP_FUNCTION {
                functions.insert(id);
            }
        }
        match opcode {
            OP_CAPABILITY => summary.capabilities.push(ops[0]),
            OP_ENTRY_POINT => {
                entry_refs.push(ops[1]);
                let bytes: Vec<u8> = ops[2..].iter().flat_map(|w| w.to_le_bytes()).collect();
                let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                summary
                    .entry_points
                    .push(String::from_utf8_lossy(&bytes[..end]).into_owned());
            }
            _ => {}
        }
        summary.instructions += 1;
        pc += count;
    }
    if summary.entry_points.is_empty() {
        return Err("SPIR-V module has no entry point".into());
    }
    if let Some(f) = entry_refs.iter().find(|f| !functions.contains(f)) {
        return Err(format!("entry point references undefined function %{f}"));
    }
    Ok(summary)
}

// ---------------------------------------------------------------------------------------------
// Metal Shading Language
// ---------------------------------------------------------------------------------------------

fn msl_ty(t: GpuScalar) -> &'static str {
    match t {
        GpuScalar::I32 => "int",
        GpuScalar::I64 => "long",
        GpuScalar::F32 => "float",
        GpuScalar::F64 => "double",
    }
}

fn msl_val(v: &MlirValue) -> String {
    let s: String =
        v.0.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
    format!("v_{s}")
}

/// Metal source for every kernel that Metal can express, plus `(kernel, reason)` for the rest.
pub fn emit_msl(module: &GpuModule) -> (String, Vec<(String, String)>) {
    let mut out = String::new();
    let mut skipped = Vec::new();
    out.push_str("// Generated by Avocet (avocet-codegen-mlir): gpu -> Metal Shading Language\n");
    out.push_str(
        "// Compile with fast math disabled (MTLCompileOptions.mathMode = .safe) to keep\n",
    );
    out.push_str("// results bit-identical to the CPU path.\n");
    out.push_str("#include <metal_stdlib>\nusing namespace metal;\n");
    for k in &module.kernels {
        if kernel_scalars(k).contains(&GpuScalar::F64) {
            skipped.push((
                k.name.clone(),
                "Metal has no 64-bit floating point ('double')".to_string(),
            ));
            continue;
        }
        out.push('\n');
        let _ = writeln!(out, "struct {}_params {{\n    uint n;", k.name);
        for (i, (_, t)) in k.captures.iter().enumerate() {
            let _ = writeln!(out, "    {} cap{i};", msl_ty(*t));
        }
        out.push_str("};\n\n");
        let _ = writeln!(out, "kernel void {}(", k.name);
        let mut params = Vec::new();
        for (i, (_, t)) in k.inputs.iter().enumerate() {
            params.push(format!(
                "    device const {}* in{i} [[buffer({i})]]",
                msl_ty(*t)
            ));
        }
        let out_idx = k.inputs.len();
        params.push(format!(
            "    device {}* out [[buffer({out_idx})]]",
            msl_ty(k.output)
        ));
        params.push(format!(
            "    constant {}_params& params [[buffer({})]]",
            k.name,
            out_idx + 1
        ));
        params.push("    uint gid [[thread_position_in_grid]])".to_string());
        out.push_str(&params.join(",\n"));
        out.push_str("\n{\n    if (gid >= params.n) {\n        return;\n    }\n");
        for (i, (v, t)) in k.inputs.iter().enumerate() {
            let _ = writeln!(out, "    const {} {} = in{i}[gid];", msl_ty(*t), msl_val(v));
        }
        for (i, (v, t)) in k.captures.iter().enumerate() {
            let _ = writeln!(
                out,
                "    const {} {} = params.cap{i};",
                msl_ty(*t),
                msl_val(v)
            );
        }
        for op in &k.body_ops {
            let line = match op {
                MlirOp::ConstInt { result, value, ty } => {
                    let t = GpuScalar::from_mlir(ty).unwrap_or(GpuScalar::I64);
                    let suffix = if t.is_64bit() { "L" } else { "" };
                    format!("const {} {} = {value}{suffix};", msl_ty(t), msl_val(result))
                }
                MlirOp::ConstFloat { result, raw, ty } => {
                    let t = GpuScalar::from_mlir(ty).unwrap_or(GpuScalar::F32);
                    let v = parse_float_literal(raw) as f32;
                    format!(
                        "const {} {} = as_type<float>(0x{:08X}u); // {v:?}",
                        msl_ty(t),
                        msl_val(result),
                        v.to_bits()
                    )
                }
                MlirOp::ArithFloatBin {
                    result,
                    op,
                    lhs,
                    rhs,
                    ty,
                } => {
                    let t = GpuScalar::from_mlir(ty).unwrap_or(GpuScalar::F32);
                    let sym = match op {
                        ArithFloatBinOp::AddF => "+",
                        ArithFloatBinOp::SubF => "-",
                        ArithFloatBinOp::MulF => "*",
                        ArithFloatBinOp::DivF => "/",
                    };
                    format!(
                        "const {} {} = {} {sym} {};",
                        msl_ty(t),
                        msl_val(result),
                        msl_val(lhs),
                        msl_val(rhs)
                    )
                }
                MlirOp::ArithIntBin {
                    result,
                    op,
                    lhs,
                    rhs,
                    ty,
                } => {
                    let t = GpuScalar::from_mlir(ty).unwrap_or(GpuScalar::I64);
                    let sym = match op {
                        ArithIntBinOp::AddI => "+",
                        ArithIntBinOp::SubI => "-",
                        ArithIntBinOp::MulI => "*",
                        ArithIntBinOp::DivSI => "/",
                        ArithIntBinOp::RemSI => "%",
                        ArithIntBinOp::AndI => "&",
                        ArithIntBinOp::OrI => "|",
                        ArithIntBinOp::XorI => "^",
                    };
                    let lhs = msl_val(lhs);
                    let rhs = msl_val(rhs);
                    let expression = if matches!(
                        op,
                        ArithIntBinOp::AddI | ArithIntBinOp::SubI | ArithIntBinOp::MulI
                    ) {
                        let unsigned = if t.is_64bit() { "ulong" } else { "uint" };
                        format!(
                            "as_type<{}>(as_type<{unsigned}>({lhs}) {sym} as_type<{unsigned}>({rhs}))",
                            msl_ty(t)
                        )
                    } else {
                        format!("{lhs} {sym} {rhs}")
                    };
                    format!("const {} {} = {expression};", msl_ty(t), msl_val(result),)
                }
                MlirOp::CmpI {
                    result,
                    pred,
                    lhs,
                    rhs,
                    ..
                } => {
                    let op = match pred {
                        CmpIPred::Eq => "==",
                        CmpIPred::Ne => "!=",
                        CmpIPred::Slt => "<",
                        CmpIPred::Sle => "<=",
                        CmpIPred::Sgt => ">",
                        CmpIPred::Sge => ">=",
                    };
                    format!(
                        "const bool {} = {} {op} {};",
                        msl_val(result),
                        msl_val(lhs),
                        msl_val(rhs)
                    )
                }
                MlirOp::CmpF {
                    result,
                    pred,
                    lhs,
                    rhs,
                    ..
                } => {
                    let op = match pred {
                        CmpFPred::Oeq => "==",
                        CmpFPred::One | CmpFPred::Une => "!=",
                        CmpFPred::Olt => "<",
                        CmpFPred::Ole => "<=",
                        CmpFPred::Ogt => ">",
                        CmpFPred::Oge => ">=",
                    };
                    let (lhs, rhs) = (msl_val(lhs), msl_val(rhs));
                    let guard = if *pred == CmpFPred::One {
                        format!("!isnan({lhs}) && !isnan({rhs}) && ")
                    } else {
                        String::new()
                    };
                    format!("const bool {} = {guard}{lhs} {op} {rhs};", msl_val(result))
                }
                MlirOp::AvocetGeneric {
                    op_name,
                    result: Some((result, ty)),
                    operands,
                    ..
                } => {
                    let ty = msl_ty(GpuScalar::from_mlir(ty).expect("outlined scalar result type"));
                    let dest = msl_val(result);
                    match (op_name.as_str(), operands.as_slice()) {
                        ("arith.select", [(cond, _), (yes, _), (no, _)]) => {
                            format!(
                                "const {ty} {dest} = {} ? {} : {};",
                                msl_val(cond),
                                msl_val(yes),
                                msl_val(no)
                            )
                        }
                        (_, [(value, _)]) => {
                            format!("const {ty} {dest} = static_cast<{ty}>({});", msl_val(value))
                        }
                        _ => unreachable!("invalid outlined GPU scalar operation"),
                    }
                }
                _ => "// unsupported op".to_string(),
            };
            let _ = writeln!(out, "    {line}");
        }
        let _ = writeln!(out, "    out[gid] = {};\n}}", msl_val(&k.yield_val));
    }
    (out, skipped)
}
