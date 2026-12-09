use avocet_diag::{ByteSpan, ContextSymbol};
use avocet_parser::{AssignOp, BinaryOp, ContractKind, UnaryOp};
use serde::{Deserialize, Serialize};

use crate::ty::Ty;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FnId(pub usize);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StructId(pub usize);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EnumId(pub usize);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TraitId(pub usize);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LocalId(pub usize);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BindingOrigin {
    /// Local `let` binding; stores exact byte offset where `"mut "` can be inserted.
    Let { insert_mut_at: usize },
    /// Function parameter; stores exact byte offset right before its type annotation.
    Param { insert_mut_at: usize },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalInfo {
    pub id: LocalId,
    pub name: String,
    pub is_mut: bool,
    pub ty: Ty,
    pub decl_span: ByteSpan,
    pub origin: BindingOrigin,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirParam {
    pub local_id: LocalId,
    pub name: String,
    pub is_mut: bool,
    pub is_self: bool,
    pub ty: Ty,
    pub has_default: bool,
    pub span: ByteSpan,
    pub insert_mut_at: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirContract {
    pub kind: ContractKind,
    pub condition: HirExpr,
    pub raw_text: String,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FnSig {
    pub id: FnId,
    pub is_pub: bool,
    pub is_async: bool,
    pub name: String,
    pub generic_params: Vec<String>,
    #[serde(default)]
    pub generic_bounds: Vec<(String, String)>,
    pub params: Vec<HirParam>,
    pub return_type: Ty,
    pub contract_texts: Vec<String>,
    pub span: ByteSpan,
}

impl FnSig {
    pub fn format_signature(&self) -> String {
        let mut out = String::new();
        if self.is_pub {
            out.push_str("pub ");
        }
        if self.is_async {
            out.push_str("async ");
        }
        out.push_str("fn ");
        out.push_str(&self.name);
        if !self.generic_params.is_empty() {
            out.push('<');
            for (i, g) in self.generic_params.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(g);
                let traits: Vec<&str> = self
                    .generic_bounds
                    .iter()
                    .filter(|(p, _)| p == g)
                    .map(|(_, t)| t.as_str())
                    .collect();
                if !traits.is_empty() {
                    out.push_str(": ");
                    out.push_str(&traits.join(" + "));
                }
            }
            out.push('>');
        }
        out.push('(');
        for (i, p) in self.params.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            if p.is_self {
                if p.is_mut {
                    out.push_str("mut self");
                } else {
                    out.push_str("self");
                }
            } else {
                out.push_str(&p.name);
                out.push_str(": ");
                if p.is_mut {
                    out.push_str("mut ");
                }
                out.push_str(&p.ty.to_string());
            }
        }
        out.push(')');
        if self.return_type != Ty::Unit {
            out.push_str(" -> ");
            out.push_str(&self.return_type.to_string());
        }
        out
    }

    pub fn to_context_symbol(&self) -> ContextSymbol {
        ContextSymbol {
            name: self.name.clone(),
            signature: self.format_signature(),
            contracts: self.contract_texts.clone(),
        }
    }

    pub fn min_arity(&self) -> usize {
        self.params.iter().filter(|p| !p.has_default).count()
    }

    pub fn max_arity(&self) -> usize {
        self.params.len()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirConst {
    pub is_pub: bool,
    pub name: String,
    pub ty: Ty,
    pub value: HirExpr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirFn {
    pub sig: FnSig,
    pub locals: Vec<LocalInfo>,
    pub contracts: Vec<HirContract>,
    pub body: HirBlock,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirTest {
    pub name: String,
    pub locals: Vec<LocalInfo>,
    pub body: HirBlock,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirStructField {
    pub is_pub: bool,
    pub name: String,
    pub ty: Ty,
    pub default: Option<HirExpr>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirInvariant {
    pub condition: HirExpr,
    pub raw_text: String,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirStruct {
    pub id: StructId,
    pub is_pub: bool,
    pub name: String,
    pub generic_params: Vec<String>,
    pub fields: Vec<HirStructField>,
    pub invariants: Vec<HirInvariant>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HirEnumVariantKind {
    Unit,
    Tuple(Vec<Ty>),
    Struct(Vec<HirStructField>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirEnumVariant {
    pub name: String,
    pub kind: HirEnumVariantKind,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirEnum {
    pub id: EnumId,
    pub is_pub: bool,
    pub name: String,
    pub generic_params: Vec<String>,
    pub variants: Vec<HirEnumVariant>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirUse {
    pub path: Vec<String>,
    pub alias: String,
    pub span: ByteSpan,
    /// RFC-0004 foreign import metadata (`use c "sqlite3.h"` / `use py "numpy"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign: Option<HirForeignImport>,
}

/// Resolved `use c "..."` / `use py "..."` import.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirForeignImport {
    pub lang: avocet_parser::ForeignLang,
    /// Header path or Python module name exactly as written in the source.
    pub source: String,
    /// Module path recorded on calls (`c:sqlite3.h`, `py:numpy`).
    pub module: String,
    /// Absolute header path when `use c` resolved a header on disk (Week 41 scanner).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    /// Number of C function prototypes projected from the resolved header.
    #[serde(default)]
    pub projected_fns: usize,
    /// Native library linked for this import (`sqlite3.h` → `sqlite3`); `None` for C runtime
    /// headers. Overridden by `avocet build --link` (Week 42).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// C prototypes this program actually calls, in name order: the code generators declare
    /// exactly these symbols with the C ABI (Week 42).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub functions: Vec<avocet_ffi::CFnSig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirTrait {
    pub id: TraitId,
    pub is_pub: bool,
    pub name: String,
    pub generic_params: Vec<String>,
    pub methods: Vec<FnSig>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirImpl {
    pub generic_params: Vec<String>,
    pub trait_id: Option<TraitId>,
    pub trait_name: Option<String>,
    pub target_type: Ty,
    pub methods: Vec<HirFn>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirProgram {
    pub imports: Vec<HirUse>,
    pub consts: Vec<HirConst>,
    pub structs: Vec<HirStruct>,
    pub enums: Vec<HirEnum>,
    pub traits: Vec<HirTrait>,
    pub impls: Vec<HirImpl>,
    pub functions: Vec<HirFn>,
    pub tests: Vec<HirTest>,
    /// The structs of the modules this program imports, named as it spells them
    /// (`module.Type`), with the types their fields mention qualified the same way.
    #[serde(default)]
    pub imported_structs: Vec<HirStruct>,
    /// The enums of the modules this program imports, named like `imported_structs`.
    #[serde(default)]
    pub imported_enums: Vec<HirEnum>,
}

impl HirProgram {
    pub fn fn_sig(&self, id: FnId) -> Option<&FnSig> {
        self.functions.get(id.0).map(|f| &f.sig)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirBlock {
    pub stmts: Vec<HirStmt>,
    pub tail_expr: Option<Box<HirExpr>>,
    pub ty: Ty,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HirStmt {
    Let {
        local_id: LocalId,
        value: HirExpr,
        span: ByteSpan,
    },
    Const(HirConst),
    Return {
        value: Option<HirExpr>,
        span: ByteSpan,
    },
    Assert {
        condition: HirExpr,
        message: Option<HirExpr>,
        span: ByteSpan,
    },
    While {
        condition: HirExpr,
        body: HirBlock,
        span: ByteSpan,
    },
    For {
        pattern: HirPattern,
        iterable: HirExpr,
        body: HirBlock,
        span: ByteSpan,
    },
    Defer {
        body: HirExpr,
        span: ByteSpan,
    },
    Assign {
        target: HirExpr,
        op: AssignOp,
        value: HirExpr,
        span: ByteSpan,
    },
    Expr(HirExpr),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirExpr {
    pub kind: HirExprKind,
    pub ty: Ty,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HirCallee {
    Function(FnId),
    ImportedFunction {
        module: String,
        name: String,
        param_muts: Vec<bool>,
    },
    Method {
        receiver: Box<HirExpr>,
        method: String,
        is_mut_self: bool,
        param_muts: Vec<bool>,
    },
    BuiltinCast(Ty),
    BuiltinPrint,
    BuiltinOk,
    BuiltinErr,
    BuiltinSome,
    Dynamic(Box<HirExpr>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HirStringPart {
    Literal(String),
    Expr {
        expr: Box<HirExpr>,
        format_spec: Option<String>,
        span: ByteSpan,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirStructLitField {
    pub name: String,
    pub value: HirExpr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirMapEntry {
    pub key: HirExpr,
    pub value: HirExpr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirLambdaParam {
    pub local_id: LocalId,
    pub name: String,
    pub is_mut: bool,
    pub ty: Ty,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirMatchArm {
    pub pattern: HirPattern,
    pub guard: Option<HirExpr>,
    pub body: HirExpr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirPattern {
    pub kind: HirPatternKind,
    pub ty: Ty,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HirPatternKind {
    Wildcard,
    IntLit(String),
    FloatLit(String),
    StringLit(String),
    BoolLit(bool),
    NoneLit,
    Binding(LocalId),
    Tuple(Vec<HirPattern>),
    Some(Box<HirPattern>),
    Ok(Box<HirPattern>),
    Err(Box<HirPattern>),
    EnumVariant {
        enum_id: Option<EnumId>,
        enum_name: String,
        variant: String,
        args: Vec<HirPattern>,
    },
    StructVariant {
        enum_id: Option<EnumId>,
        enum_name: String,
        variant: String,
        fields: Vec<(String, HirPattern)>,
    },
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HirExprKind {
    IntLit(String),
    FloatLit(String),
    StringLit(String),
    StringInterp(Vec<HirStringPart>),
    BoolLit(bool),
    NoneLit,
    Local(LocalId),
    ConstRef {
        name: String,
        decl_span: ByteSpan,
    },
    FnRef(FnId),
    ResultRef,
    ListLit(Vec<HirExpr>),
    MapLit(Vec<HirMapEntry>),
    TupleLit(Vec<HirExpr>),
    StructLit {
        struct_id: Option<StructId>,
        enum_variant: Option<(EnumId, String)>,
        fields: Vec<HirStructLitField>,
    },
    EnumVariant {
        enum_id: EnumId,
        variant: String,
    },
    Lambda {
        params: Vec<HirLambdaParam>,
        body: Box<HirExpr>,
    },
    Match {
        scrutinee: Box<HirExpr>,
        arms: Vec<HirMatchArm>,
    },
    Unary {
        op: UnaryOp,
        operand: Box<HirExpr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<HirExpr>,
        right: Box<HirExpr>,
    },
    Call {
        callee: HirCallee,
        args: Vec<HirExpr>,
    },
    Field {
        base: Box<HirExpr>,
        field: String,
        field_span: ByteSpan,
    },
    Index {
        base: Box<HirExpr>,
        index: Box<HirExpr>,
    },
    Try(Box<HirExpr>),
    Old {
        inner: Box<HirExpr>,
        raw_text: String,
    },
    If {
        condition: Box<HirExpr>,
        then_branch: HirBlock,
        else_branch: Option<Box<HirExpr>>,
    },
    Block(HirBlock),
    AsyncBlock(HirBlock),
    Error,
}
