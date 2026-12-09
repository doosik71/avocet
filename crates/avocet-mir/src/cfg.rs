//! Control-Flow Graph (CFG) representation for Avocet MIR (Week 15).
//!
//! Each function, method, and inline `test` is lowered into a deterministic CFG of
//! basic blocks (`bb0`, `bb1`, ...) with explicit:
//! - `requires` precondition checks and `old(...)` snapshots at entry
//! - `struct invariant` checks at construction, field mutation, and method/function exit
//! - Scoped `defer` LIFO cleanup blocks along every exit path (normal return, block exit,
//!   `if`/`match` branches, loop exits, and `?` early-return propagation)
//! - `ensures` postcondition checks immediately before returning

use std::fmt::{self, Write};

use avocet_diag::ByteSpan;
use avocet_hir::{EnumId, FnId, LocalId, StructId, Ty};
use avocet_parser::{AssignOp, BinaryOp, UnaryOp};
use serde::{Deserialize, Serialize};

/// Identifier of a basic block within a [`MirCfgBody`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BlockId(pub usize);

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bb{}", self.0)
    }
}

/// Identifier of a compiler-generated temporary register within a [`MirCfgBody`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TempId(pub usize);

impl fmt::Display for TempId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "_t{}", self.0)
    }
}

/// Metadata for a temporary value allocated during CFG lowering.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirTempInfo {
    pub id: TempId,
    pub ty: Ty,
    #[serde(default)]
    pub stack_promoted: bool,
}

/// Storage location in CFG MIR.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirPlace {
    Local {
        id: LocalId,
        name: String,
    },
    Temp(TempId),
    Field {
        base: Box<MirPlace>,
        field: String,
    },
    Index {
        base: Box<MirPlace>,
        index: Box<MirOperand>,
    },
    ReturnSlot,
}

impl fmt::Display for MirPlace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MirPlace::Local { name, .. } => write!(f, "{name}"),
            MirPlace::Temp(t) => write!(f, "{t}"),
            MirPlace::Field { base, field } => write!(f, "{base}.{field}"),
            MirPlace::Index { base, index } => write!(f, "{base}[{index}]"),
            MirPlace::ReturnSlot => write!(f, "_ret"),
        }
    }
}

/// Pure operand consumed by a CFG MIR instruction or terminator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirOperand {
    Place(MirPlace),
    ConstInt(String),
    ConstFloat(String),
    ConstStr(String),
    ConstBool(bool),
    ConstNone,
    ConstUnit,
    ConstRef(String),
    FnRef { id: FnId, name: String },
    EnumVariant { enum_id: EnumId, name: String },
}

impl fmt::Display for MirOperand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MirOperand::Place(p) => write!(f, "{p}"),
            MirOperand::ConstInt(v) | MirOperand::ConstFloat(v) => write!(f, "{v}"),
            MirOperand::ConstStr(s) => write!(f, "{s:?}"),
            MirOperand::ConstBool(b) => write!(f, "{b}"),
            MirOperand::ConstNone => write!(f, "none"),
            MirOperand::ConstUnit => write!(f, "()"),
            MirOperand::ConstRef(name) => write!(f, "const({name})"),
            MirOperand::FnRef { name, .. } => write!(f, "fn({name})"),
            MirOperand::EnumVariant { name, .. } => write!(f, "{name}"),
        }
    }
}

/// Call argument in CFG MIR, preserving MVS `mut` passing semantics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirCfgArg {
    pub operand: MirOperand,
    pub pass_by_mut: bool,
}

impl fmt::Display for MirCfgArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.pass_by_mut {
            write!(f, "mut {}", self.operand)
        } else {
            write!(f, "{}", self.operand)
        }
    }
}

