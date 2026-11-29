//! One host session: handshake, video loop with flow control, input handling.

use crate::capture::Capturer;
use crate::encoder::{Encoder, Update};
use crate::input::{self, Geometry, Injector};
use crate::proto::{self, Buf, Configure, FrameAck, HelloDevice, Key, Pen, Touch, TileHeader, codec, msg};
use crate::pyrowave;
use crate::compositor::{self, OutputSpec, VirtualOutput};
use crate::transport::Link;
use anyhow::{Context, Result, bail};
use log::{debug, info, warn};
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub struct Options {
    /// Stream size override (default: device panel size).
    pub size: Option<(u32, u32)>,
    /// Max refresh in Hz (default: highest the device offers).
    pub max_refresh: Option<f64>,
    /// Use this existing output instead of creating a headless one.
    pub output: Option<String>,
    pub position: Option<(i32, i32)>,
    pub scale: f64,
    pub paint_cursor: bool,
    pub force_wlr: bool,
    /// Link throughput override in Mbit/s (default: measure).
    pub link_mbps: Option<f64>,
    pub pyrowave: bool,
    pub pyrowave_lib: Option<String>,
    pub chroma444: bool,
    pub no_input: bool,
    pub max_in_flight: u32,
    /// Recognise gestures (true) or pass raw multitouch through (false).
    pub gestures: bool,
    pub gesture_cfg: crate::gestures::Config,
    pub pan_mode: input::PanMode,
}

pub type Writer = Arc<Mutex<BufWriter<Box<dyn Write + Send>>>>;

fn send(w: &Writer, ty: u16, flags: u16, payload: &[u8]) -> Result<()> {
    let mut w = w.lock().unwrap();
    proto::write_msg(&mut *w, ty, flags, payload)?;
    w.flush()?;
    Ok(())
}

/// Requests from the UI (tray, signals) to the running session.
#[derive(Default)]
pub struct Control {
    /// User asked to end the session (confirmed in the tray).
    pub end: AtomicBool,
    /// The desktop is about to suspend.
    pub suspend: AtomicBool,
    /// Set once the session has told the tablet about the suspend.
    pub suspend_handled: AtomicBool,
    /// Process should exit.
    pub quit: AtomicBool,
    /// Session was ended on purpose; don't reconnect until `connect`.
    pub idle: AtomicBool,
    /// Start a new session (from the tray) after one was ended.
    pub connect: AtomicBool,
    pub status: Mutex<Status>,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub connected: bool,
    pub link: String,
    pub device: String,
    pub detail: String,
}

impl Control {
    pub fn set_status(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap());
    }
}

/// Why a session (one connection) ended.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// Either side ended it on purpose (BYE 1): tear everything down.
    UserEnded,
    /// The connection died without a BYE: keep the desk for the grace period.
    LinkLost { device_asleep: bool },
    /// We sent BYE 4 because the desktop is suspending.
    Suspended,
    /// The tablet appeared on USB while we're on Wi-Fi: reconnect over USB.
    Upgrade,
    /// Unrecoverable for this device (e.g. version mismatch).
    Rejected,
}

/// The previous stream during a link switch: closed with BYE 5 once the new
/// stream's handshake succeeds.
pub struct OldLink {
    writer: Writer,
    shutdown: Box<dyn Fn() + Send + Sync>,
}

impl OldLink {
    fn retire(self) {
        let _ = send(&self.writer, msg::BYE, 0, &proto::encode_bye(proto::bye::REPLACED, "switched link"));
        (self.shutdown)();
    }
}

/// Desktop-side state that outlives a connection, so a dropped or switched
/// link doesn't remove the monitor and shuffle the user's windows.
pub struct Desk {
    key: (u32, u32, u32),
    cap: Capturer,
    enc: Encoder,
    inj: Arc<Mutex<Option<Injector>>>,
    // Dropped last: removes the monitor.
    vout: VirtualOutput,
}

impl Desk {
    pub fn output_name(&self) -> &str {
        &self.vout.name
    }
}

