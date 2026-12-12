//! Automatic WASI 0.2 Component Model **WIT** (WebAssembly Interface Types) Generator & Verifier
//! (Week 38, RFC-0003 §4.2).
//!
//! Because Avocet's `pub struct`, `pub enum`, and `pub fn` signatures are pure value types
//! without raw pointers or explicit lifetimes, they project losslessly into WASI Component Model
//! WIT (`record`, `enum`, `variant`, `option`, `result`, `list`, `tuple`, `func`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use avocet_hir::{HirEnum, HirEnumVariantKind, HirStruct, Ty};
use avocet_mir::{MirFn, MirProgram};

/// Options controlling WIT package/interface/world generation.
#[derive(Clone, Debug)]
pub struct WitOptions {
    /// WIT package namespace (default: `"avocet"`).
    pub namespace: String,
    /// WIT package/world name (converted to kebab-case).
    pub package_name: String,
    /// Optional semver package version (default: `Some("0.1.0")`).
    pub version: Option<String>,
    /// Exported interface name (default: `"exports"`).
    pub interface_name: String,
}

impl WitOptions {
    pub fn for_module(module_name: &str) -> Self {
        Self {
            namespace: "avocet".to_string(),
            package_name: to_wit_ident(module_name),
            version: Some("0.1.0".to_string()),
            interface_name: "exports".to_string(),
        }
    }
}

/// Summary of generated WIT definitions for diagnostics and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WitGenerationReport {
    pub package_id: String,
    pub world_name: String,
    pub interface_name: String,
    pub records: Vec<String>,
    pub enums: Vec<String>,
    pub variants: Vec<String>,
    pub functions: Vec<String>,
    /// Unescaped WIT export names mapped to their original core functions.
    pub core_exports: BTreeMap<String, String>,
    pub wit_text: String,
}

/// WIT reserved keywords that must be escaped with `%` when used as identifiers.
const WIT_KEYWORDS: &[&str] = &[
    "use",
    "type",
    "func",
    "u8",
    "u16",
    "u32",
    "u64",
    "s8",
    "s16",
    "s32",
    "s64",
    "f32",
    "f64",
    "char",
    "record",
    "resource",
    "own",
    "borrow",
    "flags",
    "variant",
    "enum",
    "union",
    "bool",
    "string",
    "option",
    "result",
    "future",
    "stream",
    "list",
    "tuple",
    "as",
    "from",
    "static",
    "interface",
    "world",
    "package",
    "import",
    "export",
    "include",
    "with",
];

/// Converts an Avocet identifier (`PascalCase`, `snake_case`, or dotted) into a canonical
/// WIT `kebab-case` identifier, escaping WIT keywords with `%` if necessary.
pub fn to_wit_ident(raw: &str) -> String {
    if raw == "std.io.IoError" {
        return "std-io-error".to_string();
    }
    let base = raw.rsplit('.').next().unwrap_or(raw);
    let mut out = String::with_capacity(base.len() + 4);
    let mut prev_was_lower_or_digit = false;
    let mut prev_was_sep = true;

    for ch in base.chars() {
        if ch == '_' || ch == '-' || ch == ' ' || ch == '/' {
            if !prev_was_sep && !out.is_empty() {
                out.push('-');
                prev_was_sep = true;
            }
            prev_was_lower_or_digit = false;
        } else if ch.is_ascii_uppercase() {
            if prev_was_lower_or_digit && !prev_was_sep {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
            prev_was_lower_or_digit = false;
            prev_was_sep = false;
        } else if ch.is_ascii_alphanumeric() {
            if prev_was_sep && ch.is_ascii_digit() {
                // WIT requires a letter at the start of every hyphen-separated segment.
                out.push_str(if out.is_empty() { "item" } else { "n" });
            }
            out.push(ch.to_ascii_lowercase());
            prev_was_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
            prev_was_sep = false;
        }
    }

    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        out.push_str("item");
    }
    if WIT_KEYWORDS.contains(&out.as_str()) {
        format!("%{out}")
    } else {
        out
    }
}

