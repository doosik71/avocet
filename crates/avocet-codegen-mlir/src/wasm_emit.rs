//! Zero-Dependency WebAssembly Core 1.0 (`.wasm`) & WASI 0.2 Component Model Binary Encoder
//! (Week 38, RFC-0003 §4.2).
//!
//! Compiles a lowered single-threaded WASM [`MlirModule`] directly into:
//! 1. **Executable Core WebAssembly 1.0 binary (`.wasm`)** — runnable directly in Node.js V8
//!    (`WebAssembly.instantiate`) and Python (`wasmtime.Module`). Programs that print import
//!    WASI Preview 1 stdout and run through a WASI-enabled host.
//!    Includes linear memory (`"memory"`), Canonical ABI `"cabi_realloc"`, pure non-atomic
//!    single-threaded Perceus RC helpers (`0` atomic instructions), embedded `"avocet.wit"`
//!    custom section, and exports for every `pub fn`.
//! 2. **WASI Component Model binary (`.component.wasm`)** with canonical lifts for
//!    the exported WIT functions and Preview 2 adapters for Preview 1 imports.

use std::collections::{BTreeSet, HashMap};

use crate::dialect::{
    ArithFloatBinOp, ArithIntBinOp, CmpFPred, CmpIPred, MlirAttr, MlirFunc, MlirModule, MlirOp,
    MlirTerminator, MlirType, MlirValue,
};
use crate::wasm_pool::{
    self, FN_POOL_CLEAR, FN_POOL_FIND, FN_POOL_INSERT, FN_POOL_NEW, FN_POOL_REMOVE, FN_POOL_UNIQUE,
};
use crate::wasm_system::{self, Operation, Return as SystemReturn, Value as SystemValue};
use crate::wit::{WitGenerationReport, to_wit_ident};

// ============================================================================
// WebAssembly Binary Constants (Core 1.0 & Component Model 0.2)
// ============================================================================

const WASM_CORE_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];

const SEC_CUSTOM: u8 = 0;
const SEC_TYPE: u8 = 1;
const SEC_IMPORT: u8 = 2;
const SEC_FUNCTION: u8 = 3;
const SEC_MEMORY: u8 = 5;
const SEC_GLOBAL: u8 = 6;
const SEC_EXPORT: u8 = 7;
const SEC_CODE: u8 = 10;
const SEC_DATA: u8 = 11;

pub(super) const FN_ALLOC: u32 = 1;
pub(super) const FN_RC_INC: u32 = 2;
pub(super) const FN_RC_DEC: u32 = 3;
pub(super) const FN_LIST_NEW: u32 = 4;
pub(super) const FN_LIST_PUSH: u32 = 5;
pub(super) const FN_LIST_UNIQUE: u32 = 6;
const FN_FORMAT_INT: u32 = 7;
const FN_STR_EQ: u32 = FN_POOL_CLEAR + 1;
const FN_WRITE_STDOUT: u32 = FN_STR_EQ + 1; // only present when the module imports fd_write
pub(super) const LIST_BUFFER: u32 = 12;
const DATA_START: i32 = 32;
const IOVEC: i32 = 8;
const NWRITTEN: i32 = 16;
const NEWLINE: i32 = DATA_START;

const EXPORT_FUNC: u8 = 0x00;
const EXPORT_MEMORY: u8 = 0x02;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(super) enum WasmValType {
    I32 = 0x7F,
    I64 = 0x7E,
    F32 = 0x7D,
    F64 = 0x7C,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct WasmFuncSig {
    pub(super) params: Vec<WasmValType>,
    pub(super) results: Vec<WasmValType>,
}

/// Output artifact produced by the WebAssembly (`wasm32-wasip2`) backend.
#[derive(Clone, Debug)]
pub struct WasmBinaryOutput {
    /// Executable Core WebAssembly 1.0 binary (`.wasm`).
    pub core_wasm: Vec<u8>,
    /// Component Model binary (`.component.wasm`, header `\0asm\x0d\x00\x01\x00`).
    pub component_wasm: Vec<u8>,
    /// Names of all exported functions in `core_wasm`.
    pub exported_functions: Vec<String>,
}

fn mlir_ty_to_wasm(ty: &MlirType) -> WasmValType {
    match ty {
        MlirType::I1 | MlirType::I8 | MlirType::I16 | MlirType::I32 => WasmValType::I32,
        MlirType::I64 | MlirType::Index => WasmValType::I64,
        MlirType::F32 => WasmValType::F32,
        MlirType::F64 => WasmValType::F64,
        // All WASM32 linear-memory pointers, structs, lists, strings, memrefs are 32-bit offsets.
        MlirType::TensorDyn(_)
        | MlirType::MemRef0D(_)
        | MlirType::MemRefDyn(_)
        | MlirType::Vector { .. }
        | MlirType::AvocetObj
        | MlirType::AvocetStr
        | MlirType::AvocetList
        | MlirType::AvocetReuseToken
        | MlirType::AvocetTaskHandle
        | MlirType::AvocetPtr => WasmValType::I32,
    }
}

/// Compiles a lowered single-threaded WASM [`MlirModule`] into an executable Core `.wasm`
/// binary AND a WASI Component Model `.component.wasm` binary.
pub fn emit_wasm_binaries(
    module: &MlirModule,
    wit: &WitGenerationReport,
) -> Result<WasmBinaryOutput, String> {
    emit_wasm_module(module, wit, &HashMap::new())
}

pub(crate) fn emit_wasm_module(
    module: &MlirModule,
    wit: &WitGenerationReport,
    enum_tags: &HashMap<String, i32>,
) -> Result<WasmBinaryOutput, String> {
    let field_offsets = collect_struct_field_offsets(module);
    let mut sig_pool: Vec<WasmFuncSig> = Vec::new();
    let mut sig_map: HashMap<WasmFuncSig, u32> = HashMap::new();
    let mut intern_sig = |sig: WasmFuncSig| -> u32 {
        if let Some(&idx) = sig_map.get(&sig) {
            idx
        } else {
            let idx = sig_pool.len() as u32;
            sig_map.insert(sig.clone(), idx);
            sig_pool.push(sig);
            idx
        }
    };

    let uses = |is_builtin: fn(&str) -> bool| {
        module.functions.iter().any(|func| {
            func.blocks
                .iter()
                .any(|block| uses_builtin(&block.ops, is_builtin))
        })
    };
    let has_stdout = uses(|name| name == "print");
    let has_system =
        uses(|name| wasm_system::operation(name).is_some() || name == "std.time.Instant.elapsed");
    let sys_index = has_system.then_some(u32::from(has_stdout));
    let imports = u32::from(has_stdout) + u32::from(has_system);
    let fd_write_sig = has_stdout.then(|| {
        intern_sig(WasmFuncSig {
            params: vec![WasmValType::I32; 4],
            results: vec![WasmValType::I32],
        })
    });
    let system_sig = has_system.then(|| {
        intern_sig(WasmFuncSig {
            params: vec![I32, I32, I32, I32, I32, I64, I32],
            results: vec![],
        })
    });
    let mut data = vec![b'\n'];

    let mut func_type_indices: Vec<u32> = Vec::new();
    let mut code_bodies: Vec<Vec<u8>> = Vec::new();

    let realloc_sig = intern_sig(WasmFuncSig {
        params: vec![
            WasmValType::I32,
            WasmValType::I32,
            WasmValType::I32,
            WasmValType::I32,
        ],
        results: vec![WasmValType::I32],
    });
    let alloc_sig = intern_sig(WasmFuncSig {
        params: vec![WasmValType::I32],
        results: vec![WasmValType::I32],
    });
    let rc_sig = intern_sig(WasmFuncSig {
        params: vec![WasmValType::I32],
        results: vec![],
    });
    let list_new_sig = intern_sig(WasmFuncSig {
        params: vec![WasmValType::I64],
        results: vec![WasmValType::I32],
    });

    func_type_indices.push(realloc_sig);
    code_bodies.push(encode_cabi_realloc_body());

    func_type_indices.push(alloc_sig);
    code_bodies.push(encode_avocet_alloc_body(imports));

    func_type_indices.push(rc_sig);
    code_bodies.push(encode_avocet_rc_inc_body());

    func_type_indices.push(rc_sig);
    code_bodies.push(encode_avocet_rc_dec_body());

    func_type_indices.push(list_new_sig);
    code_bodies.push(encode_avocet_list_new_body(imports));

    func_type_indices.push(intern_sig(WasmFuncSig {
        params: vec![WasmValType::I32, WasmValType::I64],
        results: vec![],
    }));
    code_bodies.push(encode_list_push_body(imports));
    func_type_indices.push(intern_sig(WasmFuncSig {
        params: vec![WasmValType::I32, WasmValType::I32],
        results: vec![WasmValType::I32],
    }));
    code_bodies.push(encode_list_unique_body(imports));

    func_type_indices.push(list_new_sig);
    code_bodies.push(encode_format_int_body(imports));
    use WasmValType::{I32, I64};
    for (params, result, body) in [
        (vec![I64], Some(I32), wasm_pool::new(imports)),
        (vec![I32], Some(I32), wasm_pool::unique(imports)),
        (vec![I32, I32], Some(I64), wasm_pool::insert(imports)),
        (vec![I32, I64], Some(I32), wasm_pool::find(imports)),
        (vec![I32, I64], Some(I32), wasm_pool::remove(imports)),
        (vec![I32], None, wasm_pool::clear(imports)),
    ] {
        func_type_indices.push(intern_sig(WasmFuncSig {
            params,
            results: result.into_iter().collect(),
        }));
        code_bodies.push(body);
    }

    func_type_indices.push(intern_sig(WasmFuncSig {
        params: vec![I32; 2],
        results: vec![I32],
    }));
    code_bodies.push(encode_string_eq_body());
    if has_stdout {
        func_type_indices.push(intern_sig(WasmFuncSig {
            params: vec![WasmValType::I32; 2],
            results: vec![],
        }));
        code_bodies.push(encode_write_stdout_body());
    }
    let user_function_start = FN_WRITE_STDOUT + u32::from(has_stdout) + imports;

    // Index all user functions by name -> (wasm_func_idx, signature).
    let mut fn_index_map: HashMap<String, (u32, WasmFuncSig)> = HashMap::new();
    for (i, f) in module.functions.iter().enumerate() {
        let params: Vec<WasmValType> = f.params.iter().map(|p| mlir_ty_to_wasm(&p.ty)).collect();
        let results: Vec<WasmValType> = f.return_ty.iter().map(mlir_ty_to_wasm).collect();
        let sig = WasmFuncSig { params, results };
        let type_idx = intern_sig(sig.clone());
        func_type_indices.push(type_idx);
        fn_index_map.insert(f.name.clone(), (user_function_start + i as u32, sig));
    }

    // Compile each user `MlirFunc` to valid Core WASM bytecode.
    for f in &module.functions {
        let body = compile_mlir_func_to_wasm(
            f,
            &fn_index_map,
            &field_offsets,
            enum_tags,
            imports,
            sys_index,
            &mut data,
        )?;
        code_bodies.push(body);
    }

    let (resolve, world) = parse_component_wit(&wit.wit_text, false)?;
    let wrappers = crate::wasm_canonical::export_wrappers(&resolve, world, imports, |name| {
        let core_name = wit.core_exports.get(name)?;
        let function = module.functions.iter().find(|f| &f.name == core_name)?;
        fn_index_map
            .get(core_name)
            .map(|(index, _)| (*index, function))
    })?;
    let mut canonical_exports = Vec::new();
    for (name, sig, code) in wrappers {
        canonical_exports.push((name, imports + code_bodies.len() as u32));
        func_type_indices.push(intern_sig(sig));
        code_bodies.push(code);
    }

    // Assemble Core WebAssembly 1.0 binary sections.
    let mut wasm = Vec::with_capacity(4096);
    wasm.extend_from_slice(&WASM_CORE_HEADER);

    // Section 1: Type Section
    let mut type_sec = Vec::new();
    write_u32_leb(&mut type_sec, sig_pool.len() as u32);
    for sig in &sig_pool {
        type_sec.push(0x60); // functype
        write_u32_leb(&mut type_sec, sig.params.len() as u32);
        for &p in &sig.params {
            type_sec.push(p as u8);
        }
        write_u32_leb(&mut type_sec, sig.results.len() as u32);
        for &r in &sig.results {
            type_sec.push(r as u8);
        }
    }
    write_section(&mut wasm, SEC_TYPE, &type_sec);

    if imports != 0 {
        let mut payload = vec![imports as u8];
        for (module, function, signature) in [
            ("wasi_snapshot_preview1", "fd_write", fd_write_sig),
            (wasm_system::INTERFACE, "call", system_sig),
        ] {
            if let Some(signature) = signature {
                write_name(&mut payload, module);
                write_name(&mut payload, function);
                payload.push(0);
                write_u32_leb(&mut payload, signature);
            }
        }
        write_section(&mut wasm, SEC_IMPORT, &payload);
    }

    // Section 3: Function Section
    let mut fn_sec = Vec::new();
    write_u32_leb(&mut fn_sec, func_type_indices.len() as u32);
    for &ti in &func_type_indices {
        write_u32_leb(&mut fn_sec, ti);
    }
    write_section(&mut wasm, SEC_FUNCTION, &fn_sec);

    // Static strings are kept in the data segment and never reference counted.
    let data_end = u32::try_from(data.len())
        .ok()
        .and_then(|len| len.checked_add(DATA_START as u32))
        .ok_or("WASM static data exceeds the address space")?;
    let heap_start = data_end
        .checked_next_multiple_of(8)
        .ok_or("WASM static data leaves no space for the heap")?
        .max(65536);
    let mut mem_sec = vec![1, 0]; // one linear memory, minimum only
    write_u32_leb(&mut mem_sec, heap_start.div_ceil(65536).max(16));
    write_section(&mut wasm, SEC_MEMORY, &mem_sec);

    let mut glob_sec = vec![2]; // mutable heap pointer and immutable heap base
    for mutable in [1, 0] {
        glob_sec.extend([WasmValType::I32 as u8, mutable]);
        wasm_i32(&mut glob_sec, heap_start as i32);
        glob_sec.push(0x0B);
    }
    write_section(&mut wasm, SEC_GLOBAL, &glob_sec);

    // Section 7: Export Section (`memory`, `cabi_realloc`, and every non-private `pub fn`)
    let mut exports: Vec<(String, u8, u32)> = vec![
        ("memory".to_string(), EXPORT_MEMORY, 0),
        ("cabi_realloc".to_string(), EXPORT_FUNC, imports),
    ];
    let mut seen_export_names: BTreeSet<String> =
        BTreeSet::from(["memory".to_string(), "cabi_realloc".to_string()]);
    let mut exported_functions = Vec::new();

    for (i, f) in module.functions.iter().enumerate() {
        if f.is_private {
            continue;
        }
        let fn_idx = user_function_start + i as u32;
        if f.name == "main"
            && f.params.is_empty()
            && f.return_ty.is_none()
            && seen_export_names.insert("_start".to_string())
        {
            exports.push(("_start".to_string(), EXPORT_FUNC, fn_idx));
        }
        if seen_export_names.insert(f.name.clone()) {
            exports.push((f.name.clone(), EXPORT_FUNC, fn_idx));
            exported_functions.push(f.name.clone());
        }
        let kebab = to_wit_ident(&f.name);
        if kebab != f.name && seen_export_names.insert(kebab.clone()) {
            exports.push((kebab.clone(), EXPORT_FUNC, fn_idx));
            exported_functions.push(kebab);
        }
    }

    for (name, index) in canonical_exports {
        exports.push((name, EXPORT_FUNC, index));
    }

    let mut exp_sec = Vec::new();
    write_u32_leb(&mut exp_sec, exports.len() as u32);
    for (name, kind, idx) in &exports {
        write_name(&mut exp_sec, name);
        exp_sec.push(*kind);
        write_u32_leb(&mut exp_sec, *idx);
    }
    write_section(&mut wasm, SEC_EXPORT, &exp_sec);

    // Section 10: Code Section
    let mut code_sec = Vec::new();
    write_u32_leb(&mut code_sec, code_bodies.len() as u32);
    for body in &code_bodies {
        write_u32_leb(&mut code_sec, body.len() as u32);
        code_sec.extend_from_slice(body);
    }
    write_section(&mut wasm, SEC_CODE, &code_sec);

    let mut data_sec = vec![1, 0]; // one active data segment, memory 0
    wasm_i32(&mut data_sec, DATA_START);
    data_sec.push(0x0B);
    write_u32_leb(&mut data_sec, data.len() as u32);
    data_sec.extend(data);
    write_section(&mut wasm, SEC_DATA, &data_sec);

    // Section 0: Custom Section `"avocet.wit"` embedding the generated WIT specification
    let mut wit_sec = Vec::new();
    write_name(&mut wit_sec, "avocet.wit");
    wit_sec.extend_from_slice(wit.wit_text.as_bytes());
    write_section(&mut wasm, SEC_CUSTOM, &wit_sec);

    let component_wasm = wrap_as_wasm_component(&wasm, &wit.wit_text)?;

    Ok(WasmBinaryOutput {
        core_wasm: wasm,
        component_wasm,
        exported_functions,
    })
}

fn parse_component_wit(
    text: &str,
    system: bool,
) -> Result<(wit_parser::Resolve, wit_parser::WorldId), String> {
    let mut resolve = wit_parser::Resolve::default();
    let mut input = text.to_owned();
    if system {
        resolve
            .push_str("system.wit", wasm_system::WIT)
            .map_err(|e| format!("{e:#}"))?;
        let body = input.rfind('{').ok_or("expected a WIT world body")?;
        input.insert_str(
            body + 1,
            &format!("\n    import {};", wasm_system::INTERFACE),
        );
    }
    let package = resolve
        .push_str("avocet.wit", &input)
        .map_err(|e| format!("{e:#}"))?;
    let world = resolve
        .select_world(package, None)
        .map_err(|e| format!("{e:#}"))?;
    Ok((resolve, world))
}

/// Validates WIT types against the core exports and encodes canonical lifts for them.
pub fn wrap_as_wasm_component(core_wasm: &[u8], wit_text: &str) -> Result<Vec<u8>, String> {
    use wasi_preview1_component_adapter_provider::{
        WASI_SNAPSHOT_PREVIEW1_ADAPTER_NAME, WASI_SNAPSHOT_PREVIEW1_COMMAND_ADAPTER,
        WASI_SNAPSHOT_PREVIEW1_REACTOR_ADAPTER,
    };

    let mut wasi = false;
    let mut system = false;
    let mut command = false;
    for payload in wasmparser::Parser::new(0).parse_all(core_wasm) {
        match payload.map_err(|e| e.to_string())? {
            wasmparser::Payload::ImportSection(section) => {
                for import in section {
                    match import.map_err(|e| e.to_string())?.module {
                        WASI_SNAPSHOT_PREVIEW1_ADAPTER_NAME => wasi = true,
                        wasm_system::INTERFACE => system = true,
                        _ => {}
                    }
                }
            }
            wasmparser::Payload::ExportSection(section) => {
                for export in section {
                    if export.map_err(|e| e.to_string())?.name == "_start" {
                        command = true;
                    }
                }
            }
            _ => {}
        }
    }

    let (resolve, world) = parse_component_wit(wit_text, system)?;
    let mut input = core_wasm.to_vec();
    wit_component::embed_component_metadata(
        &mut input,
        &resolve,
        world,
        wit_component::StringEncoding::UTF8,
    )
    .map_err(|e| format!("{e:#}"))?;

    let mut encoder = wit_component::ComponentEncoder::default()
        .module(&input)
        .map_err(|e| format!("{e:#}"))?
        .validate(true);
    if wasi || command {
        let adapter = if command {
            WASI_SNAPSHOT_PREVIEW1_COMMAND_ADAPTER
        } else {
            WASI_SNAPSHOT_PREVIEW1_REACTOR_ADAPTER
        };
        encoder = encoder
            .adapter(WASI_SNAPSHOT_PREVIEW1_ADAPTER_NAME, adapter)
            .map_err(|e| format!("{e:#}"))?;
    }
    let component = encoder.encode().map_err(|e| format!("{e:#}"))?;
    if system {
        wasm_system::link(component)
    } else {
        Ok(component)
    }
}

// ============================================================================
// Built-in WASM Runtime Helpers (Single-Threaded Non-Atomic RC + Bump Allocator)
// ============================================================================

/// `cabi_realloc(old_ptr: i32, old_size: i32, align: i32, new_size: i32) -> i32`
fn encode_cabi_realloc_body() -> Vec<u8> {
    let mut code = Vec::new();
    // Locals 4–6 are the aligned pointer, allocation end, and additional page count.
    wasm_indexed(&mut code, 0x20, 3);
    code.extend([0x45, 0x04, 0x40]); // new_size == 0
    wasm_i32(&mut code, 0);
    code.extend([0x0F, 0x0B]); // return 0

    wasm_indexed(&mut code, 0x23, 0); // heap pointer
    wasm_indexed(&mut code, 0x20, 2);
    wasm_i32(&mut code, 1);
    code.extend([0x6B, 0x6A]); // heap + (align - 1)
    wasm_i32(&mut code, 0);
    wasm_indexed(&mut code, 0x20, 2);
    code.extend([0x6B, 0x71]); // & -align
    wasm_indexed(&mut code, 0x22, 4);
    wasm_indexed(&mut code, 0x23, 0);
    code.extend([0x49, 0x04, 0x40, 0x00, 0x0B]); // trap on wrapped alignment

    wasm_indexed(&mut code, 0x20, 4);
    wasm_indexed(&mut code, 0x20, 3);
    code.push(0x6A);
    wasm_indexed(&mut code, 0x22, 5);
    wasm_indexed(&mut code, 0x20, 4);
    code.extend([0x49, 0x04, 0x40, 0x00, 0x0B]); // trap on wrapped end

    wasm_indexed(&mut code, 0x20, 5);
    wasm_i32(&mut code, 1);
    code.push(0x6B);
    wasm_i32(&mut code, 16);
    code.push(0x76); // (end - 1) >> 16
    wasm_i32(&mut code, 1);
    code.extend([0x6A, 0x3F, 0, 0x6B]); // pages_needed - memory.size
    wasm_indexed(&mut code, 0x22, 6);
    wasm_i32(&mut code, 0);
    code.extend([0x4A, 0x04, 0x40]); // grow only when additional pages > 0
    wasm_indexed(&mut code, 0x20, 6);
    code.extend([0x40, 0]); // memory.grow
    wasm_i32(&mut code, -1);
    code.extend([0x46, 0x04, 0x40, 0x00, 0x0B, 0x0B]); // trap on failure

    wasm_indexed(&mut code, 0x20, 5);
    wasm_indexed(&mut code, 0x24, 0);
    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x04, 0x40]); // copy when reallocating an existing block
    wasm_indexed(&mut code, 0x20, 4);
    wasm_indexed(&mut code, 0x20, 0);
    wasm_indexed(&mut code, 0x20, 1);
    wasm_indexed(&mut code, 0x20, 3);
    wasm_indexed(&mut code, 0x20, 1);
    wasm_indexed(&mut code, 0x20, 3);
    code.extend([0x49, 0x1B]); // min(old_size, new_size)
    code.extend([0xFC, 10, 0, 0, 0x0B]); // memory.copy
    wasm_indexed(&mut code, 0x20, 4);
    finalize_wasm_body(&[WasmValType::I32; 3], &code)
}

