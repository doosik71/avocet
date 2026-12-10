//! MVS copy-on-write (`make_unique`) for the native CFG and tree translators.
//!
//! A record, tuple, list or pool that two bindings share is copied before an in-place update
//! writes into it, so the update reaches only the binding it names (see
//! `avocet_mir::uniqueness`). An object is unique when its header word is `0`: a thread-local
//! object with no other reference, not pinned for foreign code. Anything else (another
//! reference, a shared-atomic or pinned object, a constant or a stack object of another frame)
//! takes the copy.

use super::{FuncRef, FunctionBuilder, InstBuilder, LocalRtRefs, MemFlags, ProgramMeta, Ty, Value};
use super::{jit_ownership, types};
use cranelift_codegen::ir::Block;

/// The runtime copies of the `std.collections` and `std.arena` layouts.
#[derive(Clone, Copy)]
pub(super) struct CowRefs {
    map_copy: FuncRef,
    pub(super) list_copy: FuncRef,
    pub(super) arena_clone: FuncRef,
}

impl CowRefs {
    pub(super) fn from_core(mut core: impl FnMut(&str) -> Option<FuncRef>) -> Result<Self, String> {
        let mut get = |symbol: &str| {
            core(symbol).ok_or_else(|| format!("runtime symbol '{symbol}' is not in CORE_FNS"))
        };
        Ok(Self {
            map_copy: get("avocet_map_copy")?,
            list_copy: get("avocet_list_copy")?,
            arena_clone: get("avocet_arena_clone")?,
        })
    }
}

/// The objects an update of `place` writes into, root first, ending with `place` itself:
/// `o.inner.items` gives `o`, `o.inner` and `o.inner.items`.
pub(super) fn place_path(place: &super::MirPlace) -> Vec<&super::MirPlace> {
    let mut out = vec![place];
    let mut cur = place;
    while let super::MirPlace::Field { base, .. } | super::MirPlace::Index { base, .. } = cur {
        out.push(base.as_ref());
        cur = base;
    }
    out.reverse();
    out
}

/// The receiver a builtin method call updates in place: a list for `push`, a pool for
/// `insert`, `set`, `remove` and `clear`. `None` for every other call.
pub(super) fn updated_receiver<'a>(
    callee: &str,
    receiver_ty: impl FnOnce(&super::MirPlace) -> Option<Ty>,
    args: &'a [avocet_mir::MirCfgArg],
) -> Option<&'a super::MirPlace> {
    let method = callee.strip_prefix('.')?;
    let super::MirOperand::Place(place) = &args.first()?.operand else {
        return None;
    };
    let ty = receiver_ty(place)?;
    let updates = match method {
        "push" => matches!(ty, Ty::List(_)),
        "insert" | "set" | "remove" | "clear" => jit_ownership::pool_elem(&ty).is_some(),
        _ => false,
    };
    updates.then_some(place)
}

/// Whether copy-on-write can copy a value of type `ty`.
pub(super) fn copyable(meta: &ProgramMeta<'_>, ty: &Ty) -> bool {
    matches!(ty, Ty::List(_) | Ty::Tuple(_) | Ty::Map { .. })
        || jit_ownership::pool_elem(ty).is_some()
        || meta.struct_def(ty).is_some()
}

/// Branches on whether the object `value` points to is shared. Returns `(shared, done)`: the
/// builder is left in `shared`, which must end with a jump to `done`; a unique (or null) object
/// goes to `done` directly.
pub(super) fn branch_if_shared(builder: &mut FunctionBuilder<'_>, value: Value) -> (Block, Block) {
    let check = builder.create_block();
    let shared = builder.create_block();
    let done = builder.create_block();
    builder.set_cold_block(shared);
    builder.ins().brif(value, check, &[], done, &[]);
    builder.switch_to_block(check);
    let header = builder.ins().load(types::I64, MemFlags::new(), value, -8);
    builder.ins().brif(header, shared, &[], done, &[]);
    builder.switch_to_block(shared);
    (shared, done)
}