/// Right-hand-side computation producing a value in CFG MIR.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirRvalue {
    Use(MirOperand),
    Unary {
        op: UnaryOp,
        operand: MirOperand,
    },
    Binary {
        op: BinaryOp,
        left: MirOperand,
        right: MirOperand,
    },
    Call {
        callee: String,
        args: Vec<MirCfgArg>,
    },
    StructInit {
        struct_id: Option<StructId>,
        type_name: String,
        fields: Vec<(String, MirOperand)>,
    },
    /// Non-escaping struct promoted to the stack frame by Escape Analysis (0 heap alloc, 0 RC).
    StackStructInit {
        struct_id: Option<StructId>,
        type_name: String,
        fields: Vec<(String, MirOperand)>,
    },
    ListInit(Vec<MirOperand>),
    /// Non-escaping small list promoted to the stack frame by Escape Analysis (0 heap alloc, 0 RC).
    StackListInit(Vec<MirOperand>),
    TupleInit(Vec<MirOperand>),
    MapInit(Vec<(MirOperand, MirOperand)>),
    StringInterp {
        parts: Vec<MirOperand>,
        /// Native emitters without format-spec support must keep using tree MIR.
        has_format_spec: bool,
    },
    Lambda {
        params: Vec<String>,
    },
    OldSnapshot(String),
    UnwrapTry(MirOperand),
    PropagateTry(MirOperand),
    /// Discriminant of a non-null tagged box (`Result`: `Ok` 0 / `Err` 1; enum: variant index).
    VariantTag(MirOperand),
    /// Payload slot `index` of a non-null tagged box (`Some`/`Ok`/`Err` use slot 0). The
    /// result borrows from the box; Perceus duplicates it into an RC-managed destination.
    VariantField {
        operand: MirOperand,
        index: usize,
    },
    IterNext(MirOperand),
    AsyncSpawn(String),
    /// Perceus FBIP `drop_reuse(old)` returning a live reuse token (`!= 0`) if `rc == 1 && !pinned`.
    DropReuse {
        place: MirPlace,
        type_name: String,
    },
    /// Perceus FBIP `alloc_at(token, T)`:
    /// - `token: Some(tok)`: In-place Fast Path (`rc == 1`, 0 `malloc`/`free`, skips `preserved_fields`).
    /// - `token: None`: Copy-on-Write Slow Path (`rc > 1` or pinned, allocates fresh `T`).
    AllocAt {
        token: Option<MirOperand>,
        struct_id: Option<StructId>,
        type_name: String,
        fields: Vec<(String, MirOperand)>,
        preserved_fields: Vec<String>,
    },
}

impl fmt::Display for MirRvalue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MirRvalue::Use(op) => write!(f, "{op}"),
            MirRvalue::Unary { op, operand } => write!(f, "{op:?}({operand})"),
            MirRvalue::Binary { op, left, right } => {
                write!(f, "{} {} {}", left, fmt_binop(*op), right)
            }
            MirRvalue::Call { callee, args } => {
                write!(f, "{callee}(")?;
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{a}")?;
                }
                write!(f, ")")
            }
            MirRvalue::StructInit {
                type_name, fields, ..
            } => {
                write!(f, "{type_name} {{ ")?;
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, " }}")
            }
            MirRvalue::StackStructInit {
                type_name, fields, ..
            } => {
                write!(f, "stack {type_name} {{ ")?;
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, " }}")
            }
            MirRvalue::ListInit(elems) => {
                write!(f, "[")?;
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{e}")?;
                }
                write!(f, "]")
            }
            MirRvalue::StackListInit(elems) => {
                write!(f, "stack [")?;
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{e}")?;
                }
                write!(f, "]")
            }
            MirRvalue::TupleInit(elems) => {
                write!(f, "(")?;
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{e}")?;
                }
                write!(f, ")")
            }
            MirRvalue::MapInit(entries) => {
                write!(f, "{{")?;
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
            MirRvalue::StringInterp { parts, .. } => {
                write!(f, "interp(")?;
                for (i, p) in parts.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{p}")?;
                }
                write!(f, ")")
            }
            MirRvalue::Lambda { params } => write!(f, "lambda(|{}| ...)", params.join(", ")),
            MirRvalue::OldSnapshot(expr) => {
                if expr.starts_with("old(") && expr.ends_with(')') {
                    write!(f, "{expr}")
                } else {
                    write!(f, "old({expr})")
                }
            }
            MirRvalue::UnwrapTry(op) => write!(f, "unwrap_try({op})"),
            MirRvalue::VariantTag(op) => write!(f, "variant_tag({op})"),
            MirRvalue::VariantField { operand, index } => {
                write!(f, "variant_field({operand}, {index})")
            }
            MirRvalue::PropagateTry(op) => write!(f, "propagate_try({op})"),
            MirRvalue::IterNext(op) => write!(f, "iter_next({op})"),
            MirRvalue::AsyncSpawn(desc) => write!(f, "async({desc})"),
            MirRvalue::DropReuse { place, .. } => write!(f, "drop_reuse({place})"),
            MirRvalue::AllocAt {
                token,
                type_name,
                fields,
                preserved_fields,
                ..
            } => {
                match token {
                    Some(tok) => write!(f, "alloc_at({tok}, {type_name} {{ ")?,
                    None => write!(f, "alloc_at(cow, {type_name} {{ ")?,
                }
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                if !preserved_fields.is_empty() {
                    if !fields.is_empty() {
                        write!(f, " ")?;
                    }
                    write!(f, "/* preserved: {} */", preserved_fields.join(", "))?;
                }
                write!(f, " }})")
            }
        }
    }
}

