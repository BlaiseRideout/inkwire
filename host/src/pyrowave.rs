//! Minimal runtime binding to PyroWave's C API (libpyrowave-shared.so),
//! loaded with dlopen so the host still runs (lossless-only) without it.
//! Only the CPU-buffer encode/decode paths are bound for now.

use anyhow::{Context, Result, bail};
use libloading::Library;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;

type Handle = *mut c_void;
type PwResult = i32;

pub const CHROMA_420: i32 = 0;
pub const CHROMA_444: i32 = 1;
const FMT_YUV420P: i32 = 1;
const FMT_YUV444P: i32 = 2;

#[repr(C)]
struct EncoderCreateInfo {
    device: Handle,
    width: i32,
    height: i32,
    chroma: i32,
}

#[repr(C)]
struct DecoderCreateInfo {
    device: Handle,
    width: i32,
    height: i32,
    chroma: i32,
    fragment_path: bool,
}

#[repr(C)]
struct CpuBuffer {
    data: [*mut c_void; 3],
    row_stride_in_bytes: [usize; 3],
    plane_size_in_bytes: [usize; 3],
    width: i32,
    height: i32,
    format: i32,
}

#[repr(C)]
struct RateControl {
    maximum_bitstream_size: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Packet {
    offset: usize,
    size: usize,
}

/// `pyrowave_image_view`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ImageView {
    pub image: u64,
    pub width: u32,
    pub height: u32,
    pub image_format: i32,
    pub view_format: i32,
    pub mip_level: u32,
    pub layer: u32,
    pub aspect: u32,
    pub swizzle: i32,
    pub layout: i32,
}

/// `VkRect2D`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rect2D {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// `pyrowave_scaled_encode_info`.
#[repr(C)]
struct ScaledEncodeInfo {
    view: ImageView,
    input_color_space: i32,
    output_color_space: i32,
    intermediate_plane_format: i32,
    ycbcr_chroma_midpoint: f32,
    force_linear_filtering: bool,
    skip_dither: bool,
    crop_rect: *const Rect2D,
    ycbcr_range: i32,
    ycbcr_range_bit_depth: u32,
}

/// `pyrowave_image_create_info`.
#[repr(C)]
struct ImageCreateInfo {
    device: Handle,
    external_handle: usize,
    handle_type: u32,
    image_create_info: *const ash::vk::ImageCreateInfo<'static>,
}

/// `pyrowave_gpu_external_reference`.
#[repr(C)]
struct ExternalReference {
    image: Handle,
    queue_family_index: u32,
}

/// `pyrowave_gpu_sync_operation` (no semaphore).
#[repr(C)]
struct SyncOperation {
    images: *const ExternalReference,
    num_images: usize,
    semaphore: u64,
    value: u64,
}

/// The GPU-input entry points (optional: older libraries lack them).
struct GpuApi {
    image_create: unsafe extern "C" fn(*const ImageCreateInfo, *mut Handle) -> PwResult,
    image_destroy: unsafe extern "C" fn(Handle),
    image_get_handle: unsafe extern "C" fn(Handle) -> u64,
    encode_gpu_scaled: unsafe extern "C" fn(
        Handle,
        *const SyncOperation,
        *const SyncOperation,
        *const ScaledEncodeInfo,
        *const RateControl,
    ) -> PwResult,
}

/// A dma-buf image to encode from: one of the capturer's GPU images.
#[derive(Clone, Copy)]
pub struct DmabufImage {
    /// Identifies the image across frames (re-imported when it changes).
    pub key: (u64, usize),
    /// Borrowed; duplicated on import.
    pub fd: i32,
    pub width: u32,
    pub height: u32,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
    pub usage: ash::vk::ImageUsageFlags,
}

