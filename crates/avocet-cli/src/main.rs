use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use avocet_diag::{AiJsonReport, ReportStatus, SourceFile};
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser, Debug)]
#[command(
    name = "avocet",
    version,
    about = "Avocet (.avo) compiler and AI-Native toolchain"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum ErrorFormat {
    Human,
    #[value(name = "ai-json")]
    AiJson,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum McpTransport {
    Stdio,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Lex, parse, type-check (HIR), and verify MVS safety (MIR) for an Avocet source file.
    Check {
        /// Path to the `.avo` file to check.
        file: PathBuf,
        /// Diagnostic output format.
        #[arg(long, value_enum, default_value_t = ErrorFormat::Human)]
        error_format: ErrorFormat,
        /// Dump the lowered CFG MIR graph after successful verification.
        #[arg(long)]
        dump_mir: bool,
    },
    /// Compile via Cranelift JIT and execute inline `test` blocks with runtime contract checks.
    Test {
        /// Path to the `.avo` file containing inline tests.
        file: PathBuf,
        /// Optional substring filter for test names.
        #[arg(long)]
        filter: Option<String>,
        /// Diagnostic output format.
        #[arg(long, value_enum, default_value_t = ErrorFormat::Human)]
        error_format: ErrorFormat,
    },
    /// Format Avocet (`.avo`) source files into canonical ("One Obvious Way") style.
    Fmt {
        /// Paths to `.avo` files or directories to format.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Check whether files are already canonically formatted without modifying them.
        #[arg(long)]
        check: bool,
        /// Print formatted source to stdout instead of writing files in-place.
        #[arg(long)]
        stdout: bool,
        /// Diagnostic output format on syntax errors.
        #[arg(long, value_enum, default_value_t = ErrorFormat::Human)]
        error_format: ErrorFormat,
    },
    /// Start the built-in Model Context Protocol (MCP) server for AI coding agents.
    Mcp {
        /// Transport layer (stdio for Cursor / Claude Code / local agents).
        #[arg(long, value_enum, default_value_t = McpTransport::Stdio)]
        transport: McpTransport,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Commands::Check {
            file,
            error_format,
            dump_mir,
        } => run_check(&file, error_format, dump_mir),
        Commands::Test {
            file,
            filter,
            error_format,
        } => run_test(&file, filter.as_deref(), error_format),
        Commands::Fmt {
            paths,
            check,
            stdout,
            error_format,
        } => run_fmt(&paths, check, stdout, error_format),
        Commands::Mcp { transport } => run_mcp(transport),
    }
}

fn run_mcp(transport: McpTransport) -> ExitCode {
    match transport {
        McpTransport::Stdio => {
            let stdin = io::stdin();
            let stdout = io::stdout();
            let mut server = avocet_mcp::McpServer::new();
            if let Err(err) = server.serve_stdio(stdin.lock(), stdout.lock()) {
                eprintln!("error: MCP stdio server exited with error: {err}");
                return ExitCode::from(2);
            }
            ExitCode::SUCCESS
        }
    }
}

fn load_source(path: &PathBuf) -> Result<SourceFile, ExitCode> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: failed to read '{}': {err}", path.display());
            return Err(ExitCode::from(2));
        }
    };
    let display_name = path.to_string_lossy().replace('\\', "/");
    Ok(SourceFile::new(display_name, content))
}

