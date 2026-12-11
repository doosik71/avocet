//! MLIR `avocet.par_*` → `linalg.generic` → One-Shot Bufferization → `affine` → `vector` SIMD
//! Auto-Vectorization Pipeline (Week 37, RFC-0003 §4.1 & §5).
//!
//! ## Progressive Lowering Stages
//!
//! 1. **Producer-Consumer Loop Fusion & `linalg.generic` Lowering (`lower_par_to_linalg`)**:
//!    - Fuses consecutive `avocet.par_map` → `avocet.par_map` and `avocet.par_map` → `avocet.par_reduce`
//!      chains into a single kernel with zero intermediate tensor allocation.
//!    - Lowers `avocet.par_map` (`std.par.map` / `std.par.zip_map`) to `tensor.dim` + `tensor.empty` +
//!      `linalg.generic { indexing_maps = [...], iterator_types = ["parallel"] }`.
//!    - Lowers `avocet.par_reduce` (`std.par.reduce`) to `linalg.generic { iterator_types = ["reduction"] }`.
//!    - Respects `avocet.assume` contracts (`requires a.len == b.len`) so zero inner-loop bounds traps
//!      are emitted for equal-length parallel operations.
//!
//! 2. **One-Shot Bufferization (`run_one_shot_bufferization`)**:
//!    - Converts value-semantic `tensor<?xT>` values into `memref<?xT>` buffers.
//!    - Applies in-place buffer reuse (Perceus FBIP / dead-after-use input reuse) when an input
//!      tensor has matching element type and no downstream reads, avoiding `memref.alloc`.
//!    - Lowers `tensor.dim` → `memref.dim`, `tensor.empty` → `memref.alloc`, and rewrites
//!      `linalg.generic` to destination-passing memref form.
//!
//! 3. **Target-Aware SIMD Auto-Vectorization (`lower_linalg_to_affine_vector`)**:
//!    - Targets **AVX-512** (512-bit: `16xf32`, `8xf64`), **AVX2** (256-bit: `8xf32`, `4xf64`),
//!      **ARM NEON** (128-bit: `4xf32`, `2xf64`), and **RISC-V RVV** (scalable `[4]xf32`, `[2]xf64`).
//!    - Performs **FMA contraction** (`arith.mulf` + `arith.addf` → `vector.fma`), hoists
//!      loop-invariant scalar `vector.broadcast` ops, tiles main loops into `affine.for` (or
//!      `vector.vscale`-stepped `scf.for` for RVV), emits `vector.reduction` for reductions, and
//!      emits a clean scalar `scf.for` tail epilogue for non-multiple array lengths.

use std::collections::{HashMap, HashSet};

use crate::dialect::{
    ArithFloatBinOp, ArithIntBinOp, MlirBlock, MlirFunc, MlirModule, MlirOp, MlirTerminator,
    MlirType, MlirValue, ParKernelRegion, VectorReductionKind,
};
use crate::noalias::param_ownership;

/// Target SIMD ISA vector width & scalability profile for MLIR `vector` lowering.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum SimdTarget {
    /// x86-64 AVX-512 (512-bit: 16×`f32`, 8×`f64`, 8×`i64`, 16×`i32`).
    Avx512,
    /// x86-64 AVX2 + FMA (256-bit: 8×`f32`, 4×`f64`, 4×`i64`, 8×`i32`).
    Avx2,
    /// ARM64 NEON / ASIMD (128-bit: 4×`f32`, 2×`f64`, 2×`i64`, 4×`i32`).
    ArmNeon,
    /// RISC-V Vector Extension (RVV 1.0 scalable: `[4]xf32`, `[2]xf64`, `[2]xi64`, `[4]xi32`).
    RiscvRvv,
}

impl SimdTarget {
    /// Returns the default SIMD target for the current host CPU architecture.
    pub fn host() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            SimdTarget::ArmNeon
        }
        #[cfg(target_arch = "riscv64")]
        {
            SimdTarget::RiscvRvv
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
        {
            SimdTarget::Avx2
        }
    }

    /// Parses a CLI/config SIMD target string (`avx512`, `avx2`, `neon`, `rvv`, `host`).
    pub fn parse(spec: &str) -> Result<Self, String> {
        match spec.trim().to_ascii_lowercase().as_str() {
            "avx512" | "avx-512" | "x86_64-avx512" => Ok(SimdTarget::Avx512),
            "avx2" | "x86_64" | "x86_64-avx2" => Ok(SimdTarget::Avx2),
            "neon" | "arm-neon" | "arm64" | "aarch64" => Ok(SimdTarget::ArmNeon),
            "rvv" | "riscv-rvv" | "riscv64" => Ok(SimdTarget::RiscvRvv),
            "host" | "native" | "auto" => Ok(SimdTarget::host()),
            other => Err(format!(
                "unknown SIMD target '{other}'; expected one of: avx512, avx2, neon, rvv, host"
            )),
        }
    }

    /// Canonical short name for display/diagnostics.
    pub fn name(self) -> &'static str {
        match self {
            SimdTarget::Avx512 => "avx512",
            SimdTarget::Avx2 => "avx2",
            SimdTarget::ArmNeon => "arm-neon",
            SimdTarget::RiscvRvv => "riscv-rvv",
        }
    }

    /// Vector register bit-width (base VLEN=128 for RVV scalable).
    pub fn bit_width(self) -> usize {
        match self {
            SimdTarget::Avx512 => 512,
            SimdTarget::Avx2 => 256,
            SimdTarget::ArmNeon | SimdTarget::RiscvRvv => 128,
        }
    }

    /// Returns `true` for scalable vector ISAs (RISC-V RVV).
    pub fn is_scalable(self) -> bool {
        matches!(self, SimdTarget::RiscvRvv)
    }

    /// Number of base lanes for scalar element type `elem`.
    pub fn lanes_for(self, elem: &MlirType) -> usize {
        let elem_bits = match elem {
            MlirType::I8 | MlirType::I1 => 8,
            MlirType::I16 => 16,
            MlirType::I32 | MlirType::F32 => 32,
            MlirType::I64 | MlirType::F64 | MlirType::Index => 64,
            _ => 64,
        };
        (self.bit_width() / elem_bits).max(1)
    }

    /// Constructs the target MLIR vector type (`vector<NxT>` or `vector<[N]xT>`) for `elem`.
    pub fn vector_type(self, elem: &MlirType) -> MlirType {
        MlirType::vector(self.lanes_for(elem), self.is_scalable(), elem.clone())
    }
}

/// Statistics from Stage 1 (`avocet.par_*` → `linalg.generic` + loop fusion).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct LinalgLowerStats {
    pub par_maps_lowered: usize,
    pub par_reduces_lowered: usize,
    pub fused_par_maps: usize,
    pub fused_map_reduces: usize,
    pub eliminated_zip_bounds_checks: usize,
}

/// Statistics from Stage 2 (One-Shot Bufferization `tensor<?xT>` → `memref<?xT>`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BufferizeStats {
    pub tensor_dims_bufferized: usize,
    pub tensor_empties_allocated: usize,
    pub inplace_buffer_reuses: usize,
    pub linalg_ops_bufferized: usize,
}

/// Statistics from Stage 3 (`linalg.generic` → `affine.for` / `scf.for` + `vector` SIMD).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VectorizeStats {
    pub parallel_loops_vectorized: usize,
    pub reduction_loops_vectorized: usize,
    pub affine_for_loops: usize,
    pub scalable_rvv_loops: usize,
    pub tail_epilogue_loops: usize,
    pub fma_ops_emitted: usize,
    pub vector_reductions_emitted: usize,
    pub hoisted_broadcasts: usize,
}

/// Combined summary of the full Week 37 SIMD lowering pipeline.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SimdPipelineStats {
    pub target: SimdTarget,
    pub linalg: LinalgLowerStats,
    pub bufferize: BufferizeStats,
    pub vectorize: VectorizeStats,
}

struct FreshNameGen {
    next: usize,
}

impl FreshNameGen {
    fn new(func: &MlirFunc) -> Self {
        let mut max_id = 0usize;
        fn scan_val(v: &MlirValue, max_id: &mut usize) {
            if let Ok(n) = v.0.parse::<usize>() {
                *max_id = (*max_id).max(n + 1);
            }
            if let Some(tail) = v.0.rsplit('_').next()
                && let Ok(n) = tail.parse::<usize>()
            {
                *max_id = (*max_id).max(n + 1);
            }
        }
        fn scan_ops(ops: &[MlirOp], max_id: &mut usize) {
            for op in ops {
                for v in op_defined_vals(op) {
                    scan_val(v, max_id);
                }
                match op {
                    MlirOp::ScfIf {
                        then_ops, else_ops, ..
                    } => {
                        scan_ops(then_ops, max_id);
                        scan_ops(else_ops, max_id);
                    }
                    MlirOp::ScfFor {
                        iv,
                        iter_args,
                        body_ops,
                        ..
                    }
                    | MlirOp::AffineFor {
                        iv,
                        iter_args,
                        body_ops,
                        ..
                    } => {
                        scan_val(iv, max_id);
                        for (a, _, _) in iter_args {
                            scan_val(a, max_id);
                        }
                        scan_ops(body_ops, max_id);
                    }
                    MlirOp::LinalgGeneric {
                        block_args,
                        body_ops,
                        ..
                    } => {
                        for (a, _) in block_args {
                            scan_val(a, max_id);
                        }
                        scan_ops(body_ops, max_id);
                    }
                    _ => {}
                }
            }
        }
        for bb in &func.blocks {
            scan_ops(&bb.ops, &mut max_id);
        }
        Self { next: max_id + 1 }
    }

    fn next(&mut self, prefix: &str) -> MlirValue {
        let id = self.next;
        self.next += 1;
        MlirValue(format!("{prefix}{id}"))
    }
}

// ============================================================================
// Stage 1: Producer-Consumer Loop Fusion + `avocet.par_*` -> `linalg.generic`
// ============================================================================

