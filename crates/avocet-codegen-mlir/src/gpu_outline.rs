//! Week 44 — host/device split (RFC-0003 §3 stage 3, "Kernel Outlining").
//!
//! Every `avocet.par_map` whose kernel body is inside the device-safe subset is moved into a
//! `gpu.module @avocet_kernels` as a `gpu.func ... kernel`: one GPU thread per element
//! (`gid = block_id.x * block_dim.x + thread_id.x`), guarded by `gid < n`, loading the input
//! elements from `memref<?xT>` buffers, running the scalar `arith` body, and storing the result.
//! The host op is replaced by `avocet.gpu.launch` for HAL dispatch, and
//! the now-dead `avocet.closure` object and its `avocet.drop` disappear from the host code.
//!
//! The dialect-level `E5010` check ([`GpuKernelSafetyError`]) is defense in depth behind the
//! MIR pass (`avocet_mir::run_kernel_safety_pass`): a kernel that still contains Perceus RC
//! (`avocet.dup` / `avocet.drop`), heap objects, or calls is rejected instead of outlined.
//! Kernels that are device-safe but use constructs without GPU lowering yet (`if`, casts,
//! calls to scalar helpers) stay on the CPU path and are reported in [`GpuOutlineStats`].

use std::fmt::Write as _;

use serde::Serialize;

use crate::dialect::{
    MlirAttr, MlirModule, MlirOp, MlirPrintMode, MlirType, MlirValue, ParKernelRegion,
    format_mlir_sym, print_op,
};

/// Symbol of the outlined device module.
pub const GPU_MODULE_NAME: &str = "avocet_kernels";
/// Threads per block (`gpu.known_block_size`, CUDA `blockDim.x`, SPIR-V `LocalSize`).
pub const GPU_BLOCK_SIZE: u32 = 256;

/// Scalar element / capture types supported by the GPU code generators.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub enum GpuScalar {
    I32,
    I64,
    F32,
    F64,
}

impl GpuScalar {
    pub fn from_mlir(ty: &MlirType) -> Option<Self> {
        match ty {
            MlirType::I32 => Some(Self::I32),
            MlirType::I64 => Some(Self::I64),
            MlirType::F32 => Some(Self::F32),
            MlirType::F64 => Some(Self::F64),
            _ => None,
        }
    }

    pub fn mlir(self) -> MlirType {
        match self {
            Self::I32 => MlirType::I32,
            Self::I64 => MlirType::I64,
            Self::F32 => MlirType::F32,
            Self::F64 => MlirType::F64,
        }
    }

    pub fn size_bytes(self) -> u32 {
        match self {
            Self::I32 | Self::F32 => 4,
            Self::I64 | Self::F64 => 8,
        }
    }

    pub fn is_float(self) -> bool {
        matches!(self, Self::F32 | Self::F64)
    }

    pub fn is_64bit(self) -> bool {
        self.size_bytes() == 8
    }
}

/// One outlined element-wise kernel: `out[gid] = body(in0[gid], in1[gid], ..., captures...)`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GpuKernel {
    #[serde(skip)]
    pub site: Option<avocet_diag::ByteSpan>,
    #[serde(skip)]
    pub capture_locals: Vec<usize>,
    /// Kernel symbol inside `gpu.module @avocet_kernels` (e.g. `scale_add_kernel_0`).
    pub name: String,
    /// Host function the kernel was outlined from.
    pub host_func: String,
    /// Source parallel primitive (`std.par.map` / `std.par.zip_map`).
    pub source: String,
    /// Element value bound for each input buffer, in buffer order.
    pub inputs: Vec<(MlirValue, GpuScalar)>,
    /// Output buffer element type.
    pub output: GpuScalar,
    /// Captured host scalars, passed by value after `n` (renamed `%cap0`, `%cap1`, ...).
    pub captures: Vec<(MlirValue, GpuScalar)>,
    /// Scalar `arith` body (`arith.constant`, `arith.*i`, `arith.*f`).
    pub body_ops: Vec<MlirOp>,
    /// Value stored to `out[gid]`.
    pub yield_val: MlirValue,
}

impl GpuKernel {
    /// Kernel parameter list in ABI order: input buffers, output buffer, `n`, captures.
    pub fn abi_params(&self) -> Vec<GpuParam> {
        let mut out: Vec<GpuParam> = self
            .inputs
            .iter()
            .enumerate()
            .map(|(i, (_, t))| GpuParam::Buffer {
                name: format!("in{i}"),
                elem: *t,
                writable: false,
            })
            .collect();
        out.push(GpuParam::Buffer {
            name: "out".to_string(),
            elem: self.output,
            writable: true,
        });
        out.push(GpuParam::Len);
        out.extend(
            self.captures
                .iter()
                .enumerate()
                .map(|(i, (_, t))| GpuParam::Scalar {
                    name: format!("cap{i}"),
                    ty: *t,
                }),
        );
        out
    }
}

