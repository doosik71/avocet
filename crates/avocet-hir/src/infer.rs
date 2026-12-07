//! Constraint-based bidirectional type unification and `E4001` repair classification.

use avocet_diag::TypeMismatchFix;

use crate::ty::Ty;

/// Unifies two branch/arm/element types, refining partially-known types such as
/// `none` (`Optional(Error)`), `[]` (`List(Error)`), `{:}` (`Map(Error, Error)`),
/// `Ok(v)` (`Result<T, Error>`), and `Err(e)` (`Result<Error, E>`).
pub fn unify_branch_types(a: &Ty, b: &Ty) -> Option<Ty> {
    if a.is_error() {
        return Some(b.clone());
    }
    if b.is_error() {
        return Some(a.clone());
    }
    if a == b {
        return Some(a.clone());
    }

    match (a, b) {
        (Ty::Optional(inner_a), Ty::Optional(inner_b)) => {
            unify_branch_types(inner_a, inner_b).map(|u| Ty::Optional(Box::new(u)))
        }
        (Ty::Optional(inner), other) | (other, Ty::Optional(inner)) => {
            unify_branch_types(inner, other).map(|u| Ty::Optional(Box::new(u)))
        }
        (
            Ty::Result {
                ok: ok_a,
                err: err_a,
            },
            Ty::Result {
                ok: ok_b,
                err: err_b,
            },
        ) => {
            let ok = unify_branch_types(ok_a, ok_b)?;
            let err = unify_branch_types(err_a, err_b)?;
            Some(Ty::Result {
                ok: Box::new(ok),
                err: Box::new(err),
            })
        }
        (Ty::List(elem_a), Ty::List(elem_b)) => {
            unify_branch_types(elem_a, elem_b).map(|u| Ty::List(Box::new(u)))
        }
        (Ty::Map { key: ka, value: va }, Ty::Map { key: kb, value: vb }) => {
            let key = unify_branch_types(ka, kb)?;
            let value = unify_branch_types(va, vb)?;
            Some(Ty::Map {
                key: Box::new(key),
                value: Box::new(value),
            })
        }
        (Ty::Tuple(ea), Ty::Tuple(eb)) if ea.len() == eb.len() => {
            let mut unified = Vec::with_capacity(ea.len());
            for (x, y) in ea.iter().zip(eb.iter()) {
                unified.push(unify_branch_types(x, y)?);
            }
            Some(Ty::Tuple(unified))
        }
        (Ty::Named { name: na, args: aa }, Ty::Named { name: nb, args: ab })
            if na == nb && aa.len() == ab.len() =>
        {
            let mut unified = Vec::with_capacity(aa.len());
            for (x, y) in aa.iter().zip(ab.iter()) {
                unified.push(unify_branch_types(x, y)?);
            }
            Some(Ty::Named {
                name: na.clone(),
                args: unified,
            })
        }
        _ => None,
    }
}

/// Returns a sensible Avocet default literal placeholder for `??` fallback suggestions.
pub fn default_literal_for_type(ty: &Ty) -> Option<String> {
    match ty {
        Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64 | Ty::U8 | Ty::U16 | Ty::U32 | Ty::U64 => {
            Some("0".to_string())
        }
        Ty::F32 | Ty::F64 => Some("0.0".to_string()),
        Ty::Bool => Some("false".to_string()),
        Ty::Str => Some("\"\"".to_string()),
        Ty::List(_) => Some("[]".to_string()),
        Ty::Map { .. } => Some("{:}".to_string()),
        _ => None,
    }
}

/// Classifies a type mismatch `(expected, actual)` into a deterministic AI-JSON conversion
/// or unwrapping patch strategy.
pub fn classify_type_mismatch_fix(
    expected: &Ty,
    actual: &Ty,
    fn_return_type: &Ty,
) -> TypeMismatchFix {
    if expected.is_error() || actual.is_error() {
        return TypeMismatchFix::None;
    }

    // 1. Forbidden implicit numeric conversion (`i64` -> `f64`, `f64` -> `f32`, etc.)
    if expected.is_numeric() && actual.is_numeric() && expected != actual {
        return TypeMismatchFix::NumericCast {
            target_type: expected.to_string(),
        };
    }

    // 2. Optional `T?` used where `T` is expected
    if let Ty::Optional(inner) = actual
        && expected.is_assignable_from(inner)
        && !matches!(expected, Ty::Optional(_))
    {
        return TypeMismatchFix::UnwrapOptional {
            default_literal: default_literal_for_type(expected),
            can_try_propagate: matches!(fn_return_type, Ty::Optional(_)),
        };
    }

    // 3. `Result<T, E>` used where `T` is expected
    if let Ty::Result { ok, err } = actual
        && expected.is_assignable_from(ok)
        && !matches!(expected, Ty::Result { .. })
    {
        let can_try_propagate = matches!(
            fn_return_type,
            Ty::Result { err: fn_err, .. } if fn_err.is_assignable_from(err)
        );
        return TypeMismatchFix::UnwrapResult {
            default_literal: default_literal_for_type(expected),
            can_try_propagate,
        };
    }

    // 4. Plain `T` used where `Result<T, E>` is expected
    if let Ty::Result { ok, .. } = expected
        && ok.is_assignable_from(actual)
        && !matches!(actual, Ty::Result { .. })
    {
        return TypeMismatchFix::WrapOk;
    }

    TypeMismatchFix::None
}
