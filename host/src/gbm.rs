//! Minimal runtime binding to libgbm (loaded with dlopen, like PyroWave), to
//! allocate dma-buf capture buffers on the compositor's GPU and map them for
//! reading. With dma-bufs the compositor copies each frame GPU to GPU instead
//! of reading it back into shared memory inside its render loop, which held
//! a full-screen-changing 2200x1440 output to ~40 Hz on NVIDIA.

use anyhow::{Context, Result, anyhow, bail};
use libloading::{Library, Symbol};
use std::ffi::c_void;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

pub const MOD_LINEAR: u64 = 0;
pub const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const GBM_BO_USE_RENDERING: u32 = 1 << 2;
const GBM_BO_USE_LINEAR: u32 = 1 << 4;
const GBM_BO_TRANSFER_READ: u32 = 1 << 0;

/// DRM fourcc codes for the 8-bit RGB formats we read (same byte layout as
/// the wl_shm formats of the same name).
pub mod fourcc {
    const fn c(s: &[u8; 4]) -> u32 {
        (s[0] as u32) | (s[1] as u32) << 8 | (s[2] as u32) << 16 | (s[3] as u32) << 24
    }
    pub const XRGB8888: u32 = c(b"XR24");
    pub const ARGB8888: u32 = c(b"AR24");
    pub const XBGR8888: u32 = c(b"XB24");
    pub const ABGR8888: u32 = c(b"AB24");
}

type CreateDevice = unsafe extern "C" fn(i32) -> *mut c_void;
type DeviceDestroy = unsafe extern "C" fn(*mut c_void);
type BoCreate = unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> *mut c_void;
type BoCreateMods =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const u64, u32) -> *mut c_void;
type BoDestroy = unsafe extern "C" fn(*mut c_void);
type BoGetFd = unsafe extern "C" fn(*mut c_void) -> i32;
type BoGetU32 = unsafe extern "C" fn(*mut c_void) -> u32;
type BoGetModifier = unsafe extern "C" fn(*mut c_void) -> u64;
type BoGetOffset = unsafe extern "C" fn(*mut c_void, i32) -> u32;
type BoMap = unsafe extern "C" fn(
    *mut c_void,
    u32,
    u32,
    u32,
    u32,
    u32,
    *mut u32,
    *mut *mut c_void,
) -> *mut c_void;
type BoUnmap = unsafe extern "C" fn(*mut c_void, *mut c_void);

pub struct Device {
    lib: Library,
    dev: *mut c_void,
    _node: File,
}

pub struct Bo {
    dev: *const Device,
    bo: *mut c_void,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub modifier: u64,
    pub stride: u32,
    pub offset: u32,
    pub fd: OwnedFd,
    map: Option<(*mut u8, *mut c_void, u32)>,
}

macro_rules! sym {
    ($lib:expr, $name:literal, $ty:ty) => {{
        let s: Symbol<$ty> = unsafe { $lib.get(concat!($name, "\0").as_bytes()) }
            .with_context(|| format!("libgbm has no {}", $name))?;
        *s
    }};
}

/// The render node for the DRM device `dev` (which may be a primary node).
fn render_node(dev: u64) -> Result<PathBuf> {
    for e in std::fs::read_dir("/dev/dri")? {
        let p = e?.path();
        let Ok(m) = std::fs::metadata(&p) else {
            continue;
        };
        if m.rdev() != dev {
            continue;
        }
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if name.starts_with("renderD") {
            return Ok(p);
        }
        // A primary node: find the render node of the same device in sysfs.
        let sys = PathBuf::from(format!("/sys/class/drm/{name}/device/drm"));
        for s in std::fs::read_dir(&sys).with_context(|| format!("reading {}", sys.display()))? {
            let n = s?.file_name().to_string_lossy().to_string();
            if n.starts_with("renderD") {
                return Ok(PathBuf::from("/dev/dri").join(n));
            }
        }
        return Ok(p);
    }
    bail!("no DRM node with device number {dev:#x}")
}

impl Device {
    pub fn open(dev: u64) -> Result<Self> {
        let path = render_node(dev)?;
        let node = File::options()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        let lib = unsafe { Library::new("libgbm.so.1") }.context("loading libgbm.so.1")?;
        let create: CreateDevice = sym!(lib, "gbm_create_device", CreateDevice);
        let dev = unsafe { create(node.as_raw_fd()) };
        if dev.is_null() {
            bail!("gbm_create_device failed on {}", path.display());
        }
        log::info!("capture: dma-buf buffers on {}", path.display());
        Ok(Device {
            lib,
            dev,
            _node: node,
        })
    }

