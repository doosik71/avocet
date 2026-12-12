//! Avocet MIR → `avocet` MLIR Dialect Lowering Pass (Week 27, RFC-0003 §2–3).
//!
//! Lowers a verified [`MirProgram`] into an SSA-valid [`MlirModule`] combining standard MLIR
//! dialects (`func`, `arith`, `cf`) with the dedicated `avocet` dialect (`avocet.dup`,
//! `avocet.drop`, `avocet.drop_reuse`, `avocet.alloc_at`, `avocet.promote_atomic`,
//! `avocet.assume`, `avocet.assert`, `avocet.par_map`, `avocet.par_reduce`,
//! `avocet.task.scope`, `avocet.task.spawn`).
//!
//! ## SSA Dominance Strategy
//!
//! Locals and temporaries that are assigned more than once or read across basic-block
//! boundaries (e.g. `mut` parameters, loop accumulators, `if`/`match` merge values, `_ret`)
//! receive entry-block `avocet.alloca` slots (`!avocet.ptr`) in `bb0`, guaranteeing strict
//! MLIR SSA dominance across arbitrary CFGs without requiring manual phi-node insertion at
//! the high-level `avocet` dialect stage. Read-only parameters and single-block temporaries
//! use direct SSA values.

use std::collections::{HashMap, HashSet};

use avocet_diag::ByteSpan;
use avocet_hir::{HirLambdaParam, Ty};

/// The 64-bit word of an integer literal (`u64` values above `i64::MAX` as their bit pattern).
fn literal_word(raw: &str) -> i64 {
    avocet_hir::int_literal_value(raw).map_or(0, |v| {
        i64::try_from(v).unwrap_or_else(|_| u64::try_from(v).map_or(0, |u| u as i64))
    })
}
use avocet_mir::{
    BlockId, ContractCheckKind, MirBlock, MirCallee, MirCfgBody, MirExpr, MirExprKind, MirInst,
    MirOperand, MirPlace, MirProgram, MirRvalue, MirStmt, MirTerminator, ParamOwnership,
    PromoteFnSpec, PromoteTypeKind,
};
use avocet_parser::{AssignOp, BinaryOp, UnaryOp};

use crate::dialect::{
    ArithFloatBinOp, ArithIntBinOp, CmpFPred, CmpIPred, MlirAttr, MlirBlock, MlirFunc, MlirModule,
    MlirOp, MlirParam, MlirTerminator, MlirType, MlirValue, ParKernelRegion,
};

/// Options controlling MIR → `avocet` MLIR lowering.
#[derive(Clone, Debug)]
pub struct MlirLowerOptions {
    pub module_name: String,
    pub include_tests: bool,
}

impl Default for MlirLowerOptions {
    fn default() -> Self {
        Self {
            module_name: "avocet_module".to_string(),
            include_tests: false,
        }
    }
}

/// Lowers an Avocet [`MirProgram`] into an [`MlirModule`] in the `avocet` MLIR dialect.
pub fn lower_mir_to_mlir(program: &MirProgram, options: &MlirLowerOptions) -> MlirModule {
    lower_mir(program, options, false)
}

pub(crate) fn lower_mir_for_wasm(program: &MirProgram, options: &MlirLowerOptions) -> MlirModule {
    lower_mir(program, options, true)
}

fn lower_mir(program: &MirProgram, options: &MlirLowerOptions, wasm: bool) -> MlirModule {
    // Index known function return types for typed `func.call` emission.
    let mut fn_ret_tys: HashMap<String, Option<MlirType>> = HashMap::new();
    for f in &program.functions {
        fn_ret_tys.insert(f.cfg.name.clone(), ty_to_mlir_ret(&f.sig.return_type));
    }
    for imp in &program.impls {
        for m in &imp.methods {
            let ret = ty_to_mlir_ret(&m.sig.return_type);
            fn_ret_tys.insert(m.cfg.name.clone(), ret);
        }
    }

    // Struct field types, so `avocet.field_get` results carry the real scalar type.
    let struct_fields: StructFieldTys = program
        .structs
        .iter()
        .chain(
            program
                .imported_structs
                .iter()
                .filter(|s| s.name == "std.io.IoError"),
        )
        .map(|s| {
            let fields = s
                .fields
                .iter()
                .map(|f| (f.name.clone(), f.ty.clone()))
                .collect();
            (s.name.clone(), fields)
        })
        .collect();

    let mut functions = Vec::new();

    for f in &program.functions {
        // Skip uninstantiated generic templates? Keep them lowered with concrete placeholder
        // `!avocet.obj` so generic MLIR inspection also works cleanly.
        functions.push(lower_cfg_body(
            &f.cfg,
            Some(&f.body),
            &fn_ret_tys,
            &struct_fields,
            false,
            wasm,
        ));
    }

    for imp in &program.impls {
        for m in &imp.methods {
            functions.push(lower_cfg_body(
                &m.cfg,
                Some(&m.body),
                &fn_ret_tys,
                &struct_fields,
                false,
                wasm,
            ));
        }
    }

    if options.include_tests {
        for t in &program.tests {
            functions.push(lower_cfg_body(
                &t.cfg,
                Some(&t.body),
                &fn_ret_tys,
                &struct_fields,
                true,
                wasm,
            ));
        }
    }

    // Emit compiler-generated atomic RC object-tree promotion helpers from Week 26.
    for spec in &program.promote_fns {
        functions.push(lower_promote_fn_spec(spec));
    }

    MlirModule {
        name: options.module_name.clone(),
        functions,
    }
}

/// Maps an Avocet HIR/MIR [`Ty`] to its corresponding MLIR value [`MlirType`].
pub fn ty_to_mlir(ty: &Ty) -> MlirType {
    match ty {
        Ty::Bool => MlirType::I1,
        Ty::I8 | Ty::U8 => MlirType::I8,
        Ty::I16 | Ty::U16 => MlirType::I16,
        Ty::I32 | Ty::U32 => MlirType::I32,
        Ty::I64 | Ty::U64 => MlirType::I64,
        Ty::F32 => MlirType::F32,
        Ty::F64 => MlirType::F64,
        Ty::Str => MlirType::AvocetStr,
        Ty::List(inner) => {
            let elem = ty_to_mlir(inner);
            if elem.is_valid_memref_elem() {
                MlirType::TensorDyn(Box::new(elem))
            } else {
                MlirType::AvocetList
            }
        }
        Ty::Named { name, .. } if name == "TaskHandle" => MlirType::AvocetTaskHandle,
        Ty::Named { name, .. } if name == "std.arena.Id" => MlirType::I64,
        Ty::Named { name, .. } if name == "std.time.Duration" || name == "std.time.Instant" => {
            MlirType::I64
        }
        Ty::Unit | Ty::Error => MlirType::I64,
        _ => MlirType::AvocetObj,
    }
}

fn ty_to_mlir_ret(ty: &Ty) -> Option<MlirType> {
    match ty {
        Ty::Unit => None,
        other => Some(ty_to_mlir(other)),
    }
}

/// Struct name -> field name -> field type.
/// Field names and types of each record, in declaration (layout) order.
type StructFieldTys = HashMap<String, Vec<(String, Ty)>>;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
enum SlotKey {
    Local(usize),
    Temp(usize),
    ReturnSlot,
}

struct FnLowerer<'a> {
    wasm: bool,
    wasm_named_receivers: HashMap<String, avocet_hir::LocalId>,
    fn_ret_tys: &'a HashMap<String, Option<MlirType>>,
    struct_fields: &'a StructFieldTys,
    /// Avocet-level types of locals and temps (for struct field projections).
    avo_tys: HashMap<SlotKey, Ty>,
    next_ssa: usize,
    /// Value types for locals and temps.
    local_tys: HashMap<usize, MlirType>,
    temp_tys: HashMap<usize, MlirType>,
    return_ty: Option<MlirType>,
    /// Variables stored in entry-block `avocet.alloca` slots for guaranteed SSA dominance.
    slotted: HashMap<SlotKey, (MlirValue, MlirType)>,
    /// Direct SSA bindings for immutable params & single-block temps.
    direct_ssa: HashMap<SlotKey, (MlirValue, MlirType)>,
    /// Lookup from local variable name -> LocalId index for contract condition lowering.
    name_to_local: HashMap<String, usize>,
    /// Queued `std.par.*` lambda bodies extracted in source order from the structured `MirBlock`.
    par_lambdas: HashMap<ByteSpan, (Vec<HirLambdaParam>, MirExpr)>,
    /// Extra dispatch blocks synthesized for multi-arm `SwitchMatch`.
    extra_blocks: Vec<MlirBlock>,
    /// Kernel constructs of the current `std.par` lambda that have no scalar MLIR lowering yet.
    par_unsupported: Vec<String>,
}

impl<'a> FnLowerer<'a> {
    fn new(
        cfg: &'a MirCfgBody,
        body: Option<&MirBlock>,
        fn_ret_tys: &'a HashMap<String, Option<MlirType>>,
        struct_fields: &'a StructFieldTys,
        wasm: bool,
    ) -> Self {
        let mut local_tys = HashMap::new();
        let mut avo_tys = HashMap::new();
        let mut name_to_local = HashMap::new();
        for p in &cfg.params {
            avo_tys.insert(SlotKey::Local(p.local.0), p.ty.clone());
            local_tys.insert(p.local.0, ty_to_mlir(&p.ty));
            name_to_local.insert(p.name.clone(), p.local.0);
        }
        for l in &cfg.locals {
            avo_tys.insert(SlotKey::Local(l.id.0), l.ty.clone());
            local_tys.insert(l.id.0, ty_to_mlir(&l.ty));
            name_to_local.insert(l.name.clone(), l.id.0);
        }
        let mut temp_tys = HashMap::new();
        for t in &cfg.temps {
            avo_tys.insert(SlotKey::Temp(t.id.0), t.ty.clone());
            temp_tys.insert(t.id.0, ty_to_mlir(&t.ty));
        }

        // A spelling such as `xs.push` can survive CFG lowering without a receiver operand.
        // Use it only for unambiguous local names. Explicit receiver operands carry a LocalId.
        let mut wasm_named_receivers = HashMap::new();
        if wasm {
            let mut ambiguous = HashSet::new();
            for l in &cfg.locals {
                if wasm_named_receivers.insert(l.name.clone(), l.id).is_some() {
                    ambiguous.insert(l.name.as_str());
                }
            }
            wasm_named_receivers.retain(|name, _| !ambiguous.contains(name.as_str()));
        }

        // Determine which locals/temps/ReturnSlot need entry-block `alloca` slots:
        // Any variable written > 1 time, written in a non-entry block (`bb_idx > 0`),
        // or mutable param gets an entry-block slot so every load/store strictly dominates!
        let mut write_counts: HashMap<SlotKey, usize> = HashMap::new();
        let mut written_outside_entry: HashSet<SlotKey> = HashSet::new();
        let mut used_blocks: HashMap<SlotKey, HashSet<usize>> = HashMap::new();
        let mut def_block: HashMap<SlotKey, usize> = HashMap::new();
        let mut reuse_token_temps: HashSet<usize> = HashSet::new();

        for (bb_idx, bb) in cfg.blocks.iter().enumerate() {
            for inst in &bb.insts {
                if wasm
                    && let MirInst::Assign { rvalue, .. } | MirInst::Eval { rvalue, .. } = inst
                    && let MirRvalue::Call { callee, args } = rvalue
                {
                    for arg in args.iter().filter(|arg| arg.pass_by_mut) {
                        if let MirOperand::Place(place) = &arg.operand
                            && let Some(key) = place_root_slot(place)
                        {
                            *write_counts.entry(key).or_insert(0) += 2;
                            used_blocks.entry(key).or_default().insert(bb_idx);
                        }
                    }
                    if let Some((receiver, "push" | "insert" | "set" | "remove" | "clear", _)) =
                        Self::wasm_method(&wasm_named_receivers, callee, args)
                        && let Some(key) = place_root_slot(&receiver)
                    {
                        *write_counts.entry(key).or_insert(0) += 2;
                        used_blocks.entry(key).or_default().insert(bb_idx);
                    }
                }
                match inst {
                    MirInst::Assign { place, rvalue, .. } => {
                        if let Some(k) = place_root_slot(place) {
                            *write_counts.entry(k).or_insert(0) += 1;
                            def_block.entry(k).or_insert(bb_idx);
                            if bb_idx > 0 {
                                written_outside_entry.insert(k);
                            }
                            if matches!(rvalue, MirRvalue::DropReuse { .. })
                                && let SlotKey::Temp(tid) = k
                            {
                                reuse_token_temps.insert(tid);
                            }
                        }
                        collect_rvalue_slot_uses(rvalue, bb_idx, &mut used_blocks);
                    }
                    MirInst::CompoundAssign { place, operand, .. } => {
                        if let Some(k) = place_root_slot(place) {
                            *write_counts.entry(k).or_insert(0) += 2;
                            written_outside_entry.insert(k);
                            used_blocks.entry(k).or_default().insert(bb_idx);
                        }
                        collect_operand_slot_uses(operand, bb_idx, &mut used_blocks);
                    }
                    // Copy-on-write may store a copy back into the place it reads.
                    MirInst::MakeUnique { place, .. } => {
                        if let Some(k) = place_root_slot(place) {
                            *write_counts.entry(k).or_insert(0) += 2;
                            written_outside_entry.insert(k);
                            used_blocks.entry(k).or_default().insert(bb_idx);
                        }
                    }
                    MirInst::Eval { rvalue, .. } => {
                        collect_rvalue_slot_uses(rvalue, bb_idx, &mut used_blocks);
                    }
                    MirInst::Dup { place, .. }
                    | MirInst::Drop { place, .. }
                    | MirInst::PromoteAtomic { place, .. }
                    | MirInst::FfiPin { place, .. }
                    | MirInst::FfiUnpin { place, .. } => {
                        if let Some(k) = place_root_slot(place) {
                            used_blocks.entry(k).or_default().insert(bb_idx);
                        }
                    }
                    MirInst::StorageLive { .. }
                    | MirInst::StorageDead { .. }
                    | MirInst::ContractCheck { .. }
                    | MirInst::DeferCleanup { .. } => {}
                }
            }
            match &bb.terminator {
                MirTerminator::SwitchBool { cond: op, .. }
                | MirTerminator::SwitchTry { scrutinee: op, .. }
                | MirTerminator::SwitchReuse { token: op, .. }
                | MirTerminator::SwitchMatch { scrutinee: op, .. }
                | MirTerminator::Return { value: Some(op) } => {
                    collect_operand_slot_uses(op, bb_idx, &mut used_blocks);
                }
                _ => {}
            }
        }

        // Reuse token temporaries always have MLIR type `!avocet.token`.
        for tid in reuse_token_temps {
            temp_tys.insert(tid, MlirType::AvocetReuseToken);
        }

        let mut needs_slot: HashSet<SlotKey> = HashSet::new();
        for p in &cfg.params {
            let k = SlotKey::Local(p.local.0);
            if p.is_mut
                || write_counts.get(&k).copied().unwrap_or(0) > 0
                || written_outside_entry.contains(&k)
            {
                needs_slot.insert(k);
            }
        }
        for (&k, &count) in &write_counts {
            let crosses_blocks = def_block.get(&k).is_some_and(|&db| {
                used_blocks
                    .get(&k)
                    .is_some_and(|ub| ub.iter().any(|&b| b != db))
            });
            let non_entry_local =
                written_outside_entry.contains(&k) && !matches!(k, SlotKey::Temp(_));
            if count > 1 || crosses_blocks || non_entry_local {
                needs_slot.insert(k);
            }
        }
        // Any variable read in a block where it wasn't defined in bb0 also gets a slot.
        for (&k, ub) in &used_blocks {
            if !def_block.contains_key(&k)
                && !cfg.params.iter().any(|p| SlotKey::Local(p.local.0) == k)
                && !ub.is_empty()
            {
                needs_slot.insert(k);
            }
        }

        let mut par_lambdas = HashMap::new();
        if let Some(mir_body) = body {
            collect_par_lambdas_in_block(mir_body, &mut par_lambdas);
        }

        let return_ty = ty_to_mlir_ret(&cfg.return_type);
        let mut lowerer = Self {
            wasm,
            wasm_named_receivers,
            fn_ret_tys,
            struct_fields,
            avo_tys,
            next_ssa: 0,
            local_tys,
            temp_tys,
            return_ty,
            slotted: HashMap::new(),
            direct_ssa: HashMap::new(),
            name_to_local,
            par_lambdas,
            extra_blocks: Vec::new(),
            par_unsupported: Vec::new(),
        };

        // Pre-reserve slot keys (actual `avocet.alloca` ops are emitted in `bb0` prologue).
        for k in needs_slot {
            let ty = lowerer.slot_ty(k);
            let slot_name = match k {
                SlotKey::Local(id) => format!("slot_l{id}"),
                SlotKey::Temp(id) => format!("slot_t{id}"),
                SlotKey::ReturnSlot => "slot_ret".to_string(),
            };
            lowerer.slotted.insert(k, (MlirValue(slot_name), ty));
        }

        lowerer
    }

