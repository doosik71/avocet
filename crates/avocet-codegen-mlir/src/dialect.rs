//! Dedicated `avocet` MLIR Dialect IR Definition & Textual Assembly Printer
//! (Week 27, RFC-0003 §2).
//!
//! Represents lowered Avocet MIR functions using a combination of standard MLIR dialects
//! (`func`, `arith`, `cf`, `scf`, `tensor`, `memref`) and the dedicated `avocet` dialect:
//!
//! - **Perceus Memory**: `avocet.dup`, `avocet.drop`, `avocet.drop_reuse`, `avocet.alloc_at`,
//!   `avocet.alloc_struct`, `avocet.stack_struct`, `avocet.alloc_list`, `avocet.stack_list`,
//!   `avocet.field_get`, `avocet.field_set`, `avocet.index_get`, `avocet.index_set`,
//!   `avocet.promote_atomic`
//! - **Contracts & Invariants**: `avocet.assume`, `avocet.assert`, `avocet.old`
//! - **Data Parallelism**: `avocet.par_map`, `avocet.par_reduce`
//! - **Structured Concurrency**: `avocet.task.scope`, `avocet.task.spawn`, `avocet.defer_cleanup`
//!
//! ## Printing Modes
//!
//! - [`MlirPrintMode::Generic`] (default): Emits unregistered `avocet.*` operations in canonical
//!   MLIR generic syntax (`"avocet.dup"(%0) {ty = "Node"} : (!avocet.obj) -> ()`), which passes
//!   upstream `mlir-opt --allow-unregistered-dialect` verification out of the box.
//! - [`MlirPrintMode::Pretty`]: Emits RFC-0003 custom assembly syntax (`avocet.assume %0`,
//!   `avocet.dup %0 : !avocet.obj`) for human/AI inspection and documentation.

use std::fmt::{self, Write};

use serde::{Deserialize, Serialize};

/// Textual printing style for `avocet.*` dialect operations.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum MlirPrintMode {
    /// Strict MLIR generic op syntax accepted directly by `mlir-opt --allow-unregistered-dialect`.
    #[default]
    Generic,
    /// RFC-0003 pretty custom assembly syntax for human/documentation readability.
    Pretty,
}

/// SSA value identifier (`%0`, `%1`, ..., or function argument `%arg0`, `%arg1`, ...).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MlirValue(pub String);

impl fmt::Display for MlirValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "%{}", self.0)
    }
}

/// MLIR type representation for `avocet` + standard MLIR dialects.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MlirType {
    I1,
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
    Index,
    /// Dynamic 1D tensor (`tensor<?xT>`) used for `std.par` data-parallel kernels.
    TensorDyn(Box<MlirType>),
    /// 0D stack memory slot (`memref<T>`) for mutable scalar locals after bufferization.
    MemRef0D(Box<MlirType>),
    /// Dynamic 1D memory buffer (`memref<?xT>`) produced after bufferization.
    MemRefDyn(Box<MlirType>),
    /// Hardware SIMD vector (`vector<NxT>` or scalable `vector<[N]xT>` for RISC-V RVV / SVE).
    Vector {
        lanes: usize,
        scalable: bool,
        elem: Box<MlirType>,
    },
    /// Perceus heap-managed object pointer (`!avocet.obj`).
    AvocetObj,
    /// Perceus heap string (`!avocet.str`).
    AvocetStr,
    /// Perceus dynamic list (`!avocet.list`).
    AvocetList,
    /// Perceus FBIP reuse token returned by `avocet.drop_reuse` (`!avocet.token`).
    AvocetReuseToken,
    /// Scoped structured-concurrency handle (`!avocet.task_handle`).
    AvocetTaskHandle,
    /// Opaque pointer/mutable reference passed across MVS `mut` boundary (`!avocet.ptr`).
    AvocetPtr,
}

impl MlirType {
    /// Constructs a fixed or scalable SIMD vector type (`vector<NxT>` / `vector<[N]xT>`).
    pub fn vector(lanes: usize, scalable: bool, elem: MlirType) -> Self {
        MlirType::Vector {
            lanes,
            scalable,
            elem: Box::new(elem),
        }
    }

    /// Returns `true` if this type satisfies upstream MLIR's `MemRefElementTypeInterface`
    /// (signless integers, floats, and `index`).
    pub fn is_valid_memref_elem(&self) -> bool {
        matches!(
            self,
            MlirType::I1
                | MlirType::I8
                | MlirType::I16
                | MlirType::I32
                | MlirType::I64
                | MlirType::F32
                | MlirType::F64
                | MlirType::Index
        )
    }

    /// Returns the scalar element type for a `TensorDyn`, `MemRefDyn`, `MemRef0D`, or `Vector`.
    pub fn element_type(&self) -> Option<&MlirType> {
        match self {
            MlirType::TensorDyn(e)
            | MlirType::MemRefDyn(e)
            | MlirType::MemRef0D(e)
            | MlirType::Vector { elem: e, .. } => Some(e.as_ref()),
            _ => None,
        }
    }
}

impl fmt::Display for MlirType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MlirType::I1 => write!(f, "i1"),
            MlirType::I8 => write!(f, "i8"),
            MlirType::I16 => write!(f, "i16"),
            MlirType::I32 => write!(f, "i32"),
            MlirType::I64 => write!(f, "i64"),
            MlirType::F32 => write!(f, "f32"),
            MlirType::F64 => write!(f, "f64"),
            MlirType::Index => write!(f, "index"),
            MlirType::TensorDyn(elem) => write!(f, "tensor<?x{elem}>"),
            MlirType::MemRef0D(elem) => write!(f, "memref<{elem}>"),
            MlirType::MemRefDyn(elem) => write!(f, "memref<?x{elem}>"),
            MlirType::Vector {
                lanes,
                scalable,
                elem,
            } => {
                if *scalable {
                    write!(f, "vector<[{lanes}]x{elem}>")
                } else {
                    write!(f, "vector<{lanes}x{elem}>")
                }
            }
            MlirType::AvocetObj => write!(f, "!avocet.obj"),
            MlirType::AvocetStr => write!(f, "!avocet.str"),
            MlirType::AvocetList => write!(f, "!avocet.list"),
            MlirType::AvocetReuseToken => write!(f, "!avocet.token"),
            MlirType::AvocetTaskHandle => write!(f, "!avocet.task_handle"),
            MlirType::AvocetPtr => write!(f, "!avocet.ptr"),
        }
    }
}