/// `__avocet_alloc(payload_size: i32) -> i32`:
/// Allocates `8 + payload_size` bytes with 8-byte non-atomic Perceus header initialized to `0`.
fn encode_avocet_alloc_body(imports: u32) -> Vec<u8> {
    let mut b = Vec::new();
    // 1 local: (local 1: i32) = header_ptr
    write_u32_leb(&mut b, 1);
    write_u32_leb(&mut b, 1);
    b.push(WasmValType::I32 as u8);

    // header_ptr = cabi_realloc(0, 0, 8, payload_size + 8)
    b.push(0x41);
    write_i32_leb(&mut b, 0);
    b.push(0x41);
    write_i32_leb(&mut b, 0);
    b.push(0x41);
    write_i32_leb(&mut b, 8);
    b.push(0x20);
    write_u32_leb(&mut b, 0);
    b.push(0x41);
    write_i32_leb(&mut b, 8);
    b.push(0x6A); // i32.add
    b.push(0x10); // call 0 (cabi_realloc)
    write_u32_leb(&mut b, imports);
    b.push(0x22); // local.tee 1
    write_u32_leb(&mut b, 1);

    // i64.store [header_ptr] = 0 (non-atomic Perceus header: rc=0, kind=00)
    b.push(0x42); // i64.const 0
    write_i64_leb(&mut b, 0);
    b.push(0x37); // i64.store align=3 offset=0
    write_u32_leb(&mut b, 3);
    write_u32_leb(&mut b, 0);

    // return header_ptr + 8 (payload_ptr)
    b.push(0x20);
    write_u32_leb(&mut b, 1);
    b.push(0x41);
    write_i32_leb(&mut b, 8);
    b.push(0x6A);
    b.push(0x0B);
    b
}

/// `__avocet_rc_inc(payload_ptr: i32)` — pure non-atomic single-threaded RC increment.
fn encode_avocet_rc_inc_body() -> Vec<u8> {
    let mut b = Vec::new();
    write_u32_leb(&mut b, 0); // 0 extra locals
    // Only heap objects have writable reference counts.
    b.push(0x20);
    write_u32_leb(&mut b, 0);
    wasm_indexed(&mut b, 0x23, 1);
    b.push(0x4F); // at or above the heap base
    b.push(0x04); // if void
    b.push(0x40);
    // addr = payload_ptr - 8
    b.push(0x20);
    write_u32_leb(&mut b, 0);
    b.push(0x41);
    write_i32_leb(&mut b, 8);
    b.push(0x6B);
    // val = load(addr) + 1
    b.push(0x20);
    write_u32_leb(&mut b, 0);
    b.push(0x41);
    write_i32_leb(&mut b, 8);
    b.push(0x6B);
    b.push(0x29); // i64.load align=3 offset=0
    write_u32_leb(&mut b, 3);
    write_u32_leb(&mut b, 0);
    b.push(0x42);
    write_i64_leb(&mut b, 1);
    b.push(0x7C); // i64.add
    b.push(0x37); // i64.store align=3 offset=0
    write_u32_leb(&mut b, 3);
    write_u32_leb(&mut b, 0);
    b.push(0x0B); // end if
    b.push(0x0B); // end func
    b
}

/// `__avocet_rc_dec(payload_ptr: i32)` — pure non-atomic single-threaded RC decrement.
fn encode_avocet_rc_dec_body() -> Vec<u8> {
    let mut b = Vec::new();
    // 1 local: (local 1: i64) = cur_hdr
    write_u32_leb(&mut b, 1);
    write_u32_leb(&mut b, 1);
    b.push(WasmValType::I64 as u8);

    b.push(0x20);
    write_u32_leb(&mut b, 0);
    wasm_indexed(&mut b, 0x23, 1);
    b.push(0x4F); // at or above the heap base
    b.push(0x04); // if void
    b.push(0x40);

    b.push(0x20);
    write_u32_leb(&mut b, 0);
    b.push(0x41);
    write_i32_leb(&mut b, 8);
    b.push(0x6B);
    b.push(0x29); // i64.load
    write_u32_leb(&mut b, 3);
    write_u32_leb(&mut b, 0);
    b.push(0x22); // local.tee 1
    write_u32_leb(&mut b, 1);
    b.push(0x42);
    write_i64_leb(&mut b, 0);
    b.push(0x55); // i64.gt_s
    b.push(0x04); // if cur_hdr > 0
    b.push(0x40);
    b.push(0x20);
    write_u32_leb(&mut b, 0);
    b.push(0x41);
    write_i32_leb(&mut b, 8);
    b.push(0x6B);
    b.push(0x20);
    write_u32_leb(&mut b, 1);
    b.push(0x42);
    write_i64_leb(&mut b, 1);
    b.push(0x7D); // i64.sub
    b.push(0x37); // i64.store
    write_u32_leb(&mut b, 3);
    write_u32_leb(&mut b, 0);
    b.push(0x0B); // end inner if
    b.push(0x0B); // end outer if
    b.push(0x0B); // end func
    b
}

/// A list descriptor stores the i64 length, i32 capacity and i32 buffer pointer.
fn encode_avocet_list_new_body(imports: u32) -> Vec<u8> {
    let mut code = Vec::new();
    wasm_indexed(&mut code, 0x20, 0);
    code.push(0x42);
    write_i64_leb(&mut code, i64::from(i32::MAX / 8));
    code.extend([0x56, 0x04, 0x40, 0x00, 0x0B]); // trap if len > max (unsigned)
    wasm_i32(&mut code, 16);
    wasm_indexed(&mut code, 0x10, imports + FN_ALLOC);
    wasm_indexed(&mut code, 0x21, 1);
    wasm_indexed(&mut code, 0x20, 1);
    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x37, 3, 0]); // length

    wasm_indexed(&mut code, 0x20, 1);
    wasm_indexed(&mut code, 0x20, 0);
    code.push(0xA7);
    code.extend([0x36, 2, 8]); // capacity

    wasm_indexed(&mut code, 0x20, 1);
    wasm_indexed(&mut code, 0x20, 0);
    code.push(0xA7);
    wasm_i32(&mut code, 3);
    code.push(0x74);
    wasm_indexed(&mut code, 0x10, imports + FN_ALLOC);
    code.extend([0x36, 2, LIST_BUFFER as u8]);
    wasm_indexed(&mut code, 0x20, 1);
    finalize_wasm_body(&[WasmValType::I32], &code)
}

