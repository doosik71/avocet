use std::collections::{HashMap, HashSet};

use avocet_diag::{ByteSpan, Diagnostic, Severity};

use crate::hir::{FnSig, HirEnum, HirProgram, HirStruct, HirTrait};
use crate::ty::Ty;

/// Exported method metadata attached to a type in a module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportedMethod {
    pub is_pub: bool,
    pub trait_name: Option<String>,
    pub impl_generic_params: Vec<String>,
    pub target_type: Ty,
    pub sig: FnSig,
}

/// Exported symbol surface of a single compiled Avocet module.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModuleExport {
    pub module_path: String,
    pub functions: HashMap<String, (bool, FnSig)>,
    pub consts: HashMap<String, (bool, Ty, ByteSpan)>,
    pub structs: HashMap<String, (bool, HirStruct)>,
    pub enums: HashMap<String, (bool, HirEnum)>,
    pub traits: HashMap<String, (bool, HirTrait)>,
    pub methods_by_type: HashMap<String, Vec<ExportedMethod>>,
    pub trait_impls: HashSet<(String, String)>,
}

impl ModuleExport {
    pub fn from_hir(module_path: impl Into<String>, hir: &HirProgram) -> Self {
        let module_path = module_path.into();
        let mut local_types: HashSet<String> = HashSet::new();
        for s in &hir.structs {
            local_types.insert(s.name.clone());
        }
        for e in &hir.enums {
            local_types.insert(e.name.clone());
        }
        for t in &hir.traits {
            local_types.insert(t.name.clone());
        }

        let mut export = Self {
            module_path: module_path.clone(),
            ..Self::default()
        };

        for f in &hir.functions {
            let sig = qualify_fn_sig(&f.sig, &local_types, &module_path);
            export
                .functions
                .insert(f.sig.name.clone(), (f.sig.is_pub, sig));
        }
        for c in &hir.consts {
            export.consts.insert(
                c.name.clone(),
                (
                    c.is_pub,
                    qualify_ty(&c.ty, &local_types, &module_path),
                    c.span,
                ),
            );
        }
        for s in &hir.structs {
            let mut qs = s.clone();
            for field in &mut qs.fields {
                field.ty = qualify_ty(&field.ty, &local_types, &module_path);
            }
            export.structs.insert(s.name.clone(), (s.is_pub, qs));
        }
        for e in &hir.enums {
            let mut qe = e.clone();
            for v in &mut qe.variants {
                match &mut v.kind {
                    crate::hir::HirEnumVariantKind::Unit => {}
                    crate::hir::HirEnumVariantKind::Tuple(tys) => {
                        for t in tys {
                            *t = qualify_ty(t, &local_types, &module_path);
                        }
                    }
                    crate::hir::HirEnumVariantKind::Struct(fields) => {
                        for field in fields {
                            field.ty = qualify_ty(&field.ty, &local_types, &module_path);
                        }
                    }
                }
            }
            export.enums.insert(e.name.clone(), (e.is_pub, qe));
        }
        for t in &hir.traits {
            let mut qt = t.clone();
            for m in &mut qt.methods {
                *m = qualify_fn_sig(m, &local_types, &module_path);
            }
            export.traits.insert(t.name.clone(), (t.is_pub, qt));
        }
        for imp in &hir.impls {
            let q_target = qualify_ty(&imp.target_type, &local_types, &module_path);
            if let Some(type_name) = q_target.named_type_name() {
                if let Some(tname) = &imp.trait_name {
                    let q_trait = if local_types.contains(tname) {
                        format!("{module_path}.{tname}")
                    } else {
                        tname.clone()
                    };
                    export.trait_impls.insert((type_name.to_string(), q_trait));
                }
                let entry = export
                    .methods_by_type
                    .entry(type_name.to_string())
                    .or_default();
                for m in &imp.methods {
                    // Trait impl methods are always accessible when the trait/type is in scope.
                    let is_pub = imp.trait_name.is_some() || m.sig.is_pub;
                    entry.push(ExportedMethod {
                        is_pub,
                        trait_name: imp.trait_name.clone(),
                        impl_generic_params: imp.generic_params.clone(),
                        target_type: q_target.clone(),
                        sig: qualify_fn_sig(&m.sig, &local_types, &module_path),
                    });
                }
            }
        }

        export
    }

    /// Zeroes all source byte spans in this export surface so `salsa` early-cutoff compares
    /// pure semantic API signatures (immune to line-number shifts from function body edits).
    pub fn strip_spans(&mut self) {
        self.normalize_spans(false);
    }

    /// Retains navigation targets while clearing parameter locations and default expressions
    /// that belong to the defining module rather than the importer.
    pub fn retain_definition_spans(&mut self) {
        self.normalize_spans(true);
    }

    fn normalize_spans(&mut self, keep_definitions: bool) {
        let z = ByteSpan::new(0, 0);
        for (_, sig) in self.functions.values_mut() {
            normalize_fn_sig_spans(sig, keep_definitions);
        }
        if !keep_definitions {
            for (_, _, span) in self.consts.values_mut() {
                *span = z;
            }
            for (_, e) in self.enums.values_mut() {
                e.span = z;
                for v in &mut e.variants {
                    v.span = z;
                }
            }
        }
        for (_, s) in self.structs.values_mut() {
            if !keep_definitions {
                s.span = z;
            }
            for f in &mut s.fields {
                if !keep_definitions {
                    f.span = z;
                }
                f.default = None;
            }
            s.invariants.clear();
        }
        for (_, t) in self.traits.values_mut() {
            if !keep_definitions {
                t.span = z;
            }
            for m in &mut t.methods {
                normalize_fn_sig_spans(m, keep_definitions);
            }
        }
        for methods in self.methods_by_type.values_mut() {
            for m in methods {
                normalize_fn_sig_spans(&mut m.sig, keep_definitions);
            }
        }
    }
}

