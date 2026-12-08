//! CUDA primary-context leases and synchronous DLPack transfer boundaries.

use crate::HalError;
#[cfg(any(windows, target_os = "linux"))]
use crate::{
    HalBuffer,
    buffer::{Allocation, SlabPool},
    cuda::Cuda,
    dispatch::GpuDevice,
};

pub struct CudaBuffer {
    #[cfg(not(any(windows, target_os = "linux")))]
    _private: (),
    #[cfg(any(windows, target_os = "linux"))]
    driver: Cuda,
    #[cfg(any(windows, target_os = "linux"))]
    allocation: Allocation,
}

impl CudaBuffer {
    pub fn upload(bytes: Vec<u8>) -> Result<Self, HalError> {
        #[cfg(any(windows, target_os = "linux"))]
        {
            let mut driver = Cuda::open_on(0)?;
            let mut buffer = HalBuffer::from_host(bytes);
            let mut pool = SlabPool::default();
            let allocation = match buffer.upload(&mut driver, &mut pool) {
                Ok(allocation) => allocation,
                Err(error) => {
                    buffer.release(&mut driver, &mut pool, false);
                    return Err(error);
                }
            };
            buffer.take_allocation();
            Ok(Self { driver, allocation })
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = bytes;
            Err(HalError::Unavailable)
        }
    }

    pub fn address(&self) -> u64 {
        #[cfg(any(windows, target_os = "linux"))]
        {
            self.allocation.id
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            unreachable!("CUDA is unavailable on this platform")
        }
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl Drop for CudaBuffer {
    fn drop(&mut self) {
        let _ = self.driver.synchronize();
        self.driver.free(self.allocation);
    }
}

pub fn synchronize_cuda(ordinal: i32) -> Result<(), HalError> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        Cuda::open_on(ordinal)?.synchronize()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = ordinal;
        Err(HalError::Unavailable)
    }
}

/// # Safety
/// The address must remain valid in the indicated CUDA primary context for
/// the destination length, and concurrent producers must be synchronized.
pub unsafe fn read_cuda(
    ordinal: i32,
    address: u64,
    destination: &mut [u8],
) -> Result<(), HalError> {
    if destination.is_empty() {
        return Ok(());
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        let mut driver = Cuda::open_on(ordinal)?;
        driver.synchronize()?;
        driver.download(
            Allocation {
                id: address,
                shared: false,
                size: destination.len(),
            },
            destination,
        )
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (ordinal, address);
        Err(HalError::Unavailable)
    }
}