fn encode_list_push_body(imports: u32) -> Vec<u8> {
    let mut code = Vec::new();
    // Locals 2–4 are the length, capacity, and buffer pointer.
    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x28, 2, 0]); // low i32 half of i64 length
    wasm_indexed(&mut code, 0x22, 2);
    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x28, 2, 8]);
    wasm_indexed(&mut code, 0x22, 3);
    code.extend([0x46, 0x04, 0x40]); // grow if length == capacity
    wasm_indexed(&mut code, 0x20, 3);
    wasm_i32(&mut code, i32::MAX / 16);
    code.extend([0x4B, 0x04, 0x40, 0x00, 0x0B]);
    wasm_indexed(&mut code, 0x20, 3);
    wasm_i32(&mut code, 2);
    code.push(0x6C);
    wasm_i32(&mut code, 1);
    code.push(0x72); // capacity * 2 + 1
    wasm_indexed(&mut code, 0x21, 3);
    wasm_indexed(&mut code, 0x20, 0);
    wasm_indexed(&mut code, 0x20, 3);
    code.extend([0x36, 2, 8]);
    wasm_indexed(&mut code, 0x20, 3);
    wasm_i32(&mut code, 3);
    code.push(0x74);
    wasm_indexed(&mut code, 0x10, imports + FN_ALLOC);
    wasm_indexed(&mut code, 0x22, 4);
    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x28, 2, LIST_BUFFER as u8]);
    wasm_indexed(&mut code, 0x20, 2);
    wasm_i32(&mut code, 3);
    code.push(0x74);
    code.extend([0xFC, 10, 0, 0]); // memory.copy
    wasm_indexed(&mut code, 0x20, 0);
    wasm_indexed(&mut code, 0x20, 4);
    code.extend([0x36, 2, LIST_BUFFER as u8, 0x0B]);

    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x28, 2, LIST_BUFFER as u8]);
    wasm_indexed(&mut code, 0x20, 2);
    wasm_i32(&mut code, 3);
    code.extend([0x74, 0x6A]);
    wasm_indexed(&mut code, 0x20, 1);
    code.extend([0x37, 3, 0]); // store the new element
    wasm_indexed(&mut code, 0x20, 0);
    wasm_indexed(&mut code, 0x20, 2);
    wasm_i32(&mut code, 1);
    code.extend([0x6A, 0xAD, 0x37, 3, 0]);
    finalize_wasm_body(&[WasmValType::I32; 3], &code)
}

fn encode_list_unique_body(imports: u32) -> Vec<u8> {
    let mut code = Vec::new();
    // Arguments are the list and whether its elements carry heap references.
    wasm_indexed(&mut code, 0x20, 0);
    wasm_i32(&mut code, 8);
    code.extend([0x6B, 0x29, 3, 0, 0x50, 0x04, 0x40]); // unique header == 0
    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x0F, 0x0B]);

    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x29, 3, 0]);
    wasm_indexed(&mut code, 0x10, imports + FN_LIST_NEW);
    wasm_indexed(&mut code, 0x22, 2);
    code.extend([0x28, 2, LIST_BUFFER as u8]);
    wasm_indexed(&mut code, 0x22, 3);
    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x28, 2, LIST_BUFFER as u8]);
    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x28, 2, 0]);
    wasm_i32(&mut code, 3);
    code.push(0x74);
    wasm_indexed(&mut code, 0x22, 4);
    code.extend([0xFC, 10, 0, 0]); // memory.copy

    wasm_indexed(&mut code, 0x20, 1);
    code.extend([0x04, 0x40, 0x02, 0x40, 0x03, 0x40]);
    wasm_indexed(&mut code, 0x20, 4);
    code.extend([0x45, 0x0D, 1]); // exit the loop when no elements remain
    wasm_indexed(&mut code, 0x20, 4);
    wasm_i32(&mut code, 8);
    code.push(0x6B);
    wasm_indexed(&mut code, 0x22, 4);
    wasm_indexed(&mut code, 0x20, 3);
    code.extend([0x6A, 0x28, 2, 0]);
    wasm_indexed(&mut code, 0x10, imports + FN_RC_INC);
    code.extend([0x0C, 0, 0x0B, 0x0B, 0x0B]);

    wasm_indexed(&mut code, 0x20, 0);
    wasm_indexed(&mut code, 0x10, imports + FN_RC_DEC);
    wasm_indexed(&mut code, 0x20, 2);
    finalize_wasm_body(&[WasmValType::I32; 3], &code)
}

/// Format an i64 as a byte-length-prefixed string.
fn encode_format_int_body(imports: u32) -> Vec<u8> {
    let mut code = Vec::new();
    // Locals 1–3 are the string pointer, end pointer, and digit cursor.
    // Local 4 is the unsigned magnitude, so i64::MIN works as well.
    wasm_i32(&mut code, 32);
    wasm_indexed(&mut code, 0x10, imports + FN_ALLOC);
    wasm_indexed(&mut code, 0x22, 1);
    wasm_i32(&mut code, 32);
    code.push(0x6A);
    wasm_indexed(&mut code, 0x22, 2);
    wasm_indexed(&mut code, 0x21, 3);
    code.extend([0x42, 0]);
    wasm_indexed(&mut code, 0x20, 0);
    code.push(0x7D);
    wasm_indexed(&mut code, 0x20, 0);
    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x42, 0, 0x53, 0x1B]); // select 0 - n when n < 0
    wasm_indexed(&mut code, 0x21, 4);

    code.extend([0x03, 0x40]); // emit at least one digit, backwards
    wasm_indexed(&mut code, 0x20, 3);
    wasm_i32(&mut code, 1);
    code.push(0x6B);
    wasm_indexed(&mut code, 0x22, 3);
    wasm_indexed(&mut code, 0x20, 4);
    code.extend([0x42, 10, 0x82, 0xA7]); // i64.rem_u then i32.wrap_i64
    wasm_i32(&mut code, i32::from(b'0'));
    code.extend([0x6A, 0x3A, 0, 0]); // i32.store8
    wasm_indexed(&mut code, 0x20, 4);
    code.extend([0x42, 10, 0x80]); // i64.div_u
    wasm_indexed(&mut code, 0x22, 4);
    code.extend([0x50, 0x45, 0x0D, 0, 0x0B]);

    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x42, 0, 0x53, 0x04, 0x40]); // if n < 0
    wasm_indexed(&mut code, 0x20, 3);
    wasm_i32(&mut code, 1);
    code.push(0x6B);
    wasm_indexed(&mut code, 0x22, 3);
    wasm_i32(&mut code, i32::from(b'-'));
    code.extend([0x3A, 0, 0, 0x0B]);

    wasm_indexed(&mut code, 0x20, 1);
    wasm_indexed(&mut code, 0x20, 2);
    wasm_indexed(&mut code, 0x20, 3);
    code.extend([0x6B, 0xAD, 0x37, 3, 0]); // store length
    wasm_indexed(&mut code, 0x20, 1);
    wasm_i32(&mut code, 8);
    code.push(0x6A);
    wasm_indexed(&mut code, 0x20, 3);
    wasm_indexed(&mut code, 0x20, 2);
    wasm_indexed(&mut code, 0x20, 3);
    code.extend([0x6B, 0xFC, 10, 0, 0]); // move bytes after the length
    wasm_indexed(&mut code, 0x20, 1);
    finalize_wasm_body(
        &[
            WasmValType::I32,
            WasmValType::I32,
            WasmValType::I32,
            WasmValType::I64,
        ],
        &code,
    )
}

fn encode_string_eq_body() -> Vec<u8> {
    let mut code = Vec::new();
    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x28, 2, 0]);
    wasm_indexed(&mut code, 0x22, 2);
    wasm_indexed(&mut code, 0x20, 1);
    code.extend([0x28, 2, 0, 0x47, 0x04, 0x40]); // different lengths
    wasm_i32(&mut code, 0);
    code.extend([0x0F, 0x0B]);
    code.extend([0x02, 0x40, 0x03, 0x40]);
    wasm_indexed(&mut code, 0x20, 2);
    code.extend([0x45, 0x0D, 1]); // no bytes remain
    wasm_indexed(&mut code, 0x20, 2);
    wasm_i32(&mut code, 1);
    code.push(0x6B);
    wasm_indexed(&mut code, 0x21, 2);
    for ptr in [0, 1] {
        wasm_indexed(&mut code, 0x20, ptr);
        wasm_indexed(&mut code, 0x20, 2);
        code.extend([0x6A, 0x2D, 0, 8]); // byte at offset 8 + index
    }
    code.extend([0x47, 0x04, 0x40]); // bytes differ
    wasm_i32(&mut code, 0);
    code.extend([0x0F, 0x0B, 0x0C, 0, 0x0B, 0x0B]);
    wasm_i32(&mut code, 1);
    finalize_wasm_body(&[WasmValType::I32], &code)
}

/// Write all bytes to WASI stdout, including hosts that report short writes.
fn encode_write_stdout_body() -> Vec<u8> {
    let mut code = vec![0x02, 0x40, 0x03, 0x40]; // block, loop
    wasm_indexed(&mut code, 0x20, 1);
    code.extend([0x45, 0x0D, 1]); // done when length is zero

    wasm_i32(&mut code, IOVEC);
    wasm_indexed(&mut code, 0x20, 0);
    code.extend([0x36, 2, 0]); // iovec.buf
    wasm_i32(&mut code, IOVEC);
    wasm_indexed(&mut code, 0x20, 1);
    code.extend([0x36, 2, 4]); // iovec.len
    wasm_i32(&mut code, 1); // stdout
    wasm_i32(&mut code, IOVEC);
    wasm_i32(&mut code, 1); // one iovec
    wasm_i32(&mut code, NWRITTEN);
    wasm_indexed(&mut code, 0x10, 0); // fd_write
    code.extend([0x04, 0x40, 0x00, 0x0B]); // trap on errno
    wasm_i32(&mut code, NWRITTEN);
    code.extend([0x28, 2, 0]);
    wasm_indexed(&mut code, 0x22, 2);
    code.extend([0x45, 0x04, 0x40, 0x00, 0x0B]); // a zero-byte write cannot make progress
    wasm_indexed(&mut code, 0x20, 2);
    wasm_indexed(&mut code, 0x20, 1);
    code.extend([0x4B, 0x04, 0x40, 0x00, 0x0B]); // reject invalid host byte counts

    wasm_indexed(&mut code, 0x20, 0);
    wasm_indexed(&mut code, 0x20, 2);
    code.push(0x6A);
    wasm_indexed(&mut code, 0x21, 0);
    wasm_indexed(&mut code, 0x20, 1);
    wasm_indexed(&mut code, 0x20, 2);
    code.push(0x6B);
    wasm_indexed(&mut code, 0x21, 1);
    code.extend([0x0C, 0, 0x0B, 0x0B]);
    finalize_wasm_body(&[WasmValType::I32], &code)
}

// ============================================================================
// MLIR Function -> Core WebAssembly Bytecode Compiler
// ============================================================================

struct WasmFnCompiler<'a> {
    fn_index_map: &'a HashMap<String, (u32, WasmFuncSig)>,
    field_offsets: &'a HashMap<String, u32>,
    enum_tags: &'a HashMap<String, i32>,
    imports: u32,
    sys_index: Option<u32>,
    data: &'a mut Vec<u8>,
    locals: HashMap<String, (u32, WasmValType)>,
    extra_local_types: Vec<WasmValType>,
    param_count: u32,
    code: Vec<u8>,
    /// Operations this backend cannot compile; any entry fails the build (WASM-2).
    unsupported: Vec<String>,
}

impl<'a> WasmFnCompiler<'a> {
    fn new(
        func: &MlirFunc,
        fn_index_map: &'a HashMap<String, (u32, WasmFuncSig)>,
        field_offsets: &'a HashMap<String, u32>,
        enum_tags: &'a HashMap<String, i32>,
        imports: u32,
        sys_index: Option<u32>,
        data: &'a mut Vec<u8>,
    ) -> Self {
        let mut locals = HashMap::new();
        for (i, p) in func.params.iter().enumerate() {
            locals.insert(p.value.0.clone(), (i as u32, mlir_ty_to_wasm(&p.ty)));
        }
        Self {
            fn_index_map,
            field_offsets,
            enum_tags,
            imports,
            sys_index,
            data,
            locals,
            extra_local_types: Vec::new(),
            param_count: func.params.len() as u32,
            code: Vec::with_capacity(256),
            unsupported: Vec::new(),
        }
    }

    /// The function body, or an error naming every operation the backend could not compile.
    fn finish(mut self, func_name: &str) -> Result<Vec<u8>, String> {
        if self.unsupported.is_empty() {
            return Ok(finalize_wasm_body(&self.extra_local_types, &self.code));
        }
        self.unsupported.sort();
        self.unsupported.dedup();
        Err(format!(
            "{func_name}: unsupported wasm32-wasip2 operations: {}",
            self.unsupported.join(", ")
        ))
    }

    fn alloc_local(&mut self, name: &str, ty: WasmValType) -> u32 {
        if let Some(&(idx, _)) = self.locals.get(name) {
            return idx;
        }
        let idx = self.param_count + self.extra_local_types.len() as u32;
        self.extra_local_types.push(ty);
        self.locals.insert(name.to_string(), (idx, ty));
        idx
    }

    fn alloc_anon_local(&mut self, ty: WasmValType) -> u32 {
        let idx = self.param_count + self.extra_local_types.len() as u32;
        self.extra_local_types.push(ty);
        idx
    }

    fn emit_get(&mut self, v: &MlirValue, expected_ty: WasmValType) {
        if let Some(&(idx, actual_ty)) = self.locals.get(&v.0) {
            self.code.push(0x20); // local.get
            write_u32_leb(&mut self.code, idx);
            self.emit_coerce(actual_ty, expected_ty);
        } else {
            self.unsupported.push(format!("unresolved value {}", v.0));
        }
    }

    fn emit_set(&mut self, v: &MlirValue, ty: WasmValType) {
        let idx = self.alloc_local(&v.0, ty);
        self.code.push(0x21); // local.set
        write_u32_leb(&mut self.code, idx);
    }