/// A kernel parameter in ABI order (shared by the PTX, SPIR-V and MSL emitters and the HAL).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum GpuParam {
    Buffer {
        name: String,
        elem: GpuScalar,
        writable: bool,
    },
    /// Element count `n` (`index` in MLIR, `u64` in PTX, `u32` in SPIR-V / MSL).
    Len,
    Scalar {
        name: String,
        ty: GpuScalar,
    },
}

/// The outlined device module.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct GpuModule {
    pub name: String,
    pub kernels: Vec<GpuKernel>,
}

/// A parallel op left on the CPU path, with the reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GpuSkip {
    pub host_func: String,
    pub source: String,
    pub reason: String,
}

/// Outlining statistics.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GpuOutlineStats {
    pub outlined: usize,
    pub closures_removed: usize,
    pub skipped: Vec<GpuSkip>,
}

/// Dialect-level `E5010` violation found while outlining.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuKernelSafetyError {
    pub host_func: String,
    pub source: String,
    pub detail: String,
}

impl std::fmt::Display for GpuKernelSafetyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "E5010 dynamic_rc_in_kernel: '{}' kernel in '{}' {}",
            self.source, self.host_func, self.detail
        )
    }
}

impl std::error::Error for GpuKernelSafetyError {}

/// Outlines device-safe `avocet.par_map` kernels of `module` into a `gpu.module`.
pub fn outline_gpu_kernels(
    module: &mut MlirModule,
) -> Result<(GpuModule, GpuOutlineStats), GpuKernelSafetyError> {
    let mut gpu = GpuModule {
        name: GPU_MODULE_NAME.to_string(),
        kernels: Vec::new(),
    };
    let mut stats = GpuOutlineStats::default();

    for func in &mut module.functions {
        let host_func = func.name.clone();
        let sym_base = sanitize_symbol(&host_func);
        let mut kernel_idx = 0usize;
        for bb in &mut func.blocks {
            let mut dead_closures: Vec<MlirValue> = Vec::new();
            for op in &mut bb.ops {
                match op {
                    MlirOp::AvocetParReduce { kernel_body: Some(kernel), .. }
                        if runtime_cuda_sum(kernel) => {}
                    MlirOp::AvocetParReduce { op_desc, .. } => stats.skipped.push(GpuSkip {
                        host_func: host_func.clone(),
                        source: op_desc.clone(),
                        reason: "only f32, f64, and i64 additive reductions have a CUDA tree implementation".to_string(),
                    }),
                    MlirOp::AvocetParMap {
                        result,
                        inputs,
                        result_ty,
                        kernel_desc,
                        kernel_body,
                    } => {
                        let name = format!("{sym_base}_kernel_{kernel_idx}");
                        let plan = match plan_kernel(
                            &name,
                            &host_func,
                            kernel_desc,
                            inputs,
                            result_ty,
                            kernel_body.as_ref(),
                        )? {
                            Ok(k) => k,
                            Err(reason) => {
                                stats.skipped.push(GpuSkip {
                                    host_func: host_func.clone(),
                                    source: kernel_desc.clone(),
                                    reason,
                                });
                                continue;
                            }
                        };
                        kernel_idx += 1;
                        let mut operands: Vec<(MlirValue, MlirType)> = inputs
                            .iter()
                            .filter(|(_, t)| matches!(t, MlirType::TensorDyn(_)))
                            .cloned()
                            .collect();
                        dead_closures.extend(
                            inputs
                                .iter()
                                .filter(|(_, t)| *t == MlirType::AvocetObj)
                                .map(|(v, _)| v.clone()),
                        );
                        let outer_captures = &kernel_body.as_ref().expect("planned").captures;
                        operands.extend(outer_captures.iter().cloned());
                        *op = MlirOp::AvocetGeneric {
                            op_name: "avocet.gpu.launch".to_string(),
                            result: Some((result.clone(), result_ty.clone())),
                            operands,
                            attrs: vec![
                                (
                                    "kernel".to_string(),
                                    MlirAttr::Str(format!("{GPU_MODULE_NAME}::{name}")),
                                ),
                                (
                                    "block_size".to_string(),
                                    MlirAttr::Str(GPU_BLOCK_SIZE.to_string()),
                                ),
                                ("source".to_string(), MlirAttr::Str(kernel_desc.clone())),
                            ],
                        };
                        gpu.kernels.push(plan);
                        stats.outlined += 1;
                    }
                    _ => {}
                }
            }
            // The closure object only existed to carry the kernel; once outlined it is dead.
            for closure in dead_closures {
                let uses = bb.ops.iter().filter(|o| op_mentions(o, &closure)).count();
                let only_def_and_drop = bb.ops.iter().all(|o| {
                    !op_mentions(o, &closure)
                        || is_closure_def(o, &closure)
                        || matches!(o, MlirOp::AvocetDrop { value, .. } if *value == closure)
                });
                if uses > 0 && only_def_and_drop {
                    bb.ops.retain(|o| !op_mentions(o, &closure));
                    stats.closures_removed += 1;
                }
            }
        }
    }
    Ok((gpu, stats))
}