    /// Layout attributes of `avocet.make_unique` for a value of type `ty`: its `kind`
    /// (`record`, `tuple`, `list` or `pool`), and for a record or tuple its `words` and the
    /// `heap_mask` of the words that hold heap values (word `i` is bit `i`); for a list whether
    /// its elements are heap values (`elem_rc`).
    fn make_unique_attrs(&self, ty: &Ty) -> Vec<(String, MlirAttr)> {
        let mut attrs = vec![("ty".to_string(), MlirAttr::Str(ty.to_string()))];
        let words: Option<Vec<Ty>> = match ty {
            Ty::Tuple(elems) => Some(elems.clone()),
            Ty::Named { name, .. } => self
                .struct_fields
                .get(name)
                .map(|fields| fields.iter().map(|(_, t)| t.clone()).collect()),
            _ => None,
        };
        let kind = match (ty, &words) {
            (Ty::List(elem), _) => {
                attrs.push((
                    "elem_rc".to_string(),
                    MlirAttr::Bool(avocet_mir::needs_rc(elem)),
                ));
                "list"
            }
            (Ty::Tuple(_), Some(_)) => "tuple",
            (_, Some(_)) => "record",
            _ => "pool",
        };
        if let Some(words) = words {
            let mask = words
                .iter()
                .take(64)
                .enumerate()
                .filter(|(_, t)| avocet_mir::needs_rc(t))
                .fold(0u64, |m, (i, _)| m | (1 << i));
            attrs.push(("words".to_string(), MlirAttr::Int(words.len() as i64)));
            attrs.push(("heap_mask".to_string(), MlirAttr::Int(mask as i64)));
        }
        attrs.push(("kind".to_string(), MlirAttr::Str(kind.to_string())));
        attrs
    }

    fn fresh_val(&mut self) -> MlirValue {
        let id = self.next_ssa;
        self.next_ssa += 1;
        MlirValue(format!("{id}"))
    }

    fn slot_ty(&self, k: SlotKey) -> MlirType {
        match k {
            SlotKey::Local(id) => self.local_tys.get(&id).cloned().unwrap_or(MlirType::I64),
            SlotKey::Temp(id) => self.temp_tys.get(&id).cloned().unwrap_or(MlirType::I64),
            SlotKey::ReturnSlot => self.return_ty.clone().unwrap_or(MlirType::I64),
        }
    }

    fn emit_default_value(&mut self, ty: &MlirType, ops: &mut Vec<MlirOp>) -> MlirValue {
        let res = self.fresh_val();
        match ty {
            MlirType::I1 => ops.push(MlirOp::ConstBool {
                result: res.clone(),
                value: false,
            }),
            MlirType::I8 | MlirType::I16 | MlirType::I32 | MlirType::I64 | MlirType::Index => {
                ops.push(MlirOp::ConstInt {
                    result: res.clone(),
                    value: 0,
                    ty: ty.clone(),
                });
            }
            MlirType::F32 | MlirType::F64 => ops.push(MlirOp::ConstFloat {
                result: res.clone(),
                raw: "0.0".to_string(),
                ty: ty.clone(),
            }),
            other => ops.push(MlirOp::AvocetGeneric {
                op_name: "avocet.zero".to_string(),
                result: Some((res.clone(), other.clone())),
                operands: Vec::new(),
                attrs: Vec::new(),
            }),
        }
        res
    }

    /// Avocet type of a place (`local`, `local.field`, `list[i]`), when statically known.
    fn place_avo_ty(&self, place: &MirPlace) -> Option<Ty> {
        match place {
            MirPlace::Local { id, .. } => self.avo_tys.get(&SlotKey::Local(id.0)).cloned(),
            MirPlace::Temp(t) => self.avo_tys.get(&SlotKey::Temp(t.0)).cloned(),
            MirPlace::ReturnSlot => None,
            MirPlace::Field { base, field } => match self.place_avo_ty(base)? {
                Ty::Named { name, .. } => self
                    .struct_fields
                    .get(&name)?
                    .iter()
                    .find(|(n, _)| n == field)
                    .map(|(_, ty)| ty.clone()),
                _ => None,
            },
            MirPlace::Index { base, .. } => match self.place_avo_ty(base)? {
                Ty::List(inner) => Some(*inner),
                _ => None,
            },
        }
    }

