//! Parse Rust source into the scalar IR consumed by transpile.py.

use std::io::{self, Read};
use std::process::ExitCode;

use serde_json::{Value, json};
use syn::{
    BinOp, Block, Expr, FnArg, Item, Lit, Pat, ReturnType, Stmt, Type, UnOp, Visibility,
    spanned::Spanned,
};

type Result<T> = syn::Result<T>;

fn unsupported<T>(node: &impl Spanned, message: &str) -> Result<T> {
    Err(syn::Error::new(node.span(), message))
}

fn scalar(ty: &Type) -> Result<&'static str> {
    match ty {
        Type::Path(path) if path.qself.is_none() && path.path.is_ident("i64") => Ok("i64"),
        Type::Path(path) if path.qself.is_none() && path.path.is_ident("bool") => Ok("bool"),
        _ => unsupported(ty, "expected i64 or bool"),
    }
}

fn binding(pattern: &Pat) -> Result<String> {
    match pattern {
        Pat::Ident(name)
            if name.attrs.is_empty()
                && name.by_ref.is_none()
                && name.mutability.is_none()
                && name.subpat.is_none() =>
        {
            Ok(name.ident.to_string())
        }
        _ => unsupported(pattern, "expected an immutable name"),
    }
}

fn literal(lit: &Lit, negative: bool) -> Result<Value> {
    match lit {
        Lit::Bool(value) if !negative => Ok(json!(["literal", value.value])),
        Lit::Int(value) if matches!(value.suffix(), "" | "i64") => {
            let magnitude = value.base10_parse::<i128>()?;
            let signed = if negative { -magnitude } else { magnitude };
            let number = i64::try_from(signed)
                .map_err(|_| syn::Error::new(value.span(), "integer outside i64 range"))?;
            Ok(json!(["literal", number]))
        }
        _ => unsupported(lit, "expected a bool or i64 literal"),
    }
}

fn expression(expr: &Expr) -> Result<Value> {
    match expr {
        Expr::Lit(node) if node.attrs.is_empty() => literal(&node.lit, false),
        Expr::Path(node) if node.attrs.is_empty() && node.qself.is_none() => {
            match node.path.get_ident() {
                Some(name) => Ok(json!(["name", name.to_string()])),
                None => unsupported(expr, "expected an unqualified name"),
            }
        }
        Expr::Paren(node) if node.attrs.is_empty() => expression(&node.expr),
        Expr::Unary(node) if node.attrs.is_empty() => {
            let operator = match node.op {
                UnOp::Neg(_) => {
                    if let Expr::Lit(lit) = node.expr.as_ref() {
                        if lit.attrs.is_empty() {
                            return literal(&lit.lit, true);
                        }
                    }
                    "-"
                }
                UnOp::Not(_) => "not",
                _ => return unsupported(expr, "unsupported unary operator"),
            };
            Ok(json!(["unary", operator, expression(&node.expr)?]))
        }
        Expr::Binary(node) if node.attrs.is_empty() => {
            let operator = match node.op {
                BinOp::Add(_) => "+",
                BinOp::Sub(_) => "-",
                BinOp::Mul(_) => "*",
                BinOp::Eq(_) => "==",
                BinOp::Ne(_) => "!=",
                BinOp::Lt(_) => "<",
                BinOp::Le(_) => "<=",
                BinOp::Gt(_) => ">",
                BinOp::Ge(_) => ">=",
                BinOp::And(_) => "and",
                BinOp::Or(_) => "or",
                _ => return unsupported(expr, "unsupported binary operator"),
            };
            Ok(json!([
                "binary",
                operator,
                expression(&node.left)?,
                expression(&node.right)?
            ]))
        }
        Expr::If(node) if node.attrs.is_empty() => {
            let Some((_, otherwise)) = &node.else_branch else {
                return unsupported(expr, "conditional value requires an else branch");
            };
            Ok(json!([
                "choose",
                expression(&node.cond)?,
                block_value(&node.then_branch)?,
                expression(otherwise)?
            ]))
        }
        Expr::Block(node) if node.attrs.is_empty() && node.label.is_none() => {
            block_value(&node.block)
        }
        _ => unsupported(expr, "unsupported Rust expression"),
    }
}

fn block_value(block: &Block) -> Result<Value> {
    match block.stmts.as_slice() {
        [Stmt::Expr(expr, None)] => expression(expr),
        _ => unsupported(
            block,
            "conditional values must contain one expression per branch",
        ),
    }
}

