//! Cross-platform native linker integration for `avocet build` / `avocet run` (Week 23).
//!
//! Links Cranelift `cranelift-object` `.o`/`.obj` artifacts statically with `avocet-rt`
//! into standalone native executables on Linux, macOS, and Windows.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

use avocet_mir::MirProgram;

use crate::aot::{ObjectOptions, compile_module_object, compile_to_object};
use crate::jit::jit_ffi::FfiLinkOptions;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configuration for building a native executable or relocatable object file.
#[derive(Clone, Debug)]
pub struct BuildOptions {
    /// Destination path for the resulting executable (or `.o`/`.obj` when `emit_object_only`).
    pub output_path: PathBuf,
    /// When `true`, writes the native `.o`/`.obj` object file without invoking the linker.
    pub emit_object_only: bool,
    /// Optional explicit Cranelift target triple for cross-compilation (`aarch64-unknown-linux-gnu`,
    /// `riscv64gc-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, ...).
    pub target_triple: Option<String>,
    /// Native libraries / search paths for `use c` imports (RFC-0004, Week 42).
    pub ffi: FfiLinkOptions,
}

/// Resolved `-l` libraries and `-L` directories handed to the system linker.
#[derive(Clone, Debug, Default)]
struct NativeLibs {
    libs: Vec<String>,
    dirs: Vec<PathBuf>,
}

impl NativeLibs {
    fn for_programs<'a>(
        opts: &BuildOptions,
        mirs: impl IntoIterator<Item = &'a MirProgram>,
    ) -> Self {
        let mut libs: Vec<String> = Vec::new();
        for mir in mirs {
            for lib in opts.ffi.libraries_for(mir) {
                if !libs.contains(&lib) {
                    libs.push(lib);
                }
            }
        }
        Self {
            libs,
            dirs: opts.ffi.lib_dirs.clone(),
        }
    }

    /// `-L dir -l lib` arguments for a `cc`-style driver.
    fn cc_args(&self) -> Vec<String> {
        let mut args: Vec<String> = self
            .dirs
            .iter()
            .map(|d| format!("-L{}", d.display()))
            .collect();
        args.extend(self.libs.iter().map(|l| format!("-l{l}")));
        args
    }
}

/// Summary of a completed AOT build.
#[derive(Clone, Debug)]
pub struct BuildReport {
    pub output_path: PathBuf,
    pub object_bytes: usize,
    pub compile_ms: f64,
    pub link_ms: f64,
    pub total_ms: f64,
    pub linker_used: String,
}

/// Discovered `avocet-rt` library artifacts on disk.
#[derive(Clone, Debug)]
struct RtArtifacts {
    rlib: Option<PathBuf>,
    staticlib: Option<PathBuf>,
    /// `-L dependency=` directories holding the rlibs `avocet-rt` depends on.
    dep_dirs: Vec<PathBuf>,
}

/// Compiles `mir` via `cranelift-object` and (unless `emit_object_only`) statically links it
/// with `avocet-rt` into a standalone native executable.
pub(crate) fn build_native(
    mir: &MirProgram,
    opts: &BuildOptions,
    fat: Option<&avocet_hal::FatBinary>,
) -> Result<BuildReport, String> {
    let total_start = Instant::now();
    if !opts.emit_object_only
        && let Some(triple) = opts.target_triple.as_deref()
    {
        create_output_dir(&opts.output_path)?;
        return build_cross_native(mir, triple, opts, fat, total_start);
    }
    build_host_object(mir, opts, |emit_c_main| {
        let obj = compile_to_object(
            mir,
            &ObjectOptions {
                module_name: opts
                    .output_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("avocet_aot")
                    .to_string(),
                require_main: !opts.emit_object_only,
                emit_c_main,
                target_triple: opts.target_triple.clone(),
            },
            fat,
        )?;
        Ok((obj.bytes, obj.compile_ms))
    })
}

