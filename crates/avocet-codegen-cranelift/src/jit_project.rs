//! Records and methods shared across the modules of a project (LANG-16).
//!
//! A module names a struct or enum of another module by its qualified name (`geo.Acc`). Code
//! generation of one module sees its own definitions first, so the indices of its `StructId`s
//! hold, followed by every other module's definitions under their qualified names, with the
//! types those definitions mention qualified the same way. Methods of another module's types
//! are reached the same way: by `(qualified type name, method name)`.

use std::collections::{HashMap, HashSet};

use avocet_diag::{Diagnostic, ErrorCode, Patch, SourceFile, SpanRole};
use avocet_hir::{HirEnum, HirEnumVariantKind, HirStruct, Ty};
use avocet_mir::{MirFn, MirProgram};
use cranelift_module::FuncId;

use crate::jit::{ProgramMeta, inline_imported_consts, prepare_program, target_type_name};

/// Reports heap-using bodies selected for the tree emitter without compiling or running code.
pub fn memory_coverage_diagnostics(
    modules: &[(&str, &SourceFile, &MirProgram)],
) -> Vec<Diagnostic> {
    native_codegen_diagnostics(modules, true)
}

/// Checks async lowering and optionally reports heap-using bodies that use the tree emitter.
pub fn native_codegen_diagnostics(
    modules: &[(&str, &SourceFile, &MirProgram)],
    strict_memory: bool,
) -> Vec<Diagnostic> {
    if !strict_memory
        && modules.iter().all(|(_, _, mir)| {
            mir.functions
                .iter()
                .chain(mir.impls.iter().flat_map(|imp| &imp.methods))
                .all(|f| !f.sig.is_async && !super::jit_values::requires_native(&f.cfg))
                && mir
                    .tests
                    .iter()
                    .all(|test| !super::jit_values::requires_native(&test.cfg))
        })
    {
        return Vec::new();
    }
    let raw: Vec<_> = modules.iter().map(|(name, _, mir)| (*name, *mir)).collect();
    let prepared: Vec<_> = raw
        .iter()
        .map(|(name, mir)| {
            let mut mir = prepare_program(mir);
            inline_imported_consts(&mut mir, name, &raw);
            mir
        })
        .collect();
    let project: Vec<_> = raw
        .iter()
        .zip(&prepared)
        .map(|((name, _), mir)| (*name, mir))
        .collect();
    // Selection needs unique IDs to associate call sites with definitions. No symbols or
    // machine code are generated for these IDs.
    let mut ids = (0..).map(FuncId::from_u32);
    let mut imported_fns = HashMap::new();
    let mut imported_native = HashMap::new();
    let mut method_ids = HashMap::new();
    let mut diagnostics = Vec::new();
    for (index, ((name, source, _), mir)) in modules.iter().zip(&prepared).enumerate() {
        let (structs, enums) = project_types(index, &project);
        let mut methods = HashMap::new();
        let mut owned_method_params = HashMap::new();
        add_foreign_methods(
            &foreign_methods(index, &project),
            |method| {
                method_ids
                    .get(&(method.module, method.imp_idx, method.meth_idx))
                    .copied()
            },
            &mut methods,
            &mut owned_method_params,
        );
        let mut method_bodies = Vec::new();
        for (imp_idx, imp) in mir.impls.iter().enumerate() {
            if !imp.generic_params.is_empty() {
                continue;
            }
            let ty = target_type_name(&imp.target_type);
            for (meth_idx, method) in imp.methods.iter().enumerate() {
                if method.sig.generic_params.is_empty() {
                    let id = ids.next().unwrap();
                    method_ids.insert((index, imp_idx, meth_idx), id);
                    methods.insert(
                        (ty.clone(), method.sig.name.clone()),
                        (id, method.sig.return_type.clone(), false),
                    );
                    method_bodies.push((method, id));
                }
            }
        }
        let fn_ids = mir
            .functions
            .iter()
            .map(|f| f.sig.generic_params.is_empty().then(|| ids.next().unwrap()))
            .collect();
        let mut meta = ProgramMeta {
            gpu_sites: HashMap::new(),
            structs: &structs,
            struct_by_name: structs
                .iter()
                .enumerate()
                .map(|(i, s)| (s.name.clone(), i))
                .collect(),
            enums: &enums,
            enum_by_name: enums
                .iter()
                .enumerate()
                .map(|(i, e)| (e.name.clone(), i))
                .collect(),
            methods,
            imported_fns: imported_fns.clone(),
            fn_ids,
            unique_fbip_fns: HashMap::new(),
            foreign_fns: HashMap::new(),
            owned_cfg_fns: HashSet::new(),
            cfg_callees: HashMap::new(),
            owned_params: Vec::new(),
            owned_method_params,
            imported_native: imported_native.clone(),
            owned_imports: &mir.owned_imports,
        };
        meta.select_owned_cfg(&mir.functions, &mir.impls);
        let mut async_spans = HashSet::new();
        for (f, id) in mir
            .functions
            .iter()
            .zip(&meta.fn_ids)
            .filter_map(|(f, id)| Some((f, (*id)?)))
            .chain(method_bodies.iter().copied())
        {
            if f.sig.is_async && !meta.owned_cfg_fns.contains(&id) && async_spans.insert(f.sig.span)
            {
                diagnostics.push(Diagnostic::builder(
                    ErrorCode::E4017,
                    "This async body uses an operation or call unavailable in a native poll frame.",
                ).with_span(source.diagnostic_span(f.sig.span, SpanRole::Primary, None, true)).build());
            }
        }
        let native_ids: HashSet<_> = meta.cfg_callees.values().map(|(id, _)| *id).collect();
        let bodies = mir
            .functions
            .iter()
            .zip(&meta.fn_ids)
            .filter_map(|(f, id)| Some((f, (*id)?)))
            .chain(method_bodies)
            .filter(|(f, id)| {
                !meta.owned_cfg_fns.contains(id)
                    && !(native_ids.contains(id)
                        && (super::use_fbip_cfg_path(f)
                            || super::contracted_fbip_general(f).is_some()
                            || super::jit_ownership::par_kernel_fn(f)))
            })
            .map(|(f, _)| (&f.cfg, f.sig.span))
            .chain(
                mir.tests
                    .iter()
                    .filter(|test| !super::jit_ownership::use_owned_cfg_test(&test.cfg, &meta))
                    .map(|test| (&test.cfg, test.span)),
            );
        let mut reported = HashSet::new();
        for (cfg, span) in bodies {
            if !async_spans.contains(&span)
                && (super::jit_task::uses_task_closures(cfg)
                    || super::jit_values::requires_native(cfg))
            {
                diagnostics.push(
                    Diagnostic::builder(
                        ErrorCode::E4017,
                        "This body uses a task, map, callable value, JSON, or network operation unavailable in native code.",
                    )
                    .with_span(source.diagnostic_span(span, SpanRole::Primary, None, true))
                    .build(),
                );
                continue;
            }
            if !strict_memory || async_spans.contains(&span) {
                continue;
            }
            use super::jit_ownership::passes_str_literal;
            use avocet_mir::needs_rc;
            let heap = needs_rc(&cfg.return_type)
                || cfg.params.iter().any(|p| needs_rc(&p.ty))
                || cfg.locals.iter().any(|l| needs_rc(&l.ty))
                || cfg.temps.iter().any(|t| needs_rc(&t.ty))
                || passes_str_literal(cfg);
            if !heap || !reported.insert(span) {
                continue;
            }
            let u64_binding = cfg.return_type == Ty::U64
                || cfg.params.iter().any(|p| p.ty == Ty::U64)
                || cfg.locals.iter().any(|l| l.ty == Ty::U64);
            let (code, message) = if u64_binding {
                (ErrorCode::E4017, "Strict allocation auditing cannot track heap values in a body with u64 bindings.".to_string())
            } else {
                (
                    ErrorCode::W4019,
                    format!(
                        "Heap values in '{}' use the tree emitter and are outside Perceus reference tracking.",
                        cfg.name
                    ),
                )
            };
            let diagnostic = Diagnostic::builder(code, message);
            let diagnostic = if u64_binding {
                diagnostic.with_patch(Patch::review_unsupported_operation(
                    "Review the unsigned calculation boundary",
                    "Consider isolating u64 arithmetic in a function that handles only scalars so heap values can stay in code covered by the strict allocation audit. Keep the unsigned range and overflow behavior.",
                ))
            } else {
                diagnostic
            };
            diagnostics.push(
                diagnostic
                    .with_span(source.diagnostic_span(span, SpanRole::Primary, None, true))
                    .build(),
            );
        }
        imported_native.extend(meta.native_exports(name, mir));
        for (f, id) in mir.functions.iter().zip(meta.fn_ids) {
            if let Some(id) = id
                && f.sig.is_pub
            {
                imported_fns.insert((name.to_string(), f.sig.name.clone()), id);
            }
        }
    }
    diagnostics
}

