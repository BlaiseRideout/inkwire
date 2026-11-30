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

struct Api {
    _lib: Library,
    get_api_version: unsafe extern "C" fn(*mut u32, *mut u32, *mut u32),
    create_default_device: unsafe extern "C" fn(*mut Handle) -> PwResult,
    device_destroy: unsafe extern "C" fn(Handle),
    encoder_create: unsafe extern "C" fn(*const EncoderCreateInfo, *mut Handle) -> PwResult,
    encoder_encode_cpu:
        unsafe extern "C" fn(Handle, *const CpuBuffer, *const RateControl) -> PwResult,
    encoder_compute_num_packets: unsafe extern "C" fn(Handle, usize, *mut usize) -> PwResult,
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

impl Device {
    /// Load the library (from `path` or the default search path) and create a
    /// Vulkan device on the default GPU.
    pub fn open(path: Option<&str>) -> Result<Device> {
        let names: Vec<String> = match path {
            Some(p) => vec![p.to_string()],
            None => vec![
                "libpyrowave-shared.so.1".into(),
                "libpyrowave-shared.so".into(),
            ],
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
                encoder_packetize: sym!("pyrowave_encoder_packetize"),
                encoder_destroy: sym!("pyrowave_encoder_destroy"),
                decoder_create: sym!("pyrowave_decoder_create"),
                decoder_push_packet: sym!("pyrowave_decoder_push_packet"),
                decoder_decode_is_ready: sym!("pyrowave_decoder_decode_is_ready"),
                decoder_decode_cpu_buffer_synchronous: sym!(
                    "pyrowave_decoder_decode_cpu_buffer_synchronous"
                ),
                decoder_destroy: sym!("pyrowave_decoder_destroy"),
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
    bitstream: Vec<u8>,
    packets: Vec<Packet>,
}
unsafe impl Send for EncoderCache {}

impl Drop for EncoderCache {
    fn drop(&mut self) {
        for (_, e) in self.encoders.drain() {
            unsafe { (self.device.api.encoder_destroy)(e) }
        }
    }
}

pub const PACKET_BOUNDARY: usize = 64 * 1024;

impl EncoderCache {
    pub fn new(device: Device) -> Self {
        EncoderCache {
            device,
            encoders: HashMap::new(),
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

    /// Encode `planes` into at most `max_bytes`. Returns packets (each a byte slice into one Vec).
    pub fn encode(&mut self, planes: &mut Planes, max_bytes: usize) -> Result<Vec<Vec<u8>>> {
        let api = self.device.api.clone();
        let enc = self.encoder(planes.width as i32, planes.height as i32, planes.chroma)?;
        let buf = planes.cpu_buffer();
        let rc = RateControl {
            maximum_bitstream_size: max_bytes,
        };
        unsafe {
            let r = (api.encoder_encode_cpu)(enc, &buf, &rc);
            if r != 0 {
                bail!("pyrowave_encoder_encode_cpu failed ({r})");
            }
            let mut n = 0usize;
            let r = (api.encoder_compute_num_packets)(enc, PACKET_BOUNDARY, &mut n);
            if r != 0 {
                bail!("pyrowave_encoder_compute_num_packets failed ({r})");
            }
            self.packets.resize(n, Packet::default());
            self.bitstream
                .resize(max_bytes.max(PACKET_BOUNDARY) + n * 64 + 4096, 0);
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
            Ok(self.packets[..out_n]
                .iter()
                .map(|p| self.bitstream[p.offset..p.offset + p.size].to_vec())
                .collect())
        }
    }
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
