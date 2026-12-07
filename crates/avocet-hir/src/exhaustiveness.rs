//! `match` exhaustiveness (`E4012`) and reachability (`W4013`) analysis with
//! deterministic `safe_auto_apply` missing-arm generation.

use std::collections::HashMap;

use avocet_diag::{
    ByteSpan, Diagnostic, MissingMatchArm, SourceFile, build_non_exhaustive_match,
    build_unreachable_match_arm,
};

use crate::hir::{HirMatchArm, HirPattern, HirPatternKind};
use crate::infer::default_literal_for_type;
use crate::ty::Ty;

/// Structural shape of an enum variant used to synthesize missing match arm patterns.
#[derive(Clone, Debug)]
pub(crate) enum VariantPatternShape {
    Unit,
    Tuple(usize),
    Struct(Vec<String>),
}

/// Enum descriptor for exhaustiveness checking.
#[derive(Clone, Debug)]
pub(crate) struct EnumShape {
    pub(crate) display_name: String,
    pub(crate) variants: Vec<(String, VariantPatternShape)>,
}

fn format_variant_pattern(enum_name: &str, var_name: &str, shape: &VariantPatternShape) -> String {
    match shape {
        VariantPatternShape::Unit => format!("{enum_name}.{var_name}"),
        VariantPatternShape::Tuple(arity) => {
            let blanks = vec!["_"; *arity].join(", ");
            format!("{enum_name}.{var_name}({blanks})")
        }
        VariantPatternShape::Struct(fields) => {
            if fields.is_empty() {
                format!("{enum_name}.{var_name} {{}}")
            } else {
                let f = fields
                    .iter()
                    .map(|name| format!("{name}: _"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{enum_name}.{var_name} {{ {f} }}")
            }
        }
    }
}

fn placeholder_body_for_ty(ty: &Ty) -> String {
    if *ty == Ty::Unit {
        return "{}".to_string();
    }
    if matches!(ty, Ty::Optional(_)) {
        return "none".to_string();
    }
    if let Some(lit) = default_literal_for_type(ty) {
        return lit;
    }
    "{}".to_string()
}

fn is_irrefutable(pat: &HirPattern) -> bool {
    match &pat.kind {
        HirPatternKind::Wildcard | HirPatternKind::Binding(_) => true,
        HirPatternKind::Tuple(elems) => elems.iter().all(is_irrefutable),
        _ => false,
    }
}

fn describe_pattern(source: &SourceFile, pat: &HirPattern) -> String {
    let raw = source.slice(pat.span).trim();
    if !raw.is_empty() {
        return raw.to_string();
    }
    match &pat.kind {
        HirPatternKind::Wildcard => "_".to_string(),
        HirPatternKind::IntLit(v) | HirPatternKind::FloatLit(v) => v.clone(),
        HirPatternKind::StringLit(v) => format!("\"{v}\""),
        HirPatternKind::BoolLit(b) => b.to_string(),
        HirPatternKind::NoneLit => "none".to_string(),
        HirPatternKind::Binding(_) => "<binding>".to_string(),
        HirPatternKind::Some(_) => "Some(...)".to_string(),
        HirPatternKind::Ok(_) => "Ok(...)".to_string(),
        HirPatternKind::Err(_) => "Err(...)".to_string(),
        HirPatternKind::EnumVariant {
            enum_name, variant, ..
        }
        | HirPatternKind::StructVariant {
            enum_name, variant, ..
        } => format!("{enum_name}.{variant}"),
        HirPatternKind::Tuple(_) => "(...)".to_string(),
        HirPatternKind::Error => "<error>".to_string(),
    }
}

/// Checks reachability (`W4013`) and exhaustiveness (`E4012`) of a `match` expression.
pub(crate) fn check_match_exhaustiveness<F>(
    source: &SourceFile,
    scrutinee_ty: &Ty,
    result_ty: &Ty,
    match_span: ByteSpan,
    arms: &[HirMatchArm],
    lookup_enum: F,
    diagnostics: &mut Vec<Diagnostic>,
) where
    F: Fn(&str) -> Option<EnumShape>,
{
    if scrutinee_ty.is_error() {
        return;
    }

    let mut catch_all: Option<ByteSpan> = None;
    let mut seen_bools: HashMap<bool, ByteSpan> = HashMap::new();
    let mut seen_some: Option<ByteSpan> = None;
    let mut seen_none: Option<ByteSpan> = None;
    let mut seen_ok: Option<ByteSpan> = None;
    let mut seen_err_all: Option<ByteSpan> = None;
    let mut seen_err_variants: HashMap<String, ByteSpan> = HashMap::new();
    let mut seen_enum_variants: HashMap<String, ByteSpan> = HashMap::new();
    let mut seen_int_lits: HashMap<String, ByteSpan> = HashMap::new();
    let mut seen_str_lits: HashMap<String, ByteSpan> = HashMap::new();

    for arm in arms {
        if let Some(prior) = catch_all {
            let desc = describe_pattern(source, &arm.pattern);
            diagnostics.push(build_unreachable_match_arm(source, arm.span, prior, &desc));
            continue;
        }

        let unguarded = arm.guard.is_none();

        match &arm.pattern.kind {
            HirPatternKind::Error => continue,
            HirPatternKind::Wildcard | HirPatternKind::Binding(_) => {
                if unguarded {
                    catch_all = Some(arm.span);
                }
            }
            HirPatternKind::Tuple(elems) => {
                if unguarded && elems.iter().all(is_irrefutable) {
                    catch_all = Some(arm.span);
                }
            }
            HirPatternKind::BoolLit(b) => {
                if let Some(&prior) = seen_bools.get(b) {
                    let desc = describe_pattern(source, &arm.pattern);
                    diagnostics.push(build_unreachable_match_arm(source, arm.span, prior, &desc));
                } else if unguarded {
                    seen_bools.insert(*b, arm.span);
                }
            }
            HirPatternKind::IntLit(v) => {
                if let Some(&prior) = seen_int_lits.get(v) {
                    let desc = describe_pattern(source, &arm.pattern);
                    diagnostics.push(build_unreachable_match_arm(source, arm.span, prior, &desc));
                } else if unguarded {
                    seen_int_lits.insert(v.clone(), arm.span);
                }
            }
            HirPatternKind::StringLit(v) => {
                if let Some(&prior) = seen_str_lits.get(v) {
                    let desc = describe_pattern(source, &arm.pattern);
                    diagnostics.push(build_unreachable_match_arm(source, arm.span, prior, &desc));
                } else if unguarded {
                    seen_str_lits.insert(v.clone(), arm.span);
                }
            }
            HirPatternKind::NoneLit => {
                if let Some(prior) = seen_none {
                    let desc = describe_pattern(source, &arm.pattern);
                    diagnostics.push(build_unreachable_match_arm(source, arm.span, prior, &desc));
                } else if unguarded {
                    seen_none = Some(arm.span);
                }
            }
            HirPatternKind::Some(inner) => {
                if let Some(prior) = seen_some {
                    let desc = describe_pattern(source, &arm.pattern);
                    diagnostics.push(build_unreachable_match_arm(source, arm.span, prior, &desc));
                } else if unguarded && is_irrefutable(inner) {
                    seen_some = Some(arm.span);
                }
            }
            HirPatternKind::Ok(inner) => {
                if let Some(prior) = seen_ok {
                    let desc = describe_pattern(source, &arm.pattern);
                    diagnostics.push(build_unreachable_match_arm(source, arm.span, prior, &desc));
                } else if unguarded && is_irrefutable(inner) {
                    seen_ok = Some(arm.span);
                }
            }
            HirPatternKind::Err(inner) => {
                if let Some(prior) = seen_err_all {
                    let desc = describe_pattern(source, &arm.pattern);
                    diagnostics.push(build_unreachable_match_arm(source, arm.span, prior, &desc));
                } else if is_irrefutable(inner) {
                    if unguarded {
                        seen_err_all = Some(arm.span);
                    }
                } else if let HirPatternKind::EnumVariant { variant, args, .. } = &inner.kind {
                    if let Some(&prior) = seen_err_variants.get(variant) {
                        let desc = describe_pattern(source, &arm.pattern);
                        diagnostics
                            .push(build_unreachable_match_arm(source, arm.span, prior, &desc));
                    } else if unguarded && args.iter().all(is_irrefutable) {
                        seen_err_variants.insert(variant.clone(), arm.span);
                    }
                } else if let HirPatternKind::StructVariant {
                    variant, fields, ..
                } = &inner.kind
                {
                    if let Some(&prior) = seen_err_variants.get(variant) {
                        let desc = describe_pattern(source, &arm.pattern);
                        diagnostics
                            .push(build_unreachable_match_arm(source, arm.span, prior, &desc));
                    } else if unguarded && fields.iter().all(|(_, p)| is_irrefutable(p)) {
                        seen_err_variants.insert(variant.clone(), arm.span);
                    }
                }
            }
            HirPatternKind::EnumVariant { variant, args, .. } => {
                if let Some(&prior) = seen_enum_variants.get(variant) {
                    let desc = describe_pattern(source, &arm.pattern);
                    diagnostics.push(build_unreachable_match_arm(source, arm.span, prior, &desc));
                } else if unguarded && args.iter().all(is_irrefutable) {
                    seen_enum_variants.insert(variant.clone(), arm.span);
                }
            }
            HirPatternKind::StructVariant {
                variant, fields, ..
            } => {
                if let Some(&prior) = seen_enum_variants.get(variant) {
                    let desc = describe_pattern(source, &arm.pattern);
                    diagnostics.push(build_unreachable_match_arm(source, arm.span, prior, &desc));
                } else if unguarded && fields.iter().all(|(_, p)| is_irrefutable(p)) {
                    seen_enum_variants.insert(variant.clone(), arm.span);
                }
            }
            HirPatternKind::FloatLit(_) => {}
        }
    }

    if catch_all.is_some() {
        return;
    }

    let body = placeholder_body_for_ty(result_ty);
    let mut missing: Vec<MissingMatchArm> = Vec::new();

    match scrutinee_ty {
        Ty::Bool => {
            if !seen_bools.contains_key(&true) {
                missing.push(MissingMatchArm {
                    pattern: "true".to_string(),
                    body: body.clone(),
                });
            }
            if !seen_bools.contains_key(&false) {
                missing.push(MissingMatchArm {
                    pattern: "false".to_string(),
                    body,
                });
            }
        }
        Ty::Optional(_) => {
            if seen_some.is_none() {
                missing.push(MissingMatchArm {
                    pattern: "Some(_)".to_string(),
                    body: body.clone(),
                });
            }
            if seen_none.is_none() {
                missing.push(MissingMatchArm {
                    pattern: "none".to_string(),
                    body,
                });
            }
        }
        Ty::Result { err, .. } => {
            if seen_ok.is_none() {
                missing.push(MissingMatchArm {
                    pattern: "Ok(_)".to_string(),
                    body: body.clone(),
                });
            }
            if seen_err_all.is_none() {
                if let Some(err_name) = err.named_type_name()
                    && let Some(enum_shape) = lookup_enum(err_name)
                    && !seen_err_variants.is_empty()
                {
                    for (vname, shape) in &enum_shape.variants {
                        if !seen_err_variants.contains_key(vname) {
                            let inner_pat =
                                format_variant_pattern(&enum_shape.display_name, vname, shape);
                            missing.push(MissingMatchArm {
                                pattern: format!("Err({inner_pat})"),
                                body: body.clone(),
                            });
                        }
                    }
                } else {
                    missing.push(MissingMatchArm {
                        pattern: "Err(_)".to_string(),
                        body,
                    });
                }
            }
        }
        Ty::Named { name, .. } => {
            if let Some(enum_shape) = lookup_enum(name) {
                for (vname, shape) in &enum_shape.variants {
                    if !seen_enum_variants.contains_key(vname) {
                        missing.push(MissingMatchArm {
                            pattern: format_variant_pattern(&enum_shape.display_name, vname, shape),
                            body: body.clone(),
                        });
                    }
                }
            } else {
                missing.push(MissingMatchArm {
                    pattern: "_".to_string(),
                    body,
                });
            }
        }
        _ => {
            missing.push(MissingMatchArm {
                pattern: "_".to_string(),
                body,
            });
        }
    }

    if !missing.is_empty() {
        diagnostics.push(build_non_exhaustive_match(
            source,
            &scrutinee_ty.to_string(),
            match_span,
            &missing,
        ));
    }
}
