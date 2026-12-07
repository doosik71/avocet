use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Static type representation in Avocet HIR.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Ty {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    F32,
    F64,
    Bool,
    Str,
    Unit,
    List(Box<Ty>),
    Map {
        key: Box<Ty>,
        value: Box<Ty>,
    },
    Tuple(Vec<Ty>),
    Optional(Box<Ty>),
    Result {
        ok: Box<Ty>,
        err: Box<Ty>,
    },
    Fn {
        params: Vec<Ty>,
        ret: Box<Ty>,
    },
    /// User-defined or unresolved named type (e.g. struct/enum/generic param).
    Named {
        name: String,
        args: Vec<Ty>,
    },
    /// Sentinel type used for error recovery so a single error does not cascade.
    Error,
}

impl Ty {
    pub fn from_primitive_name(name: &str) -> Option<Self> {
        match name {
            "i8" => Some(Self::I8),
            "i16" => Some(Self::I16),
            "i32" => Some(Self::I32),
            "i64" => Some(Self::I64),
            "u8" => Some(Self::U8),
            "u16" => Some(Self::U16),
            "u32" => Some(Self::U32),
            "u64" => Some(Self::U64),
            "f32" => Some(Self::F32),
            "f64" => Some(Self::F64),
            "bool" => Some(Self::Bool),
            "str" => Some(Self::Str),
            _ => None,
        }
    }

    pub const fn is_int(&self) -> bool {
        matches!(
            self,
            Self::I8
                | Self::I16
                | Self::I32
                | Self::I64
                | Self::U8
                | Self::U16
                | Self::U32
                | Self::U64
        )
    }

    pub const fn is_float(&self) -> bool {
        matches!(self, Self::F32 | Self::F64)
    }

    pub const fn is_numeric(&self) -> bool {
        self.is_int() || self.is_float()
    }

    pub const fn is_error(&self) -> bool {
        matches!(self, Self::Error)
    }

    /// Strict Avocet type compatibility check (no implicit numeric casting).
    pub fn is_assignable_from(&self, actual: &Self) -> bool {
        if self.is_error() || actual.is_error() {
            return true;
        }
        if self == actual {
            return true;
        }
        match (self, actual) {
            // `T?` accepts `U?` when `T` accepts `U`, as well as bare `T`
            (Self::Optional(inner1), Self::Optional(inner2)) => inner1.is_assignable_from(inner2),
            (Self::Optional(inner), other) => inner.is_assignable_from(other),
            (Self::Result { ok: o1, err: e1 }, Self::Result { ok: o2, err: e2 }) => {
                o1.is_assignable_from(o2) && e1.is_assignable_from(e2)
            }
            (Self::List(a), Self::List(b)) => a.is_assignable_from(b),
            (Self::Map { key: k1, value: v1 }, Self::Map { key: k2, value: v2 }) => {
                k1.is_assignable_from(k2) && v1.is_assignable_from(v2)
            }
            (Self::Tuple(a), Self::Tuple(b)) if a.len() == b.len() => {
                a.iter().zip(b.iter()).all(|(x, y)| x.is_assignable_from(y))
            }
            (
                Self::Fn {
                    params: p1,
                    ret: r1,
                },
                Self::Fn {
                    params: p2,
                    ret: r2,
                },
            ) if p1.len() == p2.len() => {
                p1.iter()
                    .zip(p2.iter())
                    .all(|(x, y)| x.is_assignable_from(y))
                    && r1.is_assignable_from(r2)
            }
            (Self::Named { name: n1, args: a1 }, Self::Named { name: n2, args: a2 })
                if n1 == n2 && a1.len() == a2.len() =>
            {
                a1.iter()
                    .zip(a2.iter())
                    .all(|(x, y)| x.is_assignable_from(y))
            }
            _ => false,
        }
    }

    /// Returns the base type name if this is a `Ty::Named`.
    pub fn named_type_name(&self) -> Option<&str> {
        match self {
            Self::Named { name, .. } => Some(name.as_str()),
            _ => None,
        }
    }

