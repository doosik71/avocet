use avocet_diag::ByteSpan;
use avocet_hir::{FnId, FnSig, HirConst, HirContract, LocalId, LocalInfo, Ty};
use avocet_parser::{AssignOp, BinaryOp, UnaryOp};
use serde::{Deserialize, Serialize};

/// Mid-level IR program ready for MVS verification and backend code generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirProgram {
    pub consts: Vec<HirConst>,
    pub functions: Vec<MirFn>,
    pub tests: Vec<MirTest>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirFn {
    pub sig: FnSig,
    pub locals: Vec<LocalInfo>,
    pub contracts: Vec<HirContract>,
    pub body: MirBlock,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirTest {
    pub name: String,
    pub locals: Vec<LocalInfo>,
    pub body: MirBlock,
    pub span: ByteSpan,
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
    BuiltinCast(Ty),
    BuiltinPrint,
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
    TupleLit(Vec<MirExpr>),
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
