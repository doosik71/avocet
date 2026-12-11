mod docgen;
mod siblings;
mod test_isolation;
mod workspace_modules;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicU64, Ordering};

use avocet_codegen_cranelift::BuildOptions;
use avocet_diag::{AiJsonReport, ReportStatus, SourceFile};
use avocet_pkg as pkg;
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
    /// C include directory for `use c "header.h"` (repeatable; also `AVOCET_C_INCLUDE_PATH`).
    #[arg(short = 'I', long = "include-dir", global = true, value_name = "DIR")]
    include_dirs: Vec<PathBuf>,
    /// Native library to link for `use c` imports, replacing the header-derived defaults
    /// (`sqlite3.h` → `sqlite3`); repeatable.
    #[arg(short = 'l', long = "link", global = true, value_name = "LIB")]
    link: Vec<String>,
    /// Native library search directory for `use c` imports (repeatable).
    #[arg(short = 'L', long = "lib-dir", global = true, value_name = "DIR")]
    lib_dirs: Vec<PathBuf>,
}

/// RFC-0004 C FFI settings shared by `check` / `test` / `build` / `run` (Week 42).
#[derive(Debug, Default)]
struct FfiCliConfig {
    include_dirs: Vec<PathBuf>,
    link: avocet_codegen_cranelift::FfiLinkOptions,
}

static FFI_CONFIG: std::sync::OnceLock<FfiCliConfig> = std::sync::OnceLock::new();

fn ffi_config() -> &'static FfiCliConfig {
    FFI_CONFIG.get_or_init(FfiCliConfig::default)
}

/// HIR lowering with the `-I` C include directories applied.
fn lower_hir(source: &SourceFile, program: &avocet_parser::Program) -> avocet_hir::HirResult {
    avocet_hir::lower_and_check_with_c_includes(source, program, &ffi_config().include_dirs)
}

fn ffi_link_options() -> avocet_codegen_cranelift::FfiLinkOptions {
    ffi_config().link.clone()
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
    Http,
}