    fn emit_coerce(&mut self, from: WasmValType, to: WasmValType) {
        if from == to {
            return;
        }
        match (from, to) {
            (WasmValType::I32, WasmValType::I64) => self.code.push(0xAC), // i64.extend_i32_s
            (WasmValType::I64, WasmValType::I32) => self.code.push(0xA7), // i32.wrap_i64
            (WasmValType::F32, WasmValType::F64) => self.code.push(0xBB), // f64.promote_f32
            (WasmValType::F64, WasmValType::F32) => self.code.push(0xB6), // f32.demote_f64
            (WasmValType::I64, WasmValType::F64) => self.code.push(0xB9), // f64.convert_i64_s
            (WasmValType::I32, WasmValType::F64) => self.code.push(0xB7), // f64.convert_i32_s
            (WasmValType::I64, WasmValType::F32) => self.code.push(0xB4), // f32.convert_i64_s
            (WasmValType::I32, WasmValType::F32) => self.code.push(0xB2), // f32.convert_i32_s
            (WasmValType::F64, WasmValType::I64) => self.code.push(0xB0), // i64.trunc_f64_s
            (WasmValType::F32, WasmValType::I64) => self.code.push(0xAE), // i64.trunc_f32_s
            (WasmValType::F64, WasmValType::I32) => self.code.push(0xAA), // i32.trunc_f64_s
            (WasmValType::F32, WasmValType::I32) => self.code.push(0xA8), // i32.trunc_f32_s
            _ => {}
        }
    }

    /// Pre-registers every SSA result defined anywhere in `ops` so multi-block CFG order
    /// always resolves exact local types cleanly.
    fn predeclare_ops(&mut self, ops: &[MlirOp]) {
        for op in ops {
            match op {
                MlirOp::ConstInt { result, ty, .. }
                | MlirOp::ConstFloat { result, ty, .. }
                | MlirOp::ArithIntBin { result, ty, .. }
                | MlirOp::ArithFloatBin { result, ty, .. } => {
                    self.alloc_local(&result.0, mlir_ty_to_wasm(ty));
                }
                MlirOp::ConstBool { result, .. }
                | MlirOp::CmpI { result, .. }
                | MlirOp::CmpF { result, .. } => {
                    self.alloc_local(&result.0, WasmValType::I32);
                }
                MlirOp::ConstIndex { result, .. } | MlirOp::MemRefDim { result, .. } => {
                    self.alloc_local(&result.0, WasmValType::I64);
                }
                MlirOp::IndexCast { result, to_ty, .. } => {
                    self.alloc_local(&result.0, mlir_ty_to_wasm(to_ty));
                }
                MlirOp::MemRefAlloca { result, .. }
                | MlirOp::MemRefAlloc { result, .. }
                | MlirOp::AvocetDropReuse { result, .. }
                | MlirOp::AvocetAllocAt { result, .. } => {
                    self.alloc_local(&result.0, WasmValType::I32);
                }
                MlirOp::MemRefLoad {
                    result, elem_ty, ..
                } => {
                    self.alloc_local(&result.0, mlir_ty_to_wasm(elem_ty));
                }
                MlirOp::FuncCall { result, .. } | MlirOp::AvocetGeneric { result, .. } => {
                    if let Some((r, rty)) = result {
                        self.alloc_local(&r.0, mlir_ty_to_wasm(rty));
                    }
                }
                MlirOp::ScfIf {
                    then_ops, else_ops, ..
                } => {
                    self.predeclare_ops(then_ops);
                    self.predeclare_ops(else_ops);
                }
                MlirOp::ScfFor {
                    results,
                    iv,
                    iter_args,
                    body_ops,
                    ..
                }
                | MlirOp::AffineFor {
                    results,
                    iv,
                    iter_args,
                    body_ops,
                    ..
                } => {
                    self.alloc_local(&iv.0, WasmValType::I64);
                    for (r, ty) in results {
                        self.alloc_local(&r.0, mlir_ty_to_wasm(ty));
                    }
                    for (arg_v, _, ty) in iter_args {
                        self.alloc_local(&arg_v.0, mlir_ty_to_wasm(ty));
                    }
                    self.predeclare_ops(body_ops);
                }
                _ => {}
            }
        }
    }

    fn emit_ops(&mut self, ops: &[MlirOp]) {
        for op in ops {
            self.emit_op(op);
        }
    }

