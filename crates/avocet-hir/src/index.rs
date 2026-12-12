//! HIR Symbol Index, Call Graph Extractor, and Token-Budgeted Context Slicer (Week 33).
//!
//! Powers:
//! - MCP `avocet_query_symbol`: exact/fuzzy lookup of signatures, contracts, invariants,
//!   fields/variants/methods, usage examples, and transitive related symbols.
//! - MCP `avocet_slice_context`: call-graph & type-dependency BFS extracting the minimal
//!   compressed code context for editing a target symbol within a strict `max_tokens` budget.
//! - Shared foundation for `avocet://project/api-index` (Week 34) and `avocet-lsp` (Week 35).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use avocet_diag::{ByteSpan, SourceFile};
use serde::{Deserialize, Serialize};

use crate::hir::{
    FnSig, HirBlock, HirCallee, HirConst, HirEnum, HirEnumVariantKind, HirExpr, HirExprKind, HirFn,
    HirPattern, HirPatternKind, HirProgram, HirStmt, HirStringPart, HirStruct, HirTrait,
};
use crate::ty::Ty;

/// Kind of indexed Avocet symbol.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Struct,
    Enum,
    Trait,
    Const,
}

/// Kind of dependency edge in the call/type dependency graph.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepEdgeKind {
    Calls,
    UsesType,
    UsesConst,
}

/// A struct field, enum variant, or trait/impl method belonging to a parent symbol.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolMember {
    pub kind: String,
    pub name: String,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<String>,
}

/// An import mapping `use <path> [as <alias>]` extracted from a module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedImport {
    pub path: String,
    pub alias: String,
}

/// A single indexed symbol declaration within a module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedSymbol {
    pub kind: SymbolKind,
    pub name: String,
    pub qualified_name: String,
    pub module: String,
    pub file: String,
    pub line: usize,
    pub end_line: usize,
    pub is_pub: bool,
    pub signature: String,
    pub compact_decl: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invariants: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<SymbolMember>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usage_examples: Vec<String>,
    /// Direct function/method calls made by this symbol (qualified or short targets).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_calls: Vec<String>,
    /// Named user types referenced in signatures, fields, contracts, or body.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub referenced_types: Vec<String>,
    /// Named constants referenced in contracts or body.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub referenced_consts: Vec<String>,
    /// Exact source text of this declaration (used when this symbol is the slice target).
    #[serde(skip_serializing)]
    pub source_text: String,
    /// Byte span in `file`.
    #[serde(skip_serializing)]
    pub span: ByteSpan,
    /// Whether this entry comes from the built-in `std.*` catalog rather than a workspace file.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_builtin_std: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A recorded call/reference snippet found inside a test or function body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSite {
    pub target: String,
    pub snippet: String,
    pub file: String,
    pub line: usize,
    pub from_test: bool,
}

/// Per-file memoizable symbol index (cheap to cache via `salsa::tracked`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleIndex {
    pub module_name: String,
    pub file: String,
    pub imports: Vec<IndexedImport>,
    pub symbols: Vec<IndexedSymbol>,
    pub usage_sites: Vec<UsageSite>,
}

/// Derives a canonical Avocet dot-separated module name from a source file path.
///
/// Examples:
/// - `"src/bank/account.avo"` -> `"bank.account"`
/// - `"stdlib/std/arena.avo"` -> `"std.arena"`
/// - `"virtual/math.avo"` -> `"math"`
/// - `"bank_ok.avo"` -> `"bank_ok"`
pub fn module_name_from_path(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let stripped = norm.strip_suffix(".avo").unwrap_or(&norm);
    let mut parts: Vec<&str> = stripped
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();

    // If an absolute or workspace path contains a standard source root (`src` / `stdlib` /
    // `virtual` / `modules`), strip everything up to and including the last such root so
    // `D:/proj/src/bank/account.avo` and `/workspace/src/domain.avo` resolve to
    // `bank.account` and `domain`.
    if let Some(root_pos) = parts
        .iter()
        .rposition(|&p| matches!(p, "src" | "stdlib" | "virtual" | "lib"))
        && root_pos + 1 < parts.len()
    {
        parts = parts[root_pos + 1..].to_vec();
    } else if norm.starts_with('/') || parts.first().is_some_and(|p| p.ends_with(':')) {
        // Absolute path without a `src/` root (e.g. temp file `C:/Temp/demo.avo`): use file stem.
        if let Some(last) = parts.last().copied() {
            parts = vec![last];
        }
    } else {
        while parts.len() > 1 && matches!(parts[0], "packages" | "crates") {
            parts.remove(0);
        }
    }

    // Drop trailing `/mod`, `/lib`, or `/main` when nested under a named directory
    if parts.len() > 1 && matches!(parts.last(), Some(&"mod" | &"lib" | &"main")) {
        parts.pop();
    }

    if parts.is_empty() {
        "main".to_string()
    } else {
        parts.join(".")
    }
}

/// Builds a [`ModuleIndex`] for a single source file and its lowered [`HirProgram`].
pub fn build_module_index(source: &SourceFile, hir: &HirProgram) -> ModuleIndex {
    let file = source.name().replace('\\', "/");
    let module_name = module_name_from_path(&file);

    let mut alias_to_module: HashMap<String, String> = HashMap::new();
    let mut imports = Vec::with_capacity(hir.imports.len());
    for imp in &hir.imports {
        let path = imp.path.join(".");
        alias_to_module.insert(imp.alias.clone(), path.clone());
        imports.push(IndexedImport {
            path,
            alias: imp.alias.clone(),
        });
    }

    let fn_names: Vec<String> = hir.functions.iter().map(|f| f.sig.name.clone()).collect();
    let struct_names: Vec<String> = hir.structs.iter().map(|s| s.name.clone()).collect();
    let enum_names: Vec<String> = hir.enums.iter().map(|e| e.name.clone()).collect();

    // Collect impl methods grouped by target type name so structs/enums report their methods.
    let mut methods_by_target: HashMap<String, Vec<SymbolMember>> = HashMap::new();
    let mut method_symbols: Vec<IndexedSymbol> = Vec::new();
    let mut usage_sites: Vec<UsageSite> = Vec::new();

    for imp in &hir.impls {
        let target_name = type_base_name(&imp.target_type);
        for method in &imp.methods {
            let sig_text = method.sig.format_signature();
            methods_by_target
                .entry(target_name.clone())
                .or_default()
                .push(SymbolMember {
                    kind: if imp.trait_name.is_some() {
                        "trait_method".to_string()
                    } else {
                        "method".to_string()
                    },
                    name: method.sig.name.clone(),
                    signature: sig_text.clone(),
                    contracts: method.sig.contract_texts.clone(),
                });

            let sym = index_fn(
                source,
                &file,
                &module_name,
                method,
                Some(&target_name),
                &fn_names,
                &struct_names,
                &enum_names,
                &alias_to_module,
                &mut usage_sites,
            );
            method_symbols.push(sym);
        }
    }

    let mut symbols: Vec<IndexedSymbol> = Vec::with_capacity(
        hir.consts.len()
            + hir.structs.len()
            + hir.enums.len()
            + hir.traits.len()
            + hir.functions.len()
            + method_symbols.len(),
    );

    // 1. Constants
    for c in &hir.consts {
        symbols.push(index_const(
            source,
            &file,
            &module_name,
            c,
            &fn_names,
            &struct_names,
            &enum_names,
            &alias_to_module,
        ));
    }

    // 2. Structs
    for s in &hir.structs {
        let extra_methods = methods_by_target.remove(&s.name).unwrap_or_default();
        symbols.push(index_struct(
            source,
            &file,
            &module_name,
            s,
            extra_methods,
            &fn_names,
            &struct_names,
            &enum_names,
            &alias_to_module,
        ));
    }

    // 3. Enums
    for e in &hir.enums {
        let extra_methods = methods_by_target.remove(&e.name).unwrap_or_default();
        symbols.push(index_enum(source, &file, &module_name, e, extra_methods));
    }

    // 4. Traits
    for t in &hir.traits {
        symbols.push(index_trait(source, &file, &module_name, t));
    }

    // 5. Functions
    for f in &hir.functions {
        symbols.push(index_fn(
            source,
            &file,
            &module_name,
            f,
            None,
            &fn_names,
            &struct_names,
            &enum_names,
            &alias_to_module,
            &mut usage_sites,
        ));
    }

    // 6. Impl methods
    symbols.extend(method_symbols);

    // 7. Collect usage examples from inline `test` blocks (preferred!)
    for test in &hir.tests {
        let mut collector = ExprCollector {
            source,
            file: &file,
            module_name: &module_name,
            fn_names: &fn_names,
            struct_names: &struct_names,
            enum_names: &enum_names,
            alias_to_module: &alias_to_module,
            calls: BTreeSet::new(),
            types: BTreeSet::new(),
            consts: BTreeSet::new(),
            usages: &mut usage_sites,
            record_usages: true,
            in_test: true,
        };
        collector.visit_block(&test.body);
    }

    // Attach up to 3 best local usage examples per symbol (test usages first, then body usages,
    // then a synthesized canonical snippet if none found).
    attach_local_usage_examples(&mut symbols, &usage_sites);

    ModuleIndex {
        module_name,
        file,
        imports,
        symbols,
        usage_sites,
    }
}