#[derive(Default)]
struct Shared {
    last_ack: AtomicU32,
    ack_lock: Mutex<()>,
    ack_cv: Condvar,
    closed: AtomicBool,
    paused: AtomicBool,
    want_full: AtomicBool,
    /// Last time anything arrived from the device (host µs).
    last_rx_us: AtomicU64,
    /// BYE reason received from the device, if any.
    peer_bye: Mutex<Option<u32>>,
    clock: Mutex<ClockSync>,
    pong_cv: Condvar,
    acks: Mutex<Vec<FrameAck>>,
}

#[derive(Default)]
struct ClockSync {
    samples: Vec<(u64, i64)>, // (rtt, offset = device - host)
    probe_done: bool,
}

impl ClockSync {
    fn add(&mut self, rtt: u64, offset: i64) {
        self.samples.push((rtt, offset));
        if self.samples.len() > 16 {
            self.samples.remove(0);
        }
    }
    fn best(&self) -> Option<(u64, i64)> {
        self.samples.iter().min_by_key(|s| s.0).copied()
    }
}

pub struct SessionArgs<'a> {
    pub opts: &'a Options,
    pub ctl: &'a Control,
    pub session_id: [u8; 16],
    /// adb serial, and whether to check for a USB upgrade while on Wi-Fi.
    pub usb_serial: Option<String>,
    pub watch_usb: bool,
}