    fn emit_op(&mut self, op: &MlirOp) {
        match op {
            MlirOp::ConstInt { result, value, ty } => {
                let wt = mlir_ty_to_wasm(ty);
                match wt {
                    WasmValType::I32 => {
                        self.code.push(0x41);
                        write_i32_leb(&mut self.code, *value as i32);
                    }
                    WasmValType::I64 => {
                        self.code.push(0x42);
                        write_i64_leb(&mut self.code, *value);
                    }
                    _ => self
                        .unsupported
                        .push("integer constant of non-integer type".to_string()),
                }
                self.emit_set(result, wt);
            }
            MlirOp::ConstIndex { result, value } => {
                self.code.push(0x42);
                write_i64_leb(&mut self.code, *value);
                self.emit_set(result, WasmValType::I64);
            }
            MlirOp::ConstFloat { result, raw, ty } => {
                let cleaned = raw.replace('_', "");
                let wt = mlir_ty_to_wasm(ty);
                match wt {
                    WasmValType::F32 => {
                        let Ok(v) = cleaned.parse::<f32>() else {
                            self.unsupported.push(format!("invalid f32 constant {raw}"));
                            return;
                        };
                        self.code.push(0x43);
                        self.code.extend_from_slice(&v.to_le_bytes());
                    }
                    WasmValType::F64 => {
                        let Ok(v) = cleaned.parse::<f64>() else {
                            self.unsupported.push(format!("invalid f64 constant {raw}"));
                            return;
                        };
                        self.code.push(0x44);
                        self.code.extend_from_slice(&v.to_le_bytes());
                    }
                    _ => self
                        .unsupported
                        .push("float constant of non-float type".to_string()),
                }
                self.emit_set(result, wt);
            }
            MlirOp::ConstBool { result, value } => {
                self.code.push(0x41);
                write_i32_leb(&mut self.code, i32::from(*value));
                self.emit_set(result, WasmValType::I32);
            }
            MlirOp::IndexCast {
                result,
                value,
                to_ty,
                ..
            } => {
                let dst_ty = mlir_ty_to_wasm(to_ty);
                self.emit_get(value, dst_ty);
                self.emit_set(result, dst_ty);
            }
            MlirOp::ArithIntBin {
                result,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let wt = mlir_ty_to_wasm(ty);
                self.emit_get(lhs, wt);
                self.emit_get(rhs, wt);
                let opcode = match (wt, op) {
                    (WasmValType::I32, ArithIntBinOp::AddI) => 0x6A,
                    (WasmValType::I32, ArithIntBinOp::SubI) => 0x6B,
                    (WasmValType::I32, ArithIntBinOp::MulI) => 0x6C,
                    (WasmValType::I32, ArithIntBinOp::DivSI) => 0x6D,
                    (WasmValType::I32, ArithIntBinOp::RemSI) => 0x6F,
                    (WasmValType::I32, ArithIntBinOp::AndI) => 0x71,
                    (WasmValType::I32, ArithIntBinOp::OrI) => 0x72,
                    (WasmValType::I32, ArithIntBinOp::XorI) => 0x73,
                    (_, ArithIntBinOp::AddI) => 0x7C,
                    (_, ArithIntBinOp::SubI) => 0x7D,
                    (_, ArithIntBinOp::MulI) => 0x7E,
                    (_, ArithIntBinOp::DivSI) => 0x7F,
                    (_, ArithIntBinOp::RemSI) => 0x81,
                    (_, ArithIntBinOp::AndI) => 0x83,
                    (_, ArithIntBinOp::OrI) => 0x84,
                    (_, ArithIntBinOp::XorI) => 0x85,
                };
                self.code.push(opcode);
                self.emit_set(result, wt);
            }
            MlirOp::ArithFloatBin {
                result,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let wt = mlir_ty_to_wasm(ty);
                self.emit_get(lhs, wt);
                self.emit_get(rhs, wt);
                let opcode = match (wt, op) {
                    (WasmValType::F32, ArithFloatBinOp::AddF) => 0x92,
                    (WasmValType::F32, ArithFloatBinOp::SubF) => 0x93,
                    (WasmValType::F32, ArithFloatBinOp::MulF) => 0x94,
                    (WasmValType::F32, ArithFloatBinOp::DivF) => 0x95,
                    (_, ArithFloatBinOp::AddF) => 0xA0,
                    (_, ArithFloatBinOp::SubF) => 0xA1,
                    (_, ArithFloatBinOp::MulF) => 0xA2,
                    (_, ArithFloatBinOp::DivF) => 0xA3,
                };
                self.code.push(opcode);
                self.emit_set(result, wt);
            }
            MlirOp::CmpI {
                result,
                pred,
                lhs,
                rhs,
                ty,
            } => {
                let wt = mlir_ty_to_wasm(ty);
                self.emit_get(lhs, wt);
                self.emit_get(rhs, wt);
                let opcode = match (wt, pred) {
                    (WasmValType::I32, CmpIPred::Eq) => 0x46,
                    (WasmValType::I32, CmpIPred::Ne) => 0x47,
                    (WasmValType::I32, CmpIPred::Slt) => 0x48,
                    (WasmValType::I32, CmpIPred::Sgt) => 0x4A,
                    (WasmValType::I32, CmpIPred::Sle) => 0x4C,
                    (WasmValType::I32, CmpIPred::Sge) => 0x4E,
                    (_, CmpIPred::Eq) => 0x51,
                    (_, CmpIPred::Ne) => 0x52,
                    (_, CmpIPred::Slt) => 0x53,
                    (_, CmpIPred::Sgt) => 0x55,
                    (_, CmpIPred::Sle) => 0x57,
                    (_, CmpIPred::Sge) => 0x59,
                };
                self.code.push(opcode);
                self.emit_set(result, WasmValType::I32);
            }
            MlirOp::CmpF {
                result,
                pred,
                lhs,
                rhs,
                ty,
            } => {
                let wt = mlir_ty_to_wasm(ty);
                self.emit_get(lhs, wt);
                self.emit_get(rhs, wt);
                let opcode = match (wt, pred) {
                    (WasmValType::F32, CmpFPred::Oeq) => 0x5B,
                    (WasmValType::F32, CmpFPred::One | CmpFPred::Une) => 0x5C,
                    (WasmValType::F32, CmpFPred::Olt) => 0x5D,
                    (WasmValType::F32, CmpFPred::Ogt) => 0x5E,
                    (WasmValType::F32, CmpFPred::Ole) => 0x5F,
                    (WasmValType::F32, CmpFPred::Oge) => 0x60,
                    (_, CmpFPred::Oeq) => 0x61,
                    (_, CmpFPred::One | CmpFPred::Une) => 0x62,
                    (_, CmpFPred::Olt) => 0x63,
                    (_, CmpFPred::Ogt) => 0x64,
                    (_, CmpFPred::Ole) => 0x65,
                    (_, CmpFPred::Oge) => 0x66,
                };
                self.code.push(opcode);
                self.emit_set(result, WasmValType::I32);
            }
            MlirOp::MemRefAlloca { result, .. } => {
                // Allocate an 8-byte linear-memory slot via `__avocet_alloc(8)`
                self.code.push(0x41);
                write_i32_leb(&mut self.code, 8);
                self.call_runtime(FN_ALLOC);
                self.emit_set(result, WasmValType::I32);
            }
            MlirOp::MemRefAlloc { result, size, .. } => {
                self.emit_get(size, WasmValType::I64);
                self.call_runtime(FN_LIST_NEW);
                self.emit_set(result, WasmValType::I32);
            }
            MlirOp::MemRefDim { result, memref, .. } => {
                self.emit_get(memref, WasmValType::I32);
                self.code.push(0x29); // i64.load align=3 offset=0
                write_u32_leb(&mut self.code, 3);
                write_u32_leb(&mut self.code, 0);
                self.emit_set(result, WasmValType::I64);
            }
            MlirOp::MemRefLoad {
                result,
                memref,
                indices,
                elem_ty,
                ..
            } => {
                let wt = mlir_ty_to_wasm(elem_ty);
                self.emit_memref_addr(memref, indices);
                self.emit_wasm_load(wt, 0);
                self.emit_set(result, wt);
            }
            MlirOp::MemRefStore {
                value,
                memref,
                indices,
                elem_ty,
                ..
            } => {
                let wt = mlir_ty_to_wasm(elem_ty);
                self.emit_memref_addr(memref, indices);
                self.emit_get(value, wt);
                self.emit_wasm_store(wt, 0);
            }
            MlirOp::ScfIf {
                cond,
                then_ops,
                else_ops,
            } => {
                self.emit_get(cond, WasmValType::I32);
                self.code.push(0x04); // if void
                self.code.push(0x40);
                self.emit_ops(then_ops);
                if !else_ops.is_empty() {
                    self.code.push(0x05); // else
                    self.emit_ops(else_ops);
                }
                self.code.push(0x0B); // end if
            }
            MlirOp::ScfFor {
                results,
                iv,
                lower,
                upper,
                step,
                iter_args,
                body_ops,
                yield_vals,
            } => {
                self.emit_get(lower, WasmValType::I64);
                self.emit_set(iv, WasmValType::I64);
                for (arg_v, init_v, ty) in iter_args {
                    let wt = mlir_ty_to_wasm(ty);
                    self.emit_get(init_v, wt);
                    self.emit_set(arg_v, wt);
                }

                self.code.push(0x02); // block $exit
                self.code.push(0x40);
                self.code.push(0x03); // loop $hdr
                self.code.push(0x40);
                self.emit_get(iv, WasmValType::I64);
                self.emit_get(upper, WasmValType::I64);
                self.code.push(0x59); // i64.ge_s
                self.code.push(0x0D); // br_if 1 ($exit)
                write_u32_leb(&mut self.code, 1);

                self.emit_ops(body_ops);
                for ((arg_v, _, ty), (yv, _)) in iter_args.iter().zip(yield_vals.iter()) {
                    let wt = mlir_ty_to_wasm(ty);
                    self.emit_get(yv, wt);
                    self.emit_set(arg_v, wt);
                }

                self.emit_get(iv, WasmValType::I64);
                self.emit_get(step, WasmValType::I64);
                self.code.push(0x7C); // i64.add
                self.emit_set(iv, WasmValType::I64);
                self.code.push(0x0C); // br 0 ($hdr)
                write_u32_leb(&mut self.code, 0);
                self.code.push(0x0B); // end loop
                self.code.push(0x0B); // end block

                for ((res_v, rty), (arg_v, _, _)) in results.iter().zip(iter_args.iter()) {
                    let wt = mlir_ty_to_wasm(rty);
                    self.emit_get(arg_v, wt);
                    self.emit_set(res_v, wt);
                }
            }
            MlirOp::FuncCall {
                result,
                callee,
                args,
            } => {
                if let Some((fn_idx, sig)) = self.fn_index_map.get(callee) {
                    if args.len() != sig.params.len() {
                        self.unsupported
                            .push(format!("call to {callee} with incorrect arity"));
                        return;
                    }
                    for ((v, _), &pty) in args.iter().zip(&sig.params) {
                        self.emit_get(v, pty);
                    }
                    self.code.push(0x10); // call
                    write_u32_leb(&mut self.code, *fn_idx);
                    if let Some((res, rty)) = result {
                        let dst_ty = mlir_ty_to_wasm(rty);
                        if let Some(&ret_wt) = sig.results.first() {
                            self.emit_coerce(ret_wt, dst_ty);
                            self.emit_set(res, dst_ty);
                        } else {
                            self.unsupported
                                .push(format!("result from void function {callee}"));
                        }
                    } else if !sig.results.is_empty() {
                        self.code.push(0x1A); // drop unused return value
                    }
                } else {
                    self.unsupported.push(format!("a call to `{callee}`"));
                }
            }
            MlirOp::AvocetAllocAt {
                result,
                token,
                fields,
                ..
            } => {
                // Single-threaded WASM FBIP: reuse token pointer in-place when available, else alloc.
                if let Some(tok) = token {
                    self.emit_get(tok, WasmValType::I32);
                } else {
                    let bytes = (fields.len().max(1) * 8) as i32;
                    self.code.push(0x41);
                    write_i32_leb(&mut self.code, bytes);
                    self.call_runtime(FN_ALLOC);
                }
                self.emit_set(result, WasmValType::I32);
                for (fi, (fname, fv, fty)) in fields.iter().enumerate() {
                    let off = self
                        .field_offsets
                        .get(fname)
                        .copied()
                        .unwrap_or((fi * 8) as u32);
                    let wt = mlir_ty_to_wasm(fty);
                    self.emit_get(result, WasmValType::I32);
                    self.emit_get(fv, wt);
                    self.emit_wasm_store(wt, off);
                }
            }
            MlirOp::AvocetAssert { cond, .. } => {
                // Runtime contract enforcement in WASM: trap with `unreachable` on false!
                self.emit_get(cond, WasmValType::I32);
                self.code.push(0x45); // i32.eqz
                self.code.push(0x04); // if void
                self.code.push(0x40);
                self.code.push(0x00); // unreachable
                self.code.push(0x0B); // end
            }
            MlirOp::AvocetAssume { .. } => {
                // Static optimization hint: 0 runtime cost.
            }
            MlirOp::AvocetGeneric {
                op_name,
                result,
                operands,
                attrs,
            } => match op_name.as_str() {
                "avocet.wasm_rc_inc" => {
                    if let Some((v, _)) = operands.first() {
                        self.emit_get(v, WasmValType::I32);
                        self.call_runtime(FN_RC_INC);
                    }
                }
                "avocet.wasm_rc_dec" => {
                    if let Some((v, _)) = operands.first() {
                        self.emit_get(v, WasmValType::I32);
                        self.call_runtime(FN_RC_DEC);
                    }
                }
                "avocet.wasm_rc_drop_reuse" => {
                    if let (Some((res, _)), Some((v, _))) = (result, operands.first()) {
                        self.emit_get(v, WasmValType::I32);
                        wasm_indexed(&mut self.code, 0x23, 1);
                        self.code.extend([0x4F, 0x04, 0x7F]); // heap reference
                        self.emit_get(v, WasmValType::I32);
                        wasm_i32(&mut self.code, 8);
                        self.code.push(0x6B);
                        self.emit_wasm_load(WasmValType::I64, 0);
                        self.code.extend([0x50, 0x04, 0x7F]); // exclusive reference
                        self.emit_get(v, WasmValType::I32);
                        self.code.push(0x05);
                        self.emit_get(v, WasmValType::I32);
                        self.call_runtime(FN_RC_DEC);
                        wasm_i32(&mut self.code, 0);
                        self.code.extend([0x0B, 0x05]);
                        wasm_i32(&mut self.code, 0);
                        self.code.push(0x0B);
                        self.emit_set(res, WasmValType::I32);
                    }
                }
                "avocet.token_is_valid" => {
                    if let (Some((res, _)), Some((value, _))) = (result, operands.first()) {
                        self.emit_get(value, WasmValType::I32);
                        self.code.extend([0x45, 0x45]);
                        self.emit_set(res, WasmValType::I32);
                    }
                }
                "avocet.bounds_trap" | "avocet.trap" => {
                    self.code.push(0x00); // unreachable
                }
                "avocet.alloca" => {
                    if let Some((res, _)) = result {
                        self.code.push(0x41);
                        write_i32_leb(&mut self.code, 8);
                        self.call_runtime(FN_ALLOC);
                        self.emit_set(res, WasmValType::I32);
                    }
                }
                "avocet.load" => {
                    if let (Some((res, rty)), Some((slot, _))) = (result, operands.first()) {
                        let wt = mlir_ty_to_wasm(rty);
                        self.emit_get(slot, WasmValType::I32);
                        self.emit_wasm_load(wt, 0);
                        self.emit_set(res, wt);
                    }
                }
                "avocet.store" => {
                    if operands.len() >= 2 {
                        let wt = mlir_ty_to_wasm(&operands[0].1);
                        self.emit_get(&operands[1].0, WasmValType::I32);
                        self.emit_get(&operands[0].0, wt);
                        self.emit_wasm_store(wt, 0);
                    }
                }
                "avocet.alloc_list" | "avocet.stack_list" => {
                    if let Some((res, _)) = result {
                        self.code.push(0x42);
                        write_i64_leb(&mut self.code, operands.len() as i64);
                        self.call_runtime(FN_LIST_NEW);
                        self.emit_set(res, WasmValType::I32);
                        for (index, (value, ty)) in operands.iter().enumerate() {
                            let ty = mlir_ty_to_wasm(ty);
                            self.emit_get(res, WasmValType::I32);
                            self.emit_wasm_load(WasmValType::I32, LIST_BUFFER);
                            self.emit_get(value, ty);
                            self.emit_wasm_store(ty, (index * 8) as u32);
                        }
                    }
                }
                "avocet.len" => {
                    if let (Some((res, _)), Some((value, _))) = (result, operands.first()) {
                        self.emit_get(value, WasmValType::I32);
                        self.emit_wasm_load(WasmValType::I64, 0);
                        self.emit_set(res, WasmValType::I64);
                    }
                }
                "avocet.list_push" => {
                    if let [(list, _), (value, ty)] = operands.as_slice() {
                        self.emit_get(list, WasmValType::I32);
                        self.emit_word(value, ty);
                        self.call_runtime(FN_LIST_PUSH);
                    }
                }
                "avocet.index_get" => {
                    if let (Some((res, ty)), [(list, _), (index, _)]) =
                        (result, operands.as_slice())
                    {
                        let ty = mlir_ty_to_wasm(ty);
                        self.emit_memref_addr(list, std::slice::from_ref(index));
                        self.emit_wasm_load(ty, 0);
                        self.emit_set(res, ty);
                    }
                }
                "avocet.index_set" => {
                    if let [(list, _), (index, _), (value, ty)] = operands.as_slice() {
                        let ty = mlir_ty_to_wasm(ty);
                        self.emit_memref_addr(list, std::slice::from_ref(index));
                        self.emit_get(value, ty);
                        self.emit_wasm_store(ty, 0);
                    }
                }
                "avocet.alloc_struct" | "avocet.stack_struct" | "avocet.tuple" => {
                    if let Some((res, _)) = result {
                        if let Some(&tag) =
                            attr_str(attrs, "ty").and_then(|variant| self.enum_tags.get(variant))
                        {
                            self.emit_enum(res, tag, operands);
                            return;
                        }
                        let nfields = operands.len().max(1) as i32;
                        self.code.push(0x41);
                        write_i32_leb(&mut self.code, nfields * 8);
                        self.call_runtime(FN_ALLOC);
                        self.emit_set(res, WasmValType::I32);
                        for (fi, (fv, fty)) in operands.iter().enumerate() {
                            let wt = mlir_ty_to_wasm(fty);
                            self.emit_get(res, WasmValType::I32);
                            self.emit_get(fv, wt);
                            self.emit_wasm_store(wt, (fi * 8) as u32);
                        }
                    }
                }
                "avocet.borrow_field" => {
                    if let (Some((res, _)), Some((base, _))) = (result, operands.first()) {
                        let offset = extract_field_offset_bytes(attrs, self.field_offsets);
                        self.emit_get(base, WasmValType::I32);
                        wasm_i32(&mut self.code, offset as i32);
                        self.code.push(0x6A);
                        self.emit_set(res, WasmValType::I32);
                    }
                }
                "avocet.borrow_index" => {
                    if let (Some((res, _)), [(list, _), (index, _)]) = (result, operands.as_slice())
                    {
                        self.emit_memref_addr(list, std::slice::from_ref(index));
                        self.emit_set(res, WasmValType::I32);
                    }
                }
                "avocet.field_get" => {
                    if let (Some((res, rty)), Some((base, _))) = (result, operands.first()) {
                        let offset = extract_field_offset_bytes(attrs, self.field_offsets);
                        let wt = mlir_ty_to_wasm(rty);
                        self.emit_get(base, WasmValType::I32);
                        self.emit_wasm_load(wt, offset);
                        self.emit_set(res, wt);
                    }
                }
                // MVS copy-on-write of a record or tuple: the object itself when its header is
                // `0` (unique), otherwise a copy whose heap words take a reference, after the
                // update releases its reference to the shared original.
                "avocet.make_unique" => {
                    let attr_int = |name: &str| {
                        attrs.iter().find_map(|(k, v)| match v {
                            MlirAttr::Int(n) if k == name => Some(*n),
                            _ => None,
                        })
                    };
                    let kind = attrs.iter().find_map(|(k, v)| match v {
                        MlirAttr::Str(s) if k == "kind" => Some(s.as_str()),
                        _ => None,
                    });
                    match (result, operands.first(), kind) {
                        (Some((res, _)), Some((pool, _)), Some("pool"))
                            if attr_str(attrs, "ty")
                                .is_some_and(|ty| ty.starts_with("std.arena.Pool<")) =>
                        {
                            self.emit_get(pool, WasmValType::I32);
                            self.call_runtime(FN_POOL_UNIQUE);
                            self.emit_set(res, WasmValType::I32);
                        }
                        (Some((res, _)), Some((list, _)), Some("list")) => {
                            let elem_rc = attrs.iter().any(|(key, val)| {
                                key == "elem_rc" && matches!(val, MlirAttr::Bool(true))
                            });
                            self.emit_get(list, WasmValType::I32);
                            wasm_i32(&mut self.code, i32::from(elem_rc));
                            self.call_runtime(FN_LIST_UNIQUE);
                            self.emit_set(res, WasmValType::I32);
                        }
                        (Some((res, _)), Some((v, _)), Some("record" | "tuple")) => {
                            let words = attr_int("words").unwrap_or(1).max(1) as u32;
                            let mask = attr_int("heap_mask").unwrap_or(0) as u64;
                            self.emit_get(v, WasmValType::I32);
                            self.emit_set(res, WasmValType::I32);
                            // if v >= 8 (a heap payload) and its header is not 0
                            self.emit_get(v, WasmValType::I32);
                            self.code.push(0x41);
                            write_i32_leb(&mut self.code, 8);
                            self.code.push(0x4F); // i32.ge_u
                            self.code.push(0x04); // if void
                            self.code.push(0x40);
                            self.emit_get(v, WasmValType::I32);
                            self.code.push(0x41);
                            write_i32_leb(&mut self.code, 8);
                            self.code.push(0x6B); // i32.sub
                            self.emit_wasm_load(WasmValType::I64, 0);
                            self.code.push(0x42);
                            write_i64_leb(&mut self.code, 0);
                            self.code.push(0x52); // i64.ne
                            self.code.push(0x04); // if void
                            self.code.push(0x40);
                            self.code.push(0x41);
                            write_i32_leb(&mut self.code, (words * 8) as i32);
                            self.call_runtime(FN_ALLOC);
                            self.emit_set(res, WasmValType::I32);
                            for i in 0..words {
                                self.emit_get(res, WasmValType::I32);
                                self.emit_get(v, WasmValType::I32);
                                self.emit_wasm_load(WasmValType::I64, i * 8);
                                self.emit_wasm_store(WasmValType::I64, i * 8);
                                if i < 64 && mask & (1 << i) != 0 {
                                    self.emit_get(res, WasmValType::I32);
                                    self.emit_wasm_load(WasmValType::I32, i * 8);
                                    self.call_runtime(FN_RC_INC);
                                }
                            }
                            self.emit_get(v, WasmValType::I32);
                            self.call_runtime(FN_RC_DEC);
                            self.code.push(0x0B); // end if
                            self.code.push(0x0B); // end if
                        }
                        _ => self.unsupported.push(format!(
                            "copy-on-write of {}",
                            attr_str(attrs, "ty").unwrap_or("unknown type")
                        )),
                    }
                }
                "avocet.field_set" => {
                    if operands.len() >= 2 {
                        let offset = extract_field_offset_bytes(attrs, self.field_offsets);
                        let wt = mlir_ty_to_wasm(&operands[1].1);
                        self.emit_get(&operands[0].0, WasmValType::I32);
                        self.emit_get(&operands[1].0, wt);
                        self.emit_wasm_store(wt, offset);
                    }
                }
                "avocet.cast" => {
                    if let (Some((res, rty)), Some((src, _))) = (result, operands.first()) {
                        let wt = mlir_ty_to_wasm(rty);
                        self.emit_get(src, wt);
                        self.emit_set(res, wt);
                    }
                }
                "avocet.wasm_eq" => {
                    if let (Some((res, _)), [(left, _), (right, _)]) = (result, operands.as_slice())
                        && let Some(ty) =
                            attr_str(attrs, "type").and_then(|ty| serde_json::from_str(ty).ok())
                    {
                        let a = self.alloc_anon_local(WasmValType::I32);
                        let b = self.alloc_anon_local(WasmValType::I32);
                        self.emit_get(left, WasmValType::I32);
                        wasm_indexed(&mut self.code, 0x21, a);
                        self.emit_get(right, WasmValType::I32);
                        wasm_indexed(&mut self.code, 0x21, b);
                        self.emit_value_eq(&ty, a, b);
                        if attrs.iter().any(|(key, value)| {
                            key == "negate" && matches!(value, MlirAttr::Bool(true))
                        }) {
                            self.code.push(0x45);
                        }
                        self.emit_set(res, WasmValType::I32);
                    }
                }
                "avocet.cmp_eq" if operands.iter().all(|(_, ty)| *ty == MlirType::AvocetStr) => {
                    if let (Some((res, _)), [(left, _), (right, _)]) = (result, operands.as_slice())
                    {
                        self.emit_get(left, WasmValType::I32);
                        self.emit_get(right, WasmValType::I32);
                        self.call_runtime(FN_STR_EQ);
                        if attr_str(attrs, "op") == Some("Ne") {
                            self.code.push(0x45);
                        }
                        self.emit_set(res, WasmValType::I32);
                    }
                }
                "avocet.const_str" => {
                    if let (Some((res, _)), Some(text)) = (result, attr_str(attrs, "value")) {
                        self.emit_static_str(text);
                        self.emit_set(res, WasmValType::I32);
                    }
                }
                "avocet.str_interp" => {
                    if attrs.iter().any(|(key, value)| {
                        key == "has_format_spec" && matches!(value, MlirAttr::Bool(true))
                    }) {
                        self.unsupported
                            .push("explicit string interpolation formats".into());
                    } else if let Some((res, _)) = result {
                        self.emit_string_interp(res, operands);
                    }
                }
                "avocet.arena_id_field" => {
                    if let (Some((res, _)), Some((id, _))) = (result, operands.first()) {
                        self.emit_get(id, WasmValType::I64);
                        if attr_str(attrs, "field") == Some("generation") {
                            self.code.extend([0x42, 32, 0x88]);
                        }
                        self.code.push(0xA7);
                        self.emit_set(res, WasmValType::I32);
                    }
                }
                "avocet.const_none" | "avocet.zero" => {
                    if let Some((res, ty)) = result
                        && mlir_ty_to_wasm(ty) == WasmValType::I32
                    {
                        wasm_i32(&mut self.code, 0);
                        self.emit_set(res, WasmValType::I32);
                    } else {
                        self.unsupported.push(op_name.clone());
                    }
                }
                "avocet.try_is_ok" => {
                    if let (Some((res, _)), Some((value, _))) = (result, operands.first()) {
                        self.emit_get(value, WasmValType::I32);
                        if attrs.iter().any(|(key, val)| {
                            key == "optional" && matches!(val, MlirAttr::Bool(true))
                        }) {
                            self.code.extend([0x45, 0x45]);
                        } else {
                            self.emit_wasm_load(WasmValType::I64, 0);
                            self.code.push(0x50); // Ok has tag zero
                        }
                        self.emit_set(res, WasmValType::I32);
                    }
                }
                "avocet.unwrap_try" => {
                    if let (Some((res, ty)), Some((value, _))) = (result, operands.first()) {
                        let ty = mlir_ty_to_wasm(ty);
                        self.emit_get(value, WasmValType::I32);
                        self.emit_wasm_load(ty, 8);
                        self.emit_set(res, ty);
                    }
                }
                "avocet.coalesce" => {
                    if let (Some((res, ty)), [(optional, _), (fallback, _)]) =
                        (result, operands.as_slice())
                    {
                        let ty = mlir_ty_to_wasm(ty);
                        self.emit_get(optional, WasmValType::I32);
                        self.code.extend([0x04, ty as u8]); // if some
                        self.emit_get(optional, WasmValType::I32);
                        self.emit_wasm_load(ty, 8);
                        self.code.push(0x05);
                        self.emit_get(fallback, ty);
                        self.code.push(0x0B);
                        self.emit_set(res, ty);
                    }
                }
                op if op.starts_with("avocet.pool.") => {
                    if let Some((res, ty)) = result {
                        self.emit_pool_method(
                            &op["avocet.pool.".len()..],
                            res,
                            ty,
                            operands,
                            attrs.iter().any(|(key, value)| {
                                key == "elem_rc" && matches!(value, MlirAttr::Bool(true))
                            }),
                        );
                    }
                }
                "avocet.enum_variant" => {
                    if let Some((res, _)) = result
                        && let Some(tag) = attr_str(attrs, "variant")
                            .and_then(|variant| self.enum_tags.get(variant))
                            .copied()
                    {
                        self.emit_enum(res, tag, operands);
                    } else {
                        self.unsupported.push("unknown enum variant".into());
                    }
                }
                "avocet.variant_tag" | "avocet.variant_field" => {
                    if let (Some((res, ty)), Some((value, _))) = (result, operands.first()) {
                        let offset = if op_name == "avocet.variant_tag" {
                            0
                        } else if let Some(index) = attr_int(attrs, "index") {
                            (index as u32 + 1) * 8
                        } else {
                            self.unsupported
                                .push("enum variant field without an index".into());
                            return;
                        };
                        let ty = mlir_ty_to_wasm(ty);
                        self.emit_get(value, WasmValType::I32);
                        self.emit_wasm_load(ty, offset);
                        self.emit_set(res, ty);
                    }
                }
                "avocet.call_builtin" => {
                    let callee = attr_str(attrs, "callee").unwrap_or("unknown");
                    if let Some((res, ty)) = result {
                        let result_ty = mlir_ty_to_wasm(ty);
                        let actual = if let Some(operation) = wasm_system::operation(callee) {
                            self.emit_system_call(operation, operands)
                        } else {
                            self.emit_time_builtin(callee, operands)
                        };
                        if let Some(actual) = actual {
                            self.emit_coerce(actual, result_ty);
                            self.emit_set(res, result_ty);
                            return;
                        }
                    }
                    if callee == "print"
                        && let [(value, ty)] = operands.as_slice()
                    {
                        let text = self.alloc_anon_local(WasmValType::I32);
                        self.emit_as_string(value, ty);
                        wasm_indexed(&mut self.code, 0x21, text);
                        wasm_indexed(&mut self.code, 0x20, text);
                        wasm_i32(&mut self.code, 8);
                        self.code.push(0x6A);
                        wasm_indexed(&mut self.code, 0x20, text);
                        self.emit_wasm_load(WasmValType::I32, 0);
                        self.call_runtime(FN_WRITE_STDOUT);
                        wasm_i32(&mut self.code, NEWLINE);
                        wasm_i32(&mut self.code, 1);
                        self.call_runtime(FN_WRITE_STDOUT);
                        if let Some((res, ty)) = result {
                            wasm_i32(&mut self.code, 0);
                            let ty = mlir_ty_to_wasm(ty);
                            self.emit_coerce(WasmValType::I32, ty);
                            self.emit_set(res, ty);
                        }
                    } else if let Some((res, _)) = result
                        && matches!(
                            callee,
                            "std.arena.Pool.new" | "std.arena.Pool.with_capacity"
                        )
                    {
                        if let Some((capacity, _)) = operands.first() {
                            self.emit_get(capacity, WasmValType::I64);
                        } else {
                            self.code.extend([0x42, 0]);
                        }
                        self.call_runtime(FN_POOL_NEW);
                        self.emit_set(res, WasmValType::I32);
                    } else if let Some((res, _)) = result
                        && let Some(tag) = self.enum_tags.get(callee).copied().or(match callee {
                            "Some" | "Err" => Some(1),
                            "Ok" => Some(0),
                            _ => None,
                        })
                    {
                        self.emit_enum(res, tag, operands);
                    } else {
                        self.unsupported.push(format!("builtin call to {callee}"));
                    }
                }
                _ => self.unsupported.push(op_name.clone()),
            },
            MlirOp::MemRefDealloc { .. } => {}
            other => self.unsupported.push(format!("`{}`", mlir_op_kind(other))),
        }
    }