    /// Allocate a buffer with one of `modifiers` (linear preferred).
    pub fn create(&self, width: u32, height: u32, format: u32, modifiers: &[u64]) -> Result<Bo> {
        let bo = if modifiers.contains(&MOD_LINEAR)
            || modifiers.is_empty()
            || modifiers == [MOD_INVALID]
        {
            let f: BoCreate = sym!(self.lib, "gbm_bo_create", BoCreate);
            let flags = GBM_BO_USE_RENDERING
                | if modifiers.contains(&MOD_LINEAR) {
                    GBM_BO_USE_LINEAR
                } else {
                    0
                };
            unsafe { f(self.dev, width, height, format, flags) }
        } else {
            let f: BoCreateMods = sym!(self.lib, "gbm_bo_create_with_modifiers", BoCreateMods);
            unsafe {
                f(
                    self.dev,
                    width,
                    height,
                    format,
                    modifiers.as_ptr(),
                    modifiers.len() as u32,
                )
            }
        };
        if bo.is_null() {
            bail!(
                "gbm_bo_create {width}x{height} format {format:#x} failed: {}",
                std::io::Error::last_os_error()
            );
        }
        let get_fd: BoGetFd = sym!(self.lib, "gbm_bo_get_fd", BoGetFd);
        let get_stride: BoGetU32 = sym!(self.lib, "gbm_bo_get_stride", BoGetU32);
        let get_mod: BoGetModifier = sym!(self.lib, "gbm_bo_get_modifier", BoGetModifier);
        let get_off: BoGetOffset = sym!(self.lib, "gbm_bo_get_offset", BoGetOffset);
        let fd = unsafe { get_fd(bo) };
        if fd < 0 {
            let destroy: BoDestroy = sym!(self.lib, "gbm_bo_destroy", BoDestroy);
            unsafe { destroy(bo) };
            bail!("gbm_bo_get_fd failed");
        }
        Ok(Bo {
            dev: self,
            bo,
            width,
            height,
            format,
            modifier: unsafe { get_mod(bo) },
            stride: unsafe { get_stride(bo) },
            offset: unsafe { get_off(bo, 0) },
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            map: None,
        })
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if let Ok(f) = unsafe { self.lib.get::<DeviceDestroy>(b"gbm_device_destroy\0") } {
            unsafe { f(self.dev) };
        }
    }
}

impl Bo {
    fn device(&self) -> &Device {
        // Bos never outlive the Device that made them (the Capturer drops
        // its buffers before the device).
        unsafe { &*self.dev }
    }

    /// Map for reading; returns the pixels and the mapping's stride. Stays
    /// mapped until `unmap` (the driver may copy into a staging buffer here).
    pub fn map(&mut self) -> Result<(&[u8], u32)> {
        if self.map.is_none() {
            let f: BoMap = sym!(self.device().lib, "gbm_bo_map", BoMap);
            let mut stride = 0u32;
            let mut data: *mut c_void = std::ptr::null_mut();
            let p = unsafe {
                f(
                    self.bo,
                    0,
                    0,
                    self.width,
                    self.height,
                    GBM_BO_TRANSFER_READ,
                    &mut stride,
                    &mut data,
                )
            };
            if p.is_null() {
                return Err(anyhow!(
                    "gbm_bo_map failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            self.map = Some((p as *mut u8, data, stride));
        }
        let (p, _, stride) = self.map.unwrap();
        Ok((
            unsafe { std::slice::from_raw_parts(p, stride as usize * self.height as usize) },
            stride,
        ))
    }

    pub fn unmap(&mut self) {
        if let Some((_, data, _)) = self.map.take()
            && let Ok(f) = unsafe { self.device().lib.get::<BoUnmap>(b"gbm_bo_unmap\0") }
        {
            unsafe { f(self.bo, data) };
        }
    }
}

impl Drop for Bo {
    fn drop(&mut self) {
        self.unmap();
        if let Ok(f) = unsafe { self.device().lib.get::<BoDestroy>(b"gbm_bo_destroy\0") } {
            unsafe { f(self.bo) };
        }
    }
}