fn runtime_cuda_sum(kernel: &ParKernelRegion) -> bool {
    use crate::dialect::{ArithFloatBinOp, ArithIntBinOp};
    let [left, right] = kernel.params.as_slice() else {
        return false;
    };
    let [op] = kernel.body_ops.as_slice() else {
        return false;
    };
    let (result, lhs, rhs) = match op {
        MlirOp::ArithFloatBin {
            op: ArithFloatBinOp::AddF,
            ty: MlirType::F32 | MlirType::F64,
            result,
            lhs,
            rhs,
        } => (result, lhs, rhs),
        MlirOp::ArithIntBin {
            op: ArithIntBinOp::AddI,
            ty: MlirType::I64,
            result,
            lhs,
            rhs,
        } => (result, lhs, rhs),
        _ => return false,
    };
    kernel.yield_val.as_ref().is_some_and(|(v, _)| v == result)
        && ((lhs == &left.0 && rhs == &right.0) || (rhs == &left.0 && lhs == &right.0))
}

fn sanitize_symbol(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn is_closure_def(op: &MlirOp, v: &MlirValue) -> bool {
    matches!(op, MlirOp::AvocetGeneric { op_name, result: Some((r, _)), .. }
        if op_name == "avocet.closure" && r == v)
}

/// `true` if `op` defines or uses `v` (structural search over the op's values).
fn op_mentions(op: &MlirOp, v: &MlirValue) -> bool {
    format!("{op:?}").contains(&format!("{v:?}"))
}

type Plan = Result<GpuKernel, String>;

/// Builds the device kernel for one `avocet.par_map`. The outer `Err` is an `E5010` violation;
/// the inner `Err` is a reason to keep the op on the CPU.
fn plan_kernel(
    name: &str,
    host_func: &str,
    source: &str,
    inputs: &[(MlirValue, MlirType)],
    result_ty: &MlirType,
    kernel: Option<&ParKernelRegion>,
) -> Result<Plan, GpuKernelSafetyError> {
    let violation = |detail: String| GpuKernelSafetyError {
        host_func: host_func.to_string(),
        source: source.to_string(),
        detail,
    };
    let Some(kernel) = kernel else {
        return Ok(Err("the kernel closure is not a literal lambda".to_string()));
    };

    // E5010: RC traffic, heap objects, or host calls inside the device body.
    for op in &kernel.body_ops {
        let bad = match op {
            MlirOp::AvocetDup { .. } => Some("increments a reference count ('avocet.dup')"),
            MlirOp::AvocetDrop { .. } | MlirOp::AvocetDropReuse { .. } => {
                Some("releases a reference count ('avocet.drop')")
            }
            MlirOp::AvocetAllocAt { .. } | MlirOp::MemRefAlloc { .. } => {
                Some("allocates heap memory")
            }
            MlirOp::FuncCall { .. } => Some("calls a host function"),
            MlirOp::AvocetGeneric { op_name, .. } if op_name.starts_with("avocet.") => {
                Some("contains a host-only 'avocet' operation")
            }
            _ => None,
        };
        if let Some(what) = bad {
            return Err(violation(what.to_string()));
        }
    }
    let heap = |t: &MlirType| {
        matches!(
            t,
            MlirType::AvocetObj | MlirType::AvocetStr | MlirType::AvocetList | MlirType::AvocetPtr
        )
    };
    if let Some((v, t)) = kernel.captures.iter().find(|(_, t)| heap(t)) {
        return Err(violation(format!("captures heap value {v} of type {t}")));
    }
    if let Some((v, t)) = kernel.params.iter().find(|(_, t)| heap(t)) {
        return Err(violation(format!("binds element {v} of heap type {t}")));
    }

    if !kernel.unsupported.is_empty() {
        let mut uniq = kernel.unsupported.clone();
        uniq.dedup();
        return Ok(Err(format!("no GPU lowering yet for {}", uniq.join(", "))));
    }
    let data: Vec<&(MlirValue, MlirType)> = inputs
        .iter()
        .filter(|(_, t)| matches!(t, MlirType::TensorDyn(_)))
        .collect();
    if data.len() != kernel.params.len() || data.is_empty() {
        return Ok(Err(format!(
            "{} input list(s) for {} kernel parameter(s)",
            data.len(),
            kernel.params.len()
        )));
    }
    let mut kin = Vec::with_capacity(data.len());
    for ((_, t), (pv, pt)) in data.iter().zip(&kernel.params) {
        let elem = t.element_type().cloned().unwrap_or(MlirType::I64);
        let Some(s) = GpuScalar::from_mlir(&elem) else {
            return Ok(Err(format!(
                "element type '{elem}' is not a GPU scalar (i32, i64, f32, f64)"
            )));
        };
        if elem != *pt {
            return Ok(Err(format!(
                "element type '{elem}' does not match kernel parameter '{pt}'"
            )));
        }
        kin.push((pv.clone(), s));
    }
    let Some(out_elem) = result_ty.element_type() else {
        return Ok(Err(format!(
            "result type '{result_ty}' is not a numeric list"
        )));
    };
    let Some(output) = GpuScalar::from_mlir(out_elem) else {
        return Ok(Err(format!(
            "result element '{out_elem}' is not a GPU scalar"
        )));
    };
    let Some((yield_val, yield_ty)) = kernel.yield_val.clone() else {
        return Ok(Err("the kernel yields no value".to_string()));
    };
    if yield_ty != output.mlir() {
        return Ok(Err(format!(
            "kernel yields '{yield_ty}' for a '{out_elem}' result"
        )));
    }
    let mut captures = Vec::with_capacity(kernel.captures.len());
    let mut rename: Vec<(MlirValue, MlirValue)> = Vec::new();
    for (i, (v, t)) in kernel.captures.iter().enumerate() {
        let Some(s) = GpuScalar::from_mlir(t) else {
            return Ok(Err(format!(
                "captured value of type '{t}' is not a GPU scalar"
            )));
        };
        let renamed = MlirValue(format!("cap{i}"));
        rename.push((v.clone(), renamed.clone()));
        captures.push((renamed, s));
    }
    let remap = |v: &MlirValue| {
        rename
            .iter()
            .find(|(from, _)| from == v)
            .map_or_else(|| v.clone(), |(_, to)| to.clone())
    };
    let mut body_ops = Vec::with_capacity(kernel.body_ops.len());
    for op in &kernel.body_ops {
        let mapped = match op {
            MlirOp::ConstInt { ty, .. } | MlirOp::ConstFloat { ty, .. }
                if GpuScalar::from_mlir(ty).is_some() =>
            {
                op.clone()
            }
            MlirOp::ArithIntBin {
                result,
                op: o,
                lhs,
                rhs,
                ty,
            } if GpuScalar::from_mlir(ty).is_some_and(|s| !s.is_float()) => MlirOp::ArithIntBin {
                result: result.clone(),
                op: *o,
                lhs: remap(lhs),
                rhs: remap(rhs),
                ty: ty.clone(),
            },
            MlirOp::ArithFloatBin {
                result,
                op: o,
                lhs,
                rhs,
                ty,
            } if GpuScalar::from_mlir(ty).is_some_and(GpuScalar::is_float) => {
                MlirOp::ArithFloatBin {
                    result: result.clone(),
                    op: *o,
                    lhs: remap(lhs),
                    rhs: remap(rhs),
                    ty: ty.clone(),
                }
            }
            MlirOp::CmpI {
                result,
                pred,
                lhs,
                rhs,
                ty,
            } if GpuScalar::from_mlir(ty).is_some_and(|s| !s.is_float()) => MlirOp::CmpI {
                result: result.clone(),
                pred: *pred,
                lhs: remap(lhs),
                rhs: remap(rhs),
                ty: ty.clone(),
            },
            MlirOp::CmpF {
                result,
                pred,
                lhs,
                rhs,
                ty,
            } if GpuScalar::from_mlir(ty).is_some_and(GpuScalar::is_float) => MlirOp::CmpF {
                result: result.clone(),
                pred: *pred,
                lhs: remap(lhs),
                rhs: remap(rhs),
                ty: ty.clone(),
            },
            MlirOp::AvocetGeneric {
                op_name,
                result: Some((value, ty)),
                operands,
                attrs,
            } if matches!(
                op_name.as_str(),
                "arith.select" | "arith.extf" | "arith.truncf" | "arith.extsi" | "arith.sitofp"
            ) && GpuScalar::from_mlir(ty).is_some() =>
            {
                MlirOp::AvocetGeneric {
                    op_name: op_name.clone(),
                    result: Some((value.clone(), ty.clone())),
                    operands: operands
                        .iter()
                        .map(|(v, ty)| (remap(v), ty.clone()))
                        .collect(),
                    attrs: attrs.clone(),
                }
            }
            other => {
                let mut s = String::new();
                print_op(&mut s, other, MlirPrintMode::Generic, 0);
                return Ok(Err(format!("no GPU lowering yet for '{}'", s.trim())));
            }
        };
        body_ops.push(mapped);
    }
    Ok(Ok(GpuKernel {
        site: kernel.site,
        capture_locals: kernel.capture_locals.clone(),
        name: name.to_string(),
        host_func: host_func.to_string(),
        source: source.to_string(),
        inputs: kin,
        output,
        captures,
        body_ops,
        yield_val: remap(&yield_val),
    }))
}

impl GpuModule {
    /// Prints `gpu.module @avocet_kernels { gpu.func ... kernel ... }` in upstream MLIR syntax.
    pub fn print(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "  gpu.module {} {{", format_mlir_sym(&self.name));
        for (i, k) in self.kernels.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            print_kernel(&mut out, k);
        }
        out.push_str("  }\n");
        out
    }
}

