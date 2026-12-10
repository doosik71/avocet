//! Progressive Lowering: `avocet` Dialect → `scf` + `memref` + `arith` (Week 28, RFC-0003 §3).
//!
//! Transforms a contract-optimized `avocet` [`MlirModule`] into standard MLIR `scf` + `memref`
//! + `arith` dialects:
//!
//! 1. **Bufferization (`tensor<?xT>` → `memref<?xT>`, scalar `avocet.alloca` → `memref.alloca`)**:
//!    - Converts numeric/bool `tensor<?xT>` arrays to `memref<?xT>` buffers.
//!    - Converts scalar `avocet.alloca` / `avocet.load` / `avocet.store` slots whose element type
//!      satisfies MLIR's `MemRefElementTypeInterface` into `memref.alloca` / `memref.load` /
//!      `memref.store`.
//! 2. **Array & Bounds-Check Lowering**:
//!    - Lowers `avocet.len` → `memref.dim` + `arith.index_cast`.
//!    - Lowers `avocet.index_get` / `avocet.index_set` → `arith.index_cast` + `memref.load`/`store`.
//!    - Lowers any **retained** (unproven) `avocet.bounds_check` into explicit `arith.cmpi` +
//!      `scf.if %oob { "avocet.bounds_trap"() : () -> () }`. Proven-safe checks eliminated by
//!      [`crate::contract_opt::run_contract_range_opt_pass`] produce **zero** branches!
//! 3. **Structured Loop Lifting (`scf.for`)**:
//!    - Lowers `avocet.par_map` (`std.par.map`/`zip_map`) and `avocet.par_reduce` (`std.par.reduce`)
//!      into `memref.alloc` + `scf.for` loops (with zero bounds checks on `zip_map` when
//!      `avocet.proven_eq_lens` proves equal lengths).
//!    - Lifts canonical counted `while i < bound { ...; i += 1 }` CFG loops into structured
//!      `scf.for` loops over `index` bounds.

use std::collections::{HashMap, HashSet};

use crate::dialect::{
    ArithFloatBinOp, ArithIntBinOp, CmpIPred, MlirAttr, MlirBlock, MlirFunc, MlirModule, MlirOp,
    MlirTerminator, MlirType, MlirValue,
};

/// Telemetry summarizing progressive lowering to `scf` + `memref` + `arith`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ScfMemRefLowerStats {
    pub bufferized_slots: usize,
    pub memref_loads: usize,
    pub memref_stores: usize,
    pub memref_dims: usize,
    pub scf_for_loops: usize,
    pub lowered_bounds_traps: usize,
}

/// Progressively lowers an `avocet` [`MlirModule`] into `scf` + `memref` + `arith` dialects.
pub fn lower_avocet_to_scf_memref(module: &mut MlirModule) -> ScfMemRefLowerStats {
    lower_scf_memref(module, true)
}

pub(crate) fn lower_scf_memref(module: &mut MlirModule, lift_loops: bool) -> ScfMemRefLowerStats {
    let mut stats = ScfMemRefLowerStats::default();
    for func in &mut module.functions {
        let fstats = lower_func_to_scf_memref(func, lift_loops);
        stats.bufferized_slots += fstats.bufferized_slots;
        stats.memref_loads += fstats.memref_loads;
        stats.memref_stores += fstats.memref_stores;
        stats.memref_dims += fstats.memref_dims;
        stats.scf_for_loops += fstats.scf_for_loops;
        stats.lowered_bounds_traps += fstats.lowered_bounds_traps;
    }
    stats
}

fn bufferize_ty(ty: &MlirType) -> MlirType {
    match ty {
        MlirType::TensorDyn(elem) => MlirType::MemRefDyn(elem.clone()),
        other => other.clone(),
    }
}

fn parse_scalar_mlir_ty(s: &str) -> Option<MlirType> {
    match s {
        "i1" => Some(MlirType::I1),
        "i8" => Some(MlirType::I8),
        "i16" => Some(MlirType::I16),
        "i32" => Some(MlirType::I32),
        "i64" => Some(MlirType::I64),
        "f32" => Some(MlirType::F32),
        "f64" => Some(MlirType::F64),
        "index" => Some(MlirType::Index),
        _ => None,
    }
}

struct FreshSsa {
    counter: usize,
}

impl FreshSsa {
    fn new() -> Self {
        Self { counter: 0 }
    }

    fn next(&mut self, prefix: &str) -> MlirValue {
        let id = self.counter;
        self.counter += 1;
        MlirValue(format!("{prefix}{id}"))
    }
}

