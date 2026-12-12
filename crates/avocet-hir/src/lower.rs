use std::collections::{HashMap, HashSet};

use avocet_diag::{ByteSpan, Diagnostic, ErrorCode, SourceFile, SpanRole, build_type_mismatch};
use avocet_parser as ast;

use crate::exhaustiveness::{EnumShape, VariantPatternShape, check_match_exhaustiveness};

use crate::hir::{
    BindingOrigin, EnumId, FnId, FnSig, HirBlock, HirCallee, HirConst, HirContract, HirEnum,
    HirEnumVariant, HirEnumVariantKind, HirExpr, HirExprKind, HirFn, HirImpl, HirInvariant,
    HirLambdaParam, HirMapEntry, HirMatchArm, HirParam, HirPattern, HirPatternKind, HirProgram,
    HirStmt, HirStringPart, HirStruct, HirStructField, HirStructLitField, HirTest, HirTrait,
    HirUse, LocalId, LocalInfo, StructId, TraitId,
};
use crate::infer::{classify_type_mismatch_fix, unify_branch_types};
use crate::modules::ModuleRegistry;
use crate::ty::Ty;

mod core_methods;
mod ffi;
mod py;
mod std_json;
mod std_sys;
mod std_tensor;

#[derive(Clone, Debug)]
struct ConstSymbol {
    ty: Ty,
    decl_span: ByteSpan,
}

#[derive(Clone, Debug)]
struct StructFieldMeta {
    name: String,
    ty: Ty,
    has_default: bool,
    span: ByteSpan,
}

#[derive(Clone, Debug)]
struct StructMeta {
    id: StructId,
    name: String,
    generic_params: Vec<String>,
    fields: Vec<StructFieldMeta>,
    span: ByteSpan,
}

#[derive(Clone, Debug)]
enum EnumVariantMetaKind {
    Unit,
    Tuple(Vec<Ty>),
    Struct(Vec<StructFieldMeta>),
}

impl EnumVariantMetaKind {
    /// The payload types of an instance of a generic enum (`T` → `i64` in `Maybe<i64>`).
    fn substitute(self, subst: &HashMap<String, Ty>) -> Self {
        if subst.is_empty() {
            return self;
        }
        match self {
            Self::Unit => Self::Unit,
            Self::Tuple(tys) => Self::Tuple(tys.iter().map(|t| t.substitute(subst)).collect()),
            Self::Struct(fields) => Self::Struct(
                fields
                    .into_iter()
                    .map(|f| StructFieldMeta {
                        ty: f.ty.substitute(subst),
                        ..f
                    })
                    .collect(),
            ),
        }
    }
}

#[derive(Clone, Debug)]
struct EnumVariantMeta {
    name: String,
    kind: EnumVariantMetaKind,
    span: ByteSpan,
}

#[derive(Clone, Debug)]
struct EnumMeta {
    id: EnumId,
    name: String,
    generic_params: Vec<String>,
    variants: Vec<EnumVariantMeta>,
    span: ByteSpan,
}

#[derive(Clone, Debug)]
struct TraitMeta {
    id: TraitId,
    is_pub: bool,
    name: String,
    generic_params: Vec<String>,
    methods: Vec<FnSig>,
    span: ByteSpan,
}

#[derive(Clone, Debug)]
struct MethodMeta {
    is_pub: bool,
    module: Option<String>,
    impl_generic_params: Vec<String>,
    target_type: Ty,
    sig: FnSig,
}

pub(crate) struct Lowerer<'a> {
    source: &'a SourceFile,
    registry: Option<&'a ModuleRegistry>,
    imports: Vec<HirUse>,
    import_aliases: HashMap<String, (String, ByteSpan)>,
    /// Aliases of `use` declarations whose module was not found. The `use` is reported once;
    /// uses of the alias are not reported again.
    unresolved_imports: HashSet<String>,
    fn_sigs: Vec<FnSig>,
    fn_map: HashMap<String, FnId>,
    const_map: HashMap<String, ConstSymbol>,
    structs: Vec<StructMeta>,
    struct_map: HashMap<String, StructId>,
    enums: Vec<EnumMeta>,
    enum_map: HashMap<String, EnumId>,
    traits: Vec<TraitMeta>,
    trait_map: HashMap<String, TraitId>,
    type_methods: HashMap<String, Vec<MethodMeta>>,
    trait_impls: HashSet<(String, String)>,
    current_self_ty: Option<Ty>,
    /// RFC-0004 scanned C headers keyed by foreign module path (`c:sqlite3.h`).
    foreign_headers: HashMap<String, avocet_ffi::CHeader>,
    /// Extra C include directories for `use c "header.h"` resolution.
    c_include_dirs: Vec<std::path::PathBuf>,
    /// C prototypes referenced by calls, per foreign module (Week 42 codegen imports).
    foreign_used: HashMap<String, std::collections::BTreeMap<String, avocet_ffi::CFnSig>>,
    /// `.pyi` stubs for `use py` imports (created on the first Python import).
    py_stubs: Option<avocet_ffi::PyStubSet>,
    /// Declared parameter defaults (`p: T = expr`) keyed by `(function name, parameter span)`;
    /// a call that omits trailing arguments gets these expressions checked in their place.
    param_defaults: HashMap<(String, ByteSpan), ast::Expr>,
    pub(crate) diagnostics: Vec<Diagnostic>,
    uses_json: bool,
    uses_io_error: bool,
    pub(crate) definitions: Option<Vec<crate::Definition>>,
    type_definitions: HashMap<String, ByteSpan>,
    generic_scopes: Vec<(ByteSpan, Vec<ast::Ident>)>,
}

impl<'a> Lowerer<'a> {
    pub(crate) fn new(source: &'a SourceFile, registry: Option<&'a ModuleRegistry>) -> Self {
        Self {
            source,
            registry,
            imports: Vec::new(),
            param_defaults: HashMap::new(),
            import_aliases: HashMap::new(),
            unresolved_imports: HashSet::new(),
            fn_sigs: Vec::new(),
            fn_map: HashMap::new(),
            const_map: HashMap::new(),
            structs: Vec::new(),
            struct_map: HashMap::new(),
            enums: Vec::new(),
            enum_map: HashMap::new(),
            traits: Vec::new(),
            trait_map: HashMap::new(),
            type_methods: HashMap::new(),
            trait_impls: HashSet::new(),
            current_self_ty: None,
            foreign_headers: HashMap::new(),
            c_include_dirs: Vec::new(),
            foreign_used: HashMap::new(),
            py_stubs: None,
            diagnostics: Vec::new(),
            uses_json: false,
            uses_io_error: false,
            definitions: None,
            type_definitions: HashMap::new(),
            generic_scopes: Vec::new(),
        }
    }

    pub(crate) fn enable_definitions(&mut self, program: &ast::Program) {
        self.definitions = Some(Vec::new());
        for item in &program.items {
            let (span, params) = match item {
                ast::Item::Struct(item) => {
                    self.type_definitions
                        .entry(item.name.name.clone())
                        .or_insert(item.name.span);
                    (item.span, &item.generic_params)
                }
                ast::Item::Enum(item) => {
                    self.type_definitions
                        .entry(item.name.name.clone())
                        .or_insert(item.name.span);
                    (item.span, &item.generic_params)
                }
                ast::Item::Trait(item) => {
                    for method in &item.methods {
                        self.add_generic_scope(method.span, &method.generic_params);
                    }
                    (item.span, &item.generic_params)
                }
                ast::Item::Impl(item) => {
                    for method in &item.methods {
                        self.add_generic_scope(method.span, &method.generic_params);
                    }
                    (item.span, &item.generic_params)
                }
                ast::Item::Fn(item) => (item.span, &item.generic_params),
                _ => continue,
            };
            self.add_generic_scope(span, params);
        }
    }

    fn add_generic_scope(&mut self, span: ByteSpan, params: &[ast::Ident]) {
        if !params.is_empty() {
            self.generic_scopes.push((span, params.to_vec()));
        }
    }

    fn record_named_type(&mut self, ident: &ast::Ident) {
        let generic = self.generic_scopes.iter().find_map(|(scope, params)| {
            if (scope.start..scope.end).contains(&ident.span.start) {
                params
                    .iter()
                    .find(|param| param.name == ident.name)
                    .map(|param| param.span)
            } else {
                None
            }
        });
        if let Some(span) = generic.or_else(|| self.type_definitions.get(&ident.name).copied()) {
            self.record_definition(ident.span, None, span);
        }
    }

    fn record_definition(
        &mut self,
        reference: ByteSpan,
        module: Option<&str>,
        declaration: ByteSpan,
    ) {
        if let Some(definitions) = &mut self.definitions {
            definitions.push(crate::Definition {
                reference,
                module: module.map(str::to_owned),
                declaration,
            });
        }
    }

    pub(crate) fn lower_program(&mut self, program: &ast::Program) -> HirProgram {
        // Pass 0: process `use` imports first so qualified types resolve in Pass 1.
        for item in &program.items {
            if let ast::Item::Use(u) = item {
                if let Some(foreign) = &u.foreign {
                    self.lower_foreign_use(u, foreign);
                    continue;
                }
                let segments: Vec<String> =
                    u.path.segments.iter().map(|s| s.name.clone()).collect();
                let written_path = segments.join(".");
                let full_path = self
                    .registry
                    .map_or(written_path.as_str(), |reg| reg.import_name(&written_path));
                let alias_ident = u
                    .alias
                    .as_ref()
                    .unwrap_or_else(|| u.path.segments.last().expect("path has >=1 segment"));
                let alias = alias_ident.name.clone();

                if let Some((_, prev_span)) = self.import_aliases.get(&alias) {
                    self.emit_duplicate(&alias, alias_ident.span, *prev_span);
                } else {
                    self.import_aliases
                        .insert(alias.clone(), (full_path.to_string(), alias_ident.span));
                }

                // A module path starts with its package's name.
                let package = segments[0].clone();
                if let Some(reg) = self.registry {
                    if let Some(reason) = reg.import_error(&written_path) {
                        self.emit_error(
                            ErrorCode::E4002,
                            reason.to_string(),
                            u.path.span,
                            format!("cannot import '{written_path}'"),
                        );
                        self.unresolved_imports.insert(alias.clone());
                    } else if let Some(export) = reg.get(full_path) {
                        for (ty_name, trait_name) in &export.trait_impls {
                            self.trait_impls
                                .insert((ty_name.clone(), trait_name.clone()));
                        }
                        for (ty_name, methods) in &export.methods_by_type {
                            let entry = self.type_methods.entry(ty_name.clone()).or_default();
                            for m in methods {
                                entry.push(MethodMeta {
                                    is_pub: m.is_pub,
                                    module: Some(export.module_path.clone()),
                                    impl_generic_params: m.impl_generic_params.clone(),
                                    target_type: m.target_type.clone(),
                                    sig: m.sig.clone(),
                                });
                            }
                        }
                    } else if !full_path.starts_with("std.") && full_path != "std" {
                        let file = segments.join("/");
                        self.emit_error(
                            ErrorCode::E4002,
                            format!(
                                "Undefined module '{full_path}'. A module is the file \
                                 '{file}.avo' under the directory of the file being built, \
                                 or a package: add `{package} = {{ path = \"...\" }}` to \
                                 '[dependencies]' in 'Avocet.toml'."
                            ),
                            u.path.span,
                            format!("module '{full_path}' was not found"),
                        );
                        self.unresolved_imports.insert(alias.clone());
                    }
                } else if !full_path.starts_with("std.") && full_path != "std" {
                    // A single file without sibling modules: no file matched the path.
                    let file = segments.join("/");
                    self.emit_error(
                        ErrorCode::E4002,
                        format!(
                            "Module '{full_path}' cannot be resolved: there is no file \
                             '{file}.avo' under the directory of the file being built. \
                             Create it, or make '{package}' a library package \
                             (`avocet pkg init --lib`, code in 'src/lib.avo') and add \
                             `{package} = {{ path = \"...\" }}` to the '[dependencies]' of \
                             this file's package."
                        ),
                        u.path.span,
                        format!("no module file '{file}.avo'"),
                    );
                    self.unresolved_imports.insert(alias.clone());
                }

                self.imports.push(HirUse {
                    path: full_path.split('.').map(str::to_string).collect(),
                    alias,
                    span: u.span,
                    foreign: None,
                });
            }
        }

        // Pass 1: collect all top-level const, struct, enum, trait, and function signatures.
        for item in &program.items {
            match item {
                ast::Item::Const(c) => {
                    let ty = self.resolve_type(&c.ty);
                    if let Some(prev) = self.const_map.get(&c.name.name) {
                        self.emit_duplicate(&c.name.name, c.name.span, prev.decl_span);
                    } else {
                        self.const_map.insert(
                            c.name.name.clone(),
                            ConstSymbol {
                                ty,
                                decl_span: c.name.span,
                            },
                        );
                    }
                }
                ast::Item::Fn(f) => {
                    let id = FnId(self.fn_sigs.len());
                    let sig = self.build_fn_sig(id, f);
                    if let Some(&prev_id) = self.fn_map.get(&sig.name) {
                        let prev_span = self.fn_sigs[prev_id.0].span;
                        self.emit_duplicate(&sig.name, sig.span, prev_span);
                    } else {
                        self.fn_map.insert(sig.name.clone(), id);
                    }
                    self.fn_sigs.push(sig);
                }
                // Metadata-only native API signatures are valid declarations. They do not
                // produce executable Avocet bodies; executable FFI remains `use c` / `use py`.
                ast::Item::ExternFn(_) => {}
                ast::Item::Struct(s) => {
                    let id = StructId(self.structs.len());
                    let mut fields = Vec::with_capacity(s.fields.len());
                    let mut seen_fields: HashMap<String, ByteSpan> = HashMap::new();
                    for f in &s.fields {
                        if let Some(&prev_span) = seen_fields.get(&f.name.name) {
                            self.emit_duplicate(&f.name.name, f.name.span, prev_span);
                        } else {
                            seen_fields.insert(f.name.name.clone(), f.name.span);
                        }
                        fields.push(StructFieldMeta {
                            name: f.name.name.clone(),
                            ty: self.resolve_type(&f.ty),
                            has_default: f.default.is_some(),
                            span: f.name.span,
                        });
                    }
                    if let Some(&prev_id) = self.struct_map.get(&s.name.name) {
                        let prev_span = self.structs[prev_id.0].span;
                        self.emit_duplicate(&s.name.name, s.name.span, prev_span);
                    } else {
                        self.struct_map.insert(s.name.name.clone(), id);
                    }
                    self.structs.push(StructMeta {
                        id,
                        name: s.name.name.clone(),
                        generic_params: s.generic_params.iter().map(|g| g.name.clone()).collect(),
                        fields,
                        span: s.name.span,
                    });
                }
                ast::Item::Enum(e) => {
                    let id = EnumId(self.enums.len());
                    let mut variants = Vec::with_capacity(e.variants.len());
                    let mut seen_variants: HashMap<String, ByteSpan> = HashMap::new();
                    for v in &e.variants {
                        if let Some(&prev_span) = seen_variants.get(&v.name.name) {
                            self.emit_duplicate(&v.name.name, v.name.span, prev_span);
                        } else {
                            seen_variants.insert(v.name.name.clone(), v.name.span);
                        }
                        let kind = match &v.kind {
                            ast::EnumVariantKind::Unit => EnumVariantMetaKind::Unit,
                            ast::EnumVariantKind::Tuple(tys) => EnumVariantMetaKind::Tuple(
                                tys.iter().map(|t| self.resolve_type(t)).collect(),
                            ),
                            ast::EnumVariantKind::Struct(sfields) => {
                                let mut metas = Vec::with_capacity(sfields.len());
                                let mut seen_sf: HashMap<String, ByteSpan> = HashMap::new();
                                for f in sfields {
                                    if let Some(&prev_span) = seen_sf.get(&f.name.name) {
                                        self.emit_duplicate(&f.name.name, f.name.span, prev_span);
                                    } else {
                                        seen_sf.insert(f.name.name.clone(), f.name.span);
                                    }
                                    metas.push(StructFieldMeta {
                                        name: f.name.name.clone(),
                                        ty: self.resolve_type(&f.ty),
                                        has_default: f.default.is_some(),
                                        span: f.name.span,
                                    });
                                }
                                EnumVariantMetaKind::Struct(metas)
                            }
                        };
                        variants.push(EnumVariantMeta {
                            name: v.name.name.clone(),
                            kind,
                            span: v.name.span,
                        });
                    }
                    if let Some(&prev_id) = self.enum_map.get(&e.name.name) {
                        let prev_span = self.enums[prev_id.0].span;
                        self.emit_duplicate(&e.name.name, e.name.span, prev_span);
                    } else {
                        self.enum_map.insert(e.name.name.clone(), id);
                    }
                    self.enums.push(EnumMeta {
                        id,
                        name: e.name.name.clone(),
                        generic_params: e.generic_params.iter().map(|g| g.name.clone()).collect(),
                        variants,
                        span: e.name.span,
                    });
                }
                ast::Item::Trait(t) => {
                    let id = TraitId(self.traits.len());
                    self.current_self_ty = Some(Ty::Named {
                        name: "Self".to_string(),
                        args: Vec::new(),
                    });
                    let mut methods = Vec::with_capacity(t.methods.len());
                    let mut seen_methods: HashMap<String, ByteSpan> = HashMap::new();
                    for (m_idx, m) in t.methods.iter().enumerate() {
                        if let Some(&prev_span) = seen_methods.get(&m.name.name) {
                            self.emit_duplicate(&m.name.name, m.name.span, prev_span);
                        } else {
                            seen_methods.insert(m.name.name.clone(), m.name.span);
                        }
                        methods.push(self.build_trait_method_sig(FnId(m_idx), m));
                    }
                    self.current_self_ty = None;
                    if let Some(&prev_id) = self.trait_map.get(&t.name.name) {
                        let prev_span = self.traits[prev_id.0].span;
                        self.emit_duplicate(&t.name.name, t.name.span, prev_span);
                    } else {
                        self.trait_map.insert(t.name.name.clone(), id);
                    }
                    self.traits.push(TraitMeta {
                        id,
                        is_pub: t.is_pub,
                        name: t.name.name.clone(),
                        generic_params: t.generic_params.iter().map(|g| g.name.clone()).collect(),
                        methods,
                        span: t.name.span,
                    });
                }
                ast::Item::Impl(_) | ast::Item::Use(_) | ast::Item::Test(_) => {}
            }
        }

        // Pass 1b: collect impl method signatures and trait impl relationships.
        for item in &program.items {
            if let ast::Item::Impl(imp) = item {
                let target_type = self.resolve_type(&imp.target_type);
                self.current_self_ty = Some(target_type.clone());
                let impl_generics: Vec<String> =
                    imp.generic_params.iter().map(|g| g.name.clone()).collect();
                if let Some(type_name) = target_type.named_type_name().map(str::to_string) {
                    if let Some(tpath) = &imp.trait_path {
                        let canonical_trait = self.canonicalize_trait_path_name(tpath);
                        self.trait_impls
                            .insert((type_name.clone(), canonical_trait));
                    }
                    for (idx, m) in imp.methods.iter().enumerate() {
                        let sig = self.build_fn_sig(FnId(idx), m);
                        let is_pub = imp.trait_path.is_some() || sig.is_pub;
                        self.type_methods
                            .entry(type_name.clone())
                            .or_default()
                            .push(MethodMeta {
                                is_pub,
                                module: None,
                                impl_generic_params: impl_generics.clone(),
                                target_type: target_type.clone(),
                                sig,
                            });
                    }
                }
                self.current_self_ty = None;
            }
        }

        // Pass 2: type-check consts, structs/invariants, enums, traits, impls, functions, and tests.
        let mut consts = Vec::new();
        let mut structs = Vec::new();
        let mut enums = Vec::new();
        let mut traits = Vec::new();
        let mut impls = Vec::new();
        let mut functions = Vec::new();
        let mut tests = Vec::new();
        let mut fn_idx = 0usize;
        let mut struct_idx = 0usize;
        let mut enum_idx = 0usize;
        let mut trait_idx = 0usize;

        for item in &program.items {
            match item {
                ast::Item::Const(c) => {
                    let expected_ty = self.resolve_type(&c.ty);
                    let mut ctx = BodyChecker::new(self, Ty::Unit, false);
                    let value = ctx.check_expr(&c.value, Some(&expected_ty));
                    ctx.expect_assignable(&expected_ty, &value.ty, value.span, "constant value");
                    ctx.validate_const_expr(&value);
                    consts.push(HirConst {
                        is_pub: c.is_pub,
                        name: c.name.name.clone(),
                        ty: expected_ty,
                        value,
                        span: c.span,
                    });
                }
                ast::Item::Struct(s) => {
                    let id = self.structs[struct_idx].id;
                    struct_idx += 1;
                    structs.push(self.lower_struct(s, id));
                }
                ast::Item::Enum(e) => {
                    let id = self.enums[enum_idx].id;
                    enum_idx += 1;
                    enums.push(self.lower_enum(e, id));
                }
                ast::Item::Trait(t) => {
                    let tmeta = self.traits[trait_idx].clone();
                    trait_idx += 1;
                    traits.push(HirTrait {
                        id: tmeta.id,
                        is_pub: tmeta.is_pub,
                        name: tmeta.name,
                        generic_params: tmeta.generic_params,
                        methods: tmeta.methods,
                        span: t.span,
                    });
                }
                ast::Item::Impl(imp) => {
                    impls.push(self.lower_impl(imp));
                }
                ast::Item::Fn(f) => {
                    let sig = self.fn_sigs[fn_idx].clone();
                    fn_idx += 1;
                    let hir_fn = self.lower_fn(f, sig);
                    functions.push(hir_fn);
                }
                ast::Item::Test(t) => {
                    let hir_test = self.lower_test(t);
                    tests.push(hir_test);
                }
                ast::Item::Use(_) => {}
                ast::Item::ExternFn(_) => {}
            }
        }

        self.attach_foreign_functions();
        let (mut imported_structs, imported_enums) = self.imported_types();
        if self.uses_json {
            imported_structs.push(std_json::error_struct());
        }
        if self.uses_io_error {
            imported_structs.push(std_sys::io_error_struct());
        }
        HirProgram {
            imports: self.imports.clone(),
            consts,
            structs,
            enums,
            traits,
            impls,
            functions,
            tests,
            imported_structs,
            imported_enums,
        }
    }

    /// The structs and enums of the modules this program imports, under the qualified names
    /// it spells them by (`module.Type`); the registry already qualified their field types.
    fn imported_types(&self) -> (Vec<HirStruct>, Vec<HirEnum>) {
        let mut structs = Vec::new();
        let mut enums = Vec::new();
        let Some(reg) = self.registry else {
            return (structs, enums);
        };
        let mut seen = HashSet::new();
        for import in self.imports.iter().filter(|u| u.foreign.is_none()) {
            let module = import.path.join(".");
            let Some(export) = reg.get(&module).filter(|_| seen.insert(module.clone())) else {
                continue;
            };
            let mut names: Vec<&String> = export.structs.keys().collect();
            names.sort();
            for name in names {
                let mut s = export.structs[name].1.clone();
                s.name = format!("{module}.{name}");
                structs.push(s);
            }
            let mut names: Vec<&String> = export.enums.keys().collect();
            names.sort();
            for name in names {
                let mut e = export.enums[name].1.clone();
                e.name = format!("{module}.{name}");
                enums.push(e);
            }
        }
        (structs, enums)
    }