/// Typed MLIR attribute attached to an operation or function argument.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MlirAttr {
    Str(String),
    Int(i64),
    Bool(bool),
    StrArray(Vec<String>),
}

impl fmt::Display for MlirAttr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MlirAttr::Str(s) => write!(f, "\"{}\"", escape_mlir_string(s)),
            MlirAttr::Int(v) => write!(f, "{v} : i64"),
            MlirAttr::Bool(b) => write!(f, "{b}"),
            MlirAttr::StrArray(items) => {
                write!(f, "[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "\"{}\"", escape_mlir_string(item))?;
                }
                write!(f, "]")
            }
        }
    }
}

/// Integer comparison predicate for `arith.cmpi`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CmpIPred {
    Eq,
    Ne,
    Slt,
    Sle,
    Sgt,
    Sge,
}

impl fmt::Display for CmpIPred {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CmpIPred::Eq => write!(f, "eq"),
            CmpIPred::Ne => write!(f, "ne"),
            CmpIPred::Slt => write!(f, "slt"),
            CmpIPred::Sle => write!(f, "sle"),
            CmpIPred::Sgt => write!(f, "sgt"),
            CmpIPred::Sge => write!(f, "sge"),
        }
    }
}

/// Floating-point comparison predicate for `arith.cmpf`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CmpFPred {
    Oeq,
    One,
    Une,
    Olt,
    Ole,
    Ogt,
    Oge,
}

impl fmt::Display for CmpFPred {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CmpFPred::Oeq => write!(f, "oeq"),
            CmpFPred::One => write!(f, "one"),
            CmpFPred::Une => write!(f, "une"),
            CmpFPred::Olt => write!(f, "olt"),
            CmpFPred::Ole => write!(f, "ole"),
            CmpFPred::Ogt => write!(f, "ogt"),
            CmpFPred::Oge => write!(f, "oge"),
        }
    }
}

/// Integer arithmetic binary opcode in the `arith` dialect.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArithIntBinOp {
    AddI,
    SubI,
    MulI,
    DivSI,
    RemSI,
    AndI,
    OrI,
    XorI,
}

impl fmt::Display for ArithIntBinOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArithIntBinOp::AddI => write!(f, "arith.addi"),
            ArithIntBinOp::SubI => write!(f, "arith.subi"),
            ArithIntBinOp::MulI => write!(f, "arith.muli"),
            ArithIntBinOp::DivSI => write!(f, "arith.divsi"),
            ArithIntBinOp::RemSI => write!(f, "arith.remsi"),
            ArithIntBinOp::AndI => write!(f, "arith.andi"),
            ArithIntBinOp::OrI => write!(f, "arith.ori"),
            ArithIntBinOp::XorI => write!(f, "arith.xori"),
        }
    }
}

/// Floating-point arithmetic binary opcode in the `arith` dialect.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArithFloatBinOp {
    AddF,
    SubF,
    MulF,
    DivF,
}

impl fmt::Display for ArithFloatBinOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArithFloatBinOp::AddF => write!(f, "arith.addf"),
            ArithFloatBinOp::SubF => write!(f, "arith.subf"),
            ArithFloatBinOp::MulF => write!(f, "arith.mulf"),
            ArithFloatBinOp::DivF => write!(f, "arith.divf"),
        }
    }
}

/// Horizontal reduction combiner kind for `vector.reduction`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VectorReductionKind {
    Add,
    Mul,
    Min,
    Max,
}

impl fmt::Display for VectorReductionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VectorReductionKind::Add => write!(f, "add"),
            VectorReductionKind::Mul => write!(f, "mul"),
            VectorReductionKind::Min => write!(f, "minnumf"),
            VectorReductionKind::Max => write!(f, "maxnumf"),
        }
    }
}

/// Captured scalar element-wise kernel body for `avocet.par_map` / `avocet.par_reduce`
/// (Week 37, RFC-0003 §5.2).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParKernelRegion {
    #[serde(skip)]
    pub site: Option<avocet_diag::ByteSpan>,
    #[serde(skip)]
    pub capture_locals: Vec<usize>,
    /// Element parameters bound inside the kernel (e.g. `(%x: f32, %y: f32)` or `(%acc: f32, %x: f32)`).
    pub params: Vec<(MlirValue, MlirType)>,
    /// Outer SSA values captured from the enclosing function (e.g. `%arg2: f32` for `alpha`).
    pub captures: Vec<(MlirValue, MlirType)>,
    /// Lowered arithmetic operations computing the output element.
    pub body_ops: Vec<MlirOp>,
    /// Yielded scalar result of the kernel body.
    pub yield_val: Option<(MlirValue, MlirType)>,
    /// Constructs used by the source lambda that have no scalar MLIR lowering yet (`if`, calls,
    /// casts, ...). Non-empty kernels keep their CPU lowering and are not outlined to the GPU.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported: Vec<String>,
}