fn print_kernel(out: &mut String, k: &GpuKernel) {
    let mut params = Vec::new();
    for p in k.abi_params() {
        params.push(match p {
            GpuParam::Buffer { name, elem, .. } => format!("%{name}: memref<?x{}>", elem.mlir()),
            GpuParam::Len => "%n: index".to_string(),
            GpuParam::Scalar { name, ty } => format!("%{name}: {}", ty.mlir()),
        });
    }
    let _ = writeln!(
        out,
        "    gpu.func {}({}) kernel attributes {{avocet.host_func = \"{}\", avocet.source = \"{}\", gpu.known_block_size = array<i32: {GPU_BLOCK_SIZE}, 1, 1>}} {{",
        format_mlir_sym(&k.name),
        params.join(", "),
        k.host_func,
        k.source
    );
    out.push_str("      %bid = gpu.block_id x\n");
    out.push_str("      %bdim = gpu.block_dim x\n");
    out.push_str("      %tid = gpu.thread_id x\n");
    out.push_str("      %base = arith.muli %bid, %bdim : index\n");
    out.push_str("      %gid = arith.addi %base, %tid : index\n");
    out.push_str("      %inb = arith.cmpi ult, %gid, %n : index\n");
    out.push_str("      scf.if %inb {\n");
    let gid = MlirValue("gid".to_string());
    for (i, (v, t)) in k.inputs.iter().enumerate() {
        print_op(
            out,
            &MlirOp::MemRefLoad {
                result: v.clone(),
                memref: MlirValue(format!("in{i}")),
                indices: vec![gid.clone()],
                memref_ty: MlirType::MemRefDyn(Box::new(t.mlir())),
                elem_ty: t.mlir(),
            },
            MlirPrintMode::Generic,
            8,
        );
    }
    for op in &k.body_ops {
        print_op(out, op, MlirPrintMode::Generic, 8);
    }
    print_op(
        out,
        &MlirOp::MemRefStore {
            value: k.yield_val.clone(),
            memref: MlirValue("out".to_string()),
            indices: vec![gid],
            memref_ty: MlirType::MemRefDyn(Box::new(k.output.mlir())),
            elem_ty: k.output.mlir(),
        },
        MlirPrintMode::Generic,
        8,
    );
    out.push_str("      }\n");
    out.push_str("      gpu.return\n");
    out.push_str("    }\n");
}

/// Prints the host module with the device module nested inside it
/// (`module @m attributes {gpu.container_module} { gpu.module ... func.func ... }`).
pub fn print_gpu_container(host: &MlirModule, gpu: &GpuModule, mode: MlirPrintMode) -> String {
    let text = host.print(mode);
    let (first, rest) = text.split_once('\n').unwrap_or((&text, ""));
    let header = first.trim_end_matches('{').trim_end();
    let mut out = format!("{header} attributes {{gpu.container_module}} {{\n");
    if !gpu.kernels.is_empty() {
        out.push_str(&gpu.print());
        out.push('\n');
    }
    out.push_str(rest);
    out
}