    fn build_fn_sig(&mut self, id: FnId, f: &ast::FnDecl) -> FnSig {
        let mut params = Vec::with_capacity(f.params.len());
        let mut seen_params: HashMap<String, ByteSpan> = HashMap::new();
        for (idx, p) in f.params.iter().enumerate() {
            if let Some(&prev_span) = seen_params.get(&p.name.name) {
                self.emit_duplicate(&p.name.name, p.name.span, prev_span);
            } else {
                seen_params.insert(p.name.name.clone(), p.name.span);
            }
            let ty = self.resolve_type(&p.ty);
            let insert_mut_at = if p.is_self {
                p.name.span.start
            } else {
                p.ty.span.start
            };
            if let Some(default) = &p.default {
                self.param_defaults
                    .insert((f.name.name.clone(), p.span), default.clone());
            }
            params.push(HirParam {
                local_id: LocalId(idx),
                name: p.name.name.clone(),
                is_mut: p.is_mut,
                is_self: p.is_self,
                ty,
                has_default: p.default.is_some(),
                span: p.span,
                insert_mut_at,
            });
        }
        let return_type = f
            .return_type
            .as_ref()
            .map_or(Ty::Unit, |t| self.resolve_type(t));
        let contract_texts = f.contracts.iter().map(|c| c.raw_text.clone()).collect();
        let generic_bounds = self.collect_generic_bounds(&f.generic_bounds);
        FnSig {
            id,
            is_pub: f.is_pub,
            is_async: f.is_async,
            name: f.name.name.clone(),
            generic_params: f.generic_params.iter().map(|g| g.name.clone()).collect(),
            generic_bounds,
            params,
            return_type,
            contract_texts,
            span: f.name.span,
        }
    }

    fn canonicalize_trait_path_name(&self, path: &ast::Path) -> String {
        if path.segments.len() == 2
            && let Some((mod_path, _)) = self.import_aliases.get(&path.segments[0].name)
        {
            return format!("{mod_path}.{}", path.segments[1].name);
        }
        path.segments
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(".")
    }

    fn collect_generic_bounds(&self, bounds: &[ast::GenericBound]) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for b in bounds {
            for tpath in &b.traits {
                out.push((
                    b.param.name.clone(),
                    self.canonicalize_trait_path_name(tpath),
                ));
            }
        }
        out
    }

    fn lookup_trait_methods(&self, canonical_trait_name: &str) -> Option<Vec<FnSig>> {
        if let Some(&tid) = self.trait_map.get(canonical_trait_name) {
            return Some(self.traits[tid.0].methods.clone());
        }
        if let Some(reg) = self.registry
            && let Some((mod_path, tname)) = canonical_trait_name.rsplit_once('.')
            && let Some(export) = reg.get(mod_path)
            && let Some((_, ht)) = export.traits.get(tname)
        {
            return Some(ht.methods.clone());
        }
        None
    }

    fn lookup_enum_shape(&self, canonical_enum_name: &str) -> Option<EnumShape> {
        if let Some(&eid) = self.enum_map.get(canonical_enum_name) {
            let emeta = &self.enums[eid.0];
            let variants = emeta
                .variants
                .iter()
                .map(|v| {
                    let shape = match &v.kind {
                        EnumVariantMetaKind::Unit => VariantPatternShape::Unit,
                        EnumVariantMetaKind::Tuple(tys) => VariantPatternShape::Tuple(tys.clone()),
                        EnumVariantMetaKind::Struct(fields) => VariantPatternShape::Struct(
                            fields
                                .iter()
                                .map(|f| (f.name.clone(), f.ty.clone()))
                                .collect(),
                        ),
                    };
                    (v.name.clone(), shape)
                })
                .collect();
            return Some(EnumShape {
                display_name: emeta.name.clone(),
                generic_params: emeta.generic_params.clone(),
                variants,
            });
        }
        if let Some(reg) = self.registry
            && let Some((mod_path, ename)) = canonical_enum_name.rsplit_once('.')
            && let Some(export) = reg.get(mod_path)
            && let Some((_, he)) = export.enums.get(ename)
        {
            let display_prefix = self
                .import_aliases
                .iter()
                .find(|(_, (mp, _))| mp == mod_path)
                .map(|(alias, _)| format!("{alias}.{}", he.name))
                .unwrap_or_else(|| format!("{mod_path}.{}", he.name));
            let variants = he
                .variants
                .iter()
                .map(|v| {
                    let shape = match &v.kind {
                        HirEnumVariantKind::Unit => VariantPatternShape::Unit,
                        HirEnumVariantKind::Tuple(tys) => VariantPatternShape::Tuple(tys.clone()),
                        HirEnumVariantKind::Struct(fields) => VariantPatternShape::Struct(
                            fields
                                .iter()
                                .map(|f| (f.name.clone(), f.ty.clone()))
                                .collect(),
                        ),
                    };
                    (v.name.clone(), shape)
                })
                .collect();
            return Some(EnumShape {
                display_name: display_prefix,
                generic_params: he.generic_params.clone(),
                variants,
            });
        }
        None
    }

    fn build_trait_method_sig(&mut self, id: FnId, m: &ast::FnSignature) -> FnSig {
        let mut params = Vec::with_capacity(m.params.len());
        let mut seen_params: HashMap<String, ByteSpan> = HashMap::new();
        for (idx, p) in m.params.iter().enumerate() {
            if let Some(&prev_span) = seen_params.get(&p.name.name) {
                self.emit_duplicate(&p.name.name, p.name.span, prev_span);
            } else {
                seen_params.insert(p.name.name.clone(), p.name.span);
            }
            let ty = self.resolve_type(&p.ty);
            let insert_mut_at = if p.is_self {
                p.name.span.start
            } else {
                p.ty.span.start
            };
            if let Some(default) = &p.default {
                self.param_defaults
                    .insert((m.name.name.clone(), p.span), default.clone());
            }
            params.push(HirParam {
                local_id: LocalId(idx),
                name: p.name.name.clone(),
                is_mut: p.is_mut,
                is_self: p.is_self,
                ty,
                has_default: p.default.is_some(),
                span: p.span,
                insert_mut_at,
            });
        }
        let return_type = m
            .return_type
            .as_ref()
            .map_or(Ty::Unit, |t| self.resolve_type(t));
        let contract_texts = m.contracts.iter().map(|c| c.raw_text.clone()).collect();
        let generic_bounds = self.collect_generic_bounds(&m.generic_bounds);
        FnSig {
            id,
            is_pub: true,
            is_async: m.is_async,
            name: m.name.name.clone(),
            generic_params: m.generic_params.iter().map(|g| g.name.clone()).collect(),
            generic_bounds,
            params,
            return_type,
            contract_texts,
            span: m.name.span,
        }
    }

    fn resolve_trait_path(
        &mut self,
        path: &ast::Path,
    ) -> Option<(Option<TraitId>, String, Vec<FnSig>)> {
        let name = self.canonicalize_trait_path_name(path);
        if std_json::is_trait(&name) {
            return Some((None, name, Vec::new()));
        }
        match path.segments.as_slice() {
            [single] => {
                if let Some(&tid) = self.trait_map.get(&single.name) {
                    let tmeta = &self.traits[tid.0];
                    let result = (Some(tid), tmeta.name.clone(), tmeta.methods.clone());
                    self.record_definition(single.span, None, tmeta.span);
                    Some(result)
                } else {
                    self.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined trait '{}'.", single.name),
                        single.span,
                        format!("trait '{}' is not defined in this scope", single.name),
                    );
                    None
                }
            }
            [mod_seg, trait_seg] => {
                let Some((mod_path, _)) = self.import_aliases.get(&mod_seg.name).cloned() else {
                    self.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined module alias '{}'.", mod_seg.name),
                        mod_seg.span,
                        format!("module '{}' is not imported", mod_seg.name),
                    );
                    return None;
                };
                let Some(export) = self.registry.and_then(|r| r.get(&mod_path)) else {
                    self.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined trait '{}.{}'.", mod_seg.name, trait_seg.name),
                        path.span,
                        "trait could not be resolved",
                    );
                    return None;
                };
                self.record_definition(mod_seg.span, Some(&mod_path), ByteSpan::default());
                match export.traits.get(&trait_seg.name) {
                    Some((is_pub, t)) => {
                        if !*is_pub {
                            self.emit_error(
                                ErrorCode::E4011,
                                format!(
                                    "Trait '{}' from module '{}' is private; mark it 'pub trait' to implement it here.",
                                    trait_seg.name, mod_path
                                ),
                                trait_seg.span,
                                "private trait cannot be accessed outside its module",
                            );
                        } else {
                            self.record_definition(trait_seg.span, Some(&mod_path), t.span);
                        }
                        Some((None, format!("{mod_path}.{}", t.name), t.methods.clone()))
                    }
                    None => {
                        self.emit_error(
                            ErrorCode::E4002,
                            format!(
                                "Undefined trait '{}' in module '{}'.",
                                trait_seg.name, mod_path
                            ),
                            trait_seg.span,
                            format!("module '{mod_path}' has no trait '{}'", trait_seg.name),
                        );
                        None
                    }
                }
            }
            _ => {
                self.emit_error(
                    ErrorCode::E4002,
                    "Unsupported multi-segment trait path.",
                    path.span,
                    "expected 'Trait' or 'module.Trait'",
                );
                None
            }
        }
    }

    fn lower_impl(&mut self, imp: &ast::ImplDecl) -> HirImpl {
        let target_type = self.resolve_type(&imp.target_type);
        self.current_self_ty = Some(target_type.clone());

        let mut trait_id = None;
        let mut trait_name = None;
        let mut trait_methods: Option<Vec<FnSig>> = None;

        if let Some(tpath) = &imp.trait_path
            && let Some((tid, tname, tmethods)) = self.resolve_trait_path(tpath)
        {
            trait_id = tid;
            trait_name = Some(tname);
            trait_methods = Some(tmethods);
        }

        let mut methods = Vec::with_capacity(imp.methods.len());
        let mut seen_methods: HashMap<String, ByteSpan> = HashMap::new();
        for (idx, m) in imp.methods.iter().enumerate() {
            if let Some(&prev_span) = seen_methods.get(&m.name.name) {
                self.emit_duplicate(&m.name.name, m.name.span, prev_span);
            } else {
                seen_methods.insert(m.name.name.clone(), m.name.span);
            }
            let sig = self.build_fn_sig(FnId(idx), m);
            methods.push(self.lower_fn(m, sig));
        }

        // Validate trait conformance: missing required methods (E4010), unknown methods (E4008),
        // and signature compatibility (E4003 / E4001).
        if let (Some(tname), Some(req_methods)) = (&trait_name, &trait_methods) {
            let mut self_subst = HashMap::new();
            self_subst.insert("Self".to_string(), target_type.clone());

            for m in &methods {
                let Some(req) = req_methods.iter().find(|rm| rm.name == m.sig.name) else {
                    self.emit_error(
                        ErrorCode::E4008,
                        format!(
                            "Method '{}' is not a member of trait '{tname}'.",
                            m.sig.name
                        ),
                        m.sig.span,
                        format!("trait '{tname}' does not declare method '{}'", m.sig.name),
                    );
                    continue;
                };

                if m.sig.params.len() != req.params.len() {
                    self.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "Method '{}' in 'impl {tname} for {target_type}' has {} parameter(s), but trait '{tname}' expects {}.",
                            m.sig.name,
                            m.sig.params.len(),
                            req.params.len()
                        ),
                        m.sig.span,
                        format!("expected {} parameter(s)", req.params.len()),
                    );
                } else {
                    for (impl_p, req_p) in m.sig.params.iter().zip(req.params.iter()) {
                        let expected_p_ty = req_p.ty.substitute(&self_subst);
                        if !expected_p_ty.is_assignable_from(&impl_p.ty)
                            || !impl_p.ty.is_assignable_from(&expected_p_ty)
                        {
                            self.emit_error(
                                ErrorCode::E4001,
                                format!(
                                    "Parameter '{}' of method '{}' in 'impl {tname} for {target_type}' has type '{}', expected '{}'.",
                                    impl_p.name, m.sig.name, impl_p.ty, expected_p_ty
                                ),
                                impl_p.span,
                                format!("expected '{expected_p_ty}', found '{}'", impl_p.ty),
                            );
                        }
                    }
                }

                let expected_ret = req.return_type.substitute(&self_subst);
                if !expected_ret.is_assignable_from(&m.sig.return_type)
                    || !m.sig.return_type.is_assignable_from(&expected_ret)
                {
                    self.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Return type of method '{}' in 'impl {tname} for {target_type}' is '{}', expected '{}'.",
                            m.sig.name, m.sig.return_type, expected_ret
                        ),
                        m.sig.span,
                        format!("expected return type '{expected_ret}'"),
                    );
                }
            }

            for req in req_methods {
                if !seen_methods.contains_key(&req.name) {
                    self.emit_error(
                        ErrorCode::E4010,
                        format!(
                            "Missing method '{}' in implementation of trait '{tname}' for '{target_type}'.",
                            req.name
                        ),
                        imp.span,
                        format!("missing required trait method '{}'", req.format_signature()),
                    );
                }
            }
        }

        self.current_self_ty = None;

        HirImpl {
            generic_params: imp.generic_params.iter().map(|g| g.name.clone()).collect(),
            trait_id,
            trait_name,
            target_type,
            methods,
            span: imp.span,
        }
    }

    fn lower_struct(&mut self, s: &ast::StructDecl, id: StructId) -> HirStruct {
        let mut hir_fields = Vec::with_capacity(s.fields.len());
        for f in &s.fields {
            let field_ty = self.resolve_type(&f.ty);
            let default = f.default.as_ref().map(|expr| {
                let mut ctx = BodyChecker::new(self, Ty::Unit, false);
                let checked = ctx.check_expr(expr, Some(&field_ty));
                ctx.expect_assignable(&field_ty, &checked.ty, checked.span, "field default value");
                checked
            });
            hir_fields.push(HirStructField {
                is_pub: f.is_pub,
                name: f.name.name.clone(),
                ty: field_ty,
                default,
                span: f.span,
            });
        }

        let mut invariants = Vec::with_capacity(s.invariants.len());
        for inv in &s.invariants {
            let mut ctx = BodyChecker::new(self, Ty::Unit, false);
            ctx.push_scope();
            for field in &hir_fields {
                ctx.add_local(
                    field.name.clone(),
                    false,
                    field.ty.clone(),
                    field.span,
                    BindingOrigin::Let {
                        insert_mut_at: field.span.start,
                    },
                );
            }
            let cond = ctx.check_expr(&inv.condition, Some(&Ty::Bool));
            ctx.expect_assignable(&Ty::Bool, &cond.ty, cond.span, "struct invariant");
            ctx.pop_scope();
            invariants.push(HirInvariant {
                condition: cond,
                raw_text: inv.raw_text.clone(),
                span: inv.span,
            });
        }

        HirStruct {
            id,
            is_pub: s.is_pub,
            name: s.name.name.clone(),
            generic_params: s.generic_params.iter().map(|g| g.name.clone()).collect(),
            fields: hir_fields,
            invariants,
            span: s.span,
        }
    }

    fn lower_enum(&mut self, e: &ast::EnumDecl, id: EnumId) -> HirEnum {
        let mut variants = Vec::with_capacity(e.variants.len());
        for v in &e.variants {
            let kind = match &v.kind {
                ast::EnumVariantKind::Unit => HirEnumVariantKind::Unit,
                ast::EnumVariantKind::Tuple(tys) => {
                    HirEnumVariantKind::Tuple(tys.iter().map(|t| self.resolve_type(t)).collect())
                }
                ast::EnumVariantKind::Struct(fields) => {
                    let mut hir_fields = Vec::with_capacity(fields.len());
                    for f in fields {
                        let field_ty = self.resolve_type(&f.ty);
                        let default = f.default.as_ref().map(|expr| {
                            let mut ctx = BodyChecker::new(self, Ty::Unit, false);
                            let checked = ctx.check_expr(expr, Some(&field_ty));
                            ctx.expect_assignable(
                                &field_ty,
                                &checked.ty,
                                checked.span,
                                "variant field default value",
                            );
                            checked
                        });
                        hir_fields.push(HirStructField {
                            is_pub: f.is_pub,
                            name: f.name.name.clone(),
                            ty: field_ty,
                            default,
                            span: f.span,
                        });
                    }
                    HirEnumVariantKind::Struct(hir_fields)
                }
            };
            variants.push(HirEnumVariant {
                name: v.name.name.clone(),
                kind,
                span: v.span,
            });
        }

        HirEnum {
            id,
            is_pub: e.is_pub,
            name: e.name.name.clone(),
            generic_params: e.generic_params.iter().map(|g| g.name.clone()).collect(),
            variants,
            span: e.span,
        }
    }

    fn lower_fn(&mut self, f: &ast::FnDecl, sig: FnSig) -> HirFn {
        // Validate that every trait referenced in generic bounds exists and is visible.
        for b in &f.generic_bounds {
            for tpath in &b.traits {
                let _ = self.resolve_trait_path(tpath);
            }
        }
        let mut ctx = BodyChecker::new(self, sig.return_type.clone(), false);
        ctx.active_generic_bounds = sig.generic_bounds.clone();
        ctx.async_depth = usize::from(sig.is_async);
        ctx.push_scope();
        for p in &sig.params {
            ctx.add_local(
                p.name.clone(),
                p.is_mut,
                p.ty.clone(),
                p.span,
                BindingOrigin::Param {
                    insert_mut_at: p.insert_mut_at,
                },
            );
        }

        for (ast_p, hir_p) in f.params.iter().zip(sig.params.iter()) {
            if let Some(default) = &ast_p.default {
                if hir_p.is_mut {
                    ctx.lowerer.emit_error(
                        ErrorCode::E4003,
                        "A mutable parameter needs an explicit argument.",
                        default.span,
                        "default on a mutable parameter",
                    );
                }
                ctx.check_param_default(default, &hir_p.ty);
            } else if sig.params[..hir_p.local_id.0].iter().any(|p| p.has_default) {
                ctx.lowerer.emit_error(
                    ErrorCode::E4003,
                    "Required parameters must come before default parameters.",
                    hir_p.span,
                    "required parameter after a default",
                );
            }
        }

        // Check contracts (`requires` / `ensures`)
        let mut contracts = Vec::with_capacity(f.contracts.len());
        for clause in &f.contracts {
            ctx.in_ensures = matches!(clause.kind, ast::ContractKind::Ensures);
            let cond = ctx.check_expr(&clause.condition, Some(&Ty::Bool));
            ctx.expect_assignable(&Ty::Bool, &cond.ty, cond.span, "contract condition");
            contracts.push(HirContract {
                kind: clause.kind,
                condition: cond,
                raw_text: clause.raw_text.clone(),
                span: clause.span,
            });
        }
        ctx.in_ensures = false;

        let expected_body_ty = if sig.return_type == Ty::Unit {
            None
        } else {
            Some(sig.return_type.clone())
        };
        let body = ctx.check_block(&f.body, expected_body_ty.as_ref());

        // Check implicit tail return value against function return type
        if let Some(tail) = &body.tail_expr {
            if sig.return_type != Ty::Unit && !expr_always_returns(tail) {
                ctx.expect_assignable(&sig.return_type, &tail.ty, tail.span, "return value");
            }
        } else if sig.return_type != Ty::Unit && !block_always_returns(&body) {
            ctx.lowerer.emit_error(
                ErrorCode::E4006,
                format!(
                    "Function '{}' must return a value of type '{}'.",
                    sig.name, sig.return_type
                ),
                f.body.span,
                format!("missing return value of type '{}'", sig.return_type),
            );
        }

        ctx.pop_scope();
        let locals = ctx.locals;

        HirFn {
            sig,
            locals,
            contracts,
            body,
        }
    }

    fn lower_test(&mut self, t: &ast::TestDecl) -> HirTest {
        let mut ctx = BodyChecker::new(self, Ty::Unit, false);
        ctx.push_scope();
        let body = ctx.check_block(&t.body, None);
        ctx.pop_scope();
        HirTest {
            name: t.name.clone(),
            locals: ctx.locals,
            body,
            span: t.span,
        }
    }

    fn resolve_type(&mut self, ty: &ast::TypeExpr) -> Ty {
        match &ty.kind {
            ast::TypeKind::SelfType => self.current_self_ty.clone().unwrap_or_else(|| Ty::Named {
                name: "Self".to_string(),
                args: Vec::new(),
            }),
            ast::TypeKind::Named { path, generic_args } => {
                let args: Vec<Ty> = generic_args.iter().map(|a| self.resolve_type(a)).collect();
                let canonical_name = self.canonicalize_trait_path_name(path);
                if canonical_name == crate::ty::TENSOR {
                    return self.resolve_tensor_type(args, ty.span);
                }
                if args.is_empty()
                    && (crate::ty::is_network_handle(&canonical_name)
                        || crate::ty::is_db_handle(&canonical_name))
                {
                    return Ty::Named {
                        name: canonical_name,
                        args,
                    };
                }
                if args.is_empty() && canonical_name == std_json::ERROR {
                    self.uses_json = true;
                    return std_json::error_ty();
                }
                if args.is_empty() && canonical_name == std_sys::IO_ERROR {
                    self.uses_io_error = true;
                    return std_sys::io_error_ty();
                }
                if path.segments.len() == 2
                    && let Some((mod_path, _)) =
                        self.import_aliases.get(&path.segments[0].name).cloned()
                {
                    let sym_name = &path.segments[1].name;
                    if let Some(export) = self.registry.and_then(|r| r.get(&mod_path)) {
                        self.record_definition(
                            path.segments[0].span,
                            Some(&mod_path),
                            ByteSpan::default(),
                        );
                        if let Some((is_pub, declaration)) = export.structs.get(sym_name) {
                            if !*is_pub {
                                self.emit_error(
                                    ErrorCode::E4011,
                                    format!(
                                        "Struct '{sym_name}' from module '{mod_path}' is private; mark it 'pub struct' to access it here."
                                    ),
                                    path.segments[1].span,
                                    "private struct cannot be accessed outside its module",
                                );
                            } else {
                                self.record_definition(
                                    path.segments[1].span,
                                    Some(&mod_path),
                                    declaration.span,
                                );
                            }
                            return Ty::Named {
                                name: format!("{mod_path}.{sym_name}"),
                                args,
                            };
                        }
                        if let Some((is_pub, declaration)) = export.enums.get(sym_name) {
                            if !*is_pub {
                                self.emit_error(
                                    ErrorCode::E4011,
                                    format!(
                                        "Enum '{sym_name}' from module '{mod_path}' is private; mark it 'pub enum' to access it here."
                                    ),
                                    path.segments[1].span,
                                    "private enum cannot be accessed outside its module",
                                );
                            } else {
                                self.record_definition(
                                    path.segments[1].span,
                                    Some(&mod_path),
                                    declaration.span,
                                );
                            }
                            return Ty::Named {
                                name: format!("{mod_path}.{sym_name}"),
                                args,
                            };
                        }
                        self.emit_error(
                            ErrorCode::E4002,
                            format!("Undefined type '{sym_name}' in module '{mod_path}'."),
                            path.segments[1].span,
                            format!("module '{mod_path}' has no type '{sym_name}'"),
                        );
                        return Ty::Error;
                    }
                    return Ty::Named {
                        name: format!("{mod_path}.{sym_name}"),
                        args,
                    };
                }

                let full_name = path
                    .segments
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                if let Some(ffi_ty) = self.resolve_ffi_type(&full_name, &args, ty.span) {
                    return ffi_ty;
                }
                if args.is_empty()
                    && let Some(prim) = Ty::from_primitive_name(&full_name)
                {
                    return prim;
                }
                if full_name == "Option" && args.len() == 1 {
                    return Ty::Optional(Box::new(args.into_iter().next().unwrap()));
                }
                if full_name == "Result" && args.len() == 2 {
                    let mut it = args.into_iter();
                    let ok = it.next().unwrap();
                    let err = it.next().unwrap();
                    return Ty::Result {
                        ok: Box::new(ok),
                        err: Box::new(err),
                    };
                }
                if (full_name == "std.arena.Pool"
                    || (full_name == "Pool" && !self.struct_map.contains_key("Pool")))
                    && args.len() == 1
                {
                    return Ty::Named {
                        name: "std.arena.Pool".to_string(),
                        args,
                    };
                }
                if (full_name == "std.arena.Id"
                    || (full_name == "Id" && !self.struct_map.contains_key("Id")))
                    && args.len() == 1
                {
                    return Ty::Named {
                        name: "std.arena.Id".to_string(),
                        args,
                    };
                }
                // Week 50 `std.time` scalars: `Duration` / `time.Duration` / `std.time.Duration`.
                for (short, full) in [
                    ("Duration", std_sys::DURATION),
                    ("Instant", std_sys::INSTANT),
                ] {
                    if args.is_empty()
                        && (full_name == full
                            || (full_name == short && !self.struct_map.contains_key(short)))
                    {
                        return Ty::Named {
                            name: full.to_string(),
                            args,
                        };
                    }
                }
                if let [ident] = path.segments.as_slice() {
                    self.record_named_type(ident);
                }
                Ty::Named {
                    name: full_name,
                    args,
                }
            }
            ast::TypeKind::List(elem) => Ty::List(Box::new(self.resolve_type(elem))),
            ast::TypeKind::Map { key, value } => Ty::Map {
                key: Box::new(self.resolve_type(key)),
                value: Box::new(self.resolve_type(value)),
            },
            ast::TypeKind::Tuple(elems) => {
                if elems.is_empty() {
                    Ty::Unit
                } else {
                    Ty::Tuple(elems.iter().map(|e| self.resolve_type(e)).collect())
                }
            }
            ast::TypeKind::Optional(inner) => Ty::Optional(Box::new(self.resolve_type(inner))),
            ast::TypeKind::Fn {
                params,
                return_type,
            } => Ty::Fn {
                params: params.iter().map(|p| self.resolve_type(p)).collect(),
                ret: Box::new(
                    return_type
                        .as_deref()
                        .map_or(Ty::Unit, |r| self.resolve_type(r)),
                ),
            },
            ast::TypeKind::Error => Ty::Error,
        }
    }

    fn lookup_struct_info(
        &self,
        canonical_type_name: &str,
    ) -> Option<(Vec<String>, Vec<StructFieldMeta>)> {
        let builtin = match canonical_type_name {
            std_json::ERROR => Some(std_json::error_struct()),
            std_sys::IO_ERROR => Some(std_sys::io_error_struct()),
            _ => None,
        };
        if let Some(builtin) = builtin {
            let fields = builtin
                .fields
                .into_iter()
                .map(|field| StructFieldMeta {
                    name: field.name,
                    ty: field.ty,
                    has_default: false,
                    span: field.span,
                })
                .collect();
            return Some((Vec::new(), fields));
        }
        if let Some(&sid) = self.struct_map.get(canonical_type_name) {
            let smeta = &self.structs[sid.0];
            return Some((smeta.generic_params.clone(), smeta.fields.clone()));
        }
        if let Some(reg) = self.registry
            && let Some((mod_path, sym_name)) = canonical_type_name.rsplit_once('.')
            && let Some(export) = reg.get(mod_path)
            && let Some((_, hs)) = export.structs.get(sym_name)
        {
            let fields = hs
                .fields
                .iter()
                .map(|f| StructFieldMeta {
                    name: f.name.clone(),
                    ty: f.ty.clone(),
                    has_default: f.default.is_some(),
                    span: f.span,
                })
                .collect();
            return Some((hs.generic_params.clone(), fields));
        }
        None
    }

    fn emit_duplicate(&mut self, name: &str, span: ByteSpan, prev_span: ByteSpan) {
        self.diagnostics.push(
            Diagnostic::builder(
                ErrorCode::E4004,
                format!("Duplicate definition of symbol '{name}'."),
            )
            .with_span(self.source.diagnostic_span(
                span,
                SpanRole::Primary,
                Some(format!("'{name}' is redefined here")),
                true,
            ))
            .with_span(self.source.diagnostic_span(
                prev_span,
                SpanRole::Secondary,
                Some(format!("previous definition of '{name}' is here")),
                false,
            ))
            .build(),
        );
    }

    fn emit_error(
        &mut self,
        code: ErrorCode,
        message: impl Into<String>,
        span: ByteSpan,
        label: impl Into<String>,
    ) {
        self.diagnostics.push(
            Diagnostic::builder(code, message)
                .with_span(self.source.diagnostic_span(
                    span,
                    SpanRole::Primary,
                    Some(label.into()),
                    true,
                ))
                .build(),
        );
    }
}

