//! Optional Native MLIR C-API (`libMLIR-C` / `melior` + `llvm-sys`) Bridge (Week 27).
//!
//! When built with `--features mlir-sys` on a host with system LLVM/MLIR libraries installed,
//! this module binds directly to MLIR's C-API (`mlirContextCreate`, `mlirModuleCreateParse`,
//! `mlirOperationVerify`, `mlirModuleDestroy`) for in-process verification and lowering.
//! Without `mlir-sys` (the default fast offline workspace build), [`verify_in_process_c_api`]
//! cleanly reports that the native C-API bridge is disabled so callers fall back to the
//! built-in dialect verifier and external `mlir-opt` subprocess bridge.

/// Outcome of probing the native in-process MLIR C-API bridge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeMlirBridgeStatus {
    /// `--features mlir-sys` enabled and module parsed + verified via `libMLIR-C`.
    Verified,
    /// `--features mlir-sys` is not enabled in this build.
    FeatureDisabled,
}

#[cfg(feature = "mlir-sys")]
#[allow(unsafe_code)]
mod c_api {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct MlirContext {
        pub ptr: *mut c_void,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct MlirModule {
        pub ptr: *mut c_void,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct MlirOperation {
        pub ptr: *mut c_void,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct MlirStringRef {
        pub data: *const i8,
        pub length: usize,
    }

    unsafe extern "C" {
        pub(super) fn mlirContextCreate() -> MlirContext;
        pub(super) fn mlirContextSetAllowUnregisteredDialects(ctx: MlirContext, allow: bool);
        pub(super) fn mlirContextDestroy(ctx: MlirContext);
        pub(super) fn mlirModuleCreateParse(ctx: MlirContext, module: MlirStringRef) -> MlirModule;
        pub(super) fn mlirModuleGetOperation(module: MlirModule) -> MlirOperation;
        pub(super) fn mlirOperationVerify(op: MlirOperation) -> bool;
        pub(super) fn mlirModuleDestroy(module: MlirModule);
    }
}

/// Parses and verifies `mlir_text` in-process via MLIR's C-API when compiled with
/// `--features mlir-sys`.
#[cfg(feature = "mlir-sys")]
#[allow(unsafe_code)]
pub fn verify_in_process_c_api(mlir_text: &str) -> Result<NativeMlirBridgeStatus, String> {
    unsafe {
        let ctx = c_api::mlirContextCreate();
        if ctx.ptr.is_null() {
            return Err("libMLIR-C: mlirContextCreate returned null".to_string());
        }
        c_api::mlirContextSetAllowUnregisteredDialects(ctx, true);
        let sref = c_api::MlirStringRef {
            data: mlir_text.as_ptr() as *const i8,
            length: mlir_text.len(),
        };
        let module = c_api::mlirModuleCreateParse(ctx, sref);
        if module.ptr.is_null() {
            c_api::mlirContextDestroy(ctx);
            return Err("libMLIR-C: mlirModuleCreateParse failed to parse MLIR IR".to_string());
        }
        let op = c_api::mlirModuleGetOperation(module);
        let ok = c_api::mlirOperationVerify(op);
        c_api::mlirModuleDestroy(module);
        c_api::mlirContextDestroy(ctx);
        if ok {
            Ok(NativeMlirBridgeStatus::Verified)
        } else {
            Err("libMLIR-C: mlirOperationVerify reported invalid MLIR IR".to_string())
        }
    }
}

/// Reports [`NativeMlirBridgeStatus::FeatureDisabled`] when built without `--features mlir-sys`.
#[cfg(not(feature = "mlir-sys"))]
pub fn verify_in_process_c_api(_mlir_text: &str) -> Result<NativeMlirBridgeStatus, String> {
    Ok(NativeMlirBridgeStatus::FeatureDisabled)
}