#[derive(Subcommand, Debug)]
enum PkgCommands {
    /// Publish an immutable package version to a local directory registry.
    Publish {
        /// Optional path to `Avocet.toml` (auto-discovered if omitted).
        #[arg(long)]
        manifest_path: Option<PathBuf>,
        /// Local registry directory to receive the package snapshot and index record.
        #[arg(long, value_name = "DIR")]
        registry: PathBuf,
    },
    /// Initialize a new Avocet package (`Avocet.toml` + `src/main.avo` or `src/lib.avo`).
    Init {
        /// Target directory to initialize (defaults to current directory).
        dir: Option<PathBuf>,
        /// Explicit package name (defaults to directory name).
        #[arg(long)]
        name: Option<String>,
        /// Initialize a library package (`src/lib.avo`) instead of a binary (`src/main.avo`).
        #[arg(long)]
        lib: bool,
    },
    /// Add or update a local, Git, or exact-version local-registry dependency.
    Add {
        /// Dependency package name.
        name: String,
        /// Relative or absolute filesystem path to the dependency package.
        #[arg(long)]
        path: Option<String>,
        /// Exact package version (required with `--registry`).
        #[arg(long, requires = "registry")]
        version: Option<String>,
        /// Local directory registry from which to resolve an exact published version.
        #[arg(long, conflicts_with_all = ["path", "git"], requires = "version")]
        registry: Option<PathBuf>,
        /// Git repository URL or local Git path.
        #[arg(long)]
        git: Option<String>,
        /// Git branch to check out (requires `--git`).
        #[arg(long)]
        branch: Option<String>,
        /// Git tag to check out (requires `--git`).
        #[arg(long)]
        tag: Option<String>,
        /// Git commit revision to check out (requires `--git`).
        #[arg(long)]
        rev: Option<String>,
        /// Optional path to `Avocet.toml` (auto-discovered if omitted).
        #[arg(long)]
        manifest_path: Option<PathBuf>,
    },
    /// Resolve all local/Git dependencies and generate or verify deterministic `Avocet.lock`.
    Lock {
        /// Optional path to `Avocet.toml` (auto-discovered if omitted).
        #[arg(long)]
        manifest_path: Option<PathBuf>,
        /// Verify that existing `Avocet.lock` is up to date without rewriting it.
        #[arg(long)]
        check: bool,
    },
    /// Display the resolved dependency tree for the current package or workspace.
    Tree {
        /// Optional path to `Avocet.toml` (auto-discovered if omitted).
        #[arg(long)]
        manifest_path: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Manage Avocet packages, `Avocet.toml` manifests, and `Avocet.lock` lockfiles.
    Pkg {
        #[command(subcommand)]
        command: PkgCommands,
    },
    /// Generate static HTML API pages and an `llms.txt` index.
    Doc {
        /// Path to a `.avo` file, package directory, or `Avocet.toml`.
        file: Option<PathBuf>,
        /// Explicit path to `Avocet.toml`.
        #[arg(long)]
        manifest_path: Option<PathBuf>,
        /// Documentation output directory.
        #[arg(short, long, default_value = "target/doc")]
        output: PathBuf,
        /// Generate documentation for the built-in standard library.
        #[arg(long, conflicts_with_all = ["file", "manifest_path"])]
        stdlib: bool,
    },
    /// Lex, parse, type-check (HIR), and verify MVS safety (MIR) for a `.avo` file or workspace.
    Check {
        /// Path to a `.avo` file, project directory, or `Avocet.toml` (defaults to current workspace).
        file: Option<PathBuf>,
        /// Explicit path to `Avocet.toml`.
        #[arg(long)]
        manifest_path: Option<PathBuf>,
        /// Diagnostic output format.
        #[arg(long, value_enum, default_value_t = ErrorFormat::Human)]
        error_format: ErrorFormat,
        /// Dump the lowered CFG MIR graph after successful verification.
        #[arg(long)]
        dump_mir: bool,
    },
    /// Compile via Cranelift JIT and execute inline `test` blocks for a `.avo` file or workspace.
    Test {
        /// Path to a `.avo` file, project directory, or `Avocet.toml` (defaults to current workspace).
        file: Option<PathBuf>,
        /// Explicit path to `Avocet.toml`.
        #[arg(long)]
        manifest_path: Option<PathBuf>,
        /// Run tests only for a specific workspace package.
        #[arg(short, long)]
        package: Option<String>,
        /// Optional substring filter for test names.
        #[arg(long)]
        filter: Option<String>,
        /// Diagnostic output format.
        #[arg(long, value_enum, default_value_t = ErrorFormat::Human)]
        error_format: ErrorFormat,
    },
    /// Compile a `.avo` program or multi-package workspace into a standalone native binary
    /// Debug uses Cranelift AOT. Release uses LLVM -O3 for supported host programs.
    Build {
        /// Path to a `.avo` entry file, project directory, or `Avocet.toml` (defaults to current workspace).
        file: Option<PathBuf>,
        /// Explicit path to `Avocet.toml`.
        #[arg(long)]
        manifest_path: Option<PathBuf>,
        /// Entry package to build in a multi-package workspace.
        #[arg(short, long)]
        package: Option<String>,
        /// Output binary (or object) path.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Build target triple (default: host native; supports `x86_64-*`, `aarch64-*`, `riscv64-*`, `wasm32-wasip2`).
        #[arg(long)]
        target: Option<String>,
        /// Build with LLVM -O3 where supported, with a warning on Cranelift fallback.
        #[arg(long)]
        release: bool,
        /// Emit only the relocatable native `.o`/`.obj` object file without linking.
        #[arg(long)]
        emit_obj: bool,
        /// Embed device kernels and the HAL manifest in the native output.
        #[arg(long)]
        fat: bool,
        /// Embed GPU kernels and report dispatch failures instead of falling back to the CPU.
        #[arg(long)]
        strict_gpu: bool,
        /// Save the native LLVM IR, or analysis IR when the native build uses Cranelift.
        #[arg(long)]
        emit_llvm_ir: Option<PathBuf>,
        /// Optional path to emit WASI Component Model `.wit` interface definitions.
        #[arg(long)]
        emit_wit: Option<PathBuf>,
        /// Diagnostic output format.
        #[arg(long, value_enum, default_value_t = ErrorFormat::Human)]
        error_format: ErrorFormat,
    },
    /// Build a standalone native binary (single `.avo` or workspace) and execute it immediately.
    Run {
        /// Path to a `.avo` entry file, project directory, or `Avocet.toml` (defaults to current workspace).
        file: Option<PathBuf>,
        /// Explicit path to `Avocet.toml`.
        #[arg(long)]
        manifest_path: Option<PathBuf>,
        /// Entry package to run in a multi-package workspace.
        #[arg(short, long)]
        package: Option<String>,
        /// Build and run using the Release optimization pipeline.
        #[arg(long)]
        release: bool,
        /// Embed device kernels and try GPU dispatch.
        #[arg(long)]
        fat: bool,
        /// Embed GPU kernels and report dispatch failures instead of falling back to the CPU.
        #[arg(long)]
        strict_gpu: bool,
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
        /// Transport layer (`stdio` for local IDE/CLI agents, `http` for remote Streamable HTTP).
        #[arg(long, value_enum, default_value_t = McpTransport::Stdio)]
        transport: McpTransport,
        /// Bind address when `--transport http` is selected (default: `127.0.0.1:8765`).
        #[arg(long, default_value = "127.0.0.1:8765")]
        bind: String,
        /// Optional workspace directory to pre-index `.avo` files on startup.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Start the built-in Language Server Protocol (LSP 3.17) server over stdio for IDEs.
    Lsp {
        /// Optional workspace directory to pre-index `.avo` files on startup.
        #[arg(long)]
        workspace: Option<PathBuf>,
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
        /// Lower `std.par.*` data-parallel ops into fused target-independent `linalg.generic` IR.
        #[arg(long)]
        lower_linalg: bool,
        /// Run full `linalg` -> One-Shot Bufferization -> `affine` -> `vector` SIMD lowering
        /// targeting an ISA (`avx512`, `avx2`, `neon`, `rvv`, or `host`).
        #[arg(long, value_name = "TARGET")]
        simd: Option<String>,
        /// Run single-threaded non-atomic RC lowering for WebAssembly (`wasm32-wasip2`).
        #[arg(long)]
        wasm: bool,
        /// Target architecture triple for cross-target MLIR/LLVM IR emission
        /// (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`,
        /// `riscv64-unknown-linux-gnu`, `wasm32-wasip2`).
        #[arg(long)]
        target: Option<String>,
        /// Emit the auto-generated WASI 0.2 Component Model WIT specification instead of MLIR.
        #[arg(long)]
        emit_wit: bool,
        /// Lower all the way to MLIR `llvm` dialect with MVS `noalias` attributes.
        #[arg(long)]
        emit_llvm_dialect: bool,
        /// Lower all the way to textual LLVM IR (`.ll`) with MVS `noalias` and `@llvm.assume`.
        #[arg(long)]
        emit_llvm: bool,
        /// Outline `std.par` kernels into a `gpu.module` (E5010-checked) and print host + device MLIR.
        #[arg(long)]
        gpu: bool,
        /// Write NVIDIA PTX for the outlined GPU kernels (implies `--gpu`).
        #[arg(long, value_name = "PATH")]
        emit_ptx: Option<PathBuf>,
        /// Write the NVVM LLVM IR (`nvptx64-nvidia-cuda`) of the outlined kernels (implies `--gpu`).
        #[arg(long, value_name = "PATH")]
        emit_nvvm: Option<PathBuf>,
        /// Write SPIR-V (Vulkan / WebGPU) binaries, one per kernel; with several kernels each is
        /// written to `<stem>.<kernel>.spv` (implies `--gpu`).
        #[arg(long, value_name = "PATH")]
        emit_spirv: Option<PathBuf>,
        /// Write Metal Shading Language source for the outlined kernels (implies `--gpu`).
        #[arg(long, value_name = "PATH")]
        emit_msl: Option<PathBuf>,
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
    let _ = FFI_CONFIG.set(FfiCliConfig {
        include_dirs: cli.include_dirs.clone(),
        link: avocet_codegen_cranelift::FfiLinkOptions {
            libs: (!cli.link.is_empty()).then(|| cli.link.clone()),
            lib_dirs: cli.lib_dirs.clone(),
        },
    });

    match cli.command {
        Commands::Pkg { command } => run_pkg(command),
        Commands::Doc {
            file,
            manifest_path,
            output,
            stdlib,
        } => run_doc(file.as_deref(), manifest_path.as_deref(), &output, stdlib),
        Commands::Check {
            file,
            manifest_path,
            error_format,
            dump_mir,
        } => run_check_dispatch(
            file.as_deref(),
            manifest_path.as_deref(),
            error_format,
            dump_mir,
        ),
        Commands::Test {
            file,
            manifest_path,
            package,
            filter,
            error_format,
        } => run_test_dispatch(
            file.as_deref(),
            manifest_path.as_deref(),
            package.as_deref(),
            filter.as_deref(),
            error_format,
        ),
        Commands::Build {
            file,
            manifest_path,
            package,
            output,
            target,
            release,
            emit_obj,
            fat,
            strict_gpu,
            emit_llvm_ir,
            emit_wit,
            error_format,
        } => run_build_dispatch(
            file.as_deref(),
            manifest_path.as_deref(),
            package.as_deref(),
            output.as_deref(),
            target.as_deref(),
            release,
            emit_obj,
            GpuBuild { fat, strict_gpu },
            emit_llvm_ir.as_deref(),
            emit_wit.as_deref(),
            error_format,
        ),
        Commands::Run {
            file,
            manifest_path,
            package,
            release,
            fat,
            strict_gpu,
            error_format,
            args,
        } => run_aot_dispatch(
            file.as_deref(),
            manifest_path.as_deref(),
            package.as_deref(),
            release,
            GpuBuild { fat, strict_gpu },
            error_format,
            &args,
        ),
        Commands::Fmt {
            paths,
            check,
            stdout,
            error_format,
        } => run_fmt(&paths, check, stdout, error_format),
        Commands::Mcp {
            transport,
            bind,
            workspace,
        } => run_mcp(transport, &bind, workspace.as_deref()),
        Commands::Lsp { workspace } => run_lsp(workspace.as_deref()),
        Commands::EmitMlir {
            file,
            output,
            pretty,
            lower_scf,
            lower_linalg,
            simd,
            wasm,
            target,
            emit_wit,
            emit_llvm_dialect,
            emit_llvm,
            gpu,
            emit_ptx,
            emit_nvvm,
            emit_spirv,
            emit_msl,
            verify,
            error_format,
        } => run_emit_mlir(
            &file,
            output.as_deref(),
            pretty,
            lower_scf,
            lower_linalg,
            simd.as_deref(),
            wasm,
            target.as_deref(),
            emit_wit,
            emit_llvm_dialect,
            emit_llvm,
            &GpuEmitOptions {
                gpu,
                ptx: emit_ptx,
                nvvm: emit_nvvm,
                spirv: emit_spirv,
                msl: emit_msl,
            },
            verify,
            error_format,
        ),
    }
}

fn run_pkg(command: PkgCommands) -> ExitCode {
    match command {
        PkgCommands::Publish {
            manifest_path,
            registry,
        } => {
            let start = manifest_path.unwrap_or_else(|| PathBuf::from("."));
            match pkg::publish_local_package(&start, &registry) {
                Ok((name, version, checksum)) => {
                    println!(
                        "Published {name} {version} ({checksum}) to {}",
                        registry.display()
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::from(2)
                }
            }
        }
        PkgCommands::Init { dir, name, lib } => {
            let target_dir = dir.unwrap_or_else(|| PathBuf::from("."));
            match pkg::init_package(&target_dir, name.as_deref(), lib) {
                Ok(manifest_path) => {
                    println!(
                        "Initialized Avocet {} package at {}",
                        if lib { "library" } else { "binary" },
                        manifest_path.display()
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::from(2)
                }
            }
        }
        PkgCommands::Add {
            name,
            path,
            version,
            registry,
            git,
            branch,
            tag,
            rev,
            manifest_path,
        } => {
            let start = manifest_path.unwrap_or_else(|| PathBuf::from("."));
            let manifest = match pkg::discover_manifest(&start) {
                Ok(m) => m,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::from(2);
                }
            };
            let resolved_path = match registry {
                Some(registry) => match version.as_deref() {
                    Some(version) => {
                        match pkg::resolve_local_registry_package(&registry, &name, version) {
                            Ok(path) => Some(path.to_string_lossy().into_owned()),
                            Err(err) => {
                                eprintln!("error: {err}");
                                return ExitCode::from(2);
                            }
                        }
                    }
                    None => {
                        eprintln!("error: `--registry` requires `--version <VERSION>`");
                        return ExitCode::from(2);
                    }
                },
                None => path,
            };
            let spec = pkg::DependencySpec {
                version,
                path: resolved_path,
                git,
                branch,
                tag,
                rev,
            };
            match pkg::add_dependency(&manifest, &name, spec) {
                Ok(resolved) => {
                    println!(
                        "Added dependency '{name}' to {} (locked {} package(s))",
                        manifest.display(),
                        resolved.packages.len()
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::from(2)
                }
            }
        }
        PkgCommands::Lock {
            manifest_path,
            check,
        } => {
            let start = manifest_path.unwrap_or_else(|| PathBuf::from("."));
            let manifest = match pkg::discover_manifest(&start) {
                Ok(m) => m,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::from(2);
                }
            };
            let resolved = match pkg::resolve_workspace(&manifest) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::from(2);
                }
            };
            let expected_lock = resolved.to_lockfile();
            let expected_text = expected_lock.to_toml_string();
            let lock_path = resolved.root_dir.join(pkg::LOCKFILE_NAME);
            if check {
                match fs::read_to_string(&lock_path) {
                    Ok(existing) => match pkg::Lockfile::parse(&existing) {
                        Ok(parsed) if parsed == expected_lock && existing == expected_text => {
                            println!(
                                "Lockfile {} is up to date ({} package(s))",
                                lock_path.display(),
                                resolved.packages.len()
                            );
                            ExitCode::SUCCESS
                        }
                        Ok(_) => {
                            eprintln!(
                                "error: `{}` is out of date; run `avocet pkg lock` to update",
                                lock_path.display()
                            );
                            ExitCode::from(1)
                        }
                        Err(err) => {
                            eprintln!(
                                "error: `{}` is malformed ({err}); run `avocet pkg lock` to regenerate",
                                lock_path.display()
                            );
                            ExitCode::from(1)
                        }
                    },
                    Err(err) => {
                        eprintln!("error: failed to read `{}`: {err}", lock_path.display());
                        ExitCode::from(1)
                    }
                }
            } else {
                match resolved.write_lockfile() {
                    Ok(path) => {
                        println!(
                            "Locked {} package(s) -> {}",
                            resolved.packages.len(),
                            path.display()
                        );
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        ExitCode::from(2)
                    }
                }
            }
        }
        PkgCommands::Tree { manifest_path } => {
            let start = manifest_path.unwrap_or_else(|| PathBuf::from("."));
            let manifest = match pkg::discover_manifest(&start) {
                Ok(m) => m,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::from(2);
                }
            };
            match pkg::resolve_workspace(&manifest) {
                Ok(resolved) => {
                    print!("{}", resolved.format_tree());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::from(2)
                }
            }
        }
    }
}

fn run_doc(
    file: Option<&Path>,
    manifest_path: Option<&Path>,
    output: &Path,
    stdlib: bool,
) -> ExitCode {
    let mut sources = Vec::<(String, SourceFile)>::new();
    if stdlib {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib/std");
        let mut paths = Vec::new();
        if let Err(error) = collect_avo_sources(&root, &mut paths) {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
        for path in paths {
            match load_source(&path) {
                Ok(source) => {
                    let module = avocet_hir::module_name_from_path(&source.name());
                    sources.push((module, source));
                }
                Err(code) => return code,
            }
        }
    } else {
        let target = match resolve_target_input(file, manifest_path) {
            Ok(target) => target,
            Err(code) => return code,
        };
        match target {
            TargetInput::SingleFile(path) => match load_source(&path) {
                Ok(source) => {
                    let module = avocet_hir::module_name_from_path(&source.name());
                    sources.push((module, source));
                }
                Err(code) => return code,
            },
            TargetInput::Workspace(input) => {
                let loaded = match &input {
                    WorkspaceInput::Manifest(manifest_path) => {
                        let workspace = match pkg::resolve_workspace(manifest_path) {
                            Ok(workspace) => workspace,
                            Err(error) => {
                                eprintln!("error: {error}");
                                return ExitCode::from(2);
                            }
                        };
                        workspace_modules::load(&workspace).map(|modules| {
                            modules
                                .into_iter()
                                .map(|module| (module.module.name, module.source))
                                .collect::<Vec<_>>()
                        })
                    }
                    WorkspaceInput::Siblings(_, workspace) => workspace_modules::load(workspace)
                        .map(|modules| {
                            modules
                                .into_iter()
                                .map(|module| (module.module.name, module.source))
                                .collect::<Vec<_>>()
                        }),
                };
                let modules = match loaded {
                    Ok(modules) => modules,
                    Err(code) => return code,
                };
                sources.extend(modules);
            }
        }
    }

    let mut indexes = Vec::new();
    let mut diagnostics = Vec::new();
    for (module_name, source) in &sources {
        let parsed = avocet_parser::parse(source);
        diagnostics.extend(parsed.diagnostics.iter().cloned());
        if parsed.has_errors() {
            continue;
        }
        let hir = lower_hir(source, &parsed.program);
        diagnostics.extend(hir.diagnostics.iter().cloned());
        let mut index = avocet_hir::build_module_index(source, &hir.program);
        if index.module_name != *module_name {
            let previous = index.module_name.clone();
            index.module_name = module_name.clone();
            for symbol in &mut index.symbols {
                if symbol.module == previous {
                    symbol.qualified_name = symbol
                        .qualified_name
                        .strip_prefix(&format!("{previous}."))
                        .map(|suffix| format!("{module_name}.{suffix}"))
                        .unwrap_or_else(|| format!("{module_name}.{}", symbol.name));
                    symbol.module = module_name.clone();
                }
            }
        }
        for declaration in &parsed.program.items {
            let avocet_parser::Item::ExternFn(declaration) = declaration else {
                continue;
            };
            let signature = source.slice(declaration.span).trim().to_string();
            let name = declaration.signature.name.name.clone();
            let module = module_name.clone();
            index.symbols.push(avocet_hir::IndexedSymbol {
                kind: avocet_hir::SymbolKind::Function,
                name: name.clone(),
                qualified_name: format!("{module}.{name}"),
                module,
                file: source.name().replace('\\', "/"),
                line: source.line_col(declaration.span.start).line,
                end_line: source.line_col(declaration.span.end).line,
                is_pub: declaration.is_pub,
                signature: signature.clone(),
                compact_decl: signature.clone(),
                contracts: declaration
                    .signature
                    .contracts
                    .iter()
                    .map(|contract| contract.raw_text.clone())
                    .collect(),
                invariants: Vec::new(),
                members: Vec::new(),
                usage_examples: Vec::new(),
                direct_calls: Vec::new(),
                referenced_types: Vec::new(),
                referenced_consts: Vec::new(),
                source_text: signature,
                span: declaration.span,
                is_builtin_std: false,
            });
        }
        indexes.push(index);
    }
    if has_errors(&diagnostics) {
        return emit_report(
            &AiJsonReport::from_diagnostics(diagnostics),
            ErrorFormat::Human,
        );
    }
    match docgen::generate(&indexes, output, stdlib) {
        Ok(symbols) => {
            println!(
                "Generated API docs for {symbols} public symbol(s) in {}",
                output.display()
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(2)
        }
    }
}

fn collect_avo_sources(root: &Path, output: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_avo_sources(&path, output)?;
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("avo") {
            output.push(path);
        }
    }
    output.sort();
    Ok(())
}

enum TargetInput {
    SingleFile(PathBuf),
    Workspace(WorkspaceInput),
}

/// A program of several modules: a package workspace, or a single file with the sibling
/// modules its `use` declarations name (see `siblings`).
enum WorkspaceInput {
    Manifest(PathBuf),
    Siblings(PathBuf, pkg::ResolvedWorkspace),
}

impl WorkspaceInput {
    /// The file a single-file build started from.
    fn single_file(&self) -> Option<&Path> {
        match self {
            WorkspaceInput::Manifest(_) => None,
            WorkspaceInput::Siblings(entry, _) => Some(entry),
        }
    }
}

fn resolve_target_input(
    file: Option<&Path>,
    manifest_path: Option<&Path>,
) -> Result<TargetInput, ExitCode> {
    if let Some(mp) = manifest_path {
        return match pkg::discover_manifest(mp) {
            Ok(m) => Ok(TargetInput::Workspace(WorkspaceInput::Manifest(m))),
            Err(err) => {
                eprintln!("error: {err}");
                Err(ExitCode::from(2))
            }
        };
    }

    if let Some(path) = file {
        if path.extension().and_then(|s| s.to_str()) == Some("avo") {
            return match siblings::sibling_workspace(path) {
                Ok(Some(workspace)) => Ok(TargetInput::Workspace(WorkspaceInput::Siblings(
                    path.to_path_buf(),
                    workspace,
                ))),
                Ok(None) => Ok(TargetInput::SingleFile(path.to_path_buf())),
                Err(err) => {
                    eprintln!("error: {err}");
                    Err(ExitCode::from(2))
                }
            };
        }
        return match pkg::discover_manifest(path) {
            Ok(m) => Ok(TargetInput::Workspace(WorkspaceInput::Manifest(m))),
            Err(err) => {
                eprintln!("error: {err}");
                Err(ExitCode::from(2))
            }
        };
    }

    match pkg::discover_manifest(Path::new(".")) {
        Ok(m) => Ok(TargetInput::Workspace(WorkspaceInput::Manifest(m))),
        Err(err) => {
            eprintln!("error: {err} (or pass a `.avo` file path)");
            Err(ExitCode::from(2))
        }
    }
}

struct CompiledModule {
    pkg: pkg::ResolvedPackage,
    module: pkg::ResolvedModule,
    source: SourceFile,
    mir: avocet_mir::MirProgram,
}

struct CompiledWorkspace {
    workspace: pkg::ResolvedWorkspace,
    modules: Vec<CompiledModule>,
    /// Tests that did not compile, failed alone (`avocet test` only, see `test_isolation`).
    isolated: Option<test_isolation::Isolated>,
}

/// The tests `avocet test` runs: those of `package`, or of the workspace members.
#[derive(Clone, Copy)]
struct TestSelection<'a> {
    package: Option<&'a str>,
    filter: Option<&'a str>,
}

impl TestSelection<'_> {
    fn runs(&self, pkg: &pkg::ResolvedPackage) -> bool {
        match self.package {
            Some(p) => pkg.name == p,
            None => pkg.is_workspace_member,
        }
    }
}

