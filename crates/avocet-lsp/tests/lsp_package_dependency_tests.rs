//! `use` of a dependency package declared in `Avocet.toml` and of a sibling module file,
//! resolved by the language server the way `avocet build` resolves them.

use std::fs;
use std::path::{Path, PathBuf};

use avocet_lsp::protocol::uri_to_normalized_path;
use avocet_lsp::{LspServer, path_to_uri};
use serde_json::{Value, json};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("avocet_lsp_pkg_{name}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn manifest(name: &str, deps: &[(&str, &str)]) -> String {
    let mut out = format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
    if !deps.is_empty() {
        out.push_str("\n[dependencies]\n");
        for (dep, path) in deps {
            out.push_str(&format!("{dep} = {{ path = \"{path}\" }}\n"));
        }
    }
    out
}

fn open(server: &mut LspServer, path: &Path) -> Vec<Value> {
    let out = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": { "textDocument": {
            "uri": path_to_uri(path),
            "languageId": "avocet",
            "version": 1,
            "text": fs::read_to_string(path).unwrap(),
        } }
    }));
    out[0]["params"]["diagnostics"].as_array().unwrap().clone()
}

fn definition(server: &mut LspServer, path: &Path, line: u32, character: u32) -> Value {
    let out = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "textDocument/definition",
        "params": {
            "textDocument": { "uri": path_to_uri(path) },
            "position": { "line": line, "character": character }
        }
    }));
    out[0]["result"].clone()
}

const SHARED: &str = "pub struct Acc {\n    pub hits: i64\n}\n\npub fn make(n: i64) -> Acc {\n    return Acc { hits: n }\n}\n";
const UTIL: &str = "pub fn twice(n: i64) -> i64 {\n    return n * 2\n}\n";
const APP: &str = "use shared\nuse text_util\n\npub fn main() {\n    let a = shared.make(20)\n    print(\"{a.hits} {text_util.twice(a.hits)}\")\n}\n";

#[test]
fn workspace_symbol_search_includes_private_declarations_in_all_roots() {
    let dir = scratch("workspace_symbols");
    let first = dir.join("first/src/main.avo");
    let second = dir.join("second/src/main.avo");
    write(&first, "\nfn get_total() -> i64 { return 1 }\n");
    write(&second, "fn get_total() -> i64 { return 2 }\n");

    let mut server = LspServer::new();
    let init = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "rootUri": path_to_uri(&dir.join("first")),
            "workspaceFolders": [
                { "uri": path_to_uri(&dir.join("first")), "name": "first" },
                { "uri": path_to_uri(&dir.join("second")), "name": "second" },
            ],
        }
    }));
    assert_eq!(
        init[0]["result"]["capabilities"]["workspaceSymbolProvider"],
        true
    );

    let search = |server: &mut LspServer, query: &str| {
        let response = server.handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "workspace/symbol",
            "params": { "query": query },
        }));
        response[0]["result"].as_array().unwrap().clone()
    };
    for query in ["get_total", "GtTl", ""] {
        let symbols = search(&mut server, query);
        assert_eq!(symbols.len(), 2, "{symbols:?}");
        for (file, line) in [(&first, 1), (&second, 0)] {
            let expected = uri_to_normalized_path(&path_to_uri(file));
            let symbol = symbols
                .iter()
                .find(|symbol| {
                    symbol["location"]["uri"]
                        .as_str()
                        .is_some_and(|uri| uri_to_normalized_path(uri) == expected)
                })
                .unwrap();
            assert_eq!(symbol["name"], "get_total");
            assert_eq!(symbol["kind"], 12);
            assert_eq!(
                symbol["location"]["range"]["start"],
                json!({"line": line, "character": 3})
            );
        }
    }
    assert!(search(&mut server, "no_such_symbol").is_empty());

    // Workspace searches see unsaved edits through the shared index.
    let uri = path_to_uri(&first);
    server.handle_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{ "text": "fn renamed_total() -> i64 { return 1 }\n" }],
        },
    }));
    assert_eq!(search(&mut server, "get_total").len(), 1);
    let renamed = search(&mut server, "renamed_total");
    assert_eq!(renamed[0]["location"]["uri"], uri);
    fs::remove_dir_all(dir).unwrap();
}