    fn lower_place_read(
        &mut self,
        place: &MirPlace,
        ops: &mut Vec<MlirOp>,
    ) -> (MlirValue, MlirType) {
        match place {
            MirPlace::Local { id, .. } => self.read_slot_key(SlotKey::Local(id.0), ops),
            MirPlace::Temp(t) => self.read_slot_key(SlotKey::Temp(t.0), ops),
            MirPlace::ReturnSlot => self.read_slot_key(SlotKey::ReturnSlot, ops),
            MirPlace::Field { base, field } => {
                let (base_v, base_ty) = self.lower_place_read(base, ops);
                if self.wasm
                    && self
                        .place_avo_ty(base)
                        .is_some_and(|ty| ty.named_type_name() == Some("std.arena.Id"))
                    && matches!(field.as_str(), "index" | "generation")
                {
                    let res = self.fresh_val();
                    ops.push(MlirOp::AvocetGeneric {
                        op_name: "avocet.arena_id_field".into(),
                        result: Some((res.clone(), MlirType::I32)),
                        operands: vec![(base_v, base_ty)],
                        attrs: vec![("field".into(), MlirAttr::Str(field.clone()))],
                    });
                    return (res, MlirType::I32);
                }
                if self.wasm
                    && field == "len"
                    && self
                        .place_avo_ty(base)
                        .is_some_and(|ty| ty.named_type_name() == Some("std.arena.Pool"))
                {
                    let res = self.fresh_val();
                    ops.push(MlirOp::AvocetGeneric {
                        op_name: "avocet.pool.len".into(),
                        result: Some((res.clone(), MlirType::I64)),
                        operands: vec![(base_v, base_ty)],
                        attrs: vec![],
                    });
                    return (res, MlirType::I64);
                }
                let res = self.fresh_val();
                if field == "len"
                    && matches!(
                        base_ty,
                        MlirType::TensorDyn(_)
                            | MlirType::MemRefDyn(_)
                            | MlirType::AvocetList
                            | MlirType::AvocetStr
                    )
                {
                    ops.push(MlirOp::AvocetGeneric {
                        op_name: "avocet.len".to_string(),
                        result: Some((res.clone(), MlirType::I64)),
                        operands: vec![(base_v, base_ty)],
                        attrs: vec![("base".to_string(), MlirAttr::Str(place_symbolic_name(base)))],
                    });
                    return (res, MlirType::I64);
                }
                let field_ty = self
                    .place_avo_ty(place)
                    .map_or(MlirType::I64, |t| ty_to_mlir(&t));
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.field_get".to_string(),
                    result: Some((res.clone(), field_ty.clone())),
                    operands: vec![(base_v, base_ty)],
                    attrs: vec![("field".to_string(), MlirAttr::Str(field.clone()))],
                });
                (res, field_ty)
            }
            MirPlace::Index { base, index } => {
                let (base_v, base_ty) = self.lower_place_read(base, ops);
                let (idx_v, idx_ty) = self.lower_operand(index, ops);
                // Emit explicit `avocet.bounds_check` before every array/list load so Week 28
                // `avocet.assume` range propagation can statically prove and eliminate it.
                ops.push(MlirOp::AvocetBoundsCheck {
                    base: base_v.clone(),
                    base_ty: base_ty.clone(),
                    base_name: place_symbolic_name(base),
                    index: idx_v.clone(),
                    index_ty: idx_ty.clone(),
                    index_name: operand_symbolic_name(index),
                });
                let elem_ty = match &base_ty {
                    MlirType::TensorDyn(inner) | MlirType::MemRefDyn(inner) => {
                        inner.as_ref().clone()
                    }
                    MlirType::AvocetList if self.wasm => self
                        .place_avo_ty(place)
                        .map_or(MlirType::I64, |element| ty_to_mlir(&element)),
                    _ => MlirType::I64,
                };
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.index_get".to_string(),
                    result: Some((res.clone(), elem_ty.clone())),
                    operands: vec![(base_v, base_ty), (idx_v, idx_ty)],
                    attrs: vec![("base".to_string(), MlirAttr::Str(place_symbolic_name(base)))],
                });
                (res, elem_ty)
            }
        }
    }

    fn read_slot_key(&mut self, key: SlotKey, ops: &mut Vec<MlirOp>) -> (MlirValue, MlirType) {
        if let Some((slot_ptr, ty)) = self.slotted.get(&key).cloned() {
            let res = self.fresh_val();
            ops.push(MlirOp::AvocetGeneric {
                op_name: "avocet.load".to_string(),
                result: Some((res.clone(), ty.clone())),
                operands: vec![(slot_ptr, MlirType::AvocetPtr)],
                attrs: Vec::new(),
            });
            return (res, ty);
        }
        if let Some(pair) = self.direct_ssa.get(&key).cloned() {
            return pair;
        }
        let ty = self.slot_ty(key);
        let val = self.emit_default_value(&ty, ops);
        (val, ty)
    }

    fn write_place(
        &mut self,
        place: &MirPlace,
        val: MlirValue,
        val_ty: MlirType,
        ops: &mut Vec<MlirOp>,
    ) {
        match place {
            MirPlace::Local { id, .. } => {
                self.write_slot_key(SlotKey::Local(id.0), val, val_ty, ops)
            }
            MirPlace::Temp(t) => self.write_slot_key(SlotKey::Temp(t.0), val, val_ty, ops),
            MirPlace::ReturnSlot => self.write_slot_key(SlotKey::ReturnSlot, val, val_ty, ops),
            MirPlace::Field { base, field } => {
                let (base_v, base_ty) = self.lower_place_read(base, ops);
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.field_set".to_string(),
                    result: None,
                    operands: vec![(base_v, base_ty), (val, val_ty)],
                    attrs: vec![("field".to_string(), MlirAttr::Str(field.clone()))],
                });
            }
            MirPlace::Index { base, index } => {
                let (base_v, base_ty) = self.lower_place_read(base, ops);
                let (idx_v, idx_ty) = self.lower_operand(index, ops);
                ops.push(MlirOp::AvocetBoundsCheck {
                    base: base_v.clone(),
                    base_ty: base_ty.clone(),
                    base_name: place_symbolic_name(base),
                    index: idx_v.clone(),
                    index_ty: idx_ty.clone(),
                    index_name: operand_symbolic_name(index),
                });
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.index_set".to_string(),
                    result: None,
                    operands: vec![(base_v, base_ty), (idx_v, idx_ty), (val, val_ty)],
                    attrs: vec![("base".to_string(), MlirAttr::Str(place_symbolic_name(base)))],
                });
            }
        }
    }

    fn write_slot_key(
        &mut self,
        key: SlotKey,
        val: MlirValue,
        val_ty: MlirType,
        ops: &mut Vec<MlirOp>,
    ) {
        if let Some((slot_ptr, slot_ty)) = self.slotted.get(&key).cloned() {
            let store_val = self.coerce_type(val, &val_ty, &slot_ty, ops);
            ops.push(MlirOp::AvocetGeneric {
                op_name: "avocet.store".to_string(),
                result: None,
                operands: vec![(store_val, slot_ty), (slot_ptr, MlirType::AvocetPtr)],
                attrs: Vec::new(),
            });
        } else {
            self.direct_ssa.insert(key, (val, val_ty));
        }
    }

    fn coerce_type(
        &mut self,
        val: MlirValue,
        from: &MlirType,
        to: &MlirType,
        ops: &mut Vec<MlirOp>,
    ) -> MlirValue {
        if from == to {
            return val;
        }
        let res = self.fresh_val();
        ops.push(MlirOp::AvocetGeneric {
            op_name: "avocet.cast".to_string(),
            result: Some((res.clone(), to.clone())),
            operands: vec![(val, from.clone())],
            attrs: Vec::new(),
        });
        res
    }

    fn lower_operand(&mut self, op: &MirOperand, ops: &mut Vec<MlirOp>) -> (MlirValue, MlirType) {
        self.lower_typed_operand(op, None, ops)
    }

    fn lower_typed_operand(
        &mut self,
        op: &MirOperand,
        expected: Option<&MlirType>,
        ops: &mut Vec<MlirOp>,
    ) -> (MlirValue, MlirType) {
        match op {
            MirOperand::Place(place) => self.lower_place_read(place, ops),
            MirOperand::ConstInt(raw) => {
                let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
                let v = literal_word(&cleaned);
                let res = self.fresh_val();
                ops.push(MlirOp::ConstInt {
                    result: res.clone(),
                    value: v,
                    ty: MlirType::I64,
                });
                (res, MlirType::I64)
            }
            MirOperand::ConstFloat(raw) => {
                let res = self.fresh_val();
                let ty = if expected == Some(&MlirType::F32) {
                    MlirType::F32
                } else {
                    MlirType::F64
                };
                ops.push(MlirOp::ConstFloat {
                    result: res.clone(),
                    raw: raw.clone(),
                    ty: ty.clone(),
                });
                (res, ty)
            }
            MirOperand::ConstBool(b) => {
                let res = self.fresh_val();
                ops.push(MlirOp::ConstBool {
                    result: res.clone(),
                    value: *b,
                });
                (res, MlirType::I1)
            }
            MirOperand::ConstStr(s) => {
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.const_str".to_string(),
                    result: Some((res.clone(), MlirType::AvocetStr)),
                    operands: Vec::new(),
                    attrs: vec![("value".to_string(), MlirAttr::Str(s.clone()))],
                });
                (res, MlirType::AvocetStr)
            }
            MirOperand::ConstNone => {
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.const_none".to_string(),
                    result: Some((res.clone(), MlirType::AvocetObj)),
                    operands: Vec::new(),
                    attrs: Vec::new(),
                });
                (res, MlirType::AvocetObj)
            }
            MirOperand::ConstUnit => {
                let res = self.fresh_val();
                ops.push(MlirOp::ConstInt {
                    result: res.clone(),
                    value: 0,
                    ty: MlirType::I64,
                });
                (res, MlirType::I64)
            }
            MirOperand::ConstRef(name) => {
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.const_ref".to_string(),
                    result: Some((res.clone(), MlirType::I64)),
                    operands: Vec::new(),
                    attrs: vec![("name".to_string(), MlirAttr::Str(name.clone()))],
                });
                (res, MlirType::I64)
            }
            MirOperand::FnRef { name, .. } => {
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.fn_ref".to_string(),
                    result: Some((res.clone(), MlirType::AvocetPtr)),
                    operands: Vec::new(),
                    attrs: vec![("callee".to_string(), MlirAttr::Str(name.clone()))],
                });
                (res, MlirType::AvocetPtr)
            }
            MirOperand::EnumVariant { name, .. } => {
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.enum_variant".to_string(),
                    result: Some((res.clone(), MlirType::AvocetObj)),
                    operands: Vec::new(),
                    attrs: vec![("variant".to_string(), MlirAttr::Str(name.clone()))],
                });
                (res, MlirType::AvocetObj)
            }
        }
    }

    fn wasm_method<'b>(
        named_receivers: &HashMap<String, avocet_hir::LocalId>,
        callee: &'b str,
        args: &'b [avocet_mir::MirCfgArg],
    ) -> Option<(MirPlace, &'b str, &'b [avocet_mir::MirCfgArg])> {
        let (name, method) = callee.rsplit_once('.')?;
        if name.is_empty() {
            let (first, args) = args.split_first()?;
            let MirOperand::Place(receiver) = &first.operand else {
                return None;
            };
            return Some((receiver.clone(), method, args));
        }
        // A dynamic call such as `entry.points.push(value)` is represented in CFG
        // MIR by its dotted name. Recover the field place for copy-on-write and writeback.
        let mut projections = name.split('.');
        let root = projections.next()?;
        let mut place = if let Some(&id) = named_receivers.get(root) {
            MirPlace::Local {
                id,
                name: root.to_string(),
            }
        } else {
            let id = root.strip_prefix("_t")?.parse().ok()?;
            MirPlace::Temp(avocet_mir::TempId(id))
        };
        for field in projections {
            place = MirPlace::Field {
                base: Box::new(place),
                field: field.to_string(),
            };
        }
        Some((place, method, args))
    }

    fn lower_wasm_mut_arg(
        &mut self,
        arg: &avocet_mir::MirCfgArg,
        ops: &mut Vec<MlirOp>,
    ) -> (MlirValue, MlirType) {
        match &arg.operand {
            MirOperand::Place(MirPlace::Local { id, .. }) => {
                if let Some((slot, _)) = self.slotted.get(&SlotKey::Local(id.0)) {
                    return (slot.clone(), MlirType::AvocetPtr);
                }
            }
            MirOperand::Place(MirPlace::Field { base, field }) => {
                if let Some(ty) = self.place_avo_ty(base) {
                    let parent = self.lower_wasm_make_unique(base, &ty, ops);
                    let res = self.fresh_val();
                    ops.push(MlirOp::AvocetGeneric {
                        op_name: "avocet.borrow_field".into(),
                        result: Some((res.clone(), MlirType::AvocetPtr)),
                        operands: vec![parent],
                        attrs: vec![("field".into(), MlirAttr::Str(field.clone()))],
                    });
                    return (res, MlirType::AvocetPtr);
                }
            }
            MirOperand::Place(MirPlace::Index { base, index }) => {
                if let Some(ty) = self.place_avo_ty(base) {
                    let (list, list_ty) = self.lower_wasm_make_unique(base, &ty, ops);
                    let (index, index_ty) = self.lower_operand(index, ops);
                    ops.push(MlirOp::AvocetBoundsCheck {
                        base: list.clone(),
                        base_ty: list_ty.clone(),
                        base_name: place_symbolic_name(base),
                        index: index.clone(),
                        index_ty: index_ty.clone(),
                        index_name: Some(index.0.clone()),
                    });
                    let res = self.fresh_val();
                    ops.push(MlirOp::AvocetGeneric {
                        op_name: "avocet.borrow_index".into(),
                        result: Some((res.clone(), MlirType::AvocetPtr)),
                        operands: vec![(list, list_ty), (index, index_ty)],
                        attrs: vec![],
                    });
                    return (res, MlirType::AvocetPtr);
                }
            }
            _ => {}
        }
        let res = self.fresh_val();
        ops.push(MlirOp::AvocetGeneric {
            op_name: "avocet.unsupported_mutable_argument".into(),
            result: Some((res.clone(), MlirType::AvocetPtr)),
            operands: vec![],
            attrs: vec![],
        });
        (res, MlirType::AvocetPtr)
    }

    fn lower_wasm_make_unique(
        &mut self,
        receiver: &MirPlace,
        ty: &Ty,
        ops: &mut Vec<MlirOp>,
    ) -> (MlirValue, MlirType) {
        if let MirPlace::Field { base, .. } | MirPlace::Index { base, .. } = receiver
            && let Some(parent_ty) = self.place_avo_ty(base)
        {
            self.lower_wasm_make_unique(base, &parent_ty, ops);
        }
        let (value, val_ty) = self.lower_place_read(receiver, ops);
        let unique = self.fresh_val();
        ops.push(MlirOp::AvocetGeneric {
            op_name: "avocet.make_unique".into(),
            result: Some((unique.clone(), val_ty.clone())),
            operands: vec![(value, val_ty.clone())],
            attrs: self.make_unique_attrs(ty),
        });
        self.write_place(receiver, unique.clone(), val_ty.clone(), ops);
        (unique, val_ty)
    }

    fn lower_rvalue(
        &mut self,
        rvalue: &MirRvalue,
        expected_ty: Option<&MlirType>,
        span: ByteSpan,
        ops: &mut Vec<MlirOp>,
    ) -> (MlirValue, MlirType) {
        match rvalue {
            MirRvalue::Use(op) => self.lower_typed_operand(op, expected_ty, ops),
            MirRvalue::Unary { op, operand } => {
                let (v, ty) = self.lower_operand(operand, ops);
                match op {
                    UnaryOp::Neg => {
                        let zero = self.emit_default_value(&ty, ops);
                        let res = self.fresh_val();
                        if matches!(ty, MlirType::F32 | MlirType::F64) {
                            ops.push(MlirOp::ArithFloatBin {
                                result: res.clone(),
                                op: ArithFloatBinOp::SubF,
                                lhs: zero,
                                rhs: v,
                                ty: ty.clone(),
                            });
                        } else {
                            let ity = ensure_int_ty(&ty);
                            let zv = self.coerce_type(zero, &ty, &ity, ops);
                            let vv = self.coerce_type(v, &ty, &ity, ops);
                            ops.push(MlirOp::ArithIntBin {
                                result: res.clone(),
                                op: ArithIntBinOp::SubI,
                                lhs: zv,
                                rhs: vv,
                                ty: ity.clone(),
                            });
                            return (res, ity);
                        }
                        (res, ty)
                    }
                    UnaryOp::Not => {
                        let b = self.coerce_type(v, &ty, &MlirType::I1, ops);
                        let one = self.fresh_val();
                        ops.push(MlirOp::ConstBool {
                            result: one.clone(),
                            value: true,
                        });
                        let res = self.fresh_val();
                        ops.push(MlirOp::ArithIntBin {
                            result: res.clone(),
                            op: ArithIntBinOp::XorI,
                            lhs: b,
                            rhs: one,
                            ty: MlirType::I1,
                        });
                        (res, MlirType::I1)
                    }
                    UnaryOp::Await => {
                        let out_ty = expected_ty.cloned().unwrap_or(MlirType::AvocetObj);
                        let res = self.fresh_val();
                        ops.push(MlirOp::AvocetGeneric {
                            op_name: "avocet.await".to_string(),
                            result: Some((res.clone(), out_ty.clone())),
                            operands: vec![(v, ty)],
                            attrs: Vec::new(),
                        });
                        (res, out_ty)
                    }
                }
            }
            MirRvalue::Binary { op, left, right } => {
                let (lv, lty) = self.lower_operand(left, ops);
                let (rv, rty) = self.lower_operand(right, ops);
                if self.wasm
                    && matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                    && let Some(ty) = [left, right].into_iter().find_map(|operand| {
                        if let MirOperand::Place(place) = operand {
                            self.place_avo_ty(place).filter(|ty| {
                                matches!(ty, Ty::List(_) | Ty::Optional(_) | Ty::Result { .. })
                            })
                        } else {
                            None
                        }
                    })
                {
                    let res = self.fresh_val();
                    ops.push(MlirOp::AvocetGeneric {
                        op_name: "avocet.wasm_eq".into(),
                        result: Some((res.clone(), MlirType::I1)),
                        operands: vec![(lv, lty), (rv, rty)],
                        attrs: vec![
                            (
                                "type".into(),
                                MlirAttr::Str(
                                    serde_json::to_string(&ty).expect("Ty is serializable"),
                                ),
                            ),
                            ("negate".into(), MlirAttr::Bool(*op == BinaryOp::Ne)),
                        ],
                    });
                    return (res, MlirType::I1);
                }
                self.lower_binop(*op, lv, lty, rv, rty, ops)
            }
            MirRvalue::DropReuse { place, type_name } => {
                let (val, val_ty) = self.lower_place_read(place, ops);
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetDropReuse {
                    result: res.clone(),
                    value: val,
                    value_ty: val_ty,
                    avocet_ty: type_name.clone(),
                });
                (res, MlirType::AvocetReuseToken)
            }
            MirRvalue::AllocAt {
                token,
                type_name,
                fields,
                preserved_fields,
                ..
            } => {
                let tok_val = token.as_ref().map(|t| {
                    let (tv, tty) = self.lower_operand(t, ops);
                    self.coerce_type(tv, &tty, &MlirType::AvocetReuseToken, ops)
                });
                let mut lowered_fields = Vec::with_capacity(fields.len());
                for (fname, fop) in fields {
                    let (fv, fty) = self.lower_operand(fop, ops);
                    lowered_fields.push((fname.clone(), fv, fty));
                }
                let res = self.fresh_val();
                let res_ty = MlirType::AvocetObj;
                ops.push(MlirOp::AvocetAllocAt {
                    result: res.clone(),
                    token: tok_val,
                    type_name: type_name.clone(),
                    fields: lowered_fields,
                    preserved_fields: preserved_fields.clone(),
                    result_ty: res_ty.clone(),
                });
                (res, res_ty)
            }
            MirRvalue::StructInit {
                type_name, fields, ..
            } => {
                let mut operands = Vec::with_capacity(fields.len());
                let mut names = Vec::with_capacity(fields.len());
                for (fname, fop) in fields {
                    names.push(fname.clone());
                    operands.push(self.lower_operand(fop, ops));
                }
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.alloc_struct".to_string(),
                    result: Some((res.clone(), MlirType::AvocetObj)),
                    operands,
                    attrs: vec![
                        ("ty".to_string(), MlirAttr::Str(type_name.clone())),
                        ("fields".to_string(), MlirAttr::StrArray(names)),
                    ],
                });
                (res, MlirType::AvocetObj)
            }
            MirRvalue::StackStructInit {
                type_name, fields, ..
            } => {
                let mut operands = Vec::with_capacity(fields.len());
                let mut names = Vec::with_capacity(fields.len());
                for (fname, fop) in fields {
                    names.push(fname.clone());
                    operands.push(self.lower_operand(fop, ops));
                }
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.stack_struct".to_string(),
                    result: Some((res.clone(), MlirType::AvocetObj)),
                    operands,
                    attrs: vec![
                        ("ty".to_string(), MlirAttr::Str(type_name.clone())),
                        ("fields".to_string(), MlirAttr::StrArray(names)),
                        ("stack_promoted".to_string(), MlirAttr::Bool(true)),
                    ],
                });
                (res, MlirType::AvocetObj)
            }
            MirRvalue::ListInit(elems) => {
                let operands: Vec<_> = elems.iter().map(|e| self.lower_operand(e, ops)).collect();
                let res_ty = expected_ty.cloned().unwrap_or(MlirType::AvocetList);
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.alloc_list".to_string(),
                    result: Some((res.clone(), res_ty.clone())),
                    operands,
                    attrs: Vec::new(),
                });
                (res, res_ty)
            }
            MirRvalue::StackListInit(elems) => {
                let operands: Vec<_> = elems.iter().map(|e| self.lower_operand(e, ops)).collect();
                let res_ty = expected_ty.cloned().unwrap_or(MlirType::AvocetList);
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.stack_list".to_string(),
                    result: Some((res.clone(), res_ty.clone())),
                    operands,
                    attrs: vec![("stack_promoted".to_string(), MlirAttr::Bool(true))],
                });
                (res, res_ty)
            }
            MirRvalue::TupleInit(elems) => {
                let operands: Vec<_> = elems.iter().map(|e| self.lower_operand(e, ops)).collect();
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.tuple".to_string(),
                    result: Some((res.clone(), MlirType::AvocetObj)),
                    operands,
                    attrs: Vec::new(),
                });
                (res, MlirType::AvocetObj)
            }
            MirRvalue::MapInit(entries) => {
                let mut operands = Vec::with_capacity(entries.len() * 2);
                for (k, v) in entries {
                    operands.push(self.lower_operand(k, ops));
                    operands.push(self.lower_operand(v, ops));
                }
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.map".to_string(),
                    result: Some((res.clone(), MlirType::AvocetObj)),
                    operands,
                    attrs: Vec::new(),
                });
                (res, MlirType::AvocetObj)
            }
            MirRvalue::StringInterp {
                parts,
                has_format_spec,
            } => {
                let operands: Vec<_> = parts
                    .iter()
                    .map(|part| {
                        let value = self.lower_operand(part, ops);
                        if self.wasm
                            && let MirOperand::Place(place) = part
                            && self
                                .place_avo_ty(place)
                                .is_some_and(|ty| ty.named_type_name() == Some("std.time.Duration"))
                        {
                            let res = self.fresh_val();
                            ops.push(MlirOp::AvocetGeneric {
                                op_name: "avocet.call_builtin".into(),
                                result: Some((res.clone(), MlirType::AvocetStr)),
                                operands: vec![value],
                                attrs: vec![(
                                    "callee".into(),
                                    MlirAttr::Str("std.time.Duration.to_str".into()),
                                )],
                            });
                            (res, MlirType::AvocetStr)
                        } else {
                            value
                        }
                    })
                    .collect();
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.str_interp".to_string(),
                    result: Some((res.clone(), MlirType::AvocetStr)),
                    operands,
                    attrs: if self.wasm && *has_format_spec {
                        vec![("has_format_spec".into(), MlirAttr::Bool(true))]
                    } else {
                        vec![]
                    },
                });
                (res, MlirType::AvocetStr)
            }
            MirRvalue::Lambda { params } => {
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.closure".to_string(),
                    result: Some((res.clone(), MlirType::AvocetObj)),
                    operands: Vec::new(),
                    attrs: vec![("params".to_string(), MlirAttr::StrArray(params.clone()))],
                });
                (res, MlirType::AvocetObj)
            }
            MirRvalue::OldSnapshot(expr_str) => {
                let res_ty = expected_ty.cloned().unwrap_or(MlirType::I64);
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.old".to_string(),
                    result: Some((res.clone(), res_ty.clone())),
                    operands: Vec::new(),
                    attrs: vec![("expr".to_string(), MlirAttr::Str(expr_str.clone()))],
                });
                (res, res_ty)
            }
            MirRvalue::VariantTag(op) => {
                let (v, ty) = self.lower_operand(op, ops);
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.variant_tag".to_string(),
                    result: Some((res.clone(), MlirType::I64)),
                    operands: vec![(v, ty)],
                    attrs: Vec::new(),
                });
                (res, MlirType::I64)
            }
            MirRvalue::VariantField { operand, index } => {
                let (v, ty) = self.lower_operand(operand, ops);
                let out_ty = expected_ty.cloned().unwrap_or(MlirType::AvocetObj);
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.variant_field".to_string(),
                    result: Some((res.clone(), out_ty.clone())),
                    operands: vec![(v, ty)],
                    attrs: vec![("index".to_string(), MlirAttr::Int(*index as i64))],
                });
                (res, out_ty)
            }
            MirRvalue::UnwrapTry(op) => {
                let (v, ty) = self.lower_operand(op, ops);
                let out_ty = expected_ty.cloned().unwrap_or(MlirType::AvocetObj);
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.unwrap_try".to_string(),
                    result: Some((res.clone(), out_ty.clone())),
                    operands: vec![(v, ty)],
                    attrs: Vec::new(),
                });
                (res, out_ty)
            }
            MirRvalue::PropagateTry(op) => {
                let (v, ty) = self.lower_operand(op, ops);
                let out_ty = self.return_ty.clone().unwrap_or(MlirType::AvocetObj);
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.propagate_try".to_string(),
                    result: Some((res.clone(), out_ty.clone())),
                    operands: vec![(v, ty)],
                    attrs: Vec::new(),
                });
                (res, out_ty)
            }
            MirRvalue::IterNext(op) => {
                let (v, ty) = self.lower_operand(op, ops);
                let out_ty = expected_ty.cloned().unwrap_or(MlirType::I64);
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.iter_next".to_string(),
                    result: Some((res.clone(), out_ty.clone())),
                    operands: vec![(v, ty)],
                    attrs: Vec::new(),
                });
                (res, out_ty)
            }
            MirRvalue::AsyncSpawn(desc) => {
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.async_block".to_string(),
                    result: Some((res.clone(), MlirType::AvocetTaskHandle)),
                    operands: Vec::new(),
                    attrs: vec![("desc".to_string(), MlirAttr::Str(desc.clone()))],
                });
                (res, MlirType::AvocetTaskHandle)
            }
            MirRvalue::Call { callee, args } => {
                if self.wasm
                    && let Some((receiver, method, method_args)) =
                        Self::wasm_method(&self.wasm_named_receivers, callee, args)
                    && let Some(ty) = self.place_avo_ty(&receiver)
                {
                    let system = match (&ty, method) {
                        (Ty::Str, "starts_with" | "contains") => {
                            Some(format!("std.core.string.{method}"))
                        }
                        (Ty::Named { name, .. }, _)
                            if name == "std.time.Duration" || name == "std.time.Instant" =>
                        {
                            Some(format!("{name}.{method}"))
                        }
                        _ => None,
                    };
                    if let Some(system) = system {
                        let mut operands = vec![self.lower_place_read(&receiver, ops)];
                        operands.extend(
                            method_args
                                .iter()
                                .map(|arg| self.lower_operand(&arg.operand, ops)),
                        );
                        let res = self.fresh_val();
                        let ty = expected_ty.cloned().unwrap_or(MlirType::I64);
                        ops.push(MlirOp::AvocetGeneric {
                            op_name: "avocet.call_builtin".into(),
                            result: Some((res.clone(), ty.clone())),
                            operands,
                            attrs: vec![("callee".into(), MlirAttr::Str(system))],
                        });
                        return (res, ty);
                    }
                    if matches!(ty, Ty::List(_) | Ty::Str)
                        && method == "len"
                        && method_args.is_empty()
                    {
                        let input = self.lower_place_read(&receiver, ops);
                        let res = self.fresh_val();
                        ops.push(MlirOp::AvocetGeneric {
                            op_name: "avocet.len".into(),
                            result: Some((res.clone(), MlirType::I64)),
                            operands: vec![input],
                            attrs: vec![],
                        });
                        return (res, MlirType::I64);
                    }
                    if let Ty::List(elem) = &ty
                        && method == "push"
                        && let [arg] = method_args
                    {
                        let value = self.lower_operand(&arg.operand, ops);
                        let list = self.lower_wasm_make_unique(&receiver, &ty, ops);
                        if avocet_mir::needs_rc(elem) {
                            ops.push(MlirOp::AvocetDup {
                                value: value.0.clone(),
                                ty: value.1.clone(),
                                avocet_ty: elem.to_string(),
                            });
                        }
                        ops.push(MlirOp::AvocetGeneric {
                            op_name: "avocet.list_push".into(),
                            result: None,
                            operands: vec![list, value],
                            attrs: vec![],
                        });
                        return (self.emit_default_value(&MlirType::I64, ops), MlirType::I64);
                    }
                    if let Ty::Named {
                        name,
                        args: type_args,
                        ..
                    } = &ty
                        && name == "std.arena.Pool"
                        && let [element] = type_args.as_slice()
                    {
                        let mut operands = method_args
                            .iter()
                            .map(|arg| self.lower_operand(&arg.operand, ops))
                            .collect::<Vec<_>>();
                        let pool = if matches!(method, "insert" | "set" | "remove" | "clear") {
                            self.lower_wasm_make_unique(&receiver, &ty, ops)
                        } else {
                            self.lower_place_read(&receiver, ops)
                        };
                        operands.insert(0, pool);
                        let result_ty = expected_ty.cloned().unwrap_or(MlirType::I64);
                        let res = self.fresh_val();
                        ops.push(MlirOp::AvocetGeneric {
                            op_name: format!("avocet.pool.{method}"),
                            result: Some((res.clone(), result_ty.clone())),
                            operands,
                            attrs: vec![(
                                "elem_rc".into(),
                                MlirAttr::Bool(avocet_mir::needs_rc(element)),
                            )],
                        });
                        return (res, result_ty);
                    }
                }
                let method_target = callee.strip_prefix('.').and_then(|name| {
                    let MirOperand::Place(receiver) = &args.first()?.operand else {
                        return None;
                    };
                    let ty = self.place_avo_ty(receiver)?;
                    Some(format!("{}.{name}", ty.named_type_name()?))
                });
                let callee = method_target.as_ref().unwrap_or(callee);
                let local_call = self.fn_ret_tys.contains_key(callee);
                let lowered_args: Vec<(MlirValue, MlirType)> = args
                    .iter()
                    .map(|a| {
                        if self.wasm && local_call && a.pass_by_mut {
                            self.lower_wasm_mut_arg(a, ops)
                        } else {
                            self.lower_operand(&a.operand, ops)
                        }
                    })
                    .collect();

                // Dedicated `avocet` dialect calls (RFC-0003 §2 & §5.2):
                if callee == "std.par.map" || callee == "std.par.zip_map" {
                    let res_ty = expected_ty
                        .cloned()
                        .unwrap_or_else(|| MlirType::TensorDyn(Box::new(MlirType::F32)));
                    let kernel_body =
                        self.par_lambdas
                            .get(&span)
                            .cloned()
                            .map(|(lparams, lbody)| {
                                self.lower_par_kernel_lambda(&lparams, &lbody, span, ops)
                            });
                    let res = self.fresh_val();
                    ops.push(MlirOp::AvocetParMap {
                        result: res.clone(),
                        inputs: lowered_args,
                        result_ty: res_ty.clone(),
                        kernel_desc: callee.clone(),
                        kernel_body,
                    });
                    return (res, res_ty);
                }
                if callee == "std.par.reduce" {
                    let res_ty = expected_ty.cloned().unwrap_or(MlirType::F32);
                    let input = lowered_args.first().cloned().unwrap_or_else(|| {
                        let z = self.emit_default_value(&MlirType::AvocetList, ops);
                        (z, MlirType::AvocetList)
                    });
                    let init = lowered_args.get(1).cloned().unwrap_or_else(|| {
                        let z = self.emit_default_value(&res_ty, ops);
                        (z, res_ty.clone())
                    });
                    let kernel_body =
                        self.par_lambdas
                            .get(&span)
                            .cloned()
                            .map(|(lparams, lbody)| {
                                self.lower_par_kernel_lambda(&lparams, &lbody, span, ops)
                            });
                    let res = self.fresh_val();
                    ops.push(MlirOp::AvocetParReduce {
                        result: res.clone(),
                        input,
                        init,
                        result_ty: res_ty.clone(),
                        op_desc: callee.clone(),
                        kernel_body,
                    });
                    return (res, res_ty);
                }
                if callee == "task.scope" {
                    let res_ty = expected_ty.cloned().unwrap_or(MlirType::AvocetObj);
                    let res = self.fresh_val();
                    ops.push(MlirOp::AvocetTaskScope {
                        result: Some((res.clone(), res_ty.clone())),
                        args: lowered_args,
                    });
                    return (res, res_ty);
                }
                if callee == ".spawn" || callee.ends_with(".spawn") {
                    let res = self.fresh_val();
                    ops.push(MlirOp::AvocetTaskSpawn {
                        result: res.clone(),
                        args: lowered_args,
                    });
                    return (res, MlirType::AvocetTaskHandle);
                }

                // Known user function in this module -> standard `func.call @callee(...)`
                if let Some(known_ret) = self.fn_ret_tys.get(callee) {
                    match known_ret {
                        Some(rty) => {
                            let res = self.fresh_val();
                            ops.push(MlirOp::FuncCall {
                                result: Some((res.clone(), rty.clone())),
                                callee: callee.clone(),
                                args: lowered_args,
                            });
                            return (res, rty.clone());
                        }
                        None => {
                            ops.push(MlirOp::FuncCall {
                                result: None,
                                callee: callee.clone(),
                                args: lowered_args,
                            });
                            let unit_v = self.emit_default_value(&MlirType::I64, ops);
                            return (unit_v, MlirType::I64);
                        }
                    }
                }

                // External / builtin call (`Ok`, `Err`, `Some`, `print`, `std.*`, casts)
                let res_ty = expected_ty.cloned().unwrap_or(MlirType::AvocetObj);
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.call_builtin".to_string(),
                    result: Some((res.clone(), res_ty.clone())),
                    operands: lowered_args,
                    attrs: vec![("callee".to_string(), MlirAttr::Str(callee.clone()))],
                });
                (res, res_ty)
            }
        }
    }

    fn lower_binop(
        &mut self,
        op: BinaryOp,
        lv: MlirValue,
        lty: MlirType,
        rv: MlirValue,
        rty: MlirType,
        ops: &mut Vec<MlirOp>,
    ) -> (MlirValue, MlirType) {
        let is_float = matches!(lty, MlirType::F32 | MlirType::F64)
            || matches!(rty, MlirType::F32 | MlirType::F64);
        match op {
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                if is_float {
                    let fty = if matches!(lty, MlirType::F32) && matches!(rty, MlirType::F32) {
                        MlirType::F32
                    } else {
                        MlirType::F64
                    };
                    let lhs = self.coerce_type(lv, &lty, &fty, ops);
                    let rhs = self.coerce_type(rv, &rty, &fty, ops);
                    let fop = match op {
                        BinaryOp::Add => ArithFloatBinOp::AddF,
                        BinaryOp::Sub => ArithFloatBinOp::SubF,
                        BinaryOp::Mul => ArithFloatBinOp::MulF,
                        BinaryOp::Div | BinaryOp::Mod => ArithFloatBinOp::DivF,
                        _ => unreachable!(),
                    };
                    let res = self.fresh_val();
                    ops.push(MlirOp::ArithFloatBin {
                        result: res.clone(),
                        op: fop,
                        lhs,
                        rhs,
                        ty: fty.clone(),
                    });
                    (res, fty)
                } else {
                    let ity = ensure_int_ty(&lty);
                    let lhs = self.coerce_type(lv, &lty, &ity, ops);
                    let rhs = self.coerce_type(rv, &rty, &ity, ops);
                    let iop = match op {
                        BinaryOp::Add => ArithIntBinOp::AddI,
                        BinaryOp::Sub => ArithIntBinOp::SubI,
                        BinaryOp::Mul => ArithIntBinOp::MulI,
                        BinaryOp::Div => ArithIntBinOp::DivSI,
                        BinaryOp::Mod => ArithIntBinOp::RemSI,
                        _ => unreachable!(),
                    };
                    let res = self.fresh_val();
                    ops.push(MlirOp::ArithIntBin {
                        result: res.clone(),
                        op: iop,
                        lhs,
                        rhs,
                        ty: ity.clone(),
                    });
                    (res, ity)
                }
            }
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge => {
                let res = self.fresh_val();
                if is_float {
                    let fty = if matches!(lty, MlirType::F32) && matches!(rty, MlirType::F32) {
                        MlirType::F32
                    } else {
                        MlirType::F64
                    };
                    let lhs = self.coerce_type(lv, &lty, &fty, ops);
                    let rhs = self.coerce_type(rv, &rty, &fty, ops);
                    let pred = match op {
                        BinaryOp::Eq => CmpFPred::Oeq,
                        BinaryOp::Ne => CmpFPred::One,
                        BinaryOp::Lt => CmpFPred::Olt,
                        BinaryOp::Le => CmpFPred::Ole,
                        BinaryOp::Gt => CmpFPred::Ogt,
                        BinaryOp::Ge => CmpFPred::Oge,
                        _ => unreachable!(),
                    };
                    ops.push(MlirOp::CmpF {
                        result: res.clone(),
                        pred,
                        lhs,
                        rhs,
                        ty: fty,
                    });
                } else if matches!(
                    lty,
                    MlirType::I1 | MlirType::I8 | MlirType::I16 | MlirType::I32 | MlirType::I64
                ) {
                    let rhs = self.coerce_type(rv, &rty, &lty, ops);
                    let pred = match op {
                        BinaryOp::Eq => CmpIPred::Eq,
                        BinaryOp::Ne => CmpIPred::Ne,
                        BinaryOp::Lt => CmpIPred::Slt,
                        BinaryOp::Le => CmpIPred::Sle,
                        BinaryOp::Gt => CmpIPred::Sgt,
                        BinaryOp::Ge => CmpIPred::Sge,
                        _ => unreachable!(),
                    };
                    ops.push(MlirOp::CmpI {
                        result: res.clone(),
                        pred,
                        lhs: lv,
                        rhs,
                        ty: lty,
                    });
                } else {
                    ops.push(MlirOp::AvocetGeneric {
                        op_name: "avocet.cmp_eq".to_string(),
                        result: Some((res.clone(), MlirType::I1)),
                        operands: vec![(lv, lty), (rv, rty)],
                        attrs: vec![("op".to_string(), MlirAttr::Str(format!("{op:?}")))],
                    });
                }
                (res, MlirType::I1)
            }
            BinaryOp::And | BinaryOp::Or => {
                let lhs = self.coerce_type(lv, &lty, &MlirType::I1, ops);
                let rhs = self.coerce_type(rv, &rty, &MlirType::I1, ops);
                let res = self.fresh_val();
                let iop = if matches!(op, BinaryOp::And) {
                    ArithIntBinOp::AndI
                } else {
                    ArithIntBinOp::OrI
                };
                ops.push(MlirOp::ArithIntBin {
                    result: res.clone(),
                    op: iop,
                    lhs,
                    rhs,
                    ty: MlirType::I1,
                });
                (res, MlirType::I1)
            }
            BinaryOp::Coalesce => {
                let res_ty = rty.clone();
                let lhs = if self.wasm {
                    (lv, lty)
                } else {
                    (self.coerce_type(lv, &lty, &res_ty, ops), res_ty.clone())
                };
                let res = self.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.coalesce".to_string(),
                    result: Some((res.clone(), res_ty.clone())),
                    operands: vec![lhs, (rv, rty)],
                    attrs: Vec::new(),
                });
                (res, res_ty)
            }
        }
    }

    /// Lowers a contract condition string (`amount > 0`, `a.len == b.len`, `balance >= amount`, etc.)
    /// into an `i1` SSA value using concrete `arith.cmpi` when possible, or `avocet.contract_cond`
    /// as a general fallback for compound expressions.
    fn lower_contract_condition(&mut self, expr: &str, ops: &mut Vec<MlirOp>) -> MlirValue {
        let trimmed = expr.trim();
        let cmp_ops = [
            ("==", CmpIPred::Eq),
            ("!=", CmpIPred::Ne),
            (">=", CmpIPred::Sge),
            ("<=", CmpIPred::Sle),
            (">", CmpIPred::Sgt),
            ("<", CmpIPred::Slt),
        ];
        for (sym, pred) in cmp_ops {
            if let Some((lhs_s, rhs_s)) = trimmed.split_once(sym) {
                let lhs_s = lhs_s.trim();
                let rhs_s = rhs_s.trim();
                // Avoid splitting inside compound expressions containing `and`/`or`/`+`/`-`
                if !lhs_s.contains(' ')
                    && !rhs_s.contains(' ')
                    && let Some((lv, lty)) = self.try_lower_simple_contract_atom(lhs_s, ops)
                    && let Some((rv, rty)) = self.try_lower_simple_contract_atom(rhs_s, ops)
                    && matches!(
                        lty,
                        MlirType::I1 | MlirType::I8 | MlirType::I16 | MlirType::I32 | MlirType::I64
                    )
                {
                    let rv_coerced = self.coerce_type(rv, &rty, &lty, ops);
                    let res = self.fresh_val();
                    ops.push(MlirOp::CmpI {
                        result: res.clone(),
                        pred,
                        lhs: lv,
                        rhs: rv_coerced,
                        ty: lty,
                    });
                    return res;
                }
            }
        }

        let res = self.fresh_val();
        ops.push(MlirOp::AvocetGeneric {
            op_name: "avocet.contract_cond".to_string(),
            result: Some((res.clone(), MlirType::I1)),
            operands: Vec::new(),
            attrs: vec![("expr".to_string(), MlirAttr::Str(trimmed.to_string()))],
        });
        res
    }

    fn try_lower_simple_contract_atom(
        &mut self,
        atom: &str,
        ops: &mut Vec<MlirOp>,
    ) -> Option<(MlirValue, MlirType)> {
        // Integer literal
        if let Ok(v) = atom.replace('_', "").parse::<i64>() {
            let res = self.fresh_val();
            ops.push(MlirOp::ConstInt {
                result: res.clone(),
                value: v,
                ty: MlirType::I64,
            });
            return Some((res, MlirType::I64));
        }
        // `var.len`
        if let Some(base_name) = atom.strip_suffix(".len")
            && let Some(&lid) = self.name_to_local.get(base_name)
        {
            let (base_v, base_ty) = self.read_slot_key(SlotKey::Local(lid), ops);
            let res = self.fresh_val();
            ops.push(MlirOp::AvocetGeneric {
                op_name: "avocet.len".to_string(),
                result: Some((res.clone(), MlirType::I64)),
                operands: vec![(base_v, base_ty)],
                attrs: vec![("base".to_string(), MlirAttr::Str(base_name.to_string()))],
            });
            return Some((res, MlirType::I64));
        }
        // `result`
        if atom == "result" && self.return_ty.is_some() {
            return Some(self.read_slot_key(SlotKey::ReturnSlot, ops));
        }
        // Local variable / parameter
        if let Some(&lid) = self.name_to_local.get(atom) {
            return Some(self.read_slot_key(SlotKey::Local(lid), ops));
        }
        None
    }
    /// Lowers a `std.par.*` lambda (`|x, y| alpha * x + y`) into a self-contained
    /// [`ParKernelRegion`] whose captured outer variables are loaded in `outer_ops`.
    fn lower_par_kernel_lambda(
        &mut self,
        lparams: &[HirLambdaParam],
        lbody: &MirExpr,
        span: ByteSpan,
        outer_ops: &mut Vec<MlirOp>,
    ) -> ParKernelRegion {
        let mut param_map: HashMap<usize, (MlirValue, MlirType)> = HashMap::new();
        let mut params = Vec::with_capacity(lparams.len());
        for lp in lparams {
            let mty = ty_to_mlir(&lp.ty);
            let pname = self.fresh_val();
            let pval = MlirValue(format!("{}_{}", lp.name, pname.0));
            param_map.insert(lp.local_id.0, (pval.clone(), mty.clone()));
            params.push((pval, mty));
        }

        self.par_unsupported.clear();
        let mut body_ops = Vec::new();
        let mut captures = Vec::new();
        let mut captured_map: HashMap<usize, (MlirValue, MlirType)> = HashMap::new();
        let (yield_v, yield_ty) = self.lower_par_kernel_expr(
            lbody,
            &param_map,
            &mut captured_map,
            &mut captures,
            outer_ops,
            &mut body_ops,
        );

        let (capture_locals, captures) = captures.into_iter().unzip();
        ParKernelRegion {
            site: Some(span),
            capture_locals,
            params,
            captures,
            body_ops,
            yield_val: Some((yield_v, yield_ty)),
            unsupported: std::mem::take(&mut self.par_unsupported),
        }
    }

    fn lower_par_kernel_expr(
        &mut self,
        expr: &MirExpr,
        param_map: &HashMap<usize, (MlirValue, MlirType)>,
        captured_map: &mut HashMap<usize, (MlirValue, MlirType)>,
        captures: &mut Vec<(usize, (MlirValue, MlirType))>,
        outer_ops: &mut Vec<MlirOp>,
        body_ops: &mut Vec<MlirOp>,
    ) -> (MlirValue, MlirType) {
        let mty = ty_to_mlir(&expr.ty);
        match &expr.kind {
            MirExprKind::Local(lid) => {
                if let Some((v, t)) = param_map.get(&lid.0) {
                    return (v.clone(), t.clone());
                }
                if let Some((v, t)) = captured_map.get(&lid.0) {
                    return (v.clone(), t.clone());
                }
                let (v, t) = self.read_slot_key(SlotKey::Local(lid.0), outer_ops);
                captured_map.insert(lid.0, (v.clone(), t.clone()));
                captures.push((lid.0, (v.clone(), t.clone())));
                (v, t)
            }
            MirExprKind::IntLit(raw) => {
                let v = literal_word(raw);
                let res = self.fresh_val();
                let ty = if matches!(mty, MlirType::F32 | MlirType::F64) {
                    body_ops.push(MlirOp::ConstFloat {
                        result: res.clone(),
                        raw: format!("{v}.0"),
                        ty: mty.clone(),
                    });
                    mty
                } else {
                    body_ops.push(MlirOp::ConstInt {
                        result: res.clone(),
                        value: v,
                        ty: mty.clone(),
                    });
                    mty
                };
                (res, ty)
            }
            MirExprKind::FloatLit(raw) => {
                let res = self.fresh_val();
                let ty = if matches!(mty, MlirType::F32 | MlirType::F64) {
                    mty
                } else {
                    MlirType::F64
                };
                body_ops.push(MlirOp::ConstFloat {
                    result: res.clone(),
                    raw: raw.clone(),
                    ty: ty.clone(),
                });
                (res, ty)
            }
            MirExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => {
                let (ov, oty) = self.lower_par_kernel_expr(
                    operand,
                    param_map,
                    captured_map,
                    captures,
                    outer_ops,
                    body_ops,
                );
                let zero = self.fresh_val();
                let res = self.fresh_val();
                if matches!(oty, MlirType::F32 | MlirType::F64) {
                    body_ops.push(MlirOp::ConstFloat {
                        result: zero.clone(),
                        raw: "0.0".to_string(),
                        ty: oty.clone(),
                    });
                    body_ops.push(MlirOp::ArithFloatBin {
                        result: res.clone(),
                        op: ArithFloatBinOp::SubF,
                        lhs: zero,
                        rhs: ov,
                        ty: oty.clone(),
                    });
                } else {
                    body_ops.push(MlirOp::ConstInt {
                        result: zero.clone(),
                        value: 0,
                        ty: oty.clone(),
                    });
                    body_ops.push(MlirOp::ArithIntBin {
                        result: res.clone(),
                        op: ArithIntBinOp::SubI,
                        lhs: zero,
                        rhs: ov,
                        ty: oty.clone(),
                    });
                }
                (res, oty)
            }
            MirExprKind::Binary { op, left, right } => {
                let (lv, lty) = self.lower_par_kernel_expr(
                    left,
                    param_map,
                    captured_map,
                    captures,
                    outer_ops,
                    body_ops,
                );
                let (rv, rty) = self.lower_par_kernel_expr(
                    right,
                    param_map,
                    captured_map,
                    captures,
                    outer_ops,
                    body_ops,
                );
                let res = self.fresh_val();
                if lty != rty {
                    self.par_unsupported.push("mixed scalar operands".into());
                }
                let cmp = match op {
                    BinaryOp::Eq => Some((CmpIPred::Eq, CmpFPred::Oeq)),
                    BinaryOp::Ne => Some((CmpIPred::Ne, CmpFPred::Une)),
                    BinaryOp::Lt => Some((CmpIPred::Slt, CmpFPred::Olt)),
                    BinaryOp::Le => Some((CmpIPred::Sle, CmpFPred::Ole)),
                    BinaryOp::Gt => Some((CmpIPred::Sgt, CmpFPred::Ogt)),
                    BinaryOp::Ge => Some((CmpIPred::Sge, CmpFPred::Oge)),
                    _ => None,
                };
                if let Some((int, float)) = cmp {
                    body_ops.push(if matches!(lty, MlirType::F32 | MlirType::F64) {
                        MlirOp::CmpF {
                            result: res.clone(),
                            pred: float,
                            lhs: lv,
                            rhs: rv,
                            ty: lty,
                        }
                    } else {
                        MlirOp::CmpI {
                            result: res.clone(),
                            pred: int,
                            lhs: lv,
                            rhs: rv,
                            ty: lty,
                        }
                    });
                    return (res, MlirType::I1);
                }
                let ty = if matches!(lty, MlirType::F32 | MlirType::F64) {
                    let fop = match op {
                        BinaryOp::Add => ArithFloatBinOp::AddF,
                        BinaryOp::Sub => ArithFloatBinOp::SubF,
                        BinaryOp::Mul => ArithFloatBinOp::MulF,
                        BinaryOp::Div => ArithFloatBinOp::DivF,
                        _ => {
                            self.par_unsupported
                                .push(format!("float operator '{op:?}'"));
                            ArithFloatBinOp::AddF
                        }
                    };
                    body_ops.push(MlirOp::ArithFloatBin {
                        result: res.clone(),
                        op: fop,
                        lhs: lv,
                        rhs: rv,
                        ty: lty.clone(),
                    });
                    lty
                } else {
                    let iop = match op {
                        BinaryOp::Add => ArithIntBinOp::AddI,
                        BinaryOp::Sub => ArithIntBinOp::SubI,
                        BinaryOp::Mul => ArithIntBinOp::MulI,
                        BinaryOp::Div => ArithIntBinOp::DivSI,
                        BinaryOp::Mod => ArithIntBinOp::RemSI,
                        _ => {
                            self.par_unsupported
                                .push(format!("integer operator '{op:?}'"));
                            ArithIntBinOp::AddI
                        }
                    };
                    body_ops.push(MlirOp::ArithIntBin {
                        result: res.clone(),
                        op: iop,
                        lhs: lv,
                        rhs: rv,
                        ty: lty.clone(),
                    });
                    lty
                };
                (res, ty)
            }
            MirExprKind::Call {
                callee: MirCallee::BuiltinCast(target_ty),
                args,
            } if args.len() == 1 => {
                let target_mlir = ty_to_mlir(target_ty);
                if matches!(target_mlir, MlirType::F32 | MlirType::F64)
                    && let MirExprKind::FloatLit(raw) = &args[0].expr.kind
                {
                    let res = self.fresh_val();
                    body_ops.push(MlirOp::ConstFloat {
                        result: res.clone(),
                        raw: raw.clone(),
                        ty: target_mlir.clone(),
                    });
                    return (res, target_mlir);
                }
                let (v, vty) = self.lower_par_kernel_expr(
                    &args[0].expr,
                    param_map,
                    captured_map,
                    captures,
                    outer_ops,
                    body_ops,
                );
                let op = match (&vty, &target_mlir) {
                    (MlirType::F32, MlirType::F64) => "arith.extf",
                    (MlirType::F64, MlirType::F32) => "arith.truncf",
                    (MlirType::I32, MlirType::I64) => "arith.extsi",
                    (MlirType::I32 | MlirType::I64, MlirType::F32 | MlirType::F64)
                        if matches!(args[0].expr.ty, Ty::I32 | Ty::I64) =>
                    {
                        "arith.sitofp"
                    }
                    (from, to) if from == to && args[0].expr.ty == *target_ty => return (v, vty),
                    _ => {
                        self.par_unsupported
                            .push(format!("numeric cast from '{vty}' to '{target_mlir}'"));
                        return (v, vty);
                    }
                };
                let res = self.fresh_val();
                body_ops.push(MlirOp::AvocetGeneric {
                    op_name: op.into(),
                    result: Some((res.clone(), target_mlir.clone())),
                    operands: vec![(v, vty)],
                    attrs: Vec::new(),
                });
                (res, target_mlir)
            }
            MirExprKind::If {
                condition,
                then_branch,
                else_branch: Some(else_branch),
            } if then_branch.stmts.is_empty()
                && then_branch
                    .tail_expr
                    .as_deref()
                    .is_some_and(can_speculate_kernel_expr)
                && can_speculate_kernel_expr(else_branch) =>
            {
                let (cond, cond_ty) = self.lower_par_kernel_expr(
                    condition,
                    param_map,
                    captured_map,
                    captures,
                    outer_ops,
                    body_ops,
                );
                let (yes, yes_ty) = self.lower_par_kernel_expr(
                    then_branch.tail_expr.as_deref().unwrap(),
                    param_map,
                    captured_map,
                    captures,
                    outer_ops,
                    body_ops,
                );
                let (no, no_ty) = self.lower_par_kernel_expr(
                    else_branch,
                    param_map,
                    captured_map,
                    captures,
                    outer_ops,
                    body_ops,
                );
                if cond_ty != MlirType::I1 || yes_ty != no_ty {
                    self.par_unsupported
                        .push("incompatible scalar select operands".into());
                }
                let res = self.fresh_val();
                body_ops.push(MlirOp::AvocetGeneric {
                    op_name: "arith.select".into(),
                    result: Some((res.clone(), yes_ty.clone())),
                    operands: vec![(cond, cond_ty), (yes, yes_ty.clone()), (no, no_ty)],
                    attrs: Vec::new(),
                });
                (res, yes_ty)
            }
            MirExprKind::Block(blk) => {
                if !blk.stmts.is_empty() {
                    self.par_unsupported
                        .push("statements in a kernel block".to_string());
                }
                if let Some(tail) = &blk.tail_expr {
                    self.lower_par_kernel_expr(
                        tail,
                        param_map,
                        captured_map,
                        captures,
                        outer_ops,
                        body_ops,
                    )
                } else {
                    let z = self.emit_default_value(&mty, body_ops);
                    (z, mty)
                }
            }
            _ => {
                self.par_unsupported
                    .push(kernel_expr_kind(&expr.kind).to_string());
                let z = self.emit_default_value(&mty, body_ops);
                (z, mty)
            }
        }
    }
}