struct BodyChecker<'a, 'b> {
    lowerer: &'b mut Lowerer<'a>,
    return_type: Ty,
    in_ensures: bool,
    active_generic_bounds: Vec<(String, String)>,
    locals: Vec<LocalInfo>,
    scopes: Vec<HashMap<String, LocalId>>,
    local_consts: Vec<HashMap<String, ConstSymbol>>,
    /// Nesting depth of `async fn` bodies and `async { }` blocks; `await` needs it above 0.
    async_depth: usize,
    active_defaults: Vec<ByteSpan>,
}

impl<'a, 'b> BodyChecker<'a, 'b> {
    fn new(lowerer: &'b mut Lowerer<'a>, return_type: Ty, in_ensures: bool) -> Self {
        Self {
            lowerer,
            return_type,
            in_ensures,
            active_generic_bounds: Vec::new(),
            locals: Vec::new(),
            scopes: Vec::new(),
            local_consts: Vec::new(),
            async_depth: 0,
            active_defaults: Vec::new(),
        }
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
        self.local_consts.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
        self.local_consts.pop();
    }

    fn lookup_local_const(&self, name: &str) -> Option<&ConstSymbol> {
        for scope in self.local_consts.iter().rev() {
            if let Some(c) = scope.get(name) {
                return Some(c);
            }
        }
        None
    }

    fn validate_const_expr(&mut self, expr: &HirExpr) {
        match &expr.kind {
            HirExprKind::IntLit(_)
            | HirExprKind::FloatLit(_)
            | HirExprKind::StringLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::NoneLit
            | HirExprKind::ConstRef { .. }
            | HirExprKind::Error => {}
            HirExprKind::Unary { op, operand } => {
                if matches!(op, ast::UnaryOp::Await) {
                    self.lowerer.emit_error(
                        ErrorCode::E4007,
                        "'await' cannot be used inside a compile-time 'const' initializer.",
                        expr.span,
                        "non-constant expression",
                    );
                } else {
                    self.validate_const_expr(operand);
                }
            }
            HirExprKind::Binary { left, right, .. } => {
                self.validate_const_expr(left);
                self.validate_const_expr(right);
            }
            HirExprKind::Call {
                callee: HirCallee::BuiltinCast(_),
                args,
            } => {
                for a in args {
                    self.validate_const_expr(a);
                }
            }
            _ => {
                self.lowerer.emit_error(
                    ErrorCode::E4007,
                    "Initializer of 'const' must be a compile-time constant expression.",
                    expr.span,
                    "not a compile-time constant expression",
                );
            }
        }
    }