/// Formats a WIT type spelling. [`generate_wit`] checks which types the canonical ABI supports.
pub fn ty_to_wit(ty: &Ty) -> String {
    match ty {
        Ty::Bool => "bool".to_string(),
        Ty::I8 => "s8".to_string(),
        Ty::I16 => "s16".to_string(),
        Ty::I32 => "s32".to_string(),
        Ty::I64 => "s64".to_string(),
        Ty::U8 => "u8".to_string(),
        Ty::U16 => "u16".to_string(),
        Ty::U32 => "u32".to_string(),
        Ty::U64 => "u64".to_string(),
        Ty::F32 => "f32".to_string(),
        Ty::F64 => "f64".to_string(),
        Ty::Str => "string".to_string(),
        Ty::List(inner) => format!("list<{}>", ty_to_wit(inner)),
        Ty::Map { key, value } => format!("list<tuple<{}, {}>>", ty_to_wit(key), ty_to_wit(value)),
        Ty::Tuple(elems) => {
            if elems.is_empty() {
                "tuple<>".to_string()
            } else {
                let parts: Vec<String> = elems.iter().map(ty_to_wit).collect();
                format!("tuple<{}>", parts.join(", "))
            }
        }
        Ty::Optional(inner) => format!("option<{}>", ty_to_wit(inner)),
        Ty::Result { ok, err } => match (ok.as_ref(), err.as_ref()) {
            (Ty::Unit, Ty::Unit) => "result".to_string(),
            (Ty::Unit, e) => format!("result<_, {}>", ty_to_wit(e)),
            (o, Ty::Unit) => format!("result<{}>", ty_to_wit(o)),
            (o, e) => format!("result<{}, {}>", ty_to_wit(o), ty_to_wit(e)),
        },
        Ty::Named { name, .. } => to_wit_ident(name),
        Ty::Unit | Ty::Error | Ty::Fn { .. } => "s64".to_string(),
    }
}

fn unsupported_component_type(ty: &Ty) -> Option<&Ty> {
    match ty {
        Ty::Map { .. } | Ty::Fn { .. } | Ty::Unit | Ty::Error => Some(ty),
        Ty::Named { args, .. } if !args.is_empty() => Some(ty),
        Ty::List(inner) | Ty::Optional(inner) => unsupported_component_type(inner),
        Ty::Tuple(elems) if elems.is_empty() => Some(ty),
        Ty::Tuple(elems) => elems.iter().find_map(unsupported_component_type),
        Ty::Result { ok, err } => [ok.as_ref(), err.as_ref()]
            .into_iter()
            .filter(|arm| **arm != Ty::Unit)
            .find_map(unsupported_component_type),
        _ => None,
    }
}

fn validate_component_types<'a>(
    declaration: &str,
    types: impl IntoIterator<Item = &'a Ty>,
) -> Result<(), String> {
    if let Some(ty) = types.into_iter().find_map(unsupported_component_type) {
        return Err(format!(
            "WIT export '{declaration}' uses type '{ty}', which is unsupported by the WebAssembly component ABI"
        ));
    }
    Ok(())
}

fn validate_component_function(f: &MirFn) -> Result<(), String> {
    let ret = &f.sig.return_type;
    validate_component_types(
        &f.cfg.name,
        f.sig
            .params
            .iter()
            .map(|p| &p.ty)
            .chain((ret != &Ty::Unit).then_some(ret)),
    )
}