fn can_speculate_kernel_expr(expr: &MirExpr) -> bool {
    match &expr.kind {
        MirExprKind::Local(_) | MirExprKind::IntLit(_) | MirExprKind::FloatLit(_) => true,
        MirExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => can_speculate_kernel_expr(operand),
        MirExprKind::Binary {
            op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul,
            left,
            right,
        } => can_speculate_kernel_expr(left) && can_speculate_kernel_expr(right),
        MirExprKind::Call {
            callee: MirCallee::BuiltinCast(_),
            args,
        } if args.len() == 1 => can_speculate_kernel_expr(&args[0].expr),
        MirExprKind::Block(block) if block.stmts.is_empty() => block
            .tail_expr
            .as_deref()
            .is_some_and(can_speculate_kernel_expr),
        _ => false,
    }
}

fn collect_par_lambdas_in_block(
    block: &MirBlock,
    out: &mut HashMap<ByteSpan, (Vec<HirLambdaParam>, MirExpr)>,
) {
    for stmt in &block.stmts {
        match stmt {
            MirStmt::Let { value, .. }
            | MirStmt::Assign { value, .. }
            | MirStmt::Defer { body: value, .. }
            | MirStmt::Expr(value) => collect_par_lambdas_in_expr(value, out),
            MirStmt::Return { value: Some(v), .. } => collect_par_lambdas_in_expr(v, out),
            MirStmt::Assert {
                condition, message, ..
            } => {
                collect_par_lambdas_in_expr(condition, out);
                if let Some(m) = message {
                    collect_par_lambdas_in_expr(m, out);
                }
            }
            MirStmt::While {
                condition, body, ..
            } => {
                collect_par_lambdas_in_expr(condition, out);
                collect_par_lambdas_in_block(body, out);
            }
            MirStmt::For { iterable, body, .. } => {
                collect_par_lambdas_in_expr(iterable, out);
                collect_par_lambdas_in_block(body, out);
            }
            MirStmt::Const(_) | MirStmt::Return { value: None, .. } => {}
        }
    }
    if let Some(tail) = &block.tail_expr {
        collect_par_lambdas_in_expr(tail, out);
    }
}