/// A single SSA operation inside an [`MlirBlock`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MlirOp {
    // --- Standard MLIR `arith` Dialect ---
    ConstInt {
        result: MlirValue,
        value: i64,
        ty: MlirType,
    },
    ConstFloat {
        result: MlirValue,
        raw: String,
        ty: MlirType,
    },
    ConstBool {
        result: MlirValue,
        value: bool,
    },
    ConstIndex {
        result: MlirValue,
        value: i64,
    },
    IndexCast {
        result: MlirValue,
        value: MlirValue,
        from_ty: MlirType,
        to_ty: MlirType,
    },
    ArithIntBin {
        result: MlirValue,
        op: ArithIntBinOp,
        lhs: MlirValue,
        rhs: MlirValue,
        ty: MlirType,
    },
    ArithFloatBin {
        result: MlirValue,
        op: ArithFloatBinOp,
        lhs: MlirValue,
        rhs: MlirValue,
        ty: MlirType,
    },
    CmpI {
        result: MlirValue,
        pred: CmpIPred,
        lhs: MlirValue,
        rhs: MlirValue,
        ty: MlirType,
    },
    CmpF {
        result: MlirValue,
        pred: CmpFPred,
        lhs: MlirValue,
        rhs: MlirValue,
        ty: MlirType,
    },

    // --- Standard MLIR `memref` Dialect (Week 28 Bufferization / Progressive Lowering) ---
    MemRefAlloca {
        result: MlirValue,
        elem_ty: MlirType,
    },
    MemRefAlloc {
        result: MlirValue,
        size: MlirValue,
        elem_ty: MlirType,
    },
    MemRefDim {
        result: MlirValue,
        memref: MlirValue,
        dim_idx: MlirValue,
        memref_ty: MlirType,
    },
    MemRefLoad {
        result: MlirValue,
        memref: MlirValue,
        indices: Vec<MlirValue>,
        memref_ty: MlirType,
        elem_ty: MlirType,
    },
    MemRefStore {
        value: MlirValue,
        memref: MlirValue,
        indices: Vec<MlirValue>,
        memref_ty: MlirType,
        elem_ty: MlirType,
    },
    MemRefDealloc {
        memref: MlirValue,
        memref_ty: MlirType,
    },

    // --- Standard MLIR `scf` Dialect (Week 28 Structured Control Flow) ---
    /// `scf.if %cond { ... } [else { ... }]` (0-result structured branch, e.g. bounds trap guard).
    ScfIf {
        cond: MlirValue,
        then_ops: Vec<MlirOp>,
        else_ops: Vec<MlirOp>,
    },
    /// `scf.for %iv = %lb to %ub step %step [iter_args(%acc = %init) -> (T)] { ... }`
    ScfFor {
        results: Vec<(MlirValue, MlirType)>,
        iv: MlirValue,
        lower: MlirValue,
        upper: MlirValue,
        step: MlirValue,
        iter_args: Vec<(MlirValue, MlirValue, MlirType)>,
        body_ops: Vec<MlirOp>,
        yield_vals: Vec<(MlirValue, MlirType)>,
    },

    // --- Standard MLIR `tensor`, `linalg`, `affine`, `vector` Dialects (Week 37 SIMD) ---
    /// `tensor.dim %t, %c0 : tensor<?xT>`
    TensorDim {
        result: MlirValue,
        tensor: MlirValue,
        dim_idx: MlirValue,
        tensor_ty: MlirType,
    },
    /// `tensor.empty(%dim) : tensor<?xT>`
    TensorEmpty {
        result: MlirValue,
        size: MlirValue,
        elem_ty: MlirType,
    },
    /// `linalg.generic {indexing_maps = [...], iterator_types = [...]} ins(...) outs(...) { ^bb0(...): ... linalg.yield ... }`
    /// Supports both tensor value semantics (`result: Some`) and post-bufferization memref semantics (`result: None`).
    LinalgGeneric {
        result: Option<(MlirValue, MlirType)>,
        indexing_maps: Vec<String>,
        iterator_types: Vec<String>,
        ins: Vec<(MlirValue, MlirType)>,
        outs: Vec<(MlirValue, MlirType)>,
        block_args: Vec<(MlirValue, MlirType)>,
        body_ops: Vec<MlirOp>,
        yield_val: (MlirValue, MlirType),
    },
    /// `affine.for %iv = %lb to %ub step <W> [iter_args(...) -> (...)] { ... }`
    AffineFor {
        results: Vec<(MlirValue, MlirType)>,
        iv: MlirValue,
        lower: MlirValue,
        upper: MlirValue,
        step: i64,
        iter_args: Vec<(MlirValue, MlirValue, MlirType)>,
        body_ops: Vec<MlirOp>,
        yield_vals: Vec<(MlirValue, MlirType)>,
    },
    /// `vector.broadcast %s : T to vector<NxT>`
    VectorBroadcast {
        result: MlirValue,
        scalar: MlirValue,
        scalar_ty: MlirType,
        vec_ty: MlirType,
    },
    /// `vector.load %mem[%iv] : memref<?xT>, vector<NxT>`
    VectorLoad {
        result: MlirValue,
        memref: MlirValue,
        indices: Vec<MlirValue>,
        memref_ty: MlirType,
        vec_ty: MlirType,
    },
    /// `vector.store %v, %mem[%iv] : memref<?xT>, vector<NxT>`
    VectorStore {
        value: MlirValue,
        memref: MlirValue,
        indices: Vec<MlirValue>,
        memref_ty: MlirType,
        vec_ty: MlirType,
    },
    /// `vector.fma %lhs, %rhs, %acc : vector<NxT>`
    VectorFma {
        result: MlirValue,
        lhs: MlirValue,
        rhs: MlirValue,
        acc: MlirValue,
        vec_ty: MlirType,
    },
    /// `vector.reduction <add>, %v : vector<NxT> into T`
    VectorReduction {
        result: MlirValue,
        kind: VectorReductionKind,
        vector: MlirValue,
        vec_ty: MlirType,
        elem_ty: MlirType,
    },
    /// `vector.vscale : index` (scalable vector length multiplier for RISC-V RVV / ARM SVE)
    VectorVscale {
        result: MlirValue,
    },

    // --- Standard MLIR `func` Dialect ---
    FuncCall {
        result: Option<(MlirValue, MlirType)>,
        callee: String,
        args: Vec<(MlirValue, MlirType)>,
    },

    // --- Dedicated `avocet` Dialect: Perceus Memory Management (RFC-0003 §2) ---
    /// `avocet.dup`: Perceus reference-count increment.
    AvocetDup {
        value: MlirValue,
        ty: MlirType,
        avocet_ty: String,
    },
    /// `avocet.drop`: Perceus exact-liveness reference-count decrement/free.
    AvocetDrop {
        value: MlirValue,
        ty: MlirType,
        avocet_ty: String,
    },
    /// `avocet.drop_reuse`: Perceus FBIP drop returning a `!avocet.token` for in-place reuse.
    AvocetDropReuse {
        result: MlirValue,
        value: MlirValue,
        value_ty: MlirType,
        avocet_ty: String,
    },
    /// `avocet.alloc_at`: Perceus FBIP in-place reuse (`token: Some`) or CoW slow-path (`token: None`).
    AvocetAllocAt {
        result: MlirValue,
        token: Option<MlirValue>,
        type_name: String,
        fields: Vec<(String, MlirValue, MlirType)>,
        preserved_fields: Vec<String>,
        result_ty: MlirType,
    },
    /// `avocet.promote_atomic`: Promotes object tree header `kind` bits `00 -> 01` across `s.spawn`.
    AvocetPromoteAtomic {
        value: MlirValue,
        ty: MlirType,
        promote_fn: String,
    },

    // --- Dedicated `avocet` Dialect: Contracts & Invariants (RFC-0003 §2) ---
    /// `avocet.assume`: Lowers `requires` preconditions to static range hints for bounds-check elimination.
    AvocetAssume {
        cond: MlirValue,
        contract_kind: String,
        expr_text: String,
    },
    /// `avocet.assert`: Lowers `ensures`, `invariant`, and `assert` runtime checks.
    AvocetAssert {
        cond: MlirValue,
        contract_kind: String,
        expr_text: String,
    },
    /// `avocet.bounds_check`: Explicit array/slice index bounds check (`0 <= idx < base.len`)
    /// emitted before `index_get`/`index_set` and eliminated when proven safe by `avocet.assume`
    /// range propagation (Week 28).
    AvocetBoundsCheck {
        base: MlirValue,
        base_ty: MlirType,
        base_name: String,
        index: MlirValue,
        index_ty: MlirType,
        index_name: Option<String>,
    },

    // --- Dedicated `avocet` Dialect: Data Parallelism & Structured Concurrency ---
    /// `avocet.par_map`: High-level data-parallel map (`std.par.map` / `std.par.zip_map`).
    AvocetParMap {
        result: MlirValue,
        inputs: Vec<(MlirValue, MlirType)>,
        result_ty: MlirType,
        kernel_desc: String,
        #[serde(default)]
        kernel_body: Option<ParKernelRegion>,
    },
    /// `avocet.par_reduce`: High-level data-parallel reduction (`std.par.reduce`).
    AvocetParReduce {
        result: MlirValue,
        input: (MlirValue, MlirType),
        init: (MlirValue, MlirType),
        result_ty: MlirType,
        op_desc: String,
        #[serde(default)]
        kernel_body: Option<ParKernelRegion>,
    },
    /// `avocet.task.scope`: Structured concurrency scope boundary.
    AvocetTaskScope {
        result: Option<(MlirValue, MlirType)>,
        args: Vec<(MlirValue, MlirType)>,
    },
    /// `avocet.task.spawn`: Scoped child task spawn inside `avocet.task.scope`.
    AvocetTaskSpawn {
        result: MlirValue,
        args: Vec<(MlirValue, MlirType)>,
    },

    // --- Dedicated `avocet` Dialect: Aggregates, Constants & Deferred Cleanup ---
    /// Generic `avocet.<op>` instruction for structs, lists, field/index access, strings, defers.
    AvocetGeneric {
        op_name: String,
        result: Option<(MlirValue, MlirType)>,
        operands: Vec<(MlirValue, MlirType)>,
        attrs: Vec<(String, MlirAttr)>,
    },
}

