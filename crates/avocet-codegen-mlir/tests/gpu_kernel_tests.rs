//! Week 44 — GPU kernel outlining (`gpu.module`) and the dual device backends:
//! `gpu → nvvm → PTX` and `gpu → spirv` (+ Metal Shading Language).
//!
//! Exit criterion (docs/milestone.md): the single `scale_add` source produces PTX and SPIR-V
//! binaries, and the `E5010` snapshot passes (`crates/avocet-mir/tests/kernel_safety_tests.rs`).
//!
//! SPIR-V is validated by naga (the wgpu project's validator). When an NVIDIA driver is present
//! (`nvcuda.dll` / `libcuda.so.1`), the PTX is JIT-compiled by the driver and every kernel is
//! launched on the GPU and compared bit-for-bit with the CPU result; otherwise that test skips.

#![allow(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use avocet_codegen_mlir::{
    GpuKernel, GpuPipelineReport, MlirLowerOptions, MlirPrintMode, SpirvKernelBinary,
    emit_gpu_kernels, validate_spirv,
};
use avocet_diag::SourceFile;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <root>/crates/avocet-codegen-mlir")
        .to_path_buf()
}

fn pipeline(rel: &str) -> GpuPipelineReport {
    let content = fs::read_to_string(workspace_root().join(rel)).unwrap();
    let source = SourceFile::new(rel, content);
    let parsed = avocet_parser::parse(&source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let hir = avocet_hir::lower_and_check(&source, &parsed.program);
    assert!(hir.diagnostics.is_empty(), "{:?}", hir.diagnostics);
    let mir = avocet_mir::lower_and_check(&source, &hir.program);
    assert!(mir.diagnostics.is_empty(), "{:?}", mir.diagnostics);
    let opts = MlirLowerOptions {
        module_name: Path::new(rel)
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        include_tests: false,
    };
    emit_gpu_kernels(&mir.program, &opts, MlirPrintMode::Generic).expect("GPU pipeline")
}

/// Parses and validates a SPIR-V binary with naga; returns the validated module.
fn naga_validate(bin: &SpirvKernelBinary) -> naga::Module {
    let bytes = bin.to_bytes();
    let module = naga::front::spv::parse_u8_slice(&bytes, &naga::front::spv::Options::default())
        .unwrap_or_else(|e| panic!("naga rejected SPIR-V for {}: {e:?}", bin.kernel));
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .unwrap_or_else(|e| panic!("naga validation failed for {}: {e:?}", bin.kernel));
    module
}

fn snapshot_settings() -> insta::Settings {
    let mut s = insta::Settings::clone_current();
    s.set_snapshot_path(workspace_root().join("tests/ui/snapshots"));
    s.set_prepend_module_to_snapshot(false);
    s
}

#[test]
fn scale_add_single_source_produces_ptx_and_spirv() {
    let rep = pipeline("docs/examples/gpu/scale_add.avo");
    assert_eq!(rep.outline.outlined, 1);
    assert_eq!(rep.outline.closures_removed, 1);
    let k = &rep.gpu.kernels[0];
    assert_eq!(k.name, "scale_add_kernel_0");
    assert_eq!(k.source, "std.par.zip_map");
    assert_eq!(k.captures.len(), 1, "alpha is the only capture");

    // Host side: the par_map became a launch and the closure object is gone.
    assert!(
        rep.mlir
            .contains("module @scale_add attributes {gpu.container_module}")
    );
    assert!(rep.mlir.contains("gpu.module @avocet_kernels"));
    assert!(rep.mlir.contains(
        "\"avocet.gpu.launch\"(%arg0, %arg1, %arg2) {kernel = \"avocet_kernels::scale_add_kernel_0\""
    ));
    let host = rep.module.print(MlirPrintMode::Generic);
    assert!(!host.contains("avocet.closure"), "{host}");
    assert!(!host.contains("avocet.par_map"), "{host}");

    // NVIDIA: PTX + NVVM IR.
    assert!(rep.ptx.contains(".visible .entry scale_add_kernel_0("));
    assert!(rep.ptx.contains("mul.rn.f32"));
    assert!(rep.ptx.contains("add.rn.f32"));
    assert!(
        rep.nvvm_ir
            .contains("target triple = \"nvptx64-nvidia-cuda\"")
    );
    assert!(
        rep.nvvm_ir
            .contains("define ptx_kernel void @scale_add_kernel_0(")
    );

    // Cross-vendor: SPIR-V binary (+ MSL).
    assert_eq!(rep.spirv.len(), 1);
    let bin = &rep.spirv[0];
    let summary = validate_spirv(&bin.words).unwrap();
    assert_eq!(summary.version, (1, 3));
    assert_eq!(summary.entry_points, ["scale_add_kernel_0"]);
    assert_eq!(bin.bindings, 3);
    assert_eq!(bin.push_constant_size, 8, "u32 n + f32 alpha");
    let module = naga_validate(bin);
    let ep = &module.entry_points[0];
    assert_eq!(ep.name, "scale_add_kernel_0");
    assert_eq!(ep.stage, naga::ShaderStage::Compute);
    assert_eq!(ep.workgroup_size, [256, 1, 1]);
    assert!(rep.msl.contains("kernel void scale_add_kernel_0("));
    assert!(rep.msl_skipped.is_empty());

    if let Some(llc) = avocet_codegen_mlir::compile_nvvm_with_llc(&rep.nvvm_ir) {
        let ptx = llc.expect("llc must accept the NVVM IR");
        assert!(ptx.contains(".entry scale_add_kernel_0"));
    }

    snapshot_settings().bind(|| {
        insta::assert_snapshot!("gpu_scale_add_mlir", rep.mlir);
        insta::assert_snapshot!("gpu_scale_add_ptx", rep.ptx);
        insta::assert_snapshot!("gpu_scale_add_nvvm", rep.nvvm_ir);
        insta::assert_snapshot!("gpu_scale_add_msl", rep.msl);
    });
}

#[test]
fn every_outlined_kernel_validates_and_fallbacks_are_reported() {
    let rep = pipeline("tests/ui/pass/gpu_kernels.avo");
    let names: Vec<&str> = rep.gpu.kernels.iter().map(|k| k.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "scale_add_kernel_0",
            "axpy64_kernel_0",
            "affine_i32_kernel_0",
            "apply_gain_kernel_0",
            "relu_kernel_0",
        ]
    );
    let skipped: Vec<(&str, &str)> = rep
        .outline
        .skipped
        .iter()
        .map(|s| (s.host_func.as_str(), s.reason.as_str()))
        .collect();
    assert!(
        skipped
            .iter()
            .any(|(f, r)| *f == "product" && r.contains("additive reductions")),
        "{skipped:?}"
    );
    assert!(
        !skipped.iter().any(|(f, _)| matches!(*f, "total" | "relu")),
        "{skipped:?}"
    );
    assert_eq!(rep.outline.closures_removed, 5);
    assert!(rep.ptx.contains("selp.f32"));
    assert!(rep.nvvm_ir.contains("select i1"));

    // Captured struct fields hoisted by the E5010 patch keep their real scalar type.
    let gain = &rep.gpu.kernels[3];
    assert!(
        gain.captures
            .iter()
            .all(|(_, t)| *t == avocet_codegen_mlir::GpuScalar::F32),
        "{:?}",
        gain.captures
    );

    for bin in &rep.spirv {
        validate_spirv(&bin.words).unwrap();
        naga_validate(bin);
    }
    // f64 needs the Float64 capability in SPIR-V, and has no Metal translation.
    let f64_caps = validate_spirv(&rep.spirv[1].words).unwrap().capabilities;
    assert!(f64_caps.contains(&10), "{f64_caps:?}");
    assert_eq!(rep.msl_skipped.len(), 1);
    assert_eq!(rep.msl_skipped[0].0, "axpy64_kernel_0");
    assert_eq!(rep.ptx.matches(".visible .entry").count(), 5);
}