fn compile_workspace_to_mir(
    input: &WorkspaceInput,
    error_format: ErrorFormat,
    tests: Option<TestSelection<'_>>,
) -> Result<CompiledWorkspace, ExitCode> {
    let workspace = match input {
        WorkspaceInput::Manifest(manifest_path) => {
            let workspace = match pkg::resolve_workspace(manifest_path) {
                Ok(w) => w,
                Err(err) => {
                    eprintln!("error: {err}");
                    return Err(ExitCode::from(2));
                }
            };
            // Keep Avocet.lock synchronized automatically when building/testing a workspace.
            if let Err(err) = workspace.write_lockfile() {
                eprintln!("error: {err}");
                return Err(ExitCode::from(2));
            }
            workspace
        }
        WorkspaceInput::Siblings(_, workspace) => workspace.clone(),
    };

    let mut inputs = workspace_modules::load(&workspace)?;
    let mut diagnostics: Vec<_> = inputs
        .iter_mut()
        .flat_map(|input| std::mem::take(&mut input.diagnostics))
        .collect();
    if !diagnostics.is_empty() {
        return Err(emit_report(
            &AiJsonReport::from_diagnostics(diagnostics),
            error_format,
        ));
    }

    let mut exports = std::collections::HashMap::<String, avocet_hir::ModuleExport>::new();
    let mut mir_programs = Vec::with_capacity(inputs.len());
    let mut imported_modes = std::collections::HashMap::new();
    for input in &inputs {
        let src = &input.source;
        let module_name = &input.module.name;
        let mut registry = avocet_hir::ModuleRegistry::new();
        for (written, resolved) in &input.imports {
            match resolved {
                Ok(name) => {
                    registry.bind_import(written.clone(), name.clone());
                    if let Some(export) = exports.get(name) {
                        registry.register(export.clone());
                    }
                }
                Err(reason) => registry.reject_import(written.clone(), reason.clone()),
            }
        }
        let hir = avocet_hir::lower_with_registry(src, &input.program, &registry);
        diagnostics.extend(hir.diagnostics);
        exports.insert(
            module_name.clone(),
            avocet_hir::ModuleExport::from_hir(module_name.clone(), &hir.program),
        );
        let mir_res = avocet_mir::lower_module_for_codegen(src, &hir.program, &imported_modes);
        for f in &mir_res.program.functions {
            if f.sig.is_pub && f.sig.generic_params.is_empty() {
                imported_modes.insert(
                    format!("{module_name}.{}", f.sig.name),
                    f.cfg.params.iter().map(|p| p.ownership).collect(),
                );
            }
        }
        for imp in &mir_res.program.impls {
            let Some(name) = imp.target_type.named_type_name() else {
                continue;
            };
            if !imp.generic_params.is_empty() || name.contains('.') {
                continue;
            }
            for method in &imp.methods {
                if method.sig.is_pub && method.sig.generic_params.is_empty() {
                    imported_modes.insert(
                        format!("{module_name}.{name}::{}", method.sig.name),
                        method.cfg.params.iter().map(|p| p.ownership).collect(),
                    );
                }
            }
        }
        diagnostics.extend(mir_res.diagnostics);
        mir_programs.push(mir_res.program);
    }

    // `avocet test`: errors inside test blocks fail those tests alone.
    let mut isolated = None;
    if let Some(selection) = tests
        && has_errors(&diagnostics)
    {
        let mut candidates: Vec<test_isolation::TestModule<'_>> = inputs
            .iter()
            .zip(mir_programs.iter_mut())
            .filter(|(input, _)| selection.runs(input.package))
            .map(|(input, mir)| test_isolation::TestModule {
                source: &input.source,
                mir,
                prefix: format!("{}::", input.module.name),
            })
            .collect();
        isolated = test_isolation::isolate_failing_tests(
            &mut diagnostics,
            &mut candidates,
            selection.filter,
        );
    }

    if has_errors(&diagnostics) {
        return Err(emit_report(
            &AiJsonReport::from_diagnostics(diagnostics),
            error_format,
        ));
    }
    // Warnings do not stop the workspace build or test run.
    if !diagnostics.is_empty() && matches!(error_format, ErrorFormat::Human) {
        println!(
            "{}",
            AiJsonReport::from_diagnostics(diagnostics).format_human()
        );
    }

    let modules = inputs
        .into_iter()
        .zip(mir_programs)
        .map(|(input, mir)| CompiledModule {
            pkg: input.package.clone(),
            module: input.module,
            source: input.source,
            mir,
        })
        .collect();

    Ok(CompiledWorkspace {
        workspace,
        modules,
        isolated,
    })
}

