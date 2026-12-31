use super::{Context, Device, Image, TARGET};
use ash::{ext, khr, vk};
use std::{
    fs::File,
    os::fd::{AsRawFd, IntoRawFd},
    sync::{Arc, atomic::Ordering},
};
use wgpu::hal::api::Vulkan;

const DMA_BUF: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
const EXTENSIONS: [&std::ffi::CStr; 3] = [
    khr::external_memory_fd::NAME,
    ext::external_memory_dma_buf::NAME,
    ext::queue_family_foreign::NAME,
];

pub(super) fn open(
    adapter: &wgpu::Adapter,
    desc: &wgpu::DeviceDescriptor<'_>,
) -> Option<(wgpu::Device, wgpu::Queue)> {
    let vk = unsafe { adapter.as_hal::<Vulkan>() }?;
    if vk.shared_instance().instance_api_version() < vk::API_VERSION_1_1
        || !EXTENSIONS
            .iter()
            .all(|ext| vk.physical_device_capabilities().supports_extension(ext))
    {
        return None;
    }
    // Keep wgpu's features and queues. VA drivers need FOREIGN ownership even
    // when using the same render node as Vulkan.
    let device = unsafe {
        vk.open_with_callback(
            desc.required_features,
            &desc.memory_hints,
            Some(Box::new(|info| {
                info.extensions.push(ext::queue_family_foreign::NAME)
            })),
        )
    }
    .ok()?;
    drop(vk);
    unsafe { adapter.create_device_from_hal::<Vulkan>(device, desc) }.ok()
}

pub struct CaptureBuffer {
    context: Arc<Context>,
    buffer: wgpu::Buffer,
    raw: vk::Buffer,
    width: u32,
    height: u32,
    stride: u32,
}

impl Device {
    pub fn capture_node(&self) -> Option<u64> {
        let node = self.drm_device()?;
        let vk = unsafe { self.context.device.as_hal::<Vulkan>() }?;
        if !EXTENSIONS
            .iter()
            .all(|ext| vk.enabled_device_extensions().contains(ext))
        {
            return None;
        }
        let info = vk::PhysicalDeviceExternalBufferInfo::default()
            .usage(vk::BufferUsageFlags::TRANSFER_DST)
            .handle_type(DMA_BUF);
        let mut properties = vk::ExternalBufferProperties::default();
        unsafe {
            vk.shared_instance()
                .raw_instance()
                .get_physical_device_external_buffer_properties(
                    vk.raw_physical_device(),
                    &info,
                    &mut properties,
                );
        }
        let flags = properties
            .external_memory_properties
            .external_memory_features;
        (flags.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
            && !flags.contains(vk::ExternalMemoryFeatureFlags::DEDICATED_ONLY))
        .then_some(node)
    }

    /// Import a private, initialized, linear XRGB capture slot, not a client texture.
    pub fn capture_buffer(
        &self,
        file: File,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Option<CaptureBuffer> {
        self.check().ok()?;
        self.capture_node()?;
        let size = u64::from(stride) * u64::from(height);
        let bytes = file.metadata().ok()?.len();
        if size == 0
            || width == 0
            || stride < width.checked_mul(4)?
            || !stride.is_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            || size > self.context.device.limits().max_buffer_size
            || size > bytes
        {
            return None;
        }
        let vk = unsafe { self.context.device.as_hal::<Vulkan>() }?;
        let device = vk.raw_device();
        let external =
            khr::external_memory_fd::Device::new(vk.shared_instance().raw_instance(), device);
        let mut fd_info = vk::MemoryFdPropertiesKHR::default();
        unsafe { external.get_memory_fd_properties(DMA_BUF, file.as_raw_fd(), &mut fd_info) }
            .ok()?;
        // Import as a buffer: a VkImage's initial UNDEFINED layout cannot
        // preserve the contents of an external capture slot.
        let mut export = vk::ExternalMemoryBufferCreateInfo::default().handle_types(DMA_BUF);
        let info = vk::BufferCreateInfo::default()
            .push_next(&mut export)
            .size(size)
            .usage(vk::BufferUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let raw = unsafe { device.create_buffer(&info, None) }.ok()?;
        let req = unsafe { device.get_buffer_memory_requirements(raw) };
        let types = fd_info.memory_type_bits & req.memory_type_bits;
        if types == 0 || req.size > bytes {
            unsafe { device.destroy_buffer(raw, None) };
            return None;
        }
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(DMA_BUF)
            .fd(file.as_raw_fd());
        let alloc = vk::MemoryAllocateInfo::default()
            .push_next(&mut import)
            .allocation_size(req.size)
            .memory_type_index(types.trailing_zeros());
        let Ok(memory) = (unsafe { device.allocate_memory(&alloc, None) }) else {
            unsafe { device.destroy_buffer(raw, None) };
            return None;
        };
        // Vulkan consumes the descriptor only on successful import.
        let _ = file.into_raw_fd();
        if unsafe { device.bind_buffer_memory(raw, memory, 0) }.is_err() {
            unsafe {
                device.destroy_buffer(raw, None);
                device.free_memory(memory, None);
            }
            return None;
        }
        drop(vk);
        let buffer = unsafe {
            self.context.device.create_buffer_from_hal::<Vulkan>(
                wgpu::hal::vulkan::Buffer::from_raw_managed(raw, memory, 0, req.size),
                &wgpu::BufferDescriptor {
                    label: Some("RDP capture"),
                    size,
                    usage: wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
            )
        };
        Some(CaptureBuffer {
            context: self.context.clone(),
            buffer,
            raw,
            width,
            height,
            stride,
        })
    }
}

impl CaptureBuffer {
    pub fn copy(&self, image: &Image) -> bool {
        let ctx = &self.context;
        if ctx.failed.load(Ordering::Relaxed)
            || image.texture.format() != TARGET
            || (image.width(), image.height()) != (self.width, self.height)
        {
            return false;
        }
        let Some(vk) = (unsafe { ctx.device.as_hal::<Vulkan>() }) else {
            return false;
        };
        // HAL records immediately; wgpu records the copy at finish. Separate
        // command buffers guarantee acquire -> copy -> release in one submit.
        let ownership = |acquire: bool| {
            let mut encoder = ctx.device.create_command_encoder(&Default::default());
            let mut barrier = vk::BufferMemoryBarrier::default()
                .buffer(self.raw)
                .size(vk::WHOLE_SIZE);
            let family = vk.queue_family_index();
            barrier = if acquire {
                barrier
                    .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                    .dst_queue_family_index(family)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            } else {
                barrier
                    .src_queue_family_index(family)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            };
            unsafe {
                encoder.as_hal_mut::<Vulkan, _, _>(|cmd| {
                    vk.raw_device().cmd_pipeline_barrier(
                        cmd?.raw_handle(),
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[barrier],
                        &[],
                    );
                    Some(())
                })
            }?;
            Some(encoder.finish())
        };
        let Some(acquire) = ownership(true) else {
            return false;
        };
        let mut encoder = ctx.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            image.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.stride),
                    rows_per_image: None,
                },
            },
            image.texture.size(),
        );
        let Some(release) = ownership(false) else {
            return false;
        };
        drop(vk);
        ctx.submit([acquire, encoder.finish(), release])
            .wait()
            .is_ok()
    }
}