#[test]
fn dialect_level_e5010_rejects_rc_inside_a_kernel() {
    use avocet_codegen_mlir::{
        MlirBlock, MlirFunc, MlirModule, MlirOp, MlirTerminator, MlirType, MlirValue,
        ParKernelRegion, outline_gpu_kernels,
    };
    let v = |s: &str| MlirValue(s.to_string());
    let tensor = MlirType::TensorDyn(Box::new(MlirType::F32));
    let mut module = MlirModule {
        name: "bad".to_string(),
        functions: vec![MlirFunc {
            name: "leaky".to_string(),
            is_private: false,
            params: Vec::new(),
            return_ty: None,
            attrs: Vec::new(),
            blocks: vec![MlirBlock {
                label: "bb0".to_string(),
                ops: vec![MlirOp::AvocetParMap {
                    result: v("r"),
                    inputs: vec![(v("xs"), tensor.clone())],
                    result_ty: tensor,
                    kernel_desc: "std.par.map".to_string(),
                    kernel_body: Some(ParKernelRegion {
                        params: vec![(v("x"), MlirType::F32)],
                        captures: Vec::new(),
                        body_ops: vec![MlirOp::AvocetDup {
                            value: v("s"),
                            ty: MlirType::AvocetStr,
                            avocet_ty: "str".to_string(),
                        }],
                        yield_val: Some((v("x"), MlirType::F32)),
                        unsupported: Vec::new(),
                        ..Default::default()
                    }),
                }],
                terminator: MlirTerminator::Return { value: None },
            }],
        }],
    };
    let err = outline_gpu_kernels(&mut module).unwrap_err();
    assert!(
        err.to_string().starts_with("E5010 dynamic_rc_in_kernel"),
        "{err}"
    );
    assert!(err.to_string().contains("avocet.dup"), "{err}");
}

