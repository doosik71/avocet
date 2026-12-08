//! Packages Week 44 device code and its launch metadata into native HAL sections.

use avocet_hal::{BlobRange, FatBinary, LaunchSite};
use avocet_mir::MirProgram;
use serde::Serialize;

use crate::{
    ArithIntBinOp, GPU_BLOCK_SIZE, GpuParam, MlirLowerOptions, MlirOp, MlirPrintMode,
    emit_gpu_kernels,
};

#[derive(Serialize)]
struct Manifest<'a> {
    version: u32,
    strict_gpu: bool,
    modules: Vec<Module<'a>>,
}

#[derive(Serialize)]
struct Module<'a> {
    name: &'a str,
    ptx: BlobRange,
    msl: Option<BlobRange>,
    kernels: Vec<Kernel>,
}

#[derive(Serialize)]
struct Kernel {
    name: String,
    host_function: String,
    parameters: Vec<GpuParam>,
    block_size: u32,
    float_ops_per_element: usize,
    bytes_per_element: u32,
    spirv: BlobRange,
    spirv_push_constant_size: u32,
    spirv_bindings: u32,
    metal: bool,
    source_span: Option<[usize; 2]>,
}

/// Packs each compiler module's PTX and MSL separately so duplicate kernel names in
/// different packages and repeated device-language headers remain valid.
pub fn emit_fat_binary(
    programs: &[(&str, &MirProgram)],
    strict_gpu: bool,
) -> Result<FatBinary, String> {
    let mut output = FatBinary::default();
    let mut manifest = Manifest {
        version: 1,
        strict_gpu,
        modules: Vec::new(),
    };
    for &(name, program) in programs {
        let options = MlirLowerOptions {
            module_name: name.to_owned(),
            ..Default::default()
        };
        let report = emit_gpu_kernels(program, &options, MlirPrintMode::Generic)
            .map_err(|err| format!("{name}: {err}"))?;
        if report.gpu.kernels.is_empty() {
            continue;
        }
        let mut ptx = report.ptx.into_bytes();
        ptx.push(0); // The CUDA driver expects NUL-terminated PTX.
        let ptx = append(&mut output.ptx, &ptx);
        let msl = (report.msl_skipped.len() < report.gpu.kernels.len())
            .then(|| append(&mut output.msl, report.msl.as_bytes()));
        let kernels = report
            .gpu
            .kernels
            .into_iter()
            .zip(report.spirv)
            .map(|(kernel, spirv)| {
                let site = kernel.site.filter(|_| {
                    kernel.output != crate::GpuScalar::I32
                        && !kernel.body_ops.iter().any(|op| {
                            matches!(
                                op,
                                MlirOp::ArithIntBin {
                                    op: ArithIntBinOp::DivSI | ArithIntBinOp::RemSI,
                                    ..
                                }
                            )
                        })
                });
                let (start, end) = site.map_or((0, 0), |span| (span.start, span.end));
                output.sites.push(LaunchSite {
                    module: name.to_owned(),
                    start,
                    end,
                    captures: kernel.capture_locals.clone(),
                });
                Kernel {
                    parameters: kernel.abi_params(),
                    block_size: GPU_BLOCK_SIZE,
                    float_ops_per_element: kernel
                        .body_ops
                        .iter()
                        .filter(|op| matches!(op, MlirOp::ArithFloatBin { .. }))
                        .count(),
                    bytes_per_element: kernel.output.size_bytes()
                        + kernel
                            .inputs
                            .iter()
                            .map(|(_, ty)| ty.size_bytes())
                            .sum::<u32>(),
                    spirv: append(&mut output.spirv, &spirv.to_bytes()),
                    spirv_push_constant_size: spirv.push_constant_size,
                    spirv_bindings: spirv.bindings,
                    metal: !report
                        .msl_skipped
                        .iter()
                        .any(|(name, _)| name == &kernel.name),
                    name: kernel.name,
                    host_function: kernel.host_func,
                    source_span: site.map(|span| [span.start, span.end]),
                }
            })
            .collect();
        manifest.modules.push(Module {
            name,
            ptx,
            msl,
            kernels,
        });
    }
    output.manifest = serde_json::to_vec(&manifest).map_err(|err| err.to_string())?;
    Ok(output)
}

fn append(section: &mut Vec<u8>, bytes: &[u8]) -> BlobRange {
    let offset = section.len();
    section.extend_from_slice(bytes);
    BlobRange {
        offset,
        size: bytes.len(),
    }
}