fn run_check_dispatch(
    file: Option<&Path>,
    manifest_path: Option<&Path>,
    error_format: ErrorFormat,
    dump_mir: bool,
) -> ExitCode {
    match resolve_target_input(file, manifest_path) {
        Ok(TargetInput::SingleFile(p)) => run_check(&p, error_format, dump_mir),
        Ok(TargetInput::Workspace(mp)) => {
            let compiled = match compile_workspace_to_mir(&mp, error_format, None) {
                Ok(c) => c,
                Err(code) => return code,
            };
            let modules: Vec<_> = compiled
                .modules
                .iter()
                .map(|module| (module.module.name.as_str(), &module.source, &module.mir))
                .collect();
            let diagnostics = avocet_codegen_cranelift::native_codegen_diagnostics(
                &modules,
                strict_memory_check_requested(),
            );
            if dump_mir && diagnostics.is_empty() {
                for m in &compiled.modules {
                    println!("=== module {} ===\n{}", m.module.name, m.mir.dump_cfg());
                }
                return ExitCode::SUCCESS;
            }
            let report = AiJsonReport::from_diagnostics(diagnostics);
            emit_report(&report, error_format)
        }
        Err(code) => code,
    }
}

fn run_test_dispatch(
    file: Option<&Path>,
    manifest_path: Option<&Path>,
    package: Option<&str>,
    filter: Option<&str>,
    error_format: ErrorFormat,
) -> ExitCode {
    match resolve_target_input(file, manifest_path) {
        Ok(TargetInput::SingleFile(p)) => run_test(&p, filter, error_format),
        Ok(TargetInput::Workspace(mp)) => {
            let selection = TestSelection { package, filter };
            let mut compiled = match compile_workspace_to_mir(&mp, error_format, Some(selection)) {
                Ok(c) => c,
                Err(code) => return code,
            };
            if let Some(pkg_name) = package
                && !compiled.modules.iter().any(|m| m.pkg.name == pkg_name)
            {
                eprintln!(
                    "error: package '{pkg_name}' not found in workspace '{}'",
                    compiled.workspace.manifest_path.display()
                );
                return ExitCode::from(2);
            }
            // By default, run tests from workspace members (not external transitive deps),
            // or only the explicitly requested `--package`.
            for m in &mut compiled.modules {
                let run_this = match package {
                    Some(p) => m.pkg.name == p,
                    None => m.pkg.is_workspace_member,
                };
                if !run_this {
                    m.mir.tests.clear();
                }
            }
            let jit_inputs: Vec<(String, &SourceFile, &avocet_mir::MirProgram)> = compiled
                .modules
                .iter()
                .map(|m| (m.module.name.clone(), &m.source, &m.mir))
                .collect();
            let isolated = compiled.isolated.take();
            match avocet_codegen_cranelift::run_project_tests(&jit_inputs, filter) {
                Ok(mut test_report) => {
                    let mut extra = Vec::new();
                    if let Some(isolated) = isolated {
                        test_report.outcomes.extend(isolated.outcomes);
                        extra = isolated.extra;
                    }
                    report_tests(&test_report, extra, error_format)
                }
                Err(err) => {
                    eprintln!("error: Cranelift JIT failed: {err}");
                    ExitCode::from(2)
                }
            }
        }
        Err(code) => code,
    }
}

/// Prints a test run with `diagnostics` (warnings, or errors of tests that did not compile)
/// and returns the exit status: failure when a test failed.
fn report_tests(
    test_report: &avocet_codegen_cranelift::TestRunReport,
    diagnostics: Vec<avocet_diag::Diagnostic>,
    error_format: ErrorFormat,
) -> ExitCode {
    match error_format {
        ErrorFormat::AiJson => {
            let mut all = diagnostics;
            all.extend(test_report.to_ai_json_report().diagnostics);
            emit_report(&AiJsonReport::from_diagnostics(all), error_format)
        }
        ErrorFormat::Human => {
            if !diagnostics.is_empty() {
                println!(
                    "{}",
                    AiJsonReport::from_diagnostics(diagnostics).format_human()
                );
            }
            println!("{}", test_report.format_human());
            if test_report.all_passed() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
    }
}

fn default_workspace_output(
    root_dir: &Path,
    pkg_name: &str,
    release: bool,
    emit_obj: bool,
) -> PathBuf {
    let profile = if release { "release" } else { "debug" };
    let ext = if emit_obj {
        if cfg!(windows) { ".obj" } else { ".o" }
    } else if cfg!(windows) {
        ".exe"
    } else {
        ""
    };
    root_dir
        .join("target")
        .join(profile)
        .join(format!("{pkg_name}{ext}"))
}

struct BuildCache {
    workspace: pkg::ResolvedWorkspace,
    output: PathBuf,
    fingerprint: String,
}

fn workspace_build_cache(
    input: &WorkspaceInput,
    package: Option<&str>,
    output: Option<&Path>,
    target: Option<&str>,
    release: bool,
    emit_obj: bool,
    gpu: GpuBuild,
    emit_llvm_ir: Option<&Path>,
) -> Option<BuildCache> {
    if emit_llvm_ir.is_some() {
        return None;
    }
    let WorkspaceInput::Manifest(manifest_path) = input else {
        return None;
    };
    let workspace = pkg::resolve_workspace(manifest_path).ok()?;
    if workspace.packages.iter().any(package_uses_ffi) {
        return None;
    }
    let entry = workspace.select_entry_package(package).ok()?;
    let output = output.map(Path::to_path_buf).unwrap_or_else(|| {
        default_workspace_output(&workspace.root_dir, &entry.name, release, emit_obj)
    });
    let inputs = workspace
        .packages
        .iter()
        .map(|resolved| {
            format!(
                "{}:{}:{}",
                resolved.name, resolved.version, resolved.checksum
            )
        })
        .collect::<Vec<_>>();
    let fingerprint = build_cache_fingerprint(&inputs, &output, target, release, emit_obj, gpu)?;
    Some(BuildCache {
        workspace,
        output,
        fingerprint,
    })
}

fn package_uses_ffi(package: &pkg::ResolvedPackage) -> bool {
    let Some(root) = package.manifest_path.parent() else {
        return true;
    };
    let mut files = Vec::new();
    if collect_avo_sources(root, &mut files).is_err() {
        return true;
    }
    files.into_iter().any(|path| {
        fs::read_to_string(path)
            .map(|source| source.contains("use c ") || source.contains("use py "))
            .unwrap_or(true)
    })
}

fn build_cache_fingerprint(
    inputs: &[String],
    output: &Path,
    target: Option<&str>,
    release: bool,
    emit_obj: bool,
    gpu: GpuBuild,
) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let executable = std::env::current_exe().ok()?;
    let metadata = fs::metadata(executable).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "avocet-cli-build-cache-v1".hash(&mut hasher);
    inputs.hash(&mut hasher);
    output.hash(&mut hasher);
    target.hash(&mut hasher);
    release.hash(&mut hasher);
    emit_obj.hash(&mut hasher);
    gpu.fat.hash(&mut hasher);
    gpu.strict_gpu.hash(&mut hasher);
    metadata.len().hash(&mut hasher);
    metadata.modified().ok()?.hash(&mut hasher);
    Some(format!("{:016x}", hasher.finish()))
}