#[allow(clippy::too_many_arguments)]
fn index_const(
    source: &SourceFile,
    file: &str,
    module_name: &str,
    c: &HirConst,
    fn_names: &[String],
    struct_names: &[String],
    enum_names: &[String],
    alias_to_module: &HashMap<String, String>,
) -> IndexedSymbol {
    let vis = if c.is_pub { "pub " } else { "" };
    let val_raw = source.slice(c.value.span).trim();
    let val_preview = if val_raw.is_empty() || val_raw.contains('\n') {
        "...".to_string()
    } else {
        val_raw.to_string()
    };
    let signature = format!("{vis}const {}: {} = {val_preview}", c.name, c.ty);
    let (line, end_line) = span_lines(source, c.span);

    let mut dummy_usages = Vec::new();
    let mut collector = ExprCollector {
        source,
        file,
        module_name,
        fn_names,
        struct_names,
        enum_names,
        alias_to_module,
        calls: BTreeSet::new(),
        types: BTreeSet::new(),
        consts: BTreeSet::new(),
        usages: &mut dummy_usages,
        record_usages: false,
        in_test: false,
    };
    collect_named_types(&c.ty, &mut collector.types);
    collector.visit_expr(&c.value);

    let qualified_name = qualify(module_name, &c.name);
    let source_text = extract_item_source(source, c.span, &signature);

    IndexedSymbol {
        kind: SymbolKind::Const,
        name: c.name.clone(),
        qualified_name,
        module: module_name.to_string(),
        file: file.to_string(),
        line,
        end_line,
        is_pub: c.is_pub,
        signature: signature.clone(),
        compact_decl: signature,
        contracts: Vec::new(),
        invariants: Vec::new(),
        members: Vec::new(),
        usage_examples: Vec::new(),
        direct_calls: collector.calls.into_iter().collect(),
        referenced_types: collector.types.into_iter().collect(),
        referenced_consts: collector.consts.into_iter().collect(),
        source_text,
        span: c.span,
        is_builtin_std: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn index_struct(
    source: &SourceFile,
    file: &str,
    module_name: &str,
    s: &HirStruct,
    methods: Vec<SymbolMember>,
    fn_names: &[String],
    struct_names: &[String],
    enum_names: &[String],
    alias_to_module: &HashMap<String, String>,
) -> IndexedSymbol {
    let vis = if s.is_pub { "pub " } else { "" };
    let generics = format_generic_params(&s.generic_params);
    let signature = format!("{vis}struct {}{generics}", s.name);
    let (line, end_line) = span_lines(source, s.span);

    let mut dummy_usages = Vec::new();
    let mut collector = ExprCollector {
        source,
        file,
        module_name,
        fn_names,
        struct_names,
        enum_names,
        alias_to_module,
        calls: BTreeSet::new(),
        types: BTreeSet::new(),
        consts: BTreeSet::new(),
        usages: &mut dummy_usages,
        record_usages: false,
        in_test: false,
    };

    let mut members = Vec::with_capacity(s.fields.len() + methods.len());
    let mut compact_lines = Vec::new();
    compact_lines.push(format!("{signature} {{"));

    for f in &s.fields {
        collect_named_types(&f.ty, &mut collector.types);
        let fvis = if f.is_pub { "pub " } else { "" };
        let default_suffix = if let Some(def) = &f.default {
            collector.visit_expr(def);
            let raw = source.slice(def.span).trim();
            if raw.is_empty() || raw.contains('\n') {
                " = ...".to_string()
            } else {
                format!(" = {raw}")
            }
        } else {
            String::new()
        };
        let field_sig = format!("{fvis}{}: {}{default_suffix}", f.name, f.ty);
        compact_lines.push(format!("    {field_sig}"));
        members.push(SymbolMember {
            kind: "field".to_string(),
            name: f.name.clone(),
            signature: field_sig,
            contracts: Vec::new(),
        });
    }

    let mut invariants = Vec::with_capacity(s.invariants.len());
    for inv in &s.invariants {
        collector.visit_expr(&inv.condition);
        let text = normalize_clause("invariant", &inv.raw_text);
        compact_lines.push(format!("    {text}"));
        invariants.push(text);
    }
    compact_lines.push("}".to_string());

    // Remove self-reference & own generic params from referenced_types
    collector.types.remove(&s.name);
    for g in &s.generic_params {
        collector.types.remove(g);
    }

    members.extend(methods);
    let compact_decl = compact_lines.join("\n");
    let source_text = extract_item_source(source, s.span, &compact_decl);

    IndexedSymbol {
        kind: SymbolKind::Struct,
        name: s.name.clone(),
        qualified_name: qualify(module_name, &s.name),
        module: module_name.to_string(),
        file: file.to_string(),
        line,
        end_line,
        is_pub: s.is_pub,
        signature,
        compact_decl,
        contracts: Vec::new(),
        invariants,
        members,
        usage_examples: Vec::new(),
        direct_calls: collector.calls.into_iter().collect(),
        referenced_types: collector.types.into_iter().collect(),
        referenced_consts: collector.consts.into_iter().collect(),
        source_text,
        span: s.span,
        is_builtin_std: false,
    }
}

fn index_enum(
    source: &SourceFile,
    file: &str,
    module_name: &str,
    e: &HirEnum,
    methods: Vec<SymbolMember>,
) -> IndexedSymbol {
    let vis = if e.is_pub { "pub " } else { "" };
    let generics = format_generic_params(&e.generic_params);
    let signature = format!("{vis}enum {}{generics}", e.name);
    let (line, end_line) = span_lines(source, e.span);

    let mut types = BTreeSet::new();
    let mut members = Vec::with_capacity(e.variants.len() + methods.len());
    let mut compact_lines = Vec::new();
    compact_lines.push(format!("{signature} {{"));

    for v in &e.variants {
        let v_sig = match &v.kind {
            HirEnumVariantKind::Unit => v.name.clone(),
            HirEnumVariantKind::Tuple(tys) => {
                for t in tys {
                    collect_named_types(t, &mut types);
                }
                let inner = tys
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}({inner})", v.name)
            }
            HirEnumVariantKind::Struct(fields) => {
                let inner = fields
                    .iter()
                    .map(|f| {
                        collect_named_types(&f.ty, &mut types);
                        format!("{}: {}", f.name, f.ty)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{} {{ {inner} }}", v.name)
            }
        };
        compact_lines.push(format!("    {v_sig}"));
        members.push(SymbolMember {
            kind: "variant".to_string(),
            name: v.name.clone(),
            signature: v_sig,
            contracts: Vec::new(),
        });
    }
    compact_lines.push("}".to_string());

    types.remove(&e.name);
    for g in &e.generic_params {
        types.remove(g);
    }

    members.extend(methods);
    let compact_decl = compact_lines.join("\n");
    let source_text = extract_item_source(source, e.span, &compact_decl);

    IndexedSymbol {
        kind: SymbolKind::Enum,
        name: e.name.clone(),
        qualified_name: qualify(module_name, &e.name),
        module: module_name.to_string(),
        file: file.to_string(),
        line,
        end_line,
        is_pub: e.is_pub,
        signature,
        compact_decl,
        contracts: Vec::new(),
        invariants: Vec::new(),
        members,
        usage_examples: Vec::new(),
        direct_calls: Vec::new(),
        referenced_types: types.into_iter().collect(),
        referenced_consts: Vec::new(),
        source_text,
        span: e.span,
        is_builtin_std: false,
    }
}

fn index_trait(source: &SourceFile, file: &str, module_name: &str, t: &HirTrait) -> IndexedSymbol {
    let vis = if t.is_pub { "pub " } else { "" };
    let generics = format_generic_params(&t.generic_params);
    let signature = format!("{vis}trait {}{generics}", t.name);
    let (line, end_line) = span_lines(source, t.span);

    let mut types = BTreeSet::new();
    let mut members = Vec::with_capacity(t.methods.len());
    let mut compact_lines = Vec::new();
    compact_lines.push(format!("{signature} {{"));

    for m in &t.methods {
        collect_fn_sig_types(m, &mut types);
        let msig = m.format_signature();
        compact_lines.push(format!("    {msig}"));
        for c in &m.contract_texts {
            compact_lines.push(format!("        {c}"));
        }
        members.push(SymbolMember {
            kind: "method".to_string(),
            name: m.name.clone(),
            signature: msig,
            contracts: m.contract_texts.clone(),
        });
    }
    compact_lines.push("}".to_string());

    types.remove(&t.name);
    types.remove("Self");
    for g in &t.generic_params {
        types.remove(g);
    }

    let compact_decl = compact_lines.join("\n");
    let source_text = extract_item_source(source, t.span, &compact_decl);

    IndexedSymbol {
        kind: SymbolKind::Trait,
        name: t.name.clone(),
        qualified_name: qualify(module_name, &t.name),
        module: module_name.to_string(),
        file: file.to_string(),
        line,
        end_line,
        is_pub: t.is_pub,
        signature,
        compact_decl,
        contracts: Vec::new(),
        invariants: Vec::new(),
        members,
        usage_examples: Vec::new(),
        direct_calls: Vec::new(),
        referenced_types: types.into_iter().collect(),
        referenced_consts: Vec::new(),
        source_text,
        span: t.span,
        is_builtin_std: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn index_fn(
    source: &SourceFile,
    file: &str,
    module_name: &str,
    f: &HirFn,
    owner_type: Option<&str>,
    fn_names: &[String],
    struct_names: &[String],
    enum_names: &[String],
    alias_to_module: &HashMap<String, String>,
    usage_sites: &mut Vec<UsageSite>,
) -> IndexedSymbol {
    let sig_text = f.sig.format_signature();
    let (short_name, kind, signature) = if let Some(owner) = owner_type {
        (
            format!("{owner}.{}", f.sig.name),
            SymbolKind::Method,
            format!("impl {owner} {{ {sig_text} }}"),
        )
    } else {
        (f.sig.name.clone(), SymbolKind::Function, sig_text.clone())
    };
    let (line, end_line) = span_lines(source, f.sig.span);

    let mut compact_lines = Vec::new();
    if let Some(owner) = owner_type {
        compact_lines.push(format!("// method on {owner}"));
    }
    compact_lines.push(sig_text);
    for c in &f.sig.contract_texts {
        compact_lines.push(format!("    {c}"));
    }
    let compact_decl = compact_lines.join("\n");

    let mut collector = ExprCollector {
        source,
        file,
        module_name,
        fn_names,
        struct_names,
        enum_names,
        alias_to_module,
        calls: BTreeSet::new(),
        types: BTreeSet::new(),
        consts: BTreeSet::new(),
        usages: usage_sites,
        record_usages: true,
        in_test: false,
    };

    collect_fn_sig_types(&f.sig, &mut collector.types);
    if let Some(owner) = owner_type {
        collector.types.insert(owner.to_string());
    }
    for loc in &f.locals {
        collect_named_types(&loc.ty, &mut collector.types);
    }
    for c in &f.contracts {
        collector.visit_expr(&c.condition);
    }
    collector.visit_block(&f.body);

    for g in &f.sig.generic_params {
        collector.types.remove(g);
    }
    collector.types.remove("Self");

    // Avoid self-recursion edge cluttering direct_calls (keep recursive call out of external deps)
    let qualified_name = qualify(module_name, &short_name);
    collector.calls.remove(&short_name);
    collector.calls.remove(&qualified_name);

    let full_span = ByteSpan::new(f.sig.span.start, f.body.span.end.max(f.sig.span.end));
    let source_text = extract_item_source(source, full_span, &compact_decl);

    IndexedSymbol {
        kind,
        name: short_name,
        qualified_name,
        module: module_name.to_string(),
        file: file.to_string(),
        line,
        end_line: source.line_col(full_span.end).line.max(end_line),
        is_pub: f.sig.is_pub,
        signature,
        compact_decl,
        contracts: f.sig.contract_texts.clone(),
        invariants: Vec::new(),
        members: Vec::new(),
        usage_examples: Vec::new(),
        direct_calls: collector.calls.into_iter().collect(),
        referenced_types: collector.types.into_iter().collect(),
        referenced_consts: collector.consts.into_iter().collect(),
        source_text,
        span: full_span,
        is_builtin_std: false,
    }
}

struct ExprCollector<'a> {
    source: &'a SourceFile,
    file: &'a str,
    module_name: &'a str,
    fn_names: &'a [String],
    struct_names: &'a [String],
    enum_names: &'a [String],
    alias_to_module: &'a HashMap<String, String>,
    calls: BTreeSet<String>,
    types: BTreeSet<String>,
    consts: BTreeSet<String>,
    usages: &'a mut Vec<UsageSite>,
    record_usages: bool,
    in_test: bool,
}

impl ExprCollector<'_> {
    fn record_usage(&mut self, target: &str, span: ByteSpan) {
        if !self.record_usages {
            return;
        }
        let lc = self.source.line_col(span.start);
        let line_text = self.source.line_text(lc.line).trim().to_string();
        if line_text.is_empty() {
            return;
        }
        self.usages.push(UsageSite {
            target: target.to_string(),
            snippet: line_text,
            file: self.file.to_string(),
            line: lc.line,
            from_test: self.in_test,
        });
    }

    fn visit_block(&mut self, block: &HirBlock) {
        for stmt in &block.stmts {
            self.visit_stmt(stmt);
        }
        if let Some(tail) = &block.tail_expr {
            self.visit_expr(tail);
        }
    }

    fn visit_stmt(&mut self, stmt: &HirStmt) {
        match stmt {
            HirStmt::Let { value, .. } => self.visit_expr(value),
            HirStmt::Const(c) => {
                collect_named_types(&c.ty, &mut self.types);
                self.visit_expr(&c.value);
            }
            HirStmt::Return { value, .. } => {
                if let Some(v) = value {
                    self.visit_expr(v);
                }
            }
            HirStmt::Assert {
                condition, message, ..
            } => {
                self.visit_expr(condition);
                if let Some(m) = message {
                    self.visit_expr(m);
                }
            }
            HirStmt::While {
                condition, body, ..
            } => {
                self.visit_expr(condition);
                self.visit_block(body);
            }
            HirStmt::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                self.visit_pattern(pattern);
                self.visit_expr(iterable);
                self.visit_block(body);
            }
            HirStmt::Defer { body, .. } => self.visit_expr(body),
            HirStmt::Assign { target, value, .. } => {
                self.visit_expr(target);
                self.visit_expr(value);
            }
            HirStmt::Expr(e) => self.visit_expr(e),
        }
    }

    fn visit_pattern(&mut self, pat: &HirPattern) {
        collect_named_types(&pat.ty, &mut self.types);
        match &pat.kind {
            HirPatternKind::Tuple(ps) => {
                for p in ps {
                    self.visit_pattern(p);
                }
            }
            HirPatternKind::Some(inner)
            | HirPatternKind::Ok(inner)
            | HirPatternKind::Err(inner) => self.visit_pattern(inner),
            HirPatternKind::EnumVariant {
                enum_name, args, ..
            } => {
                self.types.insert(enum_name.clone());
                for a in args {
                    self.visit_pattern(a);
                }
            }
            HirPatternKind::StructVariant {
                enum_name, fields, ..
            } => {
                self.types.insert(enum_name.clone());
                for (_, p) in fields {
                    self.visit_pattern(p);
                }
            }
            _ => {}
        }
    }

    fn visit_expr(&mut self, expr: &HirExpr) {
        collect_named_types(&expr.ty, &mut self.types);
        match &expr.kind {
            HirExprKind::StringInterp(parts) => {
                for part in parts {
                    if let HirStringPart::Expr { expr: inner, .. } = part {
                        self.visit_expr(inner);
                    }
                }
            }
            HirExprKind::ConstRef { name, .. } => {
                self.consts.insert(qualify(self.module_name, name));
                self.consts.insert(name.clone());
                self.record_usage(name, expr.span);
            }
            HirExprKind::FnRef(fid) => {
                if let Some(name) = self.fn_names.get(fid.0) {
                    let q = qualify(self.module_name, name);
                    self.calls.insert(q);
                    self.record_usage(name, expr.span);
                }
            }
            HirExprKind::ListLit(items) | HirExprKind::TupleLit(items) => {
                for it in items {
                    self.visit_expr(it);
                }
            }
            HirExprKind::MapLit(entries) => {
                for e in entries {
                    self.visit_expr(&e.key);
                    self.visit_expr(&e.value);
                }
            }
            HirExprKind::StructLit {
                struct_id,
                enum_variant,
                fields,
            } => {
                if let Some(sid) = struct_id
                    && let Some(sname) = self.struct_names.get(sid.0)
                {
                    self.types.insert(sname.clone());
                    self.record_usage(sname, expr.span);
                }
                if let Some((eid, _)) = enum_variant
                    && let Some(ename) = self.enum_names.get(eid.0)
                {
                    self.types.insert(ename.clone());
                    self.record_usage(ename, expr.span);
                }
                for f in fields {
                    self.visit_expr(&f.value);
                }
            }
            HirExprKind::EnumVariant { enum_id, .. } => {
                if let Some(ename) = self.enum_names.get(enum_id.0) {
                    self.types.insert(ename.clone());
                    self.record_usage(ename, expr.span);
                }
            }
            HirExprKind::Lambda { params, body } => {
                for p in params {
                    collect_named_types(&p.ty, &mut self.types);
                }
                self.visit_expr(body);
            }
            HirExprKind::Match { scrutinee, arms } => {
                self.visit_expr(scrutinee);
                for arm in arms {
                    self.visit_pattern(&arm.pattern);
                    if let Some(g) = &arm.guard {
                        self.visit_expr(g);
                    }
                    self.visit_expr(&arm.body);
                }
            }
            HirExprKind::Unary { operand, .. } | HirExprKind::Try(operand) => {
                self.visit_expr(operand);
            }
            HirExprKind::Binary { left, right, .. } => {
                self.visit_expr(left);
                self.visit_expr(right);
            }
            HirExprKind::Call { callee, args } => {
                match callee {
                    HirCallee::Function(fid) => {
                        if let Some(name) = self.fn_names.get(fid.0) {
                            let q = qualify(self.module_name, name);
                            self.calls.insert(q);
                            self.record_usage(name, expr.span);
                        }
                    }
                    HirCallee::ImportedFunction { module, name, .. } => {
                        let resolved_mod = self
                            .alias_to_module
                            .get(module)
                            .map(String::as_str)
                            .unwrap_or(module.as_str());
                        let q = format!("{resolved_mod}.{name}");
                        self.calls.insert(q.clone());
                        self.record_usage(&q, expr.span);
                    }
                    HirCallee::Method {
                        receiver, method, ..
                    } => {
                        self.visit_expr(receiver);
                        let recv_name = type_base_name(&receiver.ty);
                        if !recv_name.is_empty() && recv_name != "<unknown>" {
                            let m_target = format!("{recv_name}.{method}");
                            self.calls.insert(m_target.clone());
                            self.record_usage(&m_target, expr.span);
                        }
                    }
                    HirCallee::Dynamic(callee_expr) => {
                        if let Some(path) = extract_callee_path(self.source, callee_expr) {
                            let resolved = resolve_aliased_path(&path, self.alias_to_module);
                            self.calls.insert(resolved.clone());
                            self.record_usage(&resolved, expr.span);
                        }
                        self.visit_expr(callee_expr);
                    }
                    HirCallee::BuiltinCast(ty) => {
                        collect_named_types(ty, &mut self.types);
                    }
                    HirCallee::BuiltinPrint
                    | HirCallee::BuiltinOk
                    | HirCallee::BuiltinErr
                    | HirCallee::BuiltinSome => {}
                }
                for a in args {
                    self.visit_expr(a);
                }
            }
            HirExprKind::Field { base, .. } => {
                self.visit_expr(base);
            }
            HirExprKind::Index { base, index } => {
                self.visit_expr(base);
                self.visit_expr(index);
            }
            HirExprKind::Old { inner, .. } => {
                self.visit_expr(inner);
            }
            HirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.visit_expr(condition);
                self.visit_block(then_branch);
                if let Some(eb) = else_branch {
                    self.visit_expr(eb);
                }
            }
            HirExprKind::Block(b) | HirExprKind::AsyncBlock(b) => {
                self.visit_block(b);
            }
            HirExprKind::IntLit(_)
            | HirExprKind::FloatLit(_)
            | HirExprKind::StringLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::NoneLit
            | HirExprKind::Local(_)
            | HirExprKind::ResultRef
            | HirExprKind::Error => {}
        }
    }
}

fn extract_callee_path(source: &SourceFile, expr: &HirExpr) -> Option<String> {
    let raw = source.slice(expr.span).trim();
    if raw.is_empty() || raw.contains('\n') || raw.contains('(') || raw.contains(' ') {
        return None;
    }
    if raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
    {
        Some(raw.to_string())
    } else {
        None
    }
}

fn resolve_aliased_path(path: &str, alias_to_module: &HashMap<String, String>) -> String {
    if let Some((head, tail)) = path.split_once('.')
        && let Some(full_mod) = alias_to_module.get(head)
    {
        return format!("{full_mod}.{tail}");
    }
    path.to_string()
}

fn attach_local_usage_examples(symbols: &mut [IndexedSymbol], usage_sites: &[UsageSite]) {
    let mut by_target: HashMap<&str, Vec<&UsageSite>> = HashMap::new();
    for u in usage_sites {
        by_target.entry(u.target.as_str()).or_default().push(u);
    }

    for sym in symbols {
        let mut collected: Vec<(&UsageSite, bool)> = Vec::new();
        for key in [sym.qualified_name.as_str(), sym.name.as_str()] {
            if let Some(sites) = by_target.get(key) {
                for s in sites {
                    collected.push((s, s.from_test));
                }
            }
        }
        // Prefer inline `test` usages first, then deduplicate snippets.
        collected.sort_by_key(|(s, from_test)| (!*from_test, s.line));
        let mut seen = HashSet::new();
        for (site, _) in collected {
            if seen.insert(site.snippet.clone()) {
                sym.usage_examples.push(site.snippet.clone());
                if sym.usage_examples.len() >= 3 {
                    break;
                }
            }
        }

        if sym.usage_examples.is_empty() {
            sym.usage_examples.push(synthesize_usage_example(sym));
        }
    }
}

fn synthesize_usage_example(sym: &IndexedSymbol) -> String {
    match sym.kind {
        SymbolKind::Function => {
            if let Some(paren_start) = sym.signature.find('(')
                && let Some(paren_end) = sym.signature[paren_start..].find(')')
            {
                let params_str = &sym.signature[paren_start + 1..paren_start + paren_end];
                let arg_names: Vec<&str> = params_str
                    .split(',')
                    .filter_map(|p| p.trim().split(':').next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                let prefix = if sym.signature.contains("async fn ") {
                    "await "
                } else {
                    ""
                };
                return format!("{prefix}{}({})", sym.name, arg_names.join(", "));
            }
            format!("{}()", sym.name)
        }
        SymbolKind::Method => {
            if let Some((owner, method)) = sym.name.split_once('.') {
                let var = owner.to_lowercase();
                return format!("{var}.{method}(...)");
            }
            format!("{}()", sym.name)
        }
        SymbolKind::Struct => {
            let fields: Vec<String> = sym
                .members
                .iter()
                .filter(|m| m.kind == "field" && !m.signature.contains('='))
                .map(|m| format!("{}: ...", m.name))
                .collect();
            if fields.is_empty() {
                format!("{} {{}}", sym.name)
            } else {
                format!("{} {{ {} }}", sym.name, fields.join(", "))
            }
        }
        SymbolKind::Enum => {
            if let Some(first) = sym.members.iter().find(|m| m.kind == "variant") {
                format!("{}.{}", sym.name, first.signature)
            } else {
                sym.name.clone()
            }
        }
        SymbolKind::Trait => format!("impl {} for MyType {{ ... }}", sym.name),
        SymbolKind::Const => format!("let x = {}", sym.name),
    }
}

fn collect_fn_sig_types(sig: &FnSig, out: &mut BTreeSet<String>) {
    for p in &sig.params {
        collect_named_types(&p.ty, out);
    }
    collect_named_types(&sig.return_type, out);
    for (_, trait_name) in &sig.generic_bounds {
        out.insert(trait_name.clone());
    }
}

fn collect_named_types(ty: &Ty, out: &mut BTreeSet<String>) {
    match ty {
        Ty::Named { name, args } => {
            if !name.is_empty() {
                out.insert(name.clone());
            }
            for a in args {
                collect_named_types(a, out);
            }
        }
        Ty::List(inner) | Ty::Optional(inner) => collect_named_types(inner, out),
        Ty::Map { key, value } => {
            collect_named_types(key, out);
            collect_named_types(value, out);
        }
        Ty::Tuple(items) => {
            for it in items {
                collect_named_types(it, out);
            }
        }
        Ty::Result { ok, err } => {
            collect_named_types(ok, out);
            collect_named_types(err, out);
        }
        Ty::Fn { params, ret } => {
            for p in params {
                collect_named_types(p, out);
            }
            collect_named_types(ret, out);
        }
        _ => {}
    }
}

fn type_base_name(ty: &Ty) -> String {
    match ty {
        Ty::Named { name, .. } => name.clone(),
        other => other.to_string(),
    }
}

fn qualify(module: &str, name: &str) -> String {
    if module.is_empty() {
        name.to_string()
    } else {
        format!("{module}.{name}")
    }
}

fn format_generic_params(params: &[String]) -> String {
    if params.is_empty() {
        String::new()
    } else {
        format!("<{}>", params.join(", "))
    }
}

fn normalize_clause(kw: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with(kw) {
        trimmed.to_string()
    } else {
        format!("{kw} {trimmed}")
    }
}

fn span_lines(source: &SourceFile, span: ByteSpan) -> (usize, usize) {
    let start = source.line_col(span.start).line;
    let end = source.line_col(span.end).line.max(start);
    (start, end)
}

fn extract_item_source(source: &SourceFile, span: ByteSpan, fallback: &str) -> String {
    let bytes = source.content().as_bytes();
    let mut start = span.start.min(bytes.len());
    while start > 0 && bytes[start - 1] != b'\n' {
        start -= 1;
    }
    let end = span.end.min(bytes.len()).max(start);
    let text = source.slice(ByteSpan::new(start, end)).trim();
    if text.is_empty() {
        fallback.to_string()
    } else {
        text.to_string()
    }
}

// ============================================================================
// Project-Wide Fast Symbol Index, Query Engine & Call-Graph Context Slicer
// ============================================================================

/// Result entry returned by [`ProjectSymbolIndex::query`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolQueryMatch {
    pub kind: SymbolKind,
    pub name: String,
    pub qualified_name: String,
    pub module: String,
    pub file: String,
    pub line: usize,
    pub end_line: usize,
    pub is_pub: bool,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invariants: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<SymbolMember>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usage_examples: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_builtin_std: bool,
}

impl SymbolQueryMatch {
    fn from_indexed(sym: &IndexedSymbol, extra_usages: &[String]) -> Self {
        let mut usage_examples = sym.usage_examples.clone();
        for ex in extra_usages {
            if usage_examples.len() >= 3 {
                break;
            }
            if !usage_examples.contains(ex) {
                usage_examples.push(ex.clone());
            }
        }
        Self {
            kind: sym.kind,
            name: sym.name.clone(),
            qualified_name: sym.qualified_name.clone(),
            module: sym.module.clone(),
            file: sym.file.clone(),
            line: sym.line,
            end_line: sym.end_line,
            is_pub: sym.is_pub,
            signature: sym.signature.clone(),
            contracts: sym.contracts.clone(),
            invariants: sym.invariants.clone(),
            members: sym.members.clone(),
            usage_examples,
            is_builtin_std: sym.is_builtin_std,
        }
    }
}

/// Output of `avocet_query_symbol`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolQueryResponse {
    pub query: String,
    pub depth: usize,
    pub status: String,
    pub matches: Vec<SymbolQueryMatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_symbols: Vec<SymbolQueryMatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Directed edge in the extracted call/type dependency graph.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CallGraphEdge {
    pub from: String,
    pub to: String,
    pub kind: DepEdgeKind,
    pub depth: usize,
}

/// Summary of an included dependency in a context slice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlicedSymbolSummary {
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub file: String,
    pub line: usize,
    pub depth: usize,
    pub estimated_tokens: usize,
    pub full_body: bool,
}