struct Api {
    _lib: Library,
    gpu: Option<GpuApi>,
    get_api_version: unsafe extern "C" fn(*mut u32, *mut u32, *mut u32),
    create_default_device: unsafe extern "C" fn(*mut Handle) -> PwResult,
    device_destroy: unsafe extern "C" fn(Handle),
    encoder_create: unsafe extern "C" fn(*const EncoderCreateInfo, *mut Handle) -> PwResult,
    encoder_encode_cpu:
        unsafe extern "C" fn(Handle, *const CpuBuffer, *const RateControl) -> PwResult,
    encoder_compute_num_packets: unsafe extern "C" fn(Handle, usize, *mut usize) -> PwResult,
    encoder_get_mapped_raw_bitstream: unsafe extern "C" fn(
        Handle,
        *mut *const c_void,
        *mut usize,
        *mut *const c_void,
        *mut usize,
    ) -> PwResult,
    encoder_packetize: unsafe extern "C" fn(
        Handle,
        *mut Packet,
        usize,
        *mut usize,
        *mut c_void,
        usize,
    ) -> PwResult,
    encoder_destroy: unsafe extern "C" fn(Handle),
    decoder_create: unsafe extern "C" fn(*const DecoderCreateInfo, *mut Handle) -> PwResult,
    decoder_push_packet: unsafe extern "C" fn(Handle, *const c_void, usize) -> PwResult,
    decoder_decode_is_ready: unsafe extern "C" fn(Handle, bool) -> bool,
    decoder_decode_cpu_buffer_synchronous:
        unsafe extern "C" fn(Handle, *const CpuBuffer) -> PwResult,
    decoder_destroy: unsafe extern "C" fn(Handle),
}

unsafe impl Send for Api {}
unsafe impl Sync for Api {}

pub struct Device {
    api: Arc<Api>,
    dev: Handle,
}
unsafe impl Send for Device {}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe { (self.api.device_destroy)(self.dev) }
    }
}