/// Generates a complete, verified WASI 0.2 Component Model WIT specification from `program`.
pub fn generate_wit(
    program: &MirProgram,
    options: &WitOptions,
) -> Result<WitGenerationReport, String> {
    let pkg_name = to_wit_ident(&options.package_name);
    let iface_name = to_wit_ident(&options.interface_name);
    let world_name = pkg_name.clone();
    let package_id = match &options.version {
        Some(ver) => format!("{}:{pkg_name}@{ver}", options.namespace),
        None => format!("{}:{pkg_name}", options.namespace),
    };

    let mut records = Vec::new();
    let mut enums = Vec::new();
    let mut variants = Vec::new();
    let mut functions = Vec::new();
    let mut core_exports = BTreeMap::new();
    let mut record_export = |wit_name: String, core_name: &str| {
        core_exports.insert(
            wit_name.trim_start_matches('%').to_owned(),
            core_name.to_owned(),
        );
        functions.push(wit_name);
    };

    let mut out = String::new();
    let _ = writeln!(
        out,
        "// Auto-generated by Avocet WASM Component Model backend (RFC-0003 §4.2)"
    );
    let _ = writeln!(out, "package {package_id};\n");
    let _ = writeln!(out, "interface {iface_name} {{");

    // 1. Export all non-generic `pub struct` declarations as WIT `record`.
    for s in program.structs.iter().chain(
        program
            .imported_structs
            .iter()
            .filter(|s| s.name == "std.io.IoError"),
    ) {
        if !s.is_pub || !s.generic_params.is_empty() {
            continue;
        }
        validate_component_types(&s.name, s.fields.iter().map(|field| &field.ty))?;
        emit_wit_record(&mut out, s, &mut records);
    }

    // 2. Export all non-generic `pub enum` declarations as WIT `enum` or `variant`.
    for e in &program.enums {
        if !e.is_pub || !e.generic_params.is_empty() {
            continue;
        }
        for variant in &e.variants {
            match &variant.kind {
                HirEnumVariantKind::Unit => {}
                HirEnumVariantKind::Tuple(types) => validate_component_types(&e.name, types)?,
                HirEnumVariantKind::Struct(fields) => {
                    validate_component_types(&e.name, fields.iter().map(|field| &field.ty))?
                }
            }
        }
        emit_wit_enum_or_variant(&mut out, e, &mut records, &mut enums, &mut variants);
    }

    // 3. Export all non-generic `pub fn` declarations (excluding entry-point `main`).
    for f in &program.functions {
        if !f.sig.is_pub || !f.sig.generic_params.is_empty() || f.sig.name == "main" {
            continue;
        }
        validate_component_function(f)?;
        record_export(emit_wit_func(&mut out, f), &f.cfg.name);
    }

    // 4. Export public inherent methods on `pub struct` / `pub enum` as `<type>-<method>` funcs.
    let pub_type_names: BTreeSet<&str> = program
        .structs
        .iter()
        .filter(|s| s.is_pub && s.generic_params.is_empty())
        .map(|s| s.name.as_str())
        .chain(
            program
                .enums
                .iter()
                .filter(|e| e.is_pub && e.generic_params.is_empty())
                .map(|e| e.name.as_str()),
        )
        .collect();
    for imp in &program.impls {
        if !imp.generic_params.is_empty() {
            continue;
        }
        let target_name = match &imp.target_type {
            Ty::Named { name, .. } => name.as_str(),
            _ => continue,
        };
        if !pub_type_names.contains(target_name) {
            continue;
        }
        for m in &imp.methods {
            if !m.sig.is_pub || !m.sig.generic_params.is_empty() {
                continue;
            }
            validate_component_function(m)?;
            record_export(emit_wit_method(&mut out, target_name, m), &m.cfg.name);
        }
    }

    out.push_str("}\n\n");
    let _ = writeln!(out, "world {world_name} {{");
    let _ = writeln!(out, "    export {iface_name};");
    out.push_str("}\n");

    verify_wit(&out)?;

    Ok(WitGenerationReport {
        package_id,
        world_name,
        interface_name: iface_name,
        records,
        enums,
        variants,
        functions,
        core_exports,
        wit_text: out,
    })
}

fn emit_wit_record(out: &mut String, s: &HirStruct, records: &mut Vec<String>) {
    let wname = to_wit_ident(&s.name);
    records.push(wname.clone());
    for inv in &s.invariants {
        let raw = inv.raw_text.trim();
        let body = raw.strip_prefix("invariant").map(str::trim).unwrap_or(raw);
        let _ = writeln!(out, "    /// invariant {body}");
    }
    let _ = writeln!(out, "    record {wname} {{");
    for field in &s.fields {
        let _ = writeln!(
            out,
            "        {}: {},",
            to_wit_ident(&field.name),
            ty_to_wit(&field.ty)
        );
    }
    out.push_str("    }\n\n");
}