fn lower_func_to_scf_memref(func: &mut MlirFunc, lift_loops: bool) -> ScfMemRefLowerStats {
    let mut stats = ScfMemRefLowerStats::default();
    if func.blocks.is_empty() {
        return stats;
    }

    let mut fresh = FreshSsa::new();

    // Extract proven length equalities (`a=b`) recorded by `contract_opt`.
    let proven_eq_lens: HashSet<(String, String)> = func
        .attrs
        .iter()
        .find_map(|(k, v)| match v {
            MlirAttr::StrArray(items) if k == "avocet.proven_eq_lens" => Some(items),
            _ => None,
        })
        .map(|items| {
            let mut set = HashSet::new();
            for pair in items {
                if let Some((a, b)) = pair.split_once('=') {
                    set.insert((a.to_string(), b.to_string()));
                    set.insert((b.to_string(), a.to_string()));
                }
            }
            set
        })
        .unwrap_or_default();

    // Map SSA value -> symbolic param name (`%arg0` -> `"a"`).
    let mut ssa_param_name: HashMap<String, String> = HashMap::new();
    for p in &mut func.params {
        p.ty = bufferize_ty(&p.ty);
        if let Some(name) = attr_str(&p.attrs, "avocet.name") {
            ssa_param_name.insert(p.value.0.clone(), name.to_string());
        }
    }
    if let Some(ret) = &mut func.return_ty {
        *ret = bufferize_ty(ret);
    }

    // Phase A: Discover scalar `avocet.alloca` slots eligible for `memref.alloca() : memref<T>`.
    let mut scalar_slots: HashMap<String, MlirType> = HashMap::new();
    for bb in &func.blocks {
        for op in &bb.ops {
            if let MlirOp::AvocetGeneric {
                op_name,
                result: Some((res, _)),
                attrs,
                ..
            } = op
                && op_name == "avocet.alloca"
                && let Some(ty_str) = attr_str(attrs, "ty")
                && let Some(elem_ty) = parse_scalar_mlir_ty(ty_str)
                && elem_ty.is_valid_memref_elem()
            {
                scalar_slots.insert(res.0.clone(), elem_ty);
            }
        }
    }

    // Phase B: Lower each basic block's ops from `avocet` -> `memref` + `scf` + `arith`.
    for bb in &mut func.blocks {
        let mut new_ops = Vec::with_capacity(bb.ops.len() * 2);
        for op in std::mem::take(&mut bb.ops) {
            match op {
                MlirOp::AvocetGeneric {
                    op_name,
                    result: Some((res, _)),
                    attrs,
                    ..
                } if op_name == "avocet.alloca" && scalar_slots.contains_key(&res.0) => {
                    let elem_ty = scalar_slots[&res.0].clone();
                    new_ops.push(MlirOp::MemRefAlloca {
                        result: res,
                        elem_ty,
                    });
                    stats.bufferized_slots += 1;
                    let _ = attrs;
                }
                MlirOp::AvocetGeneric {
                    op_name,
                    result: Some((res, _)),
                    operands,
                    ..
                } if op_name == "avocet.load"
                    && operands.len() == 1
                    && scalar_slots.contains_key(&operands[0].0.0) =>
                {
                    let slot = operands[0].0.clone();
                    let elem_ty = scalar_slots[&slot.0].clone();
                    let memref_ty = MlirType::MemRef0D(Box::new(elem_ty.clone()));
                    new_ops.push(MlirOp::MemRefLoad {
                        result: res,
                        memref: slot,
                        indices: Vec::new(),
                        memref_ty,
                        elem_ty,
                    });
                    stats.memref_loads += 1;
                }
                MlirOp::AvocetGeneric {
                    op_name,
                    result: None,
                    operands,
                    ..
                } if op_name == "avocet.store"
                    && operands.len() == 2
                    && scalar_slots.contains_key(&operands[1].0.0) =>
                {
                    let val = operands[0].0.clone();
                    let slot = operands[1].0.clone();
                    let elem_ty = scalar_slots[&slot.0].clone();
                    let memref_ty = MlirType::MemRef0D(Box::new(elem_ty.clone()));
                    new_ops.push(MlirOp::MemRefStore {
                        value: val,
                        memref: slot,
                        indices: Vec::new(),
                        memref_ty,
                        elem_ty,
                    });
                    stats.memref_stores += 1;
                }
                MlirOp::AvocetGeneric {
                    op_name,
                    result: Some((res, _)),
                    operands,
                    ..
                } if op_name == "avocet.len"
                    && operands.len() == 1
                    && matches!(bufferize_ty(&operands[0].1), MlirType::MemRefDyn(_)) =>
                {
                    let arr = operands[0].0.clone();
                    let arr_ty = bufferize_ty(&operands[0].1);
                    let c0 = fresh.next("c0_");
                    let dim = fresh.next("dim_");
                    new_ops.push(MlirOp::ConstIndex {
                        result: c0.clone(),
                        value: 0,
                    });
                    new_ops.push(MlirOp::MemRefDim {
                        result: dim.clone(),
                        memref: arr,
                        dim_idx: c0,
                        memref_ty: arr_ty,
                    });
                    new_ops.push(MlirOp::IndexCast {
                        result: res,
                        value: dim,
                        from_ty: MlirType::Index,
                        to_ty: MlirType::I64,
                    });
                    stats.memref_dims += 1;
                }
                MlirOp::AvocetGeneric {
                    op_name,
                    result: Some((res, rty)),
                    operands,
                    ..
                } if op_name == "avocet.index_get"
                    && operands.len() == 2
                    && matches!(bufferize_ty(&operands[0].1), MlirType::MemRefDyn(_)) =>
                {
                    let arr = operands[0].0.clone();
                    let arr_ty = bufferize_ty(&operands[0].1);
                    let idx_i64 = operands[1].0.clone();
                    let idx_ty = bufferize_ty(&operands[1].1);
                    let idx_val = if idx_ty == MlirType::Index {
                        idx_i64
                    } else {
                        let cast_v = fresh.next("idx_");
                        new_ops.push(MlirOp::IndexCast {
                            result: cast_v.clone(),
                            value: idx_i64,
                            from_ty: idx_ty,
                            to_ty: MlirType::Index,
                        });
                        cast_v
                    };
                    let elem_ty = match &arr_ty {
                        MlirType::MemRefDyn(e) => e.as_ref().clone(),
                        _ => bufferize_ty(&rty),
                    };
                    new_ops.push(MlirOp::MemRefLoad {
                        result: res,
                        memref: arr,
                        indices: vec![idx_val],
                        memref_ty: arr_ty,
                        elem_ty,
                    });
                    stats.memref_loads += 1;
                }
                MlirOp::AvocetGeneric {
                    op_name,
                    result: None,
                    operands,
                    ..
                } if op_name == "avocet.index_set"
                    && operands.len() == 3
                    && matches!(bufferize_ty(&operands[0].1), MlirType::MemRefDyn(_)) =>
                {
                    let arr = operands[0].0.clone();
                    let arr_ty = bufferize_ty(&operands[0].1);
                    let idx_i64 = operands[1].0.clone();
                    let idx_ty = bufferize_ty(&operands[1].1);
                    let val = operands[2].0.clone();
                    let idx_val = if idx_ty == MlirType::Index {
                        idx_i64
                    } else {
                        let cast_v = fresh.next("idx_");
                        new_ops.push(MlirOp::IndexCast {
                            result: cast_v.clone(),
                            value: idx_i64,
                            from_ty: idx_ty,
                            to_ty: MlirType::Index,
                        });
                        cast_v
                    };
                    let elem_ty = match &arr_ty {
                        MlirType::MemRefDyn(e) => e.as_ref().clone(),
                        _ => bufferize_ty(&operands[2].1),
                    };
                    new_ops.push(MlirOp::MemRefStore {
                        value: val,
                        memref: arr,
                        indices: vec![idx_val],
                        memref_ty: arr_ty,
                        elem_ty,
                    });
                    stats.memref_stores += 1;
                }
                // Any retained (unproven) bounds check lowers to explicit `scf.if` + trap!
                MlirOp::AvocetBoundsCheck {
                    base,
                    base_ty,
                    index,
                    index_ty,
                    ..
                } => {
                    let buf_ty = bufferize_ty(&base_ty);
                    let len_i64 = if matches!(buf_ty, MlirType::MemRefDyn(_)) {
                        let c0_idx = fresh.next("bc_c0_");
                        let dim_v = fresh.next("bc_dim_");
                        let len_v = fresh.next("bc_len_");
                        new_ops.push(MlirOp::ConstIndex {
                            result: c0_idx.clone(),
                            value: 0,
                        });
                        new_ops.push(MlirOp::MemRefDim {
                            result: dim_v.clone(),
                            memref: base,
                            dim_idx: c0_idx,
                            memref_ty: buf_ty,
                        });
                        new_ops.push(MlirOp::IndexCast {
                            result: len_v.clone(),
                            value: dim_v,
                            from_ty: MlirType::Index,
                            to_ty: MlirType::I64,
                        });
                        stats.memref_dims += 1;
                        len_v
                    } else {
                        let len_v = fresh.next("bc_len_");
                        new_ops.push(MlirOp::AvocetGeneric {
                            op_name: "avocet.len".to_string(),
                            result: Some((len_v.clone(), MlirType::I64)),
                            operands: vec![(base, buf_ty)],
                            attrs: Vec::new(),
                        });
                        len_v
                    };
                    let zero = fresh.next("bc_zero_");
                    let lt0 = fresh.next("bc_lt0_");
                    let ge_len = fresh.next("bc_ge_");
                    let oob = fresh.next("bc_oob_");
                    let idx_val = if index_ty == MlirType::I64 {
                        index
                    } else {
                        let cv = fresh.next("bc_idx_");
                        new_ops.push(MlirOp::AvocetGeneric {
                            op_name: "avocet.cast".to_string(),
                            result: Some((cv.clone(), MlirType::I64)),
                            operands: vec![(index, index_ty)],
                            attrs: Vec::new(),
                        });
                        cv
                    };
                    new_ops.push(MlirOp::ConstInt {
                        result: zero.clone(),
                        value: 0,
                        ty: MlirType::I64,
                    });
                    new_ops.push(MlirOp::CmpI {
                        result: lt0.clone(),
                        pred: CmpIPred::Slt,
                        lhs: idx_val.clone(),
                        rhs: zero,
                        ty: MlirType::I64,
                    });
                    new_ops.push(MlirOp::CmpI {
                        result: ge_len.clone(),
                        pred: CmpIPred::Sge,
                        lhs: idx_val,
                        rhs: len_i64,
                        ty: MlirType::I64,
                    });
                    new_ops.push(MlirOp::ArithIntBin {
                        result: oob.clone(),
                        op: ArithIntBinOp::OrI,
                        lhs: lt0,
                        rhs: ge_len,
                        ty: MlirType::I1,
                    });
                    new_ops.push(MlirOp::ScfIf {
                        cond: oob,
                        then_ops: vec![MlirOp::AvocetGeneric {
                            op_name: "avocet.bounds_trap".to_string(),
                            result: None,
                            operands: Vec::new(),
                            attrs: Vec::new(),
                        }],
                        else_ops: Vec::new(),
                    });
                    stats.lowered_bounds_traps += 1;
                }
                // Lower `avocet.par_map` (`std.par.map` / `std.par.zip_map`) into `memref.alloc` + `scf.for`!
                MlirOp::AvocetParMap {
                    result,
                    inputs,
                    result_ty,
                    kernel_desc,
                    kernel_body,
                } => {
                    let buf_ret_ty = bufferize_ty(&result_ty);
                    let elem_ty = match &buf_ret_ty {
                        MlirType::MemRefDyn(e) => e.as_ref().clone(),
                        _ => MlirType::F32,
                    };
                    let buf_inputs: Vec<(MlirValue, MlirType)> = inputs
                        .into_iter()
                        .map(|(v, t)| (v, bufferize_ty(&t)))
                        .collect();
                    let memref_inputs: Vec<(MlirValue, MlirType)> = buf_inputs
                        .iter()
                        .filter(|(_, t)| matches!(t, MlirType::MemRefDyn(_)))
                        .cloned()
                        .collect();

                    if let Some((arr_a, arr_a_ty)) = memref_inputs.first().cloned() {
                        let c0 = fresh.next("par_c0_");
                        let c1 = fresh.next("par_c1_");
                        let len_a = fresh.next("par_len_");
                        new_ops.push(MlirOp::ConstIndex {
                            result: c0.clone(),
                            value: 0,
                        });
                        new_ops.push(MlirOp::ConstIndex {
                            result: c1.clone(),
                            value: 1,
                        });
                        new_ops.push(MlirOp::MemRefDim {
                            result: len_a.clone(),
                            memref: arr_a.clone(),
                            dim_idx: c0.clone(),
                            memref_ty: arr_a_ty.clone(),
                        });
                        stats.memref_dims += 1;
                        new_ops.push(MlirOp::MemRefAlloc {
                            result: result.clone(),
                            size: len_a.clone(),
                            elem_ty: elem_ty.clone(),
                        });

                        let iv = fresh.next("iv_");
                        let mut body_ops = Vec::new();
                        let va = fresh.next("va_");
                        let elem_a_ty = match &arr_a_ty {
                            MlirType::MemRefDyn(e) => e.as_ref().clone(),
                            _ => elem_ty.clone(),
                        };
                        body_ops.push(MlirOp::MemRefLoad {
                            result: va.clone(),
                            memref: arr_a.clone(),
                            indices: vec![iv.clone()],
                            memref_ty: arr_a_ty,
                            elem_ty: elem_a_ty.clone(),
                        });
                        stats.memref_loads += 1;

                        let out_val = if let Some((arr_b, arr_b_ty)) = memref_inputs.get(1).cloned()
                        {
                            // Check if `avocet.assume` proved `a.len == b.len`!
                            let a_name = ssa_param_name.get(&arr_a.0);
                            let b_name = ssa_param_name.get(&arr_b.0);
                            let eq_proven = match (a_name, b_name) {
                                (Some(an), Some(bn)) => {
                                    proven_eq_lens.contains(&(an.clone(), bn.clone()))
                                }
                                _ => false,
                            };
                            if !eq_proven {
                                let len_b = fresh.next("par_len_b_");
                                let oob = fresh.next("par_oob_");
                                body_ops.push(MlirOp::MemRefDim {
                                    result: len_b.clone(),
                                    memref: arr_b.clone(),
                                    dim_idx: c0.clone(),
                                    memref_ty: arr_b_ty.clone(),
                                });
                                body_ops.push(MlirOp::CmpI {
                                    result: oob.clone(),
                                    pred: CmpIPred::Sge,
                                    lhs: iv.clone(),
                                    rhs: len_b,
                                    ty: MlirType::Index,
                                });
                                body_ops.push(MlirOp::ScfIf {
                                    cond: oob,
                                    then_ops: vec![MlirOp::AvocetGeneric {
                                        op_name: "avocet.bounds_trap".to_string(),
                                        result: None,
                                        operands: Vec::new(),
                                        attrs: Vec::new(),
                                    }],
                                    else_ops: Vec::new(),
                                });
                                stats.memref_dims += 1;
                                stats.lowered_bounds_traps += 1;
                            }
                            let vb = fresh.next("vb_");
                            let elem_b_ty = match &arr_b_ty {
                                MlirType::MemRefDyn(e) => e.as_ref().clone(),
                                _ => elem_ty.clone(),
                            };
                            body_ops.push(MlirOp::MemRefLoad {
                                result: vb.clone(),
                                memref: arr_b,
                                indices: vec![iv.clone()],
                                memref_ty: arr_b_ty,
                                elem_ty: elem_b_ty,
                            });
                            stats.memref_loads += 1;
                            let combined = fresh.next("vout_");
                            if matches!(elem_ty, MlirType::F32 | MlirType::F64) {
                                body_ops.push(MlirOp::ArithFloatBin {
                                    result: combined.clone(),
                                    op: ArithFloatBinOp::AddF,
                                    lhs: va,
                                    rhs: vb,
                                    ty: elem_ty.clone(),
                                });
                            } else {
                                body_ops.push(MlirOp::ArithIntBin {
                                    result: combined.clone(),
                                    op: ArithIntBinOp::AddI,
                                    lhs: va,
                                    rhs: vb,
                                    ty: elem_ty.clone(),
                                });
                            }
                            combined
                        } else {
                            let applied = fresh.next("vout_");
                            body_ops.push(MlirOp::AvocetGeneric {
                                op_name: "avocet.kernel_apply".to_string(),
                                result: Some((applied.clone(), elem_ty.clone())),
                                operands: vec![(va, elem_a_ty)],
                                attrs: vec![("kernel".to_string(), MlirAttr::Str(kernel_desc))],
                            });
                            applied
                        };

                        body_ops.push(MlirOp::MemRefStore {
                            value: out_val,
                            memref: result,
                            indices: vec![iv.clone()],
                            memref_ty: buf_ret_ty,
                            elem_ty,
                        });
                        stats.memref_stores += 1;

                        new_ops.push(MlirOp::ScfFor {
                            results: Vec::new(),
                            iv,
                            lower: c0,
                            upper: len_a,
                            step: c1,
                            iter_args: Vec::new(),
                            body_ops,
                            yield_vals: Vec::new(),
                        });
                        stats.scf_for_loops += 1;
                    } else {
                        new_ops.push(MlirOp::AvocetParMap {
                            result,
                            inputs: buf_inputs,
                            result_ty: buf_ret_ty,
                            kernel_desc,
                            kernel_body,
                        });
                    }
                }
                // Lower `avocet.par_reduce` into `scf.for ... iter_args(...) -> (T)`!
                MlirOp::AvocetParReduce {
                    result,
                    input,
                    init,
                    result_ty,
                    op_desc,
                    kernel_body,
                } => {
                    let arr_ty = bufferize_ty(&input.1);
                    let res_ty = bufferize_ty(&result_ty);
                    if let MlirType::MemRefDyn(elem_box) = &arr_ty {
                        let elem_ty = elem_box.as_ref().clone();
                        let c0 = fresh.next("red_c0_");
                        let c1 = fresh.next("red_c1_");
                        let len_a = fresh.next("red_len_");
                        let iv = fresh.next("iv_");
                        let acc_arg = fresh.next("acc_");
                        let elem_v = fresh.next("elem_");
                        let next_acc = fresh.next("next_acc_");
                        new_ops.push(MlirOp::ConstIndex {
                            result: c0.clone(),
                            value: 0,
                        });
                        new_ops.push(MlirOp::ConstIndex {
                            result: c1.clone(),
                            value: 1,
                        });
                        new_ops.push(MlirOp::MemRefDim {
                            result: len_a.clone(),
                            memref: input.0.clone(),
                            dim_idx: c0.clone(),
                            memref_ty: arr_ty.clone(),
                        });
                        stats.memref_dims += 1;

                        let mut body_ops = vec![MlirOp::MemRefLoad {
                            result: elem_v.clone(),
                            memref: input.0,
                            indices: vec![iv.clone()],
                            memref_ty: arr_ty,
                            elem_ty: elem_ty.clone(),
                        }];
                        stats.memref_loads += 1;
                        if matches!(res_ty, MlirType::F32 | MlirType::F64) && elem_ty == res_ty {
                            body_ops.push(MlirOp::ArithFloatBin {
                                result: next_acc.clone(),
                                op: ArithFloatBinOp::AddF,
                                lhs: acc_arg.clone(),
                                rhs: elem_v,
                                ty: res_ty.clone(),
                            });
                        } else if elem_ty == res_ty {
                            body_ops.push(MlirOp::ArithIntBin {
                                result: next_acc.clone(),
                                op: ArithIntBinOp::AddI,
                                lhs: acc_arg.clone(),
                                rhs: elem_v,
                                ty: res_ty.clone(),
                            });
                        } else {
                            body_ops.push(MlirOp::AvocetGeneric {
                                op_name: "avocet.reduce_step".to_string(),
                                result: Some((next_acc.clone(), res_ty.clone())),
                                operands: vec![
                                    (acc_arg.clone(), res_ty.clone()),
                                    (elem_v, elem_ty),
                                ],
                                attrs: vec![("op".to_string(), MlirAttr::Str(op_desc))],
                            });
                        }
                        new_ops.push(MlirOp::ScfFor {
                            results: vec![(result, res_ty.clone())],
                            iv,
                            lower: c0,
                            upper: len_a,
                            step: c1,
                            iter_args: vec![(acc_arg, init.0, res_ty.clone())],
                            body_ops,
                            yield_vals: vec![(next_acc, res_ty)],
                        });
                        stats.scf_for_loops += 1;
                    } else {
                        new_ops.push(MlirOp::AvocetParReduce {
                            result,
                            input: (input.0, arr_ty),
                            init: (init.0, bufferize_ty(&init.1)),
                            result_ty: res_ty,
                            op_desc,
                            kernel_body,
                        });
                    }
                }
                // Bufferize `tensor<?xT>` types on all remaining operations cleanly.
                other => new_ops.push(bufferize_op_types(other)),
            }
        }
        bb.ops = new_ops;
        if let MlirTerminator::Return {
            value: Some((_, ty)),
        } = &mut bb.terminator
        {
            *ty = bufferize_ty(ty);
        }
    }

    // Phase C: Lift canonical counted `while i < upper { ...; i += step }` CFG loops into `scf.for`!
    if lift_loops {
        stats.scf_for_loops += lift_canonical_while_loops(func, &mut fresh);
    }

    stats
}