/// Output of `avocet_slice_context`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceContextResponse {
    pub file: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub max_tokens: usize,
    pub estimated_tokens: usize,
    pub truncated: bool,
    pub included_symbols: Vec<SlicedSymbolSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_symbols: Vec<String>,
    pub call_graph: Vec<CallGraphEdge>,
    pub context_code: String,
}

/// Public API summary for a single workspace module (served by `avocet://project/api-index`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleApiIndex {
    pub module: String,
    pub file: String,
    pub symbols: Vec<SymbolQueryMatch>,
}

/// Workspace-wide index of all `pub` structs, enums, traits, functions, methods, contracts,
/// and invariants (RFC-0002 §2.3 `avocet://project/api-index`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectApiIndex {
    pub total_modules: usize,
    pub total_pub_symbols: usize,
    pub modules: Vec<ModuleApiIndex>,
}

/// Fast multi-module index combining workspace [`ModuleIndex`]es with built-in `std.*` symbols.
#[derive(Clone, Debug)]
pub struct ProjectSymbolIndex {
    symbols: Vec<IndexedSymbol>,
    by_qualified: HashMap<String, usize>,
    by_short: HashMap<String, Vec<usize>>,
    by_file: HashMap<String, Vec<usize>>,
    by_module: HashMap<String, Vec<usize>>,
    cross_file_usages: HashMap<String, Vec<String>>,
}