fn collect_par_lambdas_in_expr(
    expr: &MirExpr,
    out: &mut HashMap<ByteSpan, (Vec<HirLambdaParam>, MirExpr)>,
) {
    match &expr.kind {
        MirExprKind::Call { callee, args } => {
            for a in args {
                collect_par_lambdas_in_expr(&a.expr, out);
            }
            if let MirCallee::ImportedFunction { module, name } = callee
                && module == "std.par"
                && matches!(name.as_str(), "map" | "zip_map" | "reduce")
            {
                let lambda_idx = if name == "map" { 1 } else { 2 };
                if let Some(arg) = args.get(lambda_idx)
                    && let MirExprKind::Lambda { params, body } = &arg.expr.kind
                {
                    out.insert(expr.span, (params.clone(), body.as_ref().clone()));
                }
            }
            if let MirCallee::Method { receiver, .. } = callee {
                collect_par_lambdas_in_expr(receiver, out);
            } else if let MirCallee::Dynamic(inner) = callee {
                collect_par_lambdas_in_expr(inner, out);
            }
        }
        MirExprKind::Unary { operand, .. } | MirExprKind::Try(operand) => {
            collect_par_lambdas_in_expr(operand, out);
        }
        MirExprKind::Binary { left, right, .. } => {
            collect_par_lambdas_in_expr(left, out);
            collect_par_lambdas_in_expr(right, out);
        }
        MirExprKind::Field { base, .. } => collect_par_lambdas_in_expr(base, out),
        MirExprKind::Index { base, index } => {
            collect_par_lambdas_in_expr(base, out);
            collect_par_lambdas_in_expr(index, out);
        }
        MirExprKind::Block(blk) => collect_par_lambdas_in_block(blk, out),
        MirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_par_lambdas_in_expr(condition, out);
            collect_par_lambdas_in_block(then_branch, out);
            if let Some(eb) = else_branch {
                collect_par_lambdas_in_expr(eb, out);
            }
        }
        MirExprKind::ListLit(xs) | MirExprKind::TupleLit(xs) => {
            for x in xs {
                collect_par_lambdas_in_expr(x, out);
            }
        }
        MirExprKind::Match { scrutinee, arms } => {
            collect_par_lambdas_in_expr(scrutinee, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_par_lambdas_in_expr(g, out);
                }
                collect_par_lambdas_in_expr(&arm.body, out);
            }
        }
        MirExprKind::StructLit { fields, .. } => {
            for f in fields {
                collect_par_lambdas_in_expr(&f.value, out);
            }
        }
        MirExprKind::Lambda { body, .. } => collect_par_lambdas_in_expr(body, out),
        _ => {}
    }
}