/// Writes or links an object produced by a host backend. The callback emits a C main
/// only when the system linker uses the runtime static library directly.
pub fn build_host_object(
    mir: &MirProgram,
    opts: &BuildOptions,
    compile: impl FnOnce(bool) -> Result<(Vec<u8>, f64), String>,
) -> Result<BuildReport, String> {
    let total_start = Instant::now();
    create_output_dir(&opts.output_path)?;

    if opts.emit_object_only {
        let (object, compile_ms) = compile(false)?;
        fs::write(&opts.output_path, &object).map_err(|e| {
            format!(
                "failed to write object file '{}': {e}",
                opts.output_path.display()
            )
        })?;
        let target_label = opts.target_triple.as_deref().unwrap_or("host");
        return Ok(BuildReport {
            output_path: opts.output_path.clone(),
            object_bytes: object.len(),
            compile_ms,
            link_ms: 0.0,
            total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
            linker_used: format!("none (--emit-obj, target={target_label})"),
        });
    }

    if opts.target_triple.is_some() {
        return Err("host object linker requires the host target".into());
    }

    let native = NativeLibs::for_programs(opts, [mir]);
    let rt = find_rt_artifacts()?;
    let prefer_direct_cc = cfg!(unix) && rt.staticlib.is_some() && has_cc_linker();

    let (object, compile_ms) = compile(prefer_direct_cc)?;

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let obj_ext = if cfg!(windows) { "obj" } else { "o" };
    let tmp_obj = std::env::temp_dir().join(format!("avocet_aot_{pid}_{seq}.{obj_ext}"));
    fs::write(&tmp_obj, &object).map_err(|e| {
        format!(
            "failed to write temporary object '{}': {e}",
            tmp_obj.display()
        )
    })?;

    let link_start = Instant::now();
    let obj_paths = [tmp_obj.clone()];
    let link_result = if prefer_direct_cc {
        let staticlib = rt.staticlib.as_ref().expect("checked is_some above");
        link_with_cc(&obj_paths, staticlib, &native, &opts.output_path)
            .map(|()| "cc (staticlib)".to_string())
    } else if let Some(rlib) = &rt.rlib {
        link_with_rustc(&obj_paths, rlib, &rt.dep_dirs, &native, &opts.output_path)
            .map(|()| "rustc (native linker + avocet-rt)".to_string())
    } else {
        Err(
            "could not locate `libavocet_rt.rlib` or `libavocet_rt.a`; build `avocet-rt` first (`cargo build -p avocet-rt`) or set AVOCET_RT_DIR"
                .to_string(),
        )
    };
    let _ = fs::remove_file(&tmp_obj);
    let linker_used = link_result?;
    let link_ms = link_start.elapsed().as_secs_f64() * 1000.0;

    Ok(BuildReport {
        output_path: opts.output_path.clone(),
        object_bytes: object.len(),
        compile_ms,
        link_ms,
        total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
        linker_used,
    })
}

fn create_output_dir(output: &Path) -> Result<(), String> {
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create output directory '{}': {e}",
                parent.display()
            )
        })?;
    }
    Ok(())
}