/// Two dependencies whose entries are both `src/lib.avo`, one outside the opened folder:
/// each is the module its package name gives (`text-util` → `text_util`).
#[test]
fn dependencies_of_the_manifest_resolve_by_package_name() {
    let dir = scratch("deps");
    write(
        &dir.join("app/Avocet.toml"),
        &manifest(
            "app",
            &[("shared", "../shared"), ("text-util", "../text-util")],
        ),
    );
    write(&dir.join("app/src/main.avo"), APP);
    write(&dir.join("shared/Avocet.toml"), &manifest("shared", &[]));
    write(&dir.join("shared/src/lib.avo"), SHARED);
    write(
        &dir.join("text-util/Avocet.toml"),
        &manifest("text-util", &[]),
    );
    write(&dir.join("text-util/src/lib.avo"), UTIL);

    // The editor opened only `app/`: the dependencies live beside it.
    let mut server = LspServer::new();
    server.load_workspace_dir(&dir.join("app")).unwrap();
    let main = dir.join("app/src/main.avo");
    let diagnostics = open(&mut server, &main);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    // `shared.make` (line 4) goes to the dependency's entry file.
    let target = definition(&mut server, &main, 4, 19);
    let uri = target["uri"].as_str().unwrap_or_default();
    assert!(uri.ends_with("shared/src/lib.avo"), "{target}");
    assert_eq!(target["range"]["start"]["line"], 4);

    // The import itself resolves to the package even with a same-named function indexed.
    let shadow = dir.join("app/tests/shadow.avo");
    write(&shadow, "pub fn shared() -> i64 {\n    return 0\n}\n");
    open(&mut server, &shadow);
    let target = definition(&mut server, &main, 0, 5);
    assert_eq!(target["uri"], path_to_uri(&dir.join("shared/src/lib.avo")));
    assert_eq!(target["range"]["start"]["line"], 0);
    let target = definition(&mut server, &main, 4, 19);
    assert_eq!(target["uri"], path_to_uri(&dir.join("shared/src/lib.avo")));
    assert_eq!(target["range"]["start"]["line"], 4);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn definitions_follow_the_binding_at_the_cursor() {
    // let dir = scratch("definition_scope");
    let dir = dunce::canonicalize(scratch("definition_scope")).unwrap();
    let main = dir.join("app/src/main.avo");
    let shared = dir.join("shared/src/lib.avo");

    write(
        &dir.join("app/Avocet.toml"),
        &manifest("app", &[("shared", "../shared")]),
    );
    write(&dir.join("shared/Avocet.toml"), &manifest("shared", &[]));

    let shared_source = format!(
        "{SHARED}\nfn hidden() {{}}\n\nimpl Acc {{\n    pub fn read(self) -> i64 {{\n        return self.hits\n    }}\n}}\n"
    );

    write(&shared, &shared_source);
    write(
        &dir.join("app/tests/other.avo"),
        "pub fn missing() {}\npub fn hits() {}\n",
    );
    write(
        &main,
        concat!(
            "use shared as dep\n",
            "pub fn main() {\n",
            "    let value = 1\n",
            "    if true {\n",
            "        let value = value + 1\n",
            "        print(value)\n",
            "    }\n",
            "    print(value)\n",
            "    missing()\n",
            "    dep.hidden()\n",
            "    let item: dep.Acc = dep.make(4)\n",
            "    let dep = dep.make(2)\n",
            "    print(dep.hits)\n",
            "    dep.missing()\n",
            "    print(dep.read())\n",
            "}\n",
        ),
    );

    eprintln!("TEMP = {:?}", std::env::var_os("TEMP"));
    eprintln!("TMP = {:?}", std::env::var_os("TMP"));

    for path in [&dir, &main, &shared] {
        eprintln!("Original  : {path:?}");
        eprintln!("Canonical : {:?}", path.canonicalize());
        eprintln!("URI       : {}", path_to_uri(path));
    }

    let mut server = LspServer::new();
    server.load_workspace_dir(&dir).unwrap();
    open(&mut server, &main);

    let main_uri = path_to_uri(&main);
    let shared_uri = path_to_uri(&shared);

    // Local bindings and shadowing.
    for (label, line, character, declaration) in [
        ("outer value in initializer", 4, 21, 2),
        ("inner value", 5, 15, 4),
        ("outer value after block", 7, 11, 2),
        ("local variable shadows package alias", 12, 11, 11),
    ] {
        let target = definition(&mut server, &main, line, character);

        assert_eq!(target["uri"], main_uri, "{label}: {target}");
        assert_eq!(
            target["range"]["start"]["line"], declaration,
            "{label}: {target}"
        );
    }

    // Unresolved or inaccessible symbols.
    for (label, line, character) in [
        ("function outside application module", 8, 5),
        ("private dependency function", 9, 9),
        ("nonexistent method", 13, 9),
    ] {
        let target = definition(&mut server, &main, line, character);

        assert!(target.is_null(), "{label}: {target}");
    }

    // External symbols without opening the dependency source.
    for (label, line, character, declaration) in [
        ("external type Acc", 10, 19, 0),
        ("external function make", 11, 19, 4),
        ("external field hits", 12, 15, 1),
        ("external method read", 14, 15, 11),
    ] {
        let target = definition(&mut server, &main, line, character);

        assert_eq!(target["uri"], shared_uri, "{label}: {target}");
        assert_eq!(
            target["range"]["start"]["line"], declaration,
            "{label}: {target}"
        );
    }

    // Moving a declaration must update its definition location.
    write(&shared, &format!("\n{shared_source}"));
    open(&mut server, &shared);

    let target = definition(&mut server, &main, 11, 19);

    assert_eq!(target["uri"], shared_uri, "updated make: {target}");
    assert_eq!(
        target["range"]["start"]["line"], 5,
        "updated make: {target}"
    );

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn inline_test_links_transitive_package_dependencies() {
    let dir = scratch("inline_test");
    let main = dir.join("app/src/main.avo");
    write(
        &dir.join("app/Avocet.toml"),
        &manifest("app", &[("shared", "../shared")]),
    );
    write(
        &main,
        "use shared as s\n\ntest \"cross-module call\" {\n    assert s.answer() == 42\n}\n",
    );
    write(
        &dir.join("shared/Avocet.toml"),
        &manifest("shared", &[("util", "../util")]),
    );
    write(
        &dir.join("shared/src/lib.avo"),
        "use util\n\npub fn answer() -> i64 {\n    return util.twice(21)\n}\n\ntest \"cross-module call\" {\n    assert false\n}\n",
    );
    write(&dir.join("util/Avocet.toml"), &manifest("util", &[]));
    write(&dir.join("util/src/lib.avo"), UTIL);

    let mut server = LspServer::new();
    let diagnostics = open(&mut server, &main);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let response = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "workspace/executeCommand",
        "params": {
            "command": "avocet.runTest",
            "arguments": [path_to_uri(&main), "cross-module call"]
        }
    }));
    let result = &response.last().unwrap()["result"];
    assert_eq!(result["status"], "ok", "{response:?}");
    assert_eq!(result["passed"], 1);
    assert_eq!(result["failed"], 0);
    fs::remove_dir_all(dir).unwrap();
}