fn cache_marker(output: &Path) -> PathBuf {
    let mut path = output.as_os_str().to_os_string();
    path.push(".avocet-cache");
    PathBuf::from(path)
}

fn output_fingerprint(path: &Path) -> Option<String> {
    use std::hash::Hasher;
    let bytes = fs::read(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(&bytes);
    Some(format!("{:016x}", hasher.finish()))
}

fn build_cache_hit(output: &Path, fingerprint: &str) -> bool {
    if !output.is_file() {
        return false;
    }
    let Some(content) = fs::read_to_string(cache_marker(output)).ok() else {
        return false;
    };
    let Some((stored_fingerprint, stored_output)) = content.trim().split_once(' ') else {
        return false;
    };
    stored_fingerprint == fingerprint
        && output_fingerprint(output).as_deref() == Some(stored_output)
}

fn write_build_cache(output: &Path, fingerprint: &str) {
    let Some(binary_fingerprint) = output_fingerprint(output) else {
        return;
    };
    let _ = fs::write(
        cache_marker(output),
        format!("{fingerprint} {binary_fingerprint}\n"),
    );
}

#[allow(clippy::too_many_arguments)]
fn run_build_dispatch(
    file: Option<&Path>,
    manifest_path: Option<&Path>,
    package: Option<&str>,
    output: Option<&Path>,
    target: Option<&str>,
    release: bool,
    emit_obj: bool,
    gpu: GpuBuild,
    emit_llvm_ir: Option<&Path>,
    emit_wit: Option<&Path>,
    error_format: ErrorFormat,
) -> ExitCode {
    if gpu.enabled() && is_wasm_target(target) {
        eprintln!("error: GPU fat builds require a native target");
        return ExitCode::from(2);
    }
    match resolve_target_input(file, manifest_path) {
        Ok(TargetInput::SingleFile(p)) => {
            if is_wasm_target(target) {
                return run_wasm_build(&p, output, emit_llvm_ir, emit_wit, error_format);
            }
            let cross_triple = match parse_native_target_triple(target) {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::from(2);
                }
            };
            let opts = BuildOptions {
                output_path: output
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| default_build_output(&p, emit_obj)),
                emit_object_only: emit_obj,
                target_triple: cross_triple,
                ffi: ffi_link_options(),
            };
            run_build(&p, &opts, release, gpu, emit_llvm_ir, error_format)
        }
        Ok(TargetInput::Workspace(mp)) => {
            let cache = workspace_build_cache(
                &mp,
                package,
                output,
                target,
                release,
                emit_obj,
                gpu,
                emit_llvm_ir,
            );
            if let Some(cached) = &cache
                && build_cache_hit(&cached.output, &cached.fingerprint)
            {
                if let Err(error) = cached.workspace.write_lockfile() {
                    eprintln!("error: {error}");
                    return ExitCode::from(2);
                }
                match error_format {
                    ErrorFormat::Human => println!(
                        "Reused cached [{}] build {}",
                        if release { "release" } else { "debug" },
                        cached.output.display()
                    ),
                    ErrorFormat::AiJson => {
                        let _ =
                            emit_report(&AiJsonReport::from_diagnostics(Vec::new()), error_format);
                    }
                }
                return ExitCode::SUCCESS;
            }
            let compiled = match compile_workspace_to_mir(&mp, error_format, None) {
                Ok(c) => c,
                Err(code) => return code,
            };
            let entry_pkg = match compiled.workspace.select_entry_package(package) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::from(2);
                }
            };
            if is_wasm_target(target) {
                let entry_mod = compiled
                    .modules
                    .iter()
                    .find(|m| m.module.name == entry_pkg.module_name)
                    .expect("entry package present");
                let out_path = output.map(Path::to_path_buf).unwrap_or_else(|| {
                    compiled
                        .workspace
                        .root_dir
                        .join("target")
                        .join("wasm32-wasip2")
                        .join(format!("{}.wasm", entry_pkg.name))
                });
                return emit_wasm_artifacts(
                    &entry_mod.module.path,
                    &entry_mod.mir,
                    &out_path,
                    emit_llvm_ir,
                    emit_wit,
                    error_format,
                );
            }
            let output_path =
                output
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| match mp.single_file() {
                        Some(entry) => default_build_output(entry, emit_obj),
                        None => default_workspace_output(
                            &compiled.workspace.root_dir,
                            &entry_pkg.name,
                            release,
                            emit_obj,
                        ),
                    });

            let project_mirs: Vec<(String, &avocet_mir::MirProgram)> = compiled
                .modules
                .iter()
                .map(|m| (m.module.name.clone(), &m.mir))
                .collect();
            let cross_triple = match parse_native_target_triple(target) {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::from(2);
                }
            };
            let opts = BuildOptions {
                output_path,
                emit_object_only: emit_obj,
                target_triple: cross_triple,
                ffi: ffi_link_options(),
            };
            let entry_mod = compiled
                .modules
                .iter()
                .find(|m| m.module.name == entry_pkg.module_name)
                .expect("entry package present");
            let build = build_project_with_profile(
                (
                    &entry_mod.module.path,
                    &entry_mod.mir,
                    &entry_pkg.module_name,
                ),
                &project_mirs,
                &opts,
                release,
                gpu,
                emit_llvm_ir,
            );
            match build {
                Ok((report, release_note)) => {
                    if let Some(cached) = &cache {
                        write_build_cache(&report.output_path, &cached.fingerprint);
                    }
                    match error_format {
                        ErrorFormat::AiJson => {
                            let ok = AiJsonReport::from_diagnostics(Vec::new());
                            let _ = emit_report(&ok, error_format);
                        }
                        ErrorFormat::Human => {
                            let profile = if release { "release" } else { "debug" };
                            println!(
                                "Built [{profile}] {} ({} package(s), {} bytes obj, compile {:.2} ms, link {:.2} ms, total {:.2} ms via {}){}",
                                report.output_path.display(),
                                compiled.workspace.packages.len(),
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
                    eprintln!("error: workspace AOT build failed: {err}");
                    ExitCode::from(2)
                }
            }
        }
        Err(code) => code,
    }
}

fn run_aot_dispatch(
    file: Option<&Path>,
    manifest_path: Option<&Path>,
    package: Option<&str>,
    release: bool,
    gpu: GpuBuild,
    error_format: ErrorFormat,
    args: &[String],
) -> ExitCode {
    match resolve_target_input(file, manifest_path) {
        Ok(TargetInput::SingleFile(p)) => run_aot(&p, release, gpu, error_format, args),
        Ok(TargetInput::Workspace(mp)) => {
            let compiled = match compile_workspace_to_mir(&mp, error_format, None) {
                Ok(c) => c,
                Err(code) => return code,
            };
            let entry_pkg = match compiled.workspace.select_entry_package(package) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::from(2);
                }
            };
            let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let ext = if cfg!(windows) { ".exe" } else { "" };
            let tmp_exe = std::env::temp_dir().join(format!("avocet_ws_run_{pid}_{seq}{ext}"));
            let project_mirs: Vec<(String, &avocet_mir::MirProgram)> = compiled
                .modules
                .iter()
                .map(|m| (m.module.name.clone(), &m.mir))
                .collect();
            let opts = BuildOptions {
                output_path: tmp_exe.clone(),
                emit_object_only: false,
                target_triple: None,
                ffi: ffi_link_options(),
            };
            let entry_mod = compiled
                .modules
                .iter()
                .find(|m| m.module.name == entry_pkg.module_name)
                .expect("entry package present");
            if let Err(err) = build_project_with_profile(
                (
                    &entry_mod.module.path,
                    &entry_mod.mir,
                    &entry_pkg.module_name,
                ),
                &project_mirs,
                &opts,
                release,
                gpu,
                None,
            ) {
                eprintln!("error: workspace AOT build failed: {err}");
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
        Err(code) => code,
    }
}