/// Where to look for PyroWave without `--pyrowave-lib`: the library path
/// first, then the lib directory next to our own bin directory (install.sh's
/// prefix, e.g. ~/.local), ~/.local/lib and /usr/local/lib. The menu entry and
/// autostart don't get the shell's LD_LIBRARY_PATH, so the library path alone
/// often misses a library installed under ~/.local.
fn default_lib_paths() -> Vec<String> {
    const NAMES: [&str; 2] = ["libpyrowave-shared.so.1", "libpyrowave-shared.so"];
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(prefix) = exe.parent().and_then(|bin| bin.parent())
    {
        dirs.push(prefix.join("lib"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(std::path::Path::new(&home).join(".local/lib"));
    }
    dirs.push("/usr/local/lib".into());
    let mut out: Vec<String> = NAMES.iter().map(|n| n.to_string()).collect();
    for d in dirs {
        for n in NAMES {
            let p = d.join(n);
            let s = p.to_string_lossy().into_owned();
            if p.exists() && !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

impl Device {
    /// Load the library (from `path` or the default search path) and create a
    /// Vulkan device on the default GPU.
    pub fn open(path: Option<&str>) -> Result<Device> {
        let names: Vec<String> = match path {
            Some(p) => vec![p.to_string()],
            None => default_lib_paths(),
        };
        let mut last_err = None;
        let mut lib = None;
        for n in &names {
            match unsafe { Library::new(n) } {
                Ok(l) => {
                    lib = Some(l);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let lib = match lib {
            Some(l) => l,
            None => bail!("could not load PyroWave ({names:?}): {}", last_err.unwrap()),
        };
        unsafe {
            macro_rules! sym {
                ($name:literal) => {
                    *lib.get(concat!($name, "\0").as_bytes()).context($name)?
                };
            }
            let api = Api {
                get_api_version: sym!("pyrowave_get_api_version"),
                create_default_device: sym!("pyrowave_create_default_device"),
                device_destroy: sym!("pyrowave_device_destroy"),
                encoder_create: sym!("pyrowave_encoder_create"),
                encoder_encode_cpu: sym!("pyrowave_encoder_encode_cpu"),
                encoder_compute_num_packets: sym!("pyrowave_encoder_compute_num_packets"),
                encoder_get_mapped_raw_bitstream: sym!("pyrowave_encoder_get_mapped_raw_bitstream"),
                encoder_packetize: sym!("pyrowave_encoder_packetize"),
                encoder_destroy: sym!("pyrowave_encoder_destroy"),
                decoder_create: sym!("pyrowave_decoder_create"),
                decoder_push_packet: sym!("pyrowave_decoder_push_packet"),
                decoder_decode_is_ready: sym!("pyrowave_decoder_decode_is_ready"),
                decoder_decode_cpu_buffer_synchronous: sym!(
                    "pyrowave_decoder_decode_cpu_buffer_synchronous"
                ),
                decoder_destroy: sym!("pyrowave_decoder_destroy"),
                gpu: (|| -> Option<GpuApi> {
                    Some(GpuApi {
                        image_create: *lib.get(b"pyrowave_image_create\0").ok()?,
                        image_destroy: *lib.get(b"pyrowave_image_destroy\0").ok()?,
                        image_get_handle: *lib.get(b"pyrowave_image_get_handle\0").ok()?,
                        encode_gpu_scaled: *lib
                            .get(b"pyrowave_encoder_encode_gpu_scaled\0")
                            .ok()?,
                    })
                })(),
                _lib: lib,
            };
            let (mut maj, mut min, mut pat) = (0, 0, 0);
            (api.get_api_version)(&mut maj, &mut min, &mut pat);
            if maj != 1 {
                bail!("unsupported PyroWave API version {maj}.{min}.{pat}");
            }
            let mut dev = std::ptr::null_mut();
            let r = (api.create_default_device)(&mut dev);
            if r != 0 {
                bail!(
                    "pyrowave_create_default_device failed ({r}); is a Vulkan 1.3 GPU available?"
                );
            }
            log::info!("PyroWave {maj}.{min}.{pat} loaded");
            Ok(Device {
                api: Arc::new(api),
                dev,
            })
        }
    }
}

/// YCbCr planes (8-bit, BT.709 full range).
pub struct Planes {
    pub width: usize,
    pub height: usize,
    pub chroma: i32,
    pub y: Vec<u8>,
    pub cb: Vec<u8>,
    pub cr: Vec<u8>,
}

impl Planes {
    pub fn new(width: usize, height: usize, chroma: i32) -> Self {
        let (cw, ch) = chroma_dims(width, height, chroma);
        Planes {
            width,
            height,
            chroma,
            y: vec![0; width * height],
            cb: vec![128; cw * ch],
            cr: vec![128; cw * ch],
        }
    }
    fn cpu_buffer(&mut self) -> CpuBuffer {
        let (cw, ch) = chroma_dims(self.width, self.height, self.chroma);
        CpuBuffer {
            data: [
                self.y.as_mut_ptr().cast(),
                self.cb.as_mut_ptr().cast(),
                self.cr.as_mut_ptr().cast(),
            ],
            row_stride_in_bytes: [self.width, cw, cw],
            plane_size_in_bytes: [self.width * self.height, cw * ch, cw * ch],
            width: self.width as i32,
            height: self.height as i32,
            format: if self.chroma == CHROMA_444 {
                FMT_YUV444P
            } else {
                FMT_YUV420P
            },
        }
    }
}

pub fn chroma_dims(w: usize, h: usize, chroma: i32) -> (usize, usize) {
    if chroma == CHROMA_444 {
        (w, h)
    } else {
        (w / 2, h / 2)
    }
}

/// Caches one encoder per (w, h, chroma), as the protocol requires.
pub struct EncoderCache {
    device: Device,
    encoders: HashMap<(i32, i32, i32), Handle>,
    /// Imported dma-buf images, by `DmabufImage::key`.
    images: HashMap<(u64, usize), Handle>,
    bitstream: Vec<u8>,
    packets: Vec<Packet>,
}
unsafe impl Send for EncoderCache {}

impl Drop for EncoderCache {
    fn drop(&mut self) {
        for (_, e) in self.encoders.drain() {
            unsafe { (self.device.api.encoder_destroy)(e) }
        }
        self.drop_images();
    }
}

pub const PACKET_BOUNDARY: usize = 64 * 1024;

impl EncoderCache {
    pub fn new(device: Device) -> Self {
        EncoderCache {
            device,
            encoders: HashMap::new(),
            images: HashMap::new(),
            bitstream: vec![],
            packets: vec![],
        }
    }

    fn encoder(&mut self, w: i32, h: i32, chroma: i32) -> Result<Handle> {
        if let Some(e) = self.encoders.get(&(w, h, chroma)) {
            return Ok(*e);
        }
        let info = EncoderCreateInfo {
            device: self.device.dev,
            width: w,
            height: h,
            chroma,
        };
        let mut enc = std::ptr::null_mut();
        let r = unsafe { (self.device.api.encoder_create)(&info, &mut enc) };
        if r != 0 {
            bail!("pyrowave_encoder_create {w}x{h} failed ({r})");
        }
        log::debug!("created PyroWave encoder {w}x{h} chroma {chroma}");
        self.encoders.insert((w, h, chroma), enc);
        Ok(enc)
    }

    fn drop_images(&mut self) {
        if let Some(gpu) = &self.device.api.gpu {
            for (_, i) in self.images.drain() {
                unsafe { (gpu.image_destroy)(i) }
            }
        }
    }

    /// Import `img` (once; earlier generations are dropped).
    fn import(&mut self, img: &DmabufImage) -> Result<Handle> {
        use ash::vk;
        if let Some(h) = self.images.get(&img.key) {
            return Ok(*h);
        }
        if self.images.keys().any(|k| k.0 != img.key.0) {
            self.drop_images();
        }
        let gpu = self
            .device
            .api
            .gpu
            .as_ref()
            .context("no GPU image API in this PyroWave")?;
        let layouts = [vk::SubresourceLayout {
            offset: img.offset as u64,
            size: 0,
            row_pitch: img.stride as u64,
            array_pitch: 0,
            depth_pitch: 0,
        }];
        let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(img.modifier)
            .plane_layouts(&layouts);
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::B8G8R8A8_UNORM)
            .extent(vk::Extent3D {
                width: img.width,
                height: img.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(img.usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut modifier)
            .push_next(&mut external);
        // The import takes ownership of the fd: give it a duplicate.
        let fd = unsafe { libc::fcntl(img.fd, libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            bail!("dup: {}", std::io::Error::last_os_error());
        }
        let ci = ImageCreateInfo {
            device: self.device.dev,
            external_handle: fd as usize,
            handle_type: vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT.as_raw(),
            image_create_info: (&info as *const vk::ImageCreateInfo).cast(),
        };
        let mut h = std::ptr::null_mut();
        let r = unsafe { (gpu.image_create)(&ci, &mut h) };
        if r != 0 {
            unsafe { libc::close(fd) };
            bail!(
                "pyrowave_image_create (dma-buf, modifier {:#x}) failed ({r})",
                img.modifier
            );
        }
        log::debug!("imported capture image {:?} into PyroWave", img.key);
        self.images.insert(img.key, h);
        Ok(h)
    }

    /// Encode `crop` of a dma-buf image (B8G8R8A8; converted to YCbCr on the
    /// GPU, no CPU work) into at most `max_bytes`. The image must not be
    /// written while this runs; it is taken from and handed back to the
    /// foreign queue (the compositor).
    pub fn encode_dmabuf(
        &mut self,
        img: &DmabufImage,
        crop: Rect2D,
        chroma: i32,
        max_bytes: usize,
    ) -> Result<Vec<Vec<u8>>> {
        use ash::vk;
        let image = self.import(img)?;
        let api = self.device.api.clone();
        let gpu = api.gpu.as_ref().context("no GPU encode API")?;
        let enc = self.encoder(crop.width as i32, crop.height as i32, chroma)?;
        let rc = RateControl {
            maximum_bitstream_size: max_bytes,
        };
        let view = ImageView {
            image: unsafe { (gpu.image_get_handle)(image) },
            width: img.width,
            height: img.height,
            image_format: vk::Format::B8G8R8A8_UNORM.as_raw(),
            view_format: vk::Format::B8G8R8A8_UNORM.as_raw(),
            mip_level: 0,
            layer: 0,
            aspect: vk::ImageAspectFlags::COLOR.as_raw(),
            swizzle: vk::ComponentSwizzle::IDENTITY.as_raw(),
            layout: vk::ImageLayout::GENERAL.as_raw(),
        };
        let info = ScaledEncodeInfo {
            view,
            input_color_space: 0,          // VK_COLOR_SPACE_SRGB_NONLINEAR_KHR
            output_color_space: 0,         // (no transfer function change)
            intermediate_plane_format: 70, // VK_FORMAT_R16_UNORM: no dither, no banding
            ycbcr_chroma_midpoint: 0.5,
            force_linear_filtering: true, // 1:1, so this samples texel centres exactly
            skip_dither: true,
            crop_rect: &crop,
            ycbcr_range: 0, // full range, BT.709, like rgb_to_planes
            ycbcr_range_bit_depth: 0,
        };
        let refs = [ExternalReference {
            image,
            queue_family_index: vk::QUEUE_FAMILY_FOREIGN_EXT,
        }];
        let sync = SyncOperation {
            images: refs.as_ptr(),
            num_images: 1,
            semaphore: 0,
            value: 0,
        };
        let r = unsafe { (gpu.encode_gpu_scaled)(enc, &sync, &sync, &info, &rc) };
        if r != 0 {
            bail!("pyrowave_encoder_encode_gpu_scaled failed ({r})");
        }
        self.packetize(enc)
    }

    /// Encode `planes` into at most `max_bytes`. Returns packets (each a byte slice into one Vec).
    pub fn encode(&mut self, planes: &mut Planes, max_bytes: usize) -> Result<Vec<Vec<u8>>> {
        let api = self.device.api.clone();
        let enc = self.encoder(planes.width as i32, planes.height as i32, planes.chroma)?;
        let buf = planes.cpu_buffer();
        let rc = RateControl {
            maximum_bitstream_size: max_bytes,
        };
        let r = unsafe { (api.encoder_encode_cpu)(enc, &buf, &rc) };
        if r != 0 {
            bail!("pyrowave_encoder_encode_cpu failed ({r})");
        }
        self.packetize(enc)
    }

    /// Packets of the frame `enc` just encoded.
    fn packetize(&mut self, enc: Handle) -> Result<Vec<Vec<u8>>> {
        let api = self.device.api.clone();
        unsafe {
            let mut n = 0usize;
            let r = (api.encoder_compute_num_packets)(enc, PACKET_BOUNDARY, &mut n);
            if r != 0 {
                bail!("pyrowave_encoder_compute_num_packets failed ({r})");
            }
            self.packets.resize(n, Packet::default());
            let mut raw = std::ptr::null();
            let mut raw_len = 0;
            let mut metadata = std::ptr::null();
            let mut metadata_len = 0;
            let r = (api.encoder_get_mapped_raw_bitstream)(
                enc,
                &mut raw,
                &mut raw_len,
                &mut metadata,
                &mut metadata_len,
            );
            if r != 0 {
                bail!("pyrowave_encoder_get_mapped_raw_bitstream failed ({r})");
            }
            // Packetization copies the encoded blocks and prepends one 8-byte
            // sequence header. The bitrate target is not a bound on those blocks.
            let capacity = raw_len
                .checked_add(8)
                .context("PyroWave packet buffer size overflow")?;
            self.bitstream.resize(capacity, 0);
            let mut out_n = 0usize;
            let r = (api.encoder_packetize)(
                enc,
                self.packets.as_mut_ptr(),
                PACKET_BOUNDARY,
                &mut out_n,
                self.bitstream.as_mut_ptr().cast(),
                self.bitstream.len(),
            );
            if r != 0 {
                bail!("pyrowave_encoder_packetize failed ({r})");
            }
            collect_packets(&self.packets, out_n, &self.bitstream)
        }
    }
}

fn collect_packets(packets: &[Packet], count: usize, bitstream: &[u8]) -> Result<Vec<Vec<u8>>> {
    packets
        .get(..count)
        .context("PyroWave returned too many packets")?
        .iter()
        .map(|packet| {
            let end = packet
                .offset
                .checked_add(packet.size)
                .context("PyroWave packet range overflow")?;
            Ok(bitstream
                .get(packet.offset..end)
                .context("PyroWave packet exceeds output buffer")?
                .to_vec())
        })
        .collect()
}

/// Decoder (used by the test client).
pub struct Decoder {
    device: Device,
    decoders: HashMap<(i32, i32, i32), Handle>,
}
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        for (_, d) in self.decoders.drain() {
            unsafe { (self.device.api.decoder_destroy)(d) }
        }
    }
}

impl Decoder {
    pub fn new(device: Device) -> Self {
        Decoder {
            device,
            decoders: HashMap::new(),
        }
    }

    pub fn decode(&mut self, packets: &[&[u8]], planes: &mut Planes) -> Result<()> {
        let key = (planes.width as i32, planes.height as i32, planes.chroma);
        let api = self.device.api.clone();
        let dec = match self.decoders.get(&key) {
            Some(d) => *d,
            None => {
                let info = DecoderCreateInfo {
                    device: self.device.dev,
                    width: key.0,
                    height: key.1,
                    chroma: key.2,
                    fragment_path: false,
                };
                let mut d = std::ptr::null_mut();
                let r = unsafe { (api.decoder_create)(&info, &mut d) };
                if r != 0 {
                    bail!("pyrowave_decoder_create failed ({r})");
                }
                self.decoders.insert(key, d);
                d
            }
        };
        unsafe {
            for p in packets {
                let r = (api.decoder_push_packet)(dec, p.as_ptr().cast(), p.len());
                if r != 0 {
                    bail!("pyrowave_decoder_push_packet failed ({r})");
                }
            }
            if !(api.decoder_decode_is_ready)(dec, false) {
                bail!("PyroWave frame incomplete after all packets");
            }
            let buf = planes.cpu_buffer();
            let r = (api.decoder_decode_cpu_buffer_synchronous)(dec, &buf);
            if r != 0 {
                bail!("pyrowave decode failed ({r})");
            }
        }
        Ok(())
    }
}

// ------------------------------------------------------------ colour conversion

/// RGB888 (packed, `src_stride` bytes per row) → YCbCr planes, BT.709 full range.
pub fn rgb_to_planes(src: &[u8], src_stride: usize, planes: &mut Planes) {
    use rayon::prelude::*;
    let w = planes.width;
    let h = planes.height;
    let full = planes.chroma == CHROMA_444;
    if full {
        planes
            .y
            .par_chunks_mut(w)
            .zip(planes.cb.par_chunks_mut(w))
            .zip(planes.cr.par_chunks_mut(w))
            .enumerate()
            .for_each(|(row, ((yr, cbr), crr))| {
                let s = &src[row * src_stride..row * src_stride + w * 3];
                for x in 0..w {
                    let (y, cb, cr) = ycc(s[x * 3], s[x * 3 + 1], s[x * 3 + 2]);
                    yr[x] = q(y);
                    cbr[x] = q(cb);
                    crr[x] = q(cr);
                }
            });
    } else {
        planes
            .y
            .par_chunks_mut(w)
            .enumerate()
            .for_each(|(row, yr)| {
                let s = &src[row * src_stride..];
                for x in 0..w {
                    yr[x] = q(ycc(s[x * 3], s[x * 3 + 1], s[x * 3 + 2]).0);
                }
            });
        let cw = w / 2;
        planes
            .cb
            .par_chunks_mut(cw)
            .zip(planes.cr.par_chunks_mut(cw))
            .enumerate()
            .for_each(|(row, (cbr, crr))| {
                for x in 0..cw {
                    let (mut cb, mut cr) = (0.0, 0.0);
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let o = (row * 2 + dy) * src_stride + (x * 2 + dx) * 3;
                            let (_, b, r) = ycc(src[o], src[o + 1], src[o + 2]);
                            cb += b;
                            cr += r;
                        }
                    }
                    cbr[x] = q(cb / 4.0);
                    crr[x] = q(cr / 4.0);
                }
            });
    }
    let _ = h;
}

/// YCbCr planes → RGB888 packed (`dst_stride` bytes per row).
pub fn planes_to_rgb(planes: &Planes, dst: &mut [u8], dst_stride: usize) {
    use rayon::prelude::*;
    let w = planes.width;
    let full = planes.chroma == CHROMA_444;
    let cw = if full { w } else { w / 2 };
    dst.par_chunks_mut(dst_stride)
        .take(planes.height)
        .enumerate()
        .for_each(|(row, out)| {
            let crow = if full { row } else { row / 2 };
            for x in 0..w {
                let cx = if full { x } else { x / 2 };
                let y = planes.y[row * w + x] as f32 / 255.0;
                let cb = planes.cb[crow * cw + cx] as f32 / 255.0 - 0.5;
                let cr = planes.cr[crow * cw + cx] as f32 / 255.0 - 0.5;
                let r = y + 1.5748 * cr;
                let g = y - 0.187324 * cb - 0.468124 * cr;
                let b = y + 1.8556 * cb;
                out[x * 3] = q(r);
                out[x * 3 + 1] = q(g);
                out[x * 3 + 2] = q(b);
            }
        });
}

#[inline]
fn ycc(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let (r, g, b) = (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0);
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    (y, (b - y) / 1.8556 + 0.5, (r - y) / 1.5748 + 0.5)
}

#[inline]
fn q(v: f32) -> u8 {
    (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_packet_metadata_returns_an_error() {
        let packets = [Packet { offset: 2, size: 3 }];
        assert!(collect_packets(&packets, 1, &[0; 4]).is_err());
        assert!(collect_packets(&packets, 2, &[0; 5]).is_err());
        let overflow = [Packet {
            offset: usize::MAX,
            size: 1,
        }];
        assert!(collect_packets(&overflow, 1, &[0; 5]).is_err());
        assert_eq!(
            collect_packets(&packets, 1, &[1, 2, 3, 4, 5]).unwrap(),
            vec![vec![3, 4, 5]]
        );
    }

    #[test]
    #[ignore = "requires Vulkan and a PyroWave shared library"]
    fn packetizes_high_entropy_frame_at_usb_budget() -> Result<()> {
        let library = std::env::var("INKWIRE_PYROWAVE_TEST_LIB").ok();
        let mut encoder = EncoderCache::new(Device::open(library.as_deref())?);
        let mut planes = Planes::new(2200, 1440, CHROMA_444);
        let mut state = 1u32;
        for sample in planes
            .y
            .iter_mut()
            .chain(&mut planes.cb)
            .chain(&mut planes.cr)
        {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *sample = state as u8;
        }
        let packets = encoder.encode(&mut planes, 345 * 1024)?;
        assert!(!packets.is_empty());
        Ok(())
    }

    #[test]
    fn colour_roundtrip_444() {
        let w = 4;
        let src: Vec<u8> = (0..w * 2 * 3).map(|i| (i * 37 % 256) as u8).collect();
        let mut p = Planes::new(w, 2, CHROMA_444);
        rgb_to_planes(&src, w * 3, &mut p);
        let mut out = vec![0u8; src.len()];
        planes_to_rgb(&p, &mut out, w * 3);
        for (a, b) in src.iter().zip(&out) {
            assert!((*a as i32 - *b as i32).abs() <= 2, "{a} vs {b}");
        }
    }
}