/// Kind of runtime contract / invariant check embedded in CFG MIR.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContractCheckKind {
    Requires,
    Ensures,
    Invariant {
        struct_name: String,
        phase: InvariantPhase,
    },
    Assert,
}

/// Program point where a struct `invariant` is verified.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InvariantPhase {
    Construct,
    Entry,
    FieldAssign,
    Exit,
}

impl fmt::Display for InvariantPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InvariantPhase::Construct => write!(f, "construct"),
            InvariantPhase::Entry => write!(f, "entry"),
            InvariantPhase::FieldAssign => write!(f, "field_assign"),
            InvariantPhase::Exit => write!(f, "exit"),
        }
    }
}

/// A single straight-line instruction inside a [`BasicBlock`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirInst {
    StorageLive {
        local: LocalId,
        name: String,
    },
    StorageDead {
        local: LocalId,
        name: String,
    },
    Assign {
        place: MirPlace,
        rvalue: MirRvalue,
        span: ByteSpan,
    },
    CompoundAssign {
        place: MirPlace,
        op: AssignOp,
        operand: MirOperand,
        span: ByteSpan,
    },
    ContractCheck {
        kind: ContractCheckKind,
        condition: String,
        target: Option<String>,
        /// For `assert`: the lowered condition and the literal message, if any. Other contract
        /// kinds keep only the source text in `condition`.
        #[serde(default)]
        operand: Option<MirOperand>,
        #[serde(default)]
        message: Option<String>,
        /// For a `field_assign` invariant: the assignment target, whose span names the trap
        /// site. `operand` then holds the record whose field changed.
        #[serde(default)]
        site: Option<ByteSpan>,
        span: ByteSpan,
    },
    /// Marks execution of a registered `defer` cleanup entry (emitted in LIFO order).
    DeferCleanup {
        scope_depth: usize,
        defer_index: usize,
        summary: String,
        span: ByteSpan,
    },
    Eval {
        rvalue: MirRvalue,
        span: ByteSpan,
    },
    /// Perceus reference-count increment (`dup`) inserted on shared/escaping RC values.
    Dup {
        place: MirPlace,
        ty: Ty,
    },
    /// Perceus exact-liveness reference-count decrement/free (`drop`) inserted right after last use.
    Drop {
        place: MirPlace,
        ty: Ty,
    },
    /// MVS copy-on-write before an in-place update (`uniqueness.rs`): if the record, tuple or
    /// list in `place` is shared, `place` takes a copy of its own (holding a reference to each
    /// child) and releases the shared object. A unique object is left as it is.
    MakeUnique {
        place: MirPlace,
        ty: Ty,
    },
    /// Thread-boundary atomic RC promotion (`kind = 00 -> 01`, RFC-0001 §4.2) inserted right
    /// before `task.scope` / `s.spawn` / `task.timeout` for captured RC-managed object trees.
    PromoteAtomic {
        place: MirPlace,
        ty: Ty,
        promote_fn: String,
    },
    /// RFC-0004 pinning rule 1: sets `flags.pinned = 1` (nested pin count + 1) on a heap
    /// buffer right before it is handed to a foreign (`c:` / `py:`) call.
    FfiPin {
        place: MirPlace,
        ty: Ty,
        callee: String,
    },
    /// Releases the scope pin taken by the matching [`MirInst::FfiPin`] right after the foreign
    /// call returns. Perceus treats it as a use, so `drop` / `drop_reuse` of the pinned buffer
    /// is always scheduled *after* the foreign call boundary.
    FfiUnpin {
        place: MirPlace,
        ty: Ty,
        callee: String,
    },
}

