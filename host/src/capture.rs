//! Screen capture of one Wayland output into a CPU (shm) buffer, with damage.
//!
//! Uses `ext-image-copy-capture-v1` (Sway 1.10+/wlroots 0.18+) when the
//! compositor has it, else `wlr-screencopy-unstable-v1` (`copy_with_damage`).
//! Both block until the output actually changes, so capture is naturally paced
//! by the compositor's repaint of the (headless) output.

use anyhow::{Context, Result, anyhow, bail};
use log::{debug, info, warn};
use memmap2::MmapMut;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::time::{Duration, Instant};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
    ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// wl_shm XRGB8888/ARGB8888: bytes in memory B, G, R, X.
    Bgrx,
    /// wl_shm XBGR8888/ABGR8888: bytes in memory R, G, B, X.
    Rgbx,
}

pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub data: &'a [u8],
    pub damage: Vec<Rect>,
    /// Host CLOCK_MONOTONIC µs when the frame became ready.
    pub time_us: u64,
    /// The captured GPU image, when capturing with Vulkan.
    pub gpu: Option<GpuFrame>,
}

/// The captured frame as a GPU image (Vulkan capture): a dma-buf that an
/// encoder can import to encode lossy regions without touching `data`.
#[derive(Clone, Copy, Debug)]
pub struct GpuFrame {
    /// Changes when the capture images are reallocated.
    pub generation: u64,
    /// Which of the capture images.
    pub index: usize,
    /// The image's dma-buf (owned by the capturer: dup it to keep it).
    pub fd: std::os::fd::RawFd,
    pub width: u32,
    pub height: u32,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
}

struct OutputInfo {
    output: wl_output::WlOutput,
    name: Option<String>,
}

enum Mem {
    Shm(MmapMut),
    Dma(Box<crate::gbm::Bo>),
    /// Exported Vulkan image `i` of `Capturer::vk`, read back with a GPU copy.
    Vk(usize),
}

struct ShmBuffer {
    buffer: wl_buffer::WlBuffer,
    mem: Mem,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
}

#[derive(Default)]
struct ExtSessionState {
    width: u32,
    height: u32,
    shm_formats: Vec<wl_shm::Format>,
    dmabuf_device: Option<u64>,
    /// (DRM fourcc, modifiers)
    dmabuf_formats: Vec<(u32, Vec<u64>)>,
    done: bool,
    /// The next constraint event starts a new batch (the last one ended with `done`).
    batch_ended: bool,
    stopped: bool,
}

#[derive(Default)]
struct FrameState {
    damage: Vec<Rect>,
    /// `damage` lists exactly the changed tiles (GPU change detection): an
    /// empty list means nothing changed, not "unknown".
    exact_damage: bool,
    ready: bool,
    failed: Option<String>,
    constraints_changed: bool,
    // wlr: buffer parameters announced by the frame
    wlr_buffer: Option<(wl_shm::Format, u32, u32, u32)>,
    wlr_buffer_done: bool,
}

struct State {
    outputs: Vec<OutputInfo>,
    ext_session: ExtSessionState,
    frame: FrameState,
}

enum Backend {
    Ext {
        session: ExtImageCopyCaptureSessionV1,
        _source: ExtImageCaptureSourceV1,
    },
    Wlr {
        manager: ZwlrScreencopyManagerV1,
    },
}

pub struct Capturer {
    _conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    shm: wl_shm::WlShm,
    output: wl_output::WlOutput,
    backend: Backend,
    /// Two buffers: the compositor fills one while the caller reads the
    /// other, so the next capture overlaps encoding of the current one.
    buffers: Vec<ShmBuffer>,
    /// Buffer the pending/next capture goes into.
    fill: usize,
    /// Buffer holding the frame last returned by `take_frame`.
    shown: usize,
    first: bool,
    pending_ext: Option<ExtImageCopyCaptureFrameV1>,
    pending_wlr: Option<(ZwlrScreencopyFrameV1, bool)>,
    pub paint_cursor: bool,
    /// Request the next frame as soon as one is taken (overlapping the
    /// caller's work). Off while sends are paced to every nth vsync, so the
    /// request goes out when the caller is ready and the frame is fresh.
    pub early_request: bool,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    /// GBM device for dma-buf capture (None: shared memory). Declared after
    /// `buffers` would be safer for drop order; buffers are cleared in Drop.
    gbm: Option<Box<crate::gbm::Device>>,
    /// dma-buf capture failed once: stay on shared memory.
    dma_failed: bool,
    /// Vulkan-allocated dma-bufs and their readback (preferred over GBM map,
    /// which NVIDIA doesn't support for tiled buffers).
    vk: Option<crate::gpucapture::GpuCapture>,
    /// Hand out `Frame::gpu` (INKWIRE_GPU_ENCODE=0 turns it off).
    gpu_frames: bool,
    /// The shown buffer's pixels: (pointer, length, stride).
    mapped: (*const u8, usize, u32),
    map_us: u64,
    map_n: u32,
}