    fn call_runtime(&mut self, index: u32) {
        wasm_indexed(&mut self.code, 0x10, self.imports + index);
    }

    fn emit_value_eq(&mut self, ty: &avocet_hir::Ty, a: u32, b: u32) {
        use avocet_hir::Ty;
        match ty {
            Ty::Unit => wasm_i32(&mut self.code, 1),
            Ty::Str => {
                wasm_indexed(&mut self.code, 0x20, a);
                wasm_indexed(&mut self.code, 0x20, b);
                self.call_runtime(FN_STR_EQ);
            }
            Ty::Optional(inner) => {
                for value in [a, b] {
                    wasm_indexed(&mut self.code, 0x20, value);
                    self.code.extend([0x45, 0x45]);
                }
                self.code.extend([0x71, 0x04, 0x7F]);
                self.emit_payload_eq(inner, a, b);
                self.code.push(0x05);
                wasm_indexed(&mut self.code, 0x20, a);
                wasm_indexed(&mut self.code, 0x20, b);
                self.code.extend([0x46, 0x0B]);
            }
            Ty::Result { ok, err } => {
                for value in [a, b] {
                    wasm_indexed(&mut self.code, 0x20, value);
                    self.emit_wasm_load(WasmValType::I64, 0);
                }
                self.code.extend([0x51, 0x04, 0x7F]);
                wasm_indexed(&mut self.code, 0x20, a);
                self.emit_wasm_load(WasmValType::I64, 0);
                self.code.extend([0x50, 0x04, 0x7F]);
                self.emit_payload_eq(ok, a, b);
                self.code.push(0x05);
                self.emit_payload_eq(err, a, b);
                self.code.extend([0x0B, 0x05]);
                wasm_i32(&mut self.code, 0);
                self.code.push(0x0B);
            }
            Ty::List(item) => {
                let size = self.alloc_anon_local(WasmValType::I32);
                wasm_indexed(&mut self.code, 0x20, a);
                self.emit_wasm_load(WasmValType::I32, 0);
                wasm_indexed(&mut self.code, 0x22, size);
                wasm_indexed(&mut self.code, 0x20, b);
                self.emit_wasm_load(WasmValType::I32, 0);
                self.code.extend([0x46, 0x04, 0x7F]);
                let equal = self.alloc_anon_local(WasmValType::I32);
                wasm_i32(&mut self.code, 1);
                wasm_indexed(&mut self.code, 0x21, equal);
                self.code.extend([0x02, 0x40, 0x03, 0x40]);
                // Exit if the list is exhausted or the prior elements differ.
                wasm_indexed(&mut self.code, 0x20, equal);
                self.code.push(0x45);
                wasm_indexed(&mut self.code, 0x20, size);
                self.code.extend([0x45, 0x72, 0x0D, 1]);
                wasm_indexed(&mut self.code, 0x20, size);
                wasm_i32(&mut self.code, 1);
                self.code.push(0x6B);
                wasm_indexed(&mut self.code, 0x21, size);
                let item_ty = mlir_ty_to_wasm(&crate::lower::ty_to_mlir(item));
                let locals = [a, b].map(|value| {
                    wasm_indexed(&mut self.code, 0x20, value);
                    self.emit_wasm_load(WasmValType::I32, LIST_BUFFER);
                    wasm_indexed(&mut self.code, 0x20, size);
                    wasm_i32(&mut self.code, 3);
                    self.code.extend([0x74, 0x6A]);
                    self.emit_wasm_load(item_ty, 0);
                    let local = self.alloc_anon_local(item_ty);
                    wasm_indexed(&mut self.code, 0x21, local);
                    local
                });
                self.emit_value_eq(item, locals[0], locals[1]);
                wasm_indexed(&mut self.code, 0x21, equal);
                self.code.extend([0x0C, 0, 0x0B, 0x0B]);
                wasm_indexed(&mut self.code, 0x20, equal);
                self.code.push(0x05);
                wasm_i32(&mut self.code, 0);
                self.code.push(0x0B);
            }
            Ty::Tuple(_) | Ty::Map { .. } | Ty::Named { .. } | Ty::Fn { .. } | Ty::Error => {
                self.unsupported
                    .push(format!("structural equality of {ty}"));
            }
            other => {
                wasm_indexed(&mut self.code, 0x20, a);
                wasm_indexed(&mut self.code, 0x20, b);
                self.code
                    .push(match mlir_ty_to_wasm(&crate::lower::ty_to_mlir(other)) {
                        WasmValType::I32 => 0x46,
                        WasmValType::I64 => 0x51,
                        WasmValType::F32 => 0x5B,
                        WasmValType::F64 => 0x61,
                    });
            }
        }
    }

    fn emit_payload_eq(&mut self, ty: &avocet_hir::Ty, a: u32, b: u32) {
        let word = mlir_ty_to_wasm(&crate::lower::ty_to_mlir(ty));
        let locals = [a, b].map(|value| {
            wasm_indexed(&mut self.code, 0x20, value);
            self.emit_wasm_load(word, 8);
            let local = self.alloc_anon_local(word);
            wasm_indexed(&mut self.code, 0x21, local);
            local
        });
        self.emit_value_eq(ty, locals[0], locals[1]);
    }

    fn emit_system_call(
        &mut self,
        op: Operation,
        args: &[(MlirValue, MlirType)],
    ) -> Option<WasmValType> {
        let import = self.sys_index?;
        let scratch = self.alloc_anon_local(WasmValType::I32);
        wasm_i32(&mut self.code, 8);
        self.call_runtime(FN_ALLOC);
        wasm_indexed(&mut self.code, 0x21, scratch);
        wasm_i32(&mut self.code, op.id as i32);
        for i in 0..2 {
            if i < op.strings {
                let (arg, _) = args.get(i)?;
                self.emit_get(arg, WasmValType::I32);
                wasm_i32(&mut self.code, 8);
                self.code.push(0x6A);
                self.emit_get(arg, WasmValType::I32);
                self.emit_wasm_load(WasmValType::I32, 0);
            } else {
                wasm_i32(&mut self.code, 0);
                wasm_i32(&mut self.code, 0);
            }
        }
        if let Some((number, _)) = args.get(op.strings) {
            self.emit_get(number, WasmValType::I64);
        } else {
            self.code.extend([0x42, 0]);
        }
        wasm_indexed(&mut self.code, 0x20, scratch);
        wasm_indexed(&mut self.code, 0x10, import);

        wasm_indexed(&mut self.code, 0x20, scratch);
        self.emit_wasm_load(WasmValType::I32, 0);
        let wire = self.alloc_anon_local(WasmValType::I32);
        wasm_indexed(&mut self.code, 0x21, wire);
        Some(match op.ret {
            SystemReturn::Plain(value) => self.emit_system_value(value, wire),
            SystemReturn::Result(value) => {
                self.emit_system_tagged(wire, value, SystemValue::String);
                WasmValType::I32
            }
            SystemReturn::IoResult => {
                self.emit_system_tagged(wire, SystemValue::OptionalString, SystemValue::IoError);
                WasmValType::I32
            }
        })
    }

