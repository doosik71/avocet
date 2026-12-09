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
    /// The payload types.
    Tuple(Vec<Ty>),
    /// The fields with their types, in declaration order.
    Struct(Vec<(String, Ty)>),
}

/// Enum descriptor for exhaustiveness checking.
#[derive(Clone, Debug)]
pub(crate) struct EnumShape {
    pub(crate) display_name: String,
    /// Type parameters that payload types may name (`T` in `Maybe<T>`).
    pub(crate) generic_params: Vec<String>,
    pub(crate) variants: Vec<(String, VariantPatternShape)>,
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

    // A guarded arm may not match, and neither does an arm whose whole pattern is erroneous
    // (an unknown variant), so the arms it was meant to stand for are still reported. An
    // erroneous sub-pattern counts as covering everything rather than adding a second error.
    let ctx = WitnessCtx {
        lookup_enum: &lookup_enum,
    };
    let rows: Vec<Vec<Pat>> = arms
        .iter()
        .filter(|arm| arm.guard.is_none() && !matches!(arm.pattern.kind, HirPatternKind::Error))
        .map(|arm| vec![ctx.lower(&arm.pattern, scrutinee_ty)])
        .collect();
    let mut budget = MAX_WITNESSES;
    let witnesses = ctx.missing(&rows, std::slice::from_ref(scrutinee_ty), true, &mut budget);
    if witnesses.is_empty() {
        return;
    }

    let body = placeholder_body_for_ty(result_ty);
    let missing: Vec<MissingMatchArm> = witnesses
        .iter()
        .map(|w| MissingMatchArm {
            pattern: ctx.render(&w[0], scrutinee_ty),
            body: body.clone(),
        })
        .collect();
    diagnostics.push(build_non_exhaustive_match(
        source,
        &scrutinee_ty.to_string(),
        match_span,
        &missing,
    ));
}

/// The most missing patterns one `E4012` lists.
const MAX_WITNESSES: usize = 16;

/// A constructor of a value: what a pattern tests at one position.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ctor {
    Bool(bool),
    Some,
    None,
    Ok,
    Err,
    Tuple,
    /// An enum variant, by name.
    Variant(String),
    /// A literal of a type with unboundedly many values (integers, strings, floats).
    Lit(String),
}

/// A pattern reduced to what exhaustiveness needs: a wildcard or a constructor applied to
/// sub-patterns, one per payload position.
#[derive(Clone, Debug)]
enum Pat {
    Wild,
    Ctor(Ctor, Vec<Pat>),
}

struct WitnessCtx<'a, F> {
    lookup_enum: &'a F,
}