/// A dependency added to `Avocet.toml` while the editor runs is picked up at the next edit.
#[test]
fn a_dependency_added_to_the_manifest_is_resolved_on_the_next_check() {
    let dir = scratch("added");
    let app_manifest = dir.join("app/Avocet.toml");
    write(&app_manifest, &manifest("app", &[]));
    let main = dir.join("app/src/main.avo");
    write(
        &main,
        "use shared\n\npub fn main() {\n    let a = shared.make(1)\n    print(\"{a.hits}\")\n}\n",
    );
    write(&dir.join("shared/Avocet.toml"), &manifest("shared", &[]));
    write(&dir.join("shared/src/lib.avo"), SHARED);
    write(
        &dir.join("app/tests/shadow.avo"),
        "pub fn shared() -> i64 {\n    return 0\n}\n",
    );

    let mut server = LspServer::new();
    server.load_workspace_dir(&dir.join("app")).unwrap();
    let before = open(&mut server, &main);
    assert!(
        before.iter().any(|d| d["code"] == "E4002"),
        "undeclared dependency: {before:?}"
    );
    assert!(definition(&mut server, &main, 0, 5).is_null());

    // Rewritten with a later modification time than the one recorded.
    std::thread::sleep(std::time::Duration::from_millis(20));
    write(&app_manifest, &manifest("app", &[("shared", "../shared")]));
    let after = open(&mut server, &main);
    assert!(after.is_empty(), "{after:?}");
    assert_eq!(
        definition(&mut server, &main, 0, 5)["uri"],
        path_to_uri(&dir.join("shared/src/lib.avo"))
    );
    fs::remove_dir_all(dir).unwrap();
}