/// Run one connection. `desk` is reused if it matches the negotiated mode.
/// `wifi_addrs` is updated from the device's HELLO.
pub fn run(link: Link, a: &SessionArgs, desk: &mut Option<Desk>, previous: Option<OldLink>, wifi_addrs: &mut Vec<String>) -> Result<(End, Option<OldLink>)> {
    let opts = a.opts;
    let is_usb = link.is_usb();
    let Link { mut reader, writer, kind, shutdown } = link;
    let shutdown: Arc<dyn Fn() + Send + Sync> = Arc::from(shutdown);
    let writer: Writer = Arc::new(Mutex::new(BufWriter::with_capacity(1 << 20, writer)));

    // ---- handshake (bounded by the link timeout)
    let m = with_deadline(&shutdown, Duration::from_millis(proto::LINK_TIMEOUT_MS * 2), || proto::read_msg(&mut reader)).context("waiting for HELLO_DEVICE")?;
    if m.ty != msg::HELLO_DEVICE {
        bail!("expected HELLO_DEVICE, got 0x{:04x}", m.ty);
    }
    let dev = HelloDevice::decode(&m.payload)?;
    info!(
        "device: {} ({}) panel {}x{} refresh {:?} codecs {:#x} input {:#x} wifi {:?}",
        dev.name, dev.app_version, dev.panel_width, dev.panel_height, dev.refresh_mhz, dev.codecs, dev.input_caps, dev.wifi_addrs
    );
    if dev.major != proto::PROTO_MAJOR {
        let _ = send(&writer, msg::BYE, 0, &proto::encode_bye(proto::bye::VERSION, "protocol major version mismatch"));
        warn!("device speaks protocol {}.{}, we speak {}.{}", dev.major, dev.minor, proto::PROTO_MAJOR, proto::PROTO_MINOR);
        return Ok((End::Rejected, previous));
    }
    if !dev.wifi_addrs.is_empty() {
        *wifi_addrs = dev.wifi_addrs.clone();
    }
    send(&writer, msg::HELLO_HOST, 0, &proto::encode_hello_host(&hostname(), env!("CARGO_PKG_VERSION"), &a.session_id))?;
    // The new stream is up: retire the one it replaces.
    if let Some(old) = previous {
        info!("switching link: retiring previous stream");
        old.retire();
    }

    let (width, height) = opts.size.unwrap_or((dev.panel_width, dev.panel_height));
    let max_mhz = opts.max_refresh.map(|h| (h * 1000.0) as u32).unwrap_or(u32::MAX);
    let refresh_mhz = dev.refresh_mhz.iter().copied().filter(|r| *r <= max_mhz.saturating_add(500)).max().or(dev.refresh_mhz.iter().copied().min()).unwrap_or(60_000);

    // ---- desk: reuse across reconnects if the mode is unchanged
    let key = (width, height, refresh_mhz);
    if desk.as_ref().is_some_and(|d| d.key != key) {
        info!("display mode changed; recreating the virtual output");
        *desk = None;
    }
    let device_pyro = dev.codecs & (codec::PYROWAVE_420 | codec::PYROWAVE_444) != 0;
    let chroma444 = if opts.chroma444 { dev.codecs & codec::PYROWAVE_444 != 0 } else { dev.codecs & codec::PYROWAVE_420 == 0 };
    if desk.is_none() {
        *desk = Some(new_desk(opts, &dev, key, device_pyro, chroma444)?);
    }
    let d = desk.as_mut().unwrap();
    d.enc.force_full = true;
    if !device_pyro {
        d.enc.disable_pyro();
    }
    let mut codecs = codec::TILE_LZ4 | codec::TILE_RAW;
    if d.enc.has_pyro() {
        codecs |= if chroma444 { codec::PYROWAVE_444 } else { codec::PYROWAVE_420 };
    }

    // ---- reader thread (acks, clock, input)
    let shared = Arc::new(Shared::default());
    shared.last_rx_us.store(proto::now_us(), Ordering::SeqCst);
    let reader_shared = shared.clone();
    let recognizer = opts.gestures.then(|| crate::gestures::Recognizer::new(opts.gesture_cfg.clone()));
    let inj = d.inj.clone();
    let reader_thread = std::thread::Builder::new().name("inkwire-rx".into()).spawn(move || {
        let r = reader_loop(&mut reader, &reader_shared, &inj, recognizer);
        reader_shared.closed.store(true, Ordering::SeqCst);
        reader_shared.ack_cv.notify_all();
        reader_shared.pong_cv.notify_all();
        r
    })?;

    // ---- heartbeat: ping every second, drop the link after 3 s of silence
    {
        let w = writer.clone();
        let s = shared.clone();
        let shut = shutdown.clone();
        std::thread::spawn(move || {
            let mut seq = 0u32;
            while !s.closed.load(Ordering::SeqCst) {
                seq += 1;
                let mut b = Buf::default();
                b.u32(seq).u32(0).u64(proto::now_us());
                if send(&w, msg::PING, 0, &b.0).is_err() {
                    break;
                }
                for _ in 0..10 {
                    std::thread::sleep(Duration::from_millis(proto::PING_INTERVAL_MS / 10));
                    let silent = proto::now_us().saturating_sub(s.last_rx_us.load(Ordering::SeqCst));
                    if silent > proto::LINK_TIMEOUT_MS * 1000 {
                        warn!("no data from the tablet for {} ms; dropping the link", silent / 1000);
                        s.closed.store(true, Ordering::SeqCst);
                        s.ack_cv.notify_all();
                        s.pong_cv.notify_all();
                        shut();
                        return;
                    }
                    if s.closed.load(Ordering::SeqCst) {
                        return;
                    }
                }
            }
        });
    }

    // ---- link throughput (re-measured on every connection, so a faster link ramps up)
    let link_bps = match opts.link_mbps {
        Some(m) => m * 1e6,
        None => probe_throughput(&writer, &shared).unwrap_or_else(|e| {
            warn!("throughput probe failed ({e:#}); assuming 250 Mbit/s");
            250e6
        }),
    };
    let budget = (link_bps / 8.0 / (refresh_mhz as f64 / 1000.0) * 0.85) as usize;
    info!("link {kind}: {:.0} Mbit/s → {} KiB per frame at {:.2} Hz", link_bps / 1e6, budget / 1024, refresh_mhz as f64 / 1000.0);

    let cfg = Configure {
        config_id: 1,
        width,
        height,
        refresh_mhz,
        codecs,
        tile_size: 64,
        color: 0,
        scale_mode: if (width, height) == (dev.panel_width, dev.panel_height) { 0 } else { 1 },
        link_budget_kbps: (link_bps / 1000.0) as u32,
    };
    send(&writer, msg::CONFIGURE, 0, &cfg.encode())?;
    a.ctl.set_status(|s| {
        s.connected = true;
        s.link = format!("{} ({:.0} Mbit/s)", if is_usb { "USB" } else { "Wi-Fi" }, link_bps / 1e6);
        s.device = dev.name.clone();
        s.detail = format!("{width}x{height} @ {:.0} Hz on {}", refresh_mhz as f64 / 1000.0, d.vout.name);
    });

    // ---- video loop
    let mut frame_id: u32 = 0;
    let mut stats_t = Instant::now();
    let mut usb_check = Instant::now();
    let mut acc = Acc::default();
    let end = loop {
        if shared.closed.load(Ordering::SeqCst) {
            break link_end(&shared);
        }
        if a.ctl.end.swap(false, Ordering::SeqCst) {
            info!("ending the session (requested on the desktop)");
            let _ = send(&writer, msg::BYE, 0, &proto::encode_bye(proto::bye::USER, "session ended on the desktop"));
            break End::UserEnded;
        }
        if a.ctl.suspend.load(Ordering::SeqCst) {
            info!("desktop is suspending");
            let _ = send(&writer, msg::BYE, 0, &proto::encode_bye(proto::bye::HOST_SUSPEND, "desktop is going to sleep"));
            a.ctl.suspend_handled.store(true, Ordering::SeqCst);
            break End::Suspended;
        }
        if a.watch_usb && !is_usb && usb_check.elapsed() >= Duration::from_secs(2) {
            usb_check = Instant::now();
            if crate::transport::usb_available(a.usb_serial.as_deref()) {
                info!("tablet is on USB again; upgrading the link");
                // Keep this stream open until the USB handshake succeeds.
                let old = OldLink { writer: writer.clone(), shutdown: Box::new({ let s = shutdown.clone(); move || s() }) };
                shared.closed.store(true, Ordering::SeqCst);
                let _ = reader_thread.join();
                a.ctl.set_status(|s| s.connected = false);
                return Ok((End::Upgrade, Some(old)));
            }
        }
        // Flow control: wait until fewer than max_in_flight frames are unacked.
        // Not capturing meanwhile lets the compositor accumulate damage.
        {
            let g = shared.ack_lock.lock().unwrap();
            let busy = frame_id.wrapping_sub(shared.last_ack.load(Ordering::SeqCst)) >= opts.max_in_flight || shared.paused.load(Ordering::SeqCst);
            if busy {
                let _ = shared.ack_cv.wait_timeout(g, Duration::from_millis(100)).unwrap();
                continue;
            }
        }
        if shared.want_full.swap(false, Ordering::SeqCst) {
            d.enc.force_full = true;
        }
        if !d.cap.next_frame_timeout(Duration::from_millis(100))? {
            continue;
        }
        let frame = d.cap.take_frame();
        let capture_us = frame.time_us;
        let (updates, full, st) = d.enc.encode(&frame, budget);
        if updates.is_empty() {
            continue;
        }
        frame_id = frame_id.wrapping_add(1);
        let bytes = match write_frame(&writer, frame_id, cfg.config_id, capture_us, full, &updates) {
            Ok(b) => b,
            Err(e) => {
                debug!("write failed: {e:#}");
                shared.closed.store(true, Ordering::SeqCst);
                continue;
            }
        };
        acc.frames += 1;
        acc.bytes += bytes;
        acc.encode_us += st.encode_us;
        acc.pyro += (st.pyro_bytes > 0) as u64;
        acc.send_us += proto::now_us() - capture_us - st.encode_us;
        debug!("frame {frame_id}: {} updates, {} B, tiles {} pyro {} refine {} enc {}us", updates.len(), bytes, st.changed_tiles, st.pyro_bytes, st.refine_bytes, st.encode_us);

        if stats_t.elapsed() >= Duration::from_secs(2) {
            report(&shared, &mut acc, stats_t.elapsed(), d.enc.lossy_tiles());
            stats_t = Instant::now();
        }
    };
    a.ctl.set_status(|s| s.connected = false);
    shared.closed.store(true, Ordering::SeqCst);
    shutdown();
    if let Ok(Err(e)) = reader_thread.join() {
        debug!("reader: {e:#}");
    }
    // Release any held pen buttons, touches or pan drag.
    if let Some(i) = d.inj.lock().unwrap().as_mut() {
        i.release_all();
    }
    Ok((end, None))
}