/// Stage 1: Fuses consecutive `avocet.par_map` / `avocet.par_reduce` operations and lowers
/// them into target-independent `tensor` + `linalg.generic` operations (RFC-0003 §5.2).
pub fn lower_par_to_linalg(module: &mut MlirModule) -> LinalgLowerStats {
    let mut stats = LinalgLowerStats::default();
    for func in &mut module.functions {
        lower_func_par_to_linalg(func, &mut stats);
    }
    stats
}

fn lower_func_par_to_linalg(func: &mut MlirFunc, stats: &mut LinalgLowerStats) {
    let mut fresh = FreshNameGen::new(func);

    // Map SSA value names to source parameter names for `avocet.assume` length equality checks.
    let mut ssa_param_name: HashMap<String, String> = HashMap::new();
    for p in &func.params {
        for (k, v) in &p.attrs {
            if k == "avocet.name"
                && let crate::dialect::MlirAttr::Str(name) = v
            {
                ssa_param_name.insert(p.value.0.clone(), name.clone());
            }
        }
    }
    let proven_eq_lens = collect_proven_eq_lens(func);

    // Count SSA uses across the whole function for safe single-use producer-consumer fusion.
    let use_counts = count_func_value_uses(func);

    // Track fused reductions produced directly during fusion so Stage 1B knows their extra inputs.
    for bb in &mut func.blocks {
        // 1A. Producer-Consumer fusion inside the block.
        let fused_ops = fuse_par_ops_in_block(&bb.ops, &use_counts, &mut fresh, stats);

        // 1B. Lower remaining `AvocetParMap` and `AvocetParReduce` to `linalg.generic`.
        let mut out_ops = Vec::with_capacity(fused_ops.len() + 8);
        for op in fused_ops {
            match op {
                MlirOp::AvocetParMap {
                    result,
                    inputs,
                    result_ty,
                    kernel_desc,
                    kernel_body,
                } => {
                    let tensor_inputs: Vec<(MlirValue, MlirType)> = inputs
                        .iter()
                        .filter(|(_, t)| matches!(t, MlirType::TensorDyn(_)))
                        .cloned()
                        .collect();
                    if tensor_inputs.is_empty() || !matches!(result_ty, MlirType::TensorDyn(_)) {
                        out_ops.push(MlirOp::AvocetParMap {
                            result,
                            inputs,
                            result_ty,
                            kernel_desc,
                            kernel_body,
                        });
                        continue;
                    }

                    let out_elem_ty = result_ty.element_type().cloned().unwrap_or(MlirType::F32);
                    let (arr_a, arr_a_ty) = tensor_inputs[0].clone();

                    // Check equal-length proof for 2+ tensor inputs (e.g. `requires a.len == b.len`).
                    if tensor_inputs.len() >= 2 {
                        let a_name = ssa_param_name.get(&arr_a.0);
                        let b_name = ssa_param_name.get(&tensor_inputs[1].0.0);
                        if let (Some(an), Some(bn)) = (a_name, b_name)
                            && proven_eq_lens.contains(&(an.clone(), bn.clone()))
                        {
                            stats.eliminated_zip_bounds_checks += 1;
                        }
                    }

                    let c0 = fresh.next("c0_");
                    let dim_a = fresh.next("dim_");
                    let init_tensor = fresh.next("init_");
                    out_ops.push(MlirOp::ConstIndex {
                        result: c0.clone(),
                        value: 0,
                    });
                    out_ops.push(MlirOp::TensorDim {
                        result: dim_a.clone(),
                        tensor: arr_a,
                        dim_idx: c0,
                        tensor_ty: arr_a_ty,
                    });
                    out_ops.push(MlirOp::TensorEmpty {
                        result: init_tensor.clone(),
                        size: dim_a,
                        elem_ty: out_elem_ty.clone(),
                    });

                    let (block_args, body_ops, yield_val) = build_parallel_linalg_body(
                        &tensor_inputs,
                        &out_elem_ty,
                        kernel_body,
                        &mut fresh,
                    );
                    let map_count = tensor_inputs.len() + 1;
                    let indexing_maps = vec!["affine_map<(d0) -> (d0)>".to_string(); map_count];

                    out_ops.push(MlirOp::LinalgGeneric {
                        result: Some((result, result_ty.clone())),
                        indexing_maps,
                        iterator_types: vec!["parallel".to_string()],
                        ins: tensor_inputs,
                        outs: vec![(init_tensor, result_ty)],
                        block_args,
                        body_ops,
                        yield_val,
                    });
                    stats.par_maps_lowered += 1;
                }
                MlirOp::AvocetParReduce {
                    result,
                    input,
                    init,
                    result_ty,
                    op_desc,
                    kernel_body,
                } => {
                    if !matches!(input.1, MlirType::TensorDyn(_)) {
                        out_ops.push(MlirOp::AvocetParReduce {
                            result,
                            input,
                            init,
                            result_ty,
                            op_desc,
                            kernel_body,
                        });
                        continue;
                    }
                    let elem_ty = input.1.element_type().cloned().unwrap_or(result_ty.clone());
                    let (block_args, body_ops, yield_val) = build_reduction_linalg_body(
                        &[elem_ty],
                        &result_ty,
                        kernel_body,
                        &mut fresh,
                    );

                    out_ops.push(MlirOp::LinalgGeneric {
                        result: Some((result, result_ty.clone())),
                        indexing_maps: vec![
                            "affine_map<(d0) -> (d0)>".to_string(),
                            "affine_map<(d0) -> ()>".to_string(),
                        ],
                        iterator_types: vec!["reduction".to_string()],
                        ins: vec![input],
                        outs: vec![init],
                        block_args,
                        body_ops,
                        yield_val,
                    });
                    stats.par_reduces_lowered += 1;
                }
                other => out_ops.push(other),
            }
        }
        bb.ops = out_ops;
    }
}