/// `ty` as another module spells it: a struct or enum `local` to `module` becomes
/// `module.Name`.
pub(crate) fn qualify_ty(ty: &Ty, module: &str, local: &HashSet<&str>) -> Ty {
    let q = |t: &Ty| Box::new(qualify_ty(t, module, local));
    match ty {
        Ty::Named { name, args } => Ty::Named {
            name: if local.contains(name.as_str()) {
                format!("{module}.{name}")
            } else {
                name.clone()
            },
            args: args.iter().map(|a| qualify_ty(a, module, local)).collect(),
        },
        Ty::List(elem) => Ty::List(q(elem)),
        Ty::Optional(inner) => Ty::Optional(q(inner)),
        Ty::Map { key, value } => Ty::Map {
            key: q(key),
            value: q(value),
        },
        Ty::Tuple(elems) => Ty::Tuple(elems.iter().map(|e| qualify_ty(e, module, local)).collect()),
        Ty::Result { ok, err } => Ty::Result {
            ok: q(ok),
            err: q(err),
        },
        Ty::Fn { params, ret } => Ty::Fn {
            params: params
                .iter()
                .map(|p| qualify_ty(p, module, local))
                .collect(),
            ret: q(ret),
        },
        other => other.clone(),
    }
}

/// The struct and enum names `mir` defines.
pub(crate) fn local_types(mir: &MirProgram) -> HashSet<&str> {
    mir.structs
        .iter()
        .map(|s| s.name.as_str())
        .chain(mir.enums.iter().map(|e| e.name.as_str()))
        .collect()
}