fn link_end(shared: &Shared) -> End {
    match *shared.peer_bye.lock().unwrap() {
        Some(r) if r == proto::bye::USER => {
            info!("the tablet ended the session");
            End::UserEnded
        }
        Some(r) if r == proto::bye::VERSION || r == proto::bye::ERROR => End::Rejected,
        _ => End::LinkLost { device_asleep: shared.paused.load(Ordering::SeqCst) },
    }
}

/// Run a blocking read with a deadline, shutting the link down if it expires.
fn with_deadline<T>(shutdown: &Arc<dyn Fn() + Send + Sync>, d: Duration, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let done = Arc::new(AtomicBool::new(false));
    let (dn, sh) = (done.clone(), shutdown.clone());
    std::thread::spawn(move || {
        std::thread::sleep(d);
        if !dn.load(Ordering::SeqCst) {
            sh();
        }
    });
    let r = f();
    done.store(true, Ordering::SeqCst);
    r
}

fn new_desk(opts: &Options, dev: &HelloDevice, key: (u32, u32, u32), device_pyro: bool, chroma444: bool) -> Result<Desk> {
    let (width, height, refresh_mhz) = key;
    let pyro = if opts.pyrowave && device_pyro {
        match pyrowave::Device::open(opts.pyrowave_lib.as_deref()) {
            Ok(d) => Some(pyrowave::EncoderCache::new(d)),
            Err(e) => {
                warn!("PyroWave unavailable, lossless only: {e:#}");
                None
            }
        }
    } else {
        if !device_pyro {
            info!("device has no PyroWave decoder; lossless only");
        }
        None
    };
    let geo = Geometry {
        width,
        height,
        width_mm: dev.physical_width_um as f32 / 1000.0 * (width as f32 / dev.panel_width.max(1) as f32),
        height_mm: dev.physical_height_um as f32 / 1000.0 * (height as f32 / dev.panel_height.max(1) as f32),
    };
    let injector = if opts.no_input {
        None
    } else {
        match Injector::new(geo) {
            Ok(mut i) => {
                i.pan_mode = opts.pan_mode;
                Some(i)
            }
            Err(e) => {
                warn!("input injection disabled: {e:#}");
                None
            }
        }
    };
    let kind = compositor::detect()?;
    let spec = OutputSpec { width, height, refresh_mhz, scale: opts.scale, position: opts.position };
    let vout = VirtualOutput::create(kind, &spec, opts.output.as_deref())?;
    if injector.is_some() {
        for (p, n) in [(input::PRODUCT_PEN, input::PEN_NAME), (input::PRODUCT_TOUCH, input::TOUCH_NAME), (input::PRODUCT_POINTER, input::POINTER_NAME)] {
            if let Err(e) = vout.map_input(&input::sway_identifier(p, n), n) {
                warn!("could not map {n} to {}: {e:#}", vout.name);
            }
        }
    }
    let cap = Capturer::new(&vout.name, opts.paint_cursor, opts.force_wlr)?;
    let enc = Encoder::new(width, height, 64, pyro, chroma444);
    Ok(Desk { key, cap, enc, inj: Arc::new(Mutex::new(injector)), vout })
}