/// Compiles a multi-module/multi-package project into per-module relocatable `.o`/`.obj` files
/// and statically links all of them together with `avocet-rt` into a single native executable.
pub(crate) fn build_project_native(
    modules: &[(String, &MirProgram)],
    entry_module: &str,
    opts: &BuildOptions,
    fat: Option<&avocet_hal::FatBinary>,
) -> Result<BuildReport, String> {
    let total_start = Instant::now();

    if let Some(parent) = opts.output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create output directory '{}': {e}",
                parent.display()
            )
        })?;
    }

    if !modules.iter().any(|(name, _)| name == entry_module) {
        return Err(format!(
            "entry module '{entry_module}' not found in project build graph"
        ));
    }

    let native = NativeLibs::for_programs(opts, modules.iter().map(|(_, m)| *m));
    let rt = find_rt_artifacts()?;
    let prefer_direct_cc = cfg!(unix) && rt.staticlib.is_some() && has_cc_linker();
    let base_name = opts
        .output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("avocet_pkg")
        .to_string();

    let pid = std::process::id();
    let obj_ext = if cfg!(windows) { "obj" } else { "o" };
    let mut tmp_objs: Vec<PathBuf> = Vec::with_capacity(modules.len());
    let mut total_obj_bytes = 0usize;
    let mut total_compile_ms = 0.0f64;

    // Modules arrive dependencies first, so each sees the native exports of what it imports.
    let mut native_exports = std::collections::HashMap::new();
    for (mod_name, mir) in modules {
        let is_entry = mod_name == entry_module;
        let obj = compile_module_object(
            mod_name,
            mir,
            modules,
            is_entry,
            &ObjectOptions {
                module_name: base_name.clone(),
                require_main: is_entry && !opts.emit_object_only,
                emit_c_main: is_entry && prefer_direct_cc,
                target_triple: opts.target_triple.clone(),
            },
            fat,
            &native_exports,
        )?;
        native_exports.extend(obj.native_exports.clone());
        total_obj_bytes += obj.bytes.len();
        total_compile_ms += obj.compile_ms;

        if opts.emit_object_only {
            if is_entry {
                fs::write(&opts.output_path, &obj.bytes).map_err(|e| {
                    format!(
                        "failed to write object file '{}': {e}",
                        opts.output_path.display()
                    )
                })?;
            }
            continue;
        }

        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let safe_mod = mod_name.replace(['.', '-'], "_");
        let tmp_obj =
            std::env::temp_dir().join(format!("avocet_pkg_{safe_mod}_{pid}_{seq}.{obj_ext}"));
        fs::write(&tmp_obj, &obj.bytes).map_err(|e| {
            format!(
                "failed to write temporary object '{}': {e}",
                tmp_obj.display()
            )
        })?;
        tmp_objs.push(tmp_obj);
    }

    if opts.emit_object_only {
        return Ok(BuildReport {
            output_path: opts.output_path.clone(),
            object_bytes: total_obj_bytes,
            compile_ms: total_compile_ms,
            link_ms: 0.0,
            total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
            linker_used: "none (--emit-obj)".to_string(),
        });
    }

    let link_start = Instant::now();
    let link_result = if prefer_direct_cc {
        let staticlib = rt.staticlib.as_ref().expect("checked is_some above");
        link_with_cc(&tmp_objs, staticlib, &native, &opts.output_path)
            .map(|()| "cc (staticlib)".to_string())
    } else if let Some(rlib) = &rt.rlib {
        link_with_rustc(&tmp_objs, rlib, &rt.dep_dirs, &native, &opts.output_path)
            .map(|()| "rustc (native linker + avocet-rt)".to_string())
    } else {
        Err(
            "could not locate `libavocet_rt.rlib` or `libavocet_rt.a`; build `avocet-rt` first (`cargo build -p avocet-rt`) or set AVOCET_RT_DIR"
                .to_string(),
        )
    };
    for obj in &tmp_objs {
        let _ = fs::remove_file(obj);
    }
    let linker_used = link_result?;
    let link_ms = link_start.elapsed().as_secs_f64() * 1000.0;

    Ok(BuildReport {
        output_path: opts.output_path.clone(),
        object_bytes: total_obj_bytes,
        compile_ms: total_compile_ms,
        link_ms,
        total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
        linker_used,
    })
}

fn host_cc() -> std::ffi::OsString {
    std::env::var_os("AVOCET_CC").unwrap_or_else(|| "cc".into())
}