impl<F> WitnessCtx<'_, F>
where
    F: Fn(&str) -> Option<EnumShape>,
{
    /// The variants of the enum `ty` names, each with its payload types (field order for a
    /// struct variant), with the enum's type arguments substituted.
    fn enum_variants(&self, ty: &Ty) -> Option<(String, Vec<(String, VariantPatternShape)>)> {
        let Ty::Named { name, args } = ty else {
            return None;
        };
        let shape = (self.lookup_enum)(name)?;
        let subst: HashMap<String, Ty> = shape
            .generic_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect();
        let variants = shape
            .variants
            .into_iter()
            .map(|(vname, vshape)| {
                let vshape = match vshape {
                    VariantPatternShape::Unit => VariantPatternShape::Unit,
                    VariantPatternShape::Tuple(tys) => VariantPatternShape::Tuple(
                        tys.iter().map(|t| t.substitute(&subst)).collect(),
                    ),
                    VariantPatternShape::Struct(fields) => VariantPatternShape::Struct(
                        fields
                            .into_iter()
                            .map(|(f, t)| (f, t.substitute(&subst)))
                            .collect(),
                    ),
                };
                (vname, vshape)
            })
            .collect();
        Some((shape.display_name, variants))
    }

    /// Every constructor of `ty`, or `None` when its values are unbounded or unknown.
    fn all_ctors(&self, ty: &Ty) -> Option<Vec<Ctor>> {
        Some(match ty {
            Ty::Bool => vec![Ctor::Bool(true), Ctor::Bool(false)],
            Ty::Optional(_) => vec![Ctor::Some, Ctor::None],
            Ty::Result { .. } => vec![Ctor::Ok, Ctor::Err],
            Ty::Tuple(_) => vec![Ctor::Tuple],
            Ty::Named { .. } => self
                .enum_variants(ty)?
                .1
                .into_iter()
                .map(|(v, _)| Ctor::Variant(v))
                .collect(),
            _ => return None,
        })
    }

    /// The types of the positions under `ctor` in a value of type `ty`.
    fn ctor_field_tys(&self, ty: &Ty, ctor: &Ctor) -> Vec<Ty> {
        match (ctor, ty) {
            (Ctor::Some, Ty::Optional(inner)) => vec![inner.as_ref().clone()],
            (Ctor::Ok, Ty::Result { ok, .. }) => vec![ok.as_ref().clone()],
            (Ctor::Err, Ty::Result { err, .. }) => vec![err.as_ref().clone()],
            (Ctor::Tuple, Ty::Tuple(elems)) => elems.clone(),
            (Ctor::Variant(name), _) => {
                self.enum_variants(ty)
                    .and_then(|(_, variants)| {
                        variants.into_iter().find(|(v, _)| v == name).map(
                            |(_, shape)| match shape {
                                VariantPatternShape::Unit => Vec::new(),
                                VariantPatternShape::Tuple(tys) => tys,
                                VariantPatternShape::Struct(fields) => {
                                    fields.into_iter().map(|(_, t)| t).collect()
                                }
                            },
                        )
                    })
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    fn lower(&self, pat: &HirPattern, ty: &Ty) -> Pat {
        let ctor = |c: Ctor, subs: &[(&HirPattern, Ty)]| {
            Pat::Ctor(c, subs.iter().map(|(p, t)| self.lower(p, t)).collect())
        };
        let field_tys = |c: &Ctor| self.ctor_field_tys(ty, c);
        match &pat.kind {
            HirPatternKind::Wildcard | HirPatternKind::Binding(_) | HirPatternKind::Error => {
                Pat::Wild
            }
            HirPatternKind::BoolLit(b) => Pat::Ctor(Ctor::Bool(*b), Vec::new()),
            HirPatternKind::NoneLit => Pat::Ctor(Ctor::None, Vec::new()),
            HirPatternKind::IntLit(v) | HirPatternKind::FloatLit(v) => {
                Pat::Ctor(Ctor::Lit(v.clone()), Vec::new())
            }
            HirPatternKind::StringLit(v) => Pat::Ctor(Ctor::Lit(format!("{v:?}")), Vec::new()),
            HirPatternKind::Some(inner)
            | HirPatternKind::Ok(inner)
            | HirPatternKind::Err(inner) => {
                let c = match &pat.kind {
                    HirPatternKind::Some(_) => Ctor::Some,
                    HirPatternKind::Ok(_) => Ctor::Ok,
                    _ => Ctor::Err,
                };
                let inner_ty = field_tys(&c).pop().unwrap_or(Ty::Error);
                ctor(c, &[(inner, inner_ty)])
            }
            HirPatternKind::Tuple(elems) => {
                let tys = field_tys(&Ctor::Tuple);
                let subs: Vec<(&HirPattern, Ty)> = elems
                    .iter()
                    .enumerate()
                    .map(|(i, p)| (p, tys.get(i).cloned().unwrap_or(Ty::Error)))
                    .collect();
                ctor(Ctor::Tuple, &subs)
            }
            HirPatternKind::EnumVariant { variant, args, .. } => {
                let c = Ctor::Variant(variant.clone());
                let tys = field_tys(&c);
                let subs: Vec<(&HirPattern, Ty)> = args
                    .iter()
                    .enumerate()
                    .map(|(i, p)| (p, tys.get(i).cloned().unwrap_or(Ty::Error)))
                    .collect();
                ctor(c, &subs)
            }
            HirPatternKind::StructVariant {
                variant, fields, ..
            } => {
                // Positional in declaration order; an omitted field matches anything.
                let c = Ctor::Variant(variant.clone());
                let declared = self
                    .enum_variants(ty)
                    .and_then(|(_, vs)| vs.into_iter().find(|(v, _)| v == variant))
                    .map(|(_, shape)| match shape {
                        VariantPatternShape::Struct(fs) => fs,
                        _ => Vec::new(),
                    })
                    .unwrap_or_default();
                let subs = declared
                    .iter()
                    .map(|(fname, fty)| {
                        fields
                            .iter()
                            .find(|(n, _)| n == fname)
                            .map_or(Pat::Wild, |(_, p)| self.lower(p, fty))
                    })
                    .collect();
                Pat::Ctor(c, subs)
            }
        }
    }

    /// The value vectors of types `tys` that no row of `rows` matches, as patterns: empty when
    /// the rows are exhaustive. A column whose constructors all appear splits on each of them;
    /// otherwise the missing constructors (or `_`, for a column that names none or has
    /// unboundedly many) head the witnesses of the rows that match anything there. `expand`
    /// lists every constructor of an unmatched top-level scrutinee, such as each variant of
    /// an enum matched by no arm. At most `budget` witnesses are returned.
    fn missing(
        &self,
        rows: &[Vec<Pat>],
        tys: &[Ty],
        expand: bool,
        budget: &mut usize,
    ) -> Vec<Vec<Pat>> {
        let Some((ty, rest_tys)) = tys.split_first() else {
            return if rows.is_empty() && *budget > 0 {
                *budget -= 1;
                vec![Vec::new()]
            } else {
                Vec::new()
            };
        };
        let mut present: Vec<Ctor> = Vec::new();
        for row in rows {
            if let Pat::Ctor(c, _) = &row[0]
                && !present.contains(c)
            {
                present.push(c.clone());
            }
        }
        let all = self.all_ctors(ty).filter(|all| !all.is_empty());
        let complete = all
            .as_ref()
            .is_some_and(|all| all.iter().all(|c| present.contains(c)));
        // Constructors no row names are witnessed by the rows that match anything here.
        let unnamed = if complete {
            Vec::new()
        } else {
            let defaults: Vec<Vec<Pat>> = rows
                .iter()
                .filter(|row| matches!(row[0], Pat::Wild))
                .map(|row| row[1..].to_vec())
                .collect();
            self.missing(&defaults, rest_tys, false, budget)
        };
        let list_unnamed = all.is_some() && (!present.is_empty() || (expand && rows.is_empty()));
        let order = all.clone().unwrap_or_else(|| present.clone());
        let mut out = Vec::new();
        for c in &order {
            if complete || present.contains(c) {
                let field_tys = self.ctor_field_tys(ty, c);
                let arity = field_tys.len();
                let specialized: Vec<Vec<Pat>> = rows
                    .iter()
                    .filter_map(|row| specialize(row, c, arity))
                    .collect();
                let sub_tys: Vec<Ty> = field_tys
                    .into_iter()
                    .chain(rest_tys.iter().cloned())
                    .collect();
                for mut w in self.missing(&specialized, &sub_tys, false, budget) {
                    let rest = w.split_off(arity);
                    let mut witness = vec![Pat::Ctor(c.clone(), w)];
                    witness.extend(rest);
                    out.push(witness);
                }
            } else if list_unnamed {
                let arity = self.ctor_field_tys(ty, c).len();
                for w in &unnamed {
                    let mut witness = vec![Pat::Ctor(c.clone(), vec![Pat::Wild; arity])];
                    witness.extend(w.iter().cloned());
                    out.push(witness);
                }
            }
        }
        if !complete && !list_unnamed {
            for w in unnamed {
                let mut witness = vec![Pat::Wild];
                witness.extend(w);
                out.push(witness);
            }
        }
        out.truncate(MAX_WITNESSES);
        out
    }

    /// Avocet source for a witness pattern of type `ty`.
    fn render(&self, pat: &Pat, ty: &Ty) -> String {
        let Pat::Ctor(ctor, subs) = pat else {
            return "_".to_string();
        };
        let field_tys = self.ctor_field_tys(ty, ctor);
        let sub = |i: usize| {
            let t = field_tys.get(i).cloned().unwrap_or(Ty::Error);
            self.render(subs.get(i).unwrap_or(&Pat::Wild), &t)
        };
        let list = |n: usize| (0..n).map(sub).collect::<Vec<_>>().join(", ");
        match ctor {
            Ctor::Bool(b) => b.to_string(),
            Ctor::None => "none".to_string(),
            Ctor::Some => format!("Some({})", sub(0)),
            Ctor::Ok => format!("Ok({})", sub(0)),
            Ctor::Err => format!("Err({})", sub(0)),
            Ctor::Tuple => format!("({})", list(subs.len())),
            Ctor::Lit(text) => text.clone(),
            Ctor::Variant(name) => {
                let Some((display, variants)) = self.enum_variants(ty) else {
                    return "_".to_string();
                };
                match variants
                    .into_iter()
                    .find(|(v, _)| v == name)
                    .map(|(_, s)| s)
                {
                    Some(VariantPatternShape::Tuple(tys)) => {
                        format!("{display}.{name}({})", list(tys.len()))
                    }
                    Some(VariantPatternShape::Struct(fields)) if fields.is_empty() => {
                        format!("{display}.{name} {{}}")
                    }
                    Some(VariantPatternShape::Struct(fields)) => {
                        let parts = fields
                            .iter()
                            .enumerate()
                            .map(|(i, (f, _))| format!("{f}: {}", sub(i)))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("{display}.{name} {{ {parts} }}")
                    }
                    _ => format!("{display}.{name}"),
                }
            }
        }
    }
}

/// The rows of a matrix that match constructor `ctor` at their first position, with that
/// position replaced by its `arity` sub-patterns (wildcards for a wildcard row).
fn specialize(row: &[Pat], ctor: &Ctor, arity: usize) -> Option<Vec<Pat>> {
    let mut out = match &row[0] {
        Pat::Wild => vec![Pat::Wild; arity],
        Pat::Ctor(c, subs) if c == ctor => {
            let mut subs = subs.clone();
            subs.resize(arity, Pat::Wild);
            subs
        }
        Pat::Ctor(..) => return None,
    };
    out.extend(row[1..].iter().cloned());
    Some(out)
}
