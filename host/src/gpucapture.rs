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
    queue_family: u32,
    pool: vk::CommandPool,
    fence: vk::Fence,
    pub width: u32,
    pub height: u32,
    pub buffers: Vec<GpuBuffer>,
    /// Unique per set of images, so importers know when to re-import.
    pub generation: u64,
    /// GPU change detection (None: full readback every frame).
    diff: Option<TileDiff>,
}

/// Side of the change-detection tiles (the encoder's tile size).
pub const DIFF_TILE: u32 = 64;

/// GPU change detection: a compute shader compares each capture with a
/// reference copy of the previous frame and copies only changed tiles to a
/// host-visible mirror of the frame (which the CPU encoder reads).
struct TileDiff {
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    desc_pool: vk::DescriptorPool,
    sets: Vec<vk::DescriptorSet>,
    views: Vec<vk::ImageView>,
    sampler: vk::Sampler,
    /// Device-local copy of the last frame, one u32 per pixel.
    reference: (vk::Buffer, vk::DeviceMemory),
    /// The CPU's copy of the frame: only changed tiles are written.
    mirror: HostBuffer,
    /// One u32 per tile: changed this frame.
    flags: HostBuffer,
    cols: u32,
    rows: u32,
    cmd: vk::CommandBuffer,
    /// The reference and mirror hold a complete frame.
    primed: bool,
}