impl Drop for Capturer {
    fn drop(&mut self) {
        for b in self.buffers.drain(..) {
            b.buffer.destroy();
        }
    }
}

impl Capturer {
    /// Connect to `$WAYLAND_DISPLAY` and prepare to capture the output named `output_name`.
    pub fn new(output_name: &str, paint_cursor: bool, force_wlr: bool) -> Result<Self> {
        let conn = Connection::connect_to_env()
            .context("connecting to Wayland (is WAYLAND_DISPLAY set?)")?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let mut state = State {
            outputs: vec![],
            ext_session: Default::default(),
            frame: Default::default(),
        };

        let shm: wl_shm::WlShm = globals
            .bind(&qh, 1..=1, ())
            .context("compositor has no wl_shm")?;
        for g in globals.contents().clone_list() {
            if g.interface == "wl_output" {
                let version = g.version.min(4);
                if version < 4 {
                    warn!(
                        "wl_output v{} has no names; output matching may fail",
                        g.version
                    );
                }
                let output: wl_output::WlOutput = globals.registry().bind(g.name, version, &qh, ());
                state.outputs.push(OutputInfo { output, name: None });
            }
        }
        queue.roundtrip(&mut state)?;
        let names: Vec<_> = state
            .outputs
            .iter()
            .map(|o| o.name.clone().unwrap_or_default())
            .collect();
        let output = state
            .outputs
            .iter()
            .find(|o| o.name.as_deref() == Some(output_name))
            .map(|o| o.output.clone())
            .ok_or_else(|| anyhow!("output {output_name} not found (have: {names:?})"))?;

        let ext = if force_wlr {
            None
        } else {
            match (
                globals.bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(&qh, 1..=1, ()),
                globals.bind::<ExtImageCopyCaptureManagerV1, _, _>(&qh, 1..=1, ()),
            ) {
                (Ok(src), Ok(cap)) => Some((src, cap)),
                _ => None,
            }
        };

        let backend = if let Some((src_mgr, cap_mgr)) = ext {
            info!("capture: using ext-image-copy-capture-v1");
            let source = src_mgr.create_source(&output, &qh, ());
            let options = if paint_cursor {
                WEnum::Value(ext_image_copy_capture_manager_v1::Options::PaintCursors)
            } else {
                WEnum::Value(ext_image_copy_capture_manager_v1::Options::empty())
            };
            let options = match options {
                WEnum::Value(o) => o,
                _ => unreachable!(),
            };
            let session = cap_mgr.create_session(&source, options, &qh, ());
            Backend::Ext {
                session,
                _source: source,
            }
        } else {
            let manager: ZwlrScreencopyManagerV1 = globals.bind(&qh, 3..=3, ()).context(
                "compositor supports neither ext-image-copy-capture nor wlr-screencopy v3",
            )?;
            info!("capture: using wlr-screencopy-unstable-v1");
            Backend::Wlr { manager }
        };

        let qh2 = qh.clone();
        let mut c = Capturer {
            _conn: conn,
            queue,
            qh,
            state,
            shm,
            output,
            backend,
            buffers: vec![],
            fill: 0,
            shown: 0,
            first: true,
            early_request: true,
            pending_ext: None,
            pending_wlr: None,
            paint_cursor,
            dmabuf: globals.bind::<ZwpLinuxDmabufV1, _, _>(&qh2, 3..=4, ()).ok(),
            gbm: None,
            dma_failed: false,
            vk: None,
            gpu_frames: std::env::var("INKWIRE_GPU_ENCODE").as_deref() != Ok("0"),
            mapped: (std::ptr::NonNull::dangling().as_ptr(), 0, 0),
            map_us: 0,
            map_n: 0,
        };
        if matches!(c.backend, Backend::Ext { .. }) {
            c.wait_ext_constraints()?;
        }
        Ok(c)
    }