    fn emit_system_tagged(&mut self, wire: u32, ok: SystemValue, err: SystemValue) {
        let tag = self.alloc_anon_local(WasmValType::I64);
        wasm_indexed(&mut self.code, 0x20, wire);
        self.emit_wasm_load(WasmValType::I64, 0);
        wasm_indexed(&mut self.code, 0x21, tag);
        let item = self.alloc_anon_local(WasmValType::I32);
        wasm_indexed(&mut self.code, 0x20, wire);
        wasm_i32(&mut self.code, 8);
        self.code.push(0x6A);
        wasm_indexed(&mut self.code, 0x21, item);
        let boxed = self.alloc_anon_local(WasmValType::I32);
        wasm_i32(&mut self.code, 16);
        self.call_runtime(FN_ALLOC);
        wasm_indexed(&mut self.code, 0x22, boxed);
        wasm_indexed(&mut self.code, 0x20, tag);
        self.emit_wasm_store(WasmValType::I64, 0);
        wasm_indexed(&mut self.code, 0x20, boxed);
        wasm_indexed(&mut self.code, 0x20, tag);
        self.code.extend([0x50, 0x04, 0x7E]); // Ok if tag is zero
        let ok_ty = self.emit_system_value(ok, item);
        if ok_ty == WasmValType::I32 {
            self.code.push(0xAD);
        }
        self.code.push(0x05);
        self.emit_system_value(err, item);
        self.code.extend([0xAD, 0x0B]);
        self.emit_wasm_store(WasmValType::I64, 8);
        wasm_indexed(&mut self.code, 0x20, boxed);
    }

    fn emit_system_value(&mut self, value: SystemValue, wire: u32) -> WasmValType {
        match value {
            SystemValue::OptionalString => {
                wasm_indexed(&mut self.code, 0x20, wire);
                self.emit_wasm_load(WasmValType::I64, 0);
                self.code.extend([0x50, 0x04, 0x7F]);
                wasm_i32(&mut self.code, 0); // none
                self.code.push(0x05);
                self.emit_system_tagged(wire, SystemValue::String, SystemValue::String);
                self.code.push(0x0B);
                WasmValType::I32
            }
            SystemValue::IoError => {
                let record = self.alloc_anon_local(WasmValType::I32);
                wasm_i32(&mut self.code, 8);
                self.call_runtime(FN_ALLOC);
                wasm_indexed(&mut self.code, 0x22, record);
                self.emit_system_value(SystemValue::String, wire);
                self.code.push(0xAD); // A record field occupies one i64 slot.
                self.emit_wasm_store(WasmValType::I64, 0);
                wasm_indexed(&mut self.code, 0x20, record);
                WasmValType::I32
            }
            SystemValue::Word => {
                wasm_indexed(&mut self.code, 0x20, wire);
                self.emit_wasm_load(WasmValType::I64, 0);
                WasmValType::I64
            }
            SystemValue::String => {
                let size = self.alloc_anon_local(WasmValType::I32);
                wasm_indexed(&mut self.code, 0x20, wire);
                self.emit_wasm_load(WasmValType::I32, 0);
                wasm_i32(&mut self.code, 8);
                self.code.push(0x6A);
                wasm_indexed(&mut self.code, 0x22, size);
                self.call_runtime(FN_ALLOC);
                let string = self.alloc_anon_local(WasmValType::I32);
                wasm_indexed(&mut self.code, 0x22, string);
                wasm_indexed(&mut self.code, 0x20, wire);
                wasm_indexed(&mut self.code, 0x20, size);
                self.code.extend([0xFC, 10, 0, 0]);
                wasm_indexed(&mut self.code, 0x20, string);
                WasmValType::I32
            }
            SystemValue::Strings => {
                let end = self.alloc_anon_local(WasmValType::I32);
                let list = self.alloc_anon_local(WasmValType::I32);
                let next = self.alloc_anon_local(WasmValType::I32);
                let cursor = self.alloc_anon_local(WasmValType::I32);

                wasm_indexed(&mut self.code, 0x20, wire);
                self.emit_wasm_load(WasmValType::I64, 0);
                self.call_runtime(FN_LIST_NEW);
                wasm_indexed(&mut self.code, 0x22, list);
                self.emit_wasm_load(WasmValType::I32, LIST_BUFFER);
                wasm_indexed(&mut self.code, 0x22, cursor);
                wasm_indexed(&mut self.code, 0x20, wire);
                self.emit_wasm_load(WasmValType::I32, 0);
                wasm_i32(&mut self.code, 3);
                self.code.extend([0x74, 0x6A]);
                wasm_indexed(&mut self.code, 0x21, end);
                wasm_indexed(&mut self.code, 0x20, wire);
                wasm_i32(&mut self.code, 8);
                self.code.push(0x6A);
                wasm_indexed(&mut self.code, 0x21, next);

                self.code.extend([0x02, 0x40, 0x03, 0x40]);
                wasm_indexed(&mut self.code, 0x20, cursor);
                wasm_indexed(&mut self.code, 0x20, end);
                self.code.extend([0x46, 0x0D, 1]);
                wasm_indexed(&mut self.code, 0x20, cursor);
                self.emit_system_value(SystemValue::String, next);
                self.emit_wasm_store(WasmValType::I32, 0);
                wasm_indexed(&mut self.code, 0x20, next);
                wasm_indexed(&mut self.code, 0x20, next);
                self.emit_wasm_load(WasmValType::I32, 0);
                wasm_i32(&mut self.code, 8);
                self.code.extend([0x6A, 0x6A]);
                wasm_indexed(&mut self.code, 0x21, next);
                wasm_indexed(&mut self.code, 0x20, cursor);
                wasm_i32(&mut self.code, 8);
                self.code.push(0x6A);
                wasm_indexed(&mut self.code, 0x21, cursor);
                self.code.extend([0x0C, 0, 0x0B, 0x0B]);
                wasm_indexed(&mut self.code, 0x20, list);
                WasmValType::I32
            }
        }
    }

    fn emit_time_builtin(
        &mut self,
        callee: &str,
        args: &[(MlirValue, MlirType)],
    ) -> Option<WasmValType> {
        let (first, _) = args.first()?;
        let (scale, op) = match callee {
            "std.time.ns" | "std.time.Duration.as_nanos" => (1, None),
            "std.time.us" => (1_000, Some(0x7E)),
            "std.time.ms" => (1_000_000, Some(0x7E)),
            "std.time.sec" => (1_000_000_000, Some(0x7E)),
            "std.time.Duration.as_micros" => (1_000, Some(0x7F)),
            "std.time.Duration.as_millis" => (1_000_000, Some(0x7F)),
            "std.time.Duration.as_secs" => (1_000_000_000, Some(0x7F)),
            "std.time.secs_f64" => {
                self.emit_get(first, WasmValType::F64);
                self.code.push(0x44);
                self.code.extend(1_000_000_000_f64.to_le_bytes());
                self.code.extend([0xA2, 0xFC, 6]); // f64.mul, i64.trunc_sat_f64_s
                return Some(WasmValType::I64);
            }
            "std.time.Duration.as_secs_f64" => {
                self.emit_get(first, WasmValType::I64);
                self.code.extend([0xB9, 0x44]);
                self.code.extend(1_000_000_000_f64.to_le_bytes());
                self.code.push(0xA3);
                return Some(WasmValType::F64);
            }
            "std.time.Duration.abs" => {
                self.code.extend([0x42, 0]);
                self.emit_get(first, WasmValType::I64);
                self.code.push(0x7D);
                self.emit_get(first, WasmValType::I64);
                self.emit_get(first, WasmValType::I64);
                self.code.extend([0x42, 0, 0x53, 0x1B]);
                return Some(WasmValType::I64);
            }
            "std.time.Instant.elapsed" => {
                self.emit_system_call(wasm_system::operation("std.time.now")?, &[])?;
                self.emit_get(first, WasmValType::I64);
                self.code.push(0x7D);
                return Some(WasmValType::I64);
            }
            "std.time.Duration.mul"
            | "std.time.Duration.div"
            | "std.time.Instant.since"
            | "std.time.Instant.plus" => {
                let (second, _) = args.get(1)?;
                self.emit_get(first, WasmValType::I64);
                self.emit_get(second, WasmValType::I64);
                self.code.push(match callee {
                    "std.time.Duration.mul" => 0x7E,
                    "std.time.Duration.div" => 0x7F,
                    "std.time.Instant.since" => 0x7D,
                    _ => 0x7C,
                });
                return Some(WasmValType::I64);
            }
            _ => return None,
        };
        self.emit_get(first, WasmValType::I64);
        if let Some(op) = op {
            self.code.push(0x42);
            write_i64_leb(&mut self.code, scale);
            self.code.push(op);
        }
        Some(WasmValType::I64)
    }

    fn emit_pool_method(
        &mut self,
        method: &str,
        result: &MlirValue,
        ty: &MlirType,
        args: &[(MlirValue, MlirType)],
        elem_rc: bool,
    ) {
        let result_ty = mlir_ty_to_wasm(ty);
        let actual_ty = match (method, args) {
            ("len" | "is_empty", [(pool, _)]) => {
                self.emit_get(pool, WasmValType::I32);
                self.emit_wasm_load(WasmValType::I64, 0);
                if method == "is_empty" {
                    self.code.push(0x50);
                    WasmValType::I32
                } else {
                    WasmValType::I64
                }
            }
            ("insert", [(pool, _), (value, ty)]) => {
                self.emit_get(pool, WasmValType::I32);
                self.emit_pool_value(value, ty, elem_rc);
                self.call_runtime(FN_POOL_INSERT);
                WasmValType::I64
            }
            ("get" | "remove" | "contains" | "set", [(pool, _), (handle, _), ..]) => {
                self.emit_get(pool, WasmValType::I32);
                self.emit_get(handle, WasmValType::I64);
                if method == "remove" {
                    self.call_runtime(FN_POOL_REMOVE);
                } else {
                    self.call_runtime(FN_POOL_FIND);
                }
                let found = self.alloc_anon_local(WasmValType::I32);
                wasm_indexed(&mut self.code, 0x21, found);
                match method {
                    "contains" => {
                        wasm_indexed(&mut self.code, 0x20, found);
                        self.code.extend([0x45, 0x45]);
                    }
                    "set" => {
                        let [_, _, (value, ty)] = args else {
                            self.unsupported
                                .push("Pool.set with incorrect arity".into());
                            return;
                        };
                        wasm_indexed(&mut self.code, 0x20, found);
                        self.code.extend([0x04, 0x40]); // if found
                        wasm_indexed(&mut self.code, 0x20, found);
                        self.emit_pool_value(value, ty, elem_rc);
                        self.emit_wasm_store(WasmValType::I32, 8);
                        self.code.push(0x0B);
                        wasm_indexed(&mut self.code, 0x20, found);
                        self.code.extend([0x45, 0x45]);
                    }
                    _ => {
                        if method == "get" {
                            wasm_indexed(&mut self.code, 0x20, found);
                            self.code.extend([0x04, 0x7F]);
                            wasm_indexed(&mut self.code, 0x20, found);
                            self.emit_wasm_load(WasmValType::I32, 8);
                            self.code.push(0x05);
                            wasm_i32(&mut self.code, 0);
                            self.code.push(0x0B);
                            wasm_indexed(&mut self.code, 0x21, found);
                        }
                        // Option boxes from the pool may still be held by another pool version.
                        wasm_indexed(&mut self.code, 0x20, found);
                        self.call_runtime(FN_RC_INC);
                        if elem_rc {
                            wasm_indexed(&mut self.code, 0x20, found);
                            self.code.extend([0x04, 0x40]);
                            wasm_indexed(&mut self.code, 0x20, found);
                            self.emit_wasm_load(WasmValType::I32, 8);
                            self.call_runtime(FN_RC_INC);
                            self.code.push(0x0B);
                        }
                        wasm_indexed(&mut self.code, 0x20, found);
                    }
                }
                WasmValType::I32
            }
            ("clear", [(pool, _)]) => {
                self.emit_get(pool, WasmValType::I32);
                self.call_runtime(FN_POOL_CLEAR);
                wasm_i32(&mut self.code, 0); // unit
                WasmValType::I32
            }
            _ => {
                self.unsupported.push(format!("Pool.{method}"));
                return;
            }
        };
        self.emit_coerce(actual_ty, result_ty);
        self.emit_set(result, result_ty);
    }

    /// A pool slot holds an option box, so every word value (including zero) can be present.
    fn emit_pool_value(&mut self, value: &MlirValue, ty: &MlirType, carries_ref: bool) {
        if carries_ref {
            self.emit_get(value, WasmValType::I32);
            self.call_runtime(FN_RC_INC);
        }
        let slot = self.alloc_anon_local(WasmValType::I32);
        wasm_i32(&mut self.code, 16);
        self.call_runtime(FN_ALLOC);
        wasm_indexed(&mut self.code, 0x22, slot);
        self.code.extend([0x42, 1]);
        self.emit_wasm_store(WasmValType::I64, 0);
        wasm_indexed(&mut self.code, 0x20, slot);
        self.emit_word(value, ty);
        self.emit_wasm_store(WasmValType::I64, 8);
        wasm_indexed(&mut self.code, 0x20, slot);
    }

    fn emit_static_str(&mut self, text: &str) {
        let offset = (DATA_START as usize + self.data.len()).next_multiple_of(8);
        self.data.resize(offset - DATA_START as usize, 0);
        self.data.extend((text.len() as u64).to_le_bytes());
        self.data.extend(text.as_bytes());
        wasm_i32(&mut self.code, offset as i32);
    }

    fn emit_as_string(&mut self, value: &MlirValue, ty: &MlirType) {
        match ty {
            MlirType::AvocetStr => self.emit_get(value, WasmValType::I32),
            MlirType::I1 => {
                self.emit_static_str("true");
                self.emit_static_str("false");
                self.emit_get(value, WasmValType::I32);
                self.code.push(0x1B); // select
            }
            MlirType::I8 | MlirType::I16 | MlirType::I32 | MlirType::I64 => {
                self.emit_get(value, WasmValType::I64);
                self.call_runtime(FN_FORMAT_INT);
            }
            _ => self
                .unsupported
                .push(format!("formatting {ty} as a string")),
        }
    }