fn normalize_fn_sig_spans(sig: &mut FnSig, keep_definition: bool) {
    if !keep_definition {
        sig.span = ByteSpan::default();
    }
    for p in &mut sig.params {
        p.span = ByteSpan::default();
        p.insert_mut_at = 0;
    }
}

fn qualify_fn_sig(sig: &FnSig, local_types: &HashSet<String>, mod_path: &str) -> FnSig {
    let mut out = sig.clone();
    for p in &mut out.params {
        p.ty = qualify_ty(&p.ty, local_types, mod_path);
    }
    out.return_type = qualify_ty(&out.return_type, local_types, mod_path);
    out
}

fn qualify_ty(ty: &Ty, local_types: &HashSet<String>, mod_path: &str) -> Ty {
    match ty {
        Ty::Named { name, args } => {
            let new_name = if local_types.contains(name) {
                format!("{mod_path}.{name}")
            } else {
                name.clone()
            };
            Ty::Named {
                name: new_name,
                args: args
                    .iter()
                    .map(|a| qualify_ty(a, local_types, mod_path))
                    .collect(),
            }
        }
        Ty::List(inner) => Ty::List(Box::new(qualify_ty(inner, local_types, mod_path))),
        Ty::Map { key, value } => Ty::Map {
            key: Box::new(qualify_ty(key, local_types, mod_path)),
            value: Box::new(qualify_ty(value, local_types, mod_path)),
        },
        Ty::Tuple(elems) => Ty::Tuple(
            elems
                .iter()
                .map(|e| qualify_ty(e, local_types, mod_path))
                .collect(),
        ),
        Ty::Optional(inner) => Ty::Optional(Box::new(qualify_ty(inner, local_types, mod_path))),
        Ty::Result { ok, err } => Ty::Result {
            ok: Box::new(qualify_ty(ok, local_types, mod_path)),
            err: Box::new(qualify_ty(err, local_types, mod_path)),
        },
        Ty::Fn { params, ret } => Ty::Fn {
            params: params
                .iter()
                .map(|p| qualify_ty(p, local_types, mod_path))
                .collect(),
            ret: Box::new(qualify_ty(ret, local_types, mod_path)),
        },
        other => other.clone(),
    }
}

/// Registry of available modules for cross-file `use` path resolution.
#[derive(Clone, Debug, Default)]
pub struct ModuleRegistry {
    pub modules: HashMap<String, ModuleExport>,
    import_names: HashMap<String, String>,
    import_errors: HashMap<String, String>,
}

impl ModuleRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, export: ModuleExport) {
        self.modules.insert(export.module_path.clone(), export);
    }

    pub fn get(&self, module_path: &str) -> Option<&ModuleExport> {
        self.modules.get(module_path)
    }

    pub fn bind_import(&mut self, written: String, module: String) {
        self.import_names.insert(written, module);
    }

    pub fn reject_import(&mut self, written: String, reason: String) {
        self.import_errors.insert(written, reason);
    }

    pub(crate) fn import_name<'a>(&'a self, written: &'a str) -> &'a str {
        self.import_names
            .get(written)
            .map_or(written, String::as_str)
    }

    pub(crate) fn import_error(&self, written: &str) -> Option<&str> {
        self.import_errors.get(written).map(String::as_str)
    }
}

/// Aggregated result of lowering a multi-file Avocet project.
#[derive(Clone, Debug)]
pub struct ProjectHirResult {
    pub modules: HashMap<String, HirProgram>,
    pub registry: ModuleRegistry,
    pub diagnostics: Vec<Diagnostic>,
}

impl ProjectHirResult {
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }
}

/// Orders modules so dependencies imported via `use` are lowered before their dependents.
pub(crate) fn toposort_module_indices(
    modules: &[(String, &avocet_diag::SourceFile, &avocet_parser::Program)],
) -> Vec<usize> {
    let name_to_idx: HashMap<&str, usize> = modules
        .iter()
        .enumerate()
        .map(|(i, (name, _, _))| (name.as_str(), i))
        .collect();

    let mut visited = vec![false; modules.len()];
    let mut in_stack = HashSet::new();
    let mut order = Vec::with_capacity(modules.len());

    fn dfs(
        idx: usize,
        modules: &[(String, &avocet_diag::SourceFile, &avocet_parser::Program)],
        name_to_idx: &HashMap<&str, usize>,
        visited: &mut [bool],
        in_stack: &mut HashSet<usize>,
        order: &mut Vec<usize>,
    ) {
        if visited[idx] || in_stack.contains(&idx) {
            return;
        }
        in_stack.insert(idx);
        for item in &modules[idx].2.items {
            if let avocet_parser::Item::Use(u) = item {
                let dep = u
                    .path
                    .segments
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                if let Some(&dep_idx) = name_to_idx.get(dep.as_str()) {
                    dfs(dep_idx, modules, name_to_idx, visited, in_stack, order);
                }
            }
        }
        in_stack.remove(&idx);
        visited[idx] = true;
        order.push(idx);
    }

    for i in 0..modules.len() {
        dfs(
            i,
            modules,
            &name_to_idx,
            &mut visited,
            &mut in_stack,
            &mut order,
        );
    }
    order
}
