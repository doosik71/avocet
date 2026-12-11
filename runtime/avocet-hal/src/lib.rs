//! Native HAL driver discovery and embedded kernel package (RFC-0005).

#![allow(unsafe_code)] // Platform driver probes and the C ABI backend operations.

mod buffer;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod cuda;
mod dispatch;
pub mod interop;
#[cfg(target_os = "macos")]
mod metal;
mod probe;
pub mod trace;
mod vtable;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod vulkan;

pub use buffer::{HalBuffer, Residency};
pub use dispatch::{
    HalError, Scalar, dispatch, dispatch_traced, kernel_layout, strict_gpu, trace_dispatch,
};
pub use probe::{Backend, DeviceCaps, device};
pub use vtable::{CPU_BACKEND, CopyKind, CpuKernel, CpuModule, HalBackendVTable, HalStatus};

use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// One range within a kernel section. Offsets are relative to the section start.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct BlobRange {
    pub offset: usize,
    pub size: usize,
}

impl BlobRange {
    pub fn get(self, section: &[u8]) -> Option<&[u8]> {
        section.get(self.offset..self.offset.checked_add(self.size)?)
    }
}

/// The four sections in linker and runtime argument order.
#[derive(Clone, Debug, Default)]
pub struct FatBinary {
    pub manifest: Vec<u8>,
    pub ptx: Vec<u8>,
    pub spirv: Vec<u8>,
    pub msl: Vec<u8>,
    /// Compiler-side call sites indexed by the manifest's flattened kernel order.
    pub sites: Vec<LaunchSite>,
}

#[derive(Clone, Debug)]
pub struct LaunchSite {
    pub module: String,
    pub start: usize,
    pub end: usize,
    pub captures: Vec<usize>,
}

impl FatBinary {
    pub fn sections(&self) -> [&[u8]; 4] {
        [&self.manifest, &self.ptx, &self.spirv, &self.msl]
    }
}

/// The linker uses short section names on PE and Mach-O, which limit section name lengths.
pub const ELF_SECTIONS: [&str; 4] = [
    ".avocet_hal_manifest",
    ".avocet_kern_ptx",
    ".avocet_kern_spv",
    ".avocet_kern_msl",
];
pub const PE_SECTIONS: [&str; 4] = [".avohal", ".avoptx", ".avospv", ".avomsl"];
pub const MACHO_SECTIONS: [&str; 4] = [
    "__avocet_hal",
    "__avocet_ptx",
    "__avocet_spv",
    "__avocet_msl",
];

pub type EmbeddedSections = [&'static [u8]; 4];

static EMBEDDED: OnceLock<EmbeddedSections> = OnceLock::new();

/// Publishes the read-only sections from the generated executable entry point.
pub fn initialize(sections: EmbeddedSections) {
    EMBEDDED.get_or_init(|| sections);
}

pub fn embedded_sections() -> Option<&'static EmbeddedSections> {
    EMBEDDED.get()
}