    fn emit_string_interp(&mut self, result: &MlirValue, parts: &[(MlirValue, MlirType)]) {
        // Accumulate lengths in i64 so a sum cannot wrap in the 32-bit address space.
        let length = self.alloc_anon_local(WasmValType::I64);
        self.code.extend([0x42, 0]);
        wasm_indexed(&mut self.code, 0x21, length);
        let mut strings = Vec::with_capacity(parts.len());
        for (value, ty) in parts {
            let text = self.alloc_anon_local(WasmValType::I32);
            self.emit_as_string(value, ty);
            wasm_indexed(&mut self.code, 0x22, text);
            self.emit_wasm_load(WasmValType::I64, 0);
            wasm_indexed(&mut self.code, 0x20, length);
            self.code.push(0x7C);
            wasm_indexed(&mut self.code, 0x21, length);
            strings.push(text);
        }
        wasm_indexed(&mut self.code, 0x20, length);
        self.code.push(0x42);
        write_i64_leb(&mut self.code, i64::from(i32::MAX - 16));
        self.code.extend([0x56, 0x04, 0x40, 0x00, 0x0B]);
        wasm_indexed(&mut self.code, 0x20, length);
        self.code.push(0xA7);
        wasm_i32(&mut self.code, 8);
        self.code.push(0x6A);
        self.call_runtime(FN_ALLOC);
        self.emit_set(result, WasmValType::I32);
        self.emit_get(result, WasmValType::I32);
        wasm_indexed(&mut self.code, 0x20, length);
        self.emit_wasm_store(WasmValType::I64, 0);
        let dest = self.alloc_anon_local(WasmValType::I32);
        self.emit_get(result, WasmValType::I32);
        wasm_i32(&mut self.code, 8);
        self.code.push(0x6A);
        wasm_indexed(&mut self.code, 0x21, dest);
        let size = self.alloc_anon_local(WasmValType::I32);
        for text in strings {
            wasm_indexed(&mut self.code, 0x20, dest);
            wasm_indexed(&mut self.code, 0x20, text);
            wasm_i32(&mut self.code, 8);
            self.code.push(0x6A);
            wasm_indexed(&mut self.code, 0x20, text);
            self.emit_wasm_load(WasmValType::I32, 0);
            wasm_indexed(&mut self.code, 0x22, size);
            self.code.extend([0xFC, 10, 0, 0]); // memory.copy
            wasm_indexed(&mut self.code, 0x20, dest);
            wasm_indexed(&mut self.code, 0x20, size);
            self.code.push(0x6A);
            wasm_indexed(&mut self.code, 0x21, dest);
        }
    }

    fn emit_word(&mut self, value: &MlirValue, ty: &MlirType) {
        let ty = mlir_ty_to_wasm(ty);
        self.emit_get(value, ty);
        match ty {
            WasmValType::F32 => self.code.extend([0xBC, 0xAD]), // i32.reinterpret_f32 then extend
            WasmValType::F64 => self.code.push(0xBD),           // i64.reinterpret_f64
            WasmValType::I32 => self.code.push(0xAD),
            WasmValType::I64 => {}
        }
    }

    fn emit_enum(&mut self, res: &MlirValue, tag: i32, fields: &[(MlirValue, MlirType)]) {
        // A boxed variant holds an i64 tag followed by eight bytes per field.
        wasm_i32(&mut self.code, ((fields.len() + 1) * 8) as i32);
        self.call_runtime(FN_ALLOC);
        self.emit_set(res, WasmValType::I32);
        self.emit_get(res, WasmValType::I32);
        self.code.push(0x42);
        write_i64_leb(&mut self.code, i64::from(tag));
        self.emit_wasm_store(WasmValType::I64, 0);
        for (index, (field, ty)) in fields.iter().enumerate() {
            let ty = mlir_ty_to_wasm(ty);
            self.emit_get(res, WasmValType::I32);
            self.emit_get(field, ty);
            self.emit_wasm_store(ty, ((index + 1) * 8) as u32);
        }
    }

    fn emit_memref_addr(&mut self, memref: &MlirValue, indices: &[MlirValue]) {
        self.emit_get(memref, WasmValType::I32);
        if let Some(idx) = indices.first() {
            self.emit_wasm_load(WasmValType::I32, LIST_BUFFER);
            self.emit_get(idx, WasmValType::I64);
            self.code.push(0xA7); // i32.wrap_i64
            self.code.push(0x41);
            write_i32_leb(&mut self.code, 3);
            self.code.push(0x74); // i32.shl (idx * 8)
            self.code.push(0x6A); // buffer + byte_offset
        }
    }

    fn emit_wasm_load(&mut self, ty: WasmValType, offset: u32) {
        let (opcode, align) = match ty {
            WasmValType::I32 => (0x28, 2),
            WasmValType::I64 => (0x29, 3),
            WasmValType::F32 => (0x2A, 2),
            WasmValType::F64 => (0x2B, 3),
        };
        self.code.push(opcode);
        write_u32_leb(&mut self.code, align);
        write_u32_leb(&mut self.code, offset);
    }

    fn emit_wasm_store(&mut self, ty: WasmValType, offset: u32) {
        let (opcode, align) = match ty {
            WasmValType::I32 => (0x36, 2),
            WasmValType::I64 => (0x37, 3),
            WasmValType::F32 => (0x38, 2),
            WasmValType::F64 => (0x39, 3),
        };
        self.code.push(opcode);
        write_u32_leb(&mut self.code, align);
        write_u32_leb(&mut self.code, offset);
    }
}

fn collect_struct_field_offsets(module: &MlirModule) -> HashMap<String, u32> {
    let mut offsets = HashMap::new();
    fn scan(ops: &[MlirOp], offsets: &mut HashMap<String, u32>) {
        for op in ops {
            match op {
                MlirOp::AvocetGeneric { attrs, .. } => {
                    for (k, v) in attrs {
                        if k == "fields"
                            && let MlirAttr::StrArray(names) = v
                        {
                            for (idx, name) in names.iter().enumerate() {
                                offsets.entry(name.clone()).or_insert((idx * 8) as u32);
                            }
                        }
                    }
                }
                MlirOp::AvocetAllocAt { fields, .. } => {
                    for (idx, (name, _, _)) in fields.iter().enumerate() {
                        offsets.entry(name.clone()).or_insert((idx * 8) as u32);
                    }
                }
                MlirOp::ScfIf {
                    then_ops, else_ops, ..
                } => {
                    scan(then_ops, offsets);
                    scan(else_ops, offsets);
                }
                MlirOp::ScfFor { body_ops, .. } | MlirOp::AffineFor { body_ops, .. } => {
                    scan(body_ops, offsets);
                }
                _ => {}
            }
        }
    }
    for f in &module.functions {
        for bb in &f.blocks {
            scan(&bb.ops, &mut offsets);
        }
    }
    offsets
}

fn attr_str<'a>(attrs: &'a [(String, MlirAttr)], name: &str) -> Option<&'a str> {
    attrs.iter().find_map(|(key, value)| match value {
        MlirAttr::Str(s) if key == name => Some(s.as_str()),
        _ => None,
    })
}

fn attr_int(attrs: &[(String, MlirAttr)], name: &str) -> Option<i64> {
    attrs.iter().find_map(|(key, value)| match value {
        MlirAttr::Int(n) if key == name => Some(*n),
        _ => None,
    })
}

fn extract_field_offset_bytes(
    attrs: &[(String, MlirAttr)],
    field_offsets: &HashMap<String, u32>,
) -> u32 {
    for (k, v) in attrs {
        if k == "index"
            && let MlirAttr::Int(i) = v
        {
            return (*i).max(0) as u32 * 8;
        }
        if k == "field"
            && let MlirAttr::Str(name) = v
            && let Some(&off) = field_offsets.get(name)
        {
            return off;
        }
    }
    0
}

/// Variant name of `op` (`VectorFma`, `LinalgGeneric`, ...) for unsupported-operation errors.
fn mlir_op_kind(op: &MlirOp) -> String {
    let debug = format!("{op:?}");
    debug
        .split(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or("operation")
        .to_string()
}

fn compile_mlir_func_to_wasm(
    func: &MlirFunc,
    fn_index_map: &HashMap<String, (u32, WasmFuncSig)>,
    field_offsets: &HashMap<String, u32>,
    enum_tags: &HashMap<String, i32>,
    imports: u32,
    sys_index: Option<u32>,
    data: &mut Vec<u8>,
) -> Result<Vec<u8>, String> {
    let mut comp = WasmFnCompiler::new(
        func,
        fn_index_map,
        field_offsets,
        enum_tags,
        imports,
        sys_index,
        data,
    );
    let ret_wt = func.return_ty.as_ref().map(mlir_ty_to_wasm);

    if func.blocks.is_empty() {
        return Err(format!("{}: WASM function has no body", func.name));
    }

    // Predeclare all SSA results across all blocks so multi-block CFG jumps resolve exact types.
    for bb in &func.blocks {
        comp.predeclare_ops(&bb.ops);
    }

    if let [bb] = func.blocks.as_slice()
        && let MlirTerminator::Return { value } = &bb.terminator
    {
        // A single return block needs no CFG dispatcher.
        comp.emit_ops(&bb.ops);
        match (value, ret_wt) {
            (Some((v, _)), Some(rt)) => comp.emit_get(v, rt),
            (None, None) => {}
            _ => return Err(format!("{}: WASM return type mismatch", func.name)),
        }
        return comp.finish(&func.name);
    }

    // General multi-block CFG path: structured `loop` + nested `block` + `br_table` dispatcher.
    let label_to_idx: HashMap<&str, usize> = func
        .blocks
        .iter()
        .enumerate()
        .map(|(i, bb)| (bb.label.as_str(), i))
        .collect();
    let n = func.blocks.len();
    let pc_local = comp.alloc_anon_local(WasmValType::I32);

    // pc = 0
    comp.code.push(0x41);
    write_i32_leb(&mut comp.code, 0);
    comp.code.push(0x21);
    write_u32_leb(&mut comp.code, pc_local);

    // Outer CFG loop (depth from inside block k is `n - k`)
    comp.code.push(0x03); // loop void
    comp.code.push(0x40);
    for _ in 0..n {
        comp.code.push(0x02); // block void
        comp.code.push(0x40);
    }

    // Dispatch on `$pc` via `br_table 0 1 ... n-1 0`
    comp.code.push(0x20); // local.get pc
    write_u32_leb(&mut comp.code, pc_local);
    comp.code.push(0x0E); // br_table
    write_u32_leb(&mut comp.code, n as u32);
    for idx in 0..n {
        write_u32_leb(&mut comp.code, idx as u32);
    }
    write_u32_leb(&mut comp.code, 0); // default target = bb0

    for (k, bb) in func.blocks.iter().enumerate() {
        comp.code.push(0x0B); // end block k -> entry of bb[k]
        comp.emit_ops(&bb.ops);
        let loop_depth = (n - 1 - k) as u32;
        match &bb.terminator {
            MlirTerminator::Br { target } => {
                let tidx = label_to_idx.get(target.as_str()).copied().unwrap_or(0) as i32;
                comp.code.push(0x41);
                write_i32_leb(&mut comp.code, tidx);
                comp.code.push(0x21);
                write_u32_leb(&mut comp.code, pc_local);
                comp.code.push(0x0C); // br $cfg_loop
                write_u32_leb(&mut comp.code, loop_depth);
            }
            MlirTerminator::CondBr {
                cond,
                then_target,
                else_target,
            } => {
                let t_idx = label_to_idx.get(then_target.as_str()).copied().unwrap_or(0) as i32;
                let e_idx = label_to_idx.get(else_target.as_str()).copied().unwrap_or(0) as i32;
                comp.emit_get(cond, WasmValType::I32);
                comp.code.push(0x04); // if void
                comp.code.push(0x40);
                comp.code.push(0x41);
                write_i32_leb(&mut comp.code, t_idx);
                comp.code.push(0x21);
                write_u32_leb(&mut comp.code, pc_local);
                comp.code.push(0x05); // else
                comp.code.push(0x41);
                write_i32_leb(&mut comp.code, e_idx);
                comp.code.push(0x21);
                write_u32_leb(&mut comp.code, pc_local);
                comp.code.push(0x0B); // end if
                comp.code.push(0x0C); // br $cfg_loop
                write_u32_leb(&mut comp.code, loop_depth);
            }
            MlirTerminator::Return {
                value: Some((v, _)),
            } => {
                if let Some(rt) = ret_wt {
                    comp.emit_get(v, rt);
                }
                comp.code.push(0x0F); // return
            }
            MlirTerminator::Return { value: None } => {
                if ret_wt.is_some() {
                    return Err(format!("{}: WASM return value is missing", func.name));
                }
                comp.code.push(0x0F); // return
            }
        }
    }

    comp.code.push(0x0B); // end outer loop
    comp.code.push(0x00); // unreachable (satisfies non-void return type)

    comp.finish(&func.name)
}

pub(super) fn finalize_wasm_body(extra_locals: &[WasmValType], instrs: &[u8]) -> Vec<u8> {
    // Run-length encode local declarations for compact Core WASM encoding.
    let mut runs: Vec<(u32, WasmValType)> = Vec::new();
    for &ty in extra_locals {
        if let Some((cnt, last_ty)) = runs.last_mut()
            && *last_ty == ty
        {
            *cnt += 1;
        } else {
            runs.push((1, ty));
        }
    }
    let mut body = Vec::with_capacity(instrs.len() + runs.len() * 3 + 4);
    write_u32_leb(&mut body, runs.len() as u32);
    for (cnt, ty) in runs {
        write_u32_leb(&mut body, cnt);
        body.push(ty as u8);
    }
    body.extend_from_slice(instrs);
    body.push(0x0B); // end function
    body
}

// ============================================================================
// Low-Level LEB128 & Section Encoding Helpers
// ============================================================================

fn uses_builtin(ops: &[MlirOp], matches: fn(&str) -> bool) -> bool {
    ops.iter().any(|op| match op {
        MlirOp::AvocetGeneric { op_name, attrs, .. } => {
            op_name == "avocet.call_builtin" && attr_str(attrs, "callee").is_some_and(matches)
        }
        MlirOp::ScfIf {
            then_ops, else_ops, ..
        } => uses_builtin(then_ops, matches) || uses_builtin(else_ops, matches),
        MlirOp::ScfFor { body_ops, .. } | MlirOp::AffineFor { body_ops, .. } => {
            uses_builtin(body_ops, matches)
        }
        _ => false,
    })
}

pub(super) fn wasm_i32(code: &mut Vec<u8>, value: i32) {
    code.push(0x41);
    write_i32_leb(code, value);
}

pub(super) fn wasm_indexed(code: &mut Vec<u8>, opcode: u8, index: u32) {
    code.push(opcode);
    write_u32_leb(code, index);
}

fn write_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    write_u32_leb(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

fn write_name(out: &mut Vec<u8>, s: &str) {
    write_u32_leb(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

pub(super) fn write_u32_leb(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn write_i32_leb(out: &mut Vec<u8>, mut v: i32) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        let done = (v == 0 && (byte & 0x40) == 0) || (v == -1 && (byte & 0x40) != 0);
        out.push(if done { byte } else { byte | 0x80 });
        if done {
            break;
        }
    }
}

fn write_i64_leb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        let done = (v == 0 && (byte & 0x40) == 0) || (v == -1 && (byte & 0x40) != 0);
        out.push(if done { byte } else { byte | 0x80 });
        if done {
            break;
        }
    }
}