// ---------------------------------------------------------------------------------------------
// CUDA driver execution (skips without an NVIDIA driver)
// ---------------------------------------------------------------------------------------------

mod cuda {
    use std::ffi::{CString, c_char, c_void};

    type Res = i32;
    type Ctx = *mut c_void;

    pub struct Driver {
        lib: libloading::Library,
        dev: i32,
    }

    macro_rules! sym {
        ($lib:expr, $name:literal, $ty:ty) => {
            *$lib
                .get::<$ty>(concat!($name, "\0").as_bytes())
                .unwrap_or_else(|e| panic!("CUDA symbol {}: {e}", $name))
        };
    }

    fn check(what: &str, r: Res) {
        assert_eq!(r, 0, "{what} failed with CUresult {r}");
    }

    impl Driver {
        pub fn open() -> Option<Self> {
            let name = if cfg!(windows) {
                "nvcuda.dll"
            } else if cfg!(target_os = "linux") {
                "libcuda.so.1"
            } else {
                return None;
            };
            let lib = unsafe { libloading::Library::new(name) }.ok()?;
            let mut dev = 0;
            unsafe {
                let init = sym!(lib, "cuInit", unsafe extern "system" fn(u32) -> Res);
                if init(0) != 0 {
                    return None;
                }
                let count = sym!(
                    lib,
                    "cuDeviceGetCount",
                    unsafe extern "system" fn(*mut i32) -> Res
                );
                let mut n = 0;
                if count(&mut n) != 0 || n == 0 {
                    return None;
                }
                let get = sym!(
                    lib,
                    "cuDeviceGet",
                    unsafe extern "system" fn(*mut i32, i32) -> Res
                );
                check("cuDeviceGet", get(&mut dev, 0));
                let retain = sym!(
                    lib,
                    "cuDevicePrimaryCtxRetain",
                    unsafe extern "system" fn(*mut Ctx, i32) -> Res
                );
                let mut ctx: Ctx = std::ptr::null_mut();
                check("cuDevicePrimaryCtxRetain", retain(&mut ctx, dev));
                let set = sym!(
                    lib,
                    "cuCtxSetCurrent",
                    unsafe extern "system" fn(Ctx) -> Res
                );
                check("cuCtxSetCurrent", set(ctx));
            }
            Some(Self { lib, dev })
        }