    fn add_local(
        &mut self,
        name: String,
        is_mut: bool,
        ty: Ty,
        decl_span: ByteSpan,
        origin: BindingOrigin,
    ) -> LocalId {
        let id = LocalId(self.locals.len());
        self.locals.push(LocalInfo {
            id,
            name: name.clone(),
            is_mut,
            ty,
            decl_span,
            origin,
        });
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name, id);
        }
        id
    }

    fn lookup_local(&self, name: &str) -> Option<&LocalInfo> {
        for scope in self.scopes.iter().rev() {
            if let Some(&id) = scope.get(name) {
                return Some(&self.locals[id.0]);
            }
        }
        None
    }

    fn expect_assignable(&mut self, expected: &Ty, actual: &Ty, span: ByteSpan, context: &str) {
        if expected.is_assignable_from(actual) {
            return;
        }
        if self.ffi_mismatch_deferred(expected, actual, context) {
            return;
        }
        let fix = classify_type_mismatch_fix(expected, actual, &self.return_type);
        let diag = build_type_mismatch(
            self.lowerer.source,
            context,
            &expected.to_string(),
            &actual.to_string(),
            span,
            fix,
        );
        self.lowerer.diagnostics.push(diag);
    }

    fn check_block(&mut self, block: &ast::Block, expect_ty: Option<&Ty>) -> HirBlock {
        self.push_scope();
        let mut stmts = Vec::with_capacity(block.stmts.len());
        for stmt in &block.stmts {
            if let ast::Stmt::Let(l) = stmt
                && let Some(pattern) = &l.pattern
            {
                self.check_let_pattern(l, pattern, &mut stmts);
                continue;
            }
            stmts.push(self.check_stmt(stmt));
        }
        let tail_expr = block
            .tail_expr
            .as_deref()
            .map(|e| Box::new(self.check_expr(e, expect_ty)));
        self.pop_scope();

        let ty = tail_expr.as_ref().map_or(Ty::Unit, |e| e.ty.clone());
        HirBlock {
            stmts,
            tail_expr,
            ty,
            span: block.span,
        }
    }

    /// `let (a, (b, _)) = value`: binds the value to a hidden local, then each name of the
    /// pattern to the tuple element it names (`let a = tmp.0`, `let b = tmp.1.0`), so later
    /// passes see only ordinary `let`s. Only irrefutable patterns are accepted: tuples,
    /// bindings and `_`; a pattern that may not match (`Some(x)`, a literal, an enum variant)
    /// raises `E4012` and asks for a `match`. `let mut` makes every binding mutable.
    fn check_let_pattern(
        &mut self,
        l: &ast::LetStmt,
        pattern: &ast::Pattern,
        out: &mut Vec<HirStmt>,
    ) {
        let annotated = l.ty.as_ref().map(|t| self.lowerer.resolve_type(t));
        let value = self.check_expr(&l.value, annotated.as_ref());
        let ty = if let Some(ann) = annotated {
            self.expect_assignable(&ann, &value.ty, value.span, "variable initializer");
            ann
        } else {
            value.ty.clone()
        };
        let tmp = self.add_local(
            format!("__let{}", pattern.span.start),
            false,
            ty.clone(),
            pattern.span,
            BindingOrigin::Let {
                insert_mut_at: pattern.span.start,
            },
        );
        let checked = self.check_pattern(pattern, &ty);
        out.push(HirStmt::Let {
            local_id: tmp,
            value,
            span: l.span,
        });

        let mut refutable = None;
        let mut bindings = Vec::new();
        let source = HirExpr {
            kind: HirExprKind::Local(tmp),
            ty,
            span: pattern.span,
        };
        collect_let_bindings(&checked, source, &mut bindings, &mut refutable);
        if let Some(span) = refutable {
            self.lowerer.emit_error(
                ErrorCode::E4012,
                "This pattern may not match, so 'let' cannot use it; 'let' takes tuple, binding and '_' patterns. Use 'match' to handle the other cases.",
                span,
                "refutable pattern in 'let'",
            );
            return;
        }
        for (local_id, value) in bindings {
            // A destructured name is made mutable by `let mut (…)`, since `mut` is not part
            // of a pattern.
            let info = &mut self.locals[local_id.0];
            info.is_mut = l.is_mut;
            info.origin = BindingOrigin::Let {
                insert_mut_at: pattern.span.start,
            };
            let span = info.decl_span;
            out.push(HirStmt::Let {
                local_id,
                value,
                span,
            });
        }
    }

    fn check_stmt(&mut self, stmt: &ast::Stmt) -> HirStmt {
        match stmt {
            ast::Stmt::Let(l) => {
                let annotated = l.ty.as_ref().map(|t| self.lowerer.resolve_type(t));
                let value = self.check_expr(&l.value, annotated.as_ref());
                let final_ty = if let Some(ann) = annotated {
                    self.expect_assignable(&ann, &value.ty, value.span, "variable initializer");
                    ann
                } else {
                    value.ty.clone()
                };
                let local_id = self.add_local(
                    l.name.name.clone(),
                    l.is_mut,
                    final_ty,
                    l.span,
                    BindingOrigin::Let {
                        insert_mut_at: l.name.span.start,
                    },
                );
                HirStmt::Let {
                    local_id,
                    value,
                    span: l.span,
                }
            }
            ast::Stmt::Const(c) => {
                let expected_ty = self.lowerer.resolve_type(&c.ty);
                let value = self.check_expr(&c.value, Some(&expected_ty));
                self.expect_assignable(&expected_ty, &value.ty, value.span, "constant value");
                self.validate_const_expr(&value);
                if let Some(scope) = self.local_consts.last_mut() {
                    scope.insert(
                        c.name.name.clone(),
                        ConstSymbol {
                            ty: expected_ty.clone(),
                            decl_span: c.name.span,
                        },
                    );
                }
                HirStmt::Const(HirConst {
                    is_pub: c.is_pub,
                    name: c.name.name.clone(),
                    ty: expected_ty,
                    value,
                    span: c.span,
                })
            }
            ast::Stmt::Return(r) => {
                if !self.active_defaults.is_empty() {
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        "'return' is not allowed in a default argument.",
                        r.span,
                        "return from a default argument",
                    );
                }
                let expected = self.return_type.clone();
                let value = match &r.value {
                    Some(expr) => {
                        let checked = self.check_expr(expr, Some(&expected));
                        if expected == Ty::Unit {
                            self.lowerer.emit_error(
                                ErrorCode::E4001,
                                format!(
                                    "Cannot return a value of type '{}' from a function with no return type.",
                                    checked.ty
                                ),
                                checked.span,
                                "unexpected return value",
                            );
                        } else {
                            self.expect_assignable(
                                &expected,
                                &checked.ty,
                                checked.span,
                                "return statement",
                            );
                        }
                        Some(checked)
                    }
                    None => {
                        if expected != Ty::Unit && !expected.is_error() {
                            self.lowerer.emit_error(
                                ErrorCode::E4001,
                                format!(
                                    "Expected return value of type '{expected}', found bare 'return'."
                                ),
                                r.span,
                                format!("expected expression of type '{expected}'"),
                            );
                        }
                        None
                    }
                };
                HirStmt::Return {
                    value,
                    span: r.span,
                }
            }
            ast::Stmt::Assert(a) => {
                let condition = self.check_expr(&a.condition, Some(&Ty::Bool));
                self.expect_assignable(
                    &Ty::Bool,
                    &condition.ty,
                    condition.span,
                    "assert condition",
                );
                let message = a.message.as_ref().map(|m| {
                    let checked = self.check_expr(m, Some(&Ty::Str));
                    self.expect_assignable(&Ty::Str, &checked.ty, checked.span, "assert message");
                    checked
                });
                HirStmt::Assert {
                    condition,
                    message,
                    span: a.span,
                }
            }
            ast::Stmt::While(w) => {
                let condition = self.check_expr(&w.condition, Some(&Ty::Bool));
                self.expect_assignable(&Ty::Bool, &condition.ty, condition.span, "while condition");
                let body = self.check_block(&w.body, None);
                HirStmt::While {
                    condition,
                    body,
                    span: w.span,
                }
            }
            ast::Stmt::For(f) => {
                let iterable = self.check_expr(&f.iterable, None);
                let elem_ty = match &iterable.ty {
                    Ty::List(inner) => inner.as_ref().clone(),
                    Ty::Map { key, value } => {
                        Ty::Tuple(vec![key.as_ref().clone(), value.as_ref().clone()])
                    }
                    Ty::Str => Ty::Str,
                    Ty::Error => Ty::Error,
                    other => {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!(
                                "Cannot iterate over non-iterable type '{other}' in 'for' loop."
                            ),
                            iterable.span,
                            format!("expected list, map, or string, found '{other}'"),
                        );
                        Ty::Error
                    }
                };
                self.push_scope();
                let pattern = self.check_pattern(&f.pattern, &elem_ty);
                let body = self.check_block(&f.body, None);
                self.pop_scope();
                HirStmt::For {
                    pattern,
                    iterable,
                    body,
                    span: f.span,
                }
            }
            ast::Stmt::Defer(d) => {
                let body = self.check_expr(&d.body, None);
                HirStmt::Defer { body, span: d.span }
            }
            ast::Stmt::Assign(a) => {
                let target = self.check_expr(&a.target, None);
                let value = self.check_expr(&a.value, Some(&target.ty));
                match a.op {
                    ast::AssignOp::Assign => {
                        self.expect_assignable(&target.ty, &value.ty, value.span, "assignment");
                        // `let mut r = Ok(1)` then `r = Err("x")`: the binding learns its
                        // error type here, so it is released with the layout it holds.
                        if let HirExprKind::Local(id) = &target.kind
                            && let Some(unified) =
                                unify_branch_types(&self.locals[id.0].ty, &value.ty)
                            && unified != self.locals[id.0].ty
                        {
                            self.locals[id.0].ty = unified;
                        }
                    }
                    ast::AssignOp::AddAssign
                    | ast::AssignOp::SubAssign
                    | ast::AssignOp::MulAssign
                    | ast::AssignOp::DivAssign => {
                        if !target.ty.is_error() && !target.ty.is_numeric() {
                            self.lowerer.emit_error(
                                ErrorCode::E4001,
                                format!(
                                    "Compound arithmetic assignment requires a numeric target, found '{}'.",
                                    target.ty
                                ),
                                target.span,
                                "expected numeric type",
                            );
                        }
                        self.expect_assignable(
                            &target.ty,
                            &value.ty,
                            value.span,
                            "compound assignment",
                        );
                    }
                }
                HirStmt::Assign {
                    target,
                    op: a.op,
                    value,
                    span: a.span,
                }
            }
            ast::Stmt::Expr(e) => HirStmt::Expr(self.check_expr(e, None)),
        }
    }

    /// An integer literal (`raw` may start with `-`) of the expected integer type, or `i64`. A
    /// value outside that type's range is `E4001`.
    fn int_literal(&mut self, raw: String, expect_ty: Option<&Ty>, span: ByteSpan) -> HirExpr {
        let ty = match expect_ty {
            Some(t) if t.is_int() => t.clone(),
            _ => Ty::I64,
        };
        if let Some((lo, hi)) = ty.int_range()
            && !crate::ty::int_literal_value(&raw).is_some_and(|v| (lo..=hi).contains(&v))
        {
            self.lowerer.emit_error(
                ErrorCode::E4001,
                format!("Integer literal '{raw}' does not fit in '{ty}' ({lo}..={hi})."),
                span,
                format!("out of range for '{ty}'"),
            );
        }
        HirExpr {
            kind: HirExprKind::IntLit(raw),
            ty,
            span,
        }
    }

    fn check_expr(&mut self, expr: &ast::Expr, expect_ty: Option<&Ty>) -> HirExpr {
        match &expr.kind {
            ast::ExprKind::IntLit(s) => self.int_literal(s.clone(), expect_ty, expr.span),
            ast::ExprKind::FloatLit(s) => {
                let ty = match expect_ty {
                    Some(t) if t.is_float() => t.clone(),
                    _ => Ty::F64,
                };
                HirExpr {
                    kind: HirExprKind::FloatLit(s.clone()),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::StringLit(s) => HirExpr {
                kind: HirExprKind::StringLit(s.clone()),
                ty: Ty::Str,
                span: expr.span,
            },
            ast::ExprKind::StringInterp(parts) => {
                let mut lowered = Vec::with_capacity(parts.len());
                for part in parts {
                    match part {
                        ast::StringPart::Literal(lit) => {
                            lowered.push(HirStringPart::Literal(lit.clone()));
                        }
                        ast::StringPart::Expr {
                            expr: inner,
                            format_spec,
                            span: pspan,
                        } => {
                            let mut checked = self.check_expr(inner, None);
                            // `{d}` on a `Duration` renders as `d.to_str()` (`1.5s`, `250ms`).
                            if checked.ty == std_sys::duration_ty() {
                                let b = core_methods::B { span: *pspan };
                                checked = b.method(checked, "to_str", Vec::new(), Ty::Str);
                            }
                            // `{x:.2}` becomes `{x.__fmt(".2")}` (Week 49 formatting).
                            let checked = match format_spec {
                                Some(spec) => self.lower_format_spec(checked, spec, *pspan),
                                None => checked,
                            };
                            lowered.push(HirStringPart::Expr {
                                expr: Box::new(checked),
                                format_spec: None,
                                span: *pspan,
                            });
                        }
                    }
                }
                HirExpr {
                    kind: HirExprKind::StringInterp(lowered),
                    ty: Ty::Str,
                    span: expr.span,
                }
            }
            ast::ExprKind::BoolLit(b) => HirExpr {
                kind: HirExprKind::BoolLit(*b),
                ty: Ty::Bool,
                span: expr.span,
            },
            ast::ExprKind::NoneLit => {
                let ty = match expect_ty {
                    Some(Ty::Optional(inner)) => Ty::Optional(inner.clone()),
                    _ => Ty::Optional(Box::new(Ty::Error)),
                };
                HirExpr {
                    kind: HirExprKind::NoneLit,
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::Ident(id) => self.check_ident(id),
            ast::ExprKind::ListLit(elems) => {
                // A wildcard element hint (`[_]` while a generic `T` is still unbound) is no
                // expectation: the literal's own elements decide its type.
                let elem_expect = match expect_ty {
                    Some(Ty::List(inner)) if !inner.is_error() => Some(inner.as_ref()),
                    _ => None,
                };
                let mut lowered = Vec::with_capacity(elems.len());
                let mut inferred_elem: Option<Ty> = elem_expect.cloned();
                for e in elems {
                    let mut checked = self.check_expr(e, inferred_elem.as_ref());
                    if let Some(expected_elem) = &inferred_elem {
                        self.expect_assignable(
                            expected_elem,
                            &checked.ty,
                            checked.span,
                            "list element",
                        );
                        if let Ty::Optional(inner) = expected_elem
                            && **inner == checked.ty
                        {
                            checked = HirExpr {
                                kind: HirExprKind::Call {
                                    callee: HirCallee::BuiltinSome,
                                    args: vec![checked],
                                },
                                ty: expected_elem.clone(),
                                span: e.span,
                            };
                        }
                    } else if !checked.ty.is_error() {
                        inferred_elem = Some(checked.ty.clone());
                    }
                    lowered.push(checked);
                }
                let ty = Ty::List(Box::new(inferred_elem.unwrap_or(Ty::Error)));
                HirExpr {
                    kind: HirExprKind::ListLit(lowered),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::MapLit(entries) => {
                let (key_expect, val_expect) = match expect_ty {
                    Some(Ty::Map { key, value }) => (
                        Some(key.as_ref()).filter(|k| !k.is_error()),
                        Some(value.as_ref()).filter(|v| !v.is_error()),
                    ),
                    _ => (None, None),
                };
                let mut lowered = Vec::with_capacity(entries.len());
                let mut inferred_key: Option<Ty> = key_expect.cloned();
                let mut inferred_val: Option<Ty> = val_expect.cloned();
                for entry in entries {
                    let k = self.check_expr(&entry.key, inferred_key.as_ref());
                    if let Some(exp_k) = &inferred_key {
                        self.expect_assignable(exp_k, &k.ty, k.span, "map key");
                    } else if !k.ty.is_error() {
                        inferred_key = Some(k.ty.clone());
                    }
                    let v = self.check_expr(&entry.value, inferred_val.as_ref());
                    if let Some(exp_v) = &inferred_val {
                        self.expect_assignable(exp_v, &v.ty, v.span, "map value");
                    } else if !v.ty.is_error() {
                        inferred_val = Some(v.ty.clone());
                    }
                    lowered.push(HirMapEntry {
                        key: k,
                        value: v,
                        span: entry.span,
                    });
                }
                let ty = Ty::Map {
                    key: Box::new(inferred_key.unwrap_or(Ty::Error)),
                    value: Box::new(inferred_val.unwrap_or(Ty::Error)),
                };
                HirExpr {
                    kind: HirExprKind::MapLit(lowered),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::TupleLit(elems) => {
                let mut lowered = Vec::with_capacity(elems.len());
                let mut tys = Vec::with_capacity(elems.len());
                for (i, e) in elems.iter().enumerate() {
                    let elem_expect = match expect_ty {
                        Some(Ty::Tuple(ts)) => ts.get(i),
                        _ => None,
                    };
                    let checked = self.check_expr(e, elem_expect);
                    tys.push(checked.ty.clone());
                    lowered.push(checked);
                }
                let ty = if tys.is_empty() {
                    Ty::Unit
                } else {
                    Ty::Tuple(tys)
                };
                HirExpr {
                    kind: HirExprKind::TupleLit(lowered),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::StructLit {
                path,
                generic_args,
                fields,
            } => self.check_struct_lit(path, generic_args, fields, expect_ty, expr.span),
            ast::ExprKind::Lambda { params, body } => {
                self.check_lambda(params, body, expect_ty, expr.span)
            }
            ast::ExprKind::Match { scrutinee, arms } => {
                self.check_match(scrutinee, arms, expect_ty, expr.span)
            }
            ast::ExprKind::Unary { op, operand } => match op {
                ast::UnaryOp::Not => {
                    let inner = self.check_expr(operand, Some(&Ty::Bool));
                    self.expect_assignable(&Ty::Bool, &inner.ty, inner.span, "'not' operand");
                    HirExpr {
                        kind: HirExprKind::Unary {
                            op: *op,
                            operand: Box::new(inner),
                        },
                        ty: Ty::Bool,
                        span: expr.span,
                    }
                }
                // `-9223372036854775808` is one literal: its magnitude alone does not fit `i64`.
                ast::UnaryOp::Neg if matches!(&operand.kind, ast::ExprKind::IntLit(s) if !s.starts_with('-')) =>
                {
                    let ast::ExprKind::IntLit(s) = &operand.kind else {
                        unreachable!("guarded by the match arm");
                    };
                    self.int_literal(format!("-{s}"), expect_ty, expr.span)
                }
                ast::UnaryOp::Neg => {
                    let inner = self.check_expr(operand, expect_ty);
                    if !inner.ty.is_error() && !inner.ty.is_numeric() {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!(
                                "Unary negation '-' requires a numeric operand, found '{}'.",
                                inner.ty
                            ),
                            inner.span,
                            "expected numeric operand",
                        );
                    }
                    let ty = inner.ty.clone();
                    HirExpr {
                        kind: HirExprKind::Unary {
                            op: *op,
                            operand: Box::new(inner),
                        },
                        ty,
                        span: expr.span,
                    }
                }
                ast::UnaryOp::Await => {
                    if self.async_depth == 0 {
                        self.lowerer.emit_error(
                            ErrorCode::E4018,
                            "'await' is only allowed inside an 'async fn' or an 'async { }' block.",
                            expr.span,
                            "await outside async code",
                        );
                    }
                    // `await expr?` applies `await` first (unwrapping `TaskHandle<Result<T, E>>` ->
                    // `Result<T, E>`) and then propagates `?` on the awaited result!
                    if let ast::ExprKind::Try(inner_try) = &operand.kind {
                        let inner = self.check_expr(inner_try, None);
                        let awaited_ty = match &inner.ty {
                            Ty::Named { name, args } if name == "TaskHandle" && args.len() == 1 => {
                                args[0].clone()
                            }
                            other => other.clone(),
                        };
                        let awaited = HirExpr {
                            kind: HirExprKind::Unary {
                                op: *op,
                                operand: Box::new(inner),
                            },
                            ty: awaited_ty,
                            span: expr.span,
                        };
                        return self.check_try_checked(awaited, expr.span);
                    }
                    let inner = self.check_expr(operand, expect_ty);
                    let ty = match &inner.ty {
                        Ty::Named { name, args } if name == "TaskHandle" && args.len() == 1 => {
                            args[0].clone()
                        }
                        other => other.clone(),
                    };
                    HirExpr {
                        kind: HirExprKind::Unary {
                            op: *op,
                            operand: Box::new(inner),
                        },
                        ty,
                        span: expr.span,
                    }
                }
            },
            ast::ExprKind::Binary { op, left, right } => {
                self.check_binary(*op, left, right, expect_ty, expr.span)
            }
            ast::ExprKind::Call {
                callee,
                generic_args,
                args,
            } => self.check_call(callee, generic_args, args, expect_ty, expr.span),
            ast::ExprKind::Field { base, field } => {
                self.check_field_access(base, field, expect_ty, expr.span)
            }
            ast::ExprKind::Index { base, index } => {
                let checked_base = self.check_expr(base, None);
                let (index_expect, elem_ty) = match &checked_base.ty {
                    Ty::List(inner) => (Some(Ty::I64), inner.as_ref().clone()),
                    Ty::Map { key, value } => (Some(key.as_ref().clone()), value.as_ref().clone()),
                    _ => (Some(Ty::I64), Ty::Error),
                };
                let checked_index = self.check_expr(index, index_expect.as_ref());
                if let Some(exp_idx) = &index_expect {
                    self.expect_assignable(exp_idx, &checked_index.ty, checked_index.span, "index");
                }
                HirExpr {
                    kind: HirExprKind::Index {
                        base: Box::new(checked_base),
                        index: Box::new(checked_index),
                    },
                    ty: elem_ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::Try(inner) => {
                // RFC-0004 §3: `let m: f32 = np.mean(a)?` picks the Python result conversion.
                let hint = expect_ty
                    .filter(|_| self.is_contextual_py_expr(inner))
                    .map(|t| Ty::Result {
                        ok: Box::new(t.clone()),
                        err: Box::new(py::py_error_ty()),
                    });
                let checked = self.check_expr(inner, hint.as_ref());
                self.check_try_checked(checked, expr.span)
            }
            ast::ExprKind::Old { inner, raw_text } => {
                let checked = self.check_expr(inner, expect_ty);
                let ty = checked.ty.clone();
                HirExpr {
                    kind: HirExprKind::Old {
                        inner: Box::new(checked),
                        raw_text: raw_text.clone(),
                    },
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let cond = self.check_expr(condition, Some(&Ty::Bool));
                self.expect_assignable(&Ty::Bool, &cond.ty, cond.span, "'if' condition");
                let then_hir = self.check_block(then_branch, expect_ty);
                let else_hir = else_branch.as_ref().map(|eb| match eb {
                    ast::ElseBranch::Block(b) => {
                        let blk = self.check_block(b, Some(&then_hir.ty));
                        let ty = blk.ty.clone();
                        let span = blk.span;
                        Box::new(HirExpr {
                            kind: HirExprKind::Block(blk),
                            ty,
                            span,
                        })
                    }
                    ast::ElseBranch::If(e) => Box::new(self.check_expr(e, Some(&then_hir.ty))),
                });

                let ty = if let Some(el) = &else_hir {
                    if then_hir.ty == Ty::Unit || el.ty == Ty::Unit {
                        Ty::Unit
                    } else if let Some(unified) = unify_branch_types(&then_hir.ty, &el.ty) {
                        unified
                    } else {
                        // The block's type comes from its tail expression. A cast patch
                        // must edit that expression and keep the branch body intact.
                        let span = match &el.kind {
                            HirExprKind::Block(block) => {
                                block.tail_expr.as_ref().map_or(el.span, |tail| tail.span)
                            }
                            _ => el.span,
                        };
                        self.expect_assignable(&then_hir.ty, &el.ty, span, "'if'/'else' branch");
                        then_hir.ty.clone()
                    }
                } else {
                    Ty::Unit
                };
                let mut then_hir = then_hir;
                let mut else_hir = else_hir;
                if else_hir.is_some() {
                    refine_block_ty(&mut then_hir, &ty);
                }
                if let Some(el) = else_hir.as_deref_mut() {
                    refine_branch_ty(el, &ty);
                }

                HirExpr {
                    kind: HirExprKind::If {
                        condition: Box::new(cond),
                        then_branch: then_hir,
                        else_branch: else_hir,
                    },
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::Block(b) => {
                if b.stmts.is_empty()
                    && b.tail_expr.is_none()
                    && let Some(map_ty @ Ty::Map { .. }) = expect_ty
                {
                    return HirExpr {
                        kind: HirExprKind::MapLit(Vec::new()),
                        ty: map_ty.clone(),
                        span: expr.span,
                    };
                }
                let blk = self.check_block(b, expect_ty);
                let ty = blk.ty.clone();
                HirExpr {
                    kind: HirExprKind::Block(blk),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::AsyncBlock(b) => {
                self.async_depth += 1;
                let blk = self.check_block(b, expect_ty);
                self.async_depth -= 1;
                let ty = if blk.tail_expr.is_some() {
                    blk.ty.clone()
                } else if let Some(ret_ty) = blk.stmts.iter().rev().find_map(|s| match s {
                    HirStmt::Return { value: Some(v), .. } => Some(v.ty.clone()),
                    _ => None,
                }) {
                    ret_ty
                } else {
                    blk.ty.clone()
                };
                HirExpr {
                    kind: HirExprKind::AsyncBlock(blk),
                    ty,
                    span: expr.span,
                }
            }
            // RFC-0004 `ffi { ... }`: typed like an ordinary block; foreign calls inside carry
            // `c:` / `py:` module paths that the MIR pinning and FFI safety passes key on.
            ast::ExprKind::FfiBlock(b) => {
                let blk = self.check_block(b, expect_ty);
                let ty = blk.ty.clone();
                HirExpr {
                    kind: HirExprKind::Block(blk),
                    ty,
                    span: expr.span,
                }
            }
            ast::ExprKind::Return(value) => {
                self.check_return_expr(value.as_deref(), expr.span, expect_ty)
            }
            ast::ExprKind::Error => HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span: expr.span,
            },
        }
    }

    fn check_ident(&mut self, id: &ast::Ident) -> HirExpr {
        if let Some(local) = self.lookup_local(&id.name).cloned() {
            self.lowerer
                .record_definition(id.span, None, local.decl_span);
            return HirExpr {
                kind: HirExprKind::Local(local.id),
                ty: local.ty,
                span: id.span,
            };
        }
        if let Some(c) = self.lookup_local_const(&id.name).cloned() {
            self.lowerer.record_definition(id.span, None, c.decl_span);
            return HirExpr {
                kind: HirExprKind::ConstRef {
                    name: id.name.clone(),
                    decl_span: c.decl_span,
                },
                ty: c.ty,
                span: id.span,
            };
        }
        if self.in_ensures && id.name == "result" {
            return HirExpr {
                kind: HirExprKind::ResultRef,
                ty: self.return_type.clone(),
                span: id.span,
            };
        }
        if let Some(c) = self.lowerer.const_map.get(&id.name).cloned() {
            self.lowerer.record_definition(id.span, None, c.decl_span);
            return HirExpr {
                kind: HirExprKind::ConstRef {
                    name: id.name.clone(),
                    decl_span: c.decl_span,
                },
                ty: c.ty,
                span: id.span,
            };
        }
        if let Some(&fn_id) = self.lowerer.fn_map.get(&id.name) {
            let sig = &self.lowerer.fn_sigs[fn_id.0];
            let fn_ty = Ty::Fn {
                params: sig.params.iter().map(|p| p.ty.clone()).collect(),
                ret: Box::new(sig.return_type.clone()),
            };
            let decl_span = sig.span;
            self.lowerer.record_definition(id.span, None, decl_span);
            return HirExpr {
                kind: HirExprKind::FnRef(fn_id),
                ty: fn_ty,
                span: id.span,
            };
        }
        // The `use` of an unresolved module was reported already.
        if !self.lowerer.unresolved_imports.contains(&id.name) {
            self.lowerer.emit_error(
                ErrorCode::E4002,
                format!("Undefined symbol '{}'.", id.name),
                id.span,
                format!("'{}' is not defined in this scope", id.name),
            );
        }
        HirExpr {
            kind: HirExprKind::Error,
            ty: Ty::Error,
            span: id.span,
        }
    }

    fn check_field_access(
        &mut self,
        base: &ast::Expr,
        field: &ast::Ident,
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> HirExpr {
        // Case A: Imported module enum variant access (`alias.Enum.Variant`)
        if let ast::ExprKind::Field {
            base: mod_expr,
            field: enum_ident,
        } = &base.kind
            && let ast::ExprKind::Ident(mod_alias) = &mod_expr.kind
            && self.lookup_local(&mod_alias.name).is_none()
            && let Some((mod_path, _)) = self.lowerer.import_aliases.get(&mod_alias.name).cloned()
            && let Some(export) = self.lowerer.registry.and_then(|r| r.get(&mod_path))
        {
            self.lowerer
                .record_definition(mod_alias.span, Some(&mod_path), ByteSpan::default());
            if let Some((is_pub, he)) = export.enums.get(&enum_ident.name).cloned() {
                if !is_pub {
                    self.lowerer.emit_error(
                        ErrorCode::E4011,
                        format!(
                            "Enum '{}' from module '{}' is private; mark it 'pub enum' to access it here.",
                            enum_ident.name, mod_path
                        ),
                        enum_ident.span,
                        "private enum cannot be accessed outside its module",
                    );
                } else {
                    self.lowerer
                        .record_definition(enum_ident.span, Some(&mod_path), he.span);
                }
                let Some(variant) = he.variants.iter().find(|v| v.name == field.name) else {
                    self.lowerer.emit_error(
                        ErrorCode::E4008,
                        format!(
                            "Unknown variant '{}' on enum '{}.{}'.",
                            field.name, mod_path, he.name
                        ),
                        field.span,
                        format!("no variant '{}' on enum '{}'", field.name, he.name),
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                };
                if is_pub {
                    self.lowerer
                        .record_definition(field.span, Some(&mod_path), variant.span);
                }
                let enum_name = format!("{mod_path}.{}", he.name);
                let ty = match &variant.kind {
                    HirEnumVariantKind::Unit => self.enum_instance(&enum_name, expect_ty, false).0,
                    HirEnumVariantKind::Tuple(params) => {
                        let (enum_ty, subst) = self.enum_instance(&enum_name, None, true);
                        Ty::Fn {
                            params: params.iter().map(|p| p.substitute(&subst)).collect(),
                            ret: Box::new(enum_ty),
                        }
                    }
                    HirEnumVariantKind::Struct(_) => {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!(
                                "Struct variant '{}.{}.{}' must be constructed with '{{ ... }}'.",
                                mod_path, he.name, variant.name
                            ),
                            span,
                            "expected struct literal fields '{ ... }'",
                        );
                        self.enum_instance(&enum_name, expect_ty, false).0
                    }
                };
                return HirExpr {
                    kind: HirExprKind::EnumVariant {
                        enum_id: he.id,
                        variant: variant.name.clone(),
                    },
                    ty,
                    span,
                };
            }
        }

        // Case B: Imported module member access (`alias.const_name` / `alias.fn_name`)
        if let ast::ExprKind::Ident(base_id) = &base.kind
            && self.lookup_local(&base_id.name).is_none()
            && let Some((mod_path, _)) = self.lowerer.import_aliases.get(&base_id.name).cloned()
        {
            if let Some(e) = self.try_check_foreign_member(&mod_path, field, span) {
                return e;
            }
            if let Some(e) = self.try_check_py_member(&mod_path, field, expect_ty, span) {
                return e;
            }
            if let Some(export) = self.lowerer.registry.and_then(|r| r.get(&mod_path)) {
                self.lowerer
                    .record_definition(base_id.span, Some(&mod_path), ByteSpan::default());
                if let Some((is_pub, ty, decl_span)) = export.consts.get(&field.name).cloned() {
                    if !is_pub {
                        self.lowerer.emit_error(
                            ErrorCode::E4011,
                            format!(
                                "Constant '{}' from module '{}' is private; mark it 'pub const' to access it here.",
                                field.name, mod_path
                            ),
                            field.span,
                            "private constant cannot be accessed outside its module",
                        );
                    } else {
                        self.lowerer
                            .record_definition(field.span, Some(&mod_path), decl_span);
                    }
                    return HirExpr {
                        kind: HirExprKind::ConstRef {
                            name: format!("{mod_path}.{}", field.name),
                            decl_span,
                        },
                        ty,
                        span,
                    };
                }
                if let Some((is_pub, sig)) = export.functions.get(&field.name).cloned() {
                    if !is_pub {
                        self.lowerer.emit_error(
                            ErrorCode::E4011,
                            format!(
                                "Function '{}' from module '{}' is private; mark it 'pub fn' to access it here.",
                                field.name, mod_path
                            ),
                            field.span,
                            "private function cannot be accessed outside its module",
                        );
                    } else {
                        self.lowerer
                            .record_definition(field.span, Some(&mod_path), sig.span);
                    }
                    let fn_ty = Ty::Fn {
                        params: sig.params.iter().map(|p| p.ty.clone()).collect(),
                        ret: Box::new(sig.return_type),
                    };
                    return HirExpr {
                        kind: HirExprKind::ConstRef {
                            name: format!("{mod_path}.{}", field.name),
                            decl_span: sig.span,
                        },
                        ty: fn_ty,
                        span,
                    };
                }
                self.lowerer.emit_error(
                    ErrorCode::E4002,
                    format!("Undefined symbol '{}' in module '{mod_path}'.", field.name),
                    field.span,
                    format!("module '{mod_path}' has no symbol '{}'", field.name),
                );
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
            // Single-file external module reference (e.g. `std.fs`)
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
        }

        // Case C: Local enum variant access (`Unit.Kelvin`, `ConfigError.NotFound(path)`)
        if let ast::ExprKind::Ident(base_id) = &base.kind
            && self.lookup_local(&base_id.name).is_none()
            && let Some(&enum_id) = self.lowerer.enum_map.get(&base_id.name)
        {
            let emeta = self.lowerer.enums[enum_id.0].clone();
            self.lowerer
                .record_definition(base_id.span, None, emeta.span);
            let Some(variant) = emeta.variants.iter().find(|v| v.name == field.name) else {
                self.lowerer.emit_error(
                    ErrorCode::E4008,
                    format!("Unknown variant '{}' on enum '{}'.", field.name, emeta.name),
                    field.span,
                    format!("no variant '{}' on enum '{}'", field.name, emeta.name),
                );
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            };
            self.lowerer
                .record_definition(field.span, None, variant.span);
            let (enum_ty, _) = self.enum_instance(&emeta.name, expect_ty, false);
            let ty = match &variant.kind {
                EnumVariantMetaKind::Unit => enum_ty,
                EnumVariantMetaKind::Tuple(params) => {
                    let (open_ty, subst) = self.enum_instance(&emeta.name, None, true);
                    Ty::Fn {
                        params: params.iter().map(|p| p.substitute(&subst)).collect(),
                        ret: Box::new(open_ty),
                    }
                }
                EnumVariantMetaKind::Struct(_) => {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Struct variant '{}.{}' must be constructed with '{{ ... }}'.",
                            emeta.name, variant.name
                        ),
                        span,
                        "expected struct literal fields '{ ... }'",
                    );
                    enum_ty
                }
            };
            return HirExpr {
                kind: HirExprKind::EnumVariant {
                    enum_id,
                    variant: variant.name.clone(),
                },
                ty,
                span,
            };
        }

        let checked_base = self.check_expr(base, None);
        let checked_base = match self.ffi_struct_field(checked_base, field, span) {
            Ok(projected) => return projected,
            Err(base) => *base,
        };
        let field_ty = match &checked_base.ty {
            Ty::Named { name, args } => {
                if let Some((generic_params, sfields)) = self.lowerer.lookup_struct_info(name) {
                    if let Some(fmeta) = sfields.iter().find(|f| f.name == field.name) {
                        let module = name.rsplit_once('.').map(|(module, _)| module);
                        self.lowerer
                            .record_definition(field.span, module, fmeta.span);
                        let subst: HashMap<String, Ty> = generic_params
                            .into_iter()
                            .zip(args.iter().cloned())
                            .collect();
                        fmeta.ty.substitute(&subst)
                    } else {
                        self.lowerer.emit_error(
                            ErrorCode::E4008,
                            format!("Unknown field '{}' on struct '{name}'.", field.name),
                            field.span,
                            format!("no field '{}' on struct '{name}'", field.name),
                        );
                        Ty::Error
                    }
                } else if name == "std.arena.Id" {
                    match field.name.as_str() {
                        "index" | "generation" => Ty::U32,
                        _ => {
                            self.lowerer.emit_error(
                                ErrorCode::E4008,
                                format!("Unknown field '{}' on 'std.arena.Id'.", field.name),
                                field.span,
                                "'std.arena.Id' has fields 'index' and 'generation'",
                            );
                            Ty::Error
                        }
                    }
                } else if name == "std.arena.Pool" {
                    if field.name == "len" {
                        // `p.len` reads like `xs.len`; code generation implements it as `p.len()`.
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::Method {
                                    receiver: Box::new(checked_base),
                                    method: "len".into(),
                                    is_mut_self: false,
                                    param_muts: Vec::new(),
                                },
                                args: Vec::new(),
                            },
                            ty: Ty::I64,
                            span,
                        };
                    }
                    self.lowerer.emit_error(
                        ErrorCode::E4008,
                        format!("Unknown field '{}' on struct '{name}'.", field.name),
                        field.span,
                        "'std.arena.Pool' has the 'len' property",
                    );
                    Ty::Error
                } else {
                    Ty::Error
                }
            }
            Ty::List(_) | Ty::Map { .. } | Ty::Str if field.name == "len" => Ty::I64,
            Ty::List(_) | Ty::Map { .. } | Ty::Str => {
                self.lowerer.emit_error(
                    ErrorCode::E4008,
                    format!(
                        "Unknown field '{}' on type '{}'.",
                        field.name, checked_base.ty
                    ),
                    field.span,
                    "the only field-style property on this type is 'len'",
                );
                Ty::Error
            }
            Ty::Tuple(elems) => {
                if let Ok(idx) = field.name.parse::<usize>() {
                    if let Some(elem_ty) = elems.get(idx) {
                        elem_ty.clone()
                    } else {
                        self.lowerer.emit_error(
                            ErrorCode::E4008,
                            format!(
                                "Tuple index '.{idx}' out of bounds for tuple of length {}.",
                                elems.len()
                            ),
                            field.span,
                            format!("tuple only has {} element(s)", elems.len()),
                        );
                        Ty::Error
                    }
                } else {
                    self.lowerer.emit_error(
                        ErrorCode::E4008,
                        format!(
                            "Unknown field '{}' on tuple '{}'.",
                            field.name, checked_base.ty
                        ),
                        field.span,
                        "expected numeric tuple index (e.g. '.0')",
                    );
                    Ty::Error
                }
            }
            Ty::Optional(_) | Ty::Result { .. } => {
                self.lowerer.emit_error(
                    ErrorCode::E4008,
                    format!(
                        "Unknown field '{}' on type '{}'.",
                        field.name, checked_base.ty
                    ),
                    field.span,
                    "use 'match', '?' or '??' to read the payload",
                );
                Ty::Error
            }
            _ => Ty::Error,
        };

        HirExpr {
            kind: HirExprKind::Field {
                base: Box::new(checked_base),
                field: field.name.clone(),
                field_span: field.span,
            },
            ty: field_ty,
            span,
        }
    }

    /// The type arguments a literal of generic type `type_name` starts from: the explicit ones
    /// (`Box<str> { … }`), else those of the expected type (`let b: Box<str> = Box { … }`).
    /// Field values and constructor arguments bind the rest.
    fn seed_generic_args(
        &mut self,
        type_name: &str,
        generic_params: &[String],
        explicit: &[ast::TypeExpr],
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> HashMap<String, Ty> {
        let mut seeded = HashMap::new();
        if !explicit.is_empty() {
            if explicit.len() != generic_params.len() {
                self.lowerer.emit_error(
                    ErrorCode::E4003,
                    format!(
                        "'{type_name}' takes {} type argument(s), found {}.",
                        generic_params.len(),
                        explicit.len()
                    ),
                    span,
                    format!("expected {} type argument(s)", generic_params.len()),
                );
            }
            for (g, arg) in generic_params.iter().zip(explicit) {
                let ty = self.lowerer.resolve_type(arg);
                seeded.insert(g.clone(), ty);
            }
            return seeded;
        }
        let expect_ty = match expect_ty {
            Some(Ty::Optional(inner)) => Some(inner.as_ref()),
            other => other,
        };
        if let Some(Ty::Named { name, args }) = expect_ty
            && name == type_name
            && args.len() == generic_params.len()
        {
            for (g, arg) in generic_params.iter().zip(args) {
                if !arg.is_error() {
                    seeded.insert(g.clone(), arg.clone());
                }
            }
        }
        seeded
    }

    fn check_struct_lit(
        &mut self,
        path: &ast::Path,
        generic_args: &[ast::TypeExpr],
        fields: &[ast::StructLitField],
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> HirExpr {
        // Resolve `StructName`, `alias.StructName`, `EnumName.VariantName`, or `alias.EnumName.VariantName`
        let (struct_id, enum_variant, type_name, generic_params, expected_fields) = match path
            .segments
            .as_slice()
        {
            [single] => {
                if let Some(&sid) = self.lowerer.struct_map.get(&single.name) {
                    let smeta = self.lowerer.structs[sid.0].clone();
                    self.lowerer
                        .record_definition(single.span, None, smeta.span);
                    (
                        Some(sid),
                        None,
                        smeta.name,
                        smeta.generic_params,
                        smeta.fields,
                    )
                } else {
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined struct '{}'.", single.name),
                        single.span,
                        format!("struct '{}' is not defined", single.name),
                    );
                    for f in fields {
                        let _ = self.check_expr(&f.value, None);
                    }
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
            }
            [first_seg, second_seg] => {
                // Check imported `alias.StructName { ... }` first
                if let Some((mod_path, _)) =
                    self.lowerer.import_aliases.get(&first_seg.name).cloned()
                {
                    if let Some(export) = self.lowerer.registry.and_then(|r| r.get(&mod_path)) {
                        self.lowerer.record_definition(
                            first_seg.span,
                            Some(&mod_path),
                            ByteSpan::default(),
                        );
                        if let Some((is_pub, hs)) = export.structs.get(&second_seg.name).cloned() {
                            if !is_pub {
                                self.lowerer.emit_error(
                                        ErrorCode::E4011,
                                        format!(
                                            "Struct '{}' from module '{}' is private; mark it 'pub struct' to construct it here.",
                                            second_seg.name, mod_path
                                        ),
                                        second_seg.span,
                                        "private struct cannot be accessed outside its module",
                                    );
                            } else {
                                self.lowerer.record_definition(
                                    second_seg.span,
                                    Some(&mod_path),
                                    hs.span,
                                );
                            }
                            let fmetas: Vec<StructFieldMeta> = hs
                                .fields
                                .iter()
                                .map(|f| StructFieldMeta {
                                    name: f.name.clone(),
                                    ty: f.ty.clone(),
                                    has_default: f.default.is_some(),
                                    span: f.span,
                                })
                                .collect();
                            (
                                None,
                                None,
                                format!("{mod_path}.{}", hs.name),
                                hs.generic_params,
                                fmetas,
                            )
                        } else {
                            self.lowerer.emit_error(
                                ErrorCode::E4002,
                                format!(
                                    "Undefined struct '{}' in module '{mod_path}'.",
                                    second_seg.name
                                ),
                                second_seg.span,
                                format!("module '{mod_path}' has no struct '{}'", second_seg.name),
                            );
                            return HirExpr {
                                kind: HirExprKind::Error,
                                ty: Ty::Error,
                                span,
                            };
                        }
                    } else {
                        self.lowerer.emit_error(
                            ErrorCode::E4002,
                            format!("Undefined module '{mod_path}'."),
                            first_seg.span,
                            "module not found",
                        );
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
                    }
                } else if let Some(&eid) = self.lowerer.enum_map.get(&first_seg.name) {
                    let emeta = self.lowerer.enums[eid.0].clone();
                    self.lowerer
                        .record_definition(first_seg.span, None, emeta.span);
                    let Some(vmeta) = emeta.variants.iter().find(|v| v.name == second_seg.name)
                    else {
                        self.lowerer.emit_error(
                            ErrorCode::E4008,
                            format!(
                                "Unknown variant '{}' on enum '{}'.",
                                second_seg.name, emeta.name
                            ),
                            second_seg.span,
                            format!("no variant '{}' on enum '{}'", second_seg.name, emeta.name),
                        );
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
                    };
                    self.lowerer
                        .record_definition(second_seg.span, None, vmeta.span);
                    match &vmeta.kind {
                        EnumVariantMetaKind::Struct(sfields) => (
                            None,
                            Some((eid, vmeta.name.clone())),
                            emeta.name,
                            emeta.generic_params.clone(),
                            sfields.clone(),
                        ),
                        _ => {
                            self.lowerer.emit_error(
                                ErrorCode::E4001,
                                format!(
                                    "Enum variant '{}.{}' is not a struct variant.",
                                    emeta.name, vmeta.name
                                ),
                                span,
                                "variant does not take named '{ ... }' fields",
                            );
                            return HirExpr {
                                kind: HirExprKind::Error,
                                ty: Ty::Error,
                                span,
                            };
                        }
                    }
                } else {
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined enum or module '{}'.", first_seg.name),
                        first_seg.span,
                        format!("'{}' is not defined", first_seg.name),
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
            }
            [mod_seg, enum_seg, var_seg] => {
                let Some((mod_path, _)) = self.lowerer.import_aliases.get(&mod_seg.name).cloned()
                else {
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined module alias '{}'.", mod_seg.name),
                        mod_seg.span,
                        "module is not imported",
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                };
                let Some(export) = self.lowerer.registry.and_then(|r| r.get(&mod_path)) else {
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined module '{mod_path}'."),
                        mod_seg.span,
                        "module not found",
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                };
                let Some((is_pub, he)) = export.enums.get(&enum_seg.name).cloned() else {
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined enum '{}' in module '{mod_path}'.", enum_seg.name),
                        enum_seg.span,
                        format!("module '{mod_path}' has no enum '{}'", enum_seg.name),
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                };
                self.lowerer
                    .record_definition(mod_seg.span, Some(&mod_path), ByteSpan::default());
                if !is_pub {
                    self.lowerer.emit_error(
                            ErrorCode::E4011,
                            format!(
                                "Enum '{}' from module '{}' is private; mark it 'pub enum' to construct it here.",
                                enum_seg.name, mod_path
                            ),
                            enum_seg.span,
                            "private enum cannot be accessed outside its module",
                        );
                } else {
                    self.lowerer
                        .record_definition(enum_seg.span, Some(&mod_path), he.span);
                }
                let Some(vmeta) = he.variants.iter().find(|v| v.name == var_seg.name) else {
                    self.lowerer.emit_error(
                        ErrorCode::E4008,
                        format!(
                            "Unknown variant '{}' on enum '{}.{}'.",
                            var_seg.name, mod_path, he.name
                        ),
                        var_seg.span,
                        format!("no variant '{}' on enum '{}'", var_seg.name, he.name),
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                };
                if is_pub {
                    self.lowerer
                        .record_definition(var_seg.span, Some(&mod_path), vmeta.span);
                }
                match &vmeta.kind {
                    HirEnumVariantKind::Struct(sfields) => {
                        let fmetas = sfields
                            .iter()
                            .map(|f| StructFieldMeta {
                                name: f.name.clone(),
                                ty: f.ty.clone(),
                                has_default: f.default.is_some(),
                                span: f.span,
                            })
                            .collect();
                        (
                            None,
                            Some((he.id, vmeta.name.clone())),
                            format!("{mod_path}.{}", he.name),
                            he.generic_params.clone(),
                            fmetas,
                        )
                    }
                    _ => {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!(
                                "Enum variant '{}.{}.{}' is not a struct variant.",
                                mod_path, he.name, vmeta.name
                            ),
                            span,
                            "variant does not take named '{ ... }' fields",
                        );
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
                    }
                }
            }
            _ => {
                self.lowerer.emit_error(
                    ErrorCode::E4002,
                    "Unsupported multi-segment struct literal path.",
                    path.span,
                    "expected 'StructName', 'module.StructName', or 'EnumName.Variant'",
                );
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
        };

        let mut seen: HashMap<String, ByteSpan> = HashMap::new();
        let mut lowered_fields = Vec::with_capacity(fields.len());
        let mut inferred_generics =
            self.seed_generic_args(&type_name, &generic_params, generic_args, expect_ty, span);

        for f in fields {
            if let Some(&prev) = seen.get(&f.name.name) {
                self.lowerer.emit_duplicate(&f.name.name, f.name.span, prev);
            } else {
                seen.insert(f.name.name.clone(), f.name.span);
            }

            if let Some(meta) = expected_fields.iter().find(|ef| ef.name == f.name.name) {
                if f.name.span != f.value.span {
                    let module = type_name.rsplit_once('.').map(|(module, _)| module);
                    self.lowerer
                        .record_definition(f.name.span, module, meta.span);
                }
                let expected_field_ty = if generic_params.is_empty() {
                    Some(meta.ty.clone())
                } else {
                    let sub = meta.ty.substitute(&inferred_generics);
                    if sub
                        .named_type_name()
                        .is_some_and(|n| generic_params.iter().any(|g| g == n))
                    {
                        None
                    } else {
                        Some(sub)
                    }
                };
                let checked = self.check_expr(&f.value, expected_field_ty.as_ref());
                if !generic_params.is_empty() {
                    Ty::infer_generic_bindings(
                        &meta.ty,
                        &checked.ty,
                        &generic_params,
                        &mut inferred_generics,
                    );
                }
                let final_expected = meta.ty.substitute(&inferred_generics);
                self.expect_assignable(
                    &final_expected,
                    &checked.ty,
                    checked.span,
                    &format!("field '{}' of '{}'", f.name.name, type_name),
                );
                lowered_fields.push(HirStructLitField {
                    name: f.name.name.clone(),
                    value: checked,
                    span: f.span,
                });
            } else {
                self.lowerer.emit_error(
                    ErrorCode::E4008,
                    format!("Unknown field '{}' on '{}'.", f.name.name, type_name),
                    f.name.span,
                    format!("'{}' has no field '{}'", type_name, f.name.name),
                );
                let checked = self.check_expr(&f.value, None);
                lowered_fields.push(HirStructLitField {
                    name: f.name.name.clone(),
                    value: checked,
                    span: f.span,
                });
            }
        }

        // Verify all required fields (those without defaults) are initialized
        for meta in &expected_fields {
            if !meta.has_default && !seen.contains_key(&meta.name) {
                let ty_disp = meta.ty.substitute(&inferred_generics);
                self.lowerer.emit_error(
                    ErrorCode::E4009,
                    format!(
                        "Missing required field '{}' (type '{}') in '{}' literal.",
                        meta.name, ty_disp, type_name
                    ),
                    span,
                    format!("missing required field '{}: {}'", meta.name, ty_disp),
                );
            }
        }

        let resolved_args: Vec<Ty> = generic_params
            .iter()
            .map(|g| inferred_generics.get(g).cloned().unwrap_or(Ty::Error))
            .collect();

        HirExpr {
            kind: HirExprKind::StructLit {
                struct_id,
                enum_variant,
                fields: lowered_fields,
            },
            ty: Ty::Named {
                name: type_name,
                args: resolved_args,
            },
            span,
        }
    }

    fn check_try_checked(&mut self, checked: HirExpr, span: ByteSpan) -> HirExpr {
        if !self.active_defaults.is_empty() {
            self.lowerer.emit_error(
                ErrorCode::E4003,
                "'?' is not allowed in a default argument.",
                span,
                "early return from a default argument",
            );
        }
        let fn_ret = self.return_type.clone();
        let ty = match &checked.ty {
            Ty::Optional(t) => {
                if !matches!(fn_ret, Ty::Optional(_) | Ty::Error) {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Cannot use '?' on optional type '{}' in a function returning '{}'.",
                            checked.ty, fn_ret
                        ),
                        span,
                        "enclosing function must return an optional type 'T?'",
                    );
                }
                t.as_ref().clone()
            }
            Ty::Result { ok, err } => {
                match &fn_ret {
                    Ty::Result { err: fn_err, .. } => {
                        if !fn_err.is_assignable_from(err) {
                            self.lowerer.emit_error(
                                ErrorCode::E4001,
                                format!(
                                    "Cannot propagate error type '{err}' with '?' in function returning '{fn_ret}'."
                                ),
                                span,
                                format!("error type '{err}' does not match '{fn_err}'"),
                            );
                        }
                    }
                    Ty::Error => {}
                    _ => {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!(
                                "Cannot use '?' on '{}' in a function returning '{}'.",
                                checked.ty, fn_ret
                            ),
                            span,
                            "enclosing function must return 'Result<T, E>'",
                        );
                    }
                }
                ok.as_ref().clone()
            }
            Ty::Error => Ty::Error,
            other => {
                self.lowerer.emit_error(
                    ErrorCode::E4001,
                    format!(
                        "Operator '?' can only be applied to 'Option<T>' ('T?') or 'Result<T, E>', found '{other}'."
                    ),
                    span,
                    format!("cannot apply '?' to '{other}'"),
                );
                Ty::Error
            }
        };
        HirExpr {
            kind: HirExprKind::Try(Box::new(checked)),
            ty,
            span,
        }
    }

    fn check_binary(
        &mut self,
        op: ast::BinaryOp,
        left: &ast::Expr,
        right: &ast::Expr,
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> HirExpr {
        match op {
            ast::BinaryOp::And | ast::BinaryOp::Or => {
                let l = self.check_expr(left, Some(&Ty::Bool));
                let r = self.check_expr(right, Some(&Ty::Bool));
                self.expect_assignable(&Ty::Bool, &l.ty, l.span, "logical operator LHS");
                self.expect_assignable(&Ty::Bool, &r.ty, r.span, "logical operator RHS");
                HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                    ty: Ty::Bool,
                    span,
                }
            }
            ast::BinaryOp::Coalesce => {
                let l = self.check_expr(left, None);
                let inner_expect = match &l.ty {
                    Ty::Optional(inner) if !inner.is_error() => Some(inner.as_ref()),
                    Ty::Result { ok, .. } if !ok.is_error() => Some(ok.as_ref()),
                    _ => expect_ty,
                };
                let r = self.check_expr(right, inner_expect);
                let ty = match &l.ty {
                    Ty::Optional(inner) if !inner.is_error() => {
                        self.expect_assignable(inner, &r.ty, r.span, "'??' fallback");
                        inner.as_ref().clone()
                    }
                    Ty::Result { ok, .. } if !ok.is_error() => {
                        self.expect_assignable(ok, &r.ty, r.span, "'??' fallback");
                        ok.as_ref().clone()
                    }
                    Ty::Optional(_) | Ty::Result { .. } | Ty::Error => r.ty.clone(),
                    other => {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!(
                                "Operator '??' requires 'Option<T>' ('T?') or 'Result<T, E>' on left-hand side, found '{other}'."
                            ),
                            l.span,
                            format!("expected optional or Result type, found '{other}'"),
                        );
                        r.ty.clone()
                    }
                };
                HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                    ty,
                    span,
                }
            }
            ast::BinaryOp::Eq | ast::BinaryOp::Ne => {
                let l = self.check_expr(left, None);
                let r = self.check_expr(right, Some(&l.ty));
                let against_none = matches!(l.kind, HirExprKind::NoneLit)
                    || matches!(r.kind, HirExprKind::NoneLit);
                if !against_none && l.ty.is_assignable_from(&r.ty) {
                    let unsupported = if !supports_value_eq(&l.ty) {
                        Some((&l.ty, l.span))
                    } else if !supports_value_eq(&r.ty) {
                        Some((&r.ty, r.span))
                    } else {
                        None
                    };
                    if let Some((ty, err_span)) = unsupported {
                        let op_str = if op == ast::BinaryOp::Eq { "==" } else { "!=" };
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!(
                                "Equality operator '{op_str}' is not supported on type '{ty}'; compare fields or use 'match' instead."
                            ),
                            err_span,
                            format!("'{ty}' does not support value equality"),
                        );
                    }
                }
                self.expect_assignable(&l.ty, &r.ty, r.span, "equality comparison");
                HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                    ty: Ty::Bool,
                    span,
                }
            }
            ast::BinaryOp::Lt | ast::BinaryOp::Le | ast::BinaryOp::Gt | ast::BinaryOp::Ge => {
                let l = self.check_expr(left, None);
                let r = self.check_expr(right, Some(&l.ty));
                if l.ty == Ty::Str {
                    // Strings order by code point: `a < b` is `a.compare(b) < 0`.
                    self.expect_assignable(&l.ty, &r.ty, r.span, "ordering comparison");
                    return self.str_ordering(op, l, r, span);
                }
                if !l.ty.is_error() && !l.ty.is_numeric() && !std_sys::is_time_scalar(&l.ty) {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Ordering comparison requires numeric or str operands, found '{}'.",
                            l.ty
                        ),
                        l.span,
                        "expected numeric type",
                    );
                }
                self.expect_assignable(&l.ty, &r.ty, r.span, "ordering comparison");
                HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                    ty: Ty::Bool,
                    span,
                }
            }
            ast::BinaryOp::Add
            | ast::BinaryOp::Sub
            | ast::BinaryOp::Mul
            | ast::BinaryOp::Div
            | ast::BinaryOp::Mod => {
                let l = self.check_expr(left, expect_ty);
                let rhs_hint = match expect_ty {
                    Some(exp) if exp.is_numeric() && l.ty != *exp => Some(exp),
                    _ => Some(&l.ty),
                };
                let r = self.check_expr(right, rhs_hint);
                // `Duration +/- Duration` is a `Duration` (signed nanoseconds).
                if l.ty == std_sys::duration_ty()
                    && matches!(op, ast::BinaryOp::Add | ast::BinaryOp::Sub)
                {
                    self.expect_assignable(&l.ty, &r.ty, r.span, "duration arithmetic");
                    let ty = l.ty.clone();
                    return HirExpr {
                        kind: HirExprKind::Binary {
                            op,
                            left: Box::new(l),
                            right: Box::new(r),
                        },
                        ty,
                        span,
                    };
                }
                if matches!(op, ast::BinaryOp::Mod) && !l.ty.is_error() && !l.ty.is_int() {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Modulo operator '%' requires integer operands, found '{}'.",
                            l.ty
                        ),
                        l.span,
                        "expected integer type",
                    );
                } else if !l.ty.is_error() && !l.ty.is_numeric() {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Arithmetic operator requires numeric operands, found '{}'.",
                            l.ty
                        ),
                        l.span,
                        "expected numeric type",
                    );
                }
                let ty = if let Some(exp) = expect_ty
                    && exp.is_numeric()
                    && l.ty.is_numeric()
                    && r.ty == *exp
                    && l.ty != *exp
                {
                    // Bidirectional check: RHS matches expected numeric type, so LHS is the
                    // operand that requires an explicit conversion (prevents cascading errors).
                    self.expect_assignable(exp, &l.ty, l.span, "arithmetic operation");
                    exp.clone()
                } else {
                    self.expect_assignable(&l.ty, &r.ty, r.span, "arithmetic operation");
                    l.ty.clone()
                };
                HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                    ty,
                    span,
                }
            }
        }
    }

    /// Returns `true` if `expr` refers to the built-in `std.par` namespace (`std.par` or `par` alias).
    fn is_std_par_expr(&self, expr: &ast::Expr) -> bool {
        match &expr.kind {
            ast::ExprKind::Field { base, field } if field.name == "par" => {
                matches!(&base.kind, ast::ExprKind::Ident(s) if s.name == "std" && self.lookup_local("std").is_none())
            }
            ast::ExprKind::Ident(alias) if self.lookup_local(&alias.name).is_none() => self
                .lowerer
                .import_aliases
                .get(&alias.name)
                .is_some_and(|(m, _)| m == "std.par"),
            _ => false,
        }
    }

    /// Returns `true` if `expr` refers to the built-in `std.arena.Pool` type
    /// (`Pool`, `arena.Pool`, or `std.arena.Pool`) and is not shadowed locally.
    fn is_arena_pool_type_expr(&self, expr: &ast::Expr) -> bool {
        match &expr.kind {
            ast::ExprKind::Ident(id) => {
                id.name == "Pool"
                    && self.lookup_local("Pool").is_none()
                    && !self.lowerer.struct_map.contains_key("Pool")
            }
            ast::ExprKind::Field { base, field } if field.name == "Pool" => match &base.kind {
                ast::ExprKind::Ident(alias) if self.lookup_local(&alias.name).is_none() => self
                    .lowerer
                    .import_aliases
                    .get(&alias.name)
                    .is_some_and(|(m, _)| m == "std.arena"),
                ast::ExprKind::Field {
                    base: root,
                    field: mod_name,
                } if mod_name.name == "arena" => {
                    matches!(&root.kind, ast::ExprKind::Ident(s) if s.name == "std" && self.lookup_local("std").is_none())
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn check_call(
        &mut self,
        callee: &ast::Expr,
        generic_args: &[ast::TypeExpr],
        args: &[ast::Expr],
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> HirExpr {
        let resolved_generic_args: Vec<Ty> = generic_args
            .iter()
            .map(|t| self.lowerer.resolve_type(t))
            .collect();

        // Case 1: Qualified module call (`alias.func<T>(args)`) or method call (`recv.method<T>(args)`)
        if let ast::ExprKind::Field { base, field } = &callee.kind {
            // 0. RFC-0004 built-in `ffi.*` namespace and `use c` / `use py` foreign calls.
            if let Some(ffi_call) = self.try_check_ffi_call(base, field, args, expect_ty, span) {
                return ffi_call;
            }
            // 0b. Intrinsic standard library modules.
            if let Some(call) =
                self.try_check_std_sys_call(base, field, &resolved_generic_args, args, span)
            {
                return call;
            }

            // 1a. Imported module function call (`alias.func(args)`)
            if let ast::ExprKind::Ident(mod_alias) = &base.kind
                && self.lookup_local(&mod_alias.name).is_none()
                && let Some((mod_path, _)) =
                    self.lowerer.import_aliases.get(&mod_alias.name).cloned()
            {
                if let Some(export) = self.lowerer.registry.and_then(|r| r.get(&mod_path)) {
                    self.lowerer.record_definition(
                        mod_alias.span,
                        Some(&mod_path),
                        ByteSpan::default(),
                    );
                    if let Some((is_pub, sig)) = export.functions.get(&field.name).cloned() {
                        if !is_pub {
                            self.lowerer.emit_error(
                                ErrorCode::E4011,
                                format!(
                                    "Function '{}' from module '{}' is private; mark it 'pub fn' to call it here.",
                                    field.name, mod_path
                                ),
                                field.span,
                                "private function cannot be called outside its module",
                            );
                        } else {
                            self.lowerer
                                .record_definition(field.span, Some(&mod_path), sig.span);
                        }
                        let (lowered_args, ret_ty, param_muts) = self.check_sig_call_args(
                            &sig,
                            &resolved_generic_args,
                            args,
                            span,
                            HashMap::new(),
                        );
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::ImportedFunction {
                                    module: mod_path,
                                    name: field.name.clone(),
                                    param_muts,
                                },
                                args: lowered_args,
                            },
                            ty: ret_ty,
                            span,
                        };
                    }
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!(
                            "Undefined function '{}' in module '{mod_path}'.",
                            field.name
                        ),
                        field.span,
                        format!("module '{mod_path}' has no function '{}'", field.name),
                    );
                    let lowered_args = args.iter().map(|a| self.check_expr(a, None)).collect();
                    return HirExpr {
                        kind: HirExprKind::Call {
                            callee: HirCallee::Dynamic(Box::new(HirExpr {
                                kind: HirExprKind::Error,
                                ty: Ty::Error,
                                span: callee.span,
                            })),
                            args: lowered_args,
                        },
                        ty: Ty::Error,
                        span,
                    };
                }
            }

            // 1a-par. Built-in data-parallel namespace: `std.par.map`, `std.par.zip_map`, `std.par.reduce`
            if self.is_std_par_expr(base)
                && matches!(field.name.as_str(), "map" | "zip_map" | "reduce")
            {
                match field.name.as_str() {
                    "map" => {
                        let mut lowered_args = Vec::with_capacity(args.len());
                        let mut elem_ty = Ty::Error;
                        let mut out_elem = Ty::Error;
                        for (i, arg) in args.iter().enumerate() {
                            if i == 0 {
                                let xs = self.check_expr(arg, None);
                                if let Ty::List(inner) = &xs.ty {
                                    elem_ty = inner.as_ref().clone();
                                }
                                lowered_args.push(xs);
                            } else if i == 1 {
                                let hint = Ty::Fn {
                                    params: vec![elem_ty.clone()],
                                    ret: Box::new(Ty::Error),
                                };
                                let f = self.check_expr(arg, Some(&hint));
                                if let Ty::Fn { ret, .. } = &f.ty {
                                    out_elem = ret.as_ref().clone();
                                }
                                lowered_args.push(f);
                            } else {
                                lowered_args.push(self.check_expr(arg, None));
                            }
                        }
                        if out_elem.is_error() {
                            out_elem = elem_ty;
                        }
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::ImportedFunction {
                                    module: "std.par".to_string(),
                                    name: "map".to_string(),
                                    param_muts: vec![false; lowered_args.len()],
                                },
                                args: lowered_args,
                            },
                            ty: Ty::List(Box::new(out_elem)),
                            span,
                        };
                    }
                    "zip_map" => {
                        let mut lowered_args = Vec::with_capacity(args.len());
                        let mut elem_a = Ty::Error;
                        let mut elem_b = Ty::Error;
                        let mut out_elem = Ty::Error;
                        for (i, arg) in args.iter().enumerate() {
                            if i == 0 {
                                let xs = self.check_expr(arg, None);
                                if let Ty::List(inner) = &xs.ty {
                                    elem_a = inner.as_ref().clone();
                                }
                                lowered_args.push(xs);
                            } else if i == 1 {
                                let ys = self.check_expr(arg, None);
                                if let Ty::List(inner) = &ys.ty {
                                    elem_b = inner.as_ref().clone();
                                }
                                lowered_args.push(ys);
                            } else if i == 2 {
                                let hint = Ty::Fn {
                                    params: vec![elem_a.clone(), elem_b.clone()],
                                    ret: Box::new(Ty::Error),
                                };
                                let f = self.check_expr(arg, Some(&hint));
                                if let Ty::Fn { ret, .. } = &f.ty {
                                    out_elem = ret.as_ref().clone();
                                }
                                lowered_args.push(f);
                            } else {
                                lowered_args.push(self.check_expr(arg, None));
                            }
                        }
                        if out_elem.is_error() {
                            out_elem = elem_a;
                        }
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::ImportedFunction {
                                    module: "std.par".to_string(),
                                    name: "zip_map".to_string(),
                                    param_muts: vec![false; lowered_args.len()],
                                },
                                args: lowered_args,
                            },
                            ty: Ty::List(Box::new(out_elem)),
                            span,
                        };
                    }
                    "reduce" => {
                        let mut lowered_args = Vec::with_capacity(args.len());
                        let mut elem_ty = Ty::Error;
                        let mut acc_ty = Ty::Error;
                        for (i, arg) in args.iter().enumerate() {
                            if i == 0 {
                                let xs = self.check_expr(arg, None);
                                if let Ty::List(inner) = &xs.ty {
                                    elem_ty = inner.as_ref().clone();
                                }
                                lowered_args.push(xs);
                            } else if i == 1 {
                                let init = self.check_expr(arg, Some(&elem_ty));
                                acc_ty = init.ty.clone();
                                lowered_args.push(init);
                            } else if i == 2 {
                                let hint = Ty::Fn {
                                    params: vec![acc_ty.clone(), elem_ty.clone()],
                                    ret: Box::new(acc_ty.clone()),
                                };
                                let f = self.check_expr(arg, Some(&hint));
                                if let Ty::Fn { ret, .. } = &f.ty
                                    && !ret.is_error()
                                {
                                    acc_ty = ret.as_ref().clone();
                                }
                                lowered_args.push(f);
                            } else {
                                lowered_args.push(self.check_expr(arg, None));
                            }
                        }
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::ImportedFunction {
                                    module: "std.par".to_string(),
                                    name: "reduce".to_string(),
                                    param_muts: vec![false; lowered_args.len()],
                                },
                                args: lowered_args,
                            },
                            ty: acc_ty,
                            span,
                        };
                    }
                    _ => {}
                }
            }

            // 1a-arena. Built-in `std.arena.Pool` static constructors:
            // `std.arena.Pool.new<T>()`, `arena.Pool.new<T>()`, `Pool.new<T>()`, `Pool.with_capacity<T>(n)`
            if self.is_arena_pool_type_expr(base)
                && matches!(field.name.as_str(), "new" | "with_capacity")
            {
                let elem_ty = resolved_generic_args
                    .first()
                    .cloned()
                    .or_else(|| match expect_ty {
                        Some(Ty::Named { name, args })
                            if name == "std.arena.Pool" && args.len() == 1 =>
                        {
                            Some(args[0].clone())
                        }
                        _ => None,
                    })
                    .unwrap_or(Ty::Error);
                let mut lowered_args = Vec::with_capacity(args.len());
                let expected_argc = if field.name == "with_capacity" { 1 } else { 0 };
                if args.len() != expected_argc {
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "'std.arena.Pool.{}' expects {} argument(s), found {}.",
                            field.name,
                            expected_argc,
                            args.len()
                        ),
                        span,
                        format!("expected {expected_argc} argument(s)"),
                    );
                }
                for (i, arg) in args.iter().enumerate() {
                    if i == 0 && field.name == "with_capacity" {
                        let cap_expr = self.check_expr(arg, Some(&Ty::I64));
                        self.expect_assignable(
                            &Ty::I64,
                            &cap_expr.ty,
                            cap_expr.span,
                            "pool initial capacity",
                        );
                        lowered_args.push(cap_expr);
                    } else {
                        lowered_args.push(self.check_expr(arg, None));
                    }
                }
                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::ImportedFunction {
                            module: "std.arena".to_string(),
                            name: format!("Pool.{}", field.name),
                            param_muts: vec![false; lowered_args.len()],
                        },
                        args: lowered_args,
                    },
                    ty: Ty::Named {
                        name: "std.arena.Pool".to_string(),
                        args: vec![elem_ty],
                    },
                    span,
                };
            }

            // 1a-builtin. Built-in structured concurrency namespace: `task.scope`, `task.timeout`,
            // `task.is_cancelled`, `task.sleep_ms`
            if let ast::ExprKind::Ident(id) = &base.kind
                && id.name == "task"
                && self.lookup_local("task").is_none()
                && !self.lowerer.import_aliases.contains_key("task")
            {
                match field.name.as_str() {
                    "scope" => {
                        let scope_ty = Ty::Named {
                            name: "TaskScope".to_string(),
                            args: Vec::new(),
                        };
                        let fn_hint = Ty::Fn {
                            params: vec![scope_ty],
                            ret: Box::new(expect_ty.cloned().unwrap_or(Ty::Error)),
                        };
                        let mut lowered_args = Vec::with_capacity(args.len());
                        if args.len() != 1 {
                            self.lowerer.emit_error(
                                ErrorCode::E4003,
                                format!(
                                    "'task.scope' expects 1 closure argument, found {}.",
                                    args.len()
                                ),
                                span,
                                "expected '|s| async { ... }' closure",
                            );
                        }
                        let mut ret_ty = expect_ty.cloned().unwrap_or(Ty::Unit);
                        for (i, arg) in args.iter().enumerate() {
                            let hint = if i == 0 { Some(&fn_hint) } else { None };
                            let checked = self.check_expr(arg, hint);
                            if i == 0
                                && let Ty::Fn { ret, .. } = &checked.ty
                                && !ret.is_error()
                            {
                                ret_ty = ret.as_ref().clone();
                            }
                            lowered_args.push(checked);
                        }
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::ImportedFunction {
                                    module: "task".to_string(),
                                    name: "scope".to_string(),
                                    param_muts: vec![false],
                                },
                                args: lowered_args,
                            },
                            ty: ret_ty,
                            span,
                        };
                    }
                    "timeout" => {
                        let mut lowered_args = Vec::with_capacity(args.len());
                        if args.len() != 2 {
                            self.lowerer.emit_error(
                                ErrorCode::E4003,
                                format!(
                                    "'task.timeout' expects 2 arguments (ms, closure), found {}.",
                                    args.len()
                                ),
                                span,
                                "expected (ms: i64, || ...)",
                            );
                        }
                        let mut inner_ret = Ty::Unit;
                        for (i, arg) in args.iter().enumerate() {
                            if i == 0 {
                                let ms_expr = self.check_expr(arg, Some(&Ty::I64));
                                self.expect_assignable(
                                    &Ty::I64,
                                    &ms_expr.ty,
                                    ms_expr.span,
                                    "timeout duration",
                                );
                                lowered_args.push(ms_expr);
                            } else {
                                let fn_hint = Ty::Fn {
                                    params: Vec::new(),
                                    ret: Box::new(Ty::Error),
                                };
                                let checked = self.check_expr(arg, Some(&fn_hint));
                                match &checked.ty {
                                    Ty::Fn { ret, .. } => inner_ret = ret.as_ref().clone(),
                                    other => inner_ret = other.clone(),
                                }
                                lowered_args.push(checked);
                            }
                        }
                        let ret_ty = match inner_ret {
                            Ty::Result { ok, err } => Ty::Result { ok, err },
                            other => Ty::Result {
                                ok: Box::new(other),
                                err: Box::new(Ty::Str),
                            },
                        };
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::ImportedFunction {
                                    module: "task".to_string(),
                                    name: "timeout".to_string(),
                                    param_muts: vec![false, false],
                                },
                                args: lowered_args,
                            },
                            ty: ret_ty,
                            span,
                        };
                    }
                    "is_cancelled" => {
                        let lowered_args = args.iter().map(|a| self.check_expr(a, None)).collect();
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::ImportedFunction {
                                    module: "task".to_string(),
                                    name: "is_cancelled".to_string(),
                                    param_muts: Vec::new(),
                                },
                                args: lowered_args,
                            },
                            ty: Ty::Bool,
                            span,
                        };
                    }
                    "sleep_ms" => {
                        let mut lowered_args = Vec::with_capacity(args.len());
                        for arg in args {
                            let ms_expr = self.check_expr(arg, Some(&Ty::I64));
                            self.expect_assignable(
                                &Ty::I64,
                                &ms_expr.ty,
                                ms_expr.span,
                                "sleep duration",
                            );
                            lowered_args.push(ms_expr);
                        }
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::ImportedFunction {
                                    module: "task".to_string(),
                                    name: "sleep_ms".to_string(),
                                    param_muts: vec![false],
                                },
                                args: lowered_args,
                            },
                            ty: Ty::Unit,
                            span,
                        };
                    }
                    _ => {}
                }
            }

            // 1b. Skip enum tuple variant constructors (`Enum.Variant(x)` or `alias.Enum.Variant(x)`)
            let is_local_enum = matches!(&base.kind, ast::ExprKind::Ident(id)
                if self.lookup_local(&id.name).is_none() && self.lowerer.enum_map.contains_key(&id.name));
            let is_imported_enum = if let ast::ExprKind::Field {
                base: m_expr,
                field: e_ident,
            } = &base.kind
                && let ast::ExprKind::Ident(m_alias) = &m_expr.kind
                && self.lookup_local(&m_alias.name).is_none()
                && let Some((mod_path, _)) = self.lowerer.import_aliases.get(&m_alias.name)
                && let Some(export) = self.lowerer.registry.and_then(|r| r.get(mod_path))
            {
                export.enums.contains_key(&e_ident.name)
            } else {
                false
            };

            if !is_local_enum && !is_imported_enum {
                let checked_base = self.check_expr(base, None);
                if let Some(sig) = Self::ffi_method_sig(&checked_base.ty, &field.name) {
                    return self.finish_ffi_method_call(checked_base, field, sig, args, span);
                }
                // Week 49 `std.core` / `std.collections` methods on `str`, `[T]`, numbers, `bool`.
                let checked_base = match self.check_core_method(checked_base, field, args, span) {
                    Ok(lowered) => return lowered,
                    Err(base) => base,
                };
                // Built-in combinator methods on `Result<T, E>`, `Option<T>` (`T?`), and `TaskScope`
                match &checked_base.ty {
                    Ty::Named {
                        name,
                        args: pool_args,
                    } if name == "std.arena.Pool"
                        && pool_args.len() == 1
                        && self.lowerer.lookup_struct_info(name).is_none() =>
                    {
                        let elem_ty = pool_args[0].clone();
                        let id_ty = Ty::Named {
                            name: "std.arena.Id".to_string(),
                            args: vec![elem_ty.clone()],
                        };
                        let (expected_params, ret_ty, is_mut_self): (Vec<Ty>, Ty, bool) =
                            match field.name.as_str() {
                                "insert" => (vec![elem_ty], id_ty, true),
                                "get" => (vec![id_ty], Ty::Optional(Box::new(elem_ty)), false),
                                "set" => (vec![id_ty, elem_ty], Ty::Bool, true),
                                "remove" => (vec![id_ty], Ty::Optional(Box::new(elem_ty)), true),
                                "contains" => (vec![id_ty], Ty::Bool, false),
                                "len" => (Vec::new(), Ty::I64, false),
                                "is_empty" => (Vec::new(), Ty::Bool, false),
                                "clear" => (Vec::new(), Ty::Unit, true),
                                _ => {
                                    self.lowerer.emit_error(
                                        ErrorCode::E4008,
                                        format!(
                                            "Unknown method '{}' on 'std.arena.Pool<{}>'.",
                                            field.name, elem_ty
                                        ),
                                        field.span,
                                        "available methods: insert, get, set, remove, contains, len, is_empty, clear",
                                    );
                                    let lowered_args =
                                        args.iter().map(|a| self.check_expr(a, None)).collect();
                                    return HirExpr {
                                        kind: HirExprKind::Call {
                                            callee: HirCallee::Method {
                                                receiver: Box::new(checked_base),
                                                method: field.name.clone(),
                                                is_mut_self: false,
                                                param_muts: vec![false; args.len()],
                                            },
                                            args: lowered_args,
                                        },
                                        ty: Ty::Error,
                                        span,
                                    };
                                }
                            };
                        if args.len() != expected_params.len() {
                            self.lowerer.emit_error(
                                ErrorCode::E4003,
                                format!(
                                    "Method 'std.arena.Pool.{}' expects {} argument(s), found {}.",
                                    field.name,
                                    expected_params.len(),
                                    args.len()
                                ),
                                span,
                                format!("expected {} argument(s)", expected_params.len()),
                            );
                        }
                        let mut lowered_args = Vec::with_capacity(args.len());
                        for (i, arg) in args.iter().enumerate() {
                            let hint = expected_params.get(i);
                            let checked = self.check_expr(arg, hint);
                            if let Some(exp) = hint {
                                self.expect_assignable(
                                    exp,
                                    &checked.ty,
                                    checked.span,
                                    "arena pool method argument",
                                );
                            }
                            lowered_args.push(checked);
                        }
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::Method {
                                    receiver: Box::new(checked_base),
                                    method: field.name.clone(),
                                    is_mut_self,
                                    param_muts: vec![false; lowered_args.len()],
                                },
                                args: lowered_args,
                            },
                            ty: ret_ty,
                            span,
                        };
                    }
                    Ty::Named { name, .. } if name == "TaskScope" && field.name == "spawn" => {
                        let fn_hint = Ty::Fn {
                            params: Vec::new(),
                            ret: Box::new(Ty::Error),
                        };
                        let mut lowered_args = Vec::with_capacity(args.len());
                        if args.len() != 1 {
                            self.lowerer.emit_error(
                                ErrorCode::E4003,
                                format!(
                                    "'TaskScope.spawn' expects 1 closure argument, found {}.",
                                    args.len()
                                ),
                                span,
                                "expected '|| expr' closure",
                            );
                        }
                        let mut inner_ty = Ty::Unit;
                        for (i, arg) in args.iter().enumerate() {
                            let hint = if i == 0 { Some(&fn_hint) } else { None };
                            let checked = self.check_expr(arg, hint);
                            if i == 0 {
                                match &checked.ty {
                                    Ty::Fn { ret, .. } => inner_ty = ret.as_ref().clone(),
                                    other => inner_ty = other.clone(),
                                }
                            }
                            lowered_args.push(checked);
                        }
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::Method {
                                    receiver: Box::new(checked_base),
                                    method: "spawn".to_string(),
                                    is_mut_self: false,
                                    param_muts: vec![false],
                                },
                                args: lowered_args,
                            },
                            ty: Ty::Named {
                                name: "TaskHandle".to_string(),
                                args: vec![inner_ty],
                            },
                            span,
                        };
                    }
                    Ty::Named { name, .. }
                        if name == "TaskScope" && field.name == "cancel" && args.is_empty() =>
                    {
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::Method {
                                    receiver: Box::new(checked_base),
                                    method: "cancel".into(),
                                    is_mut_self: false,
                                    param_muts: Vec::new(),
                                },
                                args: Vec::new(),
                            },
                            ty: Ty::Unit,
                            span,
                        };
                    }
                    Ty::Result { ok, err } if field.name == "map_err" => {
                        let ok_ty = ok.as_ref().clone();
                        let err_ty = err.as_ref().clone();
                        let fn_hint = Ty::Fn {
                            params: vec![err_ty],
                            ret: Box::new(Ty::Error),
                        };
                        let mut lowered_args = Vec::with_capacity(args.len());
                        if args.len() != 1 {
                            self.lowerer.emit_error(
                                ErrorCode::E4003,
                                format!(
                                    "Method 'map_err' expects 1 argument, found {}.",
                                    args.len()
                                ),
                                span,
                                "expected 1 mapper function argument",
                            );
                        }
                        let mut new_err = Ty::Error;
                        for (i, arg) in args.iter().enumerate() {
                            let hint = if i == 0 { Some(&fn_hint) } else { None };
                            let checked = self.check_expr(arg, hint);
                            if i == 0 {
                                match &checked.ty {
                                    Ty::Fn { ret, .. } => new_err = ret.as_ref().clone(),
                                    Ty::Error => {}
                                    other => {
                                        self.lowerer.emit_error(
                                            ErrorCode::E4001,
                                            format!("Method 'map_err' expects a function, found '{other}'."),
                                            checked.span,
                                            "expected lambda or function",
                                        );
                                    }
                                }
                            }
                            lowered_args.push(checked);
                        }
                        if lowered_args.len() == 1 && !new_err.is_error() {
                            let f = lowered_args.pop().expect("one mapper");
                            let out = Ty::Result {
                                ok: Box::new(ok_ty),
                                err: Box::new(new_err),
                            };
                            return self.expand_payload_map(
                                span,
                                checked_base,
                                &field.name,
                                f,
                                out,
                            );
                        }
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::Method {
                                    receiver: Box::new(checked_base),
                                    method: field.name.clone(),
                                    is_mut_self: false,
                                    param_muts: vec![false],
                                },
                                args: lowered_args,
                            },
                            ty: Ty::Result {
                                ok: Box::new(ok_ty),
                                err: Box::new(new_err),
                            },
                            span,
                        };
                    }
                    Ty::Result { ok, err } if field.name == "map" => {
                        let ok_ty = ok.as_ref().clone();
                        let err_ty = err.as_ref().clone();
                        let fn_hint = Ty::Fn {
                            params: vec![ok_ty],
                            ret: Box::new(Ty::Error),
                        };
                        let mut lowered_args = Vec::with_capacity(args.len());
                        if args.len() != 1 {
                            self.lowerer.emit_error(
                                ErrorCode::E4003,
                                format!("Method 'map' expects 1 argument, found {}.", args.len()),
                                span,
                                "expected 1 mapper function argument",
                            );
                        }
                        let mut new_ok = Ty::Error;
                        for (i, arg) in args.iter().enumerate() {
                            let hint = if i == 0 { Some(&fn_hint) } else { None };
                            let checked = self.check_expr(arg, hint);
                            if i == 0 {
                                match &checked.ty {
                                    Ty::Fn { ret, .. } => new_ok = ret.as_ref().clone(),
                                    Ty::Error => {}
                                    other => {
                                        self.lowerer.emit_error(
                                            ErrorCode::E4001,
                                            format!(
                                                "Method 'map' expects a function, found '{other}'."
                                            ),
                                            checked.span,
                                            "expected lambda or function",
                                        );
                                    }
                                }
                            }
                            lowered_args.push(checked);
                        }
                        if lowered_args.len() == 1 && !new_ok.is_error() {
                            let f = lowered_args.pop().expect("one mapper");
                            let out = Ty::Result {
                                ok: Box::new(new_ok),
                                err: Box::new(err_ty),
                            };
                            return self.expand_payload_map(
                                span,
                                checked_base,
                                &field.name,
                                f,
                                out,
                            );
                        }
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::Method {
                                    receiver: Box::new(checked_base),
                                    method: field.name.clone(),
                                    is_mut_self: false,
                                    param_muts: vec![false],
                                },
                                args: lowered_args,
                            },
                            ty: Ty::Result {
                                ok: Box::new(new_ok),
                                err: Box::new(err_ty),
                            },
                            span,
                        };
                    }
                    Ty::Optional(inner) if field.name == "map" => {
                        let inner_ty = inner.as_ref().clone();
                        let fn_hint = Ty::Fn {
                            params: vec![inner_ty],
                            ret: Box::new(Ty::Error),
                        };
                        let mut lowered_args = Vec::with_capacity(args.len());
                        if args.len() != 1 {
                            self.lowerer.emit_error(
                                ErrorCode::E4003,
                                format!("Method 'map' expects 1 argument, found {}.", args.len()),
                                span,
                                "expected 1 mapper function argument",
                            );
                        }
                        let mut new_inner = Ty::Error;
                        for (i, arg) in args.iter().enumerate() {
                            let hint = if i == 0 { Some(&fn_hint) } else { None };
                            let checked = self.check_expr(arg, hint);
                            if i == 0 {
                                match &checked.ty {
                                    Ty::Fn { ret, .. } => new_inner = ret.as_ref().clone(),
                                    Ty::Error => {}
                                    other => {
                                        self.lowerer.emit_error(
                                            ErrorCode::E4001,
                                            format!(
                                                "Method 'map' expects a function, found '{other}'."
                                            ),
                                            checked.span,
                                            "expected lambda or function",
                                        );
                                    }
                                }
                            }
                            lowered_args.push(checked);
                        }
                        if lowered_args.len() == 1 && !new_inner.is_error() {
                            let f = lowered_args.pop().expect("one mapper");
                            let out = Ty::Optional(Box::new(new_inner));
                            return self.expand_payload_map(
                                span,
                                checked_base,
                                &field.name,
                                f,
                                out,
                            );
                        }
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::Method {
                                    receiver: Box::new(checked_base),
                                    method: field.name.clone(),
                                    is_mut_self: false,
                                    param_muts: vec![false],
                                },
                                args: lowered_args,
                            },
                            ty: Ty::Optional(Box::new(new_inner)),
                            span,
                        };
                    }
                    // `o.unwrap_or(d)` / `r.unwrap_or(d)` is `o ?? d`.
                    Ty::Optional(payload) | Ty::Result { ok: payload, .. }
                        if field.name == "unwrap_or" =>
                    {
                        let payload = payload.as_ref().clone();
                        if args.len() != 1 {
                            self.lowerer.emit_error(
                                ErrorCode::E4003,
                                format!(
                                    "Method 'unwrap_or' expects 1 argument, found {}.",
                                    args.len()
                                ),
                                span,
                                "expected 1 default value",
                            );
                        }
                        let hint = (!payload.is_error()).then_some(&payload);
                        let mut lowered: Vec<HirExpr> =
                            args.iter().map(|a| self.check_expr(a, hint)).collect();
                        if lowered.len() == 1 {
                            let default = lowered.pop().expect("one default");
                            if !payload.is_error() {
                                self.expect_assignable(
                                    &payload,
                                    &default.ty,
                                    default.span,
                                    "'unwrap_or' default",
                                );
                            }
                            let ty = if payload.is_error() {
                                default.ty.clone()
                            } else {
                                payload
                            };
                            return HirExpr {
                                kind: HirExprKind::Binary {
                                    op: ast::BinaryOp::Coalesce,
                                    left: Box::new(checked_base),
                                    right: Box::new(default),
                                },
                                ty,
                                span,
                            };
                        }
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: payload,
                            span,
                        };
                    }
                    Ty::Optional(_) | Ty::Result { .. } => {
                        let available = if matches!(checked_base.ty, Ty::Result { .. }) {
                            "map, map_err, unwrap_or"
                        } else {
                            "map, unwrap_or"
                        };
                        self.lowerer.emit_error(
                            ErrorCode::E4008,
                            format!(
                                "Unknown method '{}' on type '{}'.",
                                field.name, checked_base.ty
                            ),
                            field.span,
                            format!(
                                "available methods: {available}; use 'match', '?' or '??' to read the payload"
                            ),
                        );
                        for arg in args {
                            self.check_expr(arg, None);
                        }
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
                    }
                    _ => {}
                }
                if let Ty::Named { name, .. } = &checked_base.ty {
                    if let Some(methods) = self.lowerer.type_methods.get(name).cloned()
                        && let Some(mmeta) = methods.iter().find(|m| m.sig.name == field.name)
                    {
                        if mmeta.module.is_some() && !mmeta.is_pub {
                            self.lowerer.emit_error(
                                ErrorCode::E4011,
                                format!(
                                    "Method '{}' on '{}' is private; mark it 'pub fn' to call it here.",
                                    field.name, name
                                ),
                                field.span,
                                "private method cannot be called outside its defining module",
                            );
                        } else {
                            self.lowerer.record_definition(
                                field.span,
                                mmeta.module.as_deref(),
                                mmeta.sig.span,
                            );
                        }

                        // Bind impl generic parameters from receiver type (e.g. `Box<T>` vs `Box<i64>`)
                        let mut initial_subst = HashMap::new();
                        Ty::infer_generic_bindings(
                            &mmeta.target_type,
                            &checked_base.ty,
                            &mmeta.impl_generic_params,
                            &mut initial_subst,
                        );

                        // Strip leading `self` receiver from callable argument signature
                        let mut call_sig = mmeta.sig.clone();
                        let is_mut_self = call_sig
                            .params
                            .first()
                            .is_some_and(|p| p.is_self && p.is_mut);
                        if call_sig.params.first().is_some_and(|p| p.is_self) {
                            call_sig.params.remove(0);
                        }

                        let (lowered_args, ret_ty, param_muts) = self.check_sig_call_args(
                            &call_sig,
                            &resolved_generic_args,
                            args,
                            span,
                            initial_subst,
                        );

                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::Method {
                                    receiver: Box::new(checked_base),
                                    method: field.name.clone(),
                                    is_mut_self,
                                    param_muts,
                                },
                                args: lowered_args,
                            },
                            ty: ret_ty,
                            span,
                        };
                    }

                    // Check methods from active generic trait bounds (e.g. `x.format()` where `T: Printable`)
                    let bound_traits: Vec<String> = self
                        .active_generic_bounds
                        .iter()
                        .filter(|(p, _)| p == name)
                        .map(|(_, t)| t.clone())
                        .collect();
                    for trait_name in bound_traits {
                        if let Some(tmethods) = self.lowerer.lookup_trait_methods(&trait_name)
                            && let Some(tmethod) = tmethods.iter().find(|m| m.name == field.name)
                        {
                            let module = trait_name.rsplit_once('.').map(|(module, _)| module);
                            self.lowerer
                                .record_definition(field.span, module, tmethod.span);
                            let mut call_sig = tmethod.clone();
                            let is_mut_self = call_sig
                                .params
                                .first()
                                .is_some_and(|p| p.is_self && p.is_mut);
                            if call_sig.params.first().is_some_and(|p| p.is_self) {
                                call_sig.params.remove(0);
                            }
                            let mut initial_subst = HashMap::new();
                            initial_subst.insert("Self".to_string(), checked_base.ty.clone());
                            let (lowered_args, ret_ty, param_muts) = self.check_sig_call_args(
                                &call_sig,
                                &resolved_generic_args,
                                args,
                                span,
                                initial_subst,
                            );
                            return HirExpr {
                                kind: HirExprKind::Call {
                                    callee: HirCallee::Method {
                                        receiver: Box::new(checked_base),
                                        method: field.name.clone(),
                                        is_mut_self,
                                        param_muts,
                                    },
                                    args: lowered_args,
                                },
                                ty: ret_ty,
                                span,
                            };
                        }
                    }

                    // If it's not a callable struct field, report E4008 unknown method
                    let is_struct_fn_field = self
                        .lowerer
                        .lookup_struct_info(name)
                        .is_some_and(|(_, fs)| fs.iter().any(|f| f.name == field.name));
                    if !is_struct_fn_field && !checked_base.ty.is_error() {
                        self.lowerer.emit_error(
                            ErrorCode::E4008,
                            format!("Unknown method '{}' on type '{name}'.", field.name),
                            field.span,
                            format!("type '{name}' has no method '{}'", field.name),
                        );
                        let lowered_args = args.iter().map(|a| self.check_expr(a, None)).collect();
                        return HirExpr {
                            kind: HirExprKind::Call {
                                callee: HirCallee::Method {
                                    receiver: Box::new(checked_base),
                                    method: field.name.clone(),
                                    is_mut_self: false,
                                    param_muts: Vec::new(),
                                },
                                args: lowered_args,
                            },
                            ty: Ty::Error,
                            span,
                        };
                    }
                }
            }
        }

        // Case 2: Direct named call (user function, built-in numeric cast, or print)
        if let ast::ExprKind::Ident(id) = &callee.kind {
            if let Some(target_ty) = Ty::from_primitive_name(&id.name)
                && target_ty.is_numeric()
                && self.lookup_local(&id.name).is_none()
                && !self.lowerer.fn_map.contains_key(&id.name)
            {
                let lowered_args: Vec<HirExpr> =
                    args.iter().map(|a| self.check_expr(a, None)).collect();
                if lowered_args.len() != 1 {
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "Type conversion '{}' expects 1 argument, found {}.",
                            id.name,
                            lowered_args.len()
                        ),
                        span,
                        "expected 1 argument",
                    );
                } else if !lowered_args[0].ty.is_error() && !lowered_args[0].ty.is_numeric() {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Cannot convert '{}' to numeric type '{}'; expected a numeric operand.",
                            lowered_args[0].ty, target_ty
                        ),
                        lowered_args[0].span,
                        format!("expected numeric value for '{target_ty}(...)'"),
                    );
                }
                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::BuiltinCast(target_ty.clone()),
                        args: lowered_args,
                    },
                    ty: target_ty,
                    span,
                };
            }

            if id.name == "print"
                && self.lookup_local("print").is_none()
                && !self.lowerer.fn_map.contains_key("print")
            {
                let lowered_args: Vec<HirExpr> =
                    args.iter().map(|a| self.check_expr(a, None)).collect();
                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::BuiltinPrint,
                        args: lowered_args,
                    },
                    ty: Ty::Unit,
                    span,
                };
            }

            if matches!(id.name.as_str(), "Ok" | "Err" | "Some")
                && self.lookup_local(&id.name).is_none()
                && !self.lowerer.fn_map.contains_key(&id.name)
            {
                if args.len() != 1 {
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "Constructor '{}' expects 1 argument, found {}.",
                            id.name,
                            args.len()
                        ),
                        span,
                        "expected 1 argument",
                    );
                }
                let inner_hint = match (id.name.as_str(), expect_ty) {
                    ("Ok", Some(Ty::Result { ok, .. })) => Some(ok.as_ref()),
                    ("Err", Some(Ty::Result { err, .. })) => Some(err.as_ref()),
                    ("Some", Some(Ty::Optional(inner))) => Some(inner.as_ref()),
                    _ => None,
                };
                let mut lowered_args = Vec::with_capacity(args.len());
                for (i, a) in args.iter().enumerate() {
                    let checked = self.check_expr(a, if i == 0 { inner_hint } else { None });
                    if i == 0
                        && let Some(exp) = inner_hint
                    {
                        self.expect_assignable(
                            exp,
                            &checked.ty,
                            checked.span,
                            &format!("argument to '{}'", id.name),
                        );
                    }
                    lowered_args.push(checked);
                }
                let val_ty = lowered_args.first().map_or(Ty::Error, |e| e.ty.clone());
                let (builtin_callee, out_ty) = match id.name.as_str() {
                    "Ok" => {
                        let err_ty = match expect_ty {
                            Some(Ty::Result { err, .. }) => err.as_ref().clone(),
                            _ => Ty::Error,
                        };
                        (
                            HirCallee::BuiltinOk,
                            Ty::Result {
                                ok: Box::new(val_ty),
                                err: Box::new(err_ty),
                            },
                        )
                    }
                    "Err" => {
                        let ok_ty = match expect_ty {
                            Some(Ty::Result { ok, .. }) => ok.as_ref().clone(),
                            _ => Ty::Error,
                        };
                        (
                            HirCallee::BuiltinErr,
                            Ty::Result {
                                ok: Box::new(ok_ty),
                                err: Box::new(val_ty),
                            },
                        )
                    }
                    _ => (HirCallee::BuiltinSome, Ty::Optional(Box::new(val_ty))),
                };
                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: builtin_callee,
                        args: lowered_args,
                    },
                    ty: out_ty,
                    span,
                };
            }

            if self.lookup_local(&id.name).is_none()
                && let Some(&fn_id) = self.lowerer.fn_map.get(&id.name)
            {
                let sig = self.lowerer.fn_sigs[fn_id.0].clone();
                self.lowerer.record_definition(id.span, None, sig.span);
                let (lowered_args, ret_ty, _) = self.check_sig_call_args(
                    &sig,
                    &resolved_generic_args,
                    args,
                    span,
                    HashMap::new(),
                );
                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::Function(fn_id),
                        args: lowered_args,
                    },
                    ty: ret_ty,
                    span,
                };
            }
        }

        // Case 3: Indirect / function-value / enum-tuple-variant call
        let checked_callee = self.check_expr(callee, None);
        if matches!(checked_callee.kind, HirExprKind::EnumVariant { .. })
            && let Ty::Fn { params, ret } = checked_callee.ty.clone()
            && let Ty::Named {
                name: enum_name,
                args: enum_args,
            } = *ret
            && !enum_args.is_empty()
        {
            return self.check_enum_constructor_call(
                checked_callee,
                &enum_name,
                &params,
                args,
                expect_ty,
                span,
            );
        }
        let mut lowered_args = Vec::with_capacity(args.len());
        match checked_callee.ty.clone() {
            Ty::Fn { params, ret } => {
                if args.len() != params.len() {
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "Expected {} argument(s), found {}.",
                            params.len(),
                            args.len()
                        ),
                        span,
                        format!("expected {} argument(s)", params.len()),
                    );
                }
                for (i, arg) in args.iter().enumerate() {
                    let expected = params.get(i);
                    let checked = self.check_expr(arg, expected);
                    if let Some(exp) = expected {
                        self.expect_assignable(exp, &checked.ty, checked.span, "call argument");
                    }
                    lowered_args.push(checked);
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::Dynamic(Box::new(checked_callee)),
                        args: lowered_args,
                    },
                    ty: *ret,
                    span,
                }
            }
            Ty::Error => {
                for arg in args {
                    lowered_args.push(self.check_expr(arg, None));
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::Dynamic(Box::new(checked_callee)),
                        args: lowered_args,
                    },
                    ty: Ty::Error,
                    span,
                }
            }
            other => {
                self.lowerer.emit_error(
                    ErrorCode::E4005,
                    format!("Expression of type '{other}' is not callable."),
                    checked_callee.span,
                    "not a function",
                );
                for arg in args {
                    lowered_args.push(self.check_expr(arg, None));
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: HirCallee::Dynamic(Box::new(checked_callee)),
                        args: lowered_args,
                    },
                    ty: Ty::Error,
                    span,
                }
            }
        }
    }

    fn check_sig_call_args(
        &mut self,
        sig: &FnSig,
        explicit_generic_args: &[Ty],
        args: &[ast::Expr],
        span: ByteSpan,
        mut subst: HashMap<String, Ty>,
    ) -> (Vec<HirExpr>, Ty, Vec<bool>) {
        if !explicit_generic_args.is_empty() {
            if explicit_generic_args.len() != sig.generic_params.len() {
                self.lowerer.emit_error(
                    ErrorCode::E4003,
                    format!(
                        "Function '{}' expects {} generic type argument(s), found {}.",
                        sig.name,
                        sig.generic_params.len(),
                        explicit_generic_args.len()
                    ),
                    span,
                    format!("expected {} type argument(s)", sig.generic_params.len()),
                );
            }
            for (g, ty) in sig.generic_params.iter().zip(explicit_generic_args.iter()) {
                subst.insert(g.clone(), ty.clone());
            }
        }

        if args.len() < sig.min_arity() || args.len() > sig.max_arity() {
            let expected_desc = if sig.min_arity() == sig.max_arity() {
                format!("{}", sig.max_arity())
            } else {
                format!("{}..={}", sig.min_arity(), sig.max_arity())
            };
            self.lowerer.diagnostics.push(
                Diagnostic::builder(
                    ErrorCode::E4003,
                    format!(
                        "Function '{}' expects {} argument(s), found {}.",
                        sig.name,
                        expected_desc,
                        args.len()
                    ),
                )
                .with_span(self.lowerer.source.diagnostic_span(
                    span,
                    SpanRole::Primary,
                    Some(format!("expected {expected_desc} argument(s)")),
                    true,
                ))
                .with_context_symbol(sig.to_context_symbol())
                .build(),
            );
        }

        let mut lowered_args = Vec::with_capacity(args.len());
        for (i, arg) in args.iter().enumerate() {
            let raw_param_ty = sig.params.get(i).map(|p| &p.ty);
            let hint_ty = raw_param_ty.and_then(|pt| {
                let s = pt.substitute(&subst);
                if s.named_type_name()
                    .is_some_and(|n| sig.generic_params.iter().any(|g| g == n))
                {
                    None
                } else {
                    // Generic parameters the earlier arguments have not bound yet (`T` in `[T]`,
                    // `U` in `fn(i64) -> U`) become wildcards, so the argument is checked by its
                    // own type and then binds them below.
                    let unbound: Vec<String> = sig
                        .generic_params
                        .iter()
                        .filter(|g| !subst.contains_key(*g))
                        .cloned()
                        .collect();
                    Some(s.erase_params(&unbound))
                }
            });
            let checked = self.check_expr(arg, hint_ty.as_ref());
            if let Some(raw_pt) = raw_param_ty {
                if !sig.generic_params.is_empty() {
                    Ty::infer_generic_bindings(
                        raw_pt,
                        &checked.ty,
                        &sig.generic_params,
                        &mut subst,
                    );
                }
                let expected_ty = raw_pt.substitute(&subst);
                self.expect_assignable(
                    &expected_ty,
                    &checked.ty,
                    checked.span,
                    &format!("argument {} to '{}'", i + 1, sig.name),
                );
            }
            lowered_args.push(checked);
        }

        // Omitted trailing arguments take the declared parameter default, checked here so the
        // call carries every argument into MIR and code generation.
        if args.len() >= sig.min_arity() {
            for param in sig.params.iter().skip(args.len()) {
                let Some(default) = self
                    .lowerer
                    .param_defaults
                    .get(&(sig.name.clone(), param.span))
                    .cloned()
                else {
                    self.lowerer.emit_error(
                        ErrorCode::E4003,
                        format!(
                            "Pass '{}' explicitly because its default is unavailable here.",
                            param.name
                        ),
                        span,
                        "missing argument",
                    );
                    break;
                };
                lowered_args.push(self.check_param_default(&default, &param.ty.substitute(&subst)));
            }
        }

        // Verify generic trait bounds (`E4014: trait_bound_unsatisfied`)
        for (param_name, req_trait) in &sig.generic_bounds {
            if let Some(concrete_ty) = subst.get(param_name)
                && !concrete_ty.is_error()
            {
                let satisfied = if std_json::is_trait(req_trait) {
                    self.supports_json(concrete_ty, req_trait, &mut Vec::new())
                } else {
                    match concrete_ty.named_type_name() {
                        Some(tname) => {
                            self.lowerer
                                .trait_impls
                                .contains(&(tname.to_string(), req_trait.clone()))
                                || self
                                    .active_generic_bounds
                                    .iter()
                                    .any(|(p, tr)| p == tname && tr == req_trait)
                        }
                        None => self
                            .lowerer
                            .trait_impls
                            .contains(&(concrete_ty.to_string(), req_trait.clone())),
                    }
                };
                if !satisfied {
                    self.lowerer.emit_error(
                        ErrorCode::E4014,
                        format!(
                            "Type '{concrete_ty}' does not implement trait '{req_trait}' required by generic parameter '{param_name}' of '{}'.",
                            sig.name
                        ),
                        span,
                        format!("'{concrete_ty}' does not implement '{req_trait}'"),
                    );
                }
            }
        }

        let ret_ty = sig.return_type.substitute(&subst);
        let param_muts = sig.params.iter().map(|p| p.is_mut).collect();
        (lowered_args, ret_ty, param_muts)
    }

    fn check_param_default(&mut self, expr: &ast::Expr, expected: &Ty) -> HirExpr {
        if self.active_defaults.contains(&expr.span) {
            self.lowerer.emit_error(
                ErrorCode::E4003,
                "A default argument cannot recursively expand itself.",
                expr.span,
                "recursive default argument",
            );
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span: expr.span,
            };
        }
        // Defaults resolve module names, even when a caller shadows them with locals.
        let scopes = std::mem::take(&mut self.scopes);
        let local_consts = std::mem::take(&mut self.local_consts);
        let async_depth = std::mem::take(&mut self.async_depth);
        let in_ensures = std::mem::take(&mut self.in_ensures);
        self.active_defaults.push(expr.span);
        self.push_scope();
        let checked = self.check_expr(expr, Some(expected));
        self.expect_assignable(expected, &checked.ty, checked.span, "default argument");
        self.active_defaults.pop();
        self.scopes = scopes;
        self.local_consts = local_consts;
        self.async_depth = async_depth;
        self.in_ensures = in_ensures;
        checked
    }

    fn check_lambda(
        &mut self,
        params: &[ast::LambdaParam],
        body: &ast::Expr,
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> HirExpr {
        let (exp_params, exp_ret) = match expect_ty {
            Some(Ty::Fn { params, ret }) => (Some(params.as_slice()), Some(ret.as_ref())),
            _ => (None, None),
        };

        self.push_scope();
        let mut hir_params = Vec::with_capacity(params.len());
        let mut param_tys = Vec::with_capacity(params.len());

        for (i, p) in params.iter().enumerate() {
            let ty = if let Some(t) = &p.ty {
                self.lowerer.resolve_type(t)
            } else if let Some(ep) = exp_params.and_then(|ps| ps.get(i)) {
                ep.clone()
            } else {
                Ty::Error
            };
            let local_id = self.add_local(
                p.name.name.clone(),
                p.is_mut,
                ty.clone(),
                p.span,
                BindingOrigin::Param {
                    insert_mut_at: p.ty.as_ref().map_or(p.name.span.start, |t| t.span.start),
                },
            );
            param_tys.push(ty.clone());
            hir_params.push(HirLambdaParam {
                local_id,
                name: p.name.name.clone(),
                is_mut: p.is_mut,
                ty,
                span: p.span,
            });
        }

        let prev_ret = self.return_type.clone();
        if let Some(er) = exp_ret
            && !er.is_error()
        {
            self.return_type = er.clone();
        }
        let checked_body = self.check_expr(body, exp_ret);
        self.return_type = prev_ret;
        self.pop_scope();

        let ret_ty = checked_body.ty.clone();
        HirExpr {
            kind: HirExprKind::Lambda {
                params: hir_params,
                body: Box::new(checked_body),
            },
            ty: Ty::Fn {
                params: param_tys,
                ret: Box::new(ret_ty),
            },
            span,
        }
    }

    fn check_match(
        &mut self,
        scrutinee: &ast::Expr,
        arms: &[ast::MatchArm],
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> HirExpr {
        let checked_scrutinee = self.check_expr(scrutinee, None);
        let scrut_ty = checked_scrutinee.ty.clone();

        let mut hir_arms = Vec::with_capacity(arms.len());
        let mut inferred_ty: Option<Ty> = expect_ty.cloned();

        for arm in arms {
            self.push_scope();
            let pattern = self.check_pattern(&arm.pattern, &scrut_ty);
            let guard = arm.guard.as_ref().map(|g| {
                let checked = self.check_expr(g, Some(&Ty::Bool));
                self.expect_assignable(&Ty::Bool, &checked.ty, checked.span, "match guard");
                checked
            });
            let body = self.check_expr(&arm.body, inferred_ty.as_ref());
            if let Some(exp) = &inferred_ty {
                if *exp != Ty::Unit && body.ty != Ty::Unit && !expr_always_returns(&body) {
                    if let Some(unified) = unify_branch_types(exp, &body.ty) {
                        inferred_ty = Some(unified);
                    } else {
                        self.expect_assignable(exp, &body.ty, body.span, "match arm");
                    }
                }
            } else if !body.ty.is_error() && !expr_always_returns(&body) {
                inferred_ty = Some(body.ty.clone());
            }
            self.pop_scope();

            hir_arms.push(HirMatchArm {
                pattern,
                guard,
                body,
                span: arm.span,
            });
        }

        let ty = inferred_ty.unwrap_or(Ty::Unit);
        for arm in &mut hir_arms {
            refine_branch_ty(&mut arm.body, &ty);
        }

        // Run match exhaustiveness (`E4012` + auto-fix patch) and reachability (`W4013`) checks.
        let mut exhaust_diags = Vec::new();
        check_match_exhaustiveness(
            self.lowerer.source,
            &scrut_ty,
            &ty,
            span,
            &hir_arms,
            |enum_name| self.lowerer.lookup_enum_shape(enum_name),
            &mut exhaust_diags,
        );
        self.lowerer.diagnostics.extend(exhaust_diags);

        HirExpr {
            kind: HirExprKind::Match {
                scrutinee: Box::new(checked_scrutinee),
                arms: hir_arms,
            },
            ty,
            span,
        }
    }

    fn check_pattern(&mut self, pat: &ast::Pattern, expected: &Ty) -> HirPattern {
        match &pat.kind {
            ast::PatternKind::Wildcard => HirPattern {
                kind: HirPatternKind::Wildcard,
                ty: expected.clone(),
                span: pat.span,
            },
            ast::PatternKind::IntLit(v) => {
                let lit_ty = if expected.is_int() {
                    expected.clone()
                } else {
                    Ty::I64
                };
                self.expect_assignable(expected, &lit_ty, pat.span, "integer pattern");
                HirPattern {
                    kind: HirPatternKind::IntLit(v.clone()),
                    ty: lit_ty,
                    span: pat.span,
                }
            }
            ast::PatternKind::FloatLit(v) => {
                let lit_ty = if expected.is_float() {
                    expected.clone()
                } else {
                    Ty::F64
                };
                self.expect_assignable(expected, &lit_ty, pat.span, "float pattern");
                HirPattern {
                    kind: HirPatternKind::FloatLit(v.clone()),
                    ty: lit_ty,
                    span: pat.span,
                }
            }
            ast::PatternKind::StringLit(v) => {
                self.expect_assignable(expected, &Ty::Str, pat.span, "string pattern");
                HirPattern {
                    kind: HirPatternKind::StringLit(v.clone()),
                    ty: Ty::Str,
                    span: pat.span,
                }
            }
            ast::PatternKind::BoolLit(b) => {
                self.expect_assignable(expected, &Ty::Bool, pat.span, "boolean pattern");
                HirPattern {
                    kind: HirPatternKind::BoolLit(*b),
                    ty: Ty::Bool,
                    span: pat.span,
                }
            }
            ast::PatternKind::NoneLit => {
                if !matches!(expected, Ty::Optional(_) | Ty::Error) {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!(
                            "Pattern 'none' only matches optional types ('T?'), found '{expected}'."
                        ),
                        pat.span,
                        format!("expected optional type, found '{expected}'"),
                    );
                }
                HirPattern {
                    kind: HirPatternKind::NoneLit,
                    ty: expected.clone(),
                    span: pat.span,
                }
            }
            ast::PatternKind::Ident(id) => {
                let local_id = self.add_local(
                    id.name.clone(),
                    false,
                    expected.clone(),
                    id.span,
                    BindingOrigin::Let {
                        insert_mut_at: id.span.start,
                    },
                );
                HirPattern {
                    kind: HirPatternKind::Binding(local_id),
                    ty: expected.clone(),
                    span: pat.span,
                }
            }
            ast::PatternKind::Tuple(elems) => {
                let mut lowered = Vec::with_capacity(elems.len());
                match expected {
                    Ty::Tuple(exp_tys) => {
                        if elems.len() != exp_tys.len() {
                            self.lowerer.emit_error(
                                ErrorCode::E4003,
                                format!(
                                    "Tuple pattern has {} element(s), but scrutinee tuple has {}.",
                                    elems.len(),
                                    exp_tys.len()
                                ),
                                pat.span,
                                format!("expected {} tuple pattern element(s)", exp_tys.len()),
                            );
                        }
                        for (i, p) in elems.iter().enumerate() {
                            let ety = exp_tys.get(i).cloned().unwrap_or(Ty::Error);
                            lowered.push(self.check_pattern(p, &ety));
                        }
                    }
                    Ty::Error => {
                        for p in elems {
                            lowered.push(self.check_pattern(p, &Ty::Error));
                        }
                    }
                    other => {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!("Cannot match tuple pattern against type '{other}'."),
                            pat.span,
                            format!("expected tuple type, found '{other}'"),
                        );
                        for p in elems {
                            lowered.push(self.check_pattern(p, &Ty::Error));
                        }
                    }
                }
                HirPattern {
                    kind: HirPatternKind::Tuple(lowered),
                    ty: expected.clone(),
                    span: pat.span,
                }
            }
            ast::PatternKind::Variant { path, args } => {
                // Built-in `Ok(p)`, `Err(p)`, `Some(p)`
                if path.segments.len() == 1
                    && matches!(path.segments[0].name.as_str(), "Ok" | "Err" | "Some")
                {
                    let ctor = path.segments[0].name.as_str();
                    if args.len() != 1 {
                        self.lowerer.emit_error(
                            ErrorCode::E4003,
                            format!(
                                "Pattern '{ctor}(...)' expects 1 sub-pattern, found {}.",
                                args.len()
                            ),
                            pat.span,
                            "expected 1 pattern argument",
                        );
                    }
                    let inner_ty = match (ctor, expected) {
                        ("Ok", Ty::Result { ok, .. }) => ok.as_ref().clone(),
                        ("Err", Ty::Result { err, .. }) => err.as_ref().clone(),
                        ("Some", Ty::Optional(inner)) => inner.as_ref().clone(),
                        (_, Ty::Error) => Ty::Error,
                        _ => {
                            self.lowerer.emit_error(
                                ErrorCode::E4001,
                                format!(
                                    "Pattern '{ctor}(...)' does not match scrutinee type '{expected}'."
                                ),
                                pat.span,
                                format!("incompatible with '{expected}'"),
                            );
                            Ty::Error
                        }
                    };
                    let inner_pat = if let Some(first) = args.first() {
                        self.check_pattern(first, &inner_ty)
                    } else {
                        HirPattern {
                            kind: HirPatternKind::Error,
                            ty: inner_ty,
                            span: pat.span,
                        }
                    };
                    let kind = match ctor {
                        "Ok" => HirPatternKind::Ok(Box::new(inner_pat)),
                        "Err" => HirPatternKind::Err(Box::new(inner_pat)),
                        _ => HirPatternKind::Some(Box::new(inner_pat)),
                    };
                    return HirPattern {
                        kind,
                        ty: expected.clone(),
                        span: pat.span,
                    };
                }

                // Enum variant pattern: `Enum.Variant` / `Enum.Variant(p1, ...)` / `mod.Enum.Variant(...)`
                let Some((enum_id, enum_name, var_name, vkind)) =
                    self.resolve_enum_variant_pattern(path, pat.span)
                else {
                    return HirPattern {
                        kind: HirPatternKind::Error,
                        ty: Ty::Error,
                        span: pat.span,
                    };
                };

                let (enum_ty, subst) = self.enum_instance(&enum_name, Some(expected), false);
                let vkind = vkind.substitute(&subst);
                self.expect_assignable(expected, &enum_ty, pat.span, "enum variant pattern");

                let lowered_args = match vkind {
                    EnumVariantMetaKind::Unit => {
                        if !args.is_empty() {
                            self.lowerer.emit_error(
                                ErrorCode::E4003,
                                format!(
                                    "Unit variant '{enum_name}.{var_name}' takes no pattern arguments."
                                ),
                                pat.span,
                                "unexpected pattern arguments",
                            );
                        }
                        Vec::new()
                    }
                    EnumVariantMetaKind::Tuple(param_tys) => {
                        if args.len() != param_tys.len() {
                            self.lowerer.emit_error(
                                ErrorCode::E4003,
                                format!(
                                    "Variant '{enum_name}.{var_name}' expects {} pattern argument(s), found {}.",
                                    param_tys.len(),
                                    args.len()
                                ),
                                pat.span,
                                format!("expected {} pattern argument(s)", param_tys.len()),
                            );
                        }
                        args.iter()
                            .enumerate()
                            .map(|(i, p)| {
                                let pty = param_tys.get(i).cloned().unwrap_or(Ty::Error);
                                self.check_pattern(p, &pty)
                            })
                            .collect()
                    }
                    EnumVariantMetaKind::Struct(_) => {
                        self.lowerer.emit_error(
                            ErrorCode::E4001,
                            format!(
                                "Struct variant '{enum_name}.{var_name}' must be matched with '{{ ... }}' field patterns."
                            ),
                            pat.span,
                            "expected '{ field, ... }' pattern",
                        );
                        Vec::new()
                    }
                };

                HirPattern {
                    kind: HirPatternKind::EnumVariant {
                        enum_id,
                        enum_name,
                        variant: var_name,
                        args: lowered_args,
                    },
                    ty: enum_ty,
                    span: pat.span,
                }
            }
            ast::PatternKind::Struct { path, fields } => {
                let Some((enum_id, enum_name, var_name, vkind)) =
                    self.resolve_enum_variant_pattern(path, pat.span)
                else {
                    return HirPattern {
                        kind: HirPatternKind::Error,
                        ty: Ty::Error,
                        span: pat.span,
                    };
                };

                let (enum_ty, subst) = self.enum_instance(&enum_name, Some(expected), false);
                let vkind = vkind.substitute(&subst);
                self.expect_assignable(expected, &enum_ty, pat.span, "struct variant pattern");

                let EnumVariantMetaKind::Struct(sfields) = vkind else {
                    self.lowerer.emit_error(
                        ErrorCode::E4001,
                        format!("Variant '{enum_name}.{var_name}' is not a struct variant."),
                        pat.span,
                        "expected tuple or unit variant pattern",
                    );
                    return HirPattern {
                        kind: HirPatternKind::Error,
                        ty: enum_ty,
                        span: pat.span,
                    };
                };

                let mut lowered_fields = Vec::with_capacity(fields.len());
                for fp in fields {
                    let fty = if let Some(fmeta) = sfields.iter().find(|f| f.name == fp.name.name) {
                        fmeta.ty.clone()
                    } else {
                        self.lowerer.emit_error(
                            ErrorCode::E4008,
                            format!(
                                "Unknown field '{}' on variant '{enum_name}.{var_name}'.",
                                fp.name.name
                            ),
                            fp.name.span,
                            format!("no field '{}' on variant '{}'", fp.name.name, var_name),
                        );
                        Ty::Error
                    };
                    let sub_pat = if let Some(inner) = &fp.pattern {
                        self.check_pattern(inner, &fty)
                    } else {
                        let local_id = self.add_local(
                            fp.name.name.clone(),
                            false,
                            fty.clone(),
                            fp.name.span,
                            BindingOrigin::Let {
                                insert_mut_at: fp.name.span.start,
                            },
                        );
                        HirPattern {
                            kind: HirPatternKind::Binding(local_id),
                            ty: fty,
                            span: fp.name.span,
                        }
                    };
                    lowered_fields.push((fp.name.name.clone(), sub_pat));
                }

                HirPattern {
                    kind: HirPatternKind::StructVariant {
                        enum_id,
                        enum_name,
                        variant: var_name,
                        fields: lowered_fields,
                    },
                    ty: enum_ty,
                    span: pat.span,
                }
            }
            ast::PatternKind::Error => HirPattern {
                kind: HirPatternKind::Error,
                ty: Ty::Error,
                span: pat.span,
            },
        }
    }

    /// The generic parameters of enum `name`: a local enum or an imported `mod.Enum`.
    fn enum_generic_params(&self, name: &str) -> Vec<String> {
        if let Some(&id) = self.lowerer.enum_map.get(name) {
            return self.lowerer.enums[id.0].generic_params.clone();
        }
        if let Some((mod_path, enum_name)) = name.rsplit_once('.')
            && let Some(export) = self.lowerer.registry.and_then(|r| r.get(mod_path))
            && let Some((_, he)) = export.enums.get(enum_name)
        {
            return he.generic_params.clone();
        }
        Vec::new()
    }

    /// The instance of enum `name` that `expected` names (`Maybe<i64>` for `Maybe`), with the
    /// binding of each generic parameter. A parameter `expected` leaves open stays a
    /// placeholder named after it when `open_as_param`, for constructor arguments to bind
    /// (see `check_enum_constructor_call`), and is `Ty::Error` otherwise.
    fn enum_instance(
        &self,
        name: &str,
        expected: Option<&Ty>,
        open_as_param: bool,
    ) -> (Ty, HashMap<String, Ty>) {
        let generics = self.enum_generic_params(name);
        let expected = match expected {
            Some(Ty::Optional(inner)) => Some(inner.as_ref()),
            other => other,
        };
        let args: Vec<Ty> = match expected {
            Some(Ty::Named { name: n, args }) if n == name && args.len() == generics.len() => {
                args.clone()
            }
            _ => generics
                .iter()
                .map(|g| {
                    if open_as_param {
                        Ty::Named {
                            name: g.clone(),
                            args: Vec::new(),
                        }
                    } else {
                        Ty::Error
                    }
                })
                .collect(),
        };
        let subst = generics.into_iter().zip(args.iter().cloned()).collect();
        (
            Ty::Named {
                name: name.to_string(),
                args,
            },
            subst,
        )
    }

    /// `Maybe.Just(5)`: a tuple-variant constructor of a generic enum. Its arguments bind the
    /// enum's type parameters, after those of the expected type (`let m: Maybe<i64> = …`), so
    /// the value has type `Maybe<i64>` rather than the bare `Maybe`.
    fn check_enum_constructor_call(
        &mut self,
        mut callee: HirExpr,
        enum_name: &str,
        params: &[Ty],
        args: &[ast::Expr],
        expect_ty: Option<&Ty>,
        span: ByteSpan,
    ) -> HirExpr {
        let generics = self.enum_generic_params(enum_name);
        let mut bindings = self.seed_generic_args(enum_name, &generics, &[], expect_ty, span);
        if args.len() != params.len() {
            self.lowerer.emit_error(
                ErrorCode::E4003,
                format!(
                    "Expected {} argument(s), found {}.",
                    params.len(),
                    args.len()
                ),
                span,
                format!("expected {} argument(s)", params.len()),
            );
        }
        let mut lowered = Vec::with_capacity(args.len());
        for (i, arg) in args.iter().enumerate() {
            let Some(param) = params.get(i) else {
                lowered.push(self.check_expr(arg, None));
                continue;
            };
            let hint = param.substitute(&bindings);
            let open = hint
                .named_type_name()
                .is_some_and(|n| generics.iter().any(|g| g == n));
            let checked = self.check_expr(arg, (!open).then_some(&hint));
            Ty::infer_generic_bindings(param, &checked.ty, &generics, &mut bindings);
            self.expect_assignable(
                &param.substitute(&bindings),
                &checked.ty,
                checked.span,
                "call argument",
            );
            lowered.push(checked);
        }
        let ret_args: Vec<Ty> = generics
            .iter()
            .map(|g| bindings.get(g).cloned().unwrap_or(Ty::Error))
            .collect();
        let instance: HashMap<String, Ty> = generics
            .iter()
            .cloned()
            .zip(ret_args.iter().cloned())
            .collect();
        let ret = Ty::Named {
            name: enum_name.to_string(),
            args: ret_args,
        };
        callee.ty = Ty::Fn {
            params: params.iter().map(|p| p.substitute(&instance)).collect(),
            ret: Box::new(ret.clone()),
        };
        HirExpr {
            kind: HirExprKind::Call {
                callee: HirCallee::Dynamic(Box::new(callee)),
                args: lowered,
            },
            ty: ret,
            span,
        }
    }

    fn resolve_enum_variant_pattern(
        &mut self,
        path: &ast::Path,
        span: ByteSpan,
    ) -> Option<(Option<EnumId>, String, String, EnumVariantMetaKind)> {
        match path.segments.as_slice() {
            [enum_seg, var_seg] => {
                let Some(&eid) = self.lowerer.enum_map.get(&enum_seg.name) else {
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined enum '{}' in pattern.", enum_seg.name),
                        enum_seg.span,
                        format!("enum '{}' is not defined", enum_seg.name),
                    );
                    return None;
                };
                let emeta = self.lowerer.enums[eid.0].clone();
                self.lowerer
                    .record_definition(enum_seg.span, None, emeta.span);
                let Some(vmeta) = emeta.variants.iter().find(|v| v.name == var_seg.name) else {
                    self.lowerer.emit_error(
                        ErrorCode::E4008,
                        format!(
                            "Unknown variant '{}' on enum '{}'.",
                            var_seg.name, emeta.name
                        ),
                        var_seg.span,
                        format!("no variant '{}' on enum '{}'", var_seg.name, emeta.name),
                    );
                    return None;
                };
                self.lowerer
                    .record_definition(var_seg.span, None, vmeta.span);
                Some((
                    Some(eid),
                    emeta.name,
                    vmeta.name.clone(),
                    vmeta.kind.clone(),
                ))
            }
            [mod_seg, enum_seg, var_seg] => {
                let Some((mod_path, _)) = self.lowerer.import_aliases.get(&mod_seg.name).cloned()
                else {
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined module alias '{}' in pattern.", mod_seg.name),
                        mod_seg.span,
                        "module is not imported",
                    );
                    return None;
                };
                let Some(export) = self.lowerer.registry.and_then(|r| r.get(&mod_path)) else {
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined module '{mod_path}' in pattern."),
                        mod_seg.span,
                        "module not found",
                    );
                    return None;
                };
                let Some((is_pub, he)) = export.enums.get(&enum_seg.name).cloned() else {
                    self.lowerer.emit_error(
                        ErrorCode::E4002,
                        format!("Undefined enum '{}' in module '{mod_path}'.", enum_seg.name),
                        enum_seg.span,
                        format!("module '{mod_path}' has no enum '{}'", enum_seg.name),
                    );
                    return None;
                };
                self.lowerer
                    .record_definition(mod_seg.span, Some(&mod_path), ByteSpan::default());
                if !is_pub {
                    self.lowerer.emit_error(
                        ErrorCode::E4011,
                        format!(
                            "Enum '{}' from module '{}' is private; mark it 'pub enum' to match it here.",
                            enum_seg.name, mod_path
                        ),
                        enum_seg.span,
                        "private enum cannot be accessed outside its module",
                    );
                } else {
                    self.lowerer
                        .record_definition(enum_seg.span, Some(&mod_path), he.span);
                }
                let Some(vmeta) = he.variants.iter().find(|v| v.name == var_seg.name) else {
                    self.lowerer.emit_error(
                        ErrorCode::E4008,
                        format!(
                            "Unknown variant '{}' on enum '{mod_path}.{}'.",
                            var_seg.name, he.name
                        ),
                        var_seg.span,
                        format!("no variant '{}' on enum '{}'", var_seg.name, he.name),
                    );
                    return None;
                };
                if is_pub {
                    self.lowerer
                        .record_definition(var_seg.span, Some(&mod_path), vmeta.span);
                }
                let kind = match &vmeta.kind {
                    HirEnumVariantKind::Unit => EnumVariantMetaKind::Unit,
                    HirEnumVariantKind::Tuple(tys) => EnumVariantMetaKind::Tuple(tys.clone()),
                    HirEnumVariantKind::Struct(fields) => EnumVariantMetaKind::Struct(
                        fields
                            .iter()
                            .map(|f| StructFieldMeta {
                                name: f.name.clone(),
                                ty: f.ty.clone(),
                                has_default: f.default.is_some(),
                                span: f.span,
                            })
                            .collect(),
                    ),
                };
                Some((
                    None,
                    format!("{mod_path}.{}", he.name),
                    vmeta.name.clone(),
                    kind,
                ))
            }
            _ => {
                self.lowerer.emit_error(
                    ErrorCode::E4002,
                    "Unsupported variant pattern path.",
                    span,
                    "expected 'Enum.Variant' or 'module.Enum.Variant'",
                );
                None
            }
        }
    }
}

