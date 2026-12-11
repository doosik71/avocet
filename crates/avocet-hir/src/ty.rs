use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};

pub const TENSOR: &str = "std.tensor.Tensor";

/// Native networking handles have their own allocator and release routine.
pub fn is_network_handle(name: &str) -> bool {
    matches!(
        name,
        "std.net.Stream" | "std.net.Listener" | "std.http.Server" | "std.http.Request"
    )
}

/// Native database handles are reference-counted and safe to move into a task.
pub fn is_db_handle(name: &str) -> bool {
    matches!(
        name,
        "std.db.Pool" | "std.db.Connection" | "std.db.Transaction"
    )
}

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

/// The value of an integer literal's text: digits with optional `_` separators, an optional
/// `0x`/`0b`/`0o` prefix, and an optional leading `-` (a negated literal, see
/// [`Ty::int_range`]). `None` if the text is not a literal or does not fit in 128 bits.
pub fn int_literal_value(raw: &str) -> Option<i128> {
    let cleaned = raw.replace('_', "");
    let (negative, digits) = match cleaned.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, cleaned.as_str()),
    };
    let prefixed = |p: &str| {
        digits
            .strip_prefix(p)
            .or_else(|| digits.strip_prefix(&p.to_ascii_uppercase()))
    };
    let magnitude = if let Some(hex) = prefixed("0x") {
        i128::from_str_radix(hex, 16)
    } else if let Some(bin) = prefixed("0b") {
        i128::from_str_radix(bin, 2)
    } else if let Some(oct) = prefixed("0o") {
        i128::from_str_radix(oct, 8)
    } else {
        digits.parse::<i128>()
    }
    .ok()
    .filter(|m| *m >= 0)?;
    Some(if negative { -magnitude } else { magnitude })
}

impl Ty {
    /// The values of an integer type, inclusive.
    pub const fn int_range(&self) -> Option<(i128, i128)> {
        Some(match self {
            Self::I8 => (i8::MIN as i128, i8::MAX as i128),
            Self::I16 => (i16::MIN as i128, i16::MAX as i128),
            Self::I32 => (i32::MIN as i128, i32::MAX as i128),
            Self::I64 => (i64::MIN as i128, i64::MAX as i128),
            Self::U8 => (0, u8::MAX as i128),
            Self::U16 => (0, u16::MAX as i128),
            Self::U32 => (0, u32::MAX as i128),
            Self::U64 => (0, u64::MAX as i128),
            _ => return None,
        })
    }

    /// The values of a sized integer type narrower than 64 bits. Native code keeps such values
    /// in 64-bit registers and checks each arithmetic result against this range (`E3021`).
    pub const fn narrow_int_range(&self) -> Option<(i64, i64)> {
        Some(match self {
            Self::I8 => (i8::MIN as i64, i8::MAX as i64),
            Self::I16 => (i16::MIN as i64, i16::MAX as i64),
            Self::I32 => (i32::MIN as i64, i32::MAX as i64),
            Self::U8 => (0, u8::MAX as i64),
            Self::U16 => (0, u16::MAX as i64),
            Self::U32 => (0, u32::MAX as i64),
            _ => return None,
        })
    }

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
            // A list already stores its element words. It cannot box a plain element
            // as Some without rebuilding the list.
            (Self::List(a), Self::List(b))
                if matches!(a.as_ref(), Self::Optional(_))
                    && !matches!(b.as_ref(), Self::Optional(_) | Self::Error) =>
            {
                false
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
            (
                Self::Fn {
                    params: pp,
                    ret: pr,
                },
                Self::Fn {
                    params: ap,
                    ret: ar,
                },
            ) if pp.len() == ap.len() => {
                for (p, a) in pp.iter().zip(ap.iter()) {
                    Self::infer_generic_bindings(p, a, generic_params, bindings);
                }
                Self::infer_generic_bindings(pr, ar, generic_params, bindings);
            }
            _ => {}
        }
    }

    /// Replaces every generic parameter in `params` that is still unbound with [`Ty::Error`], the
    /// checker's wildcard. Used to build an argument hint such as `[T]` or `fn(i64) -> U` before
    /// the argument itself has told us what `T` / `U` are.
    pub fn erase_params(&self, params: &[String]) -> Self {
        if params.is_empty() {
            return self.clone();
        }
        let mapping: HashMap<String, Self> =
            params.iter().map(|p| (p.clone(), Self::Error)).collect();
        self.substitute(&mapping)
    }

    /// Returns `true` when this type mentions [`Ty::Error`] anywhere.
    pub fn contains_error(&self) -> bool {
        match self {
            Self::Error => true,
            Self::List(inner) | Self::Optional(inner) => inner.contains_error(),
            Self::Map { key, value } => key.contains_error() || value.contains_error(),
            Self::Tuple(elems) => elems.iter().any(Self::contains_error),
            Self::Result { ok, err } => ok.contains_error() || err.contains_error(),
            Self::Fn { params, ret } => {
                params.iter().any(Self::contains_error) || ret.contains_error()
            }
            Self::Named { args, .. } => args.iter().any(Self::contains_error),
            _ => false,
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
