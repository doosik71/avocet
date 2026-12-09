//! LANG-5: `avocet_run_tests` resolves a file's sibling modules from disk and runs its tests
//! with cross-module calls, records and methods.

use avocet_mcp::McpServer;
use serde_json::json;

#[test]
fn run_tests_resolves_sibling_modules() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/ui/modules");
    let mut server = McpServer::new();
    let result = server
        .tool_run_tests(json!({ "target_files": [format!("{root}/main_ok.avo")] }))
        .unwrap();
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["summary"]["passed"], 1, "{result}");
    assert_eq!(result["summary"]["failed"], 0, "{result}");
}