fn lower_cfg_body(
    cfg: &MirCfgBody,
    body: Option<&MirBlock>,
    fn_ret_tys: &HashMap<String, Option<MlirType>>,
    struct_fields: &StructFieldTys,
    is_private: bool,
    wasm: bool,
) -> MlirFunc {
    let mut lowerer = FnLowerer::new(cfg, body, fn_ret_tys, struct_fields, wasm);

    // Build MLIR function parameters carrying MVS ownership & `noalias` attributes.
    let mut params = Vec::with_capacity(cfg.params.len());
    for (idx, p) in cfg.params.iter().enumerate() {
        let arg_val = MlirValue(format!("arg{idx}"));
        let mlir_ty = ty_to_mlir(&p.ty);
        let ownership_str = match p.ownership {
            ParamOwnership::Borrowed => "borrowed",
            ParamOwnership::Owned => "owned",
            ParamOwnership::MutRef => "mut",
        };
        let mut attrs = vec![
            ("avocet.name".to_string(), MlirAttr::Str(p.name.clone())),
            (
                "avocet.ownership".to_string(),
                MlirAttr::Str(ownership_str.to_string()),
            ),
        ];
        if p.ownership == ParamOwnership::MutRef {
            attrs.push(("avocet.noalias".to_string(), MlirAttr::Bool(true)));
        }
        let key = SlotKey::Local(p.local.0);
        let by_ref = wasm && p.ownership == ParamOwnership::MutRef;
        params.push(MlirParam {
            value: arg_val.clone(),
            ty: if by_ref {
                MlirType::AvocetPtr
            } else {
                mlir_ty.clone()
            },
            attrs,
        });
        if by_ref {
            lowerer.slotted.insert(key, (arg_val, mlir_ty));
        } else if !lowerer.slotted.contains_key(&key) {
            lowerer.direct_ssa.insert(key, (arg_val, mlir_ty));
        }
    }

    // Check if any block branches back to `bb0` (if so, prepend a tiny entry trampoline).
    let bb0_has_preds = cfg.blocks.iter().any(|bb| {
        bb.terminator
            .successors()
            .into_iter()
            .any(|succ| succ == BlockId(0))
    });

    // Entry prologue: emit deterministic `avocet.alloca` slots and store slotted parameters.
    let mut entry_prologue: Vec<MlirOp> = Vec::new();
    let mut sorted_slots: Vec<(SlotKey, MlirValue, MlirType)> = lowerer
        .slotted
        .iter()
        .map(|(&k, (v, ty))| (k, v.clone(), ty.clone()))
        .collect();
    sorted_slots.sort_by_key(|(k, _, _)| match *k {
        SlotKey::Local(id) => (0u8, id),
        SlotKey::Temp(id) => (1u8, id),
        SlotKey::ReturnSlot => (2u8, 0),
    });
    for (k, slot_val, ty) in sorted_slots {
        if wasm
            && cfg
                .params
                .iter()
                .any(|p| SlotKey::Local(p.local.0) == k && p.ownership == ParamOwnership::MutRef)
        {
            continue;
        }
        let name = match k {
            SlotKey::Local(id) => cfg
                .locals
                .iter()
                .find(|l| l.id.0 == id)
                .map(|l| l.name.clone())
                .or_else(|| {
                    cfg.params
                        .iter()
                        .find(|p| p.local.0 == id)
                        .map(|p| p.name.clone())
                })
                .unwrap_or_else(|| format!("l{id}")),
            SlotKey::Temp(id) => format!("_t{id}"),
            SlotKey::ReturnSlot => "_ret".to_string(),
        };
        entry_prologue.push(MlirOp::AvocetGeneric {
            op_name: "avocet.alloca".to_string(),
            result: Some((slot_val, MlirType::AvocetPtr)),
            operands: Vec::new(),
            attrs: vec![
                ("name".to_string(), MlirAttr::Str(name)),
                ("ty".to_string(), MlirAttr::Str(ty.to_string())),
            ],
        });
    }
    for (idx, p) in cfg.params.iter().enumerate() {
        if wasm && p.ownership == ParamOwnership::MutRef {
            continue;
        }
        let key = SlotKey::Local(p.local.0);
        if let Some((slot_ptr, slot_ty)) = lowerer.slotted.get(&key).cloned() {
            entry_prologue.push(MlirOp::AvocetGeneric {
                op_name: "avocet.store".to_string(),
                result: None,
                operands: vec![
                    (MlirValue(format!("arg{idx}")), slot_ty),
                    (slot_ptr, MlirType::AvocetPtr),
                ],
                attrs: Vec::new(),
            });
        }
    }

    let mut blocks = Vec::with_capacity(cfg.blocks.len() + 1);
    if bb0_has_preds {
        blocks.push(MlirBlock {
            label: "entry".to_string(),
            ops: std::mem::take(&mut entry_prologue),
            terminator: MlirTerminator::Br {
                target: "bb0".to_string(),
            },
        });
    }

    for (bb_idx, bb) in cfg.blocks.iter().enumerate() {
        let mut ops = if bb_idx == 0 && !bb0_has_preds {
            std::mem::take(&mut entry_prologue)
        } else {
            Vec::new()
        };

        for inst in &bb.insts {
            match inst {
                MirInst::StorageLive { .. } | MirInst::StorageDead { .. } => {}
                MirInst::Assign {
                    place,
                    rvalue,
                    span,
                } => {
                    let expected = place_root_slot(place).map(|k| lowerer.slot_ty(k));
                    let (val, val_ty) =
                        lowerer.lower_rvalue(rvalue, expected.as_ref(), *span, &mut ops);
                    lowerer.write_place(place, val, val_ty, &mut ops);
                }
                MirInst::CompoundAssign {
                    place, op, operand, ..
                } => {
                    let (cur_v, cur_ty) = lowerer.lower_place_read(place, &mut ops);
                    let (rhs_v, rhs_ty) = lowerer.lower_operand(operand, &mut ops);
                    let bin_op = match op {
                        AssignOp::AddAssign => BinaryOp::Add,
                        AssignOp::SubAssign => BinaryOp::Sub,
                        AssignOp::MulAssign => BinaryOp::Mul,
                        AssignOp::DivAssign => BinaryOp::Div,
                        AssignOp::Assign => {
                            lowerer.write_place(place, rhs_v, rhs_ty, &mut ops);
                            continue;
                        }
                    };
                    let (next_v, next_ty) =
                        lowerer.lower_binop(bin_op, cur_v, cur_ty, rhs_v, rhs_ty, &mut ops);
                    lowerer.write_place(place, next_v, next_ty, &mut ops);
                }
                MirInst::ContractCheck {
                    kind,
                    condition,
                    operand,
                    ..
                } => {
                    let cond_v = if wasm && let Some(operand) = operand {
                        let (value, ty) = lowerer.lower_operand(operand, &mut ops);
                        lowerer.coerce_type(value, &ty, &MlirType::I1, &mut ops)
                    } else {
                        lowerer.lower_contract_condition(condition, &mut ops)
                    };
                    match kind {
                        ContractCheckKind::Requires => {
                            ops.push(MlirOp::AvocetAssume {
                                cond: cond_v,
                                contract_kind: "requires".to_string(),
                                expr_text: condition.clone(),
                            });
                        }
                        ContractCheckKind::Ensures => {
                            ops.push(MlirOp::AvocetAssert {
                                cond: cond_v,
                                contract_kind: "ensures".to_string(),
                                expr_text: condition.clone(),
                            });
                        }
                        ContractCheckKind::Invariant { struct_name, phase } => {
                            ops.push(MlirOp::AvocetAssert {
                                cond: cond_v,
                                contract_kind: format!("invariant:{struct_name}@{phase}"),
                                expr_text: condition.clone(),
                            });
                        }
                        ContractCheckKind::Assert => {
                            ops.push(MlirOp::AvocetAssert {
                                cond: cond_v,
                                contract_kind: "assert".to_string(),
                                expr_text: condition.clone(),
                            });
                        }
                    }
                }
                MirInst::DeferCleanup {
                    scope_depth,
                    defer_index,
                    summary,
                    ..
                } => {
                    ops.push(MlirOp::AvocetGeneric {
                        op_name: "avocet.defer_cleanup".to_string(),
                        result: None,
                        operands: Vec::new(),
                        attrs: vec![
                            (
                                "scope_depth".to_string(),
                                MlirAttr::Int(*scope_depth as i64),
                            ),
                            (
                                "defer_index".to_string(),
                                MlirAttr::Int(*defer_index as i64),
                            ),
                            ("summary".to_string(), MlirAttr::Str(summary.clone())),
                        ],
                    });
                }
                MirInst::Eval { rvalue, span } => {
                    let _ = lowerer.lower_rvalue(rvalue, None, *span, &mut ops);
                }
                MirInst::Dup { place, ty } => {
                    let (v, mty) = lowerer.lower_place_read(place, &mut ops);
                    ops.push(MlirOp::AvocetDup {
                        value: v,
                        ty: mty,
                        avocet_ty: ty.to_string(),
                    });
                }
                MirInst::Drop { place, ty } => {
                    let (v, mty) = lowerer.lower_place_read(place, &mut ops);
                    ops.push(MlirOp::AvocetDrop {
                        value: v,
                        ty: mty,
                        avocet_ty: ty.to_string(),
                    });
                }
                // MVS copy-on-write: `avocet.make_unique` yields the object itself when it is
                // unique, or a copy holding its own references to the heap children, which the
                // place then holds.
                MirInst::MakeUnique { place, ty } => {
                    let (v, mty) = lowerer.lower_place_read(place, &mut ops);
                    let attrs = lowerer.make_unique_attrs(ty);
                    let res = lowerer.fresh_val();
                    ops.push(MlirOp::AvocetGeneric {
                        op_name: "avocet.make_unique".to_string(),
                        result: Some((res.clone(), mty.clone())),
                        operands: vec![(v, mty.clone())],
                        attrs,
                    });
                    lowerer.write_place(place, res, mty, &mut ops);
                }
                MirInst::PromoteAtomic {
                    place, promote_fn, ..
                } => {
                    let (v, mty) = lowerer.lower_place_read(place, &mut ops);
                    ops.push(MlirOp::AvocetPromoteAtomic {
                        value: v,
                        ty: mty,
                        promote_fn: promote_fn.clone(),
                    });
                }
                // RFC-0004 rule 1: `avocet.ffi_pin` / `avocet.ffi_unpin` lower to
                // `avocet_pin_enter` / `avocet_pin_exit` runtime calls around the foreign call.
                MirInst::FfiPin { place, callee, .. } | MirInst::FfiUnpin { place, callee, .. } => {
                    let op_name = if matches!(inst, MirInst::FfiPin { .. }) {
                        "avocet.ffi_pin"
                    } else {
                        "avocet.ffi_unpin"
                    };
                    let (v, mty) = lowerer.lower_place_read(place, &mut ops);
                    ops.push(MlirOp::AvocetGeneric {
                        op_name: op_name.to_string(),
                        result: None,
                        operands: vec![(v, mty)],
                        attrs: vec![("callee".to_string(), MlirAttr::Str(callee.clone()))],
                    });
                }
            }
        }

        let terminator = match &bb.terminator {
            MirTerminator::Goto { target } => MlirTerminator::Br {
                target: format!("bb{}", target.0),
            },
            MirTerminator::SwitchBool {
                cond,
                then_bb,
                else_bb,
            } => {
                let (cv, cty) = lowerer.lower_operand(cond, &mut ops);
                let c_bool = lowerer.coerce_type(cv, &cty, &MlirType::I1, &mut ops);
                MlirTerminator::CondBr {
                    cond: c_bool,
                    then_target: format!("bb{}", then_bb.0),
                    else_target: format!("bb{}", else_bb.0),
                }
            }
            MirTerminator::SwitchTry {
                scrutinee,
                ok_bb,
                err_bb,
            } => {
                let (sv, sty) = lowerer.lower_operand(scrutinee, &mut ops);
                let is_ok = lowerer.fresh_val();
                let optional = match scrutinee {
                    MirOperand::Place(place) => {
                        matches!(lowerer.place_avo_ty(place), Some(Ty::Optional(_)))
                    }
                    MirOperand::ConstNone => true,
                    _ => false,
                };
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.try_is_ok".to_string(),
                    result: Some((is_ok.clone(), MlirType::I1)),
                    operands: vec![(sv, sty)],
                    attrs: if wasm {
                        vec![("optional".into(), MlirAttr::Bool(optional))]
                    } else {
                        vec![]
                    },
                });
                MlirTerminator::CondBr {
                    cond: is_ok,
                    then_target: format!("bb{}", ok_bb.0),
                    else_target: format!("bb{}", err_bb.0),
                }
            }
            MirTerminator::SwitchReuse {
                token,
                reuse_bb,
                cow_bb,
            } => {
                let (tv, tty) = lowerer.lower_operand(token, &mut ops);
                let tok = lowerer.coerce_type(tv, &tty, &MlirType::AvocetReuseToken, &mut ops);
                let is_valid = lowerer.fresh_val();
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.token_is_valid".to_string(),
                    result: Some((is_valid.clone(), MlirType::I1)),
                    operands: vec![(tok, MlirType::AvocetReuseToken)],
                    attrs: Vec::new(),
                });
                MlirTerminator::CondBr {
                    cond: is_valid,
                    then_target: format!("bb{}", reuse_bb.0),
                    else_target: format!("bb{}", cow_bb.0),
                }
            }
            MirTerminator::SwitchMatch {
                scrutinee,
                arms,
                otherwise,
            } => lower_switch_match(&mut lowerer, bb_idx, scrutinee, arms, *otherwise, &mut ops),
            MirTerminator::Return { value } => match (&lowerer.return_ty.clone(), value) {
                (Some(rty), Some(op)) => {
                    let (v, vty) = lowerer.lower_operand(op, &mut ops);
                    let rv = lowerer.coerce_type(v, &vty, rty, &mut ops);
                    MlirTerminator::Return {
                        value: Some((rv, rty.clone())),
                    }
                }
                (Some(rty), None) => {
                    let v = lowerer.emit_default_value(rty, &mut ops);
                    MlirTerminator::Return {
                        value: Some((v, rty.clone())),
                    }
                }
                (None, _) => MlirTerminator::Return { value: None },
            },
            MirTerminator::Unreachable => {
                ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.trap".to_string(),
                    result: None,
                    operands: Vec::new(),
                    attrs: vec![(
                        "reason".to_string(),
                        MlirAttr::Str("unreachable".to_string()),
                    )],
                });
                match lowerer.return_ty.clone() {
                    Some(rty) => {
                        let v = lowerer.emit_default_value(&rty, &mut ops);
                        MlirTerminator::Return {
                            value: Some((v, rty)),
                        }
                    }
                    None => MlirTerminator::Return { value: None },
                }
            }
        };

        blocks.push(MlirBlock {
            label: format!("bb{}", bb.id.0),
            ops,
            terminator,
        });
    }

    blocks.extend(lowerer.extra_blocks);

    let mut fn_attrs = vec![(
        "avocet.dialect_version".to_string(),
        MlirAttr::Str("0.1".to_string()),
    )];
    if cfg.elided_rc_pairs > 0 {
        fn_attrs.push((
            "avocet.elided_rc_pairs".to_string(),
            MlirAttr::Int(cfg.elided_rc_pairs as i64),
        ));
    }

    MlirFunc {
        name: cfg.name.clone(),
        is_private,
        params,
        return_ty: lowerer.return_ty,
        attrs: fn_attrs,
        blocks,
    }
}