fn has_cc_linker() -> bool {
    Command::new(host_cc())
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn link_with_cc(
    obj_paths: &[PathBuf],
    staticlib: &Path,
    native: &NativeLibs,
    output_path: &Path,
) -> Result<(), String> {
    let cc = host_cc();
    let mut cmd = Command::new(&cc);
    for obj in obj_paths {
        cmd.arg(obj);
    }
    cmd.arg(staticlib).arg("-o").arg(output_path);
    cmd.args(native.cc_args());
    if cfg!(target_os = "macos") {
        cmd.args(["-lpthread", "-lm", "-liconv"]);
    } else {
        cmd.args(["-lpthread", "-ldl", "-lm"]);
    }
    let out = cmd.output().map_err(|e| {
        format!(
            "failed to invoke system linker '{}': {e}",
            cc.to_string_lossy()
        )
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "system linker '{}' failed:\n{stderr}",
            cc.to_string_lossy()
        ));
    }
    Ok(())
}

fn link_with_rustc(
    obj_paths: &[PathBuf],
    rlib_path: &Path,
    dep_dirs: &[PathBuf],
    native: &NativeLibs,
    output_path: &Path,
) -> Result<(), String> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let shim_path = std::env::temp_dir().join(format!("avocet_entry_{pid}_{seq}.rs"));
    let shim_src = r#"unsafe extern "C" {
    fn avocet_user_main() -> i64;
}

fn main() {
    avocet_rt::force_link();
    let code = unsafe { avocet_user_main() };
    if code != 0 {
        std::process::exit(code as i32);
    }
}
"#;
    fs::write(&shim_path, shim_src).map_err(|e| {
        format!(
            "failed to write AOT entry shim '{}': {e}",
            shim_path.display()
        )
    })?;

    let mut cmd = Command::new("rustc");
    cmd.arg("--edition")
        .arg("2024")
        .arg("--crate-type")
        .arg("bin")
        .arg("-C")
        .arg("debuginfo=0")
        .arg("--extern")
        .arg(format!("avocet_rt={}", rlib_path.display()));
    for obj in obj_paths {
        cmd.arg("-C").arg(format!("link-arg={}", obj.display()));
    }
    // Cargo's newer build-dir layout gives every unit its own directory; passing them
    // through an argument file keeps the command under the Windows length limit.
    let argfile_path = std::env::temp_dir().join(format!("avocet_link_{pid}_{seq}.args"));
    let argfile: String = dep_dirs
        .iter()
        .map(|deps| format!("-L\ndependency={}\n", deps.display()))
        .collect();
    fs::write(&argfile_path, argfile).map_err(|e| {
        format!(
            "failed to write linker argument file '{}': {e}",
            argfile_path.display()
        )
    })?;
    cmd.arg(format!("@{}", argfile_path.display()));
    // `use c` libraries (RFC-0004): `-l sqlite3` → `sqlite3.lib` (MSVC) / `-lsqlite3`.
    for dir in &native.dirs {
        cmd.arg("-L").arg(format!("native={}", dir.display()));
    }
    for lib in &native.libs {
        cmd.arg("-l").arg(lib);
    }
    cmd.arg("-o").arg(output_path).arg(&shim_path);

    let out = cmd
        .output()
        .map_err(|e| format!("failed to invoke linker driver 'rustc': {e}"))?;
    let _ = fs::remove_file(&shim_path);
    let _ = fs::remove_file(&argfile_path);

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("linker driver failed:\n{stderr}"));
    }
    Ok(())
}