fn emit_report(report: &AiJsonReport, error_format: ErrorFormat) -> ExitCode {
    match error_format {
        ErrorFormat::AiJson => match report.to_json_pretty() {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("error: failed to serialize AI-JSON report: {err}");
                return ExitCode::from(2);
            }
        },
        ErrorFormat::Human => {
            println!("{}", report.format_human());
        }
    }

    if report.status == ReportStatus::Error {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn run_check(path: &PathBuf, error_format: ErrorFormat, dump_mir: bool) -> ExitCode {
    let source = match load_source(path) {
        Ok(s) => s,
        Err(code) => return code,
    };

    let parsed = avocet_parser::parse(&source);
    let mut diagnostics = parsed.diagnostics;
    let mut mir_dump = None;

    if diagnostics.is_empty() {
        let hir = avocet_hir::lower_and_check(&source, &parsed.program);
        diagnostics.extend(hir.diagnostics);

        let mir = avocet_mir::lower_and_check(&source, &hir.program);
        diagnostics.extend(mir.diagnostics);
        if dump_mir && diagnostics.is_empty() {
            mir_dump = Some(mir.program.dump_cfg());
        }
    }

    if let Some(dump) = mir_dump {
        println!("{dump}");
        return ExitCode::SUCCESS;
    }

    let report = AiJsonReport::from_diagnostics(diagnostics);
    emit_report(&report, error_format)
}

fn run_test(path: &PathBuf, filter: Option<&str>, error_format: ErrorFormat) -> ExitCode {
    let source = match load_source(path) {
        Ok(s) => s,
        Err(code) => return code,
    };

    let parsed = avocet_parser::parse(&source);
    let mut diagnostics = parsed.diagnostics;

    if !diagnostics.is_empty() {
        return emit_report(&AiJsonReport::from_diagnostics(diagnostics), error_format);
    }

    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    diagnostics.extend(hir.diagnostics);
    let mir = avocet_mir::lower_and_check(&source, &hir.program);
    diagnostics.extend(mir.diagnostics);

    if !diagnostics.is_empty() {
        return emit_report(&AiJsonReport::from_diagnostics(diagnostics), error_format);
    }

    match avocet_codegen_cranelift::run_tests(&source, &mir.program, filter) {
        Ok(test_report) => match error_format {
            ErrorFormat::AiJson => emit_report(&test_report.to_ai_json_report(), error_format),
            ErrorFormat::Human => {
                println!("{}", test_report.format_human());
                if test_report.all_passed() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                }
            }
        },
        Err(err) => {
            eprintln!("error: Cranelift JIT failed: {err}");
            ExitCode::from(2)
        }
    }
}

fn collect_avo_targets(paths: &[PathBuf]) -> Result<Vec<PathBuf>, ExitCode> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            collect_avo_dir_recursive(path, &mut files)?;
        } else {
            files.push(path.clone());
        }
    }
    files.sort();
    Ok(files)
}

fn collect_avo_dir_recursive(dir: &PathBuf, out: &mut Vec<PathBuf>) -> Result<(), ExitCode> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("error: failed to read directory '{}': {err}", dir.display());
            return Err(ExitCode::from(2));
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                eprintln!("error: directory entry error in '{}': {err}", dir.display());
                return Err(ExitCode::from(2));
            }
        };
        let path = entry.path();
        if path.is_dir() {
            collect_avo_dir_recursive(&path, out)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("avo") {
            out.push(path);
        }
    }
    Ok(())
}

fn run_fmt(paths: &[PathBuf], check: bool, stdout: bool, error_format: ErrorFormat) -> ExitCode {
    let files = match collect_avo_targets(paths) {
        Ok(f) => f,
        Err(code) => return code,
    };

    let mut had_error = false;
    let mut needs_formatting = false;

    for path in &files {
        let source = match load_source(path) {
            Ok(s) => s,
            Err(code) => return code,
        };
        match avocet_parser::format_source(&source) {
            Ok(formatted) => {
                let original_normalized = source.content().replace("\r\n", "\n");
                if stdout {
                    print!("{formatted}");
                } else if check {
                    if original_normalized != formatted {
                        println!("would reformat {}", path.display());
                        needs_formatting = true;
                    }
                } else if original_normalized != formatted {
                    if let Err(err) = fs::write(path, formatted) {
                        eprintln!("error: failed to write '{}': {err}", path.display());
                        return ExitCode::from(2);
                    }
                }
            }
            Err(diags) => {
                let report = AiJsonReport::from_diagnostics(diags);
                let _ = emit_report(&report, error_format);
                had_error = true;
            }
        }
    }

    if had_error || needs_formatting {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