impl fmt::Display for MirInst {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MirInst::StorageLive { name, .. } => write!(f, "StorageLive({name})"),
            MirInst::StorageDead { name, .. } => write!(f, "StorageDead({name})"),
            MirInst::Assign { place, rvalue, .. } => write!(f, "{place} = {rvalue}"),
            MirInst::CompoundAssign {
                place, op, operand, ..
            } => write!(f, "{place} {} {operand}", fmt_assignop(*op)),
            MirInst::ContractCheck {
                kind,
                condition,
                target,
                ..
            } => match kind {
                ContractCheckKind::Requires => write!(f, "check_requires({condition})"),
                ContractCheckKind::Ensures => write!(f, "check_ensures({condition})"),
                ContractCheckKind::Invariant { struct_name, phase } => {
                    if let Some(t) = target {
                        write!(
                            f,
                            "check_invariant[{struct_name}@{phase}]({t}: {condition})"
                        )
                    } else {
                        write!(f, "check_invariant[{struct_name}@{phase}]({condition})")
                    }
                }
                ContractCheckKind::Assert => write!(f, "assert({condition})"),
            },
            MirInst::DeferCleanup {
                scope_depth,
                defer_index,
                summary,
                ..
            } => write!(
                f,
                "defer_run[scope={scope_depth}, #{defer_index}]: {summary}"
            ),
            MirInst::Eval { rvalue, .. } => write!(f, "eval {rvalue}"),
            MirInst::Dup { place, .. } => write!(f, "dup({place})"),
            MirInst::Drop { place, .. } => write!(f, "drop({place})"),
            MirInst::MakeUnique { place, .. } => write!(f, "make_unique({place})"),
            MirInst::PromoteAtomic {
                place, promote_fn, ..
            } => write!(f, "promote_atomic({place}, {promote_fn})"),
            MirInst::FfiPin { place, callee, .. } => write!(f, "ffi_pin({place}) // for {callee}"),
            MirInst::FfiUnpin { place, callee, .. } => {
                write!(f, "ffi_unpin({place}) // after {callee}")
            }
        }
    }
}

/// Control-flow terminator at the end of a [`BasicBlock`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirTerminator {
    Goto {
        target: BlockId,
    },
    SwitchBool {
        cond: MirOperand,
        then_bb: BlockId,
        else_bb: BlockId,
    },
    /// Branches on a `?` (`Result<T, E>` or `Option<T>`) propagation site.
    SwitchTry {
        scrutinee: MirOperand,
        ok_bb: BlockId,
        err_bb: BlockId,
    },
    /// Branches on a Perceus FBIP reuse token (`fast`: in-place reuse when `rc == 1`, `cow`: slow path).
    SwitchReuse {
        token: MirOperand,
        reuse_bb: BlockId,
        cow_bb: BlockId,
    },
    SwitchMatch {
        scrutinee: MirOperand,
        arms: Vec<(String, BlockId)>,
        otherwise: Option<BlockId>,
    },
    Return {
        value: Option<MirOperand>,
    },
    Unreachable,
}