fn find_rt_artifacts() -> Result<RtArtifacts, String> {
    let mut search_dirs: Vec<PathBuf> = Vec::new();

    if let Ok(custom) = std::env::var("AVOCET_RT_DIR") {
        let p = PathBuf::from(custom);
        let runtime = scan_rt_artifacts(&[p.clone(), p.join("deps")]);
        if runtime.rlib.is_some() || (cfg!(unix) && runtime.staticlib.is_some()) {
            return Ok(runtime);
        }
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let packaged = scan_rt_artifacts(&[dir.join("avocet-runtime")]);
        if packaged.rlib.is_some() || (cfg!(unix) && packaged.staticlib.is_some()) {
            return Ok(packaged);
        }
        search_dirs.push(dir.to_path_buf());
        search_dirs.push(dir.join("deps"));
        if let Some(parent) = dir.parent() {
            search_dirs.push(parent.to_path_buf());
            search_dirs.push(parent.join("deps"));
        }
    }

    if let Ok(target_dir) = std::env::var("CARGO_TARGET_DIR") {
        let base = PathBuf::from(target_dir);
        for profile in ["debug", "release"] {
            search_dirs.push(base.join(profile));
            search_dirs.push(base.join(profile).join("deps"));
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors().take(4) {
            let target = ancestor.join("target");
            if target.is_dir() {
                for profile in ["debug", "release"] {
                    search_dirs.push(target.join(profile));
                    search_dirs.push(target.join(profile).join("deps"));
                }
            }
        }
    }

    Ok(scan_rt_artifacts(&search_dirs))
}

/// The per-unit output directories (`<profile>/build/<crate>/<hash>/out`) that newer Cargo
/// releases use instead of `<profile>/deps`.
fn unit_out_dirs(profile: &Path, krate: Option<&str>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let Ok(crates) = fs::read_dir(profile.join("build")) else {
        return dirs;
    };
    for krate_dir in crates.flatten() {
        if krate.is_some_and(|k| krate_dir.file_name() != k) {
            continue;
        }
        let Ok(units) = fs::read_dir(krate_dir.path()) else {
            continue;
        };
        for unit in units.flatten() {
            let out = unit.path().join("out");
            if out.is_dir() {
                dirs.push(out);
            }
        }
    }
    dirs
}

fn scan_rt_artifacts(search_dirs: &[PathBuf]) -> RtArtifacts {
    let search_dirs: Vec<PathBuf> = search_dirs
        .iter()
        .flat_map(|dir| {
            let mut dirs = vec![dir.clone()];
            dirs.extend(unit_out_dirs(dir, Some("avocet-rt")));
            dirs
        })
        .collect();
    let mut rlib: Option<(PathBuf, SystemTime)> = None;
    let mut staticlib: Option<(PathBuf, SystemTime)> = None;
    let host_archive = if cfg!(target_env = "msvc") {
        "avocet_rt.lib"
    } else {
        "libavocet_rt.a"
    };

    for dir in &search_dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let mtime = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);

            if (name == "libavocet_rt.rlib"
                || (name.starts_with("libavocet_rt-") && name.ends_with(".rlib")))
                && rlib.as_ref().is_none_or(|(_, t)| mtime >= *t)
            {
                rlib = Some((path.clone(), mtime));
            } else if (name == host_archive
                || (cfg!(unix) && name.starts_with("libavocet_rt-") && name.ends_with(".a")))
                && staticlib.as_ref().is_none_or(|(_, t)| mtime >= *t)
            {
                staticlib = Some((path.clone(), mtime));
            }
        }
    }

    let mut dep_dirs = Vec::new();
    if let Some(dir) = rlib.as_ref().and_then(|(p, _)| p.parent()) {
        // `<profile>/deps/x.rlib`, `<profile>/x.rlib`, or `<profile>/build/<crate>/<hash>/out/x.rlib`.
        let profile = if dir.file_name().is_some_and(|n| n == "out") {
            dir.ancestors().nth(4)
        } else if dir.file_name().is_some_and(|n| n == "deps") {
            dir.parent()
        } else {
            Some(dir)
        };
        let deps = dir.join("deps");
        dep_dirs.push(if deps.is_dir() {
            deps
        } else {
            dir.to_path_buf()
        });
        if let Some(profile) = profile {
            dep_dirs.extend(unit_out_dirs(profile, None));
        }
    }

    RtArtifacts {
        rlib: rlib.map(|(p, _)| p),
        staticlib: staticlib.map(|(p, _)| p),
        dep_dirs,
    }
}