fn run_mcp(transport: McpTransport, bind: &str, workspace: Option<&Path>) -> ExitCode {
    let mut server = avocet_mcp::McpServer::new();
    if let Some(ws) = workspace
        && let Err(err) = server.load_workspace_dir(ws)
    {
        eprintln!("error: failed to index workspace '{}': {err}", ws.display());
        return ExitCode::from(2);
    }

    match transport {
        McpTransport::Stdio => {
            let stdin = io::stdin();
            let stdout = io::stdout();
            if let Err(err) = server.serve_stdio(stdin.lock(), stdout.lock()) {
                eprintln!("error: MCP stdio server exited with error: {err}");
                return ExitCode::from(2);
            }
            ExitCode::SUCCESS
        }
        McpTransport::Http => {
            eprintln!("avocet mcp (Streamable HTTP) listening on http://{bind}/mcp");
            if let Err(err) = server.serve_http(bind) {
                eprintln!("error: MCP HTTP server exited with error: {err}");
                return ExitCode::from(2);
            }
            ExitCode::SUCCESS
        }
    }
}

fn run_lsp(workspace: Option<&Path>) -> ExitCode {
    let mut server = avocet_lsp::LspServer::new();
    if let Some(ws) = workspace
        && let Err(err) = server.load_workspace_dir(ws)
    {
        eprintln!("error: failed to index workspace '{}': {err}", ws.display());
        return ExitCode::from(2);
    }
    let stdin = io::stdin();
    let stdout = io::stdout();
    if let Err(err) = server.serve_stdio(stdin.lock(), stdout.lock()) {
        eprintln!("error: LSP stdio server exited with error: {err}");
        return ExitCode::from(2);
    }
    ExitCode::SUCCESS
}

fn load_source(path: &Path) -> Result<SourceFile, ExitCode> {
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

fn run_check(path: &Path, error_format: ErrorFormat, dump_mir: bool) -> ExitCode {
    let source = match load_source(path) {
        Ok(s) => s,
        Err(code) => return code,
    };

    let parsed = avocet_parser::parse(&source);
    let mut diagnostics = parsed.diagnostics;
    let mut mir_dump = None;

    if diagnostics.is_empty() {
        let hir = lower_hir(&source, &parsed.program);
        diagnostics.extend(hir.diagnostics);

        let mir = avocet_mir::lower_and_check_for_codegen(&source, &hir.program);
        diagnostics.extend(mir.diagnostics);
        if !has_errors(&diagnostics) {
            diagnostics.extend(avocet_codegen_cranelift::native_codegen_diagnostics(
                &[("", &source, &mir.program)],
                strict_memory_check_requested(),
            ));
        }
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

fn strict_memory_check_requested() -> bool {
    std::env::var("AVOCET_STRICT_ALLOC_AUDIT").as_deref() == Ok("1")
}

fn run_test(path: &Path, filter: Option<&str>, error_format: ErrorFormat) -> ExitCode {
    let source = match load_source(path) {
        Ok(s) => s,
        Err(code) => return code,
    };

    let parsed = avocet_parser::parse(&source);
    let mut diagnostics = parsed.diagnostics;

    if !diagnostics.is_empty() {
        return emit_report(&AiJsonReport::from_diagnostics(diagnostics), error_format);
    }

    let hir = lower_hir(&source, &parsed.program);
    diagnostics.extend(hir.diagnostics);
    let mir = avocet_mir::lower_and_check_for_codegen(&source, &hir.program);
    diagnostics.extend(mir.diagnostics);
    let mut program = mir.program;

    // An error inside a test block fails that test alone; any other error stops here.
    // Warnings are reported and the tests still run.
    let mut isolated = None;
    if has_errors(&diagnostics) {
        isolated = test_isolation::isolate_failing_tests(
            &mut diagnostics,
            &mut [test_isolation::TestModule {
                source: &source,
                mir: &mut program,
                prefix: String::new(),
            }],
            filter,
        );
        if isolated.is_none() {
            return emit_report(&AiJsonReport::from_diagnostics(diagnostics), error_format);
        }
    }

    match avocet_codegen_cranelift::run_tests_with_ffi(
        &source,
        &program,
        filter,
        &ffi_link_options(),
    ) {
        Ok(mut test_report) => {
            if let Some(isolated) = isolated {
                test_report.outcomes.extend(isolated.outcomes);
                diagnostics.extend(isolated.extra);
            }
            report_tests(&test_report, diagnostics, error_format)
        }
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
    path: &Path,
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
    let hir = lower_hir(&source, &parsed.program);
    diagnostics.extend(hir.diagnostics);
    let mir = avocet_mir::lower_and_check_for_codegen(&source, &hir.program);
    diagnostics.extend(mir.diagnostics);
    if has_errors(&diagnostics) {
        return Err(emit_report(
            &AiJsonReport::from_diagnostics(diagnostics),
            error_format,
        ));
    }
    // Warnings do not stop a build; human output shows them before the build line.
    if !diagnostics.is_empty() && matches!(error_format, ErrorFormat::Human) {
        println!(
            "{}",
            AiJsonReport::from_diagnostics(diagnostics).format_human()
        );
    }
    Ok(mir.program)
}

fn has_errors(diagnostics: &[avocet_diag::Diagnostic]) -> bool {
    diagnostics
        .iter()
        .any(|d| d.severity == avocet_diag::Severity::Error)
}

fn is_wasm_target(target: Option<&str>) -> bool {
    matches!(
        target.map(str::trim),
        Some("wasm32-wasip2" | "wasm32-wasi" | "wasm32-unknown-unknown" | "wasm32" | "wasm")
    )
}

fn default_wasm_output(file: &Path) -> PathBuf {
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("avocet_out");
    let file_name = format!("{stem}.wasm");
    file.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from(&file_name), |p| p.join(&file_name))
}

fn run_wasm_build(
    path: &Path,
    output: Option<&Path>,
    emit_llvm_ir: Option<&Path>,
    emit_wit: Option<&Path>,
    error_format: ErrorFormat,
) -> ExitCode {
    let mir = match compile_to_mir_or_emit(path, error_format) {
        Ok(m) => m,
        Err(code) => return code,
    };
    let output_path = output
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_wasm_output(path));
    emit_wasm_artifacts(
        path,
        &mir,
        &output_path,
        emit_llvm_ir,
        emit_wit,
        error_format,
    )
}

#[cfg(feature = "mlir")]
fn emit_wasm_artifacts(
    path: &Path,
    mir: &avocet_mir::MirProgram,
    output_path: &Path,
    emit_llvm_ir: Option<&Path>,
    emit_wit: Option<&Path>,
    error_format: ErrorFormat,
) -> ExitCode {
    let mod_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("avocet_module")
        .to_string();
    let opts = avocet_codegen_mlir::MlirLowerOptions {
        module_name: mod_name,
        include_tests: false,
    };
    let report = match avocet_codegen_mlir::emit_wasm_component(mir, &opts) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: WebAssembly (wasm32-wasip2) lowering failed: {err}");
            return ExitCode::from(2);
        }
    };

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = fs::create_dir_all(parent)
    {
        eprintln!(
            "error: failed to create output directory '{}': {err}",
            parent.display()
        );
        return ExitCode::from(2);
    }

    if let Err(err) = fs::write(output_path, &report.binary.core_wasm) {
        eprintln!(
            "error: failed to write WASM binary '{}': {err}",
            output_path.display()
        );
        return ExitCode::from(2);
    }

    let wit_path = emit_wit
        .map(Path::to_path_buf)
        .unwrap_or_else(|| output_path.with_extension("wit"));
    if let Err(err) = fs::write(&wit_path, &report.wit.wit_text) {
        eprintln!(
            "error: failed to write WIT interface '{}': {err}",
            wit_path.display()
        );
        return ExitCode::from(2);
    }

    let stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("avocet_out");
    let comp_path = output_path.with_file_name(format!("{stem}.component.wasm"));
    if let Err(err) = fs::write(&comp_path, &report.binary.component_wasm) {
        eprintln!(
            "error: failed to write WASM component '{}': {err}",
            comp_path.display()
        );
        return ExitCode::from(2);
    }

    if let Some(ll_path) = emit_llvm_ir
        && let Err(err) = fs::write(ll_path, &report.llvm_ir)
    {
        eprintln!(
            "error: failed to write wasm32-wasip2 LLVM IR '{}': {err}",
            ll_path.display()
        );
        return ExitCode::from(2);
    }

    match error_format {
        ErrorFormat::AiJson => {
            let ok = AiJsonReport::from_diagnostics(Vec::new());
            let _ = emit_report(&ok, error_format);
        }
        ErrorFormat::Human => {
            println!(
                "Built [wasm32-wasip2] {} ({} bytes core .wasm, {} bytes component, wit={}, exports={}, nonatomic_rc={}, elided_atomics={})",
                output_path.display(),
                report.binary.core_wasm.len(),
                report.binary.component_wasm.len(),
                wit_path.display(),
                report.binary.exported_functions.len(),
                report.wasm_rc.nonatomic_rc_inc_ops + report.wasm_rc.nonatomic_rc_dec_ops,
                report.wasm_rc.elided_atomic_promotions,
            );
        }
    }
    ExitCode::SUCCESS
}