        /// JIT-compiles `ptx` through the driver. Panics with the JIT error log on failure.
        pub fn load(&self, ptx: &str) -> *mut c_void {
            let image = CString::new(ptx).unwrap();
            let mut log = vec![0u8; 16 * 1024];
            let mut opts: [i32; 2] = [6, 5]; // ERROR_LOG_BUFFER_SIZE_BYTES, ERROR_LOG_BUFFER
            let mut vals: [*mut c_void; 2] = [log.len() as *mut c_void, log.as_mut_ptr().cast()];
            let mut module: *mut c_void = std::ptr::null_mut();
            let r = unsafe {
                let load = sym!(
                    self.lib,
                    "cuModuleLoadDataEx",
                    unsafe extern "system" fn(
                        *mut *mut c_void,
                        *const c_void,
                        u32,
                        *mut i32,
                        *mut *mut c_void,
                    ) -> Res
                );
                load(
                    &mut module,
                    image.as_ptr().cast(),
                    2,
                    opts.as_mut_ptr(),
                    vals.as_mut_ptr(),
                )
            };
            let end = log.iter().position(|&b| b == 0).unwrap_or(0);
            assert_eq!(
                r,
                0,
                "CUDA JIT rejected the PTX: {}",
                String::from_utf8_lossy(&log[..end])
            );
            module
        }

        /// Runs `name` over `n` elements. `inputs` are raw element bytes; `scalars` are the
        /// raw capture bytes in ABI order. Returns the output buffer bytes.
        pub fn run(
            &self,
            module: *mut c_void,
            name: &str,
            n: usize,
            inputs: &[Vec<u8>],
            out_elem: usize,
            scalars: &[Vec<u8>],
        ) -> Vec<u8> {
            unsafe {
                let get_fn = sym!(
                    self.lib,
                    "cuModuleGetFunction",
                    unsafe extern "system" fn(*mut *mut c_void, *mut c_void, *const c_char) -> Res
                );
                let alloc = sym!(
                    self.lib,
                    "cuMemAlloc_v2",
                    unsafe extern "system" fn(*mut u64, usize) -> Res
                );
                let h2d = sym!(
                    self.lib,
                    "cuMemcpyHtoD_v2",
                    unsafe extern "system" fn(u64, *const c_void, usize) -> Res
                );
                let d2h = sym!(
                    self.lib,
                    "cuMemcpyDtoH_v2",
                    unsafe extern "system" fn(*mut c_void, u64, usize) -> Res
                );
                let free = sym!(
                    self.lib,
                    "cuMemFree_v2",
                    unsafe extern "system" fn(u64) -> Res
                );
                let sync = sym!(
                    self.lib,
                    "cuCtxSynchronize",
                    unsafe extern "system" fn() -> Res
                );
                let launch = sym!(
                    self.lib,
                    "cuLaunchKernel",
                    unsafe extern "system" fn(
                        *mut c_void,
                        u32,
                        u32,
                        u32,
                        u32,
                        u32,
                        u32,
                        u32,
                        *mut c_void,
                        *mut *mut c_void,
                        *mut *mut c_void,
                    ) -> Res
                );

                let cname = CString::new(name).unwrap();
                let mut f: *mut c_void = std::ptr::null_mut();
                check(
                    "cuModuleGetFunction",
                    get_fn(&mut f, module, cname.as_ptr()),
                );

                let mut params: Vec<Vec<u8>> = Vec::new();
                let mut dev_bufs = Vec::new();
                for bytes in inputs {
                    let mut d = 0u64;
                    check("cuMemAlloc", alloc(&mut d, bytes.len()));
                    check("cuMemcpyHtoD", h2d(d, bytes.as_ptr().cast(), bytes.len()));
                    dev_bufs.push(d);
                    params.push(d.to_ne_bytes().to_vec());
                }
                let mut out = 0u64;
                check("cuMemAlloc", alloc(&mut out, n * out_elem));
                dev_bufs.push(out);
                params.push(out.to_ne_bytes().to_vec());
                params.push((n as u64).to_ne_bytes().to_vec());
                params.extend(scalars.iter().cloned());
                let mut ptrs: Vec<*mut c_void> =
                    params.iter_mut().map(|p| p.as_mut_ptr().cast()).collect();

                let block = avocet_codegen_mlir::GPU_BLOCK_SIZE;
                let grid = u32::try_from(n.div_ceil(block as usize)).unwrap();
                check(
                    "cuLaunchKernel",
                    launch(
                        f,
                        grid,
                        1,
                        1,
                        block,
                        1,
                        1,
                        0,
                        std::ptr::null_mut(),
                        ptrs.as_mut_ptr(),
                        std::ptr::null_mut(),
                    ),
                );
                check("cuCtxSynchronize", sync());
                let mut result = vec![0u8; n * out_elem];
                check(
                    "cuMemcpyDtoH",
                    d2h(result.as_mut_ptr().cast(), out, result.len()),
                );
                for d in dev_bufs {
                    check("cuMemFree", free(d));
                }
                result
            }
        }
    }

