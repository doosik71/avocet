//! Link the WASI system runtime as a private instance of the generated component.

use wasm_compose::graph::{Component, CompositionGraph, EncodeOptions};

pub(super) const INTERFACE: &str = "avocet:system/runtime@0.1.0";
pub(super) const WIT: &str = include_str!("../../../runtime/avocet-wasi/wit/runtime.wit");
const RUNTIME: &[u8] = include_bytes!("../../../runtime/avocet-wasi/avocet_wasi.wasm");

#[derive(Copy, Clone)]
pub(super) enum Value {
    Word,
    String,
    Strings,
    OptionalString,
    IoError,
}

#[derive(Copy, Clone)]
pub(super) enum Return {
    Plain(Value),
    Result(Value),
    IoResult,
}

pub(super) struct Operation {
    pub id: u32,
    pub strings: usize,
    pub ret: Return,
}

pub(super) fn operation(callee: &str) -> Option<Operation> {
    use Return::{IoResult, Plain, Result};
    use Value::{OptionalString, String, Strings, Word};
    let (id, strings, ret) = match callee {
        "std.fs.read_text" => (0, 1, Result(String)),
        "std.fs.write_text" => (1, 2, Result(Word)),
        "std.fs.append_text" => (2, 2, Result(Word)),
        "std.fs.exists" => (3, 1, Plain(Word)),
        "std.fs.is_file" => (4, 1, Plain(Word)),
        "std.fs.is_dir" => (5, 1, Plain(Word)),
        "std.fs.create_dir" => (6, 1, Result(Word)),
        "std.fs.list_dir" => (7, 1, Result(Strings)),
        "std.fs.file_size" => (8, 1, Result(Word)),
        "std.fs.modified_ms" => (9, 1, Result(Word)),
        "std.fs.copy" => (10, 2, Result(Word)),
        "std.fs.rename" => (11, 2, Result(Word)),
        "std.fs.remove_file" => (12, 1, Result(Word)),
        "std.fs.remove_dir" => (13, 1, Result(Word)),
        "std.fs.remove_dir_all" => (14, 1, Result(Word)),
        "std.fs.temp_dir" => (15, 0, Plain(String)),
        "std.fs.current_dir" => (16, 0, Result(String)),
        "std.fs.read_lines" => (17, 1, Result(Strings)),
        "std.fs.write_new" => (18, 2, Result(Word)),
        "std.fs.rename_new" => (19, 2, Result(Word)),
        "std.path.join" => (20, 2, Plain(String)),
        "std.path.normalize" => (21, 1, Plain(String)),
        "std.path.is_absolute" => (22, 1, Plain(Word)),
        "std.path.parent" => (23, 1, Plain(OptionalString)),
        "std.path.file_name" => (24, 1, Plain(OptionalString)),
        "std.path.stem" => (25, 1, Plain(OptionalString)),
        "std.path.extension" => (26, 1, Plain(OptionalString)),
        "std.path.with_extension" => (27, 2, Plain(String)),
        "std.path.components" => (28, 1, Plain(Strings)),
        "std.path.to_native" => (29, 1, Plain(String)),
        "std.path.separator" => (30, 0, Plain(String)),
        "std.time.now" => (31, 0, Plain(Word)),
        "std.time.unix_ms" => (32, 0, Plain(Word)),
        "std.time.sleep" => (33, 0, Plain(Word)),
        "std.time.Duration.to_str" => (34, 0, Plain(String)),
        "std.core.string.starts_with" => (35, 2, Plain(Word)),
        "std.core.string.contains" => (36, 2, Plain(Word)),
        "std.io.read_line" => (37, 0, IoResult),
        _ => return None,
    };
    Some(Operation { id, strings, ret })
}

pub(super) fn link(program: Vec<u8>) -> Result<Vec<u8>, String> {
    let result: Result<Vec<u8>, Box<dyn std::error::Error>> = (|| {
        let program = Component::from_bytes("avocet-program", program)?;
        let service = Component::from_bytes("avocet-system", RUNTIME)?;
        let (import, _) = program
            .import_by_name(INTERFACE)
            .ok_or("compiled program did not import its system runtime")?;
        let (export, ..) = service
            .export_by_name(INTERFACE)
            .ok_or("compiled system runtime lacks its interface export")?;
        let mut graph = CompositionGraph::new();
        let service = graph.add_component(service)?;
        let program = graph.add_component(program)?;
        let service = graph.instantiate(service)?;
        let program = graph.instantiate(program)?;
        graph.connect(service, Some(export), program, import)?;
        graph
            .encode(EncodeOptions {
                define_components: true,
                export: Some(program),
                validate: true,
            })
            .map_err(Into::into)
    })();
    result.map_err(|e: Box<dyn std::error::Error>| format!("system runtime linking: {e}"))
}
