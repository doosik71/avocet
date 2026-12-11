use avocet_diag::ByteSpan;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Program {
    pub items: Vec<Item>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Item {
    Use(UseDecl),
    Const(ConstDecl),
    Struct(StructDecl),
    Enum(EnumDecl),
    Trait(TraitDecl),
    Impl(ImplDecl),
    Fn(FnDecl),
    ExternFn(ExternFnDecl),
    Test(TestDecl),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternFnDecl {
    pub is_pub: bool,
    pub signature: FnSignature,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenericBound {
    pub param: Ident,
    pub traits: Vec<Path>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraitDecl {
    pub is_pub: bool,
    pub name: Ident,
    pub generic_params: Vec<Ident>,
    #[serde(default)]
    pub generic_bounds: Vec<GenericBound>,
    pub methods: Vec<FnSignature>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FnSignature {
    pub is_async: bool,
    pub name: Ident,
    pub generic_params: Vec<Ident>,
    #[serde(default)]
    pub generic_bounds: Vec<GenericBound>,
    pub params: Vec<Param>,
    pub return_type: Option<TypeExpr>,
    pub contracts: Vec<ContractClause>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImplDecl {
    pub generic_params: Vec<Ident>,
    #[serde(default)]
    pub generic_bounds: Vec<GenericBound>,
    pub trait_path: Option<Path>,
    pub trait_generic_args: Vec<TypeExpr>,
    pub target_type: TypeExpr,
    pub methods: Vec<FnDecl>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructDecl {
    pub is_pub: bool,
    pub name: Ident,
    pub generic_params: Vec<Ident>,
    #[serde(default)]
    pub generic_bounds: Vec<GenericBound>,
    pub fields: Vec<StructField>,
    pub invariants: Vec<InvariantClause>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructField {
    pub is_pub: bool,
    pub name: Ident,
    pub ty: TypeExpr,
    pub default: Option<Expr>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantClause {
    pub condition: Expr,
    /// Original source text of the invariant clause (for AI-JSON `context_symbols` and MCP).
    pub raw_text: String,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumDecl {
    pub is_pub: bool,
    pub name: Ident,
    pub generic_params: Vec<Ident>,
    #[serde(default)]
    pub generic_bounds: Vec<GenericBound>,
    pub variants: Vec<EnumVariant>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumVariant {
    pub name: Ident,
    pub kind: EnumVariantKind,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnumVariantKind {
    Unit,
    Tuple(Vec<TypeExpr>),
    Struct(Vec<StructField>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ident {
    pub name: String,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Path {
    pub segments: Vec<Ident>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UseDecl {
    pub path: Path,
    pub alias: Option<Ident>,
    /// RFC-0004 foreign import source (`use c "sqlite3.h"` / `use py "numpy"`); `None` for
    /// ordinary Avocet module imports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign: Option<ForeignSource>,
    pub span: ByteSpan,
}

/// Foreign language of a `use c "..."` / `use py "..."` import (RFC-0004).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ForeignLang {
    /// `use c "header.h"`: C header imported directly (zero-cost native ABI).
    C,
    /// `use py "module"`: CPython module bound in-process through the C-API.
    Py,
}

impl ForeignLang {
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::C => "c",
            Self::Py => "py",
        }
    }
}

/// Foreign import source string of a `use c "..."` / `use py "..."` declaration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignSource {
    pub lang: ForeignLang,
    /// Header path (`sqlite3.h`) or Python module name (`numpy`).
    pub source: String,
    pub source_span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConstDecl {
    pub is_pub: bool,
    pub name: Ident,
    pub ty: TypeExpr,
    pub value: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FnDecl {
    pub is_pub: bool,
    pub is_async: bool,
    pub name: Ident,
    pub generic_params: Vec<Ident>,
    #[serde(default)]
    pub generic_bounds: Vec<GenericBound>,
    pub params: Vec<Param>,
    pub return_type: Option<TypeExpr>,
    pub contracts: Vec<ContractClause>,
    pub body: Block,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Param {
    pub name: Ident,
    pub is_mut: bool,
    pub is_self: bool,
    pub ty: TypeExpr,
    pub default: Option<Expr>,
    pub span: ByteSpan,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContractKind {
    Requires,
    Ensures,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractClause {
    pub kind: ContractKind,
    pub condition: Expr,
    /// Original source text of the contract clause (preserved for AI-JSON `context_symbols` and MCP).
    pub raw_text: String,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestDecl {
    pub name: String,
    pub name_span: ByteSpan,
    pub body: Block,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeExpr {
    pub kind: TypeKind,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TypeKind {
    Named {
        path: Path,
        generic_args: Vec<TypeExpr>,
    },
    List(Box<TypeExpr>),
    Map {
        key: Box<TypeExpr>,
        value: Box<TypeExpr>,
    },
    Tuple(Vec<TypeExpr>),
    Optional(Box<TypeExpr>),
    Fn {
        params: Vec<TypeExpr>,
        return_type: Option<Box<TypeExpr>>,
    },
    SelfType,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub tail_expr: Option<Box<Expr>>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stmt {
    Let(LetStmt),
    Const(ConstDecl),
    Return(ReturnStmt),
    Assert(AssertStmt),
    While(WhileStmt),
    For(ForStmt),
    Defer(DeferStmt),
    Assign(AssignStmt),
    Expr(Expr),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetStmt {
    pub is_mut: bool,
    /// The bound name; for a destructuring `let` it is empty and spans the pattern.
    pub name: Ident,
    /// `let (a, b) = …`: a destructuring pattern in place of a single name.
    pub pattern: Option<Pattern>,
    pub ty: Option<TypeExpr>,
    pub value: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReturnStmt {
    pub value: Option<Expr>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertStmt {
    pub condition: Expr,
    pub message: Option<Expr>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhileStmt {
    pub condition: Expr,
    pub body: Block,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForStmt {
    pub pattern: Pattern,
    pub iterable: Expr,
    pub body: Block,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferStmt {
    pub body: Expr,
    pub span: ByteSpan,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AssignOp {
    Assign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignStmt {
    pub target: Expr,
    pub op: AssignOp,
    pub value: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StringPart {
    Literal(String),
    Expr {
        expr: Box<Expr>,
        format_spec: Option<String>,
        span: ByteSpan,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructLitField {
    pub name: Ident,
    pub value: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapEntry {
    pub key: Expr,
    pub value: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LambdaParam {
    pub name: Ident,
    pub is_mut: bool,
    pub ty: Option<TypeExpr>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Expr>,
    pub body: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pattern {
    pub kind: PatternKind,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldPattern {
    pub name: Ident,
    pub pattern: Option<Pattern>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PatternKind {
    Wildcard,
    IntLit(String),
    FloatLit(String),
    StringLit(String),
    BoolLit(bool),
    NoneLit,
    Ident(Ident),
    Tuple(Vec<Pattern>),
    Variant {
        path: Path,
        args: Vec<Pattern>,
    },
    Struct {
        path: Path,
        fields: Vec<FieldPattern>,
    },
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExprKind {
    IntLit(String),
    FloatLit(String),
    StringLit(String),
    StringInterp(Vec<StringPart>),
    BoolLit(bool),
    NoneLit,
    Ident(Ident),
    ListLit(Vec<Expr>),
    MapLit(Vec<MapEntry>),
    TupleLit(Vec<Expr>),
    StructLit {
        path: Path,
        /// Explicit type arguments: `Box<str> { value: "a" }`.
        generic_args: Vec<TypeExpr>,
        fields: Vec<StructLitField>,
    },
    Lambda {
        params: Vec<LambdaParam>,
        body: Box<Expr>,
    },
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Call {
        callee: Box<Expr>,
        generic_args: Vec<TypeExpr>,
        args: Vec<Expr>,
    },
    Field {
        base: Box<Expr>,
        field: Ident,
    },
    Index {
        base: Box<Expr>,
        index: Box<Expr>,
    },
    Try(Box<Expr>),
    Old {
        inner: Box<Expr>,
        raw_text: String,
    },
    If {
        condition: Box<Expr>,
        then_branch: Block,
        else_branch: Option<ElseBranch>,
    },
    Block(Block),
    AsyncBlock(Block),
    /// RFC-0004 `ffi { ... }` block: the only place raw C/Python calls run. Heap buffers passed
    /// to foreign calls inside it are auto-pinned (`flags.pinned = 1`) for the call duration.
    FfiBlock(Block),
    /// Diverging `return [expr]` in expression position (e.g. `opt ?? return Err(e)`).
    Return(Option<Box<Expr>>),
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ElseBranch {
    Block(Block),
    If(Box<Expr>),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    Not,
    Neg,
    Await,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOp {
    Coalesce,
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}
