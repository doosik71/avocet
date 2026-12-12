use std::fs;
use std::path::{Path, PathBuf};

use avocet_diag::SourceFile;
use avocet_parser::{format_program, format_source, parse};

fn comments(source: &SourceFile) -> Vec<&str> {
    avocet_lexer::lex(source)
        .comments
        .into_iter()
        .map(|span| &source.content()[span.start..span.end])
        .collect()
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-parser")
        .to_path_buf()
}

fn collect_avo_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension().and_then(|s| s.to_str()) == Some("avo") {
                Some(path)
            } else {
                None
            }
        })
        .collect();
    files.sort();
    files
}

#[test]
fn fmt_is_strictly_idempotent_across_all_passing_and_module_ui_files() {
    let ui_root = workspace_root().join("tests").join("ui");
    let mut files = collect_avo_files(&ui_root.join("pass"));
    files.extend(collect_avo_files(&ui_root.join("modules")));
    assert!(files.len() >= 35, "expected at least 35 valid .avo files");

    for path in &files {
        let content = fs::read_to_string(path).unwrap();
        let rel = path
            .strip_prefix(workspace_root())
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");

        let src1 = SourceFile::new(&rel, content);
        let fmt1 = format_source(&src1).unwrap_or_else(|diags| {
            panic!("format_source failed on valid file {rel}: {diags:?}");
        });

        // Re-parsing formatted output must produce zero diagnostics
        let src2 = SourceFile::new(&rel, fmt1.clone());
        assert_eq!(comments(&src1), comments(&src2), "comment changed in {rel}");
        let reparsed = parse(&src2);
        assert!(
            reparsed.diagnostics.is_empty(),
            "formatted output of {rel} failed to re-parse:\n{fmt1}\nDiagnostics: {:?}",
            reparsed.diagnostics
        );

        // Strict idempotence: fmt(fmt(src)) == fmt(src)
        let fmt2 = format_source(&src2).unwrap_or_else(|diags| {
            panic!("second format_source pass failed on {rel}: {diags:?}");
        });
        assert_eq!(
            fmt1, fmt2,
            "formatter is NOT idempotent on {rel}!\n--- Pass 1 ---\n{fmt1}\n--- Pass 2 ---\n{fmt2}"
        );
    }
}

#[test]
fn fmt_preserves_comments_in_collapsed_expressions_and_at_end_of_file() {
    let src = SourceFile::new(
        "comments.avo",
        r#"
// function docs
fn f() -> i64 {
    let xs = [
        1, // first element
        2, // second element
        3, /* block */ /* consecutive */
    ]
    let text = "{xs[0] /* inside interpolation */ + 1}"
    // before return
    return xs[0]
}
// end of file
"#,
    );
    let formatted = format_source(&src).unwrap();
    let result = SourceFile::new("comments.avo", &formatted);
    assert_eq!(comments(&src), comments(&result));
    assert!(formatted.contains("/* inside interpolation */"));
    assert_eq!(format_source(&result).unwrap(), formatted);
    assert_eq!(
        format_program(&parse(&src).program),
        format_program(&parse(&result).program),
    );
}

#[test]
fn shebang_preserves_its_first_line_without_changing_source_positions() {
    for ending in ["\n", "\r\n"] {
        let directive = "#!/bin/avocet # 한글\t ";
        let text = format!("{directive}{ending}pub   fn main() {{ print(\"#! literal\") }}\n");
        let source = SourceFile::new("script.avo", text);
        let lexed = avocet_lexer::lex(&source);
        assert!(lexed.diagnostics.is_empty());
        assert_eq!(lexed.tokens[0].span.start, directive.len() + ending.len());
        assert!(lexed.tokens[0].leading_newline);

        let formatted = format_source(&source).unwrap();
        assert_eq!(formatted.lines().next(), Some(directive));
        assert_eq!(
            format_source(&SourceFile::new("script.avo", &formatted)).unwrap(),
            formatted
        );
    }
    let only_line = SourceFile::new("script.avo", "#!opaque \t\r");
    assert_eq!(format_source(&only_line).unwrap(), only_line.content());
    for prefix in [" ", "\n", "\u{feff}"] {
        let source = SourceFile::new("script.avo", format!("{prefix}#!invalid\n"));
        assert!(format_source(&source).is_err());
    }
}

#[test]
fn fmt_preserves_operator_precedence_and_string_interpolation() {
    let messy = r#"
use   std.io
use std.fs   as   f

pub   fn   calc( a:i64 ,  b :  mut  i64 ) -> i64
requires a > 0
ensures result == (a+b)*2
{
  let x = (a + b) * (a - (b - 1))
  let y = not (a == 0 and b == 0)
  let msg = "val={{ok}} {x:.2} {y}"
  let m: {str: i64} = {"a":1,"b":2}
  let empty: {str: i64} = {:}
  b += x
  return (a + b) * 2
}
"#;

    let src1 = SourceFile::new("messy.avo", messy);
    let fmt1 = format_source(&src1).expect("messy input should parse and format");
    let src2 = SourceFile::new("messy.avo", fmt1.clone());
    let fmt2 = format_source(&src2).expect("formatted output should re-parse and format");

    assert_eq!(fmt1, fmt2, "fmt(fmt(src)) != fmt(src)");
    assert!(
        fmt1.contains("(a + b) * (a - (b - 1))"),
        "precedence lost:\n{fmt1}"
    );
    assert!(
        fmt1.contains("not (a == 0 and b == 0)"),
        "unary precedence lost:\n{fmt1}"
    );
    assert!(
        fmt1.contains("\"val={{ok}} {x:.2} {y}\""),
        "interp/escape lost:\n{fmt1}"
    );
    assert!(fmt1.contains("{:}"), "empty map lost:\n{fmt1}");
}

#[test]
fn fmt_refuses_to_mangle_broken_syntax_files() {
    let fail_dir = workspace_root()
        .join("tests")
        .join("ui")
        .join("fail_syntax");
    let files = collect_avo_files(&fail_dir);
    assert!(files.len() >= 30);

    for path in &files {
        let content = fs::read_to_string(path).unwrap();
        let src = SourceFile::new("broken.avo", content);
        let res = format_source(&src);
        assert!(
            res.is_err(),
            "format_source should return Err on broken syntax file {}",
            path.display()
        );
    }
}
