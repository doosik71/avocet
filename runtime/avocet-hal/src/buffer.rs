use crate::dispatch::{GpuDevice, HalError};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Residency {
    HostOnly,
    DeviceOnly,
    Synced,
    Unified,
}

#[derive(Clone, Copy)]
pub(crate) struct Allocation {
    pub id: u64,
    pub shared: bool,
    pub size: usize,
}

/// A kernel buffer's packed bytes and their residency. Its device allocation
/// belongs to the session that checked it out.
pub struct HalBuffer {
    host: Vec<u8>,
    len: usize,
    state: Residency,
    allocation: Option<Allocation>,
}

impl HalBuffer {
    pub(crate) fn take_allocation(&mut self) -> Option<Allocation> {
        self.allocation.take()
    }

    pub(crate) fn adopt_allocation(&mut self, allocation: Allocation) {
        debug_assert!(self.allocation.is_none());
        self.allocation = Some(allocation);
    }

    pub(crate) fn is_uploaded(&self) -> bool {
        self.state != Residency::HostOnly
    }

    pub fn from_host(host: Vec<u8>) -> Self {
        Self {
            len: host.len(),
            host,
            state: Residency::HostOnly,
            allocation: None,
        }
    }

    pub fn residency(&self) -> Residency {
        self.state
    }

    pub fn host_bytes(&self) -> Option<&[u8]> {
        (matches!(self.state, Residency::HostOnly | Residency::Synced)
            && self.host.len() == self.len)
            .then_some(&self.host)
    }

    pub fn host_bytes_mut(&mut self) -> Option<&mut [u8]> {
        match self.state {
            Residency::HostOnly | Residency::Synced => {
                self.state = Residency::HostOnly;
                Some(&mut self.host)
            }
            _ => None,
        }
    }

    pub(crate) fn output(len: usize) -> Self {
        Self {
            len,
            host: Vec::new(),
            state: Residency::HostOnly,
            allocation: None,
        }
    }

    pub(crate) fn allocate(
        &mut self,
        device: &mut dyn GpuDevice,
        pool: &mut SlabPool,
    ) -> Result<Allocation, HalError> {
        if let Some(allocation) = self.allocation {
            return Ok(allocation);
        }
        let allocation = pool.take(device, self.len)?;
        self.allocation = Some(allocation);
        Ok(allocation)
    }

    pub(crate) fn upload(
        &mut self,
        device: &mut dyn GpuDevice,
        pool: &mut SlabPool,
    ) -> Result<Allocation, HalError> {
        let allocation = self.allocate(device, pool)?;
        if self.state == Residency::HostOnly {
            device.upload(allocation, &self.host)?;
            self.state = if allocation.shared {
                Residency::Unified
            } else {
                Residency::Synced
            };
        }
        Ok(allocation)
    }

    pub(crate) fn device_wrote(&mut self, allocation: Allocation) {
        self.state = if allocation.shared {
            Residency::Unified
        } else {
            Residency::DeviceOnly
        };
    }

    pub(crate) fn download(
        &mut self,
        device: &mut dyn GpuDevice,
        allocation: Allocation,
    ) -> Result<(), HalError> {
        if self.host_bytes().is_some() {
            return Ok(());
        }
        self.host.resize(self.len, 0);
        device.download(allocation, &mut self.host)?;
        self.state = Residency::Synced;
        Ok(())
    }

    pub(crate) fn into_host(self) -> Vec<u8> {
        debug_assert!(self.allocation.is_none());
        self.host
    }

    pub(crate) fn release(
        &mut self,
        device: &mut dyn GpuDevice,
        pool: &mut SlabPool,
        reusable: bool,
    ) {
        if let Some(allocation) = self.allocation.take() {
            pool.release(device, allocation, reusable);
        }
        self.state = Residency::HostOnly;
    }
}

/// Power-of-two device allocations are recycled within a bounded budget.
#[derive(Default)]
pub(crate) struct SlabPool {
    slabs: BTreeMap<usize, Vec<Allocation>>,
    cached: usize,
}

impl SlabPool {
    const LIMIT: usize = 64 * 1024 * 1024;

    fn take(&mut self, device: &mut dyn GpuDevice, len: usize) -> Result<Allocation, HalError> {
        let size = len
            .max(4)
            .checked_next_power_of_two()
            .ok_or(HalError::OutOfMemory)?;
        if let Some(allocation) = self.slabs.get_mut(&size).and_then(Vec::pop) {
            self.cached -= size;
            return Ok(allocation);
        }
        match device.allocate(size) {
            Err(HalError::OutOfMemory) if self.cached > 0 => {
                self.clear(device);
                device.allocate(size)
            }
            result => result,
        }
    }

    fn release(&mut self, device: &mut dyn GpuDevice, allocation: Allocation, reusable: bool) {
        if reusable && allocation.size <= Self::LIMIT - self.cached {
            self.cached += allocation.size;
            self.slabs
                .entry(allocation.size)
                .or_default()
                .push(allocation);
        } else {
            device.free(allocation);
        }
    }

    pub(crate) fn clear(&mut self, device: &mut dyn GpuDevice) {
        for allocation in std::mem::take(&mut self.slabs).into_values().flatten() {
            device.free(allocation);
        }
        self.cached = 0;
    }
}
