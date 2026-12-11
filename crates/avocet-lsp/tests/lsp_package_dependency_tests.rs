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
    use std::path::Path;

    // ------------------------------------------------------------
    // Diagnostic helpers
    // ------------------------------------------------------------

    fn dump_path(label: &str, path: &Path) {
        eprintln!("[PATH] {label}");
        eprintln!("  path      : {}", path.display());
        eprintln!("  exists    : {}", path.exists());
        eprintln!("  canonical : {:?}", path.canonicalize());
        eprintln!("  uri       : {}", path_to_uri(path));
    }

    fn dump_source(label: &str, source: &str) {
        eprintln!("\n[SOURCE] {label}");

        for (line, text) in source.lines().enumerate() {
            eprintln!("  {line:3} | {text}");
        }
    }

    // Find a cursor position using source text rather than
    // hard-coded line and character offsets.
    //
    // Both line and character are zero-based.
    // Character offsets are measured in UTF-16 code units.
    fn position(
        source: &str,
        line_text: &str,
        symbol: &str,
        occurrence: usize,
    ) -> (u32, u32) {
        let (line, text) = source
            .lines()
            .enumerate()
            .find(|(_, text)| text.trim() == line_text.trim())
            .unwrap_or_else(|| {
                panic!("Source line not found: {line_text}")
            });

        let (offset, _) = text
            .match_indices(symbol)
            .nth(occurrence)
            .unwrap_or_else(|| {
                panic!(
                    "Symbol '{symbol}' occurrence {occurrence} \
                     not found in '{text}'"
                )
            });

        // Place the cursor inside the symbol.
        let inside_symbol = if symbol.len() > 1 { 1 } else { 0 };

        let character = text[..offset].encode_utf16().count()
            + inside_symbol;

        (line as u32, character as u32)
    }

    fn check_definition(
        server: &mut LspServer,
        source_path: &Path,
        source: &str,
        label: &str,
        line_text: &str,
        symbol: &str,
        occurrence: usize,
        expected: Option<(&Path, u32)>,
        failures: &mut Vec<String>,
    ) {
        let (line, character) =
            position(source, line_text, symbol, occurrence);

        let target =
            definition(server, source_path, line, character);

        eprintln!("\n[CHECK] {label}");
        eprintln!("  source    : {}", line_text.trim());
        eprintln!("  symbol    : {symbol}");
        eprintln!("  cursor    : {line}:{character}");
        eprintln!("  actual    : {target}");

        let failure = match expected {
            None => {
                eprintln!("  expected  : null");

                if target.is_null() {
                    None
                } else {
                    Some(format!(
                        "{label}: unexpected definition: {target}"
                    ))
                }
            }

            Some((expected_path, expected_line)) => {
                let expected_uri = path_to_uri(expected_path);

                eprintln!("  expected URI  : {expected_uri}");
                eprintln!("  expected line : {expected_line}");

                let actual_uri = target["uri"].as_str();

                let actual_line =
                    target["range"]["start"]["line"].as_u64();

                if target.is_null() {
                    Some(format!(
                        "{label}: definition returned NULL"
                    ))
                } else if actual_uri
                    != Some(expected_uri.as_str())
                {
                    Some(format!(
                        "{label}: URI mismatch\n\
                         expected: {expected_uri}\n\
                         actual:   {actual_uri:?}"
                    ))
                } else if actual_line
                    != Some(expected_line as u64)
                {
                    Some(format!(
                        "{label}: declaration line mismatch\n\
                         expected: {expected_line}\n\
                         actual:   {actual_line:?}"
                    ))
                } else {
                    None
                }
            }
        };

        match failure {
            None => {
                eprintln!("  result    : PASS");
            }

            Some(message) => {
                eprintln!("  result    : FAIL");
                eprintln!("  reason    : {message}");
                failures.push(message);
            }
        }
    }

    // ------------------------------------------------------------
    // 1. Create test workspace
    // ------------------------------------------------------------

    eprintln!("\n========== WORKSPACE SETUP ==========");

    let dir = scratch("definition_scope");

    let main = dir.join("app/src/main.avo");
    let shared = dir.join("shared/src/lib.avo");

    let app_manifest = dir.join("app/Avocet.toml");
    let shared_manifest = dir.join("shared/Avocet.toml");

    write(
        &app_manifest,
        &manifest("app", &[("shared", "../shared")]),
    );

    write(
        &shared_manifest,
        &manifest("shared", &[]),
    );

    let shared_source = format!(
        "{SHARED}\n\
         fn hidden() {{}}\n\n\
         impl Acc {{\n\
             pub fn read(self) -> i64 {{\n\
                 return self.hits\n\
             }}\n\
         }}\n"
    );

    write(&shared, &shared_source);

    write(
        &dir.join("app/tests/other.avo"),
        "pub fn missing() {}\npub fn hits() {}\n",
    );

    let main_source = concat!(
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
    );

    write(&main, main_source);

    // ------------------------------------------------------------
    // 2. Dump workspace information
    // ------------------------------------------------------------

    eprintln!("\n========== PATH INFORMATION ==========");

    dump_path("Workspace", &dir);
    dump_path("Application source", &main);
    dump_path("Dependency source", &shared);
    dump_path("Application manifest", &app_manifest);
    dump_path("Dependency manifest", &shared_manifest);

    eprintln!(
        "\n[MANIFEST] app/Avocet.toml\n{}",
        fs::read_to_string(&app_manifest).unwrap()
    );

    eprintln!(
        "\n[MANIFEST] shared/Avocet.toml\n{}",
        fs::read_to_string(&shared_manifest).unwrap()
    );

    dump_source("app/src/main.avo", main_source);
    dump_source("shared/src/lib.avo", &shared_source);

    // ------------------------------------------------------------
    // 3. Initialize LSP
    // ------------------------------------------------------------

    eprintln!("\n========== LSP INITIALIZATION ==========");

    let mut server = LspServer::new();

    server.load_workspace_dir(&dir).unwrap();

    eprintln!("[LSP] Workspace loaded");

    open(&mut server, &main);

    eprintln!("[LSP] Application source opened");

    let mut failures = Vec::<String>::new();

    // ------------------------------------------------------------
    // 4. Local variable resolution
    // ------------------------------------------------------------

    eprintln!("\n========== LOCAL BINDINGS ==========");

    check_definition(
        &mut server,
        &main,
        main_source,
        "Outer value in initializer",
        "let value = value + 1",
        "value",
        1,
        Some((&main, 2)),
        &mut failures,
    );

    check_definition(
        &mut server,
        &main,
        main_source,
        "Inner value after shadowing",
        "        print(value)",
        "value",
        0,
        Some((&main, 4)),
        &mut failures,
    );

    // Both print(value) lines have the same trimmed text.
    // Select the outer occurrence explicitly.
    {
        let line = 7;
        let character = 11;

        let target =
            definition(&mut server, &main, line, character);

        eprintln!("\n[CHECK] Outer value after block");
        eprintln!("  cursor : {line}:{character}");
        eprintln!("  actual : {target}");

        if target["uri"] == path_to_uri(&main)
            && target["range"]["start"]["line"] == 2
        {
            eprintln!("  result : PASS");
        } else {
            eprintln!("  result : FAIL");
            failures.push(format!(
                "Outer value after block: {target}"
            ));
        }
    }

    check_definition(
        &mut server,
        &main,
        main_source,
        "Local variable shadows package alias",
        "print(dep.hits)",
        "dep",
        0,
        Some((&main, 11)),
        &mut failures,
    );

    // ------------------------------------------------------------
    // 5. Unresolved and inaccessible symbols
    // ------------------------------------------------------------

    eprintln!("\n========== UNRESOLVED SYMBOLS ==========");

    check_definition(
        &mut server,
        &main,
        main_source,
        "Function outside application module",
        "missing()",
        "missing",
        0,
        None,
        &mut failures,
    );

    check_definition(
        &mut server,
        &main,
        main_source,
        "Private dependency function",
        "dep.hidden()",
        "hidden",
        0,
        None,
        &mut failures,
    );

    check_definition(
        &mut server,
        &main,
        main_source,
        "Nonexistent structure method",
        "dep.missing()",
        "missing",
        0,
        None,
        &mut failures,
    );

    // ------------------------------------------------------------
    // 6. External package symbols
    // ------------------------------------------------------------

    eprintln!("\n========== EXTERNAL SYMBOLS ==========");

    let external_cases = [
        (
            "External package type: Acc",
            "let item: dep.Acc = dep.make(4)",
            "Acc",
            0,
        ),
        (
            "External package function: make",
            "let dep = dep.make(2)",
            "make",
            4,
        ),
        (
            "External structure field: hits",
            "print(dep.hits)",
            "hits",
            1,
        ),
        (
            "External structure method: read",
            "print(dep.read())",
            "read",
            11,
        ),
    ];

    for (label, line_text, symbol, declaration) in external_cases {
        check_definition(
            &mut server,
            &main,
            main_source,
            label,
            line_text,
            symbol,
            0,
            Some((&shared, declaration)),
            &mut failures,
        );
    }

    // ------------------------------------------------------------
    // 7. Diagnostic probe:
    //    Open dependency source explicitly.
    //
    // Use a separate server to avoid affecting the original test.
    // These results are diagnostic only.
    // ------------------------------------------------------------

    eprintln!(
        "\n========== EXPLICIT DEPENDENCY OPEN PROBE =========="
    );

    {
        let mut probe_server = LspServer::new();

        probe_server.load_workspace_dir(&dir).unwrap();

        open(&mut probe_server, &shared);
        open(&mut probe_server, &main);

        let mut probe_failures = Vec::<String>::new();

        for (label, line_text, symbol, declaration) in external_cases {
            check_definition(
                &mut probe_server,
                &main,
                main_source,
                label,
                line_text,
                symbol,
                0,
                Some((&shared, declaration)),
                &mut probe_failures,
            );
        }

        eprintln!(
            "\n[PROBE SUMMARY] Explicit dependency open: \
             {} passed, {} failed",
            external_cases.len() - probe_failures.len(),
            probe_failures.len()
        );
    }

    // ------------------------------------------------------------
    // 8. Dependency source modification
    // ------------------------------------------------------------

    eprintln!("\n========== DEPENDENCY UPDATE ==========");

    let updated_shared_source = format!("\n{shared_source}");

    write(&shared, &updated_shared_source);

    open(&mut server, &shared);

    dump_source(
        "shared/src/lib.avo after modification",
        &updated_shared_source,
    );

    check_definition(
        &mut server,
        &main,
        main_source,
        "Updated dependency function location",
        "let dep = dep.make(2)",
        "make",
        0,
        Some((&shared, 5)),
        &mut failures,
    );

    // ------------------------------------------------------------
    // 9. Final report
    // ------------------------------------------------------------

    eprintln!("\n========== TEST SUMMARY ==========");

    if failures.is_empty() {
        eprintln!("All required definition checks passed.");

        fs::remove_dir_all(&dir).unwrap();
    } else {
        eprintln!("{} check(s) failed:", failures.len());

        for (index, failure) in failures.iter().enumerate() {
            eprintln!("  {}. {}", index + 1, failure);
        }

        eprintln!(
            "\n[DEBUG] Temporary workspace preserved at:\n  {}",
            dir.display()
        );

        panic!(
            "{} definition check(s) failed:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}



// #[test]
// fn definitions_follow_the_binding_at_the_cursor() {
//     let dir = scratch("definition_scope");
//     let main = dir.join("app/src/main.avo");
//     let shared = dir.join("shared/src/lib.avo");
//     write(
//         &dir.join("app/Avocet.toml"),
//         &manifest("app", &[("shared", "../shared")]),
//     );
//     write(&dir.join("shared/Avocet.toml"), &manifest("shared", &[]));
//     let shared_source = format!(
//         "{SHARED}\nfn hidden() {{}}\n\nimpl Acc {{\n    pub fn read(self) -> i64 {{\n        return self.hits\n    }}\n}}\n"
//     );
//     write(&shared, &shared_source);
//     write(
//         &dir.join("app/tests/other.avo"),
//         "pub fn missing() {}\npub fn hits() {}\n",
//     );
//     write(
//         &main,
//         concat!(
//             "use shared as dep\n",
//             "pub fn main() {\n",
//             "    let value = 1\n",
//             "    if true {\n",
//             "        let value = value + 1\n",
//             "        print(value)\n",
//             "    }\n",
//             "    print(value)\n",
//             "    missing()\n",
//             "    dep.hidden()\n",
//             "    let item: dep.Acc = dep.make(4)\n",
//             "    let dep = dep.make(2)\n",
//             "    print(dep.hits)\n",
//             "    dep.missing()\n",
//             "    print(dep.read())\n",
//             "}\n",
//         ),
//     );

//     let mut server = LspServer::new();
//     server.load_workspace_dir(&dir).unwrap();
//     open(&mut server, &main);
//     for (line, character, declaration) in [(4, 21, 2), (5, 15, 4), (7, 11, 2), (12, 11, 11)] {
//         let target = definition(&mut server, &main, line, character);
//         assert_eq!(target["uri"], path_to_uri(&main), "{target}");
//         assert_eq!(target["range"]["start"]["line"], declaration);
//     }
//     for (line, character) in [(8, 5), (9, 9), (13, 9)] {
//         let target = definition(&mut server, &main, line, character);
//         assert!(target.is_null(), "{target}");
//     }
//     for (line, character, declaration) in [(10, 19, 0), (11, 19, 4), (12, 15, 1), (14, 15, 11)] {
//         let target = definition(&mut server, &main, line, character);
//         assert_eq!(target["uri"], path_to_uri(&shared), "{target}");
//         assert_eq!(target["range"]["start"]["line"], declaration);
//     }

//     // Moving a declaration without changing the dependency's interface updates navigation.
//     write(&shared, &format!("\n{shared_source}"));
//     open(&mut server, &shared);
//     let target = definition(&mut server, &main, 11, 19);
//     assert_eq!(target["uri"], path_to_uri(&shared));
//     assert_eq!(target["range"]["start"]["line"], 5);
//     fs::remove_dir_all(dir).unwrap();
// }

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
