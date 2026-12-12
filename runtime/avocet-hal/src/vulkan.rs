use crate::buffer::Allocation;
use crate::dispatch::{GpuDevice, HalError, Kernel, Scalar, scalar_block};
use crate::{Backend, DeviceCaps};
use ash::{Entry, Instance, vk};
use std::collections::HashMap;
use std::ffi::CString;

struct Owner {
    instance: Instance,
    _library: libloading::Library,
}

impl Drop for Owner {
    fn drop(&mut self) {
        unsafe { self.instance.destroy_instance(None) };
    }
}

struct Buffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    visible: bool,
}

struct Pipeline {
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
    descriptors: vk::DescriptorSetLayout,
}

pub(crate) struct Vulkan {
    device: ash::Device,
    queue: vk::Queue,
    commands: vk::CommandPool,
    memory: vk::PhysicalDeviceMemoryProperties,
    limits: vk::PhysicalDeviceLimits,
    caps: DeviceCaps,
    features: vk::PhysicalDeviceFeatures,
    buffers: HashMap<u64, Buffer>,
    pipelines: HashMap<usize, Pipeline>,
    next_id: u64,
    _owner: Owner,
}

struct Adapter {
    owner: Owner,
    physical: vk::PhysicalDevice,
    family: u32,
    limits: vk::PhysicalDeviceLimits,
    memory: vk::PhysicalDeviceMemoryProperties,
    caps: DeviceCaps,
}

impl Adapter {
    fn discover() -> Result<Self, HalError> {
        let allow_software = std::env::var("AVOCET_VULKAN_ALLOW_SOFTWARE").as_deref() == Ok("1");
        unsafe {
            let name = if cfg!(windows) {
                "vulkan-1.dll"
            } else {
                "libvulkan.so.1"
            };
            let library =
                crate::probe::native::open_driver(name).map_err(|_| HalError::Unavailable)?;
            let get_instance_proc_addr = *library
                .get(b"vkGetInstanceProcAddr")
                .map_err(|_| HalError::Unavailable)?;
            let entry = Entry::from_static_fn(ash::StaticFn {
                get_instance_proc_addr,
            });
            let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
            let instance = entry
                .create_instance(
                    &vk::InstanceCreateInfo::default().application_info(&app),
                    None,
                )
                .map_err(error)?;
            let owner = Owner {
                instance,
                _library: library,
            };
            let instance = &owner.instance;
            let (physical, family, props) = instance
                .enumerate_physical_devices()
                .map_err(error)?
                .into_iter()
                .filter_map(|physical| {
                    let props = instance.get_physical_device_properties(physical);
                    if props.api_version < vk::API_VERSION_1_1
                        || (!allow_software && props.device_type == vk::PhysicalDeviceType::CPU)
                    {
                        return None;
                    }
                    let family = instance
                        .get_physical_device_queue_family_properties(physical)
                        .iter()
                        .position(|q| {
                            q.queue_count > 0 && q.queue_flags.contains(vk::QueueFlags::COMPUTE)
                        })?;
                    Some((physical, family as u32, props))
                })
                .min_by_key(|(_, _, props)| match props.device_type {
                    vk::PhysicalDeviceType::DISCRETE_GPU => 0,
                    vk::PhysicalDeviceType::CPU => 2,
                    _ => 1,
                })
                .ok_or(HalError::Unavailable)?;
            let memory = instance.get_physical_device_memory_properties(physical);
            let memory_bytes = memory.memory_heaps[..memory.memory_heap_count as usize]
                .iter()
                .filter(|heap| heap.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL))
                .map(|heap| heap.size)
                .sum();
            let caps = DeviceCaps {
                backend: Backend::Vulkan,
                unified_memory: u32::from(matches!(
                    props.device_type,
                    vk::PhysicalDeviceType::INTEGRATED_GPU | vk::PhysicalDeviceType::CPU
                )),
                memory_bytes,
                max_threads_per_block: props
                    .limits
                    .max_compute_work_group_invocations
                    .min(props.limits.max_compute_work_group_size[0]),
                compute_major: 0,
                compute_minor: 0,
            };
            Ok(Self {
                owner,
                physical,
                family,
                limits: props.limits,
                memory,
                caps,
            })
        }
    }
}

impl Vulkan {
    pub(crate) fn probe() -> Option<DeviceCaps> {
        Some(Adapter::discover().ok()?.caps)
    }

