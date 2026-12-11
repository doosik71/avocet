use std::fs;
use std::process::Command;

#[test]
fn scoped_cancellation_runs_defer_lifo_across_jit_and_aot() {
    let cli = env!("CARGO_BIN_EXE_avocet");
    let dir = std::env::temp_dir().join(format!("avocet_r4_cancel_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let ready = dir.join("ready").to_string_lossy().replace('\\', "/");
    let log = dir.join("log").to_string_lossy().replace('\\', "/");
    let program = r#"
use std.fs

async fn cancel_worker(ready: str, log: str) -> Result<str, str> {
    let _removed = fs.remove_file(ready)
    await fs.write_text_async(log, "")?
    await task.scope(|scope| async {
        let child = scope.spawn(|| async {
            defer fs.append_text(log, "outer")
            defer fs.append_text(log, "inner,")
            let _ready = fs.write_text(ready, "ready")
            task.sleep_ms(10000)
            let _wrong = fs.append_text(log, "ran")
        })
        let mut ticks = 0
        while not fs.exists(ready) and ticks < 2000 {
            task.sleep_ms(1)
            ticks += 1
        }
        assert fs.exists(ready)
        scope.cancel()
    })
    return await fs.read_text_async(log)
}

pub fn main() {
    print(cancel_worker("@READY@", "@LOG@") ?? "error")
}

test "cancellation only resumes the registered LIFO cleanups" {
    assert (cancel_worker("@READY@", "@LOG@") ?? "error") == "inner,outer"
}
"#;
    let source = dir.join("main.avo");
    fs::write(
        &source,
        program.replace("@READY@", &ready).replace("@LOG@", &log),
    )
    .unwrap();
    let jit = Command::new(cli)
        .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
        .arg("test")
        .arg(&source)
        .output()
        .unwrap();
    assert!(jit.status.success(), "{jit:?}");
    let output = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    for profile in [&[][..], &["--release"][..]] {
        let built = Command::new(cli)
            .arg("build")
            .args(profile)
            .arg(&source)
            .arg("-o")
            .arg(&output)
            .output()
            .unwrap();
        assert!(built.status.success(), "{built:?}");
        let run = Command::new(&output).output().unwrap();
        assert!(run.status.success(), "{run:?}");
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "inner,outer");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn worker_results_and_traps_cross_the_join_boundary() {
    let dir = std::env::temp_dir().join(format!("avocet_r4_result_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("main.avo");
    fs::write(
        &source,
        r#"
async fn result_from_worker(pass: bool) -> Result<str, str> {
    return await task.scope(|s| async {
        let task = s.spawn(|| async {
            if pass {
                return Ok("payload {pass}")
            }
            return Err("worker {pass}")
        })
        return await task
    })
}

async fn trap_from_worker() -> i64 {
    return await task.scope(|s| async {
        let task = s.spawn(|| async {
            assert false
            return 0
        })
        return await task
    })
}

test "result" {
    assert result_from_worker(true) == Ok("payload true")
    assert result_from_worker(false) == Err("worker false")
}

test "worker trap" {
    let value = trap_from_worker()
    assert value == 0
}
"#,
    )
    .unwrap();
    let run = |filter| {
        Command::new(env!("CARGO_BIN_EXE_avocet"))
            .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
            .args(["test", "--filter", filter, "--error-format", "ai-json"])
            .arg(&source)
            .output()
            .unwrap()
    };
    let result = run("result");
    assert!(result.status.success(), "{result:?}");
    let trap = run("worker trap");
    assert_eq!(trap.status.code(), Some(1), "{trap:?}");
    let report: serde_json::Value = serde_json::from_slice(&trap.stdout).unwrap();
    assert_eq!(report["diagnostics"][0]["code"], "E3099", "{report}");
    assert_eq!(report["diagnostics"][0]["spans"][0]["line"], 17, "{report}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn nested_timeouts_and_tuple_results_execute_with_strict_audit() {
    let dir = std::env::temp_dir().join(format!("avocet_r4_timeout_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("main.avo");
    let fixture = include_str!("../../../tests/ui/pass/async_task_scope_fetch_pair.avo");
    fs::write(
        &source,
        format!(
            "{fixture}{}",
            r#"
async fn nested_timeout() -> Result<i64, str> {
    return await task.scope(|s| async {
        let handle = s.spawn(|| async {
            return await task.timeout(20, || async {
                task.sleep_ms(1000)
                return Ok(42)
            })
        })
        return await handle
    })
}

test "scoped tuple ownership and timeout" {
    let pair = fetch_pair(Pool {}, "first", "second") ?? ("error", "error")
    let (left, right) = pair
    assert left == "ok:first"
    assert right == "ok:second"
    let fetched = match fetch_with_timeout("fast") {
        Ok(value) => value == "ok:fast"
        Err(_) => false
    }
    assert fetched
    assert nested_timeout() == Err("task timed out")
}
"#
        ),
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_avocet"))
        .env("AVOCET_STRICT_ALLOC_AUDIT", "1")
        .args(["test", "--error-format", "ai-json"])
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    fs::remove_dir_all(dir).unwrap();
}