fn lower_switch_match(
    lowerer: &mut FnLowerer<'_>,
    bb_idx: usize,
    scrutinee: &MirOperand,
    arms: &[(String, BlockId)],
    otherwise: Option<BlockId>,
    ops: &mut Vec<MlirOp>,
) -> MlirTerminator {
    if arms.is_empty() {
        return match otherwise {
            Some(target) => MlirTerminator::Br {
                target: format!("bb{}", target.0),
            },
            None => match lowerer.return_ty.clone() {
                Some(rty) => {
                    let v = lowerer.emit_default_value(&rty, ops);
                    MlirTerminator::Return {
                        value: Some((v, rty)),
                    }
                }
                None => MlirTerminator::Return { value: None },
            },
        };
    }

    if arms.len() == 1 && otherwise.is_none() {
        return MlirTerminator::Br {
            target: format!("bb{}", arms[0].1.0),
        };
    }

    let (scrut_v, scrut_ty) = lowerer.lower_operand(scrutinee, ops);
    let fallback_label = match otherwise {
        Some(target) => format!("bb{}", target.0),
        None => format!("bb{}", arms.last().unwrap().1.0),
    };

    let check_count = if otherwise.is_some() {
        arms.len()
    } else {
        arms.len() - 1
    };

    // Emit the first arm check in the current block, and chain remaining arm checks into
    // synthetic dispatch blocks `bb{bb_idx}_match_{i}`.
    let first_cond = lowerer.fresh_val();
    ops.push(MlirOp::AvocetGeneric {
        op_name: "avocet.match_pattern".to_string(),
        result: Some((first_cond.clone(), MlirType::I1)),
        operands: vec![(scrut_v.clone(), scrut_ty.clone())],
        attrs: vec![("pattern".to_string(), MlirAttr::Str(arms[0].0.clone()))],
    });
    let first_else = if check_count == 1 {
        fallback_label.clone()
    } else {
        format!("bb{bb_idx}_match_1")
    };

    for (i, (pat, target_bb)) in arms.iter().enumerate().take(check_count).skip(1) {
        let mut d_ops = Vec::new();
        let cond = lowerer.fresh_val();
        d_ops.push(MlirOp::AvocetGeneric {
            op_name: "avocet.match_pattern".to_string(),
            result: Some((cond.clone(), MlirType::I1)),
            operands: vec![(scrut_v.clone(), scrut_ty.clone())],
            attrs: vec![("pattern".to_string(), MlirAttr::Str(pat.clone()))],
        });
        let next_else = if i + 1 == check_count {
            fallback_label.clone()
        } else {
            format!("bb{bb_idx}_match_{}", i + 1)
        };
        lowerer.extra_blocks.push(MlirBlock {
            label: format!("bb{bb_idx}_match_{i}"),
            ops: d_ops,
            terminator: MlirTerminator::CondBr {
                cond,
                then_target: format!("bb{}", target_bb.0),
                else_target: next_else,
            },
        });
    }

    MlirTerminator::CondBr {
        cond: first_cond,
        then_target: format!("bb{}", arms[0].1.0),
        else_target: first_else,
    }
}