/// Control-flow terminator ending an [`MlirBlock`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MlirTerminator {
    Br {
        target: String,
    },
    CondBr {
        cond: MlirValue,
        then_target: String,
        else_target: String,
    },
    Return {
        value: Option<(MlirValue, MlirType)>,
    },
}

/// Basic block inside an [`MlirFunc`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlirBlock {
    pub label: String,
    pub ops: Vec<MlirOp>,
    pub terminator: MlirTerminator,
}

/// Function parameter in `func.func`, carrying MVS ownership & `noalias` attributes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlirParam {
    pub value: MlirValue,
    pub ty: MlirType,
    pub attrs: Vec<(String, MlirAttr)>,
}

/// A lowered `func.func` operation inside an [`MlirModule`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlirFunc {
    pub name: String,
    pub is_private: bool,
    pub params: Vec<MlirParam>,
    pub return_ty: Option<MlirType>,
    pub attrs: Vec<(String, MlirAttr)>,
    pub blocks: Vec<MlirBlock>,
}

/// Top-level MLIR module (`module @<name> { ... }`) emitted from an Avocet [`MirProgram`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlirModule {
    pub name: String,
    pub functions: Vec<MlirFunc>,
}

/// Summary statistics of `avocet.*` dialect operations in an [`MlirModule`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct DialectOpCounts {
    pub dup: usize,
    pub drop: usize,
    pub drop_reuse: usize,
    pub alloc_at: usize,
    pub promote_atomic: usize,
    pub assume: usize,
    pub assert: usize,
    pub bounds_check: usize,
    pub bounds_trap: usize,
    pub scf_for: usize,
    pub scf_if: usize,
    pub memref_ops: usize,
    pub tensor_ops: usize,
    pub linalg_generic: usize,
    pub affine_for: usize,
    pub vector_ops: usize,
    pub vector_fma: usize,
    pub vector_reduction: usize,
    pub par_map: usize,
    pub par_reduce: usize,
    pub task_scope: usize,
    pub task_spawn: usize,
}

