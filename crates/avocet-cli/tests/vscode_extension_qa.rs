//! Week 36 VS Code / Cursor IDE Extension Structural & Live LSP/MCP Wiring QA Tests.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-cli")
        .to_path_buf()
}

#[test]
fn vscode_cursor_extension_manifest_grammar_snippets_and_runtime_are_valid() {
    let ext_dir = workspace_root().join("tools/vscode-avocet");
    let pkg_path = ext_dir.join("package.json");
    let lang_cfg_path = ext_dir.join("language-configuration.json");
    let grammar_path = ext_dir.join("syntaxes/avocet.tmLanguage.json");
    let snippets_path = ext_dir.join("snippets/avocet.json");
    let main_js_path = ext_dir.join("src/extension.js");
    let readme_path = ext_dir.join("README.md");

    for p in [
        &pkg_path,
        &lang_cfg_path,
        &grammar_path,
        &snippets_path,
        &main_js_path,
        &readme_path,
    ] {
        assert!(p.is_file(), "missing extension file: {}", p.display());
    }

    // 1. Validate `package.json` manifest
    let pkg: Value = serde_json::from_str(&fs::read_to_string(&pkg_path).unwrap()).unwrap();
    // `avocet-lang` was published and removed, so the Marketplace no longer accepts that name.
    assert_eq!(pkg["name"], "avocet");
    assert_eq!(pkg["main"], "./src/extension.js");
    assert_eq!(pkg["contributes"]["languages"][0]["id"], "avocet");
    assert_eq!(pkg["contributes"]["languages"][0]["extensions"][0], ".avo");
    assert_eq!(
        pkg["contributes"]["grammars"][0]["scopeName"],
        "source.avocet"
    );
    assert_eq!(
        pkg["contributes"]["mcpServerDefinitionProviders"][0]["id"],
        "avocet.mcp"
    );

    let commands: Vec<&str> = pkg["contributes"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["command"].as_str().unwrap())
        .collect();
    for expected in [
        "avocet.runTest",
        "avocet.runFileTests",
        "avocet.checkWorkspace",
        "avocet.formatDocument",
        "avocet.configureMcp",
        "avocet.restartLsp",
    ] {
        assert!(
            commands.contains(&expected),
            "missing command '{expected}' in package.json"
        );
    }

    // 2. Validate `language-configuration.json`
    let lang_cfg: Value =
        serde_json::from_str(&fs::read_to_string(&lang_cfg_path).unwrap()).unwrap();
    assert_eq!(lang_cfg["comments"]["lineComment"], "//");
    assert_eq!(lang_cfg["comments"]["blockComment"][0], "/*");

    // 3. Validate `syntaxes/avocet.tmLanguage.json` TextMate grammar
    let grammar_raw = fs::read_to_string(&grammar_path).unwrap();
    let grammar: Value = serde_json::from_str(&grammar_raw).unwrap();
    assert_eq!(grammar["scopeName"], "source.avocet");
    for required_token in [
        "requires|ensures|invariant",
        "old|result",
        "and|or|not",
        "pub|mut|async|extern|ffi",
        "i8|i16|i32|i64|u8|u16|u32|u64|f32|f64|bool|str",
        "invalid.illegal.forbidden-syntax.avocet",
        "meta.interpolation.avocet",
    ] {
        assert!(
            grammar_raw.contains(required_token),
            "TextMate grammar missing pattern '{required_token}'"
        );
    }

    // 4. Validate snippets JSON
    let snippets: Value =
        serde_json::from_str(&fs::read_to_string(&snippets_path).unwrap()).unwrap();
    assert!(snippets.as_object().unwrap().len() >= 5);

    // 5. Validate `src/extension.js` wires LSP, MCP, CodeLens, QuickFix, and Cursor/VS Code configs
    let js = fs::read_to_string(&main_js_path).unwrap();
    for required_api in [
        "registerHoverProvider",
        "registerDefinitionProvider",
        "registerCompletionItemProvider",
        "registerCodeActionsProvider",
        "registerCodeLensProvider",
        "registerDocumentSymbolProvider",
        "registerWorkspaceSymbolProvider",
        "workspace/symbol",
        "registerDocumentFormattingEditProvider",
        "registerMcpServerDefinitionProvider",
        ".cursor",
        ".vscode",
        "avocet.runTest",
        "module.exports = { activate, deactivate }",
    ] {
        assert!(
            js.contains(required_api),
            "extension.js missing expected LSP/MCP wiring '{required_api}'"
        );
    }
}
