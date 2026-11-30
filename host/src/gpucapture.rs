//! GPU-side capture buffers for ext-image-copy-capture.
//!
//! With shared-memory buffers Hyprland reads the output back to the CPU
//! inside its render loop (about 13 ms for 2200x1440 on NVIDIA), which caps
//! the virtual monitor at roughly 40 Hz. Instead we allocate two GPU images
//! with Vulkan, export them as dmabufs for the compositor to copy into (a fast
//! GPU blit), and read the frame back ourselves with a GPU copy into
//! host-cached memory, outside the compositor's render loop.

#![allow(unsafe_op_in_unsafe_fn)] // the Vulkan setup is one unsafe sequence

use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use log::{debug, info};
use std::ffi::CStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// DRM_FORMAT_XRGB8888 ('XR24'): B,G,R,X bytes in memory, = VK_FORMAT_B8G8R8A8_UNORM.
pub const DRM_XRGB8888: u32 = 0x3432_5258;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
/// Usage of the capture images (an importer must use the same): read back
/// with a copy, rendered into by the compositor, sampled by PyroWave.
pub const CAPTURE_IMAGE_USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::TRANSFER_SRC.as_raw()
        | vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw()
        | vk::ImageUsageFlags::SAMPLED.as_raw(),
);
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// One exported image plus the host memory its frames are read back into.
pub struct GpuBuffer {
    image: vk::Image,
    memory: vk::DeviceMemory,
    staging: vk::Buffer,
    staging_memory: vk::DeviceMemory,
    staging_ptr: *const u8,
    staging_coherent: bool,
    cmd: vk::CommandBuffer,
    /// The dmabuf handed to the compositor.
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
}

pub struct GpuCapture {
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    fence: vk::Fence,
    pub width: u32,
    pub height: u32,
    pub buffers: Vec<GpuBuffer>,
    /// Unique per set of images, so importers know when to re-import.
    pub generation: u64,
}

// The raw pointers are only used from the capture thread that owns this.
unsafe impl Send for GpuCapture {}

impl GpuCapture {
    /// Create `count` exportable images of `width`x`height` XRGB8888 using one
    /// of the compositor's `modifiers`.
    pub fn new(width: u32, height: u32, modifiers: &[u64], count: usize) -> Result<Self> {
        unsafe { Self::new_inner(width, height, modifiers, count) }
    }