impl MlirModule {
    /// Counts all core `avocet.*`, `scf.*`, and `memref.*` operations across every function
    /// (including nested `scf.for` / `scf.if` regions).
    pub fn dialect_op_counts(&self) -> DialectOpCounts {
        fn count_ops(ops: &[MlirOp], counts: &mut DialectOpCounts) {
            for op in ops {
                match op {
                    MlirOp::AvocetDup { .. } => counts.dup += 1,
                    MlirOp::AvocetDrop { .. } => counts.drop += 1,
                    MlirOp::AvocetDropReuse { .. } => counts.drop_reuse += 1,
                    MlirOp::AvocetAllocAt { .. } => counts.alloc_at += 1,
                    MlirOp::AvocetPromoteAtomic { .. } => counts.promote_atomic += 1,
                    MlirOp::AvocetAssume { .. } => counts.assume += 1,
                    MlirOp::AvocetAssert { .. } => counts.assert += 1,
                    MlirOp::AvocetBoundsCheck { .. } => counts.bounds_check += 1,
                    MlirOp::AvocetParMap { .. } => counts.par_map += 1,
                    MlirOp::AvocetParReduce { .. } => counts.par_reduce += 1,
                    MlirOp::AvocetTaskScope { .. } => counts.task_scope += 1,
                    MlirOp::AvocetTaskSpawn { .. } => counts.task_spawn += 1,
                    MlirOp::AvocetGeneric { op_name, .. } if op_name == "avocet.bounds_trap" => {
                        counts.bounds_trap += 1;
                    }
                    MlirOp::MemRefAlloca { .. }
                    | MlirOp::MemRefAlloc { .. }
                    | MlirOp::MemRefDim { .. }
                    | MlirOp::MemRefLoad { .. }
                    | MlirOp::MemRefStore { .. }
                    | MlirOp::MemRefDealloc { .. } => counts.memref_ops += 1,
                    MlirOp::ScfIf {
                        then_ops, else_ops, ..
                    } => {
                        counts.scf_if += 1;
                        count_ops(then_ops, counts);
                        count_ops(else_ops, counts);
                    }
                    MlirOp::ScfFor { body_ops, .. } => {
                        counts.scf_for += 1;
                        count_ops(body_ops, counts);
                    }
                    MlirOp::TensorDim { .. } | MlirOp::TensorEmpty { .. } => {
                        counts.tensor_ops += 1;
                    }
                    MlirOp::LinalgGeneric { body_ops, .. } => {
                        counts.linalg_generic += 1;
                        count_ops(body_ops, counts);
                    }
                    MlirOp::AffineFor { body_ops, .. } => {
                        counts.affine_for += 1;
                        count_ops(body_ops, counts);
                    }
                    MlirOp::VectorBroadcast { .. }
                    | MlirOp::VectorLoad { .. }
                    | MlirOp::VectorStore { .. }
                    | MlirOp::VectorVscale { .. } => {
                        counts.vector_ops += 1;
                    }
                    MlirOp::VectorFma { .. } => {
                        counts.vector_ops += 1;
                        counts.vector_fma += 1;
                    }
                    MlirOp::VectorReduction { .. } => {
                        counts.vector_ops += 1;
                        counts.vector_reduction += 1;
                    }
                    _ => {}
                }
            }
        }
        let mut counts = DialectOpCounts::default();
        for func in &self.functions {
            for bb in &func.blocks {
                count_ops(&bb.ops, &mut counts);
            }
        }
        counts
    }

    /// Formats this module into valid MLIR textual IR in the requested [`MlirPrintMode`].
    pub fn print(&self, mode: MlirPrintMode) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "module {} {{", format_mlir_sym(&self.name));
        for (idx, func) in self.functions.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            print_func(&mut out, func, mode);
        }
        out.push_str("}\n");
        out
    }
}

fn print_func(out: &mut String, func: &MlirFunc, mode: MlirPrintMode) {
    out.push_str("  func.func ");
    if func.is_private {
        out.push_str("private ");
    }
    let _ = write!(out, "{}(", format_mlir_sym(&func.name));
    for (i, p) in func.params.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{}: {}", p.value, p.ty);
        if !p.attrs.is_empty() {
            out.push(' ');
            print_attr_dict(out, &p.attrs);
        }
    }
    out.push(')');
    if let Some(ret) = &func.return_ty {
        let _ = write!(out, " -> {ret}");
    }
    if !func.attrs.is_empty() {
        out.push_str(" attributes ");
        print_attr_dict(out, &func.attrs);
    }

    if func.blocks.is_empty() {
        out.push('\n');
        return;
    }

    out.push_str(" {\n");
    for (bb_idx, bb) in func.blocks.iter().enumerate() {
        if bb_idx > 0 {
            let _ = writeln!(out, "  ^{}:", bb.label);
        }
        for op in &bb.ops {
            print_op(out, op, mode, 4);
        }
        print_terminator(out, &bb.terminator);
    }
    out.push_str("  }\n");
}