/// Emits a copy of the object `old` of type `ty` that holds a reference of its own to each heap
/// child, and returns it. The caller releases `old` and stores the copy where `old` was.
pub(super) fn copy_value(
    builder: &mut FunctionBuilder<'_>,
    rt: &LocalRtRefs,
    cow: &CowRefs,
    meta: &ProgramMeta<'_>,
    old: Value,
    ty: &Ty,
) -> Result<Value, String> {
    if matches!(ty, Ty::Map { .. }) {
        let call = builder.ins().call(cow.map_copy, &[old]);
        return Ok(builder.inst_results(call)[0]);
    }
    if let Ty::List(elem) = ty {
        let call = builder.ins().call(cow.list_copy, &[old]);
        let copy = builder.inst_results(call)[0];
        if avocet_mir::needs_rc(elem) {
            builder.ins().call(rt.list_dup_elems, &[copy]);
        }
        return Ok(copy);
    }
    if jit_ownership::pool_elem(ty).is_some() {
        let call = builder.ins().call(cow.arena_clone, &[old]);
        return Ok(builder.inst_results(call)[0]);
    }
    let words: Vec<Ty> = match ty {
        Ty::Tuple(elems) => elems.clone(),
        _ => {
            let def = meta
                .struct_def(ty)
                .ok_or_else(|| format!("copy-on-write of unsupported type '{ty}'"))?;
            let args = match ty {
                Ty::Named { args, .. } => args.as_slice(),
                _ => &[],
            };
            def.fields
                .iter()
                .map(|f| generic_arg(&f.ty, &def.generic_params, args))
                .collect()
        }
    };
    let size = builder
        .ins()
        .iconst(types::I64, (words.len().max(1) * 8) as i64);
    let align = builder.ins().iconst(types::I64, 8);
    let call = builder.ins().call(rt.alloc, &[size, align]);
    let copy = builder.inst_results(call)[0];
    for (i, word_ty) in words.iter().enumerate() {
        let offset = (i * 8) as i32;
        let word = builder.ins().load(types::I64, MemFlags::new(), old, offset);
        builder.ins().store(MemFlags::new(), word, copy, offset);
        if avocet_mir::needs_rc(word_ty) {
            builder.ins().call(rt.dup, &[word]);
        }
    }
    Ok(copy)
}

/// A field type with a record's generic parameter replaced by its type argument. A parameter
/// without an argument counts as a heap value, so its copy takes a reference (`avocet_dup`
/// ignores null and constants).
fn generic_arg(ty: &Ty, generics: &[String], args: &[Ty]) -> Ty {
    match ty {
        Ty::Named { name, args: inner } if inner.is_empty() => generics
            .iter()
            .position(|g| g == name)
            .map_or_else(|| ty.clone(), |i| args.get(i).cloned().unwrap_or(Ty::Str)),
        _ => ty.clone(),
    }
}

/// Releases the reference the updated binding held to the shared object `old`, for the tree
/// translator, which releases no children: a copy-on-write always leaves `old` with another
/// owner unless it is a shared-atomic or pinned object, which the runtime frees or parks.
pub(super) fn release_shared(
    builder: &mut FunctionBuilder<'_>,
    rt: &LocalRtRefs,
    meta: &ProgramMeta<'_>,
    old: Value,
    ty: &Ty,
) {
    if matches!(ty, Ty::List(_)) {
        builder.ins().call(rt.list_drop, &[old]);
        return;
    }
    if jit_ownership::pool_elem(ty).is_some() {
        // A pool keeps its slots alive for every other owner; its words are not released here.
        return;
    }
    let words = match ty {
        Ty::Tuple(elems) => elems.len(),
        _ => meta.struct_def(ty).map_or(1, |def| def.fields.len()),
    };
    let size = builder.ins().iconst(types::I64, (words.max(1) * 8) as i64);
    let align = builder.ins().iconst(types::I64, 8);
    builder.ins().call(rt.drop, &[old, size, align]);
}
