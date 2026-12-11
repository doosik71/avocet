//! CUDA primary-context leases and synchronous DLPack transfer boundaries.

use crate::HalError;
#[cfg(any(windows, target_os = "linux"))]
use crate::{buffer::Allocation, cuda::Cuda, dispatch::GpuDevice};
#[cfg(any(windows, target_os = "linux"))]
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

pub struct CudaBuffer {
    #[cfg(not(any(windows, target_os = "linux")))]
    _private: (),
    #[cfg(any(windows, target_os = "linux"))]
    driver: Arc<Mutex<Cuda>>,
    #[cfg(any(windows, target_os = "linux"))]
    allocation: Allocation,
}

impl CudaBuffer {
    pub fn upload(bytes: Vec<u8>) -> Result<Self, HalError> {
        Self::upload_on(0, &bytes)
    }

    pub fn upload_on(ordinal: i32, bytes: &[u8]) -> Result<Self, HalError> {
        #[cfg(any(windows, target_os = "linux"))]
        {
            let driver = shared_cuda(ordinal)?;
            let allocation = {
                let mut active = driver.lock().map_err(|_| HalError::Unavailable)?;
                let allocation = active.allocate(bytes.len().max(4))?;
                if !bytes.is_empty()
                    && let Err(error) = active.upload(allocation, bytes)
                {
                    active.free(allocation);
                    return Err(error);
                }
                allocation
            };
            Ok(Self { driver, allocation })
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = (ordinal, bytes);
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

    pub fn read(&mut self, bytes: &mut [u8]) -> Result<(), HalError> {
        #[cfg(any(windows, target_os = "linux"))]
        {
            if bytes.len() > self.allocation.size {
                return Err(HalError::InvalidKernel);
            }
            self.driver
                .lock()
                .map_err(|_| HalError::Unavailable)?
                .download(self.allocation, bytes)
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = bytes;
            Err(HalError::Unavailable)
        }
    }
}

#[cfg(any(windows, target_os = "linux"))]
mod compute;

pub enum MatrixInput<'a> {
    Host(&'a [u8]),
    Device(u64),
}

pub struct MatrixProblem<'a> {
    pub m: usize,
    pub k: usize,
    pub n: usize,
    pub f64: bool,
    /// Element offsets into the left and right matrices for each batch.
    pub offsets: &'a [(u64, u64)],
}

/// # Safety
/// Device inputs must name live, synchronized allocations in the specified
/// CUDA primary context that cover the matrix extents and batch offsets.
pub unsafe fn matrix_product(
    ordinal: i32,
    left: MatrixInput<'_>,
    right: MatrixInput<'_>,
    problem: MatrixProblem<'_>,
) -> Result<CudaBuffer, HalError> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        compute::matrix_product(ordinal, left, right, problem)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (ordinal, left, right, problem);
        Err(HalError::Unavailable)
    }
}

/// Sums a packed vector through successive CUDA pair reductions. The returned
/// word has the same scalar representation as each input element.
pub fn cuda_reduce_sum(
    input: &[u8],
    count: usize,
    element: crate::Scalar,
) -> Result<u64, HalError> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        compute::sum(input, count, element)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (input, count, element);
        Err(HalError::Unavailable)
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl Drop for CudaBuffer {
    fn drop(&mut self) {
        if let Ok(mut driver) = self.driver.lock() {
            let _ = driver.synchronize();
            driver.free(self.allocation);
        }
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn shared_cuda(ordinal: i32) -> Result<Arc<Mutex<Cuda>>, HalError> {
    type Devices = HashMap<i32, Arc<Mutex<Cuda>>>;
    static DEVICES: OnceLock<Mutex<Devices>> = OnceLock::new();
    let mut devices = DEVICES
        .get_or_init(Mutex::default)
        .lock()
        .map_err(|_| HalError::Unavailable)?;
    if let Some(driver) = devices.get(&ordinal) {
        return Ok(driver.clone());
    }
    let driver = Arc::new(Mutex::new(Cuda::open_on(ordinal)?));
    devices.insert(ordinal, driver.clone());
    Ok(driver)
}

pub fn synchronize_cuda(ordinal: i32) -> Result<(), HalError> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        shared_cuda(ordinal)?
            .lock()
            .map_err(|_| HalError::Unavailable)?
            .synchronize()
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
        let device = shared_cuda(ordinal)?;
        let mut driver = device.lock().map_err(|_| HalError::Unavailable)?;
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
