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
        // `T?` accepts `T` as well as `Optional(T)`
        if let Self::Optional(inner) = self
            && inner.is_assignable_from(actual)
        {
            return true;
        }
        false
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
