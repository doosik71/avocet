use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn avocet() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_avocet"));
    command.current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    command.env("AVOCET_STRICT_ALLOC_AUDIT", "1");
    command
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("avocet_json_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn json_jit_round_trips_with_strict_ownership_checks() {
    let out = avocet()
        .args(["test", "tests/ui/pass/std_json.avo"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("5 passed; 0 failed"), "{}", text(&out));
}

#[test]
fn native_decode_checks_imported_nested_record_invariants() {
    let temp = scratch("invariant");
    std::fs::write(
        temp.join("reading.avo"),
        "pub struct Reading { pub level: i64\n    invariant level > 0\n}\n",
    )
    .unwrap();
    let source = temp.join("main.avo");
    std::fs::write(
        &source,
        r#"
use std.json
use reading
struct Envelope { reading: reading.Reading }
pub fn main() {
    let decoded = json.decode<Envelope>("{{\"reading\":{{\"level\":0}}}}")
    match decoded {
        Ok(_) => print("invalid value escaped")
        Err(error) => print(error.msg)
    }
}
"#,
    )
    .unwrap();
    for profile in [None, Some("--release")] {
        let out = avocet()
            .arg("run")
            .args(profile)
            .arg(&source)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{profile:?}: {}", text(&out));
        assert!(text(&out).contains("E3014"), "{profile:?}: {}", text(&out));
    }
    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn decode_rejects_types_without_deserialize() {
    let temp = scratch("unsupported");
    let source = temp.join("main.avo");
    std::fs::write(
        &source,
        "use std.json\nenum Choice { One, Two }\npub fn main() { let _ = json.decode<Choice>(\"123\") }\n",
    )
    .unwrap();
    let out = avocet().arg("check").arg(source).output().unwrap();
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("does not implement 'std.json.Deserialize'"),
        "{}",
        text(&out)
    );
    std::fs::remove_dir_all(temp).unwrap();
}