fn fuse_par_ops_in_block(
    ops: &[MlirOp],
    use_counts: &HashMap<String, usize>,
    fresh: &mut FreshNameGen,
    stats: &mut LinalgLowerStats,
) -> Vec<MlirOp> {
    // Index candidate single-use `AvocetParMap` producers by result SSA name.
    struct ProducerInfo {
        index: usize,
        tensor_inputs: Vec<(MlirValue, MlirType)>,
        kernel: ParKernelRegion,
    }

    let mut producers: HashMap<String, ProducerInfo> = HashMap::new();
    let mut skip_indices: HashSet<usize> = HashSet::new();
    let mut elided_values: HashSet<String> = HashSet::new();
    let mut rewritten: HashMap<usize, MlirOp> = HashMap::new();

    for (idx, op) in ops.iter().enumerate() {
        match op {
            MlirOp::AvocetParMap {
                result,
                inputs,
                result_ty,
                kernel_desc,
                kernel_body,
            } => {
                // Check if any tensor input of this `par_map` is a single-use `par_map` producer!
                let tensor_inputs: Vec<(MlirValue, MlirType)> = inputs
                    .iter()
                    .filter(|(_, t)| matches!(t, MlirType::TensorDyn(_)))
                    .cloned()
                    .collect();

                let mut fused_op: Option<MlirOp> = None;
                if let Some(consumer_kernel) = kernel_body {
                    for (t_pos, (in_val, _)) in tensor_inputs.iter().enumerate() {
                        if let Some(prod) = producers.get(&in_val.0)
                            && use_counts.get(&in_val.0).copied().unwrap_or(0) == 1
                            && t_pos < consumer_kernel.params.len()
                            && prod.kernel.yield_val.is_some()
                        {
                            // Fuse producer into consumer!
                            let (new_inputs, new_kernel) = compose_map_into_map(
                                &prod.tensor_inputs,
                                &prod.kernel,
                                &tensor_inputs,
                                t_pos,
                                consumer_kernel,
                                fresh,
                            );
                            skip_indices.insert(prod.index);
                            elided_values.insert(in_val.0.clone());
                            stats.fused_par_maps += 1;
                            fused_op = Some(MlirOp::AvocetParMap {
                                result: result.clone(),
                                inputs: new_inputs,
                                result_ty: result_ty.clone(),
                                kernel_desc: format!("{kernel_desc}+fused"),
                                kernel_body: Some(new_kernel),
                            });
                            break;
                        }
                    }
                }

                let final_op = fused_op.unwrap_or_else(|| op.clone());
                if let MlirOp::AvocetParMap {
                    result: f_res,
                    inputs: f_ins,
                    kernel_body: Some(f_kern),
                    ..
                } = &final_op
                {
                    let f_tensors: Vec<(MlirValue, MlirType)> = f_ins
                        .iter()
                        .filter(|(_, t)| matches!(t, MlirType::TensorDyn(_)))
                        .cloned()
                        .collect();
                    if !f_tensors.is_empty() && f_kern.yield_val.is_some() {
                        producers.insert(
                            f_res.0.clone(),
                            ProducerInfo {
                                index: idx,
                                tensor_inputs: f_tensors,
                                kernel: f_kern.clone(),
                            },
                        );
                    }
                }
                rewritten.insert(idx, final_op);
            }
            MlirOp::AvocetParReduce {
                result,
                input,
                init,
                result_ty,
                kernel_body,
                ..
            } => {
                // Fuse single-use `par_map` producer directly into `linalg.generic` reduction
                // (e.g. `dot_f32`: `zip_map(|x, y| x * y)` + `reduce(0.0, |acc, v| acc + v)`!).
                if let Some(prod) = producers.get(&input.0.0)
                    && use_counts.get(&input.0.0).copied().unwrap_or(0) == 1
                    && let Some(red_kernel) = kernel_body
                    && red_kernel.params.len() >= 2
                    && let Some((prod_yield_val, _)) = &prod.kernel.yield_val
                {
                    let (block_args, body_ops, yield_val) = compose_map_into_reduce(
                        &prod.tensor_inputs,
                        &prod.kernel,
                        prod_yield_val,
                        red_kernel,
                        result_ty,
                        fresh,
                    );
                    let mut indexing_maps =
                        vec!["affine_map<(d0) -> (d0)>".to_string(); prod.tensor_inputs.len()];
                    indexing_maps.push("affine_map<(d0) -> ()>".to_string());
                    skip_indices.insert(prod.index);
                    elided_values.insert(input.0.0.clone());
                    stats.fused_map_reduces += 1;
                    stats.par_reduces_lowered += 1;
                    rewritten.insert(
                        idx,
                        MlirOp::LinalgGeneric {
                            result: Some((result.clone(), result_ty.clone())),
                            indexing_maps,
                            iterator_types: vec!["reduction".to_string()],
                            ins: prod.tensor_inputs.clone(),
                            outs: vec![init.clone()],
                            block_args,
                            body_ops,
                            yield_val,
                        },
                    );
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::with_capacity(ops.len());
    for (idx, op) in ops.iter().enumerate() {
        if skip_indices.contains(&idx) {
            continue;
        }
        // Drop cleanup `avocet.drop` ops on intermediate tensors that were fused away.
        if let MlirOp::AvocetDrop { value, .. } = op
            && elided_values.contains(&value.0)
        {
            continue;
        }
        if let Some(r) = rewritten.remove(&idx) {
            out.push(r);
        } else {
            out.push(op.clone());
        }
    }
    out
}

fn compose_map_into_map(
    prod_inputs: &[(MlirValue, MlirType)],
    prod_kernel: &ParKernelRegion,
    cons_inputs: &[(MlirValue, MlirType)],
    replaced_pos: usize,
    cons_kernel: &ParKernelRegion,
    fresh: &mut FreshNameGen,
) -> (Vec<(MlirValue, MlirType)>, ParKernelRegion) {
    let mut new_inputs = Vec::new();
    let mut new_params = Vec::new();
    let mut rename_cons: HashMap<String, MlirValue> = HashMap::new();

    // Clone producer ops with fresh names so there is no SSA collision.
    let (prod_params, prod_ops, prod_yield) = clone_kernel_fresh(prod_kernel, fresh);

    for (i, inp) in cons_inputs.iter().enumerate() {
        if i == replaced_pos {
            new_inputs.extend(prod_inputs.iter().cloned());
            new_params.extend(prod_params.iter().cloned());
            if let Some((py, _)) = &prod_yield {
                rename_cons.insert(cons_kernel.params[i].0.0.clone(), py.clone());
            }
        } else {
            new_inputs.push(inp.clone());
            if let Some(p) = cons_kernel.params.get(i) {
                new_params.push(p.clone());
            }
        }
    }

    let mut body_ops = prod_ops;
    for op in &cons_kernel.body_ops {
        body_ops.push(remap_op_operands(op, &rename_cons));
    }
    let yield_val = cons_kernel.yield_val.as_ref().map(|(v, t)| {
        (
            rename_cons.get(&v.0).cloned().unwrap_or_else(|| v.clone()),
            t.clone(),
        )
    });

    let mut captures = prod_kernel.captures.clone();
    captures.extend(cons_kernel.captures.iter().cloned());
    let mut unsupported = prod_kernel.unsupported.clone();
    unsupported.extend(cons_kernel.unsupported.iter().cloned());

    (
        new_inputs,
        ParKernelRegion {
            params: new_params,
            captures,
            body_ops,
            yield_val,
            unsupported,
            ..Default::default()
        },
    )
}

type TypedVal = (MlirValue, MlirType);
type LinalgBody = (Vec<TypedVal>, Vec<MlirOp>, TypedVal);
type ClonedKernel = (Vec<TypedVal>, Vec<MlirOp>, Option<TypedVal>);

fn compose_map_into_reduce(
    prod_inputs: &[(MlirValue, MlirType)],
    prod_kernel: &ParKernelRegion,
    _prod_yield: &MlirValue,
    red_kernel: &ParKernelRegion,
    res_ty: &MlirType,
    fresh: &mut FreshNameGen,
) -> LinalgBody {
    let (prod_params, mut body_ops, prod_yield_opt) = clone_kernel_fresh(prod_kernel, fresh);
    let prod_yield_v = prod_yield_opt
        .as_ref()
        .map(|(v, _)| v.clone())
        .unwrap_or_else(|| fresh.next("py_"));

    // Reduction lambda is `|acc, elem| ...`: `red_kernel.params[0]` is `acc`, `params[1]` is `elem`.
    let acc_arg = fresh.next("acc_");
    let mut block_args = Vec::with_capacity(prod_inputs.len() + 1);
    for (i, (_, t)) in prod_inputs.iter().enumerate() {
        let elem_ty = t.element_type().cloned().unwrap_or(res_ty.clone());
        let p = prod_params
            .get(i)
            .map(|(v, _)| v.clone())
            .unwrap_or_else(|| fresh.next("in_"));
        block_args.push((p, elem_ty));
    }
    block_args.push((acc_arg.clone(), res_ty.clone()));

    let mut rename_red: HashMap<String, MlirValue> = HashMap::new();
    rename_red.insert(red_kernel.params[0].0.0.clone(), acc_arg);
    rename_red.insert(red_kernel.params[1].0.0.clone(), prod_yield_v);

    for op in &red_kernel.body_ops {
        body_ops.push(remap_op_operands(op, &rename_red));
    }
    let yield_val = red_kernel
        .yield_val
        .as_ref()
        .map(|(v, t)| {
            (
                rename_red.get(&v.0).cloned().unwrap_or_else(|| v.clone()),
                t.clone(),
            )
        })
        .unwrap_or_else(|| (block_args.last().unwrap().0.clone(), res_ty.clone()));

    (block_args, body_ops, yield_val)
}

fn clone_kernel_fresh(kernel: &ParKernelRegion, fresh: &mut FreshNameGen) -> ClonedKernel {
    let mut rename: HashMap<String, MlirValue> = HashMap::new();
    let mut params = Vec::with_capacity(kernel.params.len());
    for (v, t) in &kernel.params {
        let nv = fresh.next("fp_");
        rename.insert(v.0.clone(), nv.clone());
        params.push((nv, t.clone()));
    }
    let mut ops = Vec::with_capacity(kernel.body_ops.len());
    for op in &kernel.body_ops {
        let remapped = remap_op_all(op, &mut rename, fresh);
        ops.push(remapped);
    }
    let yield_val = kernel.yield_val.as_ref().map(|(v, t)| {
        (
            rename.get(&v.0).cloned().unwrap_or_else(|| v.clone()),
            t.clone(),
        )
    });
    (params, ops, yield_val)
}

fn build_parallel_linalg_body(
    tensor_inputs: &[(MlirValue, MlirType)],
    out_elem_ty: &MlirType,
    kernel_body: Option<ParKernelRegion>,
    fresh: &mut FreshNameGen,
) -> LinalgBody {
    let out_arg = fresh.next("out_");
    if let Some(kb) = kernel_body
        && kb.params.len() == tensor_inputs.len()
        && let Some(yv) = kb.yield_val
    {
        let mut block_args = kb.params;
        block_args.push((out_arg, out_elem_ty.clone()));
        return (block_args, kb.body_ops, yv);
    }

    // Fallback when no lambda body was attached: default binary add or identity.
    let mut block_args = Vec::with_capacity(tensor_inputs.len() + 1);
    for (_, t) in tensor_inputs {
        let ety = t.element_type().cloned().unwrap_or(out_elem_ty.clone());
        block_args.push((fresh.next("x_"), ety));
    }
    block_args.push((out_arg, out_elem_ty.clone()));

    let mut body_ops = Vec::new();
    let yield_val = if tensor_inputs.len() >= 2 {
        let res = fresh.next("vout_");
        if matches!(out_elem_ty, MlirType::F32 | MlirType::F64) {
            body_ops.push(MlirOp::ArithFloatBin {
                result: res.clone(),
                op: ArithFloatBinOp::AddF,
                lhs: block_args[0].0.clone(),
                rhs: block_args[1].0.clone(),
                ty: out_elem_ty.clone(),
            });
        } else {
            body_ops.push(MlirOp::ArithIntBin {
                result: res.clone(),
                op: ArithIntBinOp::AddI,
                lhs: block_args[0].0.clone(),
                rhs: block_args[1].0.clone(),
                ty: out_elem_ty.clone(),
            });
        }
        (res, out_elem_ty.clone())
    } else {
        (block_args[0].0.clone(), out_elem_ty.clone())
    };
    (block_args, body_ops, yield_val)
}

fn build_reduction_linalg_body(
    in_elem_tys: &[MlirType],
    res_ty: &MlirType,
    kernel_body: Option<ParKernelRegion>,
    fresh: &mut FreshNameGen,
) -> LinalgBody {
    // In `std.par.reduce(xs, init, |acc, x| ...)`, lambda param 0 is `acc` and param 1 is `x`.
    // In MLIR `linalg.generic`, `ins` args come first (`%x`), followed by `outs` (`%acc`).
    if let Some(kb) = kernel_body
        && kb.params.len() == 2
        && in_elem_tys.len() == 1
        && let Some(yv) = kb.yield_val
    {
        let acc_p = kb.params[0].clone();
        let x_p = kb.params[1].clone();
        return (vec![x_p, acc_p], kb.body_ops, yv);
    }

    let x_arg = fresh.next("x_");
    let acc_arg = fresh.next("acc_");
    let next_acc = fresh.next("next_acc_");
    let mut body_ops = Vec::new();
    if matches!(res_ty, MlirType::F32 | MlirType::F64) {
        body_ops.push(MlirOp::ArithFloatBin {
            result: next_acc.clone(),
            op: ArithFloatBinOp::AddF,
            lhs: acc_arg.clone(),
            rhs: x_arg.clone(),
            ty: res_ty.clone(),
        });
    } else {
        body_ops.push(MlirOp::ArithIntBin {
            result: next_acc.clone(),
            op: ArithIntBinOp::AddI,
            lhs: acc_arg.clone(),
            rhs: x_arg.clone(),
            ty: res_ty.clone(),
        });
    }
    (
        vec![(x_arg, in_elem_tys[0].clone()), (acc_arg, res_ty.clone())],
        body_ops,
        (next_acc, res_ty.clone()),
    )
}

// ============================================================================
// Stage 2: One-Shot Bufferization (`tensor<?xT>` -> `memref<?xT>`)
// ============================================================================

/// Stage 2: Converts `tensor<?xT>` + `tensor.dim` + `tensor.empty` + value-returning
/// `linalg.generic` into destination-passing `memref<?xT>` buffers, applying Perceus-aware
/// in-place reuse when an owned input buffer is dead after `linalg.generic`.
pub fn run_one_shot_bufferization(module: &mut MlirModule) -> BufferizeStats {
    let mut stats = BufferizeStats::default();
    for func in &mut module.functions {
        bufferize_func(func, &mut stats);
    }
    stats
}

fn bufferize_type(ty: &MlirType) -> MlirType {
    match ty {
        MlirType::TensorDyn(elem) => MlirType::MemRefDyn(elem.clone()),
        other => other.clone(),
    }
}

fn bufferize_func(func: &mut MlirFunc, stats: &mut BufferizeStats) {
    // Identify uniquely owned tensor params eligible for in-place One-Shot Bufferization.
    let owned_params: HashSet<String> = func
        .params
        .iter()
        .filter(|p| matches!(p.ty, MlirType::TensorDyn(_)) && param_ownership(p) == "owned")
        .map(|p| p.value.0.clone())
        .collect();

    for p in &mut func.params {
        p.ty = bufferize_type(&p.ty);
    }
    if let Some(ret) = &mut func.return_ty {
        *ret = bufferize_type(ret);
    }

    for bb in &mut func.blocks {
        // Track `tensor.empty` results so we can allocate directly under the `linalg.generic` result
        // name (or elide the allocation entirely on in-place reuse!).
        let mut pending_empties: HashMap<String, (MlirValue, MlirType)> = HashMap::new();
        let mut rename_map: HashMap<String, MlirValue> = HashMap::new();

        // Pre-scan downstream uses within the block for safe in-place reuse.
        let mut last_use_idx: HashMap<String, usize> = HashMap::new();
        for (idx, op) in bb.ops.iter().enumerate() {
            for u in op_used_vals(op) {
                last_use_idx.insert(u.0.clone(), idx);
            }
        }
        if let MlirTerminator::Return {
            value: Some((v, _)),
        } = &bb.terminator
        {
            last_use_idx.insert(v.0.clone(), usize::MAX);
        }

        let mut new_ops = Vec::with_capacity(bb.ops.len());
        for (idx, op) in bb.ops.drain(..).enumerate() {
            let op = if rename_map.is_empty() {
                op
            } else {
                remap_op_operands(&op, &rename_map)
            };

            match op {
                MlirOp::TensorDim {
                    result,
                    tensor,
                    dim_idx,
                    tensor_ty,
                } => {
                    new_ops.push(MlirOp::MemRefDim {
                        result,
                        memref: tensor,
                        dim_idx,
                        memref_ty: bufferize_type(&tensor_ty),
                    });
                    stats.tensor_dims_bufferized += 1;
                }
                MlirOp::TensorEmpty {
                    result,
                    size,
                    elem_ty,
                } => {
                    pending_empties.insert(result.0, (size, elem_ty));
                }
                MlirOp::LinalgGeneric {
                    result: Some((res_val, res_ty)),
                    indexing_maps,
                    iterator_types,
                    ins,
                    outs,
                    block_args,
                    body_ops,
                    yield_val,
                } if iterator_types.first().map(String::as_str) == Some("parallel") => {
                    let buf_ins: Vec<(MlirValue, MlirType)> = ins
                        .into_iter()
                        .map(|(v, t)| (v, bufferize_type(&t)))
                        .collect();
                    let buf_res_ty = bufferize_type(&res_ty);
                    let out_elem_ty = buf_res_ty.element_type().cloned().unwrap_or(MlirType::F32);

                    // Check if any owned input buffer is dead at `idx` and has the same element type!
                    let reusable_in = buf_ins.iter().find(|(v, t)| {
                        owned_params.contains(&v.0)
                            && t == &buf_res_ty
                            && last_use_idx.get(&v.0).copied().unwrap_or(0) <= idx
                    });

                    let out_buf_val = if let Some((reuse_v, _)) = reusable_in {
                        // In-place One-Shot Bufferization reuse: zero `memref.alloc`!
                        if let Some((out_init, _)) = outs.first() {
                            pending_empties.remove(&out_init.0);
                        }
                        rename_map.insert(res_val.0.clone(), reuse_v.clone());
                        stats.inplace_buffer_reuses += 1;
                        reuse_v.clone()
                    } else {
                        // Allocate `memref.alloc` directly under `res_val`!
                        if let Some((out_init, _)) = outs.first()
                            && let Some((size, elem_ty)) = pending_empties.remove(&out_init.0)
                        {
                            new_ops.push(MlirOp::MemRefAlloc {
                                result: res_val.clone(),
                                size,
                                elem_ty,
                            });
                            stats.tensor_empties_allocated += 1;
                            res_val.clone()
                        } else if let Some((first_in, first_ty)) = buf_ins.first() {
                            let c0 = MlirValue(format!("buf_c0_{idx}"));
                            let dim = MlirValue(format!("buf_dim_{idx}"));
                            new_ops.push(MlirOp::ConstIndex {
                                result: c0.clone(),
                                value: 0,
                            });
                            new_ops.push(MlirOp::MemRefDim {
                                result: dim.clone(),
                                memref: first_in.clone(),
                                dim_idx: c0,
                                memref_ty: first_ty.clone(),
                            });
                            new_ops.push(MlirOp::MemRefAlloc {
                                result: res_val.clone(),
                                size: dim,
                                elem_ty: out_elem_ty,
                            });
                            stats.tensor_empties_allocated += 1;
                            res_val.clone()
                        } else {
                            res_val.clone()
                        }
                    };

                    new_ops.push(MlirOp::LinalgGeneric {
                        result: None,
                        indexing_maps,
                        iterator_types,
                        ins: buf_ins,
                        outs: vec![(out_buf_val, buf_res_ty)],
                        block_args,
                        body_ops,
                        yield_val,
                    });
                    stats.linalg_ops_bufferized += 1;
                }
                MlirOp::LinalgGeneric {
                    result,
                    indexing_maps,
                    iterator_types,
                    ins,
                    outs,
                    block_args,
                    body_ops,
                    yield_val,
                } => {
                    // Reduction `linalg.generic`: bufferize `ins` tensors to `memref<?xT>`.
                    let buf_ins: Vec<(MlirValue, MlirType)> = ins
                        .into_iter()
                        .map(|(v, t)| (v, bufferize_type(&t)))
                        .collect();
                    let buf_outs: Vec<(MlirValue, MlirType)> = outs
                        .into_iter()
                        .map(|(v, t)| (v, bufferize_type(&t)))
                        .collect();
                    let buf_res = result.map(|(v, t)| (v, bufferize_type(&t)));
                    new_ops.push(MlirOp::LinalgGeneric {
                        result: buf_res,
                        indexing_maps,
                        iterator_types,
                        ins: buf_ins,
                        outs: buf_outs,
                        block_args,
                        body_ops,
                        yield_val,
                    });
                    stats.linalg_ops_bufferized += 1;
                }
                other => new_ops.push(bufferize_generic_op(other)),
            }
        }

        // Flush any unconsumed `tensor.empty` as `memref.alloc`.
        for (res_name, (size, elem_ty)) in pending_empties {
            new_ops.push(MlirOp::MemRefAlloc {
                result: MlirValue(res_name),
                size,
                elem_ty,
            });
            stats.tensor_empties_allocated += 1;
        }

        bb.ops = new_ops;
        if let MlirTerminator::Return {
            value: Some((v, ty)),
        } = &mut bb.terminator
        {
            if let Some(mapped) = rename_map.get(&v.0) {
                *v = mapped.clone();
            }
            *ty = bufferize_type(ty);
        }
    }
}

fn bufferize_generic_op(op: MlirOp) -> MlirOp {
    match op {
        MlirOp::AvocetBoundsCheck {
            base,
            base_ty,
            index,
            index_ty,
            base_name,
            index_name,
        } => MlirOp::AvocetBoundsCheck {
            base,
            base_ty: bufferize_type(&base_ty),
            index,
            index_ty,
            base_name,
            index_name,
        },
        MlirOp::FuncCall {
            result,
            callee,
            args,
        } => MlirOp::FuncCall {
            result: result.map(|(v, t)| (v, bufferize_type(&t))),
            callee,
            args: args
                .into_iter()
                .map(|(v, t)| (v, bufferize_type(&t)))
                .collect(),
        },
        MlirOp::AvocetDup {
            value,
            ty,
            avocet_ty,
        } => MlirOp::AvocetDup {
            value,
            ty: bufferize_type(&ty),
            avocet_ty,
        },
        MlirOp::AvocetDrop {
            value,
            ty,
            avocet_ty,
        } => MlirOp::AvocetDrop {
            value,
            ty: bufferize_type(&ty),
            avocet_ty,
        },
        MlirOp::AvocetGeneric {
            op_name,
            result,
            operands,
            attrs,
        } => MlirOp::AvocetGeneric {
            op_name,
            result: result.map(|(v, t)| (v, bufferize_type(&t))),
            operands: operands
                .into_iter()
                .map(|(v, t)| (v, bufferize_type(&t)))
                .collect(),
            attrs,
        },
        other => other,
    }
}

// ============================================================================
// Stage 3: `linalg.generic` -> `affine.for` / `scf.for` + `vector` SIMD
// ============================================================================

/// Stage 3: Auto-vectorizes bufferized `linalg.generic` operations into target SIMD
/// `affine.for` (or `vector.vscale`-stepped `scf.for` for RISC-V RVV) + `vector.load` /
/// `vector.broadcast` / `vector.fma` / `vector.store` / `vector.reduction` + scalar tail epilogue.
pub fn lower_linalg_to_affine_vector(
    module: &mut MlirModule,
    target: SimdTarget,
) -> VectorizeStats {
    let mut stats = VectorizeStats::default();
    for func in &mut module.functions {
        vectorize_func(func, target, &mut stats);
    }
    stats
}

fn vectorize_func(func: &mut MlirFunc, target: SimdTarget, stats: &mut VectorizeStats) {
    let mut fresh = FreshNameGen::new(func);

    for bb in &mut func.blocks {
        let mut new_ops = Vec::with_capacity(bb.ops.len() + 16);
        for op in bb.ops.drain(..) {
            match op {
                MlirOp::LinalgGeneric {
                    result: None,
                    iterator_types,
                    ins,
                    outs,
                    block_args,
                    body_ops,
                    yield_val,
                    ..
                } if iterator_types.first().map(String::as_str) == Some("parallel")
                    && !outs.is_empty()
                    && vector_body_supported(&body_ops) =>
                {
                    emit_vectorized_parallel_loop(
                        &ins,
                        &outs[0],
                        &block_args,
                        &body_ops,
                        &yield_val,
                        target,
                        &mut fresh,
                        &mut new_ops,
                        stats,
                    );
                }
                MlirOp::LinalgGeneric {
                    result: Some((res_val, res_ty)),
                    iterator_types,
                    ins,
                    outs,
                    block_args,
                    body_ops,
                    yield_val,
                    ..
                } if iterator_types.first().map(String::as_str) == Some("reduction")
                    && !ins.is_empty()
                    && !outs.is_empty()
                    && vector_body_supported(&body_ops) =>
                {
                    emit_vectorized_reduction_loop(
                        &res_val,
                        &res_ty,
                        &ins,
                        &outs[0],
                        &block_args,
                        &body_ops,
                        &yield_val,
                        target,
                        &mut fresh,
                        &mut new_ops,
                        stats,
                    );
                }
                other => new_ops.push(other),
            }
        }
        bb.ops = new_ops;
    }
}

fn vector_body_supported(ops: &[MlirOp]) -> bool {
    ops.iter().all(|op| {
        matches!(
            op,
            MlirOp::ConstInt { .. }
                | MlirOp::ConstFloat { .. }
                | MlirOp::ArithIntBin { .. }
                | MlirOp::ArithFloatBin { .. }
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_vectorized_parallel_loop(
    ins: &[(MlirValue, MlirType)],
    out_buf: &(MlirValue, MlirType),
    block_args: &[(MlirValue, MlirType)],
    body_ops: &[MlirOp],
    yield_val: &(MlirValue, MlirType),
    target: SimdTarget,
    fresh: &mut FreshNameGen,
    emit: &mut Vec<MlirOp>,
    stats: &mut VectorizeStats,
) {
    let elem_ty = out_buf.1.element_type().cloned().unwrap_or(MlirType::F32);
    let vec_ty = target.vector_type(&elem_ty);
    let lanes = target.lanes_for(&elem_ty);

    // 1. Compute length `%len` and vectorized trip bound `%vec_end = len - (len % step)`.
    let c0 = fresh.next("vc0_");
    let c1 = fresh.next("vc1_");
    let len = fresh.next("vlen_");
    emit.push(MlirOp::ConstIndex {
        result: c0.clone(),
        value: 0,
    });
    emit.push(MlirOp::ConstIndex {
        result: c1.clone(),
        value: 1,
    });
    emit.push(MlirOp::MemRefDim {
        result: len.clone(),
        memref: out_buf.0.clone(),
        dim_idx: c0.clone(),
        memref_ty: out_buf.1.clone(),
    });

    let (vec_step_val, vec_end) = emit_vec_loop_bound(&len, lanes, target, fresh, emit);

    // 2. Hoist scalar broadcasts for captured outer variables and constants before the loop.
    let mut vec_map: HashMap<String, MlirValue> = HashMap::new();
    let local_defs: HashSet<String> = block_args
        .iter()
        .map(|(v, _)| v.0.clone())
        .chain(
            body_ops
                .iter()
                .flat_map(op_defined_vals)
                .map(|v| v.0.clone()),
        )
        .collect();

    hoist_invariant_broadcasts(
        body_ops,
        &local_defs,
        &elem_ty,
        &vec_ty,
        &mut vec_map,
        fresh,
        emit,
        stats,
    );

    // 3. Build vectorized loop body (`vector.load` -> vectorized ops + FMA -> `vector.store`).
    let iv = fresh.next("viv_");
    let mut vec_body = Vec::new();
    for (i, (in_buf, in_ty)) in ins.iter().enumerate() {
        let in_elem = in_ty.element_type().cloned().unwrap_or(elem_ty.clone());
        let in_vec_ty = target.vector_type(&in_elem);
        let vload = fresh.next("vld_");
        vec_body.push(MlirOp::VectorLoad {
            result: vload.clone(),
            memref: in_buf.clone(),
            indices: vec![iv.clone()],
            memref_ty: in_ty.clone(),
            vec_ty: in_vec_ty,
        });
        if let Some((arg_v, _)) = block_args.get(i) {
            vec_map.insert(arg_v.0.clone(), vload);
        }
    }

    let vec_yield = vectorize_body_with_fma(
        body_ops,
        yield_val,
        &vec_ty,
        &mut vec_map,
        fresh,
        &mut vec_body,
        stats,
    );

    vec_body.push(MlirOp::VectorStore {
        value: vec_yield,
        memref: out_buf.0.clone(),
        indices: vec![iv.clone()],
        memref_ty: out_buf.1.clone(),
        vec_ty,
    });

    // 4. Emit `affine.for` (fixed AVX-512 / AVX2 / NEON) or `scf.for` (scalable RVV).
    if let Some(step_ssa) = vec_step_val {
        emit.push(MlirOp::ScfFor {
            results: Vec::new(),
            iv,
            lower: c0,
            upper: vec_end.clone(),
            step: step_ssa,
            iter_args: Vec::new(),
            body_ops: vec_body,
            yield_vals: Vec::new(),
        });
        stats.scalable_rvv_loops += 1;
    } else {
        emit.push(MlirOp::AffineFor {
            results: Vec::new(),
            iv,
            lower: c0,
            upper: vec_end.clone(),
            step: lanes as i64,
            iter_args: Vec::new(),
            body_ops: vec_body,
            yield_vals: Vec::new(),
        });
        stats.affine_for_loops += 1;
    }
    stats.parallel_loops_vectorized += 1;

    // 5. Emit scalar tail epilogue `scf.for %tail = %vec_end to %len step 1`.
    let tail_iv = fresh.next("tail_");
    let mut tail_body = Vec::new();
    let mut tail_rename: HashMap<String, MlirValue> = HashMap::new();
    for (i, (in_buf, in_ty)) in ins.iter().enumerate() {
        let in_elem = in_ty.element_type().cloned().unwrap_or(elem_ty.clone());
        let sld = fresh.next("tld_");
        tail_body.push(MlirOp::MemRefLoad {
            result: sld.clone(),
            memref: in_buf.clone(),
            indices: vec![tail_iv.clone()],
            memref_ty: in_ty.clone(),
            elem_ty: in_elem,
        });
        if let Some((arg_v, _)) = block_args.get(i) {
            tail_rename.insert(arg_v.0.clone(), sld);
        }
    }
    for op in body_ops {
        tail_body.push(remap_op_all(op, &mut tail_rename, fresh));
    }
    let tail_out = tail_rename
        .get(&yield_val.0.0)
        .cloned()
        .unwrap_or_else(|| yield_val.0.clone());
    tail_body.push(MlirOp::MemRefStore {
        value: tail_out,
        memref: out_buf.0.clone(),
        indices: vec![tail_iv.clone()],
        memref_ty: out_buf.1.clone(),
        elem_ty,
    });
    emit.push(MlirOp::ScfFor {
        results: Vec::new(),
        iv: tail_iv,
        lower: vec_end,
        upper: len,
        step: c1,
        iter_args: Vec::new(),
        body_ops: tail_body,
        yield_vals: Vec::new(),
    });
    stats.tail_epilogue_loops += 1;
}

#[allow(clippy::too_many_arguments)]
fn emit_vectorized_reduction_loop(
    res_val: &MlirValue,
    res_ty: &MlirType,
    ins: &[(MlirValue, MlirType)],
    init: &(MlirValue, MlirType),
    block_args: &[(MlirValue, MlirType)],
    body_ops: &[MlirOp],
    yield_val: &(MlirValue, MlirType),
    target: SimdTarget,
    fresh: &mut FreshNameGen,
    emit: &mut Vec<MlirOp>,
    stats: &mut VectorizeStats,
) {
    let vec_ty = target.vector_type(res_ty);
    let lanes = target.lanes_for(res_ty);
    let red_kind = detect_reduction_kind(body_ops, yield_val);

    // 1. Compute length `%len` and vectorized trip bound `%vec_end`.
    let c0 = fresh.next("rc0_");
    let c1 = fresh.next("rc1_");
    let len = fresh.next("rlen_");
    emit.push(MlirOp::ConstIndex {
        result: c0.clone(),
        value: 0,
    });
    emit.push(MlirOp::ConstIndex {
        result: c1.clone(),
        value: 1,
    });
    emit.push(MlirOp::MemRefDim {
        result: len.clone(),
        memref: ins[0].0.clone(),
        dim_idx: c0.clone(),
        memref_ty: ins[0].1.clone(),
    });

    let (vec_step_val, vec_end) = emit_vec_loop_bound(&len, lanes, target, fresh, emit);

    // 2. Broadcast identity value into initial vector accumulator `%vzero`.
    let id_scalar = fresh.next("rid_");
    let vinit = fresh.next("vinit_");
    let is_mul = matches!(red_kind, VectorReductionKind::Mul);
    if matches!(res_ty, MlirType::F32 | MlirType::F64) {
        emit.push(MlirOp::ConstFloat {
            result: id_scalar.clone(),
            raw: if is_mul { "1.0" } else { "0.0" }.to_string(),
            ty: res_ty.clone(),
        });
    } else {
        emit.push(MlirOp::ConstInt {
            result: id_scalar.clone(),
            value: if is_mul { 1 } else { 0 },
            ty: res_ty.clone(),
        });
    }
    emit.push(MlirOp::VectorBroadcast {
        result: vinit.clone(),
        scalar: id_scalar,
        scalar_ty: res_ty.clone(),
        vec_ty: vec_ty.clone(),
    });
    stats.hoisted_broadcasts += 1;

    // Hoist any loop-invariant scalar captures.
    let mut vec_map: HashMap<String, MlirValue> = HashMap::new();
    let local_defs: HashSet<String> = block_args
        .iter()
        .map(|(v, _)| v.0.clone())
        .chain(
            body_ops
                .iter()
                .flat_map(op_defined_vals)
                .map(|v| v.0.clone()),
        )
        .collect();
    hoist_invariant_broadcasts(
        body_ops,
        &local_defs,
        res_ty,
        &vec_ty,
        &mut vec_map,
        fresh,
        emit,
        stats,
    );

    // 3. Build vectorized reduction loop body.
    let iv = fresh.next("riv_");
    let vacc_arg = fresh.next("vacc_");
    let vfinal = fresh.next("vred_out_");
    let mut vec_body = Vec::new();
    for (i, (in_buf, in_ty)) in ins.iter().enumerate() {
        let in_elem = in_ty.element_type().cloned().unwrap_or(res_ty.clone());
        let in_vec_ty = target.vector_type(&in_elem);
        let vload = fresh.next("vrld_");
        vec_body.push(MlirOp::VectorLoad {
            result: vload.clone(),
            memref: in_buf.clone(),
            indices: vec![iv.clone()],
            memref_ty: in_ty.clone(),
            vec_ty: in_vec_ty,
        });
        if let Some((arg_v, _)) = block_args.get(i) {
            vec_map.insert(arg_v.0.clone(), vload);
        }
    }
    // Last block_arg is the scalar accumulator (`%acc`).
    if let Some((acc_v, _)) = block_args.last() {
        vec_map.insert(acc_v.0.clone(), vacc_arg.clone());
    }

    let vnext = vectorize_body_with_fma(
        body_ops,
        yield_val,
        &vec_ty,
        &mut vec_map,
        fresh,
        &mut vec_body,
        stats,
    );

    if let Some(step_ssa) = vec_step_val {
        emit.push(MlirOp::ScfFor {
            results: vec![(vfinal.clone(), vec_ty.clone())],
            iv,
            lower: c0,
            upper: vec_end.clone(),
            step: step_ssa,
            iter_args: vec![(vacc_arg, vinit, vec_ty.clone())],
            body_ops: vec_body,
            yield_vals: vec![(vnext, vec_ty.clone())],
        });
        stats.scalable_rvv_loops += 1;
    } else {
        emit.push(MlirOp::AffineFor {
            results: vec![(vfinal.clone(), vec_ty.clone())],
            iv,
            lower: c0,
            upper: vec_end.clone(),
            step: lanes as i64,
            iter_args: vec![(vacc_arg, vinit, vec_ty.clone())],
            body_ops: vec_body,
            yield_vals: vec![(vnext, vec_ty.clone())],
        });
        stats.affine_for_loops += 1;
    }
    stats.reduction_loops_vectorized += 1;

    // 4. Horizontal `vector.reduction` + combine with caller's `%init`.
    let hred = fresh.next("hred_");
    emit.push(MlirOp::VectorReduction {
        result: hred.clone(),
        kind: red_kind,
        vector: vfinal,
        vec_ty,
        elem_ty: res_ty.clone(),
    });
    stats.vector_reductions_emitted += 1;

    let acc0 = fresh.next("acc0_");
    if matches!(res_ty, MlirType::F32 | MlirType::F64) {
        emit.push(MlirOp::ArithFloatBin {
            result: acc0.clone(),
            op: if is_mul {
                ArithFloatBinOp::MulF
            } else {
                ArithFloatBinOp::AddF
            },
            lhs: init.0.clone(),
            rhs: hred,
            ty: res_ty.clone(),
        });
    } else {
        emit.push(MlirOp::ArithIntBin {
            result: acc0.clone(),
            op: if is_mul {
                ArithIntBinOp::MulI
            } else {
                ArithIntBinOp::AddI
            },
            lhs: init.0.clone(),
            rhs: hred,
            ty: res_ty.clone(),
        });
    }

    // 5. Scalar tail epilogue `scf.for %tail = %vec_end to %len step 1 iter_args(%tacc = %acc0) -> (T)`.
    let tail_iv = fresh.next("rtail_");
    let tail_acc = fresh.next("tacc_");
    let mut tail_body = Vec::new();
    let mut tail_rename: HashMap<String, MlirValue> = HashMap::new();
    for (i, (in_buf, in_ty)) in ins.iter().enumerate() {
        let in_elem = in_ty.element_type().cloned().unwrap_or(res_ty.clone());
        let sld = fresh.next("rtld_");
        tail_body.push(MlirOp::MemRefLoad {
            result: sld.clone(),
            memref: in_buf.clone(),
            indices: vec![tail_iv.clone()],
            memref_ty: in_ty.clone(),
            elem_ty: in_elem,
        });
        if let Some((arg_v, _)) = block_args.get(i) {
            tail_rename.insert(arg_v.0.clone(), sld);
        }
    }
    if let Some((acc_v, _)) = block_args.last() {
        tail_rename.insert(acc_v.0.clone(), tail_acc.clone());
    }
    for op in body_ops {
        tail_body.push(remap_op_all(op, &mut tail_rename, fresh));
    }
    let tail_yield = tail_rename
        .get(&yield_val.0.0)
        .cloned()
        .unwrap_or_else(|| tail_acc.clone());

    emit.push(MlirOp::ScfFor {
        results: vec![(res_val.clone(), res_ty.clone())],
        iv: tail_iv,
        lower: vec_end,
        upper: len,
        step: c1,
        iter_args: vec![(tail_acc, acc0, res_ty.clone())],
        body_ops: tail_body,
        yield_vals: vec![(tail_yield, res_ty.clone())],
    });
    stats.tail_epilogue_loops += 1;
}

/// Emits `%vec_end = %len - (%len % step)` and returns `(Option<scalable_step_ssa>, vec_end)`.
fn emit_vec_loop_bound(
    len: &MlirValue,
    lanes: usize,
    target: SimdTarget,
    fresh: &mut FreshNameGen,
    emit: &mut Vec<MlirOp>,
) -> (Option<MlirValue>, MlirValue) {
    let rem = fresh.next("vrem_");
    let vec_end = fresh.next("vend_");
    if target.is_scalable() {
        let vs = fresh.next("vscale_");
        let base_c = fresh.next("vbase_");
        let vstep = fresh.next("vstep_");
        emit.push(MlirOp::VectorVscale { result: vs.clone() });
        emit.push(MlirOp::ConstIndex {
            result: base_c.clone(),
            value: lanes as i64,
        });
        emit.push(MlirOp::ArithIntBin {
            result: vstep.clone(),
            op: ArithIntBinOp::MulI,
            lhs: vs,
            rhs: base_c,
            ty: MlirType::Index,
        });
        emit.push(MlirOp::ArithIntBin {
            result: rem.clone(),
            op: ArithIntBinOp::RemSI,
            lhs: len.clone(),
            rhs: vstep.clone(),
            ty: MlirType::Index,
        });
        emit.push(MlirOp::ArithIntBin {
            result: vec_end.clone(),
            op: ArithIntBinOp::SubI,
            lhs: len.clone(),
            rhs: rem,
            ty: MlirType::Index,
        });
        (Some(vstep), vec_end)
    } else {
        let c_lanes = fresh.next("vlanes_");
        emit.push(MlirOp::ConstIndex {
            result: c_lanes.clone(),
            value: lanes as i64,
        });
        emit.push(MlirOp::ArithIntBin {
            result: rem.clone(),
            op: ArithIntBinOp::RemSI,
            lhs: len.clone(),
            rhs: c_lanes,
            ty: MlirType::Index,
        });
        emit.push(MlirOp::ArithIntBin {
            result: vec_end.clone(),
            op: ArithIntBinOp::SubI,
            lhs: len.clone(),
            rhs: rem,
            ty: MlirType::Index,
        });
        (None, vec_end)
    }
}

/// Hoists `vector.broadcast` for outer captured scalars and body constants before the loop.
#[allow(clippy::too_many_arguments)]
fn hoist_invariant_broadcasts(
    body_ops: &[MlirOp],
    local_defs: &HashSet<String>,
    elem_ty: &MlirType,
    vec_ty: &MlirType,
    vec_map: &mut HashMap<String, MlirValue>,
    fresh: &mut FreshNameGen,
    emit: &mut Vec<MlirOp>,
    stats: &mut VectorizeStats,
) {
    // 1. Captured outer SSA values referenced inside `body_ops`.
    let mut hoisted_outer: HashSet<String> = HashSet::new();
    for op in body_ops {
        for (u, uty) in op_used_typed_vals(op) {
            if !local_defs.contains(&u.0) && hoisted_outer.insert(u.0.clone()) {
                let bcast = fresh.next("vbcast_");
                let b_vec_ty = match vec_ty {
                    MlirType::Vector {
                        lanes, scalable, ..
                    } => MlirType::vector(*lanes, *scalable, uty.clone()),
                    _ => vec_ty.clone(),
                };
                emit.push(MlirOp::VectorBroadcast {
                    result: bcast.clone(),
                    scalar: u.clone(),
                    scalar_ty: uty,
                    vec_ty: b_vec_ty,
                });
                vec_map.insert(u.0.clone(), bcast);
                stats.hoisted_broadcasts += 1;
            }
        }
        // 2. Hoist constant definitions inside the kernel body.
        match op {
            MlirOp::ConstFloat { result, raw, ty } => {
                let cs = fresh.next("vcs_");
                let vb = fresh.next("vbcast_");
                emit.push(MlirOp::ConstFloat {
                    result: cs.clone(),
                    raw: raw.clone(),
                    ty: ty.clone(),
                });
                emit.push(MlirOp::VectorBroadcast {
                    result: vb.clone(),
                    scalar: cs,
                    scalar_ty: ty.clone(),
                    vec_ty: vec_ty.clone(),
                });
                vec_map.insert(result.0.clone(), vb);
                stats.hoisted_broadcasts += 1;
            }
            MlirOp::ConstInt { result, value, ty } => {
                let cs = fresh.next("vcs_");
                let vb = fresh.next("vbcast_");
                emit.push(MlirOp::ConstInt {
                    result: cs.clone(),
                    value: *value,
                    ty: ty.clone(),
                });
                emit.push(MlirOp::VectorBroadcast {
                    result: vb.clone(),
                    scalar: cs,
                    scalar_ty: ty.clone(),
                    vec_ty: match vec_ty {
                        MlirType::Vector {
                            lanes, scalable, ..
                        } => MlirType::vector(*lanes, *scalable, ty.clone()),
                        _ => vec_ty.clone(),
                    },
                });
                vec_map.insert(result.0.clone(), vb);
                stats.hoisted_broadcasts += 1;
            }
            _ => {}
        }
    }
    let _ = elem_ty;
}

/// Vectorizes `body_ops` into `vec_body`, contracting single-use `arith.mulf` + `arith.addf`
/// patterns into hardware `vector.fma` instructions!
fn vectorize_body_with_fma(
    body_ops: &[MlirOp],
    yield_val: &(MlirValue, MlirType),
    vec_ty: &MlirType,
    vec_map: &mut HashMap<String, MlirValue>,
    fresh: &mut FreshNameGen,
    vec_body: &mut Vec<MlirOp>,
    stats: &mut VectorizeStats,
) -> MlirValue {
    // Count uses of each body-local value to safely fuse single-use `mulf` into `vector.fma`.
    let mut local_uses: HashMap<String, usize> = HashMap::new();
    for op in body_ops {
        for u in op_used_vals(op) {
            *local_uses.entry(u.0.clone()).or_insert(0) += 1;
        }
    }
    *local_uses.entry(yield_val.0.0.clone()).or_insert(0) += 1;

    // Index single-use `ArithFloatBin(MulF)` definitions.
    let mut mulf_defs: HashMap<String, (usize, MlirValue, MlirValue)> = HashMap::new();
    for (idx, op) in body_ops.iter().enumerate() {
        if let MlirOp::ArithFloatBin {
            result,
            op: ArithFloatBinOp::MulF,
            lhs,
            rhs,
            ..
        } = op
            && local_uses.get(&result.0).copied().unwrap_or(0) == 1
        {
            mulf_defs.insert(result.0.clone(), (idx, lhs.clone(), rhs.clone()));
        }
    }

    // Identify which `mulf` ops are fused into an `addf` -> `vector.fma`.
    let mut fused_mul_indices: HashSet<usize> = HashSet::new();
    let mut fma_for_add: HashMap<usize, (MlirValue, MlirValue, MlirValue)> = HashMap::new();
    for (idx, op) in body_ops.iter().enumerate() {
        if let MlirOp::ArithFloatBin {
            op: ArithFloatBinOp::AddF,
            lhs,
            rhs,
            ..
        } = op
        {
            if let Some(&(mul_idx, ref ml, ref mr)) = mulf_defs.get(&lhs.0) {
                fused_mul_indices.insert(mul_idx);
                fma_for_add.insert(idx, (ml.clone(), mr.clone(), rhs.clone()));
            } else if let Some(&(mul_idx, ref ml, ref mr)) = mulf_defs.get(&rhs.0) {
                fused_mul_indices.insert(mul_idx);
                fma_for_add.insert(idx, (ml.clone(), mr.clone(), lhs.clone()));
            }
        }
    }

    for (idx, op) in body_ops.iter().enumerate() {
        if fused_mul_indices.contains(&idx) {
            continue;
        }
        match op {
            MlirOp::ConstFloat { .. } | MlirOp::ConstInt { .. } => {
                // Already hoisted & broadcast before the loop.
            }
            MlirOp::ArithFloatBin {
                result,
                op: fop,
                lhs,
                rhs,
                ..
            } => {
                let vres = fresh.next("vop_");
                if let Some((fl, fr, facc)) = fma_for_add.get(&idx) {
                    let vl = vec_map.get(&fl.0).cloned().unwrap_or_else(|| fl.clone());
                    let vr = vec_map.get(&fr.0).cloned().unwrap_or_else(|| fr.clone());
                    let va = vec_map
                        .get(&facc.0)
                        .cloned()
                        .unwrap_or_else(|| facc.clone());
                    vec_body.push(MlirOp::VectorFma {
                        result: vres.clone(),
                        lhs: vl,
                        rhs: vr,
                        acc: va,
                        vec_ty: vec_ty.clone(),
                    });
                    stats.fma_ops_emitted += 1;
                } else {
                    let vl = vec_map.get(&lhs.0).cloned().unwrap_or_else(|| lhs.clone());
                    let vr = vec_map.get(&rhs.0).cloned().unwrap_or_else(|| rhs.clone());
                    vec_body.push(MlirOp::ArithFloatBin {
                        result: vres.clone(),
                        op: *fop,
                        lhs: vl,
                        rhs: vr,
                        ty: vec_ty.clone(),
                    });
                }
                vec_map.insert(result.0.clone(), vres);
            }
            MlirOp::ArithIntBin {
                result,
                op: iop,
                lhs,
                rhs,
                ..
            } => {
                let vres = fresh.next("vop_");
                let vl = vec_map.get(&lhs.0).cloned().unwrap_or_else(|| lhs.clone());
                let vr = vec_map.get(&rhs.0).cloned().unwrap_or_else(|| rhs.clone());
                vec_body.push(MlirOp::ArithIntBin {
                    result: vres.clone(),
                    op: *iop,
                    lhs: vl,
                    rhs: vr,
                    ty: vec_ty.clone(),
                });
                vec_map.insert(result.0.clone(), vres);
            }
            _ => {}
        }
    }

    vec_map
        .get(&yield_val.0.0)
        .cloned()
        .unwrap_or_else(|| yield_val.0.clone())
}

fn detect_reduction_kind(
    body_ops: &[MlirOp],
    yield_val: &(MlirValue, MlirType),
) -> VectorReductionKind {
    for op in body_ops.iter().rev() {
        match op {
            MlirOp::ArithFloatBin { result, op, .. } if result == &yield_val.0 => {
                return match op {
                    ArithFloatBinOp::MulF => VectorReductionKind::Mul,
                    _ => VectorReductionKind::Add,
                };
            }
            MlirOp::ArithIntBin { result, op, .. } if result == &yield_val.0 => {
                return match op {
                    ArithIntBinOp::MulI => VectorReductionKind::Mul,
                    _ => VectorReductionKind::Add,
                };
            }
            _ => {}
        }
    }
    VectorReductionKind::Add
}

// ============================================================================
// Shared SSA Inspection & Remapping Helpers
// ============================================================================

fn collect_proven_eq_lens(func: &MlirFunc) -> HashSet<(String, String)> {
    let mut pairs = HashSet::new();
    for bb in &func.blocks {
        for op in &bb.ops {
            if let MlirOp::AvocetAssume { expr_text, .. } = op
                && let Some((lhs, rhs)) = expr_text.split_once("==")
            {
                let l = lhs.trim();
                let r = rhs.trim();
                if let (Some(a), Some(b)) = (l.strip_suffix(".len"), r.strip_suffix(".len")) {
                    let a = a.trim().to_string();
                    let b = b.trim().to_string();
                    pairs.insert((a.clone(), b.clone()));
                    pairs.insert((b, a));
                }
            }
        }
    }
    pairs
}

fn count_func_value_uses(func: &MlirFunc) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for bb in &func.blocks {
        count_block_uses(bb, &mut counts);
    }
    counts
}

fn count_block_uses(bb: &MlirBlock, counts: &mut HashMap<String, usize>) {
    for op in &bb.ops {
        // Perceus cleanup `avocet.drop` on a temporary tensor is not a data consumer and
        // is elided when its producer `avocet.par_map` is fused into a downstream kernel.
        if matches!(op, MlirOp::AvocetDrop { .. }) {
            continue;
        }
        for u in op_used_vals(op) {
            *counts.entry(u.0.clone()).or_insert(0) += 1;
        }
    }
    match &bb.terminator {
        MlirTerminator::CondBr { cond, .. } => {
            *counts.entry(cond.0.clone()).or_insert(0) += 1;
        }
        MlirTerminator::Return {
            value: Some((v, _)),
        } => {
            *counts.entry(v.0.clone()).or_insert(0) += 1;
        }
        _ => {}
    }
}

fn op_defined_vals(op: &MlirOp) -> Vec<&MlirValue> {
    match op {
        MlirOp::ConstInt { result, .. }
        | MlirOp::ConstFloat { result, .. }
        | MlirOp::ConstBool { result, .. }
        | MlirOp::ConstIndex { result, .. }
        | MlirOp::IndexCast { result, .. }
        | MlirOp::ArithIntBin { result, .. }
        | MlirOp::ArithFloatBin { result, .. }
        | MlirOp::CmpI { result, .. }
        | MlirOp::CmpF { result, .. }
        | MlirOp::MemRefAlloca { result, .. }
        | MlirOp::MemRefAlloc { result, .. }
        | MlirOp::MemRefDim { result, .. }
        | MlirOp::MemRefLoad { result, .. }
        | MlirOp::TensorDim { result, .. }
        | MlirOp::TensorEmpty { result, .. }
        | MlirOp::VectorBroadcast { result, .. }
        | MlirOp::VectorLoad { result, .. }
        | MlirOp::VectorFma { result, .. }
        | MlirOp::VectorReduction { result, .. }
        | MlirOp::VectorVscale { result }
        | MlirOp::AvocetDropReuse { result, .. }
        | MlirOp::AvocetAllocAt { result, .. }
        | MlirOp::AvocetParMap { result, .. }
        | MlirOp::AvocetParReduce { result, .. }
        | MlirOp::AvocetTaskSpawn { result, .. } => vec![result],
        MlirOp::FuncCall { result, .. }
        | MlirOp::LinalgGeneric { result, .. }
        | MlirOp::AvocetTaskScope { result, .. }
        | MlirOp::AvocetGeneric { result, .. } => result.iter().map(|(v, _)| v).collect(),
        MlirOp::ScfFor { results, .. } | MlirOp::AffineFor { results, .. } => {
            results.iter().map(|(v, _)| v).collect()
        }
        _ => Vec::new(),
    }
}

fn op_used_vals(op: &MlirOp) -> Vec<&MlirValue> {
    match op {
        MlirOp::IndexCast { value, .. } => vec![value],
        MlirOp::ArithIntBin { lhs, rhs, .. }
        | MlirOp::ArithFloatBin { lhs, rhs, .. }
        | MlirOp::CmpI { lhs, rhs, .. }
        | MlirOp::CmpF { lhs, rhs, .. } => vec![lhs, rhs],
        MlirOp::MemRefAlloc { size, .. } | MlirOp::TensorEmpty { size, .. } => vec![size],
        MlirOp::MemRefDim {
            memref, dim_idx, ..
        } => vec![memref, dim_idx],
        MlirOp::TensorDim {
            tensor, dim_idx, ..
        } => vec![tensor, dim_idx],
        MlirOp::MemRefLoad {
            memref, indices, ..
        }
        | MlirOp::VectorLoad {
            memref, indices, ..
        } => {
            let mut v = vec![memref];
            v.extend(indices.iter());
            v
        }
        MlirOp::MemRefStore {
            value,
            memref,
            indices,
            ..
        }
        | MlirOp::VectorStore {
            value,
            memref,
            indices,
            ..
        } => {
            let mut v = vec![value, memref];
            v.extend(indices.iter());
            v
        }
        MlirOp::MemRefDealloc { memref, .. } => vec![memref],
        MlirOp::VectorBroadcast { scalar, .. } => vec![scalar],
        MlirOp::VectorFma { lhs, rhs, acc, .. } => vec![lhs, rhs, acc],
        MlirOp::VectorReduction { vector, .. } => vec![vector],
        MlirOp::LinalgGeneric { ins, outs, .. } => {
            ins.iter().chain(outs.iter()).map(|(v, _)| v).collect()
        }
        MlirOp::AvocetParMap { inputs, .. } => inputs.iter().map(|(v, _)| v).collect(),
        MlirOp::AvocetParReduce { input, init, .. } => vec![&input.0, &init.0],
        MlirOp::FuncCall { args, .. }
        | MlirOp::AvocetTaskScope { args, .. }
        | MlirOp::AvocetTaskSpawn { args, .. } => args.iter().map(|(v, _)| v).collect(),
        MlirOp::AvocetDup { value, .. }
        | MlirOp::AvocetDrop { value, .. }
        | MlirOp::AvocetDropReuse { value, .. }
        | MlirOp::AvocetPromoteAtomic { value, .. } => vec![value],
        MlirOp::AvocetAssume { cond, .. }
        | MlirOp::AvocetAssert { cond, .. }
        | MlirOp::ScfIf { cond, .. } => vec![cond],
        MlirOp::AvocetBoundsCheck { base, index, .. } => vec![base, index],
        MlirOp::AvocetAllocAt { token, fields, .. } => {
            let mut v = Vec::new();
            if let Some(t) = token {
                v.push(t);
            }
            for (_, fv, _) in fields {
                v.push(fv);
            }
            v
        }
        MlirOp::AvocetGeneric { operands, .. } => operands.iter().map(|(v, _)| v).collect(),
        MlirOp::ScfFor {
            lower,
            upper,
            step,
            iter_args,
            ..
        } => {
            let mut v = vec![lower, upper, step];
            for (_, init, _) in iter_args {
                v.push(init);
            }
            v
        }
        MlirOp::AffineFor {
            lower,
            upper,
            iter_args,
            ..
        } => {
            let mut v = vec![lower, upper];
            for (_, init, _) in iter_args {
                v.push(init);
            }
            v
        }
        _ => Vec::new(),
    }
}

fn op_used_typed_vals(op: &MlirOp) -> Vec<(&MlirValue, MlirType)> {
    match op {
        MlirOp::ArithIntBin { lhs, rhs, ty, .. } | MlirOp::ArithFloatBin { lhs, rhs, ty, .. } => {
            vec![(lhs, ty.clone()), (rhs, ty.clone())]
        }
        _ => Vec::new(),
    }
}

fn remap_val(v: &MlirValue, map: &HashMap<String, MlirValue>) -> MlirValue {
    map.get(&v.0).cloned().unwrap_or_else(|| v.clone())
}

fn remap_op_operands(op: &MlirOp, map: &HashMap<String, MlirValue>) -> MlirOp {
    match op {
        MlirOp::CmpI {
            result,
            pred,
            lhs,
            rhs,
            ty,
        } => MlirOp::CmpI {
            result: result.clone(),
            pred: *pred,
            lhs: remap_val(lhs, map),
            rhs: remap_val(rhs, map),
            ty: ty.clone(),
        },
        MlirOp::CmpF {
            result,
            pred,
            lhs,
            rhs,
            ty,
        } => MlirOp::CmpF {
            result: result.clone(),
            pred: *pred,
            lhs: remap_val(lhs, map),
            rhs: remap_val(rhs, map),
            ty: ty.clone(),
        },
        MlirOp::ArithFloatBin {
            result,
            op,
            lhs,
            rhs,
            ty,
        } => MlirOp::ArithFloatBin {
            result: result.clone(),
            op: *op,
            lhs: remap_val(lhs, map),
            rhs: remap_val(rhs, map),
            ty: ty.clone(),
        },
        MlirOp::ArithIntBin {
            result,
            op,
            lhs,
            rhs,
            ty,
        } => MlirOp::ArithIntBin {
            result: result.clone(),
            op: *op,
            lhs: remap_val(lhs, map),
            rhs: remap_val(rhs, map),
            ty: ty.clone(),
        },
        MlirOp::TensorDim {
            result,
            tensor,
            dim_idx,
            tensor_ty,
        } => MlirOp::TensorDim {
            result: result.clone(),
            tensor: remap_val(tensor, map),
            dim_idx: remap_val(dim_idx, map),
            tensor_ty: tensor_ty.clone(),
        },
        MlirOp::MemRefDim {
            result,
            memref,
            dim_idx,
            memref_ty,
        } => MlirOp::MemRefDim {
            result: result.clone(),
            memref: remap_val(memref, map),
            dim_idx: remap_val(dim_idx, map),
            memref_ty: memref_ty.clone(),
        },
        MlirOp::LinalgGeneric {
            result,
            indexing_maps,
            iterator_types,
            ins,
            outs,
            block_args,
            body_ops,
            yield_val,
        } => MlirOp::LinalgGeneric {
            result: result.clone(),
            indexing_maps: indexing_maps.clone(),
            iterator_types: iterator_types.clone(),
            ins: ins
                .iter()
                .map(|(v, t)| (remap_val(v, map), t.clone()))
                .collect(),
            outs: outs
                .iter()
                .map(|(v, t)| (remap_val(v, map), t.clone()))
                .collect(),
            block_args: block_args.clone(),
            body_ops: body_ops.clone(),
            yield_val: yield_val.clone(),
        },
        MlirOp::FuncCall {
            result,
            callee,
            args,
        } => MlirOp::FuncCall {
            result: result.clone(),
            callee: callee.clone(),
            args: args
                .iter()
                .map(|(v, t)| (remap_val(v, map), t.clone()))
                .collect(),
        },
        MlirOp::AvocetDup {
            value,
            ty,
            avocet_ty,
        } => MlirOp::AvocetDup {
            value: remap_val(value, map),
            ty: ty.clone(),
            avocet_ty: avocet_ty.clone(),
        },
        MlirOp::AvocetDrop {
            value,
            ty,
            avocet_ty,
        } => MlirOp::AvocetDrop {
            value: remap_val(value, map),
            ty: ty.clone(),
            avocet_ty: avocet_ty.clone(),
        },
        MlirOp::AvocetGeneric {
            op_name,
            result,
            operands,
            attrs,
        } => MlirOp::AvocetGeneric {
            op_name: op_name.clone(),
            result: result.clone(),
            operands: operands
                .iter()
                .map(|(v, t)| (remap_val(v, map), t.clone()))
                .collect(),
            attrs: attrs.clone(),
        },
        other => other.clone(),
    }
}

/// Clones a kernel body op with remapped operands AND a freshly named result SSA value.
fn remap_op_all(
    op: &MlirOp,
    map: &mut HashMap<String, MlirValue>,
    fresh: &mut FreshNameGen,
) -> MlirOp {
    match op {
        MlirOp::ConstFloat { result, raw, ty } => {
            let nr = fresh.next("k_");
            map.insert(result.0.clone(), nr.clone());
            MlirOp::ConstFloat {
                result: nr,
                raw: raw.clone(),
                ty: ty.clone(),
            }
        }
        MlirOp::ConstInt { result, value, ty } => {
            let nr = fresh.next("k_");
            map.insert(result.0.clone(), nr.clone());
            MlirOp::ConstInt {
                result: nr,
                value: *value,
                ty: ty.clone(),
            }
        }
        MlirOp::ArithFloatBin {
            result,
            op,
            lhs,
            rhs,
            ty,
        } => {
            let l = remap_val(lhs, map);
            let r = remap_val(rhs, map);
            let nr = fresh.next("k_");
            map.insert(result.0.clone(), nr.clone());
            MlirOp::ArithFloatBin {
                result: nr,
                op: *op,
                lhs: l,
                rhs: r,
                ty: ty.clone(),
            }
        }
        MlirOp::ArithIntBin {
            result,
            op,
            lhs,
            rhs,
            ty,
        } => {
            let l = remap_val(lhs, map);
            let r = remap_val(rhs, map);
            let nr = fresh.next("k_");
            map.insert(result.0.clone(), nr.clone());
            MlirOp::ArithIntBin {
                result: nr,
                op: *op,
                lhs: l,
                rhs: r,
                ty: ty.clone(),
            }
        }
        other => {
            let mut op = remap_op_operands(other, map);
            if let MlirOp::CmpI { result, .. }
            | MlirOp::CmpF { result, .. }
            | MlirOp::AvocetGeneric {
                result: Some((result, _)),
                ..
            } = &mut op
            {
                let new = fresh.next("k_");
                map.insert(result.0.clone(), new.clone());
                *result = new;
            }
            op
        }
    }
}