struct HostBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *const u8,
    size: usize,
    coherent: bool,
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
            &vk::CommandPoolCreateInfo::default()
                .queue_family_index(qf)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
            None,
        )?;
        let fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
        let mut me = GpuCapture {
            _entry: entry,
            instance,
            device,
            queue,
            queue_family: qf,
            pool,
            fence,
            width,
            height,
            buffers: vec![],
            generation: GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            diff: None,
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
        if std::env::var("INKWIRE_GPU_DIFF").as_deref() != Ok("0") {
            match me.create_diff(&mem_props) {
                Ok(t) => me.diff = Some(t),
                Err(e) => log::warn!(
                    "GPU change detection unavailable ({e:#}); reading whole frames back"
                ),
            }
        }
        Ok(me)
    }

    unsafe fn host_buffer(
        &self,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        size: usize,
    ) -> Result<HostBuffer> {
        let d = &self.device;
        let buffer = d.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(size as u64)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                .sharing_mode(vk::SharingMode::EXCLUSIVE),
            None,
        )?;
        let req = d.get_buffer_memory_requirements(buffer);
        let cached = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED;
        let (t, coherent) = match find_memory(mem_props, req.memory_type_bits, cached) {
            Some(t) => (
                t,
                mem_props.memory_types[t as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::HOST_COHERENT),
            ),
            None => (
                find_memory(
                    mem_props,
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
                .ok_or_else(|| anyhow!("no host-visible memory"))?,
                true,
            ),
        };
        let memory = d.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(t),
            None,
        )?;
        d.bind_buffer_memory(buffer, memory, 0)?;
        let ptr =
            d.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())? as *const u8;
        Ok(HostBuffer {
            buffer,
            memory,
            ptr,
            size,
            coherent,
        })
    }

    unsafe fn create_diff(
        &self,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
    ) -> Result<TileDiff> {
        let d = &self.device;
        let (w, h) = (self.width, self.height);
        let (cols, rows) = (w.div_ceil(DIFF_TILE), h.div_ceil(DIFF_TILE));
        let px_bytes = w as usize * h as usize * 4;

        let binding = |i: u32, ty: vk::DescriptorType| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(i)
                .descriptor_type(ty)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        };
        let bindings = [
            binding(0, vk::DescriptorType::COMBINED_IMAGE_SAMPLER),
            binding(1, vk::DescriptorType::STORAGE_BUFFER),
            binding(2, vk::DescriptorType::STORAGE_BUFFER),
            binding(3, vk::DescriptorType::STORAGE_BUFFER),
        ];
        let set_layout = d.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
            None,
        )?;
        let push = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .size(16)];
        let set_layouts = [set_layout];
        let pipeline_layout = d.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&set_layouts)
                .push_constant_ranges(&push),
            None,
        )?;
        let spv = include_bytes!(concat!(env!("OUT_DIR"), "/tilediff.comp.spv"));
        let code: Vec<u32> = spv
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        let module =
            d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(module)
            .name(c"main");
        let pipeline = d
            .create_compute_pipelines(
                vk::PipelineCache::null(),
                &[vk::ComputePipelineCreateInfo::default()
                    .stage(stage)
                    .layout(pipeline_layout)],
                None,
            )
            .map_err(|(_, e)| e)?[0];
        d.destroy_shader_module(module, None);

        let sampler = d.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE),
            None,
        )?;

        // Reference frame, on the GPU.
        let rbuf = d.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(px_bytes as u64)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                .sharing_mode(vk::SharingMode::EXCLUSIVE),
            None,
        )?;
        let rreq = d.get_buffer_memory_requirements(rbuf);
        let rtype = find_memory(
            mem_props,
            rreq.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .ok_or_else(|| anyhow!("no device memory for the reference frame"))?;
        let rmem = d.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(rreq.size)
                .memory_type_index(rtype),
            None,
        )?;
        d.bind_buffer_memory(rbuf, rmem, 0)?;
        let mirror = self.host_buffer(mem_props, px_bytes)?;
        let flags = self.host_buffer(mem_props, (cols * rows) as usize * 4)?;

        let n = self.buffers.len() as u32;
        let sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: n,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: 3 * n,
            },
        ];
        let desc_pool = d.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(n)
                .pool_sizes(&sizes),
            None,
        )?;
        let layouts = vec![set_layout; n as usize];
        let sets = d.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(desc_pool)
                .set_layouts(&layouts),
        )?;
        let mut views = vec![];
        for (b, &set) in self.buffers.iter().zip(&sets) {
            let view = d.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(b.image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::B8G8R8A8_UNORM)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            )?;
            views.push(view);
            let img = [vk::DescriptorImageInfo::default()
                .sampler(sampler)
                .image_view(view)
                .image_layout(vk::ImageLayout::GENERAL)];
            let info = |buffer| {
                [vk::DescriptorBufferInfo::default()
                    .buffer(buffer)
                    .range(vk::WHOLE_SIZE)]
            };
            let bufs = [info(rbuf), info(mirror.buffer), info(flags.buffer)];
            let mut writes = vec![
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&img),
            ];
            for (k, b) in bufs.iter().enumerate() {
                writes.push(
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(1 + k as u32)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(b),
                );
            }
            d.update_descriptor_sets(&writes, &[]);
        }
        let cmd = d.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(self.pool)
                .command_buffer_count(1),
        )?[0];
        info!("capture: GPU change detection on ({cols}x{rows} tiles of {DIFF_TILE} px)");
        Ok(TileDiff {
            set_layout,
            pipeline_layout,
            pipeline,
            desc_pool,
            sets,
            views,
            sampler,
            reference: (rbuf, rmem),
            mirror,
            flags,
            cols,
            rows,
            cmd,
            primed: false,
        })
    }

    /// Like `read`, but with GPU change detection: only tiles that differ
    /// from the previous frame are copied to host memory. Returns the
    /// changed-tile flags (row-major, `DIFF_TILE` px tiles), or None when
    /// change detection is off (then `read` was done instead).
    pub fn read_changed(&mut self, i: usize) -> Result<Option<Vec<bool>>> {
        let Some(t) = self.diff.as_mut() else {
            self.read(i)?;
            return Ok(None);
        };
        let b = &self.buffers[i];
        let t0 = crate::proto::now_us();
        wait_dmabuf_writes(b.fd.as_raw_fd());
        let d = &self.device;
        unsafe {
            let cmd = t.cmd;
            d.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            let range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            let acquire = vk::ImageMemoryBarrier::default()
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                .dst_queue_family_index(self.queue_family)
                .image(b.image)
                .subresource_range(range);
            d.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[acquire],
            );
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, t.pipeline);
            d.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                t.pipeline_layout,
                0,
                &[t.sets[i]],
                &[],
            );
            let pc = [self.width, self.height, t.cols, (!t.primed) as u32];
            let pc_bytes: Vec<u8> = pc.iter().flat_map(|v| v.to_ne_bytes()).collect();
            d.cmd_push_constants(
                cmd,
                t.pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &pc_bytes,
            );
            d.cmd_dispatch(cmd, t.cols, t.rows, 1);
            let host = [t.mirror.buffer, t.flags.buffer].map(|buf| {
                vk::BufferMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                    .dst_access_mask(vk::AccessFlags::HOST_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .buffer(buf)
                    .size(vk::WHOLE_SIZE)
            });
            let release = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_READ)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(self.queue_family)
                .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                .image(b.image)
                .subresource_range(range);
            d.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &host,
                &[release],
            );
            d.end_command_buffer(cmd)?;
            let cmds = [cmd];
            d.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&cmds)],
                self.fence,
            )?;
            d.wait_for_fences(&[self.fence], true, 1_000_000_000)?;
            d.reset_fences(&[self.fence])?;
            for hb in [&t.flags, &t.mirror] {
                if !hb.coherent {
                    d.invalidate_mapped_memory_ranges(&[vk::MappedMemoryRange::default()
                        .memory(hb.memory)
                        .size(vk::WHOLE_SIZE)])?;
                }
            }
            t.primed = true;
            let f =
                std::slice::from_raw_parts(t.flags.ptr as *const u32, (t.cols * t.rows) as usize);
            let changed: Vec<bool> = f.iter().map(|&v| v != 0).collect();
            let n = changed.iter().filter(|c| **c).count();
            debug!(
                "gpu diff: {n} tiles changed, {} KiB read back, {} us",
                n * (DIFF_TILE * DIFF_TILE * 4) as usize / 1024,
                crate::proto::now_us() - t0
            );
            Ok(Some(changed))
        }
    }

    /// Columns of the change-detection tile grid.
    pub fn diff_cols(&self) -> u32 {
        self.width.div_ceil(DIFF_TILE)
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
        if let Some(t) = &self.diff {
            // SAFETY: mapped for the lifetime of `self`.
            return unsafe { std::slice::from_raw_parts(t.mirror.ptr, t.mirror.size) };
        }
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
            if let Some(t) = self.diff.take() {
                for hb in [t.mirror, t.flags] {
                    d.unmap_memory(hb.memory);
                    d.destroy_buffer(hb.buffer, None);
                    d.free_memory(hb.memory, None);
                }
                d.destroy_buffer(t.reference.0, None);
                d.free_memory(t.reference.1, None);
                for v in t.views {
                    d.destroy_image_view(v, None);
                }
                d.destroy_sampler(t.sampler, None);
                d.destroy_descriptor_pool(t.desc_pool, None);
                d.destroy_pipeline(t.pipeline, None);
                d.destroy_pipeline_layout(t.pipeline_layout, None);
                d.destroy_descriptor_set_layout(t.set_layout, None);
            }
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