fn block_always_returns(block: &HirBlock) -> bool {
    for stmt in &block.stmts {
        match stmt {
            HirStmt::Return { .. } => return true,
            HirStmt::Expr(e) if expr_always_returns(e) => return true,
            _ => {}
        }
    }
    block.tail_expr.as_deref().is_some_and(expr_always_returns)
}

fn expr_always_returns(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::If {
            then_branch,
            else_branch: Some(el),
            ..
        } => block_always_returns(then_branch) && expr_always_returns(el),
        HirExprKind::Match { arms, .. } => {
            !arms.is_empty() && arms.iter().all(|a| expr_always_returns(&a.body))
        }
        HirExprKind::Block(b) => block_always_returns(b),
        // `std.process.exit` ends the process.
        HirExprKind::Call {
            callee: HirCallee::ImportedFunction { module, name, .. },
            ..
        } => module == "std.process" && name == "exit",
        _ => false,
    }
}

/// The names an irrefutable `let` pattern binds, each with the part of `source` it takes
/// (`tmp.1.0` for `b` in `(a, (b, _))`). The span of the first part that may not match goes to
/// `refutable`.
fn collect_let_bindings(
    pat: &HirPattern,
    source: HirExpr,
    bindings: &mut Vec<(LocalId, HirExpr)>,
    refutable: &mut Option<ByteSpan>,
) {
    match &pat.kind {
        HirPatternKind::Wildcard | HirPatternKind::Error => {}
        HirPatternKind::Binding(id) => bindings.push((*id, source)),
        HirPatternKind::Tuple(elems) => {
            let elem_tys = match &source.ty {
                Ty::Tuple(tys) => tys.clone(),
                _ => Vec::new(),
            };
            for (i, elem) in elems.iter().enumerate() {
                let field = HirExpr {
                    kind: HirExprKind::Field {
                        base: Box::new(source.clone()),
                        field: i.to_string(),
                        field_span: elem.span,
                    },
                    ty: elem_tys.get(i).cloned().unwrap_or(Ty::Error),
                    span: elem.span,
                };
                collect_let_bindings(elem, field, bindings, refutable);
            }
        }
        _ => {
            refutable.get_or_insert(pat.span);
        }
    }
}