    fn wait_ext_constraints(&mut self) -> Result<()> {
        while !self.state.ext_session.done {
            if self.state.ext_session.stopped {
                bail!("capture session stopped (output gone?)");
            }
            self.queue.blocking_dispatch(&mut self.state)?;
        }
        let s = &self.state.ext_session;
        let format = pick_format(&s.shm_formats)
            .ok_or_else(|| anyhow!("no usable shm format offered: {:?}", s.shm_formats))?;
        let (w, h) = (s.width, s.height);
        if self.want_dmabuf() {
            match self.alloc_dmabuf(w, h) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    warn!("dma-buf capture unavailable ({e:#}); using shared memory");
                    self.dma_failed = true;
                }
            }
        }
        self.alloc_buffer(w, h, w * 4, format)?;
        Ok(())
    }

    /// dma-buf capture: on unless INKWIRE_CAPTURE=shm, and only when the
    /// compositor offers it and it hasn't failed.
    fn want_dmabuf(&self) -> bool {
        let env = std::env::var("INKWIRE_CAPTURE").unwrap_or_default();
        env != "shm"
            && !self.dma_failed
            && self.dmabuf.is_some()
            && self.state.ext_session.dmabuf_device.is_some()
    }

    fn alloc_dmabuf(&mut self, width: u32, height: u32) -> Result<()> {
        use crate::gbm::fourcc;
        let s = &self.state.ext_session;
        let dev = s.dmabuf_device.unwrap();
        let (format, mods) = [
            fourcc::XRGB8888,
            fourcc::ARGB8888,
            fourcc::XBGR8888,
            fourcc::ABGR8888,
        ]
        .iter()
        .find_map(|f| s.dmabuf_formats.iter().find(|(g, _)| g == f).cloned())
        .ok_or_else(|| anyhow!("no 8-bit RGB dma-buf format offered"))?;
        if let Some(b) = self.buffers.first()
            && matches!(b.mem, Mem::Dma(_))
            && (b.width, b.height) == (width, height)
        {
            return Ok(());
        }
        if format == fourcc::XRGB8888
            && std::env::var("INKWIRE_CAPTURE").unwrap_or_default() != "gbm"
        {
            match crate::gpucapture::GpuCapture::new(width, height, &mods, 2) {
                Ok(vk) => return self.use_vk(vk),
                Err(e) => info!("Vulkan dma-buf capture unavailable ({e:#}); trying GBM"),
            }
        }
        if self.gbm.is_none() {
            self.gbm = Some(Box::new(crate::gbm::Device::open(dev)?));
        }
        for b in self.buffers.drain(..) {
            b.buffer.destroy();
        }
        let dmabuf = self.dmabuf.as_ref().unwrap();
        for _ in 0..2 {
            let bo = self
                .gbm
                .as_ref()
                .unwrap()
                .create(width, height, format, &mods)?;
            let params = dmabuf.create_params(&self.qh, ());
            params.add(
                bo.fd.as_fd(),
                0,
                bo.offset,
                bo.stride,
                (bo.modifier >> 32) as u32,
                bo.modifier as u32,
            );
            let buffer = params.create_immed(
                width as i32,
                height as i32,
                format,
                zwp_linux_buffer_params_v1::Flags::empty(),
                &self.qh,
                (),
            );
            params.destroy();
            let shm_fmt = match format {
                fourcc::XBGR8888 => wl_shm::Format::Xbgr8888,
                fourcc::ABGR8888 => wl_shm::Format::Abgr8888,
                fourcc::ARGB8888 => wl_shm::Format::Argb8888,
                _ => wl_shm::Format::Xrgb8888,
            };
            let stride = bo.stride;
            self.buffers.push(ShmBuffer {
                buffer,
                mem: Mem::Dma(Box::new(bo)),
                width,
                height,
                stride,
                format: shm_fmt,
            });
        }
        info!(
            "capture buffers 2x {width}x{height} dma-buf format {format:#x} modifier {:#x}",
            match &self.buffers[0].mem {
                Mem::Dma(b) => b.modifier,
                _ => 0,
            }
        );
        (self.fill, self.shown) = (0, 0);
        self.first = true;
        Ok(())
    }

    /// Hand the Vulkan images to the compositor as dma-bufs.
    fn use_vk(&mut self, vk: crate::gpucapture::GpuCapture) -> Result<()> {
        for b in self.buffers.drain(..) {
            b.buffer.destroy();
        }
        let dmabuf = self.dmabuf.as_ref().unwrap();
        let (w, h) = (vk.width, vk.height);
        for (i, b) in vk.buffers.iter().enumerate() {
            let params = dmabuf.create_params(&self.qh, ());
            params.add(
                b.fd.as_fd(),
                0,
                b.offset,
                b.stride,
                (b.modifier >> 32) as u32,
                b.modifier as u32,
            );
            let buffer = params.create_immed(
                w as i32,
                h as i32,
                crate::gpucapture::DRM_XRGB8888,
                zwp_linux_buffer_params_v1::Flags::empty(),
                &self.qh,
                (),
            );
            params.destroy();
            self.buffers.push(ShmBuffer {
                buffer,
                mem: Mem::Vk(i),
                width: w,
                height: h,
                stride: w * 4,
                format: wl_shm::Format::Xrgb8888,
            });
        }
        info!(
            "capture buffers 2x {w}x{h} dma-buf (Vulkan) modifier {:#x}",
            vk.buffers[0].modifier
        );
        self.vk = Some(vk);
        (self.fill, self.shown) = (0, 0);
        self.first = true;
        Ok(())
    }

    fn alloc_buffer(
        &mut self,
        width: u32,
        height: u32,
        stride: u32,
        format: wl_shm::Format,
    ) -> Result<()> {
        if let Some(b) = self.buffers.first()
            && matches!(b.mem, Mem::Shm(_))
            && (b.width, b.height, b.stride, b.format) == (width, height, stride, format)
        {
            return Ok(());
        }
        for b in self.buffers.drain(..) {
            b.buffer.destroy();
        }
        let size = (stride * height) as usize;
        for _ in 0..2 {
            let fd = unsafe { libc::memfd_create(c"inkwire-capture".as_ptr(), libc::MFD_CLOEXEC) };
            if fd < 0 {
                bail!("memfd_create failed: {}", std::io::Error::last_os_error());
            }
            let file = unsafe { File::from_raw_fd(fd) };
            file.set_len(size as u64)?;
            let map = unsafe { MmapMut::map_mut(&file)? };
            let pool = self
                .shm
                .create_pool(file.as_fd(), size as i32, &self.qh, ());
            let buffer = pool.create_buffer(
                0,
                width as i32,
                height as i32,
                stride as i32,
                format,
                &self.qh,
                (),
            );
            pool.destroy();
            self.buffers.push(ShmBuffer {
                buffer,
                mem: Mem::Shm(map),
                width,
                height,
                stride,
                format,
            });
        }
        info!("capture buffers 2x {width}x{height} stride {stride} {format:?}");
        (self.fill, self.shown) = (0, 0);
        self.first = true;
        Ok(())
    }

    /// Block until the output has new content, and return it.
    pub fn next_frame(&mut self) -> Result<Frame<'_>> {
        loop {
            if self.next_frame_timeout(Duration::from_secs(3600))? {
                return Ok(self.take_frame());
            }
        }
    }

    /// Wait up to `timeout` for new content. Returns true when a frame is ready
    /// (fetch it with `take_frame`); false on timeout, in which case the capture
    /// request stays pending and the next call continues waiting for it.
    pub fn next_frame_timeout(&mut self, timeout: Duration) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            let r = match &self.backend {
                Backend::Ext { .. } => self.capture_ext(deadline)?,
                Backend::Wlr { .. } => self.capture_wlr(deadline)?,
            };
            match r {
                Step::Ready => return Ok(true),
                Step::Pending => return Ok(false),
                Step::Retry => continue,
            }
        }
    }

    pub fn take_frame(&mut self) -> Frame<'_> {
        let time_us = crate::proto::now_us();
        let mut damage = std::mem::take(&mut self.state.frame.damage);
        let exact = std::mem::take(&mut self.state.frame.exact_damage);
        // The other buffer (shown last time) is about to be written again.
        if let Some(ShmBuffer {
            mem: Mem::Dma(bo), ..
        }) = self.buffers.get_mut(self.fill)
        {
            bo.unmap();
        }
        let (ptr, len, stride) = self.mapped;
        // Start capturing the next frame into the other buffer right away, so
        // it overlaps the caller's work on this one.
        if let Backend::Ext { .. } = self.backend
            && self.early_request
            && let Err(e) = self.request_ext()
        {
            debug!("early capture request failed: {e:#}");
        }
        let b = &self.buffers[self.shown];
        if self.first || (damage.is_empty() && !exact) {
            damage = vec![Rect {
                x: 0,
                y: 0,
                w: b.width,
                h: b.height,
            }];
        }
        self.first = false;
        for d in &mut damage {
            clip(d, b.width, b.height);
        }
        damage.retain(|d| d.w > 0 && d.h > 0);
        Frame {
            width: b.width,
            height: b.height,
            stride,
            format: if matches!(
                b.format,
                wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888
            ) {
                PixelFormat::Rgbx
            } else {
                PixelFormat::Bgrx
            },
            // SAFETY: the mapping stays valid until this buffer is unmapped,
            // which happens only on a later call (with `&mut self`).
            data: unsafe { std::slice::from_raw_parts(ptr, len) },
            damage,
            time_us,
            gpu: match (&b.mem, &self.vk) {
                (Mem::Vk(i), Some(vk)) if self.gpu_frames => {
                    let g = &vk.buffers[*i];
                    Some(GpuFrame {
                        generation: vk.generation,
                        index: *i,
                        fd: g.fd.as_raw_fd(),
                        width: vk.width,
                        height: vk.height,
                        offset: g.offset,
                        stride: g.stride,
                        modifier: g.modifier,
                    })
                }
                _ => None,
            },
        }
    }

    /// Dispatch events until `done(state)` or the deadline. Returns false on timeout.
    fn dispatch_until(&mut self, deadline: Instant, done: impl Fn(&State) -> bool) -> Result<bool> {
        loop {
            self.queue.dispatch_pending(&mut self.state)?;
            if done(&self.state) {
                return Ok(true);
            }
            self.queue.flush()?;
            let Some(guard) = self.queue.prepare_read() else {
                continue;
            };
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let ms = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe { libc::poll(&mut pfd, 1, ms.max(1)) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::Interrupted {
                    return Err(e.into());
                }
            } else if n > 0 {
                guard.read()?;
            }
        }
    }

    /// Ask for the next frame into the fill buffer (no-op if one is pending).
    fn request_ext(&mut self) -> Result<()> {
        if self.pending_ext.is_some() {
            return Ok(());
        }
        self.state.frame = FrameState::default();
        let Backend::Ext { session, .. } = &self.backend else {
            unreachable!()
        };
        let b = &self.buffers[self.fill];
        let frame = session.create_frame(&self.qh, ());
        frame.attach_buffer(&b.buffer);
        // The two buffers alternate, so each one is a frame behind: have the
        // compositor copy all of it. The reported damage still describes what
        // changed since the previous frame, which is what the encoder needs.
        frame.damage_buffer(0, 0, b.width as i32, b.height as i32);
        frame.capture();
        self.pending_ext = Some(frame);
        self.queue.flush()?;
        Ok(())
    }

    fn capture_ext(&mut self, deadline: Instant) -> Result<Step> {
        self.request_ext()?;
        if !self.dispatch_until(deadline, |s| s.frame.ready || s.frame.failed.is_some())? {
            return Ok(Step::Pending);
        }
        self.pending_ext.take().unwrap().destroy();
        if let Some(reason) = self.state.frame.failed.take() {
            if self.state.frame.constraints_changed {
                debug!("buffer constraints changed; reallocating");
                // The new batch may already have arrived (with its `done`);
                // the roundtrip collects it otherwise.
                self.queue.roundtrip(&mut self.state)?;
                self.wait_ext_constraints()?;
                return Ok(Step::Retry);
            }
            if self.is_dma() {
                warn!("dma-buf capture failed ({reason}); using shared memory");
                self.fallback_shm()?;
                return Ok(Step::Retry);
            }
            bail!("capture failed: {reason}");
        }
        self.shown = self.fill;
        self.fill ^= 1;
        // Map the frame (dma-buf: the driver may copy it to CPU memory here).
        let t = Instant::now();
        let b = &mut self.buffers[self.shown];
        self.mapped = match &mut b.mem {
            Mem::Shm(m) => (m.as_ptr(), m.len(), b.stride),
            Mem::Vk(i) => {
                let i = *i;
                let vk = self.vk.as_mut().unwrap();
                match vk.read_changed(i) {
                    Ok(changed) => {
                        if let Some(changed) = changed {
                            // The GPU compared the pixels: exactly these tiles
                            // changed (and only they were copied to `data`).
                            let t = crate::gpucapture::DIFF_TILE;
                            let cols = vk.diff_cols() as usize;
                            let f = &mut self.state.frame;
                            f.damage = changed
                                .iter()
                                .enumerate()
                                .filter(|(_, c)| **c)
                                .map(|(k, _)| Rect {
                                    x: (k % cols) as u32 * t,
                                    y: (k / cols) as u32 * t,
                                    w: t,
                                    h: t,
                                })
                                .collect();
                            f.exact_damage = true;
                        }
                        let d = vk.data(i);
                        (d.as_ptr(), d.len(), vk.width * 4)
                    }
                    Err(e) => {
                        warn!("reading the dma-buf back failed ({e:#}); using shared memory");
                        self.fallback_shm()?;
                        return Ok(Step::Retry);
                    }
                }
            }
            Mem::Dma(bo) => match bo.map() {
                Ok((d, st)) => (d.as_ptr(), d.len(), st),
                Err(e) => {
                    warn!("mapping the dma-buf failed ({e:#}); using shared memory");
                    self.fallback_shm()?;
                    return Ok(Step::Retry);
                }
            },
        };
        if self.is_dma() {
            self.map_us += t.elapsed().as_micros() as u64;
            self.map_n += 1;
            if self.map_n == 300 {
                info!(
                    "dma-buf map: {:.2} ms average",
                    self.map_us as f64 / 300_000.0
                );
                (self.map_us, self.map_n) = (0, 0);
            }
        }
        Ok(Step::Ready)
    }

    fn is_dma(&self) -> bool {
        matches!(
            self.buffers.first(),
            Some(ShmBuffer {
                mem: Mem::Dma(_) | Mem::Vk(_),
                ..
            })
        )
    }

    /// Give up on dma-buf capture and reallocate shared-memory buffers.
    fn fallback_shm(&mut self) -> Result<()> {
        self.dma_failed = true;
        self.pending_ext = None;
        let s = &self.state.ext_session;
        let format = pick_format(&s.shm_formats)
            .ok_or_else(|| anyhow!("no usable shm format offered: {:?}", s.shm_formats))?;
        let (w, h) = (s.width, s.height);
        for b in self.buffers.drain(..) {
            b.buffer.destroy();
        }
        self.vk = None;
        self.alloc_buffer(w, h, w * 4, format)
    }

    fn capture_wlr(&mut self, deadline: Instant) -> Result<Step> {
        if self.pending_wlr.is_none() {
            self.state.frame = FrameState::default();
            let Backend::Wlr { manager } = &self.backend else {
                unreachable!()
            };
            let frame =
                manager.capture_output(self.paint_cursor as i32, &self.output, &self.qh, ());
            self.pending_wlr = Some((frame, false));
        }
        if !self.pending_wlr.as_ref().unwrap().1 {
            if !self.dispatch_until(deadline, |s| {
                s.frame.wlr_buffer_done || s.frame.failed.is_some()
            })? {
                return Ok(Step::Pending);
            }
            if let Some(reason) = self.state.frame.failed.take() {
                self.pending_wlr.take().unwrap().0.destroy();
                bail!("screencopy failed: {reason}");
            }
            let (format, w, h, stride) = self
                .state
                .frame
                .wlr_buffer
                .ok_or_else(|| anyhow!("no shm buffer offered by screencopy"))?;
            self.alloc_buffer(w, h, stride, format)?;
            let b = &self.buffers[self.fill];
            let p = self.pending_wlr.as_mut().unwrap();
            // copy_with_damage waits until the output is damaged before copying.
            if self.first {
                p.0.copy(&b.buffer);
            } else {
                p.0.copy_with_damage(&b.buffer);
            }
            p.1 = true;
        }
        if !self.dispatch_until(deadline, |s| s.frame.ready || s.frame.failed.is_some())? {
            return Ok(Step::Pending);
        }
        self.pending_wlr.take().unwrap().0.destroy();
        if let Some(reason) = self.state.frame.failed.take() {
            bail!("screencopy failed: {reason}");
        }
        self.shown = self.fill;
        self.fill ^= 1;
        let b = &self.buffers[self.shown];
        if let Mem::Shm(m) = &b.mem {
            self.mapped = (m.as_ptr(), m.len(), b.stride);
        }
        Ok(Step::Ready)
    }
}