    pub(crate) fn open() -> Result<Self, HalError> {
        unsafe {
            let Adapter {
                owner,
                physical,
                family,
                limits,
                memory,
                caps,
            } = Adapter::discover()?;
            let instance = &owner.instance;
            let available = instance.get_physical_device_features(physical);
            let features = vk::PhysicalDeviceFeatures {
                shader_int64: available.shader_int64,
                shader_float64: available.shader_float64,
                ..Default::default()
            };
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&[1.0])];
            let device = instance
                .create_device(
                    physical,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&queues)
                        .enabled_features(&features),
                    None,
                )
                .map_err(error)?;
            let queue = device.get_device_queue(family, 0);
            let commands = match device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::TRANSIENT),
                None,
            ) {
                Ok(commands) => commands,
                Err(err) => {
                    device.destroy_device(None);
                    return Err(error(err));
                }
            };
            Ok(Self {
                device,
                queue,
                commands,
                memory,
                limits,
                caps,
                features,
                buffers: HashMap::new(),
                pipelines: HashMap::new(),
                next_id: 1,
                _owner: owner,
            })
        }
    }

    fn create_buffer(&self, bytes: usize, staging: bool) -> Result<Buffer, HalError> {
        let required =
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let local = vk::MemoryPropertyFlags::DEVICE_LOCAL;
        let usage = vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST;
        let usage = if staging {
            usage
        } else {
            usage | vk::BufferUsageFlags::STORAGE_BUFFER
        };
        let info = vk::BufferCreateInfo::default()
            .size(bytes as u64)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        unsafe {
            let buffer = self.device.create_buffer(&info, None).map_err(error)?;
            let result = (|| {
                let need = self.device.get_buffer_memory_requirements(buffer);
                let options = if staging {
                    [required, required]
                } else if self.caps.unified_memory != 0 {
                    [required | local, required]
                } else {
                    [local, required]
                };
                let (index, flags) = options
                    .into_iter()
                    .find_map(|wanted| {
                        self.memory.memory_types[..self.memory.memory_type_count as usize]
                            .iter()
                            .enumerate()
                            .find(|(i, ty)| {
                                need.memory_type_bits & (1 << i) != 0
                                    && ty.property_flags.contains(wanted)
                            })
                            .map(|(i, ty)| (i as u32, ty.property_flags))
                    })
                    .ok_or(HalError::Unavailable)?;
                let memory = self
                    .device
                    .allocate_memory(
                        &vk::MemoryAllocateInfo::default()
                            .allocation_size(need.size)
                            .memory_type_index(index),
                        None,
                    )
                    .map_err(error)?;
                if let Err(err) = self.device.bind_buffer_memory(buffer, memory, 0) {
                    self.device.free_memory(memory, None);
                    return Err(error(err));
                }
                Ok(Buffer {
                    buffer,
                    memory,
                    visible: flags.contains(required),
                })
            })();
            if result.is_err() {
                self.device.destroy_buffer(buffer, None);
            }
            result
        }
    }

    fn free_buffer(&self, buffer: Buffer) {
        unsafe {
            self.device.destroy_buffer(buffer.buffer, None);
            self.device.free_memory(buffer.memory, None);
        }
    }

    fn submit(&self, record: impl FnOnce(vk::CommandBuffer)) -> Result<(), HalError> {
        unsafe {
            let cmd = self
                .device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(self.commands)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                )
                .map_err(error)?[0];
            let result = (|| {
                self.device
                    .begin_command_buffer(
                        cmd,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )
                    .map_err(error)?;
                record(cmd);
                self.device.end_command_buffer(cmd).map_err(error)?;
                self.device
                    .queue_submit(
                        self.queue,
                        &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                        vk::Fence::null(),
                    )
                    .map_err(error)?;
                self.device.queue_wait_idle(self.queue).map_err(error)
            })();
            self.device.free_command_buffers(self.commands, &[cmd]);
            result
        }
    }

    fn barrier(&self, cmd: vk::CommandBuffer, src: vk::AccessFlags, dst: vk::AccessFlags) {
        unsafe {
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::ALL_COMMANDS | vk::PipelineStageFlags::HOST,
                vk::PipelineStageFlags::ALL_COMMANDS | vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[vk::MemoryBarrier::default()
                    .src_access_mask(src)
                    .dst_access_mask(dst)],
                &[],
                &[],
            );
        }
    }

    fn copy(&self, src: &Buffer, dst: &Buffer, size: usize) -> Result<(), HalError> {
        self.submit(|cmd| unsafe {
            self.barrier(
                cmd,
                vk::AccessFlags::MEMORY_WRITE,
                vk::AccessFlags::TRANSFER_READ,
            );
            self.device.cmd_copy_buffer(
                cmd,
                src.buffer,
                dst.buffer,
                &[vk::BufferCopy::default().size(size as u64)],
            );
            self.barrier(
                cmd,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::HOST_READ,
            );
        })
    }

    fn mapped(
        &self,
        buffer: &Buffer,
        len: usize,
        access: impl FnOnce(*mut u8),
    ) -> Result<(), HalError> {
        unsafe {
            let ptr = self
                .device
                .map_memory(buffer.memory, 0, len as u64, vk::MemoryMapFlags::empty())
                .map_err(error)?;
            access(ptr.cast());
            self.device.unmap_memory(buffer.memory);
            Ok(())
        }
    }

    fn create_pipeline(&self, kernel: &Kernel) -> Result<Pipeline, HalError> {
        if kernel.push_size > self.limits.max_push_constants_size as usize {
            return Err(HalError::Unavailable);
        }
        for ty in kernel
            .layout
            .inputs
            .iter()
            .chain(&kernel.layout.captures)
            .chain([&kernel.layout.output])
        {
            if (*ty == Scalar::F64 && self.features.shader_float64 == 0)
                || (*ty == Scalar::I64 && self.features.shader_int64 == 0)
            {
                return Err(HalError::Unavailable);
            }
        }
        let words = ash::util::read_spv(&mut std::io::Cursor::new(kernel.spirv))
            .map_err(|_| HalError::InvalidKernel)?;
        let entry = CString::new(kernel.name.as_str()).map_err(|_| HalError::InvalidKernel)?;
        let stages = vk::ShaderStageFlags::COMPUTE;
        let bindings: Vec<_> = (0..=kernel.layout.inputs.len())
            .map(|i| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(i as u32)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(stages)
            })
            .collect();
        unsafe {
            let descriptors = self
                .device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .map_err(error)?;
            let layout = match self.device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&[descriptors])
                    .push_constant_ranges(&[vk::PushConstantRange::default()
                        .stage_flags(stages)
                        .size(kernel.push_size as u32)]),
                None,
            ) {
                Ok(layout) => layout,
                Err(err) => {
                    self.device.destroy_descriptor_set_layout(descriptors, None);
                    return Err(error(err));
                }
            };
            let result = (|| {
                let shader = self
                    .device
                    .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
                    .map_err(error)?;
                let stage = vk::PipelineShaderStageCreateInfo::default()
                    .module(shader)
                    .stage(stages)
                    .name(&entry);
                let result = self.device.create_compute_pipelines(
                    vk::PipelineCache::null(),
                    &[vk::ComputePipelineCreateInfo::default()
                        .layout(layout)
                        .stage(stage)],
                    None,
                );
                self.device.destroy_shader_module(shader, None);
                match result {
                    Ok(pipelines) => Ok(Pipeline {
                        pipeline: pipelines[0],
                        layout,
                        descriptors,
                    }),
                    Err((pipelines, err)) => {
                        for pipeline in pipelines {
                            self.device.destroy_pipeline(pipeline, None);
                        }
                        Err(error(err))
                    }
                }
            })();
            if result.is_err() {
                self.device.destroy_pipeline_layout(layout, None);
                self.device.destroy_descriptor_set_layout(descriptors, None);
            }
            result
        }
    }
}