/// Outside a package, `use geometry.temp` is the file `geometry/temp.avo` beside the file
/// using it, as in a single-file `avocet build`, even when that file was never opened.
#[test]
fn sibling_module_files_resolve_outside_a_package() {
    let dir = scratch("siblings");
    let main = dir.join("main.avo");
    write(
        &main,
        "use geometry.temp as t\n\npub fn main() {\n    print(\"{t.boil()}\")\n}\n",
    );
    write(
        &dir.join("geometry/temp.avo"),
        "pub fn boil() -> i64 {\n    return 100\n}\n",
    );

    let mut server = LspServer::new();
    let diagnostics = open(&mut server, &main);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let target = definition(&mut server, &main, 0, 17);
    let uri = target["uri"].as_str().unwrap_or_default();
    assert!(uri.ends_with("geometry/temp.avo"), "{target}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn indexed_std_sources_do_not_shadow_builtin_imports() {
    let dir = scratch("std_imports");
    let main = dir.join("example.avo");
    write(
        &dir.join("stdlib/std/arena.avo"),
        include_str!("../../../stdlib/std/arena.avo"),
    );
    let source = concat!(
        "use std.arena\n\n",
        "test \"pool length\" {\n",
        "    let mut p = Pool.new<i64>()\n",
        "    p.insert(1)\n",
        "    assert p.len() == 1\n",
        "    assert p.len == 1\n",
        "}\n",
    );
    write(&main, source);

    let mut server = LspServer::new();
    server.load_workspace_dir(&dir).unwrap();
    let diagnostics = open(&mut server, &main);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    let changed_source = source.replace(
        "    assert p.len == 1\n",
        "    assert p.len == 1\n    assert p.invalid_symbol == 1\n    print(\"{p.lend}\")\n",
    );
    let response = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": path_to_uri(&main), "version": 2 },
            "contentChanges": [{ "text": changed_source }],
        },
    }));
    let diagnostics = response[0]["params"]["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
    for (diagnostic, field) in diagnostics.iter().zip(["invalid_symbol", "lend"]) {
        assert_eq!(diagnostic["code"], "E4008");
        assert_eq!(
            diagnostic["message"],
            format!("Unknown field '{field}' on struct 'std.arena.Pool'.")
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn package_submodule_definitions_and_tests_use_manifest_exports() {
    let dir = scratch("exports");
    let main = dir.join("app/src/main.avo");
    let shared_manifest = dir.join("shared/Avocet.toml");
    let shared_config = manifest("shared", &[]);
    let rates = dir.join("shared/src/units/rates.avo");
    write(
        &dir.join("app/Avocet.toml"),
        &manifest("app", &[("shared", "../shared")]),
    );
    write(
        &shared_manifest,
        &format!("{shared_config}exports = [\"units.rates\"]\n"),
    );
    write(
        &main,
        "use shared.units.rates as r\n\ntest \"rates\" {\n    assert r.answer() == 42\n}\n",
    );
    write(&dir.join("shared/src/lib.avo"), "");
    write(
        &rates,
        "use helper\n\npub fn answer() -> i64 {\n    return helper.twice(21)\n}\n",
    );
    write(&dir.join("shared/src/helper.avo"), UTIL);
    write(
        &dir.join("app/src/shared/units/rates.avo"),
        "pub fn answer() -> i64 {\n    return 0\n}\n",
    );

    let mut server = LspServer::new();
    let diagnostics = open(&mut server, &main);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let target = definition(&mut server, &main, 0, 17);
    assert_eq!(target["uri"], path_to_uri(&rates));
    let target = definition(&mut server, &main, 3, 15);
    assert_eq!(target["uri"], path_to_uri(&rates));
    let response = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "workspace/executeCommand",
        "params": { "command": "avocet.runTest", "arguments": [path_to_uri(&main), "rates"] }
    }));
    assert_eq!(
        response.last().unwrap()["result"]["passed"],
        1,
        "{response:?}"
    );

    std::thread::sleep(std::time::Duration::from_millis(20));
    write(&shared_manifest, &shared_config);
    let diagnostics = open(&mut server, &main);
    assert!(
        diagnostics
            .iter()
            .any(|diag| diag["message"].as_str().unwrap().contains("is private")),
        "{diagnostics:?}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn symlink_uri_and_real_uri_share_open_document_and_definition_identity() {
    use std::os::unix::fs::symlink;

    let dir = scratch("symlink_identity");
    let real_dir = dir.join("real");
    let alias_dir = dir.join("alias");
    fs::create_dir_all(&real_dir).unwrap();
    symlink(&real_dir, &alias_dir).unwrap();
    let real_file = real_dir.join("main.avo");
    write(
        &real_file,
        "pub struct Acc {\n    pub hits: i64\n}\n\npub fn main() {\n    let value = Acc { hits: 1 }\n}\n",
    );
    let alias_file = alias_dir.join("main.avo");
    let alias_uri = format!("file://{}", alias_file.to_string_lossy());
    let real_uri = path_to_uri(&real_file);
    let mut server = LspServer::new();

    let opened = server.handle_message(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": { "textDocument": {
            "uri": alias_uri,
            "languageId": "avocet",
            "version": 1,
            "text": fs::read_to_string(&real_file).unwrap()
        } }
    }));
    assert!(
        opened[0]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let target = definition(&mut server, &real_file, 4, 17);
    assert_eq!(target["uri"], real_uri);
    assert_eq!(target["range"]["start"]["line"], 0);
}