fn bufferize_op_types(op: MlirOp) -> MlirOp {
    match op {
        MlirOp::FuncCall {
            result,
            callee,
            args,
        } => MlirOp::FuncCall {
            result: result.map(|(v, t)| (v, bufferize_ty(&t))),
            callee,
            args: args
                .into_iter()
                .map(|(v, t)| (v, bufferize_ty(&t)))
                .collect(),
        },
        MlirOp::AvocetDup {
            value,
            ty,
            avocet_ty,
        } => MlirOp::AvocetDup {
            value,
            ty: bufferize_ty(&ty),
            avocet_ty,
        },
        MlirOp::AvocetDrop {
            value,
            ty,
            avocet_ty,
        } => MlirOp::AvocetDrop {
            value,
            ty: bufferize_ty(&ty),
            avocet_ty,
        },
        MlirOp::AvocetDropReuse {
            result,
            value,
            value_ty,
            avocet_ty,
        } => MlirOp::AvocetDropReuse {
            result,
            value,
            value_ty: bufferize_ty(&value_ty),
            avocet_ty,
        },
        MlirOp::AvocetAllocAt {
            result,
            token,
            type_name,
            fields,
            preserved_fields,
            result_ty,
        } => MlirOp::AvocetAllocAt {
            result,
            token,
            type_name,
            fields: fields
                .into_iter()
                .map(|(n, v, t)| (n, v, bufferize_ty(&t)))
                .collect(),
            preserved_fields,
            result_ty: bufferize_ty(&result_ty),
        },
        MlirOp::AvocetPromoteAtomic {
            value,
            ty,
            promote_fn,
        } => MlirOp::AvocetPromoteAtomic {
            value,
            ty: bufferize_ty(&ty),
            promote_fn,
        },
        MlirOp::AvocetTaskScope { result, args } => MlirOp::AvocetTaskScope {
            result: result.map(|(v, t)| (v, bufferize_ty(&t))),
            args: args
                .into_iter()
                .map(|(v, t)| (v, bufferize_ty(&t)))
                .collect(),
        },
        MlirOp::AvocetTaskSpawn { result, args } => MlirOp::AvocetTaskSpawn {
            result,
            args: args
                .into_iter()
                .map(|(v, t)| (v, bufferize_ty(&t)))
                .collect(),
        },
        MlirOp::AvocetGeneric {
            op_name,
            result,
            operands,
            attrs,
        } => MlirOp::AvocetGeneric {
            op_name,
            result: result.map(|(v, t)| (v, bufferize_ty(&t))),
            operands: operands
                .into_iter()
                .map(|(v, t)| (v, bufferize_ty(&t)))
                .collect(),
            attrs,
        },
        other => other,
    }
}