fn error(err: vk::Result) -> HalError {
    if matches!(
        err,
        vk::Result::ERROR_OUT_OF_DEVICE_MEMORY | vk::Result::ERROR_OUT_OF_HOST_MEMORY
    ) {
        HalError::OutOfMemory
    } else {
        HalError::Driver(format!("Vulkan error {err}"))
    }
}

impl GpuDevice for Vulkan {
    fn caps(&self) -> DeviceCaps {
        self.caps
    }

    fn allocate(&mut self, size: usize) -> Result<Allocation, HalError> {
        if size > self.limits.max_storage_buffer_range as usize {
            return Err(HalError::Unavailable);
        }
        let buffer = self.create_buffer(size, false)?;
        let id = self.next_id;
        self.next_id += 1;
        let shared = buffer.visible && self.caps.unified_memory != 0;
        self.buffers.insert(id, buffer);
        Ok(Allocation { id, shared, size })
    }

    fn free(&mut self, allocation: Allocation) {
        if let Some(buffer) = self.buffers.remove(&allocation.id) {
            self.free_buffer(buffer);
        }
    }

    fn upload(&mut self, allocation: Allocation, bytes: &[u8]) -> Result<(), HalError> {
        let buffer = &self.buffers[&allocation.id];
        let write = |buffer| {
            self.mapped(buffer, bytes.len(), |ptr| unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            })
        };
        if buffer.visible {
            return write(buffer);
        }
        let staging = self.create_buffer(bytes.len(), true)?;
        let result = write(&staging).and_then(|()| self.copy(&staging, buffer, bytes.len()));
        self.free_buffer(staging);
        result
    }

    fn download(&mut self, allocation: Allocation, bytes: &mut [u8]) -> Result<(), HalError> {
        let buffer = &self.buffers[&allocation.id];
        let len = bytes.len();
        let mut read = |buffer| {
            self.mapped(buffer, len, |ptr| unsafe {
                std::ptr::copy_nonoverlapping(ptr, bytes.as_mut_ptr(), len);
            })
        };
        if buffer.visible {
            return read(buffer);
        }
        let staging = self.create_buffer(len, true)?;
        let result = self
            .copy(buffer, &staging, len)
            .and_then(|()| read(&staging));
        self.free_buffer(staging);
        result
    }

    fn launch(
        &mut self,
        kernel: &Kernel,
        inputs: &[Allocation],
        output: Allocation,
        n: u32,
        captures: &[u64],
    ) -> Result<(), HalError> {
        let groups = n.div_ceil(kernel.block_size);
        if groups > self.limits.max_compute_work_group_count[0] {
            return Err(HalError::Unavailable);
        }
        let push = scalar_block(n, &kernel.layout.captures, captures, kernel.push_size)?;
        let key = kernel.spirv.as_ptr() as usize;
        if !self.pipelines.contains_key(&key) {
            let pipeline = self.create_pipeline(kernel)?;
            self.pipelines.insert(key, pipeline);
        }
        let pipeline = &self.pipelines[&key];
        let infos: Vec<_> = inputs
            .iter()
            .chain([&output])
            .map(|allocation| {
                [vk::DescriptorBufferInfo::default()
                    .buffer(self.buffers[&allocation.id].buffer)
                    .range(allocation.size as u64)]
            })
            .collect();
        unsafe {
            let pool = self
                .device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(1)
                        .pool_sizes(&[vk::DescriptorPoolSize::default()
                            .ty(vk::DescriptorType::STORAGE_BUFFER)
                            .descriptor_count(infos.len() as u32)]),
                    None,
                )
                .map_err(error)?;
            let result = (|| {
                let set = self
                    .device
                    .allocate_descriptor_sets(
                        &vk::DescriptorSetAllocateInfo::default()
                            .descriptor_pool(pool)
                            .set_layouts(&[pipeline.descriptors]),
                    )
                    .map_err(error)?[0];
                let writes: Vec<_> = infos
                    .iter()
                    .enumerate()
                    .map(|(i, info)| {
                        vk::WriteDescriptorSet::default()
                            .dst_set(set)
                            .dst_binding(i as u32)
                            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                            .buffer_info(info)
                    })
                    .collect();
                self.device.update_descriptor_sets(&writes, &[]);
                self.submit(|cmd| {
                    self.barrier(
                        cmd,
                        vk::AccessFlags::MEMORY_WRITE,
                        vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                    );
                    self.device.cmd_bind_pipeline(
                        cmd,
                        vk::PipelineBindPoint::COMPUTE,
                        pipeline.pipeline,
                    );
                    self.device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::COMPUTE,
                        pipeline.layout,
                        0,
                        &[set],
                        &[],
                    );
                    self.device.cmd_push_constants(
                        cmd,
                        pipeline.layout,
                        vk::ShaderStageFlags::COMPUTE,
                        0,
                        &push,
                    );
                    self.device.cmd_dispatch(cmd, groups, 1, 1);
                    self.barrier(
                        cmd,
                        vk::AccessFlags::SHADER_WRITE,
                        vk::AccessFlags::HOST_READ | vk::AccessFlags::TRANSFER_READ,
                    );
                })
            })();
            self.device.destroy_descriptor_pool(pool, None);
            result
        }
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        for buffer in std::mem::take(&mut self.buffers).into_values() {
            self.free_buffer(buffer);
        }
        unsafe {
            for pipeline in self.pipelines.values() {
                self.device.destroy_pipeline(pipeline.pipeline, None);
                self.device.destroy_pipeline_layout(pipeline.layout, None);
                self.device
                    .destroy_descriptor_set_layout(pipeline.descriptors, None);
            }
            self.device.destroy_command_pool(self.commands, None);
            self.device.destroy_device(None);
        }
    }
}