pub(crate) fn print_op(out: &mut String, op: &MlirOp, mode: MlirPrintMode, indent: usize) {
    for _ in 0..indent {
        out.push(' ');
    }
    match op {
        MlirOp::ConstInt { result, value, ty } => {
            let _ = writeln!(out, "{result} = arith.constant {value} : {ty}");
        }
        MlirOp::ConstFloat { result, raw, ty } => {
            let formatted = normalize_mlir_float_literal(raw);
            let _ = writeln!(out, "{result} = arith.constant {formatted} : {ty}");
        }
        MlirOp::ConstBool { result, value } => {
            // A boolean attribute carries its `i1` type; MLIR rejects a `: i1` suffix here.
            let _ = writeln!(out, "{result} = arith.constant {value}");
        }
        MlirOp::ConstIndex { result, value } => {
            let _ = writeln!(out, "{result} = arith.constant {value} : index");
        }
        MlirOp::IndexCast {
            result,
            value,
            from_ty,
            to_ty,
        } => {
            let _ = writeln!(
                out,
                "{result} = arith.index_cast {value} : {from_ty} to {to_ty}"
            );
        }
        MlirOp::MemRefAlloca { result, elem_ty } => {
            let _ = writeln!(out, "{result} = memref.alloca() : memref<{elem_ty}>");
        }
        MlirOp::MemRefAlloc {
            result,
            size,
            elem_ty,
        } => {
            let _ = writeln!(out, "{result} = memref.alloc({size}) : memref<?x{elem_ty}>");
        }
        MlirOp::MemRefDim {
            result,
            memref,
            dim_idx,
            memref_ty,
        } => {
            let _ = writeln!(
                out,
                "{result} = memref.dim {memref}, {dim_idx} : {memref_ty}"
            );
        }
        MlirOp::MemRefLoad {
            result,
            memref,
            indices,
            memref_ty,
            ..
        } => {
            let idx_str: Vec<String> = indices.iter().map(|i| i.to_string()).collect();
            let _ = writeln!(
                out,
                "{result} = memref.load {memref}[{}] : {memref_ty}",
                idx_str.join(", ")
            );
        }
        MlirOp::MemRefStore {
            value,
            memref,
            indices,
            memref_ty,
            ..
        } => {
            let idx_str: Vec<String> = indices.iter().map(|i| i.to_string()).collect();
            let _ = writeln!(
                out,
                "memref.store {value}, {memref}[{}] : {memref_ty}",
                idx_str.join(", ")
            );
        }
        MlirOp::MemRefDealloc { memref, memref_ty } => {
            let _ = writeln!(out, "memref.dealloc {memref} : {memref_ty}");
        }
        MlirOp::ScfIf {
            cond,
            then_ops,
            else_ops,
        } => {
            let _ = writeln!(out, "scf.if {cond} {{");
            for inner in then_ops {
                print_op(out, inner, mode, indent + 2);
            }
            for _ in 0..indent {
                out.push(' ');
            }
            if else_ops.is_empty() {
                out.push_str("}\n");
            } else {
                out.push_str("} else {\n");
                for inner in else_ops {
                    print_op(out, inner, mode, indent + 2);
                }
                for _ in 0..indent {
                    out.push(' ');
                }
                out.push_str("}\n");
            }
        }
        MlirOp::ScfFor {
            results,
            iv,
            lower,
            upper,
            step,
            iter_args,
            body_ops,
            yield_vals,
        } => {
            if !results.is_empty() {
                for (i, (rv, _)) in results.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{rv}");
                }
                out.push_str(" = ");
            }
            let _ = write!(out, "scf.for {iv} = {lower} to {upper} step {step}");
            if !iter_args.is_empty() {
                out.push_str(" iter_args(");
                for (i, (arg_v, init_v, _)) in iter_args.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{arg_v} = {init_v}");
                }
                out.push_str(") -> (");
                for (i, (_, _, ty)) in iter_args.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{ty}");
                }
                out.push(')');
            }
            out.push_str(" {\n");
            for inner in body_ops {
                print_op(out, inner, mode, indent + 2);
            }
            if !yield_vals.is_empty() {
                for _ in 0..(indent + 2) {
                    out.push(' ');
                }
                out.push_str("scf.yield ");
                for (i, (yv, _)) in yield_vals.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{yv}");
                }
                out.push_str(" : ");
                for (i, (_, ty)) in yield_vals.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{ty}");
                }
                out.push('\n');
            }
            for _ in 0..indent {
                out.push(' ');
            }
            out.push_str("}\n");
        }
        MlirOp::ArithIntBin {
            result,
            op,
            lhs,
            rhs,
            ty,
        } => {
            let _ = writeln!(out, "{result} = {op} {lhs}, {rhs} : {ty}");
        }
        MlirOp::ArithFloatBin {
            result,
            op,
            lhs,
            rhs,
            ty,
        } => {
            let _ = writeln!(out, "{result} = {op} {lhs}, {rhs} : {ty}");
        }
        MlirOp::CmpI {
            result,
            pred,
            lhs,
            rhs,
            ty,
        } => {
            let _ = writeln!(out, "{result} = arith.cmpi {pred}, {lhs}, {rhs} : {ty}");
        }
        MlirOp::CmpF {
            result,
            pred,
            lhs,
            rhs,
            ty,
        } => {
            let _ = writeln!(out, "{result} = arith.cmpf {pred}, {lhs}, {rhs} : {ty}");
        }
        MlirOp::TensorDim {
            result,
            tensor,
            dim_idx,
            tensor_ty,
        } => {
            let _ = writeln!(
                out,
                "{result} = tensor.dim {tensor}, {dim_idx} : {tensor_ty}"
            );
        }
        MlirOp::TensorEmpty {
            result,
            size,
            elem_ty,
        } => {
            let _ = writeln!(out, "{result} = tensor.empty({size}) : tensor<?x{elem_ty}>");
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
            if let Some((res, _)) = result {
                let _ = write!(out, "{res} = ");
            }
            out.push_str("linalg.generic {\n");
            for _ in 0..(indent + 2) {
                out.push(' ');
            }
            let _ = writeln!(out, "indexing_maps = [{}],", indexing_maps.join(", "));
            for _ in 0..(indent + 2) {
                out.push(' ');
            }
            let iters: Vec<String> = iterator_types
                .iter()
                .map(|it| format!("\"{it}\""))
                .collect();
            let _ = writeln!(out, "iterator_types = [{}]", iters.join(", "));
            for _ in 0..indent {
                out.push(' ');
            }
            out.push_str("} ins(");
            for (i, (v, _)) in ins.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{v}");
            }
            out.push_str(" : ");
            for (i, (_, ty)) in ins.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{ty}");
            }
            out.push_str(") outs(");
            for (i, (v, _)) in outs.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{v}");
            }
            out.push_str(" : ");
            for (i, (_, ty)) in outs.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{ty}");
            }
            out.push_str(") {\n");
            for _ in 0..indent {
                out.push(' ');
            }
            out.push_str("^bb0(");
            for (i, (arg, ty)) in block_args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{arg}: {ty}");
            }
            out.push_str("):\n");
            for inner in body_ops {
                print_op(out, inner, mode, indent + 2);
            }
            for _ in 0..(indent + 2) {
                out.push(' ');
            }
            let _ = writeln!(out, "linalg.yield {} : {}", yield_val.0, yield_val.1);
            for _ in 0..indent {
                out.push(' ');
            }
            if let Some((_, rty)) = result {
                let _ = writeln!(out, "}} -> {rty}");
            } else {
                out.push_str("}\n");
            }
        }
        MlirOp::AffineFor {
            results,
            iv,
            lower,
            upper,
            step,
            iter_args,
            body_ops,
            yield_vals,
        } => {
            if !results.is_empty() {
                for (i, (rv, _)) in results.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{rv}");
                }
                out.push_str(" = ");
            }
            let _ = write!(out, "affine.for {iv} = {lower} to {upper} step {step}");
            if !iter_args.is_empty() {
                out.push_str(" iter_args(");
                for (i, (arg_v, init_v, _)) in iter_args.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{arg_v} = {init_v}");
                }
                out.push_str(") -> (");
                for (i, (_, _, ty)) in iter_args.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{ty}");
                }
                out.push(')');
            }
            out.push_str(" {\n");
            for inner in body_ops {
                print_op(out, inner, mode, indent + 2);
            }
            if !yield_vals.is_empty() {
                for _ in 0..(indent + 2) {
                    out.push(' ');
                }
                out.push_str("affine.yield ");
                for (i, (yv, _)) in yield_vals.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{yv}");
                }
                out.push_str(" : ");
                for (i, (_, ty)) in yield_vals.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{ty}");
                }
                out.push('\n');
            }
            for _ in 0..indent {
                out.push(' ');
            }
            out.push_str("}\n");
        }
        MlirOp::VectorBroadcast {
            result,
            scalar,
            scalar_ty,
            vec_ty,
        } => {
            let _ = writeln!(
                out,
                "{result} = vector.broadcast {scalar} : {scalar_ty} to {vec_ty}"
            );
        }
        MlirOp::VectorLoad {
            result,
            memref,
            indices,
            memref_ty,
            vec_ty,
        } => {
            let idxs: Vec<String> = indices.iter().map(|v| format!("{v}")).collect();
            let _ = writeln!(
                out,
                "{result} = vector.load {memref}[{}] : {memref_ty}, {vec_ty}",
                idxs.join(", ")
            );
        }
        MlirOp::VectorStore {
            value,
            memref,
            indices,
            memref_ty,
            vec_ty,
        } => {
            let idxs: Vec<String> = indices.iter().map(|v| format!("{v}")).collect();
            let _ = writeln!(
                out,
                "vector.store {value}, {memref}[{}] : {memref_ty}, {vec_ty}",
                idxs.join(", ")
            );
        }
        MlirOp::VectorFma {
            result,
            lhs,
            rhs,
            acc,
            vec_ty,
        } => {
            let _ = writeln!(out, "{result} = vector.fma {lhs}, {rhs}, {acc} : {vec_ty}");
        }
        MlirOp::VectorReduction {
            result,
            kind,
            vector,
            vec_ty,
            elem_ty,
        } => {
            let _ = writeln!(
                out,
                "{result} = vector.reduction <{kind}>, {vector} : {vec_ty} into {elem_ty}"
            );
        }
        MlirOp::VectorVscale { result } => {
            let _ = writeln!(out, "{result} = vector.vscale : index");
        }
        MlirOp::FuncCall {
            result,
            callee,
            args,
        } => {
            if let Some((res, _)) = result {
                let _ = write!(out, "{res} = ");
            }
            let _ = write!(out, "func.call {}(", format_mlir_sym(callee));
            for (i, (v, _)) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{v}");
            }
            out.push_str(") : (");
            for (i, (_, ty)) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{ty}");
            }
            out.push_str(") -> ");
            match result {
                Some((_, rty)) => {
                    let _ = writeln!(out, "{rty}");
                }
                None => out.push_str("()\n"),
            }
        }
        MlirOp::AvocetDup {
            value,
            ty,
            avocet_ty,
        } => match mode {
            MlirPrintMode::Generic => {
                print_generic_op(
                    out,
                    "avocet.dup",
                    None,
                    &[(value.clone(), ty.clone())],
                    &[("ty".to_string(), MlirAttr::Str(avocet_ty.clone()))],
                );
            }
            MlirPrintMode::Pretty => {
                let _ = writeln!(out, "avocet.dup {value} : {ty} // {avocet_ty}");
            }
        },
        MlirOp::AvocetDrop {
            value,
            ty,
            avocet_ty,
        } => match mode {
            MlirPrintMode::Generic => {
                print_generic_op(
                    out,
                    "avocet.drop",
                    None,
                    &[(value.clone(), ty.clone())],
                    &[("ty".to_string(), MlirAttr::Str(avocet_ty.clone()))],
                );
            }
            MlirPrintMode::Pretty => {
                let _ = writeln!(out, "avocet.drop {value} : {ty} // {avocet_ty}");
            }
        },
        MlirOp::AvocetDropReuse {
            result,
            value,
            value_ty,
            avocet_ty,
        } => match mode {
            MlirPrintMode::Generic => {
                print_generic_op(
                    out,
                    "avocet.drop_reuse",
                    Some((result.clone(), MlirType::AvocetReuseToken)),
                    &[(value.clone(), value_ty.clone())],
                    &[("ty".to_string(), MlirAttr::Str(avocet_ty.clone()))],
                );
            }
            MlirPrintMode::Pretty => {
                let _ = writeln!(
                    out,
                    "{result} = avocet.drop_reuse {value} : {value_ty} -> !avocet.token // {avocet_ty}"
                );
            }
        },
        MlirOp::AvocetAllocAt {
            result,
            token,
            type_name,
            fields,
            preserved_fields,
            result_ty,
        } => {
            let mut operands = Vec::new();
            let mut field_names = Vec::new();
            if let Some(tok) = token {
                operands.push((tok.clone(), MlirType::AvocetReuseToken));
            }
            for (fname, fval, fty) in fields {
                field_names.push(fname.clone());
                operands.push((fval.clone(), fty.clone()));
            }
            let mut attrs = vec![
                ("ty".to_string(), MlirAttr::Str(type_name.clone())),
                (
                    "mode".to_string(),
                    MlirAttr::Str(if token.is_some() {
                        "reuse".to_string()
                    } else {
                        "cow".to_string()
                    }),
                ),
            ];
            if !field_names.is_empty() {
                attrs.push(("fields".to_string(), MlirAttr::StrArray(field_names)));
            }
            if !preserved_fields.is_empty() {
                attrs.push((
                    "preserved".to_string(),
                    MlirAttr::StrArray(preserved_fields.clone()),
                ));
            }
            match mode {
                MlirPrintMode::Generic => {
                    print_generic_op(
                        out,
                        "avocet.alloc_at",
                        Some((result.clone(), result_ty.clone())),
                        &operands,
                        &attrs,
                    );
                }
                MlirPrintMode::Pretty => {
                    let tok_s = token
                        .as_ref()
                        .map_or_else(|| "cow".to_string(), |t| format!("{t}"));
                    let _ = writeln!(
                        out,
                        "{result} = avocet.alloc_at {tok_s}, \"{type_name}\" : {result_ty}"
                    );
                }
            }
        }
        MlirOp::AvocetPromoteAtomic {
            value,
            ty,
            promote_fn,
        } => match mode {
            MlirPrintMode::Generic => {
                print_generic_op(
                    out,
                    "avocet.promote_atomic",
                    None,
                    &[(value.clone(), ty.clone())],
                    &[("promote_fn".to_string(), MlirAttr::Str(promote_fn.clone()))],
                );
            }
            MlirPrintMode::Pretty => {
                let _ = writeln!(
                    out,
                    "avocet.promote_atomic {value}, \"{promote_fn}\" : {ty}"
                );
            }
        },
        MlirOp::AvocetAssume {
            cond,
            contract_kind,
            expr_text,
        } => match mode {
            MlirPrintMode::Generic => {
                print_generic_op(
                    out,
                    "avocet.assume",
                    None,
                    &[(cond.clone(), MlirType::I1)],
                    &[
                        ("contract".to_string(), MlirAttr::Str(contract_kind.clone())),
                        ("expr".to_string(), MlirAttr::Str(expr_text.clone())),
                    ],
                );
            }
            MlirPrintMode::Pretty => {
                let _ = writeln!(out, "avocet.assume {cond} // {contract_kind}: {expr_text}");
            }
        },
        MlirOp::AvocetAssert {
            cond,
            contract_kind,
            expr_text,
        } => match mode {
            MlirPrintMode::Generic => {
                print_generic_op(
                    out,
                    "avocet.assert",
                    None,
                    &[(cond.clone(), MlirType::I1)],
                    &[
                        ("contract".to_string(), MlirAttr::Str(contract_kind.clone())),
                        ("expr".to_string(), MlirAttr::Str(expr_text.clone())),
                    ],
                );
            }
            MlirPrintMode::Pretty => {
                let _ = writeln!(out, "avocet.assert {cond} // {contract_kind}: {expr_text}");
            }
        },
        MlirOp::AvocetBoundsCheck {
            base,
            base_ty,
            base_name,
            index,
            index_ty,
            index_name,
        } => {
            let mut attrs = vec![("base".to_string(), MlirAttr::Str(base_name.clone()))];
            if let Some(iname) = index_name {
                attrs.push(("index".to_string(), MlirAttr::Str(iname.clone())));
            }
            match mode {
                MlirPrintMode::Generic => {
                    print_generic_op(
                        out,
                        "avocet.bounds_check",
                        None,
                        &[
                            (base.clone(), base_ty.clone()),
                            (index.clone(), index_ty.clone()),
                        ],
                        &attrs,
                    );
                }
                MlirPrintMode::Pretty => {
                    let _ = writeln!(
                        out,
                        "avocet.bounds_check {base}[{index}] : {base_ty}, {index_ty}"
                    );
                }
            }
        }
        MlirOp::AvocetParMap {
            result,
            inputs,
            result_ty,
            kernel_desc,
            ..
        } => match mode {
            MlirPrintMode::Generic => {
                print_generic_op(
                    out,
                    "avocet.par_map",
                    Some((result.clone(), result_ty.clone())),
                    inputs,
                    &[("kernel".to_string(), MlirAttr::Str(kernel_desc.clone()))],
                );
            }
            MlirPrintMode::Pretty => {
                let _ = writeln!(
                    out,
                    "{result} = avocet.par_map \"{kernel_desc}\" : {result_ty}"
                );
            }
        },
        MlirOp::AvocetParReduce {
            result,
            input,
            init,
            result_ty,
            op_desc,
            ..
        } => match mode {
            MlirPrintMode::Generic => {
                print_generic_op(
                    out,
                    "avocet.par_reduce",
                    Some((result.clone(), result_ty.clone())),
                    &[input.clone(), init.clone()],
                    &[("op".to_string(), MlirAttr::Str(op_desc.clone()))],
                );
            }
            MlirPrintMode::Pretty => {
                let _ = writeln!(
                    out,
                    "{result} = avocet.par_reduce {}, {} \"{op_desc}\" : {result_ty}",
                    input.0, init.0
                );
            }
        },
        MlirOp::AvocetTaskScope { result, args } => match mode {
            MlirPrintMode::Generic => {
                print_generic_op(out, "avocet.task.scope", result.clone(), args, &[]);
            }
            MlirPrintMode::Pretty => {
                if let Some((res, rty)) = result {
                    let _ = writeln!(out, "{res} = avocet.task.scope : {rty}");
                } else {
                    out.push_str("avocet.task.scope\n");
                }
            }
        },
        MlirOp::AvocetTaskSpawn { result, args } => match mode {
            MlirPrintMode::Generic => {
                print_generic_op(
                    out,
                    "avocet.task.spawn",
                    Some((result.clone(), MlirType::AvocetTaskHandle)),
                    args,
                    &[],
                );
            }
            MlirPrintMode::Pretty => {
                let _ = writeln!(out, "{result} = avocet.task.spawn : !avocet.task_handle");
            }
        },
        MlirOp::AvocetGeneric {
            op_name,
            result,
            operands,
            attrs,
        } => {
            print_generic_op(out, op_name, result.clone(), operands, attrs);
        }
    }
}