#[derive(Default)]
struct Acc {
    frames: u64,
    bytes: u64,
    encode_us: u64,
    send_us: u64,
    pyro: u64,
}

fn report(shared: &Shared, acc: &mut Acc, dt: Duration, lossy: usize) {
    let secs = dt.as_secs_f64();
    let offset = shared.clock.lock().unwrap().best().map(|b| b.1);
    let acks = std::mem::take(&mut *shared.acks.lock().unwrap());
    let _ = acks;
    let n = acc.frames.max(1);
    info!(
        "{:.1} fps, {:.1} Mbit/s, encode {:.2} ms, send {:.2} ms, pyro frames {}, lossy tiles {}{}",
        acc.frames as f64 / secs,
        acc.bytes as f64 * 8.0 / secs / 1e6,
        acc.encode_us as f64 / n as f64 / 1000.0,
        acc.send_us as f64 / n as f64 / 1000.0,
        acc.pyro,
        lossy,
        offset.map(|o| format!(", clock offset {o} us")).unwrap_or_default()
    );
    *acc = Acc::default();
}

fn write_frame(w: &Writer, frame_id: u32, config_id: u32, capture_us: u64, full: bool, updates: &[Update]) -> Result<u64> {
    let mut w = w.lock().unwrap();
    let mut b = Buf::with_capacity(20);
    b.u32(frame_id).u32(config_id).u64(capture_us).u32(updates.len() as u32);
    proto::write_msg(&mut *w, msg::FRAME_BEGIN, if full { proto::FRAME_FULL } else { 0 }, &b.0)?;
    let mut bytes = 0u64;
    for u in updates {
        match u {
            Update::Tile { hdr, data } => {
                let mut h = Buf::with_capacity(TileHeader::LEN);
                hdr.write(&mut h);
                w.write_all(&proto::header(msg::TILE, 0, TileHeader::LEN + data.len()))?;
                w.write_all(&h.0)?;
                w.write_all(data)?;
                bytes += data.len() as u64;
            }
            Update::Pyro { rect, chroma, packets } => {
                let len = 16 + packets.iter().map(|p| 4 + p.len()).sum::<usize>();
                let mut h = Buf::with_capacity(16);
                h.u16(rect.x as u16).u16(rect.y as u16).u16(rect.w as u16).u16(rect.h as u16).u8(*chroma).bytes(&[0; 3]).u32(packets.len() as u32);
                w.write_all(&proto::header(msg::PYROWAVE, 0, len))?;
                w.write_all(&h.0)?;
                for p in packets {
                    w.write_all(&(p.len() as u32).to_le_bytes())?;
                    w.write_all(p)?;
                    bytes += p.len() as u64;
                }
            }
        }
    }
    let mut e = Buf::with_capacity(8);
    e.u32(frame_id).u32(bytes as u32);
    proto::write_msg(&mut *w, msg::FRAME_END, 0, &e.0)?;
    w.flush()?;
    Ok(bytes)
}

