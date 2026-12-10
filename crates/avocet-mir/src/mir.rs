use std::collections::BTreeSet;

use crate::async_lower::AsyncStateMachine;
use crate::cfg::MirCfgBody;
use crate::inline::InliningStats;
use crate::promote::{PromoteFnSpec, SpawnBoundaryPromotion};
use avocet_diag::ByteSpan;
use avocet_hir::{
    EnumId, FnId, FnSig, HirConst, HirContract, HirEnum, HirLambdaParam, HirPattern, HirStruct,
    HirTrait, HirUse, LocalId, LocalInfo, StructId, TraitId, Ty,
};
use avocet_parser::{AssignOp, BinaryOp, UnaryOp};
use serde::{Deserialize, Serialize};

/// Mid-level IR program ready for MVS verification and backend code generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirProgram {
    pub imports: Vec<HirUse>,
    pub consts: Vec<HirConst>,
    pub structs: Vec<HirStruct>,
    pub enums: Vec<HirEnum>,
    pub traits: Vec<HirTrait>,
    pub impls: Vec<MirImpl>,
    pub functions: Vec<MirFn>,
    pub tests: Vec<MirTest>,
    /// Compiler-generated `00 -> 01` object-tree atomic RC promotion functions (Week 26).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub promote_fns: Vec<PromoteFnSpec>,
    /// Audit table of `s.spawn` / `task.timeout` thread-boundary RC promotions (Week 26).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spawn_promotions: Vec<SpawnBoundaryPromotion>,
    /// Hot-loop inlining metrics collected during MIR optimization (Week 31).
    #[serde(default)]
    pub inlining_stats: InliningStats,
    /// Structs and enums of imported modules by their qualified names (`module.Type`), as
    /// in `HirProgram`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub imported_structs: Vec<HirStruct>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub imported_enums: Vec<HirEnum>,
    /// Imported calls whose owned parameters have been accounted for by Perceus.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub owned_imports: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirImpl {
    pub generic_params: Vec<String>,
    pub trait_id: Option<TraitId>,
    pub trait_name: Option<String>,
    pub target_type: Ty,
    pub methods: Vec<MirFn>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirFn {
    pub sig: FnSig,
    pub locals: Vec<LocalInfo>,
    pub contracts: Vec<HirContract>,
    pub body: MirBlock,
    pub cfg: MirCfgBody,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub async_sm: Option<AsyncStateMachine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirTest {
    pub name: String,
    pub locals: Vec<LocalInfo>,
    pub body: MirBlock,
    pub cfg: MirCfgBody,
    pub span: ByteSpan,
}

impl MirProgram {
    /// Verifies structural well-formedness of every lowered CFG in this program.
    pub fn verify_cfgs(&self) -> Result<(), String> {
        for f in &self.functions {
            f.cfg.verify()?;
        }
        for imp in &self.impls {
            for m in &imp.methods {
                m.cfg.verify()?;
            }
        }
        for t in &self.tests {
            t.cfg.verify()?;
        }
        Ok(())
    }

    /// Formats all CFG MIR bodies (functions, impl methods, and inline tests)
    /// into a deterministic textual MIR graph dump.
    pub fn dump_cfg(&self) -> String {
        let mut parts = Vec::new();
        for f in &self.functions {
            parts.push(f.cfg.dump());
        }
        for imp in &self.impls {
            for m in &imp.methods {
                parts.push(m.cfg.dump());
            }
        }
        for t in &self.tests {
            parts.push(t.cfg.dump());
        }
        parts.join("\n\n")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirBlock {
    pub stmts: Vec<MirStmt>,
    pub tail_expr: Option<Box<MirExpr>>,
    pub ty: Ty,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirStmt {
    Let {
        local_id: LocalId,
        value: MirExpr,
        span: ByteSpan,
    },
    Const(HirConst),
    Assign {
        target: MirExpr,
        op: AssignOp,
        value: MirExpr,
        span: ByteSpan,
    },
    Return {
        value: Option<MirExpr>,
        span: ByteSpan,
    },
    Assert {
        condition: MirExpr,
        message: Option<MirExpr>,
        span: ByteSpan,
    },
    While {
        condition: MirExpr,
        body: MirBlock,
        span: ByteSpan,
    },
    For {
        pattern: HirPattern,
        iterable: MirExpr,
        body: MirBlock,
        span: ByteSpan,
    },
    Defer {
        body: MirExpr,
        span: ByteSpan,
    },
    Expr(MirExpr),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirCallArg {
    pub expr: MirExpr,
    pub pass_by_mut: bool,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirCallee {
    Function(FnId),
    ImportedFunction {
        module: String,
        name: String,
    },
    Method {
        receiver: Box<MirExpr>,
        method: String,
        is_mut_self: bool,
    },
    BuiltinCast(Ty),
    BuiltinPrint,
    BuiltinOk,
    BuiltinErr,
    BuiltinSome,
    Dynamic(Box<MirExpr>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirExpr {
    pub kind: MirExprKind,
    pub ty: Ty,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirStringPart {
    Literal(String),
    Expr {
        expr: Box<MirExpr>,
        format_spec: Option<String>,
        span: ByteSpan,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirStructLitField {
    pub name: String,
    pub value: MirExpr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirMapEntry {
    pub key: MirExpr,
    pub value: MirExpr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirMatchArm {
    pub pattern: HirPattern,
    pub guard: Option<MirExpr>,
    pub body: MirExpr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirExprKind {
    IntLit(String),
    FloatLit(String),
    StringLit(String),
    StringInterp(Vec<MirStringPart>),
    BoolLit(bool),
    NoneLit,
    Local(LocalId),
    ConstRef {
        name: String,
        decl_span: ByteSpan,
    },
    FnRef(FnId),
    ResultRef,
    ListLit(Vec<MirExpr>),
    MapLit(Vec<MirMapEntry>),
    TupleLit(Vec<MirExpr>),
    StructLit {
        struct_id: Option<StructId>,
        enum_variant: Option<(EnumId, String)>,
        fields: Vec<MirStructLitField>,
    },
    EnumVariant {
        enum_id: EnumId,
        variant: String,
    },
    Lambda {
        params: Vec<HirLambdaParam>,
        body: Box<MirExpr>,
    },
    Match {
        scrutinee: Box<MirExpr>,
        arms: Vec<MirMatchArm>,
    },
    Unary {
        op: UnaryOp,
        operand: Box<MirExpr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<MirExpr>,
        right: Box<MirExpr>,
    },
    Call {
        callee: MirCallee,
        args: Vec<MirCallArg>,
    },
    Field {
        base: Box<MirExpr>,
        field: String,
    },
    Index {
        base: Box<MirExpr>,
        index: Box<MirExpr>,
    },
    Try(Box<MirExpr>),
    Old {
        inner: Box<MirExpr>,
        raw_text: String,
    },
    If {
        condition: Box<MirExpr>,
        then_branch: MirBlock,
        else_branch: Option<Box<MirExpr>>,
    },
    Block(MirBlock),
    AsyncBlock(MirBlock),
    Error,
}

/// Root storage place of an lvalue expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootPlace {
    Local(LocalId),
    Const { name: String, decl_span: ByteSpan },
    NonPlace,
}

impl MirExpr {
    /// Extracts the root storage binding for an expression (`x`, `x.f`, `x[i]`).
    pub fn root_place(&self) -> RootPlace {
        match &self.kind {
            MirExprKind::Local(id) => RootPlace::Local(*id),
            MirExprKind::ConstRef { name, decl_span } => RootPlace::Const {
                name: name.clone(),
                decl_span: *decl_span,
            },
            MirExprKind::Field { base, .. } | MirExprKind::Index { base, .. } => base.root_place(),
            _ => RootPlace::NonPlace,
        }
    }
}
