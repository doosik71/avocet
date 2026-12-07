use std::fs;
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

#[derive(Subcommand, Debug)]
enum Commands {
    /// Lex, parse, type-check (HIR), and verify MVS safety (MIR) for an Avocet source file.
    Check {
        /// Path to the `.avo` file to check.
        file: PathBuf,
        /// Diagnostic output format.
        #[arg(long, value_enum, default_value_t = ErrorFormat::Human)]
        error_format: ErrorFormat,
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
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Commands::Check { file, error_format } => run_check(&file, error_format),
        Commands::Test {
            file,
            filter,
            error_format,
        } => run_test(&file, filter.as_deref(), error_format),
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

fn run_check(path: &PathBuf, error_format: ErrorFormat) -> ExitCode {
    let source = match load_source(path) {
        Ok(s) => s,
        Err(code) => return code,
    };

    let parsed = avocet_parser::parse(&source);
    let mut diagnostics = parsed.diagnostics;

    if diagnostics.is_empty() {
        let hir = avocet_hir::lower_and_check(&source, &parsed.program);
        diagnostics.extend(hir.diagnostics);

        let mir = avocet_mir::lower_and_check(&source, &hir.program);
        diagnostics.extend(mir.diagnostics);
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