fn print_generic_op(
    out: &mut String,
    op_name: &str,
    result: Option<(MlirValue, MlirType)>,
    operands: &[(MlirValue, MlirType)],
    attrs: &[(String, MlirAttr)],
) {
    if let Some((res, _)) = &result {
        let _ = write!(out, "{res} = ");
    }
    let _ = write!(out, "\"{op_name}\"(");
    for (i, (v, _)) in operands.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{v}");
    }
    out.push(')');
    if !attrs.is_empty() {
        out.push(' ');
        print_attr_dict(out, attrs);
    }
    out.push_str(" : (");
    for (i, (_, ty)) in operands.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{ty}");
    }
    out.push_str(") -> ");
    match result {
        Some((_, rty)) => {
            let _ = writeln!(out, "{rty}");
        }
        None => out.push_str("()\n"),
    }
}

fn print_terminator(out: &mut String, term: &MlirTerminator) {
    out.push_str("    ");
    match term {
        MlirTerminator::Br { target } => {
            let _ = writeln!(out, "cf.br ^{target}");
        }
        MlirTerminator::CondBr {
            cond,
            then_target,
            else_target,
        } => {
            let _ = writeln!(out, "cf.cond_br {cond}, ^{then_target}, ^{else_target}");
        }
        MlirTerminator::Return {
            value: Some((v, ty)),
        } => {
            let _ = writeln!(out, "func.return {v} : {ty}");
        }
        MlirTerminator::Return { value: None } => {
            out.push_str("func.return\n");
        }
    }
}

fn print_attr_dict(out: &mut String, attrs: &[(String, MlirAttr)]) {
    out.push('{');
    for (i, (k, v)) in attrs.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{k} = {v}");
    }
    out.push('}');
}

/// Formats an MLIR `@symbol` identifier, quoting it when non-bare characters are present.
pub fn format_mlir_sym(name: &str) -> String {
    let valid_bare = !name.is_empty()
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$'));
    if valid_bare {
        format!("@{name}")
    } else {
        format!("@\"{}\"", escape_mlir_string(name))
    }
}

fn escape_mlir_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn normalize_mlir_float_literal(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
    if cleaned.contains('.') || cleaned.contains('e') || cleaned.contains('E') {
        cleaned
    } else {
        format!("{cleaned}.0")
    }
}