/// Whether `==` and `!=` compare values of `ty` rather than heap addresses.
///
/// Code generation supports value equality on scalars, `str`, flat lists of scalars/`str`,
/// `Option<T>` and `Result<T, E>` (recursively). Structs, enums, non-empty tuples, maps,
/// closures and nested containers do not have per-type equality helpers, so HIR rejects them
/// (comparisons against `none` are handled separately in `check_binary`).
fn supports_value_eq(ty: &Ty) -> bool {
    match ty {
        Ty::Error
        | Ty::I8
        | Ty::I16
        | Ty::I32
        | Ty::I64
        | Ty::U8
        | Ty::U16
        | Ty::U32
        | Ty::U64
        | Ty::F32
        | Ty::F64
        | Ty::Bool
        | Ty::Str
        | Ty::Unit => true,
        Ty::Tuple(elems) => elems.is_empty(),
        Ty::Optional(inner) => supports_value_eq(inner),
        Ty::Result { ok, err } => supports_value_eq(ok) && supports_value_eq(err),
        Ty::List(elem) => is_flat_eq_elem(elem),
        Ty::Named { name, .. } => {
            std_sys::is_time_scalar(ty) || name == "std.arena.Id" || ffi::is_ffi_ptr(ty)
        }
        Ty::Map { .. } | Ty::Fn { .. } => false,
    }
}