/// Detects canonical single-body counted `while` loops (`preheader -> header(i < ub) -> body(i += k) -> header`,
/// exiting to `exit_bb`) and lifts them into a structured `scf.for` loop in `preheader`!
fn lift_canonical_while_loops(func: &mut MlirFunc, fresh: &mut FreshSsa) -> usize {
    let mut lifted = 0usize;
    while let Some(plan) = find_liftable_while_loop(&func.blocks) {
        apply_while_loop_lift(func, plan, fresh);
        lifted += 1;
    }
    lifted
}

struct WhileLoopPlan {
    preheader_idx: usize,
    header_idx: usize,
    body_idx: usize,
    exit_label: String,
    iv_slot: MlirValue,
    step_const: i64,
    /// Ops in `header` before the `cmpi` that compute the loop upper bound (e.g. `memref.dim`).
    header_bound_ops: Vec<MlirOp>,
    upper_i64: MlirValue,
    /// Index of the trailing `memref.store` (the `i += k` update) to omit from the `scf.for` body.
    iv_store_op_idx: usize,
}

fn find_liftable_while_loop(blocks: &[MlirBlock]) -> Option<WhileLoopPlan> {
    let label_to_idx: HashMap<&str, usize> = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label.as_str(), i))
        .collect();

    // Count incoming edges per block.
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); blocks.len()];
    for (idx, bb) in blocks.iter().enumerate() {
        match &bb.terminator {
            MlirTerminator::Br { target } => {
                if let Some(&t) = label_to_idx.get(target.as_str()) {
                    preds[t].push(idx);
                }
            }
            MlirTerminator::CondBr {
                then_target,
                else_target,
                ..
            } => {
                if let Some(&t) = label_to_idx.get(then_target.as_str()) {
                    preds[t].push(idx);
                }
                if let Some(&t) = label_to_idx.get(else_target.as_str()) {
                    preds[t].push(idx);
                }
            }
            MlirTerminator::Return { .. } => {}
        }
    }

    for (header_idx, header) in blocks.iter().enumerate() {
        if header_idx == 0 || preds[header_idx].len() != 2 {
            continue;
        }
        let MlirTerminator::CondBr {
            cond,
            then_target,
            else_target,
        } = &header.terminator
        else {
            continue;
        };
        let Some(&body_idx) = label_to_idx.get(then_target.as_str()) else {
            continue;
        };
        if body_idx == header_idx || preds[body_idx].as_slice() != [header_idx] {
            continue;
        }
        // Body must unconditionally branch back to `header`.
        if !matches!(
            &blocks[body_idx].terminator,
            MlirTerminator::Br { target } if target == &header.label
        ) {
            continue;
        }
        // Identify the non-body predecessor (`preheader`), which must end with `cf.br ^header`.
        let preheader_idx = if preds[header_idx][0] == body_idx {
            preds[header_idx][1]
        } else if preds[header_idx][1] == body_idx {
            preds[header_idx][0]
        } else {
            continue;
        };
        if !matches!(
            &blocks[preheader_idx].terminator,
            MlirTerminator::Br { target } if target == &header.label
        ) {
            continue;
        }

        // Check header: ends with `%cond = arith.cmpi slt, %iv_val, %upper : i64`
        // where `%iv_val = memref.load %iv_slot[] : memref<i64>`.
        let Some(MlirOp::CmpI {
            result: cmp_res,
            pred: CmpIPred::Slt,
            lhs: iv_loaded,
            rhs: upper_i64,
            ty: MlirType::I64,
        }) = header.ops.last()
        else {
            continue;
        };
        if cmp_res != cond {
            continue;
        }

        // Find the `memref.load %iv_slot[] : memref<i64>` defining `iv_loaded`.
        let mut iv_slot = None;
        let mut header_bound_ops = Vec::new();
        for op in &header.ops[..header.ops.len() - 1] {
            if let MlirOp::MemRefLoad {
                result,
                memref,
                indices,
                elem_ty: MlirType::I64,
                ..
            } = op
                && result == iv_loaded
                && indices.is_empty()
            {
                iv_slot = Some(memref.clone());
                continue;
            }
            header_bound_ops.push(op.clone());
        }
        let Some(iv_slot) = iv_slot else {
            continue;
        };

        // Verify `body` updates `iv_slot` via `i = i + k` (k > 0) exactly once!
        let body = &blocks[body_idx];
        let mut store_indices = Vec::new();
        for (i, op) in body.ops.iter().enumerate() {
            if let MlirOp::MemRefStore {
                memref, indices, ..
            } = op
                && memref == &iv_slot
                && indices.is_empty()
            {
                store_indices.push(i);
            }
        }
        if store_indices.len() != 1 {
            continue;
        }
        let iv_store_op_idx = store_indices[0];
        let MlirOp::MemRefStore {
            value: stored_val, ..
        } = &body.ops[iv_store_op_idx]
        else {
            continue;
        };

        // Confirm `stored_val` is `arith.addi %loaded_i, %c_step` with positive constant `k`.
        let mut consts: HashMap<&str, i64> = HashMap::new();
        let mut iv_loads: HashSet<&str> = HashSet::new();
        let mut step_const = None;
        for op in &body.ops[..iv_store_op_idx] {
            match op {
                MlirOp::ConstInt {
                    result,
                    value,
                    ty: MlirType::I64,
                } => {
                    consts.insert(&result.0, *value);
                }
                MlirOp::MemRefLoad {
                    result,
                    memref,
                    indices,
                    ..
                } if memref == &iv_slot && indices.is_empty() => {
                    iv_loads.insert(&result.0);
                }
                MlirOp::ArithIntBin {
                    result,
                    op: ArithIntBinOp::AddI,
                    lhs,
                    rhs,
                    ty: MlirType::I64,
                } if result == stored_val => {
                    if iv_loads.contains(lhs.0.as_str())
                        && let Some(&k) = consts.get(rhs.0.as_str())
                        && k > 0
                    {
                        step_const = Some(k);
                    } else if iv_loads.contains(rhs.0.as_str())
                        && let Some(&k) = consts.get(lhs.0.as_str())
                        && k > 0
                    {
                        step_const = Some(k);
                    }
                }
                _ => {}
            }
        }
        let Some(step_const) = step_const else {
            continue;
        };

        return Some(WhileLoopPlan {
            preheader_idx,
            header_idx,
            body_idx,
            exit_label: else_target.clone(),
            iv_slot,
            step_const,
            header_bound_ops,
            upper_i64: upper_i64.clone(),
            iv_store_op_idx,
        });
    }

    None
}