    impl Drop for Driver {
        fn drop(&mut self) {
            unsafe {
                if let Ok(release) = self
                    .lib
                    .get::<unsafe extern "system" fn(i32) -> Res>(b"cuDevicePrimaryCtxRelease_v2\0")
                {
                    release(self.dev);
                }
            }
        }
    }
}

fn bytes_f32(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_ne_bytes()).collect()
}
fn bytes_f64(v: &[f64]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_ne_bytes()).collect()
}
fn bytes_i32(v: &[i32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_ne_bytes()).collect()
}

fn kernel<'a>(rep: &'a GpuPipelineReport, name: &str) -> &'a GpuKernel {
    rep.gpu.kernels.iter().find(|k| k.name == name).unwrap()
}

#[test]
fn cuda_driver_jit_compiles_and_runs_ptx_bit_exact() {
    let Some(driver) = cuda::Driver::open() else {
        eprintln!("skipping: no NVIDIA CUDA driver");
        return;
    };
    let rep = pipeline("tests/ui/pass/gpu_kernels.avo");
    let module = driver.load(&rep.ptx);
    // Not a multiple of the block size: the `gid < n` guard must hold.
    let n = 1000usize;

    // scale_add: alpha * x + y (f32).
    let xs: Vec<f32> = (0..n).map(|i| i as f32 * 0.37 - 41.0).collect();
    let ys: Vec<f32> = (0..n).map(|i| (i % 17) as f32 * 1.25 + 0.1).collect();
    let alpha = 1.7f32;
    let k = kernel(&rep, "scale_add_kernel_0");
    let got = driver.run(
        module,
        &k.name,
        n,
        &[bytes_f32(&xs), bytes_f32(&ys)],
        4,
        &[alpha.to_ne_bytes().to_vec()],
    );
    let want: Vec<f32> = xs.iter().zip(&ys).map(|(x, y)| alpha * x + y).collect();
    assert_eq!(got, bytes_f32(&want), "scale_add mismatch");

    // axpy64: a * x - y / 2.0 (f64).
    let xs: Vec<f64> = (0..n).map(|i| (i as f64).sqrt() * 3.1).collect();
    let ys: Vec<f64> = (0..n).map(|i| 1.0 / (i as f64 + 1.0)).collect();
    let a = -0.731f64;
    let got = driver.run(
        module,
        "axpy64_kernel_0",
        n,
        &[bytes_f64(&xs), bytes_f64(&ys)],
        8,
        &[a.to_ne_bytes().to_vec()],
    );
    let want: Vec<f64> = xs.iter().zip(&ys).map(|(x, y)| a * x - y / 2.0).collect();
    assert_eq!(got, bytes_f64(&want), "axpy64 mismatch");

    // affine_i32: x * m + c - (x % 7) (i32, signed remainder).
    let xs: Vec<i32> = (0..n as i32).map(|i| i * 13 - 6000).collect();
    let (m, c) = (-3i32, 11i32);
    let got = driver.run(
        module,
        "affine_i32_kernel_0",
        n,
        &[bytes_i32(&xs)],
        4,
        &[m.to_ne_bytes().to_vec(), c.to_ne_bytes().to_vec()],
    );
    let want: Vec<i32> = xs
        .iter()
        .map(|x| x.wrapping_mul(m).wrapping_add(c).wrapping_sub(x % 7))
        .collect();
    assert_eq!(got, bytes_i32(&want), "affine_i32 mismatch");

    // apply_gain: -x * scale + bias, with the hoisted struct fields as f32 captures.
    let xs: Vec<f32> = (0..n).map(|i| i as f32 / 7.0 - 3.0).collect();
    let (scale, bias) = (2.5f32, -0.75f32);
    let got = driver.run(
        module,
        "apply_gain_kernel_0",
        n,
        &[bytes_f32(&xs)],
        4,
        &[scale.to_ne_bytes().to_vec(), bias.to_ne_bytes().to_vec()],
    );
    let want: Vec<f32> = xs.iter().map(|x| (0.0 - x) * scale + bias).collect();
    assert_eq!(got, bytes_f32(&want), "apply_gain mismatch");
}