/// Element types that `avocet_list_eq` compares by value (8-byte scalars, `str`, `f64`, `f32`).
fn is_flat_eq_elem(ty: &Ty) -> bool {
    match ty {
        Ty::Error
        | Ty::I8
        | Ty::I16
        | Ty::I32
        | Ty::I64
        | Ty::U8
        | Ty::U16
        | Ty::U32
        | Ty::U64
        | Ty::F32
        | Ty::F64
        | Ty::Bool
        | Ty::Str
        | Ty::Unit => true,
        Ty::Tuple(elems) => elems.is_empty(),
        Ty::Named { name, .. } => {
            std_sys::is_time_scalar(ty) || name == "std.arena.Id" || ffi::is_ffi_ptr(ty)
        }
        // Niche optionals (`ffi.Ptr<T>?`, `std.arena.Id<T>?`) are stored inline as one 8-byte word.
        Ty::Optional(inner) => {
            matches!(inner.as_ref(), Ty::Named { name, .. } if name == "std.arena.Id")
                || ffi::is_ffi_ptr(inner)
        }
        Ty::List(_) | Ty::Map { .. } | Ty::Result { .. } | Ty::Fn { .. } => false,
    }
}

/// Gives a branch of an `if`/`match` the type the branches unified to. `Ok(1)` alone is
/// `Result<i64, ?>`; once the other branch supplies the error type, the constructor, its block
/// and the temporaries lowered from them carry the full `Result<i64, str>`, so code generation
/// allocates and releases one layout.
fn refine_branch_ty(expr: &mut HirExpr, ty: &Ty) {
    if expr.ty == *ty
        || expr.ty.is_error()
        || *ty == Ty::Unit
        || unify_branch_types(&expr.ty, ty).as_ref() != Some(ty)
    {
        return;
    }
    expr.ty = ty.clone();
    match &mut expr.kind {
        HirExprKind::Block(block) => refine_block_ty(block, ty),
        HirExprKind::If {
            then_branch,
            else_branch: Some(else_branch),
            ..
        } => {
            refine_block_ty(then_branch, ty);
            refine_branch_ty(else_branch, ty);
        }
        HirExprKind::Match { arms, .. } => {
            for arm in arms {
                refine_branch_ty(&mut arm.body, ty);
            }
        }
        _ => {}
    }
}

fn refine_block_ty(block: &mut HirBlock, ty: &Ty) {
    if let Some(tail) = block.tail_expr.as_deref_mut() {
        refine_branch_ty(tail, ty);
        if block.ty == tail.ty || unify_branch_types(&block.ty, ty).as_ref() == Some(ty) {
            block.ty = tail.ty.clone();
        }
    }
}