/// The struct and enum definitions module `own` of `modules` sees: its own, then every
/// other module's under qualified names.
pub(crate) fn project_types(
    own: usize,
    modules: &[(&str, &MirProgram)],
) -> (Vec<HirStruct>, Vec<HirEnum>) {
    let (_, own_mir) = modules[own];
    let mut structs = own_mir.structs.clone();
    for builtin in ["std.json.JsonError", "std.io.IoError"] {
        if !structs.iter().any(|def| def.name == builtin)
            && let Some(error) = modules
                .iter()
                .find_map(|(_, mir)| mir.imported_structs.iter().find(|def| def.name == builtin))
        {
            structs.push(error.clone());
        }
    }
    let mut enums = own_mir.enums.clone();
    for (idx, (module, mir)) in modules.iter().enumerate() {
        if idx == own {
            continue;
        }
        let local = local_types(mir);
        for s in &mir.structs {
            if matches!(s.name.as_str(), "std.json.JsonError" | "std.io.IoError") {
                continue;
            }
            let mut s = s.clone();
            s.name = format!("{module}.{}", s.name);
            for field in &mut s.fields {
                field.ty = qualify_ty(&field.ty, module, &local);
            }
            structs.push(s);
        }
        for e in &mir.enums {
            let mut e = e.clone();
            e.name = format!("{module}.{}", e.name);
            for variant in &mut e.variants {
                match &mut variant.kind {
                    HirEnumVariantKind::Unit => {}
                    HirEnumVariantKind::Tuple(tys) => {
                        for t in tys {
                            *t = qualify_ty(t, module, &local);
                        }
                    }
                    HirEnumVariantKind::Struct(fields) => {
                        for f in fields {
                            f.ty = qualify_ty(&f.ty, module, &local);
                        }
                    }
                }
            }
            enums.push(e);
        }
    }
    (structs, enums)
}