fn emit_wit_enum_or_variant(
    out: &mut String,
    e: &HirEnum,
    records: &mut Vec<String>,
    enums: &mut Vec<String>,
    variants: &mut Vec<String>,
) {
    let wname = to_wit_ident(&e.name);
    let all_unit = e
        .variants
        .iter()
        .all(|v| matches!(v.kind, HirEnumVariantKind::Unit));

    if all_unit {
        enums.push(wname.clone());
        let _ = writeln!(out, "    enum {wname} {{");
        for v in &e.variants {
            let _ = writeln!(out, "        {},", to_wit_ident(&v.name));
        }
        out.push_str("    }\n\n");
        return;
    }

    // Emit auxiliary payload records for struct-like enum variants before the variant itself.
    let mut struct_variant_records: Vec<(String, String)> = Vec::new();
    for v in &e.variants {
        if let HirEnumVariantKind::Struct(fields) = &v.kind {
            let rec_name = format!(
                "{}-{}-payload",
                wname.trim_start_matches('%'),
                to_wit_ident(&v.name).trim_start_matches('%')
            );
            records.push(rec_name.clone());
            let _ = writeln!(out, "    record {rec_name} {{");
            for f in fields {
                let _ = writeln!(
                    out,
                    "        {}: {},",
                    to_wit_ident(&f.name),
                    ty_to_wit(&f.ty)
                );
            }
            out.push_str("    }\n\n");
            struct_variant_records.push((v.name.clone(), rec_name));
        }
    }

    variants.push(wname.clone());
    let _ = writeln!(out, "    variant {wname} {{");
    for v in &e.variants {
        let vname = to_wit_ident(&v.name);
        match &v.kind {
            HirEnumVariantKind::Unit => {
                let _ = writeln!(out, "        {vname},");
            }
            HirEnumVariantKind::Tuple(tys) if tys.len() == 1 => {
                let _ = writeln!(out, "        {vname}({}),", ty_to_wit(&tys[0]));
            }
            HirEnumVariantKind::Tuple(tys) => {
                let parts: Vec<String> = tys.iter().map(ty_to_wit).collect();
                let _ = writeln!(out, "        {vname}(tuple<{}>),", parts.join(", "));
            }
            HirEnumVariantKind::Struct(_) => {
                let rec = struct_variant_records
                    .iter()
                    .find(|(vn, _)| vn == &v.name)
                    .map(|(_, r)| r.as_str())
                    .unwrap_or("s64");
                let _ = writeln!(out, "        {vname}({rec}),");
            }
        }
    }
    out.push_str("    }\n\n");
}

fn emit_wit_func(out: &mut String, f: &MirFn) -> String {
    let wname = to_wit_ident(&f.sig.name);
    for ct in &f.sig.contract_texts {
        let _ = writeln!(out, "    /// {}", ct.trim());
    }
    let mut params = Vec::with_capacity(f.sig.params.len());
    let mut mut_return_tys = Vec::new();
    for p in &f.sig.params {
        let pty = ty_to_wit(&p.ty);
        params.push(format!("{}: {pty}", to_wit_ident(&p.name)));
        if p.is_mut {
            mut_return_tys.push(pty);
        }
    }
    let ret_part = format_wit_return(&f.sig.return_type, &mut_return_tys);
    let _ = writeln!(out, "    {wname}: func({}){ret_part};", params.join(", "));
    wname
}

fn emit_wit_method(out: &mut String, target_name: &str, m: &MirFn) -> String {
    let wname = to_wit_ident(&format!("{target_name}_{}", m.sig.name));
    for ct in &m.sig.contract_texts {
        let _ = writeln!(out, "    /// {}", ct.trim());
    }
    let mut params = Vec::with_capacity(m.sig.params.len());
    let mut mut_return_tys = Vec::new();
    for p in &m.sig.params {
        let pty = if p.is_self {
            to_wit_ident(target_name)
        } else {
            ty_to_wit(&p.ty)
        };
        let pname = if p.is_self {
            "self-val".to_string()
        } else {
            to_wit_ident(&p.name)
        };
        params.push(format!("{pname}: {pty}"));
        if p.is_mut {
            mut_return_tys.push(pty);
        }
    }
    let ret_part = format_wit_return(&m.sig.return_type, &mut_return_tys);
    let _ = writeln!(out, "    {wname}: func({}){ret_part};", params.join(", "));
    wname
}

fn format_wit_return(ret_ty: &Ty, mut_return_tys: &[String]) -> String {
    let mut all = Vec::new();
    if *ret_ty != Ty::Unit {
        all.push(ty_to_wit(ret_ty));
    }
    all.extend(mut_return_tys.iter().cloned());
    match all.len() {
        0 => String::new(),
        1 => format!(" -> {}", all[0]),
        _ => format!(" -> tuple<{}>", all.join(", ")),
    }
}

/// Parses and resolves the generated WIT package, including its interface and world.
pub fn verify_wit(wit: &str) -> Result<(), String> {
    let mut resolve = wit_parser::Resolve::default();
    let id = resolve
        .push_str("avocet.wit", wit)
        .map_err(|error| format!("WIT verify error: {error:#}"))?;
    let package = &resolve.packages[id];
    if package.interfaces.is_empty() {
        return Err("WIT verify error: missing `interface` declaration".to_string());
    }
    if package.worlds.is_empty() {
        return Err("WIT verify error: missing `world` declaration".to_string());
    }
    Ok(())
}
