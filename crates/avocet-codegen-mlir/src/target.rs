//! Multi-Target Architecture Specification (`x86_64`, `aarch64`, `riscv64`, `wasm32-wasip2`)
//! (Week 39, RFC-0003 §4).
//!
//! Centralizes canonical target triples, LLVM data layouts, default SIMD ISA profiles
//! (AVX2/AVX-512, ARM NEON, RISC-V RVV), and Cranelift ISA triple mappings across the
//! MLIR/LLVM and Cranelift backends.

use crate::linalg_vector_lower::SimdTarget;

/// High-level architecture family for the 4 supported Avocet CPU/WASM targets.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum TargetArch {
    X86_64,
    Aarch64,
    Riscv64,
    Wasm32,
}

/// Supported Avocet compilation targets across x86_64, ARM64, RISC-V, and WebAssembly.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum CompileTarget {
    X86_64Linux,
    X86_64Windows,
    X86_64Macos,
    Aarch64Linux,
    Aarch64Macos,
    Aarch64Windows,
    Riscv64Linux,
    Wasm32Wasip2,
}

impl CompileTarget {
    /// Returns the host native compilation target.
    pub fn host() -> Self {
        #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
        {
            CompileTarget::X86_64Windows
        }
        #[cfg(all(target_arch = "x86_64", target_os = "macos"))]
        {
            CompileTarget::X86_64Macos
        }
        #[cfg(all(
            target_arch = "x86_64",
            not(any(target_os = "windows", target_os = "macos"))
        ))]
        {
            CompileTarget::X86_64Linux
        }
        #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
        {
            CompileTarget::Aarch64Macos
        }
        #[cfg(all(target_arch = "aarch64", target_os = "windows"))]
        {
            CompileTarget::Aarch64Windows
        }
        #[cfg(all(
            target_arch = "aarch64",
            not(any(target_os = "windows", target_os = "macos"))
        ))]
        {
            CompileTarget::Aarch64Linux
        }
        #[cfg(target_arch = "riscv64")]
        {
            CompileTarget::Riscv64Linux
        }
        #[cfg(not(any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )))]
        {
            CompileTarget::X86_64Linux
        }
    }

    /// Parses a CLI `--target=<spec>` triple or short alias.
    pub fn parse(spec: &str) -> Result<Self, String> {
        match spec.trim().to_ascii_lowercase().as_str() {
            "native" | "host" | "auto" => Ok(CompileTarget::host()),
            "x86_64-unknown-linux-gnu" | "x86_64-linux-gnu" | "x86_64-linux" | "x86_64" => {
                Ok(CompileTarget::X86_64Linux)
            }
            "x86_64-pc-windows-msvc" | "x86_64-windows" => Ok(CompileTarget::X86_64Windows),
            "x86_64-apple-darwin" | "x86_64-macos" => Ok(CompileTarget::X86_64Macos),
            "aarch64-unknown-linux-gnu"
            | "aarch64-unknown-linux-musl"
            | "aarch64-linux-gnu"
            | "aarch64-linux"
            | "aarch64"
            | "arm64" => Ok(CompileTarget::Aarch64Linux),
            "aarch64-apple-darwin" | "arm64-apple-darwin" | "aarch64-macos" | "arm64-macos" => {
                Ok(CompileTarget::Aarch64Macos)
            }
            "aarch64-pc-windows-msvc" | "aarch64-windows" => Ok(CompileTarget::Aarch64Windows),
            "riscv64gc-unknown-linux-gnu"
            | "riscv64-unknown-linux-gnu"
            | "riscv64gc-unknown-linux-musl"
            | "riscv64-linux-gnu"
            | "riscv64-linux"
            | "riscv64gc"
            | "riscv64" => Ok(CompileTarget::Riscv64Linux),
            "wasm32-wasip2" | "wasm32-wasi" | "wasm32-unknown-unknown" | "wasm32" | "wasm" => {
                Ok(CompileTarget::Wasm32Wasip2)
            }
            other => Err(format!(
                "unsupported target '{other}'; expected one of: native, x86_64-unknown-linux-gnu, \
                 x86_64-pc-windows-msvc, x86_64-apple-darwin, aarch64-unknown-linux-gnu, \
                 aarch64-apple-darwin, aarch64-pc-windows-msvc, riscv64gc-unknown-linux-gnu, \
                 riscv64-unknown-linux-gnu, wasm32-wasip2"
            )),
        }
    }

    /// High-level architecture family.
    pub fn arch(self) -> TargetArch {
        match self {
            CompileTarget::X86_64Linux
            | CompileTarget::X86_64Windows
            | CompileTarget::X86_64Macos => TargetArch::X86_64,
            CompileTarget::Aarch64Linux
            | CompileTarget::Aarch64Macos
            | CompileTarget::Aarch64Windows => TargetArch::Aarch64,
            CompileTarget::Riscv64Linux => TargetArch::Riscv64,
            CompileTarget::Wasm32Wasip2 => TargetArch::Wasm32,
        }
    }

    /// Canonical LLVM target triple emitted in `.ll` headers.
    pub fn llvm_triple(self) -> &'static str {
        match self {
            CompileTarget::X86_64Linux => "x86_64-unknown-linux-gnu",
            CompileTarget::X86_64Windows => "x86_64-pc-windows-msvc",
            CompileTarget::X86_64Macos => "x86_64-apple-darwin",
            CompileTarget::Aarch64Linux => "aarch64-unknown-linux-gnu",
            CompileTarget::Aarch64Macos => "arm64-apple-darwin",
            CompileTarget::Aarch64Windows => "aarch64-pc-windows-msvc",
            CompileTarget::Riscv64Linux => "riscv64-unknown-linux-gnu",
            CompileTarget::Wasm32Wasip2 => "wasm32-wasip2",
        }
    }

    /// Canonical LLVM `target datalayout` string matching LLVM 17–20 for this target.
    pub fn llvm_datalayout(self) -> &'static str {
        match self {
            CompileTarget::X86_64Linux => {
                "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128"
            }
            CompileTarget::X86_64Windows => {
                "e-m:w-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128"
            }
            CompileTarget::X86_64Macos => {
                "e-m:o-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128"
            }
            CompileTarget::Aarch64Linux => {
                "e-m:e-i8:8:32-i16:16:32-i64:64-i128:128-n32:64-S128-Fn32"
            }
            CompileTarget::Aarch64Macos => "e-m:o-i64:64-i128:128-n32:64-S128-Fn32",
            CompileTarget::Aarch64Windows => {
                "e-m:w-p:64:64-i32:32-i64:64-i128:128-n32:64-S128-Fn32"
            }
            CompileTarget::Riscv64Linux => "e-m:e-p:64:64-i64:64-i128:128-n32:64-S128",
            CompileTarget::Wasm32Wasip2 => {
                "e-m:e-p:32:32-p10:8:8-p20:8:8-i64:64-n32:64-S128-ni:1:10:20"
            }
        }
    }

    /// Canonical triple accepted by `cranelift_codegen::isa::lookup_by_name`.
    pub fn cranelift_triple(self) -> Option<&'static str> {
        match self {
            CompileTarget::X86_64Linux => Some("x86_64-unknown-linux-gnu"),
            CompileTarget::X86_64Windows => Some("x86_64-pc-windows-msvc"),
            CompileTarget::X86_64Macos => Some("x86_64-apple-darwin"),
            CompileTarget::Aarch64Linux => Some("aarch64-unknown-linux-gnu"),
            CompileTarget::Aarch64Macos => Some("aarch64-apple-darwin"),
            CompileTarget::Aarch64Windows => Some("aarch64-pc-windows-msvc"),
            CompileTarget::Riscv64Linux => Some("riscv64gc-unknown-linux-gnu"),
            CompileTarget::Wasm32Wasip2 => None,
        }
    }

    /// Default SIMD vectorization target for this CPU architecture.
    pub fn default_simd(self) -> Option<SimdTarget> {
        match self.arch() {
            TargetArch::X86_64 => Some(SimdTarget::Avx2),
            TargetArch::Aarch64 => Some(SimdTarget::ArmNeon),
            TargetArch::Riscv64 => Some(SimdTarget::RiscvRvv),
            TargetArch::Wasm32 => None,
        }
    }

    /// Default relocatable object file extension (`.obj` on Windows COFF, `.o` on ELF/Mach-O).
    pub fn obj_ext(self) -> &'static str {
        match self {
            CompileTarget::X86_64Windows | CompileTarget::Aarch64Windows => ".obj",
            CompileTarget::Wasm32Wasip2 => ".wasm",
            _ => ".o",
        }
    }

    /// Default standalone executable extension.
    pub fn exe_ext(self) -> &'static str {
        match self {
            CompileTarget::X86_64Windows | CompileTarget::Aarch64Windows => ".exe",
            CompileTarget::Wasm32Wasip2 => ".wasm",
            _ => "",
        }
    }

    /// Returns `true` when this target matches the current host platform.
    pub fn is_host(self) -> bool {
        self == CompileTarget::host()
    }

    /// Returns `true` for WebAssembly targets.
    pub fn is_wasm(self) -> bool {
        matches!(self, CompileTarget::Wasm32Wasip2)
    }

    /// Expected cross C compiler/linker prefix on Linux CI hosts (e.g. `aarch64-linux-gnu-gcc`).
    pub fn cross_gcc_tool(self) -> Option<&'static str> {
        match self {
            CompileTarget::Aarch64Linux => Some("aarch64-linux-gnu-gcc"),
            CompileTarget::Riscv64Linux => Some("riscv64-linux-gnu-gcc"),
            _ => None,
        }
    }

    /// Expected QEMU user-mode emulator binary for cross-testing on Linux CI hosts.
    pub fn qemu_user_runner(self) -> Option<&'static str> {
        match self {
            CompileTarget::Aarch64Linux => Some("qemu-aarch64"),
            CompileTarget::Riscv64Linux => Some("qemu-riscv64"),
            _ => None,
        }
    }
}