impl MirTerminator {
    /// Returns all outgoing successor [`BlockId`]s referenced by this terminator.
    pub fn successors(&self) -> Vec<BlockId> {
        match self {
            MirTerminator::Goto { target } => vec![*target],
            MirTerminator::SwitchBool {
                then_bb, else_bb, ..
            } => vec![*then_bb, *else_bb],
            MirTerminator::SwitchTry { ok_bb, err_bb, .. } => vec![*ok_bb, *err_bb],
            MirTerminator::SwitchReuse {
                reuse_bb, cow_bb, ..
            } => vec![*reuse_bb, *cow_bb],
            MirTerminator::SwitchMatch {
                arms, otherwise, ..
            } => {
                let mut succs: Vec<BlockId> = arms.iter().map(|(_, bb)| *bb).collect();
                if let Some(bb) = otherwise {
                    succs.push(*bb);
                }
                succs
            }
            MirTerminator::Return { .. } | MirTerminator::Unreachable => Vec::new(),
        }
    }
}

impl fmt::Display for MirTerminator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MirTerminator::Goto { target } => write!(f, "goto -> {target}"),
            MirTerminator::SwitchBool {
                cond,
                then_bb,
                else_bb,
            } => write!(
                f,
                "switch_bool({cond}) -> [true: {then_bb}, false: {else_bb}]"
            ),
            MirTerminator::SwitchTry {
                scrutinee,
                ok_bb,
                err_bb,
            } => write!(f, "switch_try({scrutinee}) -> [ok: {ok_bb}, err: {err_bb}]"),
            MirTerminator::SwitchReuse {
                token,
                reuse_bb,
                cow_bb,
            } => write!(
                f,
                "switch_reuse({token}) -> [fast: {reuse_bb}, cow: {cow_bb}]"
            ),
            MirTerminator::SwitchMatch {
                scrutinee,
                arms,
                otherwise,
            } => {
                write!(f, "switch_match({scrutinee}) -> [")?;
                for (i, (pat, bb)) in arms.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{pat}: {bb}")?;
                }
                if let Some(bb) = otherwise {
                    if !arms.is_empty() {
                        write!(f, ", ")?;
                    }
                    write!(f, "_: {bb}")?;
                }
                write!(f, "]")
            }
            MirTerminator::Return { value: Some(v) } => write!(f, "return {v}"),
            MirTerminator::Return { value: None } => write!(f, "return"),
            MirTerminator::Unreachable => write!(f, "unreachable"),
        }
    }
}

/// A single basic block in a [`MirCfgBody`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BasicBlock {
    pub id: BlockId,
    pub label: String,
    pub insts: Vec<MirInst>,
    pub terminator: MirTerminator,
}

/// Ownership calling convention inferred by Perceus Borrowing Inference (Week 18).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParamOwnership {
    /// Read-only parameter borrowed across the call boundary (0 RC ops at call site).
    #[default]
    Borrowed,
    /// Ownership transferred to the callee (callee is responsible for consuming/dropping).
    Owned,
    /// MVS exclusive mutable reference (`mut` parameter).
    MutRef,
}

/// Summary of Perceus RC instructions, FBIP reuse sites, and parameter ownership in a [`MirCfgBody`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct RcStats {
    pub dup_count: usize,
    pub drop_count: usize,
    pub reuse_sites: usize,
    pub elided_rc_pairs: usize,
    pub stack_promotions: usize,
    pub promote_atomic_count: usize,
    /// RFC-0004 rule 1 scope pins (`ffi_pin`) inserted around foreign calls (Week 41).
    pub ffi_pin_count: usize,
    pub borrowed_params: usize,
    pub owned_params: usize,
    pub mut_params: usize,
}

impl RcStats {
    pub fn total_rc_ops(&self) -> usize {
        self.dup_count + self.drop_count
    }
}

/// Local variable metadata carried on a [`MirCfgBody`] for liveness and Perceus analysis.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirCfgLocal {
    pub id: LocalId,
    pub name: String,
    pub ty: Ty,
    pub is_mut: bool,
    pub is_param: bool,
    #[serde(default)]
    pub stack_promoted: bool,
}

/// Parameter metadata for a [`MirCfgBody`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirCfgParam {
    pub local: LocalId,
    pub name: String,
    pub ty: Ty,
    pub is_mut: bool,
    #[serde(default)]
    pub ownership: ParamOwnership,
}

/// Complete CFG MIR body for one function, method, or inline `test`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirCfgBody {
    pub name: String,
    pub params: Vec<MirCfgParam>,
    #[serde(default)]
    pub locals: Vec<MirCfgLocal>,
    pub return_type: Ty,
    pub temps: Vec<MirTempInfo>,
    pub blocks: Vec<BasicBlock>,
    #[serde(default)]
    pub elided_rc_pairs: usize,
}