    unsafe fn new_inner(width: u32, height: u32, modifiers: &[u64], count: usize) -> Result<Self> {
        let entry = ash::Entry::load().context("loading Vulkan")?;
        let app = vk::ApplicationInfo::default()
            .application_name(c"inkwire-host")
            .api_version(vk::API_VERSION_1_2);
        let instance = entry
            .create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app),
                None,
            )
            .context("vkCreateInstance")?;
        let want: [&CStr; 4] = [
            ash::khr::external_memory_fd::NAME,
            ash::ext::external_memory_dma_buf::NAME,
            ash::ext::image_drm_format_modifier::NAME,
            ash::ext::queue_family_foreign::NAME,
        ];
        // A device with the extensions and a queue that can copy.
        let mut chosen = None;
        for pd in instance.enumerate_physical_devices()? {
            let exts = instance.enumerate_device_extension_properties(pd)?;
            let has = |n: &CStr| exts.iter().any(|e| e.extension_name_as_c_str() == Ok(n));
            if !want.iter().all(|n| has(n)) {
                continue;
            }
            let qf = instance
                .get_physical_device_queue_family_properties(pd)
                .iter()
                .position(|q| {
                    q.queue_flags.intersects(
                        vk::QueueFlags::GRAPHICS
                            | vk::QueueFlags::COMPUTE
                            | vk::QueueFlags::TRANSFER,
                    )
                });
            if let Some(qf) = qf {
                chosen = Some((pd, qf as u32));
                break;
            }
        }
        let Some((pd, qf)) = chosen else {
            instance.destroy_instance(None);
            bail!("no Vulkan device with dmabuf export support");
        };
        let props = instance.get_physical_device_properties(pd);
        let name = props
            .device_name_as_c_str()
            .unwrap_or(c"?")
            .to_string_lossy()
            .into_owned();

        // Modifiers the device can use for B8G8R8A8 as a copy source that the
        // compositor also accepts (single plane only).
        let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fp2 = vk::FormatProperties2::default().push_next(&mut mod_list);
        instance.get_physical_device_format_properties2(pd, vk::Format::B8G8R8A8_UNORM, &mut fp2);
        let n = mod_list.drm_format_modifier_count as usize;
        let mut mods = vec![vk::DrmFormatModifierPropertiesEXT::default(); n];
        let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut mods);
        let mut fp2 = vk::FormatProperties2::default().push_next(&mut mod_list);
        instance.get_physical_device_format_properties2(pd, vk::Format::B8G8R8A8_UNORM, &mut fp2);
        let usable: Vec<u64> = mods
            .iter()
            .filter(|m| {
                m.drm_format_modifier_plane_count == 1
                    && m.drm_format_modifier_tiling_features.contains(
                        vk::FormatFeatureFlags::TRANSFER_SRC
                            | vk::FormatFeatureFlags::COLOR_ATTACHMENT
                            | vk::FormatFeatureFlags::SAMPLED_IMAGE,
                    )
                    && modifiers.contains(&m.drm_format_modifier)
                    && m.drm_format_modifier != DRM_FORMAT_MOD_INVALID
            })
            .map(|m| m.drm_format_modifier)
            .collect();
        if usable.is_empty() {
            instance.destroy_instance(None);
            bail!(
                "no dmabuf modifier both the GPU and the compositor support (compositor: {modifiers:x?})"
            );
        }

        let prio = [1.0f32];
        let qinfo = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(qf)
            .queue_priorities(&prio)];
        let ext_ptrs: Vec<_> = want.iter().map(|n| n.as_ptr()).collect();
        let device = instance
            .create_device(
                pd,
                &vk::DeviceCreateInfo::default()
                    .queue_create_infos(&qinfo)
                    .enabled_extension_names(&ext_ptrs),
                None,
            )
            .context("vkCreateDevice")?;
        let queue = device.get_device_queue(qf, 0);
        let pool = device.create_command_pool(
            &vk::CommandPoolCreateInfo::default().queue_family_index(qf),
            None,
        )?;
        let fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
        let mut me = GpuCapture {
            _entry: entry,
            instance,
            device,
            queue,
            pool,
            fence,
            width,
            height,
            buffers: vec![],
            generation: GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        };
        let mem_props = me.instance.get_physical_device_memory_properties(pd);
        for _ in 0..count {
            let b = me.create_buffer(&usable, &mem_props, qf)?;
            me.buffers.push(b);
        }
        info!(
            "capture: GPU dmabufs on {name} ({}x{}, modifier {:#x}, stride {})",
            width, height, me.buffers[0].modifier, me.buffers[0].stride
        );
        Ok(me)
    }

    unsafe fn create_buffer(
        &self,
        usable: &[u64],
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        qf: u32,
    ) -> Result<GpuBuffer> {
        let d = &self.device;
        let (w, h) = (self.width, self.height);
        let mut ext_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut mod_info =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(usable);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::B8G8R8A8_UNORM)
            .extent(vk::Extent3D {
                width: w,
                height: h,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(CAPTURE_IMAGE_USAGE)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_info)
            .push_next(&mut mod_info);
        let image = d
            .create_image(&info, None)
            .context("creating the capture image")?;
        let req = d.get_image_memory_requirements(image);
        let type_index = find_memory(
            mem_props,
            req.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .or_else(|| {
            find_memory(
                mem_props,
                req.memory_type_bits,
                vk::MemoryPropertyFlags::empty(),
            )
        })
        .ok_or_else(|| anyhow!("no memory type for the capture image"))?;
        let mut export = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(type_index)
            .push_next(&mut export)
            .push_next(&mut dedicated);
        let memory = d.allocate_memory(&alloc, None)?;
        d.bind_image_memory(image, memory, 0)?;

        let mut mp = vk::ImageDrmFormatModifierPropertiesEXT::default();
        ash::ext::image_drm_format_modifier::Device::new(&self.instance, d)
            .get_image_drm_format_modifier_properties(image, &mut mp)?;
        let layout = d.get_image_subresource_layout(
            image,
            vk::ImageSubresource {
                aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                mip_level: 0,
                array_layer: 0,
            },
        );
        let fd = ash::khr::external_memory_fd::Device::new(&self.instance, d)
            .get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(memory)
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
            )
            .context("exporting the capture image")?;
        let fd = OwnedFd::from_raw_fd(fd);

        // Host-side copy of a frame, tightly packed (stride = width * 4).
        let size = w as u64 * h as u64 * 4;
        let staging = d.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(size)
                .usage(vk::BufferUsageFlags::TRANSFER_DST)
                .sharing_mode(vk::SharingMode::EXCLUSIVE),
            None,
        )?;
        let sreq = d.get_buffer_memory_requirements(staging);
        let cached = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED;
        let (stype, coherent) = match find_memory(mem_props, sreq.memory_type_bits, cached) {
            Some(t) => (
                t,
                mem_props.memory_types[t as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::HOST_COHERENT),
            ),
            None => (
                find_memory(
                    mem_props,
                    sreq.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
                .ok_or_else(|| anyhow!("no host-visible memory"))?,
                true,
            ),
        };
        let staging_memory = d.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(sreq.size)
                .memory_type_index(stype),
            None,
        )?;
        d.bind_buffer_memory(staging, staging_memory, 0)?;
        let staging_ptr = d.map_memory(
            staging_memory,
            0,
            vk::WHOLE_SIZE,
            vk::MemoryMapFlags::empty(),
        )? as *const u8;

        // Recorded once: take the image from the compositor (foreign queue),
        // copy it to the staging buffer, hand it back.
        let cmd = d.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(self.pool)
                .command_buffer_count(1),
        )?[0];
        d.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())?;
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let acquire = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .dst_queue_family_index(qf)
            .image(image)
            .subresource_range(range);
        d.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[acquire],
        );
        let region = vk::BufferImageCopy::default()
            .buffer_row_length(w)
            .buffer_image_height(h)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width: w,
                height: h,
                depth: 1,
            });
        d.cmd_copy_image_to_buffer(
            cmd,
            image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            staging,
            &[region],
        );
        let release = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_READ)
            .dst_access_mask(vk::AccessFlags::empty())
            .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(qf)
            .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .image(image)
            .subresource_range(range);
        let host = vk::BufferMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .buffer(staging)
            .size(vk::WHOLE_SIZE);
        d.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            vk::DependencyFlags::empty(),
            &[],
            &[host],
            &[release],
        );
        d.end_command_buffer(cmd)?;

        Ok(GpuBuffer {
            image,
            memory,
            staging,
            staging_memory,
            staging_ptr,
            staging_coherent: coherent,
            cmd,
            fd,
            offset: layout.offset as u32,
            stride: layout.row_pitch as u32,
            modifier: mp.drm_format_modifier,
        })
    }

    /// The compositor finished copying into buffer `i`: wait for its GPU work
    /// on the dmabuf, then copy the image to host memory (see `data`).
    pub fn read(&self, i: usize) -> Result<()> {
        let b = &self.buffers[i];
        let t0 = crate::proto::now_us();
        wait_dmabuf_writes(b.fd.as_raw_fd());
        unsafe {
            let d = &self.device;
            let cmds = [b.cmd];
            d.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&cmds)],
                self.fence,
            )?;
            d.wait_for_fences(&[self.fence], true, 1_000_000_000)?;
            d.reset_fences(&[self.fence])?;
            if !b.staging_coherent {
                d.invalidate_mapped_memory_ranges(&[vk::MappedMemoryRange::default()
                    .memory(b.staging_memory)
                    .size(vk::WHOLE_SIZE)])?;
            }
            debug!("gpu readback {} us", crate::proto::now_us() - t0);
        }
        Ok(())
    }

    /// Pixels of buffer `i` as of its last `read` (B,G,R,X; stride = width * 4).
    pub fn data(&self, i: usize) -> &[u8] {
        let b = &self.buffers[i];
        unsafe {
            std::slice::from_raw_parts(
                b.staging_ptr,
                self.width as usize * self.height as usize * 4,
            )
        }
    }
}