impl ProjectSymbolIndex {
    /// Builds a unified project symbol index from per-file memoized [`ModuleIndex`]es.
    pub fn build(modules: &[Arc<ModuleIndex>]) -> Self {
        let mut symbols: Vec<IndexedSymbol> = Vec::new();
        let mut by_qualified: HashMap<String, usize> = HashMap::new();
        let mut by_short: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_file: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_module: HashMap<String, Vec<usize>> = HashMap::new();
        let mut cross_file_usages: HashMap<String, Vec<String>> = HashMap::new();

        // 1. Insert all workspace/virtual module symbols first (highest priority).
        for m in modules {
            for sym in &m.symbols {
                let idx = symbols.len();
                by_qualified
                    .entry(sym.qualified_name.clone())
                    .or_insert(idx);
                by_short.entry(sym.name.clone()).or_default().push(idx);
                by_file.entry(sym.file.clone()).or_default().push(idx);
                by_module.entry(sym.module.clone()).or_default().push(idx);
                symbols.push(sym.clone());
            }
            for u in &m.usage_sites {
                let entry = cross_file_usages.entry(u.target.clone()).or_default();
                if entry.len() < 4 && !entry.contains(&u.snippet) {
                    entry.push(u.snippet.clone());
                }
            }
        }

        // 2. Append built-in `std.*` catalog entries when not overridden by workspace files.
        for std_sym in builtin_std_symbols() {
            if by_qualified.contains_key(&std_sym.qualified_name) {
                continue;
            }
            let idx = symbols.len();
            by_qualified.insert(std_sym.qualified_name.clone(), idx);
            by_short.entry(std_sym.name.clone()).or_default().push(idx);
            by_module
                .entry(std_sym.module.clone())
                .or_default()
                .push(idx);
            symbols.push(std_sym);
        }

        Self {
            symbols,
            by_qualified,
            by_short,
            by_file,
            by_module,
            cross_file_usages,
        }
    }

    pub fn symbol_count(&self) -> usize {
        self.symbols.len()
    }

    /// Declarations with source locations, including private workspace symbols.
    pub fn workspace_symbols(&self) -> impl Iterator<Item = &IndexedSymbol> {
        self.symbols.iter().filter(|sym| !sym.is_builtin_std)
    }