/// A concrete impl method of another module, as an importer calls it.
pub(crate) struct ForeignMethod<'a> {
    /// Index of the defining module in the project.
    pub(crate) module: usize,
    pub(crate) imp_idx: usize,
    pub(crate) meth_idx: usize,
    /// The target type's name inside the defining module (its symbol spelling).
    pub(crate) own_type_name: String,
    /// The `(qualified type name, method name)` key an importer looks it up by.
    pub(crate) key: (String, String),
    /// The return type, qualified.
    pub(crate) ret: Ty,
    pub(crate) is_mut_self: bool,
    /// Which parameters (receiver first) the method takes `owned`.
    pub(crate) owned: Vec<bool>,
    pub(crate) method: &'a MirFn,
}

/// The concrete impl methods of every module of `modules` but `own`.
pub(crate) fn foreign_methods<'a>(
    own: usize,
    modules: &[(&str, &'a MirProgram)],
) -> Vec<ForeignMethod<'a>> {
    let mut out = Vec::new();
    for (idx, (module, mir)) in modules.iter().enumerate() {
        if idx == own {
            continue;
        }
        let local = local_types(mir);
        for (imp_idx, imp) in mir.impls.iter().enumerate() {
            let own_type_name = target_type_name(&imp.target_type);
            let key_type = target_type_name(&qualify_ty(&imp.target_type, module, &local));
            for (meth_idx, m) in imp.methods.iter().enumerate() {
                if !m.sig.generic_params.is_empty() {
                    continue;
                }
                out.push(ForeignMethod {
                    module: idx,
                    imp_idx,
                    meth_idx,
                    own_type_name: own_type_name.clone(),
                    key: (key_type.clone(), m.sig.name.clone()),
                    ret: qualify_ty(&m.sig.return_type, module, &local),
                    is_mut_self: m.sig.params.first().is_some_and(|p| p.is_self && p.is_mut),
                    owned: owned_param_flags(m),
                    method: m,
                });
            }
        }
    }
    out
}

/// Which parameters of `f` Perceus made `owned` heap parameters.
pub(crate) fn owned_param_flags(f: &MirFn) -> Vec<bool> {
    f.cfg
        .params
        .iter()
        .map(|p| p.ownership == avocet_mir::ParamOwnership::Owned && avocet_mir::needs_rc(&p.ty))
        .collect()
}

/// Adds the methods of `foreign` to a module's method and ownership tables, keeping the
/// module's own method of the same key.
pub(crate) fn add_foreign_methods<Id: Copy>(
    foreign: &[ForeignMethod<'_>],
    id_of: impl Fn(&ForeignMethod<'_>) -> Option<Id>,
    methods: &mut HashMap<(String, String), (Id, Ty, bool)>,
    owned_method_params: &mut HashMap<(String, String), Vec<bool>>,
) {
    for f in foreign {
        if methods.contains_key(&f.key) {
            continue;
        }
        let Some(id) = id_of(f) else {
            continue;
        };
        methods.insert(f.key.clone(), (id, f.ret.clone(), f.is_mut_self));
        owned_method_params.insert(f.key.clone(), f.owned.clone());
    }
}

/// The constants module `own` of `modules` sees: its own, then every other module's under
/// qualified names (`module.NAME`).
pub(crate) fn project_consts(
    own: usize,
    modules: &[(&str, &MirProgram)],
) -> Result<HashMap<String, crate::jit::ConstVal>, String> {
    let mut consts = crate::jit::eval_consts(modules[own].1)?;
    for (idx, (module, mir)) in modules.iter().enumerate() {
        if idx != own {
            for (name, value) in crate::jit::eval_consts(mir)? {
                consts.insert(format!("{module}.{name}"), value);
            }
        }
    }
    Ok(consts)
}