/// Cross-compiles `mir` for a foreign target triple (`aarch64-unknown-linux-gnu`,
/// `riscv64gc-unknown-linux-gnu`, etc.) and links it into a standalone target executable
/// when the target cross-linker (`aarch64-linux-gnu-gcc` / `riscv64-linux-gnu-gcc`) and
/// cross-built `avocet-rt` staticlib are available on the host/CI.
fn build_cross_native(
    mir: &MirProgram,
    triple: &str,
    opts: &BuildOptions,
    fat: Option<&avocet_hal::FatBinary>,
    total_start: Instant,
) -> Result<BuildReport, String> {
    let cross_cc = if triple.starts_with("aarch64") && triple.contains("linux") {
        Some("aarch64-linux-gnu-gcc")
    } else if triple.starts_with("riscv64") && triple.contains("linux") {
        Some("riscv64-linux-gnu-gcc")
    } else if triple.starts_with("x86_64") && triple.contains("linux") {
        Some("x86_64-linux-gnu-gcc")
    } else {
        None
    };

    let obj = compile_to_object(
        mir,
        &ObjectOptions {
            module_name: opts
                .output_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("avocet_cross")
                .to_string(),
            require_main: true,
            emit_c_main: true,
            target_triple: Some(triple.to_string()),
        },
        fat,
    )?;

    let Some(cc_bin) = cross_cc.filter(|cc| {
        Command::new(cc)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }) else {
        return Err(format!(
            "compiled {} bytes of '{triple}' machine code, but cross-linker '{}' is not installed on PATH; \
             pass `--emit-obj` to emit the relocatable target object file directly",
            obj.bytes.len(),
            cross_cc.unwrap_or("target-cc")
        ));
    };

    let rt_staticlib = find_cross_rt_staticlib(triple).ok_or_else(|| {
        format!(
            "could not locate cross-compiled `libavocet_rt.a` for '{triple}'; \
             build it via `cargo build -p avocet-rt --target {triple}` or pass `--emit-obj`"
        )
    })?;

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_obj = std::env::temp_dir().join(format!("avocet_cross_{pid}_{seq}.o"));
    fs::write(&tmp_obj, &obj.bytes).map_err(|e| {
        format!(
            "failed to write temporary cross object '{}': {e}",
            tmp_obj.display()
        )
    })?;

    let link_start = Instant::now();
    let mut cmd = Command::new(cc_bin);
    cmd.arg(&tmp_obj)
        .arg(&rt_staticlib)
        .arg("-o")
        .arg(&opts.output_path)
        .args(NativeLibs::for_programs(opts, [mir]).cc_args())
        .args(["-lpthread", "-ldl", "-lm"]);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to execute cross-linker '{cc_bin}': {e}"))?;
    let _ = fs::remove_file(&tmp_obj);
    if !out.status.success() {
        return Err(format!(
            "cross-linker '{cc_bin}' failed for '{triple}':\n{}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }

    let link_ms = link_start.elapsed().as_secs_f64() * 1000.0;
    Ok(BuildReport {
        output_path: opts.output_path.clone(),
        object_bytes: obj.bytes.len(),
        compile_ms: obj.compile_ms,
        link_ms,
        total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
        linker_used: format!("{cc_bin} (cross staticlib, target={triple})"),
    })
}

fn find_cross_rt_staticlib(triple: &str) -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(explicit) = std::env::var("AVOCET_RT_DIR") {
        dirs.push(PathBuf::from(explicit));
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join("target").join(triple).join("release"));
        dirs.push(cwd.join("target").join(triple).join("debug"));
    }
    let manifest_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent);
    if let Some(root) = manifest_root {
        dirs.push(root.join("target").join(triple).join("release"));
        dirs.push(root.join("target").join(triple).join("debug"));
    }
    for dir in dirs {
        let cand = dir.join("libavocet_rt.a");
        if cand.exists() {
            return Some(cand);
        }
    }
    None
}
