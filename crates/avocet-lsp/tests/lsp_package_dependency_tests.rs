//! `use` of a dependency package declared in `Avocet.toml` and of a sibling module file,
//! resolved by the language server the way `avocet build` resolves them.

use std::fs;
use std::path::{Path, PathBuf};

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

    let mut server = LspServer::new();
    let before = open(&mut server, &main);
    assert!(
        before.iter().any(|d| d["code"] == "E4002"),
        "undeclared dependency: {before:?}"
    );

    // Rewritten with a later modification time than the one recorded.
    std::thread::sleep(std::time::Duration::from_millis(20));
    write(&app_manifest, &manifest("app", &[("shared", "../shared")]));
    let after = open(&mut server, &main);
    assert!(after.is_empty(), "{after:?}");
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
    fs::remove_dir_all(dir).unwrap();
}
