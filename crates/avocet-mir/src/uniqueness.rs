//! MVS copy-on-write for in-place updates.
//!
//! A binding holds a value: after `let b = a`, `a.x = 1` changes `a` and never `b`. Perceus lets
//! both bindings share one heap object and counts its references, so an update that writes into
//! the object is sound only while the object is unique. This pass puts a
//! [`MirInst::MakeUnique`] before every update of a field or an element, for each record, tuple
//! or list the update writes into, from the root binding inwards: `o.inner.items[0] = 9` first
//! makes `o` unique, then `o.inner`, then `o.inner.items`. Code generation replaces a shared
//! object with a copy that takes a reference to each child, stores the copy where the object
//! was, and releases the shared object; a unique object is updated in place, so FBIP reuse and
//! in-place loops keep their cost but for a header check.
//!
//! Because the copy goes to the binding that is updated, the other bindings keep the object they
//! saw, and an object never comes to hold a reference to itself: `a.next = Some(a)` copies `a`
//! before the store, so the new `a` points to the old one. Pointer cycles stay impossible.
//!
//! A stack-promoted binding needs no check: escape analysis keeps a value on the stack only when
//! no other binding can see what an update writes (`escape.rs`).

use std::collections::HashMap;

use avocet_hir::{HirStruct, Ty};

use crate::cfg::{MirCfgBody, MirInst, MirPlace};
use crate::mir::MirProgram;

/// Inserts the [`MirInst::MakeUnique`] instructions of every function, method and test.
pub fn run_make_unique_pass(program: &mut MirProgram) {
    let structs = struct_fields(&program.structs);
    for f in &mut program.functions {
        insert_make_unique(&mut f.cfg, &structs);
    }
    for imp in &mut program.impls {
        for m in &mut imp.methods {
            insert_make_unique(&mut m.cfg, &structs);
        }
    }
    for t in &mut program.tests {
        insert_make_unique(&mut t.cfg, &structs);
    }
}

/// Field names and types of each record, with its generic parameter names.
pub(crate) type StructFields<'a> = HashMap<&'a str, (&'a [String], Vec<(&'a str, &'a Ty)>)>;

pub(crate) fn struct_fields(structs: &[HirStruct]) -> StructFields<'_> {
    structs
        .iter()
        .map(|s| {
            let fields = s.fields.iter().map(|f| (f.name.as_str(), &f.ty)).collect();
            (s.name.as_str(), (s.generic_params.as_slice(), fields))
        })
        .collect()
}

fn insert_make_unique(body: &mut MirCfgBody, structs: &StructFields<'_>) {
    let mut blocks = std::mem::take(&mut body.blocks);
    for bb in &mut blocks {
        let mut insts = Vec::with_capacity(bb.insts.len());
        for inst in std::mem::take(&mut bb.insts) {
            let target = match &inst {
                MirInst::Assign { place, .. } | MirInst::CompoundAssign { place, .. } => {
                    Some(place)
                }
                _ => None,
            };
            if let Some(place) = target
                && !stack_root(body, place)
            {
                for base in containers(place) {
                    let ty = place_ty(body, structs, base).unwrap_or(Ty::Error);
                    insts.push(MirInst::MakeUnique {
                        place: base.clone(),
                        ty,
                    });
                }
            }
            insts.push(inst);
        }
        bb.insts = insts;
    }
    body.blocks = blocks;
}

/// The records, tuples and lists an update of `place` writes into, root first: the bases of its
/// field and index steps. Empty for a plain binding.
fn containers(place: &MirPlace) -> Vec<&MirPlace> {
    let mut out = Vec::new();
    let mut cur = place;
    while let MirPlace::Field { base, .. } | MirPlace::Index { base, .. } = cur {
        out.push(base.as_ref());
        cur = base;
    }
    out.reverse();
    out
}

/// Whether `place` starts at a stack-promoted binding.
fn stack_root(body: &MirCfgBody, place: &MirPlace) -> bool {
    match place {
        MirPlace::Local { id, .. } => body.locals.iter().any(|l| l.id == *id && l.stack_promoted),
        MirPlace::Temp(id) => body.temps.get(id.0).is_some_and(|t| t.stack_promoted),
        MirPlace::Field { base, .. } | MirPlace::Index { base, .. } => stack_root(body, base),
        MirPlace::ReturnSlot => false,
    }
}

/// The type of the value in `place`, if the body's bindings and the records say.
pub(crate) fn place_ty(
    body: &MirCfgBody,
    structs: &StructFields<'_>,
    place: &MirPlace,
) -> Option<Ty> {
    match place {
        MirPlace::Local { id, .. } => body
            .locals
            .iter()
            .find(|l| l.id == *id)
            .map(|l| l.ty.clone())
            .or_else(|| {
                body.params
                    .iter()
                    .find(|p| p.local == *id)
                    .map(|p| p.ty.clone())
            }),
        MirPlace::Temp(id) => body.temps.get(id.0).map(|t| t.ty.clone()),
        MirPlace::ReturnSlot => Some(body.return_type.clone()),
        MirPlace::Index { base, .. } => match place_ty(body, structs, base)? {
            Ty::List(elem) => Some(*elem),
            _ => None,
        },
        MirPlace::Field { base, field } => {
            field_ty(&place_ty(body, structs, base)?, field, structs)
        }
    }
}

fn field_ty(base: &Ty, field: &str, structs: &StructFields<'_>) -> Option<Ty> {
    match base {
        Ty::Tuple(elems) => elems.get(field.parse::<usize>().ok()?).cloned(),
        Ty::Named { name, args } => {
            let (generics, fields) = structs.get(name.as_str())?;
            let (_, ty) = fields.iter().find(|(n, _)| *n == field)?;
            Some(substitute(ty, generics, args))
        }
        _ => None,
    }
}

/// `ty` with each generic parameter of a record replaced by the record's type argument.
fn substitute(ty: &Ty, generics: &[String], args: &[Ty]) -> Ty {
    if generics.is_empty() {
        return ty.clone();
    }
    let sub = |t: &Ty| substitute(t, generics, args);
    match ty {
        Ty::Named { name, args: inner } if inner.is_empty() => generics
            .iter()
            .position(|g| g == name)
            .and_then(|i| args.get(i).cloned())
            .unwrap_or_else(|| ty.clone()),
        Ty::Named { name, args: inner } => Ty::Named {
            name: name.clone(),
            args: inner.iter().map(sub).collect(),
        },
        Ty::List(e) => Ty::List(Box::new(sub(e))),
        Ty::Optional(e) => Ty::Optional(Box::new(sub(e))),
        Ty::Tuple(es) => Ty::Tuple(es.iter().map(sub).collect()),
        Ty::Map { key, value } => Ty::Map {
            key: Box::new(sub(key)),
            value: Box::new(sub(value)),
        },
        Ty::Result { ok, err } => Ty::Result {
            ok: Box::new(sub(ok)),
            err: Box::new(sub(err)),
        },
        Ty::Fn { params, ret } => Ty::Fn {
            params: params.iter().map(sub).collect(),
            ret: Box::new(sub(ret)),
        },
        other => other.clone(),
    }
}