/// Send 4 MiB of FILL followed by a PING; throughput = bytes / time-to-PONG.
fn probe_throughput(w: &Writer, shared: &Shared) -> Result<f64> {
    const CHUNK: usize = 256 * 1024;
    const TOTAL: usize = 4 * 1024 * 1024;
    let zeros = vec![0u8; CHUNK];
    let t0 = proto::now_us();
    for _ in 0..TOTAL / CHUNK {
        send(w, msg::FILL, 0, &zeros)?;
    }
    let seq = PROBE_SEQ;
    let mut b = Buf::default();
    b.u32(seq).u32(0).u64(t0);
    send(w, msg::PING, 0, &b.0)?;
    let mut c = shared.clock.lock().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !c.probe_done {
        if shared.closed.load(Ordering::SeqCst) || Instant::now() > deadline {
            bail!("no PONG");
        }
        c = shared.pong_cv.wait_timeout(c, Duration::from_millis(200)).unwrap().0;
    }
    let dt = (proto::now_us() - t0) as f64 / 1e6;
    Ok(TOTAL as f64 * 8.0 / dt)
}

fn reader_loop(
    r: &mut Box<dyn std::io::Read + Send>,
    shared: &Shared,
    inj: &Mutex<Option<Injector>>,
    mut gestures: Option<crate::gestures::Recognizer>,
) -> Result<()> {
    let mut pen_in_range = false;
    let perform = |inj: &Mutex<Option<Injector>>, actions: Vec<crate::gestures::Action>| {
        if let Some(i) = inj.lock().unwrap().as_mut() {
            for a in &actions {
                if let Err(e) = i.gesture(a) {
                    warn!("gesture inject: {e:#}");
                }
            }
        }
    };
    loop {
        let m = match proto::read_msg(r) {
            Ok(m) => m,
            Err(e) => {
                if !shared.closed.load(Ordering::SeqCst) {
                    info!("tablet disconnected: {e:#}");
                }
                return Ok(());
            }
        };
        shared.last_rx_us.store(proto::now_us(), Ordering::SeqCst);
        match m.ty {
            msg::FRAME_ACK => {
                let a = FrameAck::decode(&m.payload)?;
                shared.last_ack.store(a.frame_id, Ordering::SeqCst);
                let _g = shared.ack_lock.lock().unwrap();
                shared.ack_cv.notify_all();
                shared.acks.lock().unwrap().push(a);
            }
            msg::PEN => {
                let p = Pen::decode(&m.payload)?;
                let in_range = p.buttons & proto::pen::IN_RANGE != 0;
                if in_range && !pen_in_range
                    && let Some(g) = gestures.as_mut() {
                        perform(inj, g.pen_in_range());
                    }
                pen_in_range = in_range;
                if let Some(i) = inj.lock().unwrap().as_mut()
                    && let Err(e) = i.pen(&p) {
                        warn!("pen inject: {e:#}");
                    }
            }
            msg::TOUCH => {
                let t = Touch::decode(&m.payload)?;
                if let Some(g) = gestures.as_mut() {
                    // Palm rejection: no touch gestures while the pen is near the screen.
                    if !pen_in_range {
                        let actions = g.feed(&t);
                        perform(inj, actions);
                    }
                } else if let Some(i) = inj.lock().unwrap().as_mut()
                    && let Err(e) = i.touch(&t) {
                        warn!("touch inject: {e:#}");
                    }
            }
            msg::KEY => {
                let k = Key::decode(&m.payload)?;
                if let Some(i) = inj.lock().unwrap().as_mut() {
                    i.key(k.code, k.pressed)?;
                }
            }
            msg::PONG => {
                let mut c = proto::Cur::new(&m.payload);
                let seq = c.u32()?;
                c.skip(4)?;
                let host_us = c.u64()?;
                let dev_us = c.u64()?;
                let now = proto::now_us();
                let rtt = now.saturating_sub(host_us);
                let mut cs = shared.clock.lock().unwrap();
                if seq == PROBE_SEQ {
                    cs.probe_done = true;
                } else {
                    cs.add(rtt, dev_us as i64 - (host_us + rtt / 2) as i64);
                }
                shared.pong_cv.notify_all();
            }
            msg::CONFIGURE_ACK => {
                let mut c = proto::Cur::new(&m.payload);
                let id = c.u32()?;
                let status = c.u32()?;
                if status != 0 {
                    bail!("device rejected configuration {id}: status {status}");
                }
                debug!("configuration {id} accepted");
            }
            msg::DEVICE_EVENT => {
                let kind = proto::Cur::new(&m.payload).u32()?;
                match kind {
                    1 => shared.paused.store(true, Ordering::SeqCst),
                    2 => {
                        shared.paused.store(false, Ordering::SeqCst);
                        shared.want_full.store(true, Ordering::SeqCst);
                        shared.ack_cv.notify_all();
                    }
                    _ => {}
                }
            }
            msg::STATS => {
                let mut c = proto::Cur::new(&m.payload);
                let (n, mean, max) = (c.u32()?, c.u32()?, c.u32()?);
                debug!("device: {n} frames, decode mean {mean} us max {max} us");
            }
            msg::BYE => {
                let mut c = proto::Cur::new(&m.payload);
                let reason = c.u32().unwrap_or(0);
                let text = c.string().unwrap_or_default();
                info!("tablet said bye ({reason}): {text}");
                *shared.peer_bye.lock().unwrap() = Some(reason);
                return Ok(());
            }
            other => debug!("ignoring message 0x{other:04x}"),
        }
    }
}

const PROBE_SEQ: u32 = 0xFFFF_0000;

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).unwrap_or_else(|_| "linux".into())
}