    /// Builds a deterministic index of all workspace `pub` symbols, contracts, and invariants
    /// for the `avocet://project/api-index` MCP resource.
    pub fn public_api_index(&self) -> ProjectApiIndex {
        let mut by_mod: BTreeMap<(String, String), Vec<SymbolQueryMatch>> = BTreeMap::new();
        let mut total_pub_symbols = 0usize;

        for (idx, sym) in self.symbols.iter().enumerate() {
            if sym.is_builtin_std || !sym.is_pub {
                continue;
            }
            by_mod
                .entry((sym.module.clone(), sym.file.clone()))
                .or_default()
                .push(self.to_query_match(idx));
            total_pub_symbols += 1;
        }

        let mut modules = Vec::with_capacity(by_mod.len());
        for ((module, file), mut syms) in by_mod {
            syms.sort_by(|a, b| (a.line, &a.qualified_name).cmp(&(b.line, &b.qualified_name)));
            modules.push(ModuleApiIndex {
                module,
                file,
                symbols: syms,
            });
        }

        ProjectApiIndex {
            total_modules: modules.len(),
            total_pub_symbols,
            modules,
        }
    }

    /// Executes `avocet_query_symbol(query, depth)` in O(1) for exact/module matches.
    pub fn query(&self, query: &str, depth: usize) -> SymbolQueryResponse {
        let q = query.trim();
        let depth = depth.clamp(1, 4);

        // RFC-0004 C/Python FFI queries need header / stub files: answered by the MCP server.
        if q.starts_with("c:") || q.starts_with("py:") {
            return SymbolQueryResponse {
                query: q.to_string(),
                depth,
                status: "ffi_unavailable".to_string(),
                matches: Vec::new(),
                related_symbols: Vec::new(),
                hint: Some(
                    "C header and Python .pyi stub symbols are resolved by the MCP server: avocet_query_symbol(\"c:sqlite3.h:sqlite3_open\") / (\"py:numpy:mean\")."
                        .to_string(),
                ),
            };
        }

        let mut matched_indices: Vec<usize> = Vec::new();
        let mut seen = HashSet::new();

        // 1. Exact qualified name match (e.g. "std.http.get_json", "bank.withdraw", "bank.Account.deposit")
        if let Some(&idx) = self.by_qualified.get(q)
            && seen.insert(idx)
        {
            matched_indices.push(idx);
        }

        // 2. Exact short name match (e.g. "withdraw", "Temperature", "Temperature.to")
        if let Some(idxs) = self.by_short.get(q) {
            for &idx in idxs {
                if seen.insert(idx) {
                    matched_indices.push(idx);
                }
            }
        }

        // 3. Exact module match (e.g. "std.par", "bank") -> return exported symbols of that module
        if matched_indices.is_empty()
            && let Some(idxs) = self.by_module.get(q)
        {
            for &idx in idxs {
                if seen.insert(idx) {
                    matched_indices.push(idx);
                }
            }
        }

        // 4. Suffix match (`*.<query>`) or module prefix match (`<query>.*`)
        if matched_indices.is_empty() && !q.is_empty() {
            let dot_suffix = format!(".{q}");
            let dot_prefix = format!("{q}.");
            for (idx, sym) in self.symbols.iter().enumerate() {
                if (sym.qualified_name.ends_with(&dot_suffix)
                    || sym.qualified_name.starts_with(&dot_prefix)
                    || sym.module.starts_with(&dot_prefix))
                    && seen.insert(idx)
                {
                    matched_indices.push(idx);
                }
            }
        }

        // 5. Case-insensitive substring fallback (capped at 16 results)
        if matched_indices.is_empty() && !q.is_empty() {
            let ql = q.to_ascii_lowercase();
            for (idx, sym) in self.symbols.iter().enumerate() {
                if (sym.qualified_name.to_ascii_lowercase().contains(&ql)
                    || sym.name.to_ascii_lowercase().contains(&ql))
                    && seen.insert(idx)
                {
                    matched_indices.push(idx);
                    if matched_indices.len() >= 16 {
                        break;
                    }
                }
            }
        }

        // Deterministic sort: workspace symbols before builtin std, then qualified name.
        matched_indices.sort_by(|&a, &b| {
            let sa = &self.symbols[a];
            let sb = &self.symbols[b];
            (sa.is_builtin_std, &sa.qualified_name).cmp(&(sb.is_builtin_std, &sb.qualified_name))
        });

        let matches: Vec<SymbolQueryMatch> = matched_indices
            .iter()
            .map(|&idx| self.to_query_match(idx))
            .collect();

        // Depth >= 2: BFS expand direct callees, referenced types, and referenced constants.
        let mut related_indices: Vec<usize> = Vec::new();
        if depth > 1 && !matched_indices.is_empty() {
            let mut visited: HashSet<usize> = matched_indices.iter().copied().collect();
            let mut queue: VecDeque<(usize, usize)> =
                matched_indices.iter().map(|&idx| (idx, 0)).collect();

            while let Some((cur, d)) = queue.pop_front() {
                if d + 1 >= depth {
                    continue;
                }
                for (dep_idx, _) in self.resolve_direct_deps(cur) {
                    if visited.insert(dep_idx) {
                        related_indices.push(dep_idx);
                        queue.push_back((dep_idx, d + 1));
                    }
                }
            }
            related_indices.sort_by(|&a, &b| {
                self.symbols[a]
                    .qualified_name
                    .cmp(&self.symbols[b].qualified_name)
            });
        }

        let related_symbols: Vec<SymbolQueryMatch> = related_indices
            .iter()
            .map(|&idx| self.to_query_match(idx))
            .collect();

        let status = if matches.is_empty() {
            "not_found"
        } else {
            "ok"
        }
        .to_string();
        let hint = if matches.is_empty() {
            Some(format!(
                "No symbol matching '{q}'. Ensure files are checked/loaded or query a module prefix such as 'std.par' or 'std.arena'."
            ))
        } else {
            None
        };

        SymbolQueryResponse {
            query: q.to_string(),
            depth,
            status,
            matches,
            related_symbols,
            hint,
        }
    }

    /// Executes `avocet_slice_context(file, symbol_name, max_tokens)`:
    /// extracts the target symbol's full body plus the minimal call-graph & type-dependency
    /// signatures/contracts that fit within `max_tokens`.
    pub fn slice_context(
        &self,
        file: &str,
        symbol_name: &str,
        max_tokens: usize,
    ) -> Result<SliceContextResponse, String> {
        let norm_file = file.replace('\\', "/");
        let target_idx = self
            .locate_target_symbol(&norm_file, symbol_name)
            .ok_or_else(|| {
                format!(
                    "Symbol '{symbol_name}' not found in '{norm_file}' (indexed {} symbols).",
                    self.symbols.len()
                )
            })?;
        let target = &self.symbols[target_idx];

        // 1. BFS over call + type + const dependencies from `target_idx`.
        let mut visited: HashSet<usize> = HashSet::new();
        visited.insert(target_idx);
        let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
        queue.push_back((target_idx, 0));

        let mut dep_order: Vec<(usize, usize)> = Vec::new();
        let mut call_graph_set: BTreeSet<CallGraphEdge> = BTreeSet::new();
        let max_bfs_depth = 6usize;

        while let Some((cur_idx, cur_depth)) = queue.pop_front() {
            if cur_depth >= max_bfs_depth {
                continue;
            }
            let from_q = self.symbols[cur_idx].qualified_name.clone();
            for (dep_idx, edge_kind) in self.resolve_direct_deps(cur_idx) {
                let to_q = self.symbols[dep_idx].qualified_name.clone();
                if from_q != to_q {
                    call_graph_set.insert(CallGraphEdge {
                        from: from_q.clone(),
                        to: to_q,
                        kind: edge_kind,
                        depth: cur_depth + 1,
                    });
                }
                if visited.insert(dep_idx) {
                    dep_order.push((dep_idx, cur_depth + 1));
                    queue.push_back((dep_idx, cur_depth + 1));
                }
            }
        }

        // Priority sort dependencies: closer BFS depth first, then workspace before builtin,
        // then functions/types before constants, then deterministic qualified name.
        dep_order.sort_by(|&(idx_a, depth_a), &(idx_b, depth_b)| {
            let a = &self.symbols[idx_a];
            let b = &self.symbols[idx_b];
            (
                depth_a,
                a.is_builtin_std,
                kind_priority(a.kind),
                &a.qualified_name,
            )
                .cmp(&(
                    depth_b,
                    b.is_builtin_std,
                    kind_priority(b.kind),
                    &b.qualified_name,
                ))
        });

        // 2. Pack target (full source) + compressed dependency declarations strictly within `max_tokens`.
        let budget = max_tokens.max(1);
        let mut truncated = false;
        let mut included_symbols: Vec<SlicedSymbolSummary> = Vec::new();
        let mut dropped_symbols: Vec<String> = Vec::new();

        // Reserve header overhead for the target file section.
        let target_header = format!(
            "// === target: {} ({}:{}) ===",
            target.qualified_name, target.file, target.line
        );
        let header_tokens = estimate_tokens(&target_header);
        let mut target_code = target.source_text.clone();
        let mut target_tokens = estimate_tokens(&target_code);

        if header_tokens + target_tokens > budget {
            // Gracefully fit target code within budget at line boundaries.
            let avail = budget.saturating_sub(header_tokens + 4);
            target_code = truncate_to_token_budget(&target_code, avail);
            target_tokens = estimate_tokens(&target_code);
            truncated = true;
        }

        let mut used_tokens = header_tokens + target_tokens;
        included_symbols.push(SlicedSymbolSummary {
            qualified_name: target.qualified_name.clone(),
            kind: target.kind,
            file: target.file.clone(),
            line: target.line,
            depth: 0,
            estimated_tokens: target_tokens,
            full_body: !truncated,
        });

        // Group included dependency snippets by file for clean readable output.
        let mut deps_by_file: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut file_header_accounted: HashSet<String> = HashSet::new();

        for (dep_idx, depth) in dep_order {
            let dep = &self.symbols[dep_idx];
            let dep_text = &dep.compact_decl;
            let dep_tokens = estimate_tokens(dep_text);
            let extra_header = if file_header_accounted.contains(&dep.file) {
                0
            } else {
                estimate_tokens(&format!("// --- {} ---", dep.file))
            };

            if used_tokens + extra_header + dep_tokens <= budget {
                used_tokens += extra_header + dep_tokens;
                file_header_accounted.insert(dep.file.clone());
                deps_by_file
                    .entry(dep.file.clone())
                    .or_default()
                    .push(dep_text.clone());
                included_symbols.push(SlicedSymbolSummary {
                    qualified_name: dep.qualified_name.clone(),
                    kind: dep.kind,
                    file: dep.file.clone(),
                    line: dep.line,
                    depth,
                    estimated_tokens: dep_tokens,
                    full_body: false,
                });
            } else {
                truncated = true;
                dropped_symbols.push(dep.qualified_name.clone());
            }
        }

        // Assemble final compressed context code (dependencies first, target last for LLM locality).
        let mut sections: Vec<String> = Vec::new();
        for (dep_file, decls) in deps_by_file {
            let mut sec = format!("// --- {dep_file} ---\n");
            sec.push_str(&decls.join("\n\n"));
            sections.push(sec);
        }
        sections.push(format!("{target_header}\n{target_code}"));
        let context_code = sections.join("\n\n");
        let final_tokens = estimate_tokens(&context_code).min(budget.max(used_tokens));

        Ok(SliceContextResponse {
            file: target.file.clone(),
            symbol_name: target.name.clone(),
            qualified_name: target.qualified_name.clone(),
            max_tokens,
            estimated_tokens: final_tokens,
            truncated,
            included_symbols,
            dropped_symbols,
            call_graph: call_graph_set.into_iter().collect(),
            context_code,
        })
    }

