use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicU64, Ordering};

use avocet_codegen_cranelift::BuildOptions;
use avocet_diag::{AiJsonReport, ReportStatus, SourceFile};
use clap::{Parser, Subcommand, ValueEnum};

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);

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
    /// Compile an Avocet (`.avo`) program into a standalone native binary
    /// (Debug: Cranelift AOT; `--release`: MLIR → `noalias` LLVM IR → `-O3` Release pipeline).
    Build {
        /// Path to the `.avo` entry source file.
        file: PathBuf,
        /// Output binary (or object) path. Defaults to `<stem>` (`.exe` on Windows) or `<stem>.o`/`.obj`.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Build in optimized Release mode (MLIR contract BCE + MVS `noalias` + LLVM `-O3` pipeline).
        #[arg(long)]
        release: bool,
        /// Emit only the relocatable native `.o`/`.obj` object file without linking.
        #[arg(long)]
        emit_obj: bool,
        /// Optional path to also dump the verified LLVM IR (`.ll`) generated in `--release` mode.
        #[arg(long)]
        emit_llvm_ir: Option<PathBuf>,
        /// Diagnostic output format.
        #[arg(long, value_enum, default_value_t = ErrorFormat::Human)]
        error_format: ErrorFormat,
    },
    /// Build a standalone native binary and execute it immediately.
    Run {
        /// Path to the `.avo` entry source file.
        file: PathBuf,
        /// Build and run using the Release optimization pipeline.
        #[arg(long)]
        release: bool,
        /// Diagnostic output format.
        #[arg(long, value_enum, default_value_t = ErrorFormat::Human)]
        error_format: ErrorFormat,
        /// Arguments forwarded to the compiled binary after `--`.
        #[arg(last = true)]
        args: Vec<String>,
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
    /// Lower an Avocet (`.avo`) source file into the `avocet` MLIR dialect textual IR
    /// (requires building `avocet-cli` with `--features mlir`).
    EmitMlir {
        /// Path to the `.avo` source file.
        file: PathBuf,
        /// Optional output `.mlir` file path (prints to stdout when omitted).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Emit RFC-0003 pretty custom assembly syntax instead of generic `mlir-opt` syntax.
        #[arg(long)]
        pretty: bool,
        /// Run `avocet.assume` bounds-check elimination and lower to `scf` + `memref` + `arith`.
        #[arg(long)]
        lower_scf: bool,
        /// Lower all the way to MLIR `llvm` dialect with MVS `noalias` attributes.
        #[arg(long)]
        emit_llvm_dialect: bool,
        /// Lower all the way to textual LLVM IR (`.ll`) with MVS `noalias` and `@llvm.assume`.
        #[arg(long)]
        emit_llvm: bool,
        /// Also verify emitted MLIR using external `mlir-opt --allow-unregistered-dialect` if installed.
        #[arg(long)]
        verify: bool,
        /// Diagnostic output format on compiler errors.
        #[arg(long, value_enum, default_value_t = ErrorFormat::Human)]
        error_format: ErrorFormat,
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
        Commands::Build {
            file,
            output,
            release,
            emit_obj,
            emit_llvm_ir,
            error_format,
        } => run_build(
            &file,
            output.as_deref(),
            release,
            emit_obj,
            emit_llvm_ir.as_deref(),
            error_format,
        ),
        Commands::Run {
            file,
            release,
            error_format,
            args,
        } => run_aot(&file, release, error_format, &args),
        Commands::Fmt {
            paths,
            check,
            stdout,
            error_format,
        } => run_fmt(&paths, check, stdout, error_format),
        Commands::Mcp { transport } => run_mcp(transport),
        Commands::EmitMlir {
            file,
            output,
            pretty,
            lower_scf,
            emit_llvm_dialect,
            emit_llvm,
            verify,
            error_format,
        } => run_emit_mlir(
            &file,
            output.as_deref(),
            pretty,
            lower_scf,
            emit_llvm_dialect,
            emit_llvm,
            verify,
            error_format,
        ),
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

fn default_build_output(file: &Path, emit_obj: bool) -> PathBuf {
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("avocet_out");
    let ext = if emit_obj {
        if cfg!(windows) { ".obj" } else { ".o" }
    } else if cfg!(windows) {
        ".exe"
    } else {
        ""
    };
    let file_name = format!("{stem}{ext}");
    file.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from(&file_name), |p| p.join(&file_name))
}

fn compile_to_mir_or_emit(
    path: &PathBuf,
    error_format: ErrorFormat,
) -> Result<avocet_mir::MirProgram, ExitCode> {
    let source = load_source(path)?;
    let parsed = avocet_parser::parse(&source);
    let mut diagnostics = parsed.diagnostics;
    if !diagnostics.is_empty() {
        return Err(emit_report(
            &AiJsonReport::from_diagnostics(diagnostics),
            error_format,
        ));
    }
    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    diagnostics.extend(hir.diagnostics);
    let mir = avocet_mir::lower_and_check(&source, &hir.program);
    diagnostics.extend(mir.diagnostics);
    if !diagnostics.is_empty() {
        return Err(emit_report(
            &AiJsonReport::from_diagnostics(diagnostics),
            error_format,
        ));
    }
    Ok(mir.program)
}

fn run_build(
    path: &PathBuf,
    output: Option<&Path>,
    release: bool,
    emit_obj: bool,
    emit_llvm_ir: Option<&Path>,
    error_format: ErrorFormat,
) -> ExitCode {
    let mir = match compile_to_mir_or_emit(path, error_format) {
        Ok(m) => m,
        Err(code) => return code,
    };

    let output_path = output
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_build_output(path, emit_obj));

    let mut release_note = String::new();
    if release {
        match run_mlir_release_checks(path, &mir, emit_llvm_ir) {
            Ok(summary) => release_note = summary,
            Err(err) => {
                eprintln!("error: MLIR Release optimization/LLVM lowering failed: {err}");
                return ExitCode::from(2);
            }
        }
    }

    let opts = BuildOptions {
        output_path,
        emit_object_only: emit_obj,
    };

    match avocet_codegen_cranelift::build_executable(&mir, &opts) {
        Ok(report) => {
            match error_format {
                ErrorFormat::AiJson => {
                    let ok = AiJsonReport::from_diagnostics(Vec::new());
                    let _ = emit_report(&ok, error_format);
                }
                ErrorFormat::Human => {
                    let profile = if release { "release" } else { "debug" };
                    println!(
                        "Built [{profile}] {} ({} bytes obj, compile {:.2} ms, link {:.2} ms, total {:.2} ms via {}){}",
                        report.output_path.display(),
                        report.object_bytes,
                        report.compile_ms,
                        report.link_ms,
                        report.total_ms,
                        report.linker_used,
                        release_note,
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: AOT build failed: {err}");
            ExitCode::from(2)
        }
    }
}

#[cfg(feature = "mlir")]
fn run_mlir_release_checks(
    path: &Path,
    mir: &avocet_mir::MirProgram,
    emit_llvm_ir: Option<&Path>,
) -> Result<String, String> {
    let mod_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("avocet_release")
        .to_string();
    let opts = avocet_codegen_mlir::MlirLowerOptions {
        module_name: mod_name,
        include_tests: false,
    };
    let rel = avocet_codegen_mlir::emit_llvm_release(mir, &opts)?;
    if let Some(ll_path) = emit_llvm_ir {
        fs::write(ll_path, &rel.llvm.llvm_ir)
            .map_err(|e| format!("failed to write LLVM IR '{}': {e}", ll_path.display()))?;
    }
    Ok(format!(
        " [MLIR->LLVM: noalias={}, bce={}/{}, assumes={}]",
        rel.llvm.noalias_stats.total_noalias_params,
        rel.contract_opt.eliminated_bounds_checks,
        rel.contract_opt.total_bounds_checks,
        rel.llvm.assume_intrinsics,
    ))
}

#[cfg(not(feature = "mlir"))]
fn run_mlir_release_checks(
    _path: &Path,
    _mir: &avocet_mir::MirProgram,
    _emit_llvm_ir: Option<&Path>,
) -> Result<String, String> {
    Err(
        "Release MLIR->LLVM pipeline requires building `avocet-cli` with `--features mlir`"
            .to_string(),
    )
}

fn run_aot(path: &PathBuf, release: bool, error_format: ErrorFormat, args: &[String]) -> ExitCode {
    let mir = match compile_to_mir_or_emit(path, error_format) {
        Ok(m) => m,
        Err(code) => return code,
    };

    if release {
        if let Err(err) = run_mlir_release_checks(path, &mir, None) {
            eprintln!("error: MLIR Release optimization/LLVM lowering failed: {err}");
            return ExitCode::from(2);
        }
    }

    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let tmp_exe = std::env::temp_dir().join(format!("avocet_run_{pid}_{seq}{ext}"));

    let opts = BuildOptions {
        output_path: tmp_exe.clone(),
        emit_object_only: false,
    };

    if let Err(err) = avocet_codegen_cranelift::build_executable(&mir, &opts) {
        eprintln!("error: AOT build failed: {err}");
        return ExitCode::from(2);
    }

    let status = Command::new(&tmp_exe).args(args).status();
    let _ = fs::remove_file(&tmp_exe);

    match status {
        Ok(st) => {
            if st.success() {
                ExitCode::SUCCESS
            } else {
                let code = st.code().unwrap_or(1).clamp(1, 255) as u8;
                ExitCode::from(code)
            }
        }
        Err(err) => {
            eprintln!("error: failed to execute built binary: {err}");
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

#[cfg(feature = "mlir")]
#[allow(clippy::too_many_arguments)]
fn run_emit_mlir(
    path: &PathBuf,
    output: Option<&Path>,
    pretty: bool,
    lower_scf: bool,
    emit_llvm_dialect: bool,
    emit_llvm: bool,
    verify_opt: bool,
    error_format: ErrorFormat,
) -> ExitCode {
    let source = match load_source(path) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let parsed = avocet_parser::parse(&source);
    let mut diagnostics = parsed.diagnostics;
    if !diagnostics.is_empty() {
        let report = AiJsonReport::from_diagnostics(diagnostics);
        return emit_report(&report, error_format);
    }
    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    diagnostics.extend(hir.diagnostics);
    let mir = avocet_mir::lower_and_check(&source, &hir.program);
    diagnostics.extend(mir.diagnostics);
    if !diagnostics.is_empty() {
        let report = AiJsonReport::from_diagnostics(diagnostics);
        return emit_report(&report, error_format);
    }

    let mod_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("avocet_module")
        .to_string();
    let opts = avocet_codegen_mlir::MlirLowerOptions {
        module_name: mod_name,
        include_tests: false,
    };
    let mode = if pretty {
        avocet_codegen_mlir::MlirPrintMode::Pretty
    } else {
        avocet_codegen_mlir::MlirPrintMode::Generic
    };

    let text = if emit_llvm || emit_llvm_dialect {
        match avocet_codegen_mlir::emit_llvm_release(&mir.program, &opts) {
            Ok(rel) => {
                if verify_opt
                    && emit_llvm
                    && let Err(err) =
                        avocet_codegen_mlir::compile_llvm_ir_to_object(&rel.llvm.llvm_ir)
                {
                    eprintln!("error: LLVM -O3 object compilation failed: {err}");
                    return ExitCode::from(1);
                }
                if emit_llvm {
                    rel.llvm.llvm_ir
                } else {
                    rel.llvm.llvm_dialect_mlir
                }
            }
            Err(err) => {
                eprintln!("error: MLIR->LLVM lowering failed: {err}");
                return ExitCode::from(1);
            }
        }
    } else if lower_scf {
        match avocet_codegen_mlir::emit_scf_memref_mlir(&mir.program, &opts, mode) {
            Ok((m, t, _, _)) => {
                if verify_opt && let Err(err) = avocet_codegen_mlir::verify_mlir_module_full(&m) {
                    eprintln!("error: mlir-opt verification failed: {err}");
                    return ExitCode::from(1);
                }
                t
            }
            Err(err) => {
                eprintln!("error: MLIR scf/memref lowering/verification failed: {err}");
                return ExitCode::from(1);
            }
        }
    } else {
        match avocet_codegen_mlir::emit_avocet_mlir(&mir.program, &opts, mode) {
            Ok((m, t)) => {
                if verify_opt && let Err(err) = avocet_codegen_mlir::verify_mlir_module_full(&m) {
                    eprintln!("error: mlir-opt verification failed: {err}");
                    return ExitCode::from(1);
                }
                t
            }
            Err(err) => {
                eprintln!("error: MLIR lowering/verification failed: {err}");
                return ExitCode::from(1);
            }
        }
    };

    if let Some(out_path) = output {
        if let Err(err) = fs::write(out_path, &text) {
            eprintln!("error: failed to write '{}': {err}", out_path.display());
            return ExitCode::from(2);
        }
    } else {
        print!("{text}");
    }
    ExitCode::SUCCESS
}

#[cfg(not(feature = "mlir"))]
#[allow(clippy::too_many_arguments)]
fn run_emit_mlir(
    _path: &PathBuf,
    _output: Option<&Path>,
    _pretty: bool,
    _lower_scf: bool,
    _emit_llvm_dialect: bool,
    _emit_llvm: bool,
    _verify_opt: bool,
    _error_format: ErrorFormat,
) -> ExitCode {
    eprintln!(
        "error: MLIR backend is disabled in this build; rebuild with `cargo build -p avocet-cli --features mlir`."
    );
    ExitCode::from(2)
}