#[cfg(not(feature = "mlir"))]
fn emit_wasm_artifacts(
    _path: &Path,
    _mir: &avocet_mir::MirProgram,
    _output_path: &Path,
    _emit_llvm_ir: Option<&Path>,
    _emit_wit: Option<&Path>,
    _error_format: ErrorFormat,
) -> ExitCode {
    eprintln!("error: WebAssembly backend requires building `avocet-cli` with `--features mlir`.");
    ExitCode::from(2)
}

fn parse_native_target_triple(target: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = target else {
        return Ok(None);
    };
    let lower = raw.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "native" | "host" | "auto") {
        return Ok(None);
    }
    let canonical = match lower.as_str() {
        "x86_64-unknown-linux-gnu" | "x86_64-linux-gnu" | "x86_64-linux" | "x86_64" => {
            "x86_64-unknown-linux-gnu"
        }
        "x86_64-pc-windows-msvc" | "x86_64-windows" => "x86_64-pc-windows-msvc",
        "x86_64-apple-darwin" | "x86_64-macos" => "x86_64-apple-darwin",
        "aarch64-unknown-linux-gnu"
        | "aarch64-unknown-linux-musl"
        | "aarch64-linux-gnu"
        | "aarch64-linux"
        | "aarch64"
        | "arm64" => "aarch64-unknown-linux-gnu",
        "aarch64-apple-darwin" | "arm64-apple-darwin" | "aarch64-macos" | "arm64-macos" => {
            "aarch64-apple-darwin"
        }
        "aarch64-pc-windows-msvc" | "aarch64-windows" => "aarch64-pc-windows-msvc",
        "riscv64gc-unknown-linux-gnu"
        | "riscv64-unknown-linux-gnu"
        | "riscv64gc-unknown-linux-musl"
        | "riscv64-linux-gnu"
        | "riscv64-linux"
        | "riscv64gc"
        | "riscv64" => "riscv64gc-unknown-linux-gnu",
        other => {
            return Err(format!(
                "unsupported target '{other}'; supported targets: native, x86_64-unknown-linux-gnu, \
                 x86_64-pc-windows-msvc, x86_64-apple-darwin, aarch64-unknown-linux-gnu, \
                 aarch64-apple-darwin, aarch64-pc-windows-msvc, riscv64gc-unknown-linux-gnu, \
                 riscv64-unknown-linux-gnu, wasm32-wasip2"
            ));
        }
    };
    #[cfg(feature = "mlir")]
    if let Ok(ct) = avocet_codegen_mlir::CompileTarget::parse(raw)
        && ct.is_host()
    {
        return Ok(None);
    }
    Ok(Some(canonical.to_string()))
}