    fn locate_target_symbol(&self, norm_file: &str, symbol_name: &str) -> Option<usize> {
        let sym_q = symbol_name.trim();

        // 1. Exact file match first
        if let Some(idxs) = self.by_file.get(norm_file) {
            for &idx in idxs {
                let s = &self.symbols[idx];
                if s.name == sym_q || s.qualified_name == sym_q {
                    return Some(idx);
                }
            }
        }

        // 2. File suffix match (e.g. "bank.avo" matching "src/bank.avo")
        if !norm_file.is_empty() {
            for (fpath, idxs) in &self.by_file {
                if fpath.ends_with(norm_file) || norm_file.ends_with(fpath.as_str()) {
                    for &idx in idxs {
                        let s = &self.symbols[idx];
                        if s.name == sym_q || s.qualified_name == sym_q {
                            return Some(idx);
                        }
                    }
                }
            }
        }

        // 3. Global qualified or short name fallback
        if let Some(&idx) = self.by_qualified.get(sym_q) {
            return Some(idx);
        }
        self.by_short
            .get(sym_q)
            .and_then(|idxs| idxs.first().copied())
    }

    fn resolve_direct_deps(&self, sym_idx: usize) -> Vec<(usize, DepEdgeKind)> {
        let sym = &self.symbols[sym_idx];
        let mut out: Vec<(usize, DepEdgeKind)> = Vec::new();
        let mut seen: HashSet<(usize, DepEdgeKind)> = HashSet::new();

        for call in &sym.direct_calls {
            if let Some(target_idx) = self.resolve_ref(call, &sym.module)
                && target_idx != sym_idx
                && seen.insert((target_idx, DepEdgeKind::Calls))
            {
                out.push((target_idx, DepEdgeKind::Calls));
            }
        }
        for ty_name in &sym.referenced_types {
            if let Some(target_idx) = self.resolve_ref(ty_name, &sym.module)
                && target_idx != sym_idx
                && seen.insert((target_idx, DepEdgeKind::UsesType))
            {
                out.push((target_idx, DepEdgeKind::UsesType));
            }
        }
        for c_name in &sym.referenced_consts {
            if let Some(target_idx) = self.resolve_ref(c_name, &sym.module)
                && target_idx != sym_idx
                && seen.insert((target_idx, DepEdgeKind::UsesConst))
            {
                out.push((target_idx, DepEdgeKind::UsesConst));
            }
        }
        out
    }

    fn resolve_ref(&self, reference: &str, current_module: &str) -> Option<usize> {
        if let Some(&idx) = self.by_qualified.get(reference) {
            return Some(idx);
        }
        if !current_module.is_empty() {
            let local_q = format!("{current_module}.{reference}");
            if let Some(&idx) = self.by_qualified.get(&local_q) {
                return Some(idx);
            }
        }
        if let Some(idxs) = self.by_short.get(reference) {
            // Prefer symbol in same module, else first workspace symbol, else builtin std.
            if let Some(&same) = idxs
                .iter()
                .find(|&&i| self.symbols[i].module == current_module)
            {
                return Some(same);
            }
            if let Some(&ws) = idxs.iter().find(|&&i| !self.symbols[i].is_builtin_std) {
                return Some(ws);
            }
            return idxs.first().copied();
        }
        None
    }

    fn to_query_match(&self, idx: usize) -> SymbolQueryMatch {
        let sym = &self.symbols[idx];
        let mut extra = Vec::new();
        if let Some(us) = self.cross_file_usages.get(&sym.qualified_name) {
            extra.extend(us.iter().cloned());
        }
        if let Some(us) = self.cross_file_usages.get(&sym.name) {
            extra.extend(us.iter().cloned());
        }
        SymbolQueryMatch::from_indexed(sym, &extra)
    }
}

const fn kind_priority(kind: SymbolKind) -> u8 {
    match kind {
        SymbolKind::Function | SymbolKind::Method => 0,
        SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Trait => 1,
        SymbolKind::Const => 2,
    }
}

/// Fast, deterministic O(n) LLM token estimator (approx. cl100k/BPE subword count).
///
/// Uses `ceil(byte_len / 4)` floored at 1 for non-empty text, closely matching typical
/// code tokenization ratios (~3.5–4.2 chars/token) with zero allocations.
pub fn estimate_tokens(text: &str) -> usize {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        0
    } else {
        trimmed.len().div_ceil(4).max(1)
    }
}