impl Drop for GpuCapture {
    fn drop(&mut self) {
        unsafe {
            let d = &self.device;
            let _ = d.device_wait_idle();
            for b in self.buffers.drain(..) {
                d.unmap_memory(b.staging_memory);
                d.destroy_buffer(b.staging, None);
                d.free_memory(b.staging_memory, None);
                d.destroy_image(b.image, None);
                d.free_memory(b.memory, None);
            }
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.pool, None);
            d.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

fn find_memory(
    props: &vk::PhysicalDeviceMemoryProperties,
    bits: u32,
    flags: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..props.memory_type_count).find(|&i| {
        bits & (1 << i) != 0
            && props.memory_types[i as usize]
                .property_flags
                .contains(flags)
    })
}

/// Wait (briefly) for pending GPU writes to a dmabuf: export its implicit
/// write fence as a sync_file and poll it. "ready" from the compositor can
/// arrive before its blit has finished on the GPU.
fn wait_dmabuf_writes(fd: i32) {
    #[repr(C)]
    struct ExportSyncFile {
        flags: u32,
        fd: i32,
    }
    // DMA_BUF_IOCTL_EXPORT_SYNC_FILE = _IOWR('b', 2, struct dma_buf_export_sync_file)
    const IOCTL: libc::c_ulong = (3 << 30)
        | ((std::mem::size_of::<ExportSyncFile>() as libc::c_ulong) << 16)
        | ((b'b' as libc::c_ulong) << 8)
        | 2;
    const DMA_BUF_SYNC_READ: u32 = 1;
    let mut arg = ExportSyncFile {
        flags: DMA_BUF_SYNC_READ,
        fd: -1,
    };
    if unsafe { libc::ioctl(fd, IOCTL, &mut arg) } != 0 || arg.fd < 0 {
        return; // old kernel: nothing to wait on
    }
    let sync = unsafe { OwnedFd::from_raw_fd(arg.fd) };
    let mut p = libc::pollfd {
        fd: sync.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut p, 1, 100) };
}