fn apply_while_loop_lift(func: &mut MlirFunc, plan: WhileLoopPlan, fresh: &mut FreshSsa) {
    // 1. Load initial value of `iv_slot` in `preheader`, compute upper bound, cast to `index`.
    let lb_i64 = fresh.next("lb_i64_");
    let lb_idx = fresh.next("lb_");
    let ub_idx = fresh.next("ub_");
    let step_idx = fresh.next("step_");
    let iv = fresh.next("iv_");
    let iv_i64 = fresh.next("iv_i64_");

    let mut pre_ops = Vec::new();
    pre_ops.push(MlirOp::MemRefLoad {
        result: lb_i64.clone(),
        memref: plan.iv_slot.clone(),
        indices: Vec::new(),
        memref_ty: MlirType::MemRef0D(Box::new(MlirType::I64)),
        elem_ty: MlirType::I64,
    });
    pre_ops.push(MlirOp::IndexCast {
        result: lb_idx.clone(),
        value: lb_i64,
        from_ty: MlirType::I64,
        to_ty: MlirType::Index,
    });
    pre_ops.extend(plan.header_bound_ops);
    pre_ops.push(MlirOp::IndexCast {
        result: ub_idx.clone(),
        value: plan.upper_i64,
        from_ty: MlirType::I64,
        to_ty: MlirType::Index,
    });
    pre_ops.push(MlirOp::ConstIndex {
        result: step_idx.clone(),
        value: plan.step_const,
    });

    // 2. Build `scf.for` body: synchronize `iv_slot` to current `%iv` at loop body start,
    //    then execute original body ops (omitting the redundant manual `iv_slot` increment store).
    let mut scf_body_ops = Vec::new();
    scf_body_ops.push(MlirOp::IndexCast {
        result: iv_i64.clone(),
        value: iv.clone(),
        from_ty: MlirType::Index,
        to_ty: MlirType::I64,
    });
    scf_body_ops.push(MlirOp::MemRefStore {
        value: iv_i64,
        memref: plan.iv_slot.clone(),
        indices: Vec::new(),
        memref_ty: MlirType::MemRef0D(Box::new(MlirType::I64)),
        elem_ty: MlirType::I64,
    });
    let orig_body_ops = std::mem::take(&mut func.blocks[plan.body_idx].ops);
    for (idx, op) in orig_body_ops.into_iter().enumerate() {
        if idx == plan.iv_store_op_idx {
            continue;
        }
        scf_body_ops.push(op);
    }

    pre_ops.push(MlirOp::ScfFor {
        results: Vec::new(),
        iv,
        lower: lb_idx,
        upper: ub_idx,
        step: step_idx,
        iter_args: Vec::new(),
        body_ops: scf_body_ops,
        yield_vals: Vec::new(),
    });

    // Update preheader to execute `scf.for` and jump directly to `exit_label`.
    func.blocks[plan.preheader_idx].ops.extend(pre_ops);
    func.blocks[plan.preheader_idx].terminator = MlirTerminator::Br {
        target: plan.exit_label,
    };

    // Remove the now-dead `header` and `body` blocks (highest index first!).
    let (hi, lo) = if plan.header_idx > plan.body_idx {
        (plan.header_idx, plan.body_idx)
    } else {
        (plan.body_idx, plan.header_idx)
    };
    func.blocks.remove(hi);
    func.blocks.remove(lo);
}

fn attr_str<'a>(attrs: &'a [(String, MlirAttr)], key: &str) -> Option<&'a str> {
    attrs.iter().find_map(|(k, v)| match v {
        MlirAttr::Str(s) if k == key => Some(s.as_str()),
        _ => None,
    })
}