fn truncate_to_token_budget(text: &str, max_tokens: usize) -> String {
    if max_tokens == 0 {
        return "// ... (truncated)".to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let marker = "\n// ... (truncated)";
    let marker_tokens = estimate_tokens(marker);
    let line_budget = max_tokens.saturating_sub(marker_tokens);

    for line in text.lines() {
        let lt = estimate_tokens(line).max(1);
        if used + lt > line_budget && !out.is_empty() {
            out.push_str(marker);
            return out;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
        used += lt;
    }
    if out.is_empty() {
        "// ... (truncated)".to_string()
    } else {
        out
    }
}

// ============================================================================
// Built-In Standard Library Catalog (`std.*` from Avocet Spec v0.3.0)
// ============================================================================

fn std_fn(
    module: &str,
    name: &str,
    signature: &str,
    contracts: &[&str],
    example: &str,
) -> IndexedSymbol {
    let qualified_name = format!("{module}.{name}");
    let mut compact = signature.to_string();
    for c in contracts {
        compact.push_str("\n    ");
        compact.push_str(c);
    }
    IndexedSymbol {
        kind: SymbolKind::Function,
        name: name.to_string(),
        qualified_name,
        module: module.to_string(),
        file: format!("stdlib/{}.avo", module.replace('.', "/")),
        line: 1,
        end_line: 1,
        is_pub: true,
        signature: signature.to_string(),
        compact_decl: compact.clone(),
        contracts: contracts.iter().map(|s| (*s).to_string()).collect(),
        invariants: Vec::new(),
        members: Vec::new(),
        usage_examples: vec![example.to_string()],
        direct_calls: Vec::new(),
        referenced_types: Vec::new(),
        referenced_consts: Vec::new(),
        source_text: compact,
        span: ByteSpan::new(0, 0),
        is_builtin_std: true,
    }
}

fn builtin_std_symbols() -> Vec<IndexedSymbol> {
    let mut symbols = vec![
        // std.http
        std_fn(
            "std.http",
            "get_json",
            "pub async fn get_json<T: Deserialize>(url: str) -> Result<T, str>",
            &[],
            "let user = await std.http.get_json<User>(\"https://example.com/users/1\")?",
        ),
        std_fn(
            "std.http",
            "get_text",
            "pub async fn get_text(url: str) -> Result<str, str>",
            &[],
            "let body = await std.http.get_text(\"https://example.com\")?",
        ),
        // std.fs / std.path / std.time (Week 50): see `std_sys_symbols`
        // std.json
        std_fn(
            "std.json",
            "decode",
            "pub fn decode<T: Deserialize>(text: str) -> Result<T, JsonError>",
            &[],
            "let cfg = std.json.decode<AppConfig>(raw)?",
        ),
        std_fn(
            "std.json",
            "encode",
            "pub fn encode<T: Serialize>(value: T) -> str",
            &[],
            "let json_str = std.json.encode(user)",
        ),
        // std.par
        std_fn(
            "std.par",
            "map",
            "pub fn map<T, U>(items: [T], f: fn(T) -> U) -> [U]",
            &["ensures result.len == items.len"],
            "let scaled = std.par.map(data, |x| x * 2.0)",
        ),
        std_fn(
            "std.par",
            "zip_map",
            "pub fn zip_map<A, B, U>(a: [A], b: [B], f: fn(A, B) -> U) -> [U]",
            &["requires a.len == b.len", "ensures result.len == a.len"],
            "let out = std.par.zip_map(a, b, |x, y| alpha * x + y)",
        ),
        std_fn(
            "std.par",
            "reduce",
            "pub fn reduce<T>(items: [T], init: T, f: fn(T, T) -> T) -> T",
            &[],
            "let sum = std.par.reduce(xs, 0.0, |acc, x| acc + x)",
        ),
        // std.task
        std_fn(
            "std.task",
            "scope",
            "pub async fn scope<T>(f: fn(TaskScope) -> T) -> T",
            &[],
            "await task.scope(|s| async { let t = s.spawn(|| work())\n return await t })",
        ),
        // std.arena (mirrors stdlib/std/arena.avo when workspace hasn't loaded stdlib)
        IndexedSymbol {
            kind: SymbolKind::Struct,
            name: "Pool".to_string(),
            qualified_name: "std.arena.Pool".to_string(),
            module: "std.arena".to_string(),
            file: "stdlib/std/arena.avo".to_string(),
            line: 20,
            end_line: 25,
            is_pub: true,
            signature: "pub struct Pool<T>".to_string(),
            compact_decl: "pub struct Pool<T> {\n    slots: [ArenaSlot<T>]\n    free_list: [u32]\n    count: i64\n    invariant count >= 0\n}".to_string(),
            contracts: Vec::new(),
            invariants: vec!["invariant count >= 0".to_string()],
            members: vec![
                SymbolMember {
                    kind: "method".to_string(),
                    name: "new".to_string(),
                    signature: "pub fn new() -> Pool<T>".to_string(),
                    contracts: Vec::new(),
                },
                SymbolMember {
                    kind: "method".to_string(),
                    name: "insert".to_string(),
                    signature: "pub fn insert(mut self, value: T) -> Id<T>".to_string(),
                    contracts: Vec::new(),
                },
                SymbolMember {
                    kind: "method".to_string(),
                    name: "get".to_string(),
                    signature: "pub fn get(self, id: Id<T>) -> T?".to_string(),
                    contracts: Vec::new(),
                },
                SymbolMember {
                    kind: "method".to_string(),
                    name: "contains".to_string(),
                    signature: "pub fn contains(self, id: Id<T>) -> bool".to_string(),
                    contracts: Vec::new(),
                },
                SymbolMember {
                    kind: "method".to_string(),
                    name: "with_capacity".to_string(),
                    signature: "pub fn with_capacity(capacity: i64) -> Pool<T>".to_string(),
                    contracts: Vec::new(),
                },
                SymbolMember {
                    kind: "method".to_string(),
                    name: "len".to_string(),
                    signature: "pub fn len(self) -> i64".to_string(),
                    contracts: Vec::new(),
                },
                SymbolMember {
                    kind: "method".to_string(),
                    name: "is_empty".to_string(),
                    signature: "pub fn is_empty(self) -> bool".to_string(),
                    contracts: Vec::new(),
                },
                SymbolMember {
                    kind: "method".to_string(),
                    name: "set".to_string(),
                    signature: "pub fn set(mut self, id: Id<T>, value: T) -> bool".to_string(),
                    contracts: Vec::new(),
                },
                SymbolMember {
                    kind: "method".to_string(),
                    name: "remove".to_string(),
                    signature: "pub fn remove(mut self, id: Id<T>) -> T?".to_string(),
                    contracts: Vec::new(),
                },
                SymbolMember {
                    kind: "method".to_string(),
                    name: "clear".to_string(),
                    signature: "pub fn clear(mut self)".to_string(),
                    contracts: Vec::new(),
                },
            ],
            usage_examples: vec![
                "let mut pool = std.arena.Pool.new<Node>()".to_string(),
                "let id = pool.insert(node)".to_string(),
                "let node = pool.get(id) ?? fallback".to_string(),
                "pool.remove(id)".to_string(),
            ],
            direct_calls: Vec::new(),
            referenced_types: vec!["Id".to_string()],
            referenced_consts: Vec::new(),
            source_text: "pub struct Pool<T> { ... }".to_string(),
            span: ByteSpan::new(0, 0),
            is_builtin_std: true,
        },
        IndexedSymbol {
            kind: SymbolKind::Struct,
            name: "Id".to_string(),
            qualified_name: "std.arena.Id".to_string(),
            module: "std.arena".to_string(),
            file: "stdlib/std/arena.avo".to_string(),
            line: 10,
            end_line: 13,
            is_pub: true,
            signature: "pub struct Id<T>".to_string(),
            compact_decl: "pub struct Id<T> {\n    pub index: u32\n    pub generation: u32\n}".to_string(),
            contracts: Vec::new(),
            invariants: Vec::new(),
            members: vec![
                SymbolMember {
                    kind: "field".to_string(),
                    name: "index".to_string(),
                    signature: "pub index: u32".to_string(),
                    contracts: Vec::new(),
                },
                SymbolMember {
                    kind: "field".to_string(),
                    name: "generation".to_string(),
                    signature: "pub generation: u32".to_string(),
                    contracts: Vec::new(),
                },
            ],
            usage_examples: vec!["let node = pool.get(id)".to_string()],
            direct_calls: Vec::new(),
            referenced_types: Vec::new(),
            referenced_consts: Vec::new(),
            source_text: "pub struct Id<T> { pub index: u32\n pub generation: u32 }".to_string(),
            span: ByteSpan::new(0, 0),
            is_builtin_std: true,
        },
    ];
    symbols.extend(std_sys_symbols());
    symbols.extend(db_handle_symbols());
    symbols.push(tensor_symbol());
    symbols
}

fn tensor_symbol() -> IndexedSymbol {
    let mut symbol = std_fn(
        "std.tensor",
        "Tensor",
        "pub struct Tensor<T>",
        &[],
        "let out = matrix.matmul(vector)?",
    );
    symbol.kind = SymbolKind::Struct;
    symbol.members = [
        ("shape", "pub fn shape(self) -> [i64]"),
        ("to_list", "pub fn to_list(self) -> Result<[T], str>"),
        (
            "add",
            "pub fn add(self, rhs: Tensor<T>) -> Result<Tensor<T>, str>",
        ),
        (
            "matmul",
            "pub fn matmul(self, rhs: Tensor<T>) -> Result<Tensor<T>, str>",
        ),
        ("to_cpu", "pub fn to_cpu(self) -> Result<Tensor<T>, str>"),
        (
            "to_cuda",
            "pub fn to_cuda(self, ordinal: i64) -> Result<Tensor<T>, str>",
        ),
        ("device_type", "pub fn device_type(self) -> i64"),
        ("device_id", "pub fn device_id(self) -> i64"),
        (
            "to_dlpack",
            "pub fn to_dlpack(self) -> Result<py.Object, PyError>",
        ),
    ]
    .into_iter()
    .map(|(name, signature)| SymbolMember {
        kind: "method".into(),
        name: name.into(),
        signature: signature.into(),
        contracts: Vec::new(),
    })
    .collect();
    symbol
}

fn db_handle_symbols() -> Vec<IndexedSymbol> {
    const QUERY: (&str, &str) = (
        "query",
        "pub async fn query(self, sql: str, params: [str?]) -> Result<[[str?]], str>",
    );
    type Methods = &'static [(&'static str, &'static str)];
    const HANDLES: &[(&str, &str, Methods)] = &[
        (
            "Pool",
            "let conn = await pool.acquire()?",
            &[(
                "acquire",
                "pub async fn acquire(self) -> Result<Connection, str>",
            )],
        ),
        (
            "Connection",
            "defer conn.release()",
            &[
                ("release", "pub fn release(self)"),
                (
                    "begin",
                    "pub async fn begin(self) -> Result<Transaction, str>",
                ),
                QUERY,
            ],
        ),
        (
            "Transaction",
            "let id = await tx.insert(\"users\", {\"email\": email, \"age\": age})?",
            &[
                (
                    "insert",
                    "pub async fn insert(self, table: str, row) -> Result<i64, str>",
                ),
                QUERY,
                ("commit", "pub async fn commit(self) -> Result<(), str>"),
                ("rollback", "pub async fn rollback(self) -> Result<(), str>"),
            ],
        ),
    ];
    HANDLES
        .iter()
        .map(|(name, example, methods)| {
            let mut symbol = std_fn("std.db", name, &format!("pub struct {name}"), &[], example);
            symbol.kind = SymbolKind::Struct;
            symbol.members = methods
                .iter()
                .map(|(name, signature)| SymbolMember {
                    kind: "method".into(),
                    name: (*name).into(),
                    signature: (*signature).into(),
                    contracts: Vec::new(),
                })
                .collect();
            symbol
        })
        .collect()
}

/// Built-in system and network functions as typed in `lower/std_sys.rs`.
fn std_sys_symbols() -> Vec<IndexedSymbol> {
    const ENTRIES: &[(&str, &str, &str, &str)] = &[
        (
            "std.tensor",
            "from_list",
            "pub fn from_list<T>(values: [T], shape: [i64]) -> Result<Tensor<T>, str>",
            "let m = tensor.from_list<f32>(values, [rows, cols])?",
        ),
        (
            "std.tensor",
            "from_dlpack",
            "pub fn from_dlpack<T>(value: py.Object) -> Result<Tensor<T>, PyError>",
            "let t = tensor.from_dlpack<f32>(py_tensor)?",
        ),
        (
            "std.db",
            "sqlite",
            "pub fn sqlite(path: str, capacity: i64) -> Result<Pool, str>",
            "let pool = db.sqlite(\":memory:\", 1)?",
        ),
        (
            "std.db",
            "postgres",
            "pub fn postgres(dsn: str, capacity: i64) -> Result<Pool, str>",
            "let pool = db.postgres(dsn, 4)?",
        ),
        (
            "std.net",
            "connect",
            "pub async fn connect(address: str) -> Result<Stream, str>",
            "let socket = await net.connect(address)?",
        ),
        (
            "std.net",
            "connect_tls",
            "pub async fn connect_tls(address: str, server_name: str, ca_file: str) -> Result<Stream, str>",
            "let socket = await net.connect_tls(address, host, ca)?",
        ),
        (
            "std.net",
            "listen",
            "pub fn listen(address: str) -> Result<Listener, str>",
            "let listener = net.listen(\"127.0.0.1:0\")?",
        ),
        (
            "std.net",
            "listen_tls",
            "pub fn listen_tls(address: str, cert_file: str, key_file: str) -> Result<Listener, str>",
            "let listener = net.listen_tls(address, cert, key)?",
        ),
        (
            "std.net",
            "accept",
            "pub async fn accept(listener: Listener) -> Result<Stream, str>",
            "let socket = await net.accept(listener)?",
        ),
        (
            "std.net",
            "address",
            "pub fn address(listener: Listener) -> Result<str, str>",
            "let address = net.address(listener)?",
        ),
        (
            "std.net",
            "read",
            "pub async fn read(stream: Stream, max_bytes: i64) -> Result<[i64], str>",
            "let bytes = await net.read(socket, 1024)?",
        ),
        (
            "std.net",
            "write",
            "pub async fn write(stream: Stream, bytes: [i64]) -> Result<(), str>",
            "let _ = await net.write(socket, bytes)?",
        ),
        (
            "std.http",
            "request",
            "pub async fn request(method: str, url: str, body: str) -> Result<(i64, str), str>",
            "let response = await http.request(\"POST\", url, body)?",
        ),
        (
            "std.http",
            "request_with_options",
            "pub async fn request_with_options(method: str, url: str, body: str, ca_file: str, http2_prior_knowledge: bool) -> Result<(i64, str), str>",
            "let response = await http.request_with_options(\"GET\", url, \"\", ca, false)?",
        ),
        (
            "std.http",
            "listen",
            "pub fn listen(address: str) -> Result<Server, str>",
            "let server = http.listen(\"127.0.0.1:0\")?",
        ),
        (
            "std.http",
            "listen_tls",
            "pub fn listen_tls(address: str, cert_file: str, key_file: str) -> Result<Server, str>",
            "let server = http.listen_tls(address, cert, key)?",
        ),
        (
            "std.http",
            "accept",
            "pub async fn accept(server: Server) -> Result<Request, str>",
            "let request = await http.accept(server)?",
        ),
        (
            "std.http",
            "address",
            "pub fn address(server: Server) -> Result<str, str>",
            "let address = http.address(server)?",
        ),
        (
            "std.http",
            "method",
            "pub fn method(request: Request) -> str",
            "let method = http.method(request)",
        ),
        (
            "std.http",
            "target",
            "pub fn target(request: Request) -> str",
            "let target = http.target(request)",
        ),
        (
            "std.http",
            "body",
            "pub fn body(request: Request) -> str",
            "let body = http.body(request)",
        ),
        (
            "std.http",
            "protocol",
            "pub fn protocol(request: Request) -> str",
            "let protocol = http.protocol(request)",
        ),
        (
            "std.http",
            "respond",
            "pub fn respond(request: Request, status: i64, body: str) -> Result<(), str>",
            "let _ = http.respond(request, 200, body)?",
        ),
        (
            "std.env",
            "args",
            "pub fn args() -> [str]",
            "let argv = env.args() // argv[0] is the program",
        ),
        (
            "std.env",
            "var",
            "pub fn var(name: str) -> str?",
            "let home = env.var(\"HOME\") ?? \".\"",
        ),
        (
            "std.io",
            "eprint",
            "pub fn eprint(text: str)",
            "io.eprint(\"progress: \")",
        ),
        (
            "std.io",
            "eprintln",
            "pub fn eprintln(text: str)",
            "io.eprintln(\"error: {msg}\")",
        ),
        (
            "std.io",
            "read_line",
            "pub fn read_line() -> Result<str?, std.io.IoError>",
            "let line = std.io.read_line()",
        ),
        (
            "std.process",
            "exit",
            "pub fn exit(code: i64)",
            "process.exit(2)",
        ),
        (
            "std.fs",
            "read_text",
            "pub fn read_text(path: str) -> Result<str, str>",
            "let raw = fs.read_text(\"config.json\")?",
        ),
        (
            "std.fs",
            "read_lines",
            "pub fn read_lines(path: str) -> Result<[str], str>",
            "let lines = fs.read_lines(p) ?? []",
        ),
        (
            "std.fs",
            "write_text",
            "pub fn write_text(path: str, text: str) -> Result<(), str>",
            "fs.write_text(\"out.txt\", \"hello\")?",
        ),
        (
            "std.fs",
            "write_new",
            "pub fn write_new(path: str, text: str) -> Result<(), str>",
            "fs.write_new(\"out.txt\", \"hello\")? // AlreadyExists if present",
        ),
        (
            "std.fs",
            "rename_new",
            "pub fn rename_new(from: str, to: str) -> Result<(), str>",
            "fs.rename_new(tmp, \"out.txt\")? // never replaces \"out.txt\"",
        ),
        (
            "std.fs",
            "append_text",
            "pub fn append_text(path: str, text: str) -> Result<(), str>",
            "fs.append_text(log, \"line\n\")?",
        ),
        (
            "std.fs",
            "exists",
            "pub fn exists(path: str) -> bool",
            "if fs.exists(p) { ... }",
        ),
        (
            "std.fs",
            "is_file",
            "pub fn is_file(path: str) -> bool",
            "fs.is_file(p)",
        ),
        (
            "std.fs",
            "is_dir",
            "pub fn is_dir(path: str) -> bool",
            "fs.is_dir(p)",
        ),
        (
            "std.fs",
            "create_dir",
            "pub fn create_dir(path: str) -> Result<(), str>",
            "fs.create_dir(path.join(root, \"a/b\"))?",
        ),
        (
            "std.fs",
            "list_dir",
            "pub fn list_dir(path: str) -> Result<[str], str>",
            "let names = fs.list_dir(dir)?",
        ),
        (
            "std.fs",
            "file_size",
            "pub fn file_size(path: str) -> Result<i64, str>",
            "let bytes = fs.file_size(p)?",
        ),
        (
            "std.fs",
            "modified_ms",
            "pub fn modified_ms(path: str) -> Result<i64, str>",
            "let ms = fs.modified_ms(p)?",
        ),
        (
            "std.fs",
            "copy",
            "pub fn copy(from: str, to: str) -> Result<i64, str>",
            "fs.copy(src, dst)?",
        ),
        (
            "std.fs",
            "rename",
            "pub fn rename(from: str, to: str) -> Result<(), str>",
            "fs.rename(tmp, final_path)?",
        ),
        (
            "std.fs",
            "remove_file",
            "pub fn remove_file(path: str) -> Result<(), str>",
            "fs.remove_file(p)?",
        ),
        (
            "std.fs",
            "remove_dir",
            "pub fn remove_dir(path: str) -> Result<(), str>",
            "fs.remove_dir(empty_dir)?",
        ),
        (
            "std.fs",
            "remove_dir_all",
            "pub fn remove_dir_all(path: str) -> Result<(), str>",
            "fs.remove_dir_all(scratch)?",
        ),
        (
            "std.fs",
            "temp_dir",
            "pub fn temp_dir() -> str",
            "let tmp = path.join(fs.temp_dir(), \"work\")",
        ),
        (
            "std.fs",
            "current_dir",
            "pub fn current_dir() -> Result<str, str>",
            "let cwd = fs.current_dir()?",
        ),
        (
            "std.path",
            "join",
            "pub fn join(base: str, child: str) -> str",
            "let p = path.join(dir, \"notes.txt\")",
        ),
        (
            "std.path",
            "parent",
            "pub fn parent(path: str) -> str?",
            "let dir = path.parent(p) ?? \".\"",
        ),
        (
            "std.path",
            "file_name",
            "pub fn file_name(path: str) -> str?",
            "path.file_name(\"a/b.txt\") == Some(\"b.txt\")",
        ),
        (
            "std.path",
            "stem",
            "pub fn stem(path: str) -> str?",
            "path.stem(\"a/b.tar.gz\") == Some(\"b.tar\")",
        ),
        (
            "std.path",
            "extension",
            "pub fn extension(path: str) -> str?",
            "path.extension(\"a/b.tar.gz\") == Some(\"gz\")",
        ),
        (
            "std.path",
            "with_extension",
            "pub fn with_extension(path: str, ext: str) -> str",
            "path.with_extension(\"r.txt\", \"md\")",
        ),
        (
            "std.path",
            "is_absolute",
            "pub fn is_absolute(path: str) -> bool",
            "path.is_absolute(\"/tmp\")",
        ),
        (
            "std.path",
            "normalize",
            "pub fn normalize(path: str) -> str",
            "path.normalize(\"a/./b/../c\") == \"a/c\"",
        ),
        (
            "std.path",
            "components",
            "pub fn components(path: str) -> [str]",
            "path.components(\"/usr/bin\")",
        ),
        (
            "std.path",
            "to_native",
            "pub fn to_native(path: str) -> str",
            "let shown = path.to_native(p)",
        ),
        (
            "std.path",
            "separator",
            "pub fn separator() -> str",
            "path.separator()",
        ),
        (
            "std.time",
            "now",
            "pub fn now() -> Instant",
            "let start = time.now()",
        ),
        (
            "std.time",
            "unix_ms",
            "pub fn unix_ms() -> i64",
            "let stamp = time.unix_ms()",
        ),
        (
            "std.time",
            "sleep",
            "pub fn sleep(d: Duration)",
            "time.sleep(time.ms(20))",
        ),
        (
            "std.time",
            "sec",
            "pub fn sec(n: i64) -> Duration",
            "let d = time.sec(3)",
        ),
        (
            "std.time",
            "ms",
            "pub fn ms(n: i64) -> Duration",
            "let d = time.ms(250)",
        ),
        (
            "std.time",
            "us",
            "pub fn us(n: i64) -> Duration",
            "let d = time.us(12)",
        ),
        (
            "std.time",
            "ns",
            "pub fn ns(n: i64) -> Duration",
            "let d = time.ns(800)",
        ),
        (
            "std.time",
            "secs_f64",
            "pub fn secs_f64(s: f64) -> Duration",
            "let d = time.secs_f64(0.25)",
        ),
    ];
    let mut out: Vec<IndexedSymbol> = ENTRIES
        .iter()
        .map(|(module, name, sig, example)| std_fn(module, name, sig, &[], example))
        .collect();
    for (name, decl, members, example) in [
        (
            "Duration",
            "pub struct Duration  // signed nanoseconds; +, -, ==, <",
            &[
                "pub fn as_nanos(self) -> i64",
                "pub fn as_micros(self) -> i64",
                "pub fn as_millis(self) -> i64",
                "pub fn as_secs(self) -> i64",
                "pub fn as_secs_f64(self) -> f64",
                "pub fn mul(self, k: i64) -> Duration",
                "pub fn div(self, k: i64) -> Duration",
                "pub fn abs(self) -> Duration",
                "pub fn to_str(self) -> str",
            ][..],
            "let budget = time.sec(1) + time.ms(500)",
        ),
        (
            "Instant",
            "pub struct Instant  // monotonic clock reading; ==, <",
            &[
                "pub fn elapsed(self) -> Duration",
                "pub fn since(self, earlier: Instant) -> Duration",
                "pub fn plus(self, d: Duration) -> Instant",
            ][..],
            "let took = start.elapsed()",
        ),
    ] {
        let mut sym = std_fn("std.time", name, decl, &[], example);
        sym.kind = SymbolKind::Struct;
        sym.members = members
            .iter()
            .map(|sig| SymbolMember {
                kind: "method".to_string(),
                name: sig
                    .trim_start_matches("pub fn ")
                    .split('(')
                    .next()
                    .unwrap_or("")
                    .to_string(),
                signature: sig.to_string(),
                contracts: Vec::new(),
            })
            .collect();
        out.push(sym);
    }
    out
}