fn assertion(mac: &syn::Macro) -> Result<Value> {
    if !mac.path.is_ident("assert") {
        return unsupported(mac, "only assert!(condition) is supported");
    }
    Ok(json!([
        "assert",
        expression(&syn::parse2::<Expr>(mac.tokens.clone())?)?
    ]))
}

fn statement_expr(expr: &Expr, tail: bool) -> Result<Value> {
    match expr {
        Expr::Return(node) if node.attrs.is_empty() => {
            let Some(value) = &node.expr else {
                return unsupported(expr, "expected a return value");
            };
            Ok(json!(["return", expression(value)?]))
        }
        Expr::If(node) if node.attrs.is_empty() => {
            let otherwise = match &node.else_branch {
                Some((_, expr)) => match expr.as_ref() {
                    Expr::Block(block) if block.attrs.is_empty() && block.label.is_none() => {
                        statements(&block.block, tail)?
                    }
                    Expr::If(_) => vec![statement_expr(expr, tail)?],
                    _ => return unsupported(expr, "unsupported else branch"),
                },
                None => vec![],
            };
            Ok(json!([
                "if",
                expression(&node.cond)?,
                statements(&node.then_branch, tail)?,
                otherwise
            ]))
        }
        Expr::Macro(node) if !tail && node.attrs.is_empty() => assertion(&node.mac),
        _ if tail => Ok(json!(["return", expression(expr)?])),
        _ => unsupported(expr, "unsupported Rust statement"),
    }
}

fn statements(block: &Block, returns_value: bool) -> Result<Vec<Value>> {
    block
        .stmts
        .iter()
        .enumerate()
        .map(|(index, stmt)| match stmt {
            Stmt::Local(local) if local.attrs.is_empty() => {
                let Some(init) = &local.init else {
                    return unsupported(stmt, "binding requires an initializer");
                };
                if init.diverge.is_some() {
                    return unsupported(stmt, "let-else is unsupported");
                }
                let (name, ty) = match &local.pat {
                    Pat::Type(typed) if typed.attrs.is_empty() => {
                        (binding(&typed.pat)?, Some(scalar(&typed.ty)?))
                    }
                    pat => (binding(pat)?, None),
                };
                Ok(json!(["let", name, ty, expression(&init.expr)?]))
            }
            Stmt::Macro(node) if node.attrs.is_empty() => assertion(&node.mac),
            Stmt::Expr(expr, semi) => {
                let tail = returns_value && semi.is_none() && index + 1 == block.stmts.len();
                statement_expr(expr, tail)
            }
            _ => unsupported(stmt, "unsupported Rust statement"),
        })
        .collect()
}

fn parse(source: &str) -> Result<Vec<Value>> {
    let file = syn::parse_file(source)?;
    if !file.attrs.is_empty() {
        return unsupported(&file.attrs[0], "file attributes are unsupported");
    }
    file.items
        .iter()
        .map(|item| {
            let Item::Fn(function) = item else {
                return unsupported(item, "only free functions are supported");
            };
            let sig = &function.sig;
            if function
                .attrs
                .iter()
                .any(|attr| !attr.path().is_ident("doc"))
                || !matches!(function.vis, Visibility::Public(_) | Visibility::Inherited)
                || sig.constness.is_some()
                || sig.asyncness.is_some()
                || sig.unsafety.is_some()
                || sig.abi.is_some()
                || sig.variadic.is_some()
                || !sig.generics.params.is_empty()
                || sig.generics.where_clause.is_some()
            {
                return unsupported(item, "expected a plain scalar function");
            }
            let ReturnType::Type(_, ty) = &sig.output else {
                return unsupported(sig, "expected a return type");
            };
            let args = sig
                .inputs
                .iter()
                .map(|arg| {
                    let FnArg::Typed(arg) = arg else {
                        return unsupported(arg, "method receivers are unsupported");
                    };
                    if !arg.attrs.is_empty() {
                        return unsupported(arg, "parameter attributes are unsupported");
                    }
                    Ok(json!([binding(&arg.pat)?, scalar(&arg.ty)?]))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(json!([
                sig.ident.to_string(),
                args,
                scalar(ty)?,
                statements(&function.block, true)?,
                matches!(function.vis, Visibility::Public(_))
            ]))
        })
        .collect()
}

fn run() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let mut source = String::new();
    io::stdin().read_to_string(&mut source)?;
    println!("{}", serde_json::to_string(&parse(&source)?)?);
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