impl MirCfgBody {
    /// Verifies structural CFG well-formedness (valid entry block and successor IDs).
    pub fn verify(&self) -> Result<(), String> {
        if self.blocks.is_empty() {
            return Err(format!("CFG '{}' has no basic blocks", self.name));
        }
        let n = self.blocks.len();
        for (idx, bb) in self.blocks.iter().enumerate() {
            if bb.id.0 != idx {
                return Err(format!(
                    "CFG '{}' block index mismatch: expected bb{idx}, found {}",
                    self.name, bb.id
                ));
            }
            for succ in bb.terminator.successors() {
                if succ.0 >= n {
                    return Err(format!(
                        "CFG '{}' block {} jumps to out-of-range block {}",
                        self.name, bb.id, succ
                    ));
                }
            }
        }
        Ok(())
    }

    /// Counts Perceus RC operations (`dup`/`drop`), FBIP reuse sites, elided RC pairs,
    /// and parameter ownership modes in this CFG.
    pub fn rc_stats(&self) -> RcStats {
        let mut stats = RcStats {
            elided_rc_pairs: self.elided_rc_pairs,
            ..RcStats::default()
        };
        for p in &self.params {
            match p.ownership {
                ParamOwnership::Borrowed => stats.borrowed_params += 1,
                ParamOwnership::Owned => stats.owned_params += 1,
                ParamOwnership::MutRef => stats.mut_params += 1,
            }
        }
        for bb in &self.blocks {
            for inst in &bb.insts {
                match inst {
                    MirInst::Dup { .. } => stats.dup_count += 1,
                    MirInst::Drop { .. } => stats.drop_count += 1,
                    MirInst::PromoteAtomic { .. } => stats.promote_atomic_count += 1,
                    MirInst::FfiPin { .. } => stats.ffi_pin_count += 1,
                    MirInst::Assign {
                        rvalue: MirRvalue::DropReuse { .. },
                        ..
                    } => stats.reuse_sites += 1,
                    MirInst::Assign {
                        rvalue: MirRvalue::StackStructInit { .. } | MirRvalue::StackListInit(_),
                        ..
                    } => stats.stack_promotions += 1,
                    _ => {}
                }
            }
        }
        stats
    }

    /// Formats this CFG body into a deterministic textual MIR dump for snapshot testing.
    pub fn dump(&self) -> String {
        let mut out = String::new();
        let _ = write!(out, "fn {}(", self.name);
        for (i, p) in self.params.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            match p.ownership {
                ParamOwnership::MutRef => {
                    let _ = write!(out, "{}: mut {}", p.name, p.ty);
                }
                ParamOwnership::Owned => {
                    let _ = write!(out, "{}: owned {}", p.name, p.ty);
                }
                ParamOwnership::Borrowed => {
                    let _ = write!(out, "{}: {}", p.name, p.ty);
                }
            }
        }
        let _ = writeln!(out, ") -> {} {{", self.return_type);
        for bb in &self.blocks {
            let _ = writeln!(out, "  {} ({}):", bb.id, bb.label);
            for inst in &bb.insts {
                let _ = writeln!(out, "    {inst}");
            }
            let _ = writeln!(out, "    {}", bb.terminator);
        }
        out.push('}');
        out
    }
}

fn fmt_binop(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Mod => "%",
        BinaryOp::Eq => "==",
        BinaryOp::Ne => "!=",
        BinaryOp::Lt => "<",
        BinaryOp::Le => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::Ge => ">=",
        BinaryOp::And => "and",
        BinaryOp::Or => "or",
        BinaryOp::Coalesce => "??",
    }
}

fn fmt_assignop(op: AssignOp) -> &'static str {
    match op {
        AssignOp::Assign => "=",
        AssignOp::AddAssign => "+=",
        AssignOp::SubAssign => "-=",
        AssignOp::MulAssign => "*=",
        AssignOp::DivAssign => "/=",
    }
}