fn run_build(
    path: &Path,
    opts: &BuildOptions,
    release: bool,
    gpu: GpuBuild,
    emit_llvm_ir: Option<&Path>,
    error_format: ErrorFormat,
) -> ExitCode {
    let mir = match compile_to_mir_or_emit(path, error_format) {
        Ok(m) => m,
        Err(code) => return code,
    };

    let build = build_source_with_profile(path, &mir, opts, release, gpu, emit_llvm_ir);
    match build {
        Ok((report, release_note)) => {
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

#[derive(Copy, Clone)]
struct GpuBuild {
    fat: bool,
    strict_gpu: bool,
}

impl GpuBuild {
    fn enabled(self) -> bool {
        self.fat || self.strict_gpu
    }

    fn package(
        self,
        programs: &[(&str, &avocet_mir::MirProgram)],
    ) -> Result<avocet_hal::FatBinary, String> {
        #[cfg(feature = "mlir")]
        {
            avocet_codegen_mlir::emit_fat_binary(programs, self.strict_gpu)
        }
        #[cfg(not(feature = "mlir"))]
        {
            let _ = programs;
            Err("GPU fat builds require the CLI's mlir feature".into())
        }
    }

    fn build_source(
        self,
        path: &Path,
        mir: &avocet_mir::MirProgram,
        opts: &BuildOptions,
    ) -> Result<avocet_codegen_cranelift::BuildReport, String> {
        if !self.enabled() {
            return avocet_codegen_cranelift::build_executable(mir, opts);
        }
        let name = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("avocet");
        let package = self.package(&[(name, mir)])?;
        avocet_codegen_cranelift::build_fat_executable(mir, opts, &package)
    }

    fn build_project(
        self,
        modules: &[(String, &avocet_mir::MirProgram)],
        entry: &str,
        opts: &BuildOptions,
    ) -> Result<avocet_codegen_cranelift::BuildReport, String> {
        if !self.enabled() {
            return avocet_codegen_cranelift::build_project_executable(modules, entry, opts);
        }
        let programs: Vec<_> = modules
            .iter()
            .map(|(name, mir)| (name.as_str(), *mir))
            .collect();
        let package = self.package(&programs)?;
        avocet_codegen_cranelift::build_fat_project_executable(modules, entry, opts, &package)
    }
}

type ProfileBuild = Result<(avocet_codegen_cranelift::BuildReport, String), String>;

fn build_source_with_profile(
    path: &Path,
    mir: &avocet_mir::MirProgram,
    opts: &BuildOptions,
    release: bool,
    gpu: GpuBuild,
    emit_llvm_ir: Option<&Path>,
) -> ProfileBuild {
    build_with_profile(
        path,
        mir,
        opts,
        release,
        emit_llvm_ir,
        gpu.enabled()
            .then_some("GPU fat builds use the Cranelift host wrapper"),
        || gpu.build_source(path, mir, opts),
    )
}

fn build_project_with_profile(
    (path, mir, entry): (&Path, &avocet_mir::MirProgram, &str),
    modules: &[(String, &avocet_mir::MirProgram)],
    opts: &BuildOptions,
    release: bool,
    gpu: GpuBuild,
    emit_llvm_ir: Option<&Path>,
) -> ProfileBuild {
    let restriction = if modules.len() != 1 {
        Some("multi-module linking uses the Cranelift module ABI")
    } else if gpu.enabled() {
        Some("GPU fat builds use the Cranelift host wrapper")
    } else {
        None
    };
    build_with_profile(path, mir, opts, release, emit_llvm_ir, restriction, || {
        gpu.build_project(modules, entry, opts)
    })
}

#[cfg(feature = "mlir")]
fn build_with_profile(
    path: &Path,
    mir: &avocet_mir::MirProgram,
    build: &BuildOptions,
    release: bool,
    emit_llvm_ir: Option<&Path>,
    restriction: Option<&str>,
    fallback: impl FnOnce() -> Result<avocet_codegen_cranelift::BuildReport, String>,
) -> ProfileBuild {
    use avocet_codegen_mlir as llvm;
    use std::time::Instant;

    if !release && emit_llvm_ir.is_none() {
        return Ok((fallback()?, String::new()));
    }
    let mod_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("avocet_release")
        .to_string();
    let opts = avocet_codegen_mlir::MlirLowerOptions {
        module_name: mod_name,
        include_tests: false,
    };
    let analysis = match build.target_triple.as_deref() {
        Some(spec) => {
            let ct = avocet_codegen_mlir::CompileTarget::parse(spec)?;
            avocet_codegen_mlir::emit_llvm_for_target(mir, &opts, ct)
        }
        None => avocet_codegen_mlir::emit_llvm_release(mir, &opts),
    };
    let rel = match analysis {
        Ok(report) => report,
        Err(err) if emit_llvm_ir.is_none() => {
            eprintln!("warning: LLVM Release unavailable: {err}; falling back to Cranelift");
            return Ok((fallback()?, " [Cranelift fallback]".into()));
        }
        Err(err) => return Err(err),
    };
    let summary = format!(
        " [MLIR->LLVM: noalias={}, bce={}/{}, assumes={}, inline={}, folded={}]",
        rel.llvm.noalias_stats.total_noalias_params,
        rel.contract_opt.eliminated_bounds_checks,
        rel.contract_opt.total_bounds_checks,
        rel.llvm.assume_intrinsics,
        rel.hot_opt.alwaysinline_fns + rel.hot_opt.inlinehint_fns,
        rel.hot_opt.folded_arith_ops,
    );
    let write_ir = |ir: &str| -> Result<(), String> {
        if let Some(path) = emit_llvm_ir {
            fs::write(path, ir)
                .map_err(|err| format!("failed to write LLVM IR '{}': {err}", path.display()))?;
        }
        Ok(())
    };
    if release {
        let library_object = (build.emit_object_only
            && !mir.functions.iter().any(|f| f.sig.name == "main"))
        .then_some("library objects use the Cranelift object ABI");
        let selection = restriction
            .or(library_object)
            .or(build
                .target_triple
                .as_ref()
                .map(|_| "explicit native targets use Cranelift"))
            .map_or_else(
                || llvm::prepare_native_release(mir, &opts),
                |reason| Err(reason.into()),
            )
            .and_then(|prepared| {
                llvm::find_llvm_o3_compiler()
                    .map(|tool| (prepared, tool))
                    .ok_or_else(|| "LLVM compiler unavailable (clang or llc)".into())
            });
        match selection {
            Ok(((module, checks), tool)) => {
                let report =
                    avocet_codegen_cranelift::build_host_object(mir, build, |emit_c_main| {
                        let start = Instant::now();
                        let ir =
                            llvm::native_release_ir(&module, !build.emit_object_only, emit_c_main)?;
                        write_ir(&ir)?;
                        let object = llvm::compile_llvm_ir_with(&tool, &ir)?;
                        Ok((object, start.elapsed().as_secs_f64() * 1000.0))
                    })?;
                return Ok((
                    report,
                    format!(
                        "{summary} [LLVM -O3: {tool}, cfg-bce={}/{}]",
                        checks.eliminated_bounds_checks, checks.total_bounds_checks
                    ),
                ));
            }
            Err(reason) => {
                eprintln!("warning: LLVM Release unavailable: {reason}; falling back to Cranelift")
            }
        }
    }
    write_ir(&rel.llvm.llvm_ir)?;
    let summary = if release {
        format!("{summary} [Cranelift fallback]")
    } else {
        summary
    };
    Ok((fallback()?, summary))
}

#[cfg(not(feature = "mlir"))]
fn build_with_profile(
    _path: &Path,
    _mir: &avocet_mir::MirProgram,
    _build: &BuildOptions,
    release: bool,
    emit_llvm_ir: Option<&Path>,
    _restriction: Option<&str>,
    fallback: impl FnOnce() -> Result<avocet_codegen_cranelift::BuildReport, String>,
) -> ProfileBuild {
    if emit_llvm_ir.is_some() {
        return Err("emitting LLVM IR requires the CLI's mlir feature".into());
    }
    let summary = if release {
        eprintln!(
            "warning: LLVM Release unavailable: CLI built without the mlir feature; falling back to Cranelift"
        );
        " [Cranelift fallback]"
    } else {
        ""
    };
    Ok((fallback()?, summary.into()))
}

fn run_aot(
    path: &Path,
    release: bool,
    gpu: GpuBuild,
    error_format: ErrorFormat,
    args: &[String],
) -> ExitCode {
    let mir = match compile_to_mir_or_emit(path, error_format) {
        Ok(m) => m,
        Err(code) => return code,
    };

    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let tmp_exe = std::env::temp_dir().join(format!("avocet_run_{pid}_{seq}{ext}"));

    let opts = BuildOptions {
        output_path: tmp_exe.clone(),
        emit_object_only: false,
        target_triple: None,
        ffi: ffi_link_options(),
    };

    if let Err(err) = build_source_with_profile(path, &mir, &opts, release, gpu, None) {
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
    path: &Path,
    output: Option<&Path>,
    pretty: bool,
    lower_scf: bool,
    lower_linalg: bool,
    simd: Option<&str>,
    wasm: bool,
    target: Option<&str>,
    emit_wit: bool,
    emit_llvm_dialect: bool,
    emit_llvm: bool,
    gpu: &GpuEmitOptions,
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
    let hir = lower_hir(&source, &parsed.program);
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

    let simd_target = match simd {
        Some(spec) => match avocet_codegen_mlir::SimdTarget::parse(spec) {
            Ok(t) => Some(t),
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::from(2);
            }
        },
        None => None,
    };

    let text = if gpu.enabled() {
        match run_gpu_pipeline(&mir.program, &opts, mode, gpu, path) {
            Ok(t) => t,
            Err(code) => return code,
        }
    } else if emit_wit {
        match avocet_codegen_mlir::generate_wit(
            &mir.program,
            &avocet_codegen_mlir::WitOptions::for_module(&opts.module_name),
        ) {
            Ok(w) => w.wit_text,
            Err(err) => {
                eprintln!("error: WIT generation failed: {err}");
                return ExitCode::from(1);
            }
        }
    } else if wasm {
        match avocet_codegen_mlir::emit_wasm_component(&mir.program, &opts) {
            Ok(rep) => {
                if emit_llvm {
                    rep.llvm_ir
                } else {
                    rep.module.print(mode)
                }
            }
            Err(err) => {
                eprintln!("error: WASM MLIR lowering failed: {err}");
                return ExitCode::from(1);
            }
        }
    } else if let Some(target_spec) = target {
        let ct = match avocet_codegen_mlir::CompileTarget::parse(target_spec) {
            Ok(t) => t,
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::from(2);
            }
        };
        match avocet_codegen_mlir::emit_llvm_for_target(&mir.program, &opts, ct) {
            Ok(rel) => {
                if emit_llvm {
                    rel.llvm.llvm_ir
                } else if emit_llvm_dialect {
                    rel.llvm.llvm_dialect_mlir
                } else {
                    rel.module.print(mode)
                }
            }
            Err(err) => {
                eprintln!(
                    "error: cross-target MLIR/LLVM lowering failed for '{target_spec}': {err}"
                );
                return ExitCode::from(1);
            }
        }
    } else if emit_llvm || emit_llvm_dialect {
        let rel_res = match simd_target {
            Some(target) => {
                avocet_codegen_mlir::emit_simd_llvm_release(&mir.program, &opts, target)
            }
            None => avocet_codegen_mlir::emit_llvm_release(&mir.program, &opts),
        };
        match rel_res {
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
    } else if let Some(target) = simd_target {
        match avocet_codegen_mlir::emit_simd_mlir(&mir.program, &opts, target, mode) {
            Ok((m, t, _, _)) => {
                if verify_opt && let Err(err) = avocet_codegen_mlir::verify_mlir_module_full(&m) {
                    eprintln!("error: mlir-opt verification failed: {err}");
                    return ExitCode::from(1);
                }
                t
            }
            Err(err) => {
                eprintln!("error: MLIR SIMD lowering/verification failed: {err}");
                return ExitCode::from(1);
            }
        }
    } else if lower_linalg {
        match avocet_codegen_mlir::emit_linalg_mlir(&mir.program, &opts, mode) {
            Ok((m, t, _, _)) => {
                if verify_opt && let Err(err) = avocet_codegen_mlir::verify_mlir_module_full(&m) {
                    eprintln!("error: mlir-opt verification failed: {err}");
                    return ExitCode::from(1);
                }
                t
            }
            Err(err) => {
                eprintln!("error: MLIR linalg lowering/verification failed: {err}");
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
    _path: &Path,
    _output: Option<&Path>,
    _pretty: bool,
    _lower_scf: bool,
    _lower_linalg: bool,
    _simd: Option<&str>,
    _wasm: bool,
    _target: Option<&str>,
    _emit_wit: bool,
    _emit_llvm_dialect: bool,
    _emit_llvm: bool,
    _gpu: &GpuEmitOptions,
    _verify_opt: bool,
    _error_format: ErrorFormat,
) -> ExitCode {
    eprintln!(
        "error: MLIR backend is disabled in this build; rebuild with `cargo build -p avocet-cli --features mlir`."
    );
    ExitCode::from(2)
}

/// `avocet emit-mlir` GPU outputs (Week 44).
struct GpuEmitOptions {
    gpu: bool,
    ptx: Option<PathBuf>,
    nvvm: Option<PathBuf>,
    spirv: Option<PathBuf>,
    msl: Option<PathBuf>,
}

impl GpuEmitOptions {
    #[cfg_attr(not(feature = "mlir"), allow(dead_code))]
    fn enabled(&self) -> bool {
        self.gpu
            || self.ptx.is_some()
            || self.nvvm.is_some()
            || self.spirv.is_some()
            || self.msl.is_some()
    }
}

/// Runs the GPU outlining pipeline, writes the requested device files, reports outlining
/// decisions on stderr, and returns the host + device MLIR text.
#[cfg(feature = "mlir")]
fn run_gpu_pipeline(
    program: &avocet_mir::MirProgram,
    opts: &avocet_codegen_mlir::MlirLowerOptions,
    mode: avocet_codegen_mlir::MlirPrintMode,
    gpu: &GpuEmitOptions,
    source_path: &Path,
) -> Result<String, ExitCode> {
    let rep = avocet_codegen_mlir::emit_gpu_kernels(program, opts, mode).map_err(|err| {
        eprintln!("error: GPU kernel outlining failed: {err}");
        ExitCode::from(1)
    })?;
    let write = |p: &Path, bytes: &[u8]| {
        fs::write(p, bytes).map_err(|err| {
            eprintln!("error: failed to write '{}': {err}", p.display());
            ExitCode::from(2)
        })
    };
    if let Some(p) = &gpu.ptx {
        write(p, rep.ptx.as_bytes())?;
    }
    if let Some(p) = &gpu.nvvm {
        write(p, rep.nvvm_ir.as_bytes())?;
    }
    if let Some(p) = &gpu.msl {
        write(p, rep.msl.as_bytes())?;
    }
    if let Some(p) = &gpu.spirv {
        if rep.spirv.len() == 1 {
            write(p, &rep.spirv[0].to_bytes())?;
        } else {
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("kernels")
                .to_string();
            for bin in &rep.spirv {
                write(
                    &p.with_file_name(format!("{stem}.{}.spv", bin.kernel)),
                    &bin.to_bytes(),
                )?;
            }
        }
    }
    eprintln!(
        "gpu: {} kernel(s) outlined from {} into gpu.module @{}",
        rep.outline.outlined,
        source_path.display(),
        avocet_codegen_mlir::GPU_MODULE_NAME
    );
    for k in &rep.gpu.kernels {
        eprintln!("  {} <- {} in '{}'", k.name, k.source, k.host_func);
    }
    for s in &rep.outline.skipped {
        eprintln!(
            "  cpu fallback: {} in '{}': {}",
            s.source, s.host_func, s.reason
        );
    }
    for (k, reason) in &rep.msl_skipped {
        eprintln!("  no Metal source for {k}: {reason}");
    }
    Ok(rep.mlir)
}