enum Step {
    Ready,
    Pending,
    Retry,
}

fn pick_format(formats: &[wl_shm::Format]) -> Option<wl_shm::Format> {
    use wl_shm::Format::*;
    [Xrgb8888, Argb8888, Xbgr8888, Abgr8888]
        .into_iter()
        .find(|f| formats.contains(f))
}

fn clip(r: &mut Rect, w: u32, h: u32) {
    r.x = r.x.min(w);
    r.y = r.y.min(h);
    r.w = r.w.min(w - r.x);
    r.h = r.h.min(h - r.y);
}

fn rect_from_i32(x: i32, y: i32, w: i32, h: i32) -> Rect {
    let x0 = x.max(0) as u32;
    let y0 = y.max(0) as u32;
    let x1 = (x + w).max(0) as u32;
    let y1 = (y + h).max(0) as u32;
    Rect {
        x: x0,
        y: y0,
        w: x1.saturating_sub(x0),
        h: y1.saturating_sub(y0),
    }
}

// ---------------------------------------------------------------- dispatch

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(o) = state.outputs.iter_mut().find(|o| &o.output == proxy)
        {
            o.name = Some(name);
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(State: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(State: wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(State: ExtOutputImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(State: ExtImageCaptureSourceV1);
wayland_client::delegate_noop!(State: ExtImageCopyCaptureManagerV1);
wayland_client::delegate_noop!(State: ZwlrScreencopyManagerV1);
wayland_client::delegate_noop!(State: ignore ZwpLinuxDmabufV1);
wayland_client::delegate_noop!(State: ignore ZwpLinuxBufferParamsV1);

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let s = &mut state.ext_session;
        // Constraint events come in batches ended by `done`, in any order
        // (Hyprland sends shm_format before buffer_size), so a batch is reset
        // by its first event, not by buffer_size.
        let constraint = matches!(
            event,
            Event::BufferSize { .. }
                | Event::ShmFormat { .. }
                | Event::DmabufDevice { .. }
                | Event::DmabufFormat { .. }
        );
        if constraint && s.batch_ended {
            s.shm_formats.clear();
            s.dmabuf_device = None;
            s.dmabuf_formats.clear();
            s.batch_ended = false;
            s.done = false;
        }
        match event {
            Event::BufferSize { width, height } => {
                s.width = width;
                s.height = height;
            }
            Event::ShmFormat {
                format: WEnum::Value(f),
            } => s.shm_formats.push(f),
            Event::DmabufDevice { device } => {
                if device.len() == 8 {
                    s.dmabuf_device = Some(u64::from_ne_bytes(device[..8].try_into().unwrap()));
                }
            }
            Event::DmabufFormat { format, modifiers } => {
                let mods = modifiers
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|c| u64::from_ne_bytes(*c))
                    .collect();
                s.dmabuf_formats.push((format, mods));
            }
            Event::Done => {
                s.done = true;
                s.batch_ended = true;
            }
            Event::Stopped => s.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::{Event, FailureReason};
        let f = &mut state.frame;
        match event {
            Event::Damage {
                x,
                y,
                width,
                height,
            } => f.damage.push(rect_from_i32(x, y, width, height)),
            Event::Ready => f.ready = true,
            Event::Failed { reason } => {
                f.constraints_changed =
                    matches!(reason, WEnum::Value(FailureReason::BufferConstraints));
                f.failed = Some(format!("{reason:?}"));
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let f = &mut state.frame;
        match event {
            Event::Buffer {
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } => {
                if pick_format(&[format]).is_some() && f.wlr_buffer.is_none() {
                    f.wlr_buffer = Some((format, width, height, stride));
                }
            }
            Event::BufferDone => f.wlr_buffer_done = true,
            Event::Damage {
                x,
                y,
                width,
                height,
            } => f.damage.push(Rect {
                x,
                y,
                w: width,
                h: height,
            }),
            Event::Ready { .. } => f.ready = true,
            Event::Failed => f.failed = Some("failed".into()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rect_clipping() {
        assert_eq!(
            rect_from_i32(-5, -5, 10, 10),
            Rect {
                x: 0,
                y: 0,
                w: 5,
                h: 5
            }
        );
        let mut r = Rect {
            x: 90,
            y: 90,
            w: 20,
            h: 20,
        };
        clip(&mut r, 100, 100);
        assert_eq!(
            r,
            Rect {
                x: 90,
                y: 90,
                w: 10,
                h: 10
            }
        );
    }
}