/// Lowers a Week 26 [`PromoteFnSpec`] into a private MLIR helper function in the `avocet` dialect.
fn lower_promote_fn_spec(spec: &PromoteFnSpec) -> MlirFunc {
    let arg_ty = ty_to_mlir(&spec.target_ty);
    let obj = MlirValue("arg0".to_string());
    let mut ops = Vec::new();

    // Check `kind == 00` and transition `00 -> 01` atomically.
    let did_promote = MlirValue("0".to_string());
    ops.push(MlirOp::AvocetGeneric {
        op_name: "avocet.header_promote_00_to_01".to_string(),
        result: Some((did_promote.clone(), MlirType::I1)),
        operands: vec![(obj.clone(), arg_ty.clone())],
        attrs: vec![("ty".to_string(), MlirAttr::Str(spec.target_ty.to_string()))],
    });

    let mut child_ops = Vec::new();
    let mut next_id = 1usize;
    match &spec.kind {
        PromoteTypeKind::Struct { rc_fields, .. } => {
            for f in rc_fields {
                let child_val = MlirValue(format!("{next_id}"));
                next_id += 1;
                let child_ty = ty_to_mlir(&f.field_ty);
                child_ops.push(MlirOp::AvocetGeneric {
                    op_name: "avocet.field_get".to_string(),
                    result: Some((child_val.clone(), child_ty.clone())),
                    operands: vec![(obj.clone(), arg_ty.clone())],
                    attrs: vec![("field".to_string(), MlirAttr::Str(f.field_name.clone()))],
                });
                child_ops.push(MlirOp::AvocetPromoteAtomic {
                    value: child_val,
                    ty: child_ty,
                    promote_fn: f.child_promote_fn.clone(),
                });
            }
        }
        PromoteTypeKind::List {
            elem_promote_fn: Some(elem_fn),
            ..
        } => {
            child_ops.push(MlirOp::AvocetGeneric {
                op_name: "avocet.promote_list_elems".to_string(),
                result: None,
                operands: vec![(obj.clone(), arg_ty.clone())],
                attrs: vec![(
                    "elem_promote_fn".to_string(),
                    MlirAttr::Str(elem_fn.clone()),
                )],
            });
        }
        PromoteTypeKind::Optional {
            inner_promote_fn, ..
        } => {
            child_ops.push(MlirOp::AvocetGeneric {
                op_name: "avocet.promote_optional_payload".to_string(),
                result: None,
                operands: vec![(obj.clone(), arg_ty.clone())],
                attrs: vec![(
                    "inner_promote_fn".to_string(),
                    MlirAttr::Str(inner_promote_fn.clone()),
                )],
            });
        }
        _ => {}
    }

    let blocks = if child_ops.is_empty() {
        vec![MlirBlock {
            label: "bb0".to_string(),
            ops,
            terminator: MlirTerminator::Return { value: None },
        }]
    } else {
        vec![
            MlirBlock {
                label: "bb0".to_string(),
                ops,
                terminator: MlirTerminator::CondBr {
                    cond: did_promote,
                    then_target: "promote_children".to_string(),
                    else_target: "done".to_string(),
                },
            },
            MlirBlock {
                label: "promote_children".to_string(),
                ops: child_ops,
                terminator: MlirTerminator::Br {
                    target: "done".to_string(),
                },
            },
            MlirBlock {
                label: "done".to_string(),
                ops: Vec::new(),
                terminator: MlirTerminator::Return { value: None },
            },
        ]
    };

    MlirFunc {
        name: spec.fn_name.clone(),
        is_private: true,
        params: vec![MlirParam {
            value: obj,
            ty: arg_ty,
            attrs: vec![(
                "avocet.ownership".to_string(),
                MlirAttr::Str("borrowed".to_string()),
            )],
        }],
        return_ty: None,
        attrs: vec![("avocet.promote_helper".to_string(), MlirAttr::Bool(true))],
        blocks,
    }
}

fn ensure_int_ty(ty: &MlirType) -> MlirType {
    match ty {
        MlirType::I1 | MlirType::I8 | MlirType::I16 | MlirType::I32 | MlirType::I64 => ty.clone(),
        _ => MlirType::I64,
    }
}

fn place_symbolic_name(place: &MirPlace) -> String {
    match place {
        MirPlace::Local { name, .. } => name.clone(),
        MirPlace::Temp(t) => format!("_t{}", t.0),
        MirPlace::ReturnSlot => "_ret".to_string(),
        MirPlace::Field { base, field } => format!("{}.{field}", place_symbolic_name(base)),
        MirPlace::Index { base, .. } => format!("{}[]", place_symbolic_name(base)),
    }
}

fn operand_symbolic_name(op: &MirOperand) -> Option<String> {
    match op {
        MirOperand::Place(p) => Some(place_symbolic_name(p)),
        MirOperand::ConstInt(raw) => Some(raw.chars().filter(|&c| c != '_').collect()),
        _ => None,
    }
}

fn place_root_slot(place: &MirPlace) -> Option<SlotKey> {
    match place {
        MirPlace::Local { id, .. } => Some(SlotKey::Local(id.0)),
        MirPlace::Temp(t) => Some(SlotKey::Temp(t.0)),
        MirPlace::ReturnSlot => Some(SlotKey::ReturnSlot),
        MirPlace::Field { base, .. } | MirPlace::Index { base, .. } => place_root_slot(base),
    }
}

fn collect_operand_slot_uses(
    op: &MirOperand,
    bb_idx: usize,
    used_blocks: &mut HashMap<SlotKey, HashSet<usize>>,
) {
    if let MirOperand::Place(p) = op {
        if let Some(k) = place_root_slot(p) {
            used_blocks.entry(k).or_default().insert(bb_idx);
        }
        if let MirPlace::Index { index, .. } = p {
            collect_operand_slot_uses(index, bb_idx, used_blocks);
        }
    }
}

fn collect_rvalue_slot_uses(
    rvalue: &MirRvalue,
    bb_idx: usize,
    used_blocks: &mut HashMap<SlotKey, HashSet<usize>>,
) {
    match rvalue {
        MirRvalue::Use(op)
        | MirRvalue::Unary { operand: op, .. }
        | MirRvalue::UnwrapTry(op)
        | MirRvalue::PropagateTry(op)
        | MirRvalue::IterNext(op)
        | MirRvalue::VariantTag(op)
        | MirRvalue::VariantField { operand: op, .. } => {
            collect_operand_slot_uses(op, bb_idx, used_blocks)
        }
        MirRvalue::Binary { left, right, .. } => {
            collect_operand_slot_uses(left, bb_idx, used_blocks);
            collect_operand_slot_uses(right, bb_idx, used_blocks);
        }
        MirRvalue::Call { args, .. } => {
            for a in args {
                collect_operand_slot_uses(&a.operand, bb_idx, used_blocks);
            }
        }
        MirRvalue::StructInit { fields, .. } | MirRvalue::StackStructInit { fields, .. } => {
            for (_, op) in fields {
                collect_operand_slot_uses(op, bb_idx, used_blocks);
            }
        }
        MirRvalue::ListInit(ops)
        | MirRvalue::StackListInit(ops)
        | MirRvalue::TupleInit(ops)
        | MirRvalue::StringInterp { parts: ops, .. } => {
            for op in ops {
                collect_operand_slot_uses(op, bb_idx, used_blocks);
            }
        }
        MirRvalue::MapInit(entries) => {
            for (k, v) in entries {
                collect_operand_slot_uses(k, bb_idx, used_blocks);
                collect_operand_slot_uses(v, bb_idx, used_blocks);
            }
        }
        MirRvalue::DropReuse { place, .. } => {
            if let Some(k) = place_root_slot(place) {
                used_blocks.entry(k).or_default().insert(bb_idx);
            }
        }
        MirRvalue::AllocAt { token, fields, .. } => {
            if let Some(tok) = token {
                collect_operand_slot_uses(tok, bb_idx, used_blocks);
            }
            for (_, op) in fields {
                collect_operand_slot_uses(op, bb_idx, used_blocks);
            }
        }
        MirRvalue::Lambda { .. } | MirRvalue::OldSnapshot(_) | MirRvalue::AsyncSpawn(_) => {}
    }
}

/// Short description of a kernel expression kind with no scalar MLIR lowering yet.
fn kernel_expr_kind(kind: &MirExprKind) -> &'static str {
    match kind {
        MirExprKind::If { .. } => "'if' expression",
        MirExprKind::Match { .. } => "'match' expression",
        MirExprKind::Call { .. } => "function call",
        MirExprKind::Field { .. } => "field access",
        MirExprKind::Index { .. } => "indexing",
        MirExprKind::BoolLit(_) => "bool literal",
        MirExprKind::Unary { .. } => "logical 'not'",
        MirExprKind::ConstRef { .. } => "constant reference",
        _ => "unsupported expression",
    }
}