    /// Substitutes generic type parameters (e.g. `T -> i64`) recursively.
    pub fn substitute(&self, mapping: &HashMap<String, Self>) -> Self {
        if mapping.is_empty() {
            return self.clone();
        }
        match self {
            Self::Named { name, args } => {
                if args.is_empty()
                    && let Some(bound) = mapping.get(name)
                {
                    return bound.clone();
                }
                Self::Named {
                    name: name.clone(),
                    args: args.iter().map(|a| a.substitute(mapping)).collect(),
                }
            }
            Self::List(inner) => Self::List(Box::new(inner.substitute(mapping))),
            Self::Map { key, value } => Self::Map {
                key: Box::new(key.substitute(mapping)),
                value: Box::new(value.substitute(mapping)),
            },
            Self::Tuple(elems) => {
                Self::Tuple(elems.iter().map(|e| e.substitute(mapping)).collect())
            }
            Self::Optional(inner) => Self::Optional(Box::new(inner.substitute(mapping))),
            Self::Result { ok, err } => Self::Result {
                ok: Box::new(ok.substitute(mapping)),
                err: Box::new(err.substitute(mapping)),
            },
            Self::Fn { params, ret } => Self::Fn {
                params: params.iter().map(|p| p.substitute(mapping)).collect(),
                ret: Box::new(ret.substitute(mapping)),
            },
            other => other.clone(),
        }
    }

    /// Attempts to infer generic parameter bindings by matching `pattern` against `actual`.
    pub fn infer_generic_bindings(
        pattern: &Self,
        actual: &Self,
        generic_params: &[String],
        bindings: &mut HashMap<String, Self>,
    ) {
        if actual.is_error() {
            return;
        }
        match (pattern, actual) {
            (Self::Named { name, args }, _)
                if args.is_empty() && generic_params.iter().any(|g| g == name) =>
            {
                bindings
                    .entry(name.clone())
                    .or_insert_with(|| actual.clone());
            }
            (Self::Named { name: n1, args: a1 }, Self::Named { name: n2, args: a2 })
                if n1 == n2 && a1.len() == a2.len() =>
            {
                for (p, a) in a1.iter().zip(a2.iter()) {
                    Self::infer_generic_bindings(p, a, generic_params, bindings);
                }
            }
            (Self::List(p), Self::List(a)) | (Self::Optional(p), Self::Optional(a)) => {
                Self::infer_generic_bindings(p, a, generic_params, bindings);
            }
            (Self::Result { ok: po, err: pe }, Self::Result { ok: ao, err: ae }) => {
                Self::infer_generic_bindings(po, ao, generic_params, bindings);
                Self::infer_generic_bindings(pe, ae, generic_params, bindings);
            }
            (Self::Map { key: pk, value: pv }, Self::Map { key: ak, value: av }) => {
                Self::infer_generic_bindings(pk, ak, generic_params, bindings);
                Self::infer_generic_bindings(pv, av, generic_params, bindings);
            }
            (Self::Tuple(ps), Self::Tuple(as_)) if ps.len() == as_.len() => {
                for (p, a) in ps.iter().zip(as_.iter()) {
                    Self::infer_generic_bindings(p, a, generic_params, bindings);
                }
            }
            _ => {}
        }
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::I8 => f.write_str("i8"),
            Self::I16 => f.write_str("i16"),
            Self::I32 => f.write_str("i32"),
            Self::I64 => f.write_str("i64"),
            Self::U8 => f.write_str("u8"),
            Self::U16 => f.write_str("u16"),
            Self::U32 => f.write_str("u32"),
            Self::U64 => f.write_str("u64"),
            Self::F32 => f.write_str("f32"),
            Self::F64 => f.write_str("f64"),
            Self::Bool => f.write_str("bool"),
            Self::Str => f.write_str("str"),
            Self::Unit => f.write_str("()"),
            Self::List(elem) => write!(f, "[{elem}]"),
            Self::Map { key, value } => write!(f, "{{{key}: {value}}}"),
            Self::Tuple(elems) => {
                f.write_str("(")?;
                for (i, elem) in elems.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{elem}")?;
                }
                f.write_str(")")
            }
            Self::Optional(inner) => write!(f, "{inner}?"),
            Self::Result { ok, err } => write!(f, "Result<{ok}, {err}>"),
            Self::Fn { params, ret } => {
                f.write_str("fn(")?;
                for (i, p) in params.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{p}")?;
                }
                f.write_str(")")?;
                if **ret != Self::Unit {
                    write!(f, " -> {ret}")?;
                }
                Ok(())
            }
            Self::Named { name, args } => {
                f.write_str(name)?;
                if !args.is_empty() {
                    f.write_str("<")?;
                    for (i, a) in args.iter().enumerate() {
                        if i > 0 {
                            f.write_str(", ")?;
                        }
                        write!(f, "{a}")?;
                    }
                    f.write_str(">")?;
                }
                Ok(())
            }
            Self::Error => f.write_str("<error>"),
        }
    }
}
