use std::fs;
use std::path::{Path, PathBuf};

use avocet_diag::{ReportStatus, SourceFile, validate_v1_schema};
use avocet_mir::AsyncState;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-mir")
        .to_path_buf()
}

#[test]
fn lowers_fetch_pair_and_timeout_into_cancel_safe_async_state_machines() {
    let path = workspace_root()
        .join("tests")
        .join("ui")
        .join("pass")
        .join("async_task_scope_fetch_pair.avo");
    let content = fs::read_to_string(&path).unwrap();
    let source = SourceFile::new("tests/ui/pass/async_task_scope_fetch_pair.avo", content);

    let parsed = avocet_parser::parse(&source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    assert!(hir.diagnostics.is_empty(), "{:?}", hir.diagnostics);
    let mir = avocet_mir::lower_and_check(&source, &hir.program);
    assert!(
        mir.diagnostics.is_empty(),
        "expected zero MIR diagnostics:\n{}",
        mir.to_ai_json_report().to_json_pretty().unwrap()
    );
    assert_eq!(mir.program.verify_cfgs(), Ok(()));

    // Verify `fetch_pair` coroutine state machine
    let fetch_pair = mir
        .program
        .functions
        .iter()
        .find(|f| f.sig.name == "fetch_pair")
        .expect("fetch_pair lowered");
    let sm = fetch_pair
        .async_sm
        .as_ref()
        .expect("async fn must produce AsyncStateMachine");

    assert!(sm.cancel_safe);
    assert_eq!(sm.total_defers, 1, "expected `defer conn.release()`");
    assert_eq!(sm.task_scopes.len(), 1, "expected 1 task.scope site");
    assert_eq!(
        sm.task_scopes[0].spawn_count, 2,
        "expected 2 spawns (t1, t2) inside fetch_pair task.scope"
    );
    assert_eq!(
        sm.suspend_points.len(),
        4,
        "expected 4 await points: pool.acquire, task.scope, t1, t2"
    );
    // `conn` is captured by `defer conn.release()`, so it must remain in the coroutine frame!
    assert!(
        sm.frame_fields.iter().any(|f| f.name == "conn"),
        "expected 'conn' captured in coroutine frame: {:?}",
        sm.frame_fields
    );
    assert!(
        sm.states.iter().any(|s| matches!(
            s,
            AsyncState::Cancelled {
                lifo_defer_count: 1
            }
        )),
        "expected Cancelled state with lifo_defer_count == 1: {:?}",
        sm.states
    );
    let dump = sm.dump();
    assert!(dump.contains("async_sm fetch_pair"));
    assert!(dump.contains("Cancelled(unwind_lifo_defers=1)"));

    // Verify `fetch_with_timeout` coroutine state machine
    let timeout_fn = mir
        .program
        .functions
        .iter()
        .find(|f| f.sig.name == "fetch_with_timeout")
        .expect("fetch_with_timeout lowered");
    let tsm = timeout_fn
        .async_sm
        .as_ref()
        .expect("fetch_with_timeout must produce AsyncStateMachine");
    assert_eq!(tsm.task_scopes.len(), 1);
    assert!(tsm.task_scopes[0].has_timeout);
    assert_eq!(tsm.suspend_points.len(), 1);
}

#[test]
fn compile_time_blocks_orphan_task_escapes_with_e2044() {
    let path = workspace_root()
        .join("tests")
        .join("ui")
        .join("fail_mir")
        .join("err_orphan_task_escape.avo");
    let content = fs::read_to_string(&path).unwrap();
    let source = SourceFile::new("tests/ui/fail_mir/err_orphan_task_escape.avo", content);

    let parsed = avocet_parser::parse(&source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    assert!(hir.diagnostics.is_empty(), "{:?}", hir.diagnostics);
    let mir = avocet_mir::lower_and_check(&source, &hir.program);

    let report = mir.to_ai_json_report();
    assert_eq!(report.status, ReportStatus::Error);
    let json = report.to_json_value().unwrap();
    assert_eq!(validate_v1_schema(&json), Ok(()));

    let e2044_count = report
        .diagnostics
        .iter()
        .filter(|d| d.code == "E2044")
        .count();
    assert!(
        e2044_count >= 4,
        "expected >= 4 E2044 orphan-task diagnostics (struct field, fn return, scope return, outer var assign), got {e2044_count}:\n{}",
        report.to_json_pretty().unwrap()
    );
}
