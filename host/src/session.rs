//! One host session: handshake, video loop with flow control, input handling.

use crate::auxlink;
use crate::capture::Capturer;
use crate::capture::Rect;
use crate::compositor::{self, OutputSpec, VirtualOutput};
use crate::encoder::{Encoder, Update};
use crate::input::{self, Geometry, Injector};
use crate::proto::{
    self, Buf, Configure, FrameAck, HelloDevice, Key, Mouse, Pen, TileHeader, Touch, codec, msg,
};
use crate::pyrowave;
use crate::transport::Link;
use anyhow::{Context, Result, bail};
use log::{debug, info, warn};
use std::collections::VecDeque;
use std::io::{BufWriter, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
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
    /// Half-res lossless tier for big fresh changes (§5.10), if the device has it.
    pub half: bool,
    /// Dense lossless packing (zstd, GDIFF; §5.3) for changes too big for
    /// plain LZ4, if the device has it.
    pub dense: bool,
    pub pyrowave_lib: Option<String>,
    /// PyroWave chroma: chosen while running, or fixed.
    pub chroma: crate::chroma::Mode,
    pub no_input: bool,
    pub max_in_flight: u32,
    /// Recognise gestures (true) or pass raw multitouch through (false).
    pub gestures: bool,
    pub gesture_cfg: crate::gestures::Config,
    pub pan_mode: input::PanMode,
    /// Log the debug stats every second (otherwise at debug level).
    pub stats_log: bool,
    /// While on USB, also connect over Wi-Fi (PROTOCOL.md §8): refinement
    /// and a copy of the input go over it, and it takes over at once if USB
    /// drops.
    pub wifi_assist: bool,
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
    /// The virtual monitor exists (connected, or kept while reconnecting),
    /// so there is a session the tray can end.
    pub monitor: AtomicBool,
    /// "Prefer quality" preset (PROTOCOL.md 4.7): step the refresh down
    /// before compressing. Otherwise "prefer responsiveness".
    pub prefer_quality: AtomicBool,
    /// How prefer quality lowers the rate ([`crate::rate::StepDown`] as u8).
    pub step_down: AtomicU8,
    /// Split frames across USB and Wi-Fi while Wi-Fi assist is up (§8.3).
    pub stripe: AtomicBool,
    /// The connected tablet's native refresh (mHz), 0 = none yet; the tray
    /// offers the step-down modes that differ at this rate.
    pub native_mhz: AtomicU32,
    /// Bumped when the preset is changed on the desktop, so the session
    /// tells the tablet.
    pub prefer_gen: AtomicU32,
    pub status: Mutex<Status>,
    /// Debug stats lines for the tray, refreshed every second while connected.
    pub stats: Mutex<Vec<String>>,
    /// Android devices on USB that could be used in accessory mode but
    /// aren't paired yet (offered in the tray).
    pub aoa_candidates: Mutex<Vec<crate::aoa::Candidate>>,
    /// USB serials the user chose to use in accessory mode.
    pub aoa_paired: Mutex<Vec<String>>,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub connected: bool,
    pub link: String,
    pub device: String,
    pub detail: String,
}

impl Control {
    /// Pair a tablet for accessory mode (from the tray) and save it.
    pub fn pair_aoa(&self, serial: &str) {
        let mut p = self.aoa_paired.lock().unwrap();
        if !p.iter().any(|s| s == serial) {
            p.push(serial.to_string());
            crate::settings::set_aoa_paired(&p);
        }
        self.aoa_candidates
            .lock()
            .unwrap()
            .retain(|c| c.serial != serial);
    }

    /// Change the preset from the desktop (tray): save it and tell the tablet.
    pub fn set_prefer_quality(&self, q: bool) {
        self.prefer_quality.store(q, Ordering::SeqCst);
        self.prefer_gen.fetch_add(1, Ordering::SeqCst);
        crate::settings::set_prefer_quality(q);
    }

    /// Change how prefer quality steps down (tray): save it, tell the tablet.
    pub fn set_step_down(&self, m: crate::rate::StepDown) {
        self.step_down.store(m.to_u8(), Ordering::SeqCst);
        self.prefer_gen.fetch_add(1, Ordering::SeqCst);
        crate::settings::set_step_down(m);
    }

    /// Turn frame striping on or off (tray): save it.
    pub fn set_stripe(&self, on: bool) {
        self.stripe.store(on, Ordering::SeqCst);
        crate::settings::set_stripe(on);
    }

    pub fn step_down(&self) -> crate::rate::StepDown {
        crate::rate::StepDown::from_u8(self.step_down.load(Ordering::SeqCst))
    }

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

/// The previous stream during a link switch. It stays fully alive (its
/// heartbeat keeps pinging and its reader keeps injecting input) until the
/// new stream's handshake succeeds; then it's closed with BYE 5. Dropped
/// without `retire` (the new stream failed), it's just closed.
pub struct OldLink {
    /// The link kind the session was on when it asked to switch, which is
    /// not the kind it connected over once Wi-Fi assist took over from USB.
    pub kind: &'static str,
    writer: Writer,
    shutdown: Arc<dyn Fn() + Send + Sync>,
    shared: Arc<Shared>,
    reader: Option<std::thread::JoinHandle<Result<()>>>,
}

impl OldLink {
    fn retire(self) {
        let _ = send(
            &self.writer,
            msg::BYE,
            0,
            &proto::encode_bye(proto::bye::REPLACED, "switched link"),
        );
        // Drop closes it.
    }

    fn close(&mut self) {
        let Some(reader) = self.reader.take() else {
            return;
        };
        self.shared.closed.store(true, Ordering::SeqCst);
        self.shared.ack_cv.notify_all();
        self.shared.pong_cv.notify_all();
        (self.shutdown)();
        let _ = reader.join();
    }
}

impl Drop for OldLink {
    fn drop(&mut self) {
        self.close();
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
    /// The device sent HELLO_DEVICE mid-session: the app restarted and its new
    /// stream came in on the link we still had open (USB accessory mode has no
    /// hang-up), so it waits for a handshake this session will never send.
    peer_restarted: AtomicBool,
    clock: Mutex<ClockSync>,
    pong_cv: Condvar,
    acks: Mutex<Vec<FrameAck>>,
    /// Refresh the device reports in STATS (millihertz), 0 = not yet.
    device_refresh_mhz: AtomicU32,
    /// PREFERENCES from the device, not yet applied (`u32::MAX` = none).
    peer_preset: AtomicU32,
    /// DISPLAY_MODES from the device, not yet applied.
    display_modes: Mutex<Option<Vec<u32>>>,
    /// Frames sent and not yet acked: (frame_id, host µs the write began, bytes).
    sent: Mutex<std::collections::VecDeque<(u32, u64, u64, u64)>>,
    /// Link throughput estimate, bit/s (FILL probe, then FRAME_ACK timing).
    link_bps: AtomicU64,
    /// `--link-mbps` given: don't re-estimate.
    link_fixed: AtomicBool,
    /// Host µs when the previous acked frame finished arriving.
    prev_recv_host_us: AtomicU64,
    /// Recent throughput samples (bytes, µs), see `update_throughput`.
    tput_window: Mutex<std::collections::VecDeque<(u64, u64)>>,
    /// Capture → presented on the tablet (from FRAME_ACK), this window.
    present_lat: Mutex<LatAcc>,
    /// Tablet input event → injected on the desktop, this window.
    input_lat: Mutex<LatAcc>,
    /// Latest STATS from the device.
    dev_stats: Mutex<Option<proto::DeviceStats>>,
    /// PyroWave decode cost from the latest STATS, not yet given to the
    /// chroma choice: (GPU µs, thousand pixels).
    pw_cost: Mutex<Option<(u32, u32)>>,
    /// Acks of frames that had a striped part: (frame_id, updates that
    /// missed the deadline, Wi-Fi part's finish minus USB part's, µs,
    /// whether the tablet reports its late parts with STRIPE_LATE).
    stripe_acks: Mutex<Vec<(u32, u32, i64, bool)>>,
    /// STRIPE_LATE reports: (frame_id, applied).
    stripe_late: Mutex<Vec<(u32, bool)>>,
}

impl Shared {
    fn new() -> Arc<Shared> {
        let s = Shared::default();
        s.last_rx_us.store(proto::now_us(), Ordering::SeqCst);
        s.peer_preset.store(u32::MAX, Ordering::SeqCst);
        Arc::new(s)
    }

    /// Takes over the session state of `old` when this stream becomes the
    /// primary (Wi-Fi promoted after USB dropped). Frames up to `frame_id`
    /// count as acknowledged: the ones that were lost are re-sent as
    /// refinement instead.
    fn inherit(&self, old: &Shared, frame_id: u32) {
        for (a, b) in [
            (&self.paused, &old.paused),
            (&self.want_full, &old.want_full),
        ] {
            a.store(b.load(Ordering::SeqCst), Ordering::SeqCst);
        }
        self.device_refresh_mhz.store(
            old.device_refresh_mhz.load(Ordering::SeqCst),
            Ordering::SeqCst,
        );
        self.peer_preset
            .store(old.peer_preset.load(Ordering::SeqCst), Ordering::SeqCst);
        if let Some(m) = old.display_modes.lock().unwrap().take() {
            *self.display_modes.lock().unwrap() = Some(m);
        }
        *self.dev_stats.lock().unwrap() = old.dev_stats.lock().unwrap().clone();
        self.last_ack.store(frame_id, Ordering::SeqCst);
    }
}

#[derive(Default, Clone, Copy)]
struct LatAcc {
    n: u64,
    sum_us: u64,
    max_us: u64,
}

impl LatAcc {
    fn add(&mut self, us: u64) {
        self.n += 1;
        self.sum_us += us;
        self.max_us = self.max_us.max(us);
    }
    fn mean_us(&self) -> u64 {
        self.sum_us / self.n.max(1)
    }
}

#[derive(Default)]
struct ClockSync {
    samples: Vec<(u64, i64)>, // (rtt, offset = device - host)
    probe_done: bool,
    /// PINGs sent before this (host µs) waited behind the throughput probe's
    /// FILL data: their round trip says nothing about the link.
    ignore_before_us: u64,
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
    /// Every 2 s: given the current link kind ("aoa", "adb", "tcp"), is a
    /// better link available now (e.g. the tablet was plugged back in)?
    pub better_link: Option<&'a (dyn Fn(&str) -> bool + Sync)>,
}

/// Run one connection. `desk` is reused if it matches the negotiated mode.
/// `wifi_addrs` is updated from the device's HELLO.
pub fn run(
    link: Link,
    a: &SessionArgs,
    desk: &mut Option<Desk>,
    previous: Option<OldLink>,
    wifi_addrs: &mut Vec<String>,
) -> Result<(End, Option<OldLink>)> {
    let opts = a.opts;
    let is_usb = link.is_usb();
    let Link {
        mut reader,
        writer,
        mut kind,
        shutdown,
    } = link;
    let mut shutdown: Arc<dyn Fn() + Send + Sync> = Arc::from(shutdown);
    let mut writer: Writer = Arc::new(Mutex::new(BufWriter::with_capacity(1 << 20, writer)));

    // ---- handshake (bounded by the link timeout)
    // Anything before HELLO_DEVICE is left over from a stream the tablet still
    // thinks is running (USB accessory mode has no hang-up: a host that quit
    // or restarted looks the same to the tablet). Tell it once to start over
    // (BYE "replaced": it ends that stream quietly and says HELLO again) and
    // skip what was already in flight.
    let m = with_deadline(
        &shutdown,
        Duration::from_millis(proto::LINK_TIMEOUT_MS * 4),
        || {
            let mut told = false;
            loop {
                let m = proto::read_msg(&mut reader)?;
                if m.ty == msg::HELLO_DEVICE {
                    return Ok(m);
                }
                if !told {
                    info!(
                        "the tablet is still on an earlier stream (got 0x{:04x}); asking it to start over",
                        m.ty
                    );
                    let _ = send(
                        &writer,
                        msg::BYE,
                        0,
                        &proto::encode_bye(proto::bye::REPLACED, "the computer reconnected"),
                    );
                    told = true;
                }
            }
        },
    )
    .context("waiting for HELLO_DEVICE")?;
    let dev = HelloDevice::decode(&m.payload)?;
    info!(
        "device: {} ({}) panel {}x{} refresh {:?} codecs {:#x} input {:#x} wifi {:?}",
        dev.name,
        dev.app_version,
        dev.panel_width,
        dev.panel_height,
        dev.refresh_mhz,
        dev.codecs,
        dev.input_caps,
        dev.wifi_addrs
    );
    if dev.major != proto::PROTO_MAJOR {
        let _ = send(
            &writer,
            msg::BYE,
            0,
            &proto::encode_bye(proto::bye::VERSION, "protocol major version mismatch"),
        );
        warn!(
            "device speaks protocol {}.{}, we speak {}.{}",
            dev.major,
            dev.minor,
            proto::PROTO_MAJOR,
            proto::PROTO_MINOR
        );
        return Ok((End::Rejected, previous));
    }
    if !dev.wifi_addrs.is_empty() {
        *wifi_addrs = dev.wifi_addrs.clone();
    }
    send(
        &writer,
        msg::HELLO_HOST,
        0,
        &proto::encode_hello_host(&hostname(), env!("CARGO_PKG_VERSION"), &a.session_id),
    )?;

    let (width, height) = opts.size.unwrap_or((dev.panel_width, dev.panel_height));
    let max_mhz = opts
        .max_refresh
        .map(|h| (h * 1000.0) as u32)
        .unwrap_or(u32::MAX);
    let refresh_mhz = target_refresh(&dev.refresh_mhz, max_mhz);

    // ---- desk: reuse across reconnects if the size is unchanged (the
    // refresh is changed in place)
    let key = (width, height, refresh_mhz);
    if desk
        .as_ref()
        .is_some_and(|d| (d.key.0, d.key.1) != (width, height))
    {
        info!("display mode changed; recreating the virtual output");
        *desk = None;
    }
    let device_pyro = dev.codecs & (codec::PYROWAVE_420 | codec::PYROWAVE_444) != 0;
    let mut chroma_ctl = crate::chroma::ChromaCtl::new(
        opts.chroma,
        dev.codecs & codec::PYROWAVE_420 != 0,
        dev.codecs & codec::PYROWAVE_444 != 0,
    );
    let chroma444 = chroma_ctl.chroma() == pyrowave::CHROMA_444;
    if desk.is_none() {
        *desk = Some(new_desk(opts, &dev, key, device_pyro, chroma444)?);
    }
    let d = desk.as_mut().unwrap();
    d.key = key;
    if let Err(e) = d.vout.set_refresh(refresh_mhz) {
        warn!("could not set the virtual monitor's refresh: {e:#}");
    }
    d.enc.force_full = true;
    d.enc.set_pyro_chroma(chroma_ctl.chroma());
    if !device_pyro {
        d.enc.disable_pyro();
    }
    let mut codecs = codec::TILE_LZ4 | codec::TILE_RAW;
    let half = opts.half && dev.codecs & codec::TILE_HALF != 0;
    d.enc.set_half(half);
    if half {
        codecs |= codec::TILE_HALF;
    }
    let pack = dense_packer(opts.dense, dev.codecs);
    d.enc.set_pack(pack);
    if pack.zstd {
        codecs |= codec::TILE_ZSTD;
    }
    if pack.gdiff {
        codecs |= codec::TILE_GDIFF;
    }
    if d.enc.has_pyro() {
        codecs |= if chroma_ctl.switches() {
            codec::PYROWAVE_420 | codec::PYROWAVE_444
        } else if chroma444 {
            codec::PYROWAVE_444
        } else {
            codec::PYROWAVE_420
        };
    }

    // ---- reader thread (acks, clock, input)
    let mut shared = Shared::new();
    let sink = Arc::new(InputSink::new(
        d.inj.clone(),
        opts.gestures
            .then(|| crate::gestures::Recognizer::new(opts.gesture_cfg.clone())),
    ));
    let mut reader_thread = Some(spawn_reader(
        reader,
        shared.clone(),
        sink.clone(),
        "inkwire-rx",
    )?);

    // ---- heartbeat: ping every second, drop the link after 3 s of silence
    spawn_heartbeat(writer.clone(), shared.clone(), shutdown.clone(), "the link");

    // ---- link throughput (re-measured on every connection, so a faster link ramps up)
    let link_bps = match opts.link_mbps {
        Some(m) => m * 1e6,
        None => probe_throughput(&writer, &shared).unwrap_or_else(|e| {
            warn!("throughput probe failed ({e:#}); assuming 250 Mbit/s");
            250e6
        }),
    };
    shared.link_bps.store(link_bps as u64, Ordering::SeqCst);
    shared
        .link_fixed
        .store(opts.link_mbps.is_some(), Ordering::SeqCst);
    let budget_at = |bps: u64, mhz: u32| (bps as f64 / 8.0 / (mhz as f64 / 1000.0) * 0.85) as usize;
    let mut budget = budget_at(link_bps as u64, refresh_mhz);
    info!(
        "link {kind}: {:.0} Mbit/s → {} KiB per frame at {:.2} Hz",
        link_bps / 1e6,
        budget / 1024,
        refresh_mhz as f64 / 1000.0
    );

    let cfg = Configure {
        config_id: 1,
        width,
        height,
        refresh_mhz,
        codecs,
        tile_size: 64,
        color: 0,
        scale_mode: if (width, height) == (dev.panel_width, dev.panel_height) {
            0
        } else {
            1
        },
        link_budget_kbps: (link_bps / 1000.0) as u32,
    };
    send(&writer, msg::CONFIGURE, 0, &cfg.encode())?;
    // The tablet switches to this stream when it gets CONFIGURE: retire the
    // one it replaces. (Until now the old stream kept the tablet's session
    // alive, so a failed switch just closes it.)
    if let Some(old) = previous {
        info!("switching link: retiring previous stream");
        old.retire();
    }
    let prefs_of = |ctl: &Control| {
        let q = ctl.prefer_quality.load(Ordering::SeqCst);
        let preset = if q {
            proto::preset::QUALITY
        } else {
            proto::preset::RESPONSIVENESS
        };
        let flags = if q && ctl.step_down() == crate::rate::StepDown::Panel {
            proto::pref_flags::PANEL_FOLLOWS
        } else {
            0
        };
        proto::encode_preferences(preset, flags)
    };
    let mut sent_gen = a.ctl.prefer_gen.load(Ordering::SeqCst);
    send(&writer, msg::PREFERENCES, 0, &prefs_of(a.ctl))?;
    let mut link_name = if is_usb { "USB" } else { "Wi-Fi" };
    a.ctl.set_status(|s| {
        s.connected = true;
        s.link = format!("{link_name} ({:.0} Mbit/s)", link_bps / 1e6);
        s.device = dev.name.clone();
        s.detail = format!(
            "{width}x{height} @ {:.0} Hz on {}",
            refresh_mhz as f64 / 1000.0,
            d.vout.name
        );
    });

    // ---- video loop
    let mut frame_id: u32 = 0;
    let mut stats_t = Instant::now();
    let mut usb_check = Instant::now();
    let mut acc = Acc::default();
    let mut step_down = a.ctl.step_down();
    a.ctl.native_mhz.store(refresh_mhz, Ordering::SeqCst);
    let mut rc =
        crate::rate::RateCtl::new(&dev.refresh_mhz, refresh_mhz, step_down, Instant::now());
    let mut target_mhz = refresh_mhz;
    let mut cur_mhz = refresh_mhz;
    // The virtual monitor always runs at the tablet's native rate, so apps
    // on it see and draw every input sample at full rate; prefer quality only
    // lowers how often we capture and send (`cur_mhz`).
    let mut vout_mhz = refresh_mhz;
    // The tablet's refresh options and its panel's actual rate (from STATS).
    // The tablet never changes its panel for us: we follow it.
    let mut modes = dev.refresh_mhz.clone();
    let mut last_panel = 0u32;
    let mut last_target_panel = 0u32;
    let mut last_frame = Instant::now();
    // When the last capture became ready: even pacing at a whole fraction of
    // the monitor's rate is timed from it.
    let mut last_capture = Instant::now();
    let mut still = false;
    // Areas each not-yet-acknowledged frame touched: re-sent if its link dies.
    let mut unacked: VecDeque<(u32, Vec<Rect>)> = VecDeque::new();
    // Wi-Fi assist (§8): offered while the primary is USB and the tablet is
    // on Wi-Fi; set up on its own thread and handed over through `aux_rx`.
    let (aux_tx, aux_rx) = std::sync::mpsc::channel::<Result<Aux>>();
    let mut aux: Option<Aux> = None;
    let mut aux_pending = false;
    let mut aux_failures = 0u32;
    let mut aux_next_try =
        (is_usb && opts.wifi_assist && !dev.wifi_addrs.is_empty()).then(Instant::now);
    // Striped frames (§8.3): when to stripe, and the Wi-Fi areas of frames
    // not yet acknowledged (re-sent if they miss the deadline or Wi-Fi drops).
    let mut stripe_ctl = crate::stripe::Ctl::default();
    // Third: where later COPYs moved those areas (see `follow_copy`).
    let mut striped: VecDeque<Striped> = VecDeque::new();
    // Striped frames whose late parts the tablet may still show (§8.3).
    let mut late_wait: VecDeque<LateWait> = VecDeque::new();
    // Refinement stays off Wi-Fi until then: late parts were overdue.
    let mut usb_refine_until: Option<Instant> = None;
    let mut last_stripe: Option<Instant> = None;
    let mut stripe_level = crate::stripe::Level::Off;
    let stripe_split = crate::settings::stripe_split();
    let end = loop {
        if shared.closed.load(Ordering::SeqCst) {
            let end = link_end(&shared);
            let restarted = shared.peer_restarted.load(Ordering::SeqCst);
            if restarted {
                // Ends the tablet's new stream quietly; it reopens the link and
                // says HELLO again, which the reconnect below answers.
                let _ = send(
                    &writer,
                    msg::BYE,
                    0,
                    &proto::encode_bye(proto::bye::REPLACED, "the tablet app restarted"),
                );
            }
            // USB dropped while Wi-Fi is up: keep going over Wi-Fi as the
            // same session (no handshake, throughput probe or full frame).
            if !restarted
                && matches!(end, End::LinkLost { .. })
                && let Some(ax) = aux.take_if(|ax| ax.alive())
            {
                // Don't wait for the old reader: a USB read only notices the
                // shutdown at its next timeout. Anything it still delivers is
                // a duplicate the input sink drops.
                shutdown();
                drop(reader_thread.take());
                let p = ax.into_primary();
                p.shared.inherit(&shared, frame_id);
                let mut resend = p.unsent;
                resend.extend(unacked.drain(..).flat_map(|(_, r)| r));
                resend.extend(late_wait.drain(..).flat_map(|w| w.rects));
                striped.clear();
                stripe_ctl.reset_link();
                for r in &resend {
                    d.enc.mark_unconfirmed(r);
                }
                info!(
                    "{link_name} link lost; continuing over Wi-Fi ({:.0} Mbit/s), re-sending {} areas",
                    p.bps as f64 / 1e6,
                    resend.len()
                );
                p.shared.link_bps.store(p.bps, Ordering::SeqCst);
                writer = p.writer;
                shutdown = p.shutdown;
                shared = p.shared;
                reader_thread = Some(p.reader);
                kind = "tcp";
                link_name = "Wi-Fi";
                aux_next_try = None;
                if let Err(e) = send(&writer, msg::AUX_PROMOTE, 0, &[]) {
                    debug!("AUX_PROMOTE: {e:#}");
                    shared.closed.store(true, Ordering::SeqCst);
                }
                continue;
            }
            break end;
        }
        // ---- Wi-Fi assist: hand-over, loss, (re)offer
        if let Ok(r) = aux_rx.try_recv() {
            aux_pending = false;
            match r {
                Ok(ax) => {
                    info!(
                        "Wi-Fi assist connected ({:.0} Mbit/s): refinement and a copy of the input go over Wi-Fi",
                        ax.bps() as f64 / 1e6
                    );
                    aux_failures = 0;
                    stripe_ctl.reset_link();
                    aux = Some(ax);
                }
                Err(e) => {
                    if aux_failures == 0 {
                        info!("Wi-Fi assist unavailable: {e:#}");
                    } else {
                        debug!("Wi-Fi assist unavailable: {e:#}");
                    }
                    aux_failures += 1;
                    aux_next_try = Some(Instant::now() + AUX_RETRY * aux_failures.min(6));
                }
            }
        }
        if let Some(mut ax) = aux.take_if(|ax| !ax.alive()) {
            let mut lost = ax.lost_areas();
            // Striped parts of frames not yet acknowledged may not have arrived.
            lost.extend(
                striped
                    .drain(..)
                    .flat_map(|f| f.rects.into_iter().chain(f.moved)),
            );
            lost.extend(late_wait.drain(..).flat_map(|w| w.rects));
            stripe_ctl.reset_link();
            for r in &lost {
                d.enc.mark_unconfirmed(r);
            }
            info!(
                "Wi-Fi assist link lost; refining over {link_name} instead ({} areas to re-send)",
                lost.len()
            );
            drop(ax);
            aux_next_try = Some(Instant::now() + AUX_RETRY);
        }
        if aux.is_none()
            && !aux_pending
            && kind != "tcp"
            && aux_next_try.is_some_and(|t| Instant::now() >= t)
        {
            aux_next_try = None;
            match auxlink::Offer::new(&dev.wifi_addrs, random16()) {
                Ok(offer) => {
                    debug!("offering Wi-Fi assist on {}:{}", offer.addrs, offer.port);
                    if send(&writer, msg::AUX_OFFER, 0, &offer.payload()).is_ok() {
                        aux_pending = true;
                        start_aux(offer, sink.clone(), aux_tx.clone());
                    }
                }
                Err(e) => {
                    debug!("no Wi-Fi assist: {e:#}");
                    aux_failures += 1;
                    aux_next_try = Some(Instant::now() + AUX_RETRY * aux_failures.min(6));
                }
            }
        }
        // Frames the tablet acknowledged are safe.
        let acked = shared.last_ack.load(Ordering::SeqCst);
        while unacked
            .front()
            .is_some_and(|f| (acked.wrapping_sub(f.0) as i32) >= 0)
        {
            unacked.pop_front();
        }
        // Striped frames the tablet acknowledged: re-send what missed the
        // deadline, and judge Wi-Fi's timing (fallback level 1).
        let interval_us = 1e9 / cur_mhz.max(1) as f64;
        let now = Instant::now();
        for (fid, missing, gap, reports) in std::mem::take(&mut *shared.stripe_acks.lock().unwrap())
        {
            while striped
                .front()
                .is_some_and(|f| (fid.wrapping_sub(f.frame_id) as i32) > 0)
            {
                striped.pop_front();
            }
            // Not tracked: striped over a Wi-Fi link that has since gone (or
            // before a promotion). Its areas were re-sent when it went, and
            // its missing parts say nothing about how late Wi-Fi is: counting
            // them paused striping and doubled the next backoff.
            let Some(Striped {
                rects, moved, pyro, ..
            }) = striped.pop_front_if(|f| f.frame_id == fid)
            else {
                continue;
            };
            let mut rects = rects;
            if missing > 0 {
                // A later COPY may have moved this frame's area before its
                // missing part arrived, carrying the old pixels along: the
                // moved copies are wrong whether or not the late part is
                // shown at its own place.
                for r in &moved {
                    d.enc.mark_lost(r);
                }
                // The tablet never shows a late lossy part (§8.3), so
                // waiting for its report only delays the re-send: send it
                // again now, whole, with the next frame. (If this one
                // arrived and another part missed, that's a wasted re-send.)
                for r in &pyro {
                    d.enc.mark_lost(r);
                }
                rects.retain(|r| !pyro.contains(r));
            }
            if missing > 0 && reports && rects.is_empty() {
                // Only PyroWave parts: handled above.
            } else if missing > 0 && reports {
                // The tablet may still show the late parts (§8.3): wait
                // for its STRIPE_LATE reports before re-sending.
                late_wait.push_back(LateWait {
                    frame_id: fid,
                    rects,
                    missing,
                    applied: 0,
                    until: now + LATE_WAIT,
                });
            } else if missing > 0 {
                for r in &rects {
                    d.enc.mark_lost(r);
                }
            }
            if stripe_ctl.on_ack(gap, missing > 0, interval_us, now) {
                info!(
                    "Wi-Fi is late for striped frames ({}); back to USB frames with Wi-Fi refinement for {:.0} s",
                    if missing > 0 {
                        "missed the deadline".to_string()
                    } else {
                        format!("{:.1} ms behind USB", gap as f64 / 1000.0)
                    },
                    stripe_ctl.retry_in(now).unwrap_or_default().as_secs_f64()
                );
            }
        }
        while striped
            .front()
            .is_some_and(|f| (acked.wrapping_sub(f.frame_id) as i32) >= 0)
        {
            striped.pop_front();
        }
        // Reports on late striped parts: done once all were shown; re-send
        // on the first one dropped, or when they're overdue.
        for (fid, applied) in std::mem::take(&mut *shared.stripe_late.lock().unwrap()) {
            let Some(i) = late_wait.iter().position(|w| w.frame_id == fid) else {
                continue;
            };
            acc.late_shown += applied as u64;
            acc.late_dropped += !applied as u64;
            let w = &mut late_wait[i];
            w.applied += applied as u32;
            if !applied || w.applied >= w.missing {
                let w = late_wait.remove(i).unwrap();
                if !applied {
                    for r in &w.rects {
                        d.enc.mark_lost(r);
                    }
                }
            }
        }
        let mut overdue = false;
        while let Some(w) = late_wait.pop_front_if(|w| now >= w.until) {
            acc.late_overdue += 1;
            overdue = true;
            for r in &w.rects {
                d.enc.mark_lost(r);
            }
        }
        if overdue {
            // Wi-Fi is holding parts back (a freeze can fill the socket
            // buffers long before a write blocks, so it needn't look stalled
            // yet). A re-send over it would queue behind them: refine over
            // USB for a while, including what's queued for Wi-Fi.
            usb_refine_until = Some(now + LATE_USB_REFINE);
            if let Some(ax) = aux.as_mut() {
                for r in &ax.queue.take_refinement() {
                    d.enc.mark_unconfirmed(r);
                }
            }
        }
        // Wi-Fi health (fallback level 2): a stalled Wi-Fi link gets no
        // refinement; what's queued for it goes over USB instead.
        if let Some(ax) = aux.as_mut() {
            match stripe_ctl.wifi_health(ax.stalled(), now) {
                Some(true) => {
                    let back = ax.queue.take_refinement();
                    for r in &back {
                        d.enc.mark_unconfirmed(r);
                    }
                    info!(
                        "Wi-Fi assist is stalling; refining over {link_name} instead ({} areas moved)",
                        back.len()
                    );
                }
                Some(false) => info!("Wi-Fi assist recovered; refinement goes over Wi-Fi again"),
                None => {}
            }
        }
        let level = stripe_ctl.level(aux.is_some() && a.ctl.stripe.load(Ordering::SeqCst), now);
        if level != stripe_level {
            debug!("striping: {stripe_level:?} → {level:?}");
            stripe_level = level;
        }
        let striping = level == crate::stripe::Level::Striping;
        // Refinement over Wi-Fi first (USB keeps its budget for new
        // pixels), keeping about AUX_QUEUE of it queued. Not while Wi-Fi
        // stalls, nor right after striped frames (it would queue ahead of
        // the next frame's Wi-Fi part).
        let wifi_refine = level != crate::stripe::Level::WifiStalled
            && !(striping && last_stripe.is_some_and(|t| t.elapsed() < STRIPE_QUIET))
            && usb_refine_until.is_none_or(|t| now >= t);
        if let Some(ax) = aux.as_mut()
            && wifi_refine
            && d.enc.lossy_tiles() > 0
        {
            let target = (ax.bps() as f64 / 8.0 * AUX_QUEUE.as_secs_f64()) as usize;
            let queued = ax.queue.queued_bytes();
            if queued < target / 2 {
                let budget = target - queued;
                let ups = if still {
                    d.enc.idle_refinement(budget)
                } else {
                    d.enc.refinement(budget)
                };
                ax.push_refines(frame_id, cfg.config_id, ups);
            }
        }
        if a.ctl.end.swap(false, Ordering::SeqCst) {
            info!("ending the session (requested on the desktop)");
            let _ = send(
                &writer,
                msg::BYE,
                0,
                &proto::encode_bye(proto::bye::USER, "session ended on the desktop"),
            );
            break End::UserEnded;
        }
        if a.ctl.suspend.load(Ordering::SeqCst) {
            info!("desktop is suspending");
            let _ = send(
                &writer,
                msg::BYE,
                0,
                &proto::encode_bye(proto::bye::HOST_SUSPEND, "desktop is going to sleep"),
            );
            a.ctl.suspend_handled.store(true, Ordering::SeqCst);
            break End::Suspended;
        }
        if let Some(better) = a.better_link
            && usb_check.elapsed() >= Duration::from_secs(2)
        {
            usb_check = Instant::now();
            if better(kind) {
                info!("a faster link to the tablet is available; switching to it");
                // Keep this stream open, heartbeat and input included, until
                // the new stream's handshake succeeds. (Stopping the pings
                // here would let the tablet time this stream out first.)
                let old = OldLink {
                    kind,
                    writer: writer.clone(),
                    shutdown: shutdown.clone(),
                    shared: shared.clone(),
                    reader: reader_thread.take(),
                };
                a.ctl.set_status(|s| s.connected = false);
                return Ok((End::Upgrade, Some(old)));
            }
        }
        if stats_t.elapsed() >= Duration::from_secs(1) {
            let aux_stats = aux.as_mut().map(|ax| ax.tick_stats());
            let stripe_on = a.ctl.stripe.load(Ordering::SeqCst);
            let ctx = ReportCtx {
                aux: aux_stats,
                stripe: (stripe_on || stripe_level == crate::stripe::Level::WifiStalled)
                    .then(|| (stripe_level, stripe_ctl.retry_in(Instant::now()))),
                link: link_name,
                refresh_mhz: cur_mhz,
                lossy: d.enc.lossy_tiles(),
                log: opts.stats_log,
            };
            report(&shared, &writer, a.ctl, &mut acc, stats_t.elapsed(), &ctx);
            stats_t = Instant::now();
        }
        // ---- refresh: tablet mode changes, preset changes, prefer-quality steps
        if let Some(m) = shared.display_modes.lock().unwrap().take() {
            modes = m;
            let t = target_refresh(&modes, max_mhz);
            info!(
                "tablet refresh setting changed: now {:.2} Hz (modes {modes:?})",
                t as f64 / 1000.0
            );
            rc = crate::rate::RateCtl::new(&modes, t, step_down, Instant::now());
            target_mhz = t;
        }
        let panel = shared.device_refresh_mhz.load(Ordering::SeqCst);
        // Step-down mode "panel": the tablet switched its panel to the rate we
        // stream at. That's our own step, not a new refresh setting.
        let panel_switched = step_down == crate::rate::StepDown::Panel
            && panel != 0
            && cur_mhz + 500 < target_mhz
            && panel.abs_diff(cur_mhz) < 500;
        if panel != 0 && panel != last_panel {
            last_panel = panel;
            if panel_switched {
                info!(
                    "tablet panel switched to {:.2} Hz (step down)",
                    panel as f64 / 1000.0
                );
            }
        }
        if panel != 0 && panel != last_target_panel && !panel_switched {
            last_target_panel = panel;
            let t = if panel <= max_mhz.saturating_add(500) {
                panel
            } else {
                target_refresh(&modes, max_mhz)
            };
            if t.abs_diff(target_mhz) >= 500 {
                info!(
                    "tablet panel now runs at {:.2} Hz; following it",
                    panel as f64 / 1000.0
                );
                rc = crate::rate::RateCtl::new(&modes, t, step_down, Instant::now());
                target_mhz = t;
            }
        }
        a.ctl.native_mhz.store(target_mhz, Ordering::SeqCst);
        let sd = a.ctl.step_down();
        if sd != step_down {
            info!("prefer quality now steps down by {}", sd.as_str());
            step_down = sd;
            rc = crate::rate::RateCtl::new(&modes, target_mhz, step_down, Instant::now());
        }
        let peer = shared.peer_preset.swap(u32::MAX, Ordering::SeqCst);
        if peer != u32::MAX {
            let q = peer == proto::preset::QUALITY as u32;
            info!(
                "tablet set the preset to prefer {}",
                if q { "quality" } else { "responsiveness" }
            );
            a.ctl.prefer_quality.store(q, Ordering::SeqCst);
            crate::settings::set_prefer_quality(q);
        }
        let g = a.ctl.prefer_gen.load(Ordering::SeqCst);
        if g != sent_gen {
            sent_gen = g;
            let _ = send(&writer, msg::PREFERENCES, 0, &prefs_of(a.ctl));
        }
        let prefer_quality = a.ctl.prefer_quality.load(Ordering::SeqCst);
        let mut want = rc.tick(Instant::now(), prefer_quality);
        let mut why = if prefer_quality {
            "prefer quality: frames fit again"
        } else {
            "prefer responsiveness"
        };
        if want.is_none() && rc.current() != cur_mhz {
            want = Some(rc.current());
            why = "tablet's refresh setting";
        }
        if let Some(new) = want {
            switch_refresh(&writer, &mut cur_mhz, new, why);
        }
        // The virtual monitor runs at the tablet's native rate, except while
        // step-down mode "panel" has actually switched the panel lower: then
        // it follows, so desktop apps draw at the rate that's shown.
        let want_vout = if panel_switched && crate::settings::panel_switch_monitor() {
            cur_mhz
        } else {
            target_mhz
        };
        if want_vout.abs_diff(vout_mhz) >= 500 {
            info!(
                "virtual monitor {:.0} → {:.0} Hz ({})",
                vout_mhz as f64 / 1000.0,
                want_vout as f64 / 1000.0,
                if want_vout == target_mhz {
                    "tablet's native rate"
                } else {
                    "following the tablet's panel"
                }
            );
            if let Err(e) = d.vout.set_refresh(want_vout) {
                warn!("could not change the virtual monitor's refresh: {e:#}");
            }
            vout_mhz = want_vout;
        }
        let bps = shared.link_bps.load(Ordering::SeqCst);
        budget = budget_at(bps, cur_mhz);
        let chroma_now = Instant::now();
        if let Some((us, kpx)) = shared.pw_cost.lock().unwrap().take() {
            chroma_ctl.device_stats(us, kpx, chroma_now);
        }
        // Striping: what Wi-Fi can add within a frame interval.
        let wifi_model = aux
            .as_ref()
            .filter(|_| striping)
            .map(|ax| ax.model(stripe_ctl.margin_us()));
        // An update goes whole over one link: cap PyroWave regions at what one
        // link carries per frame, and split bigger ones into a band per link.
        d.enc.pieces = None;
        let usb_budget = budget;
        if let Some(m) = wifi_model {
            let usb = budget;
            let wifi = crate::stripe::wifi_budget(interval_us, m);
            budget += wifi;
            d.enc.pieces = Some(crate::encoder::Pieces {
                max_bytes: usb.max(wifi),
                split: stripe_split.then(|| usb as f64 / (usb + wifi).max(1) as f64),
            });
        }
        // With striping, `budget` now includes what Wi-Fi adds.
        d.enc.set_pyro_chroma(chroma_ctl.update(
            width as u64 * height as u64,
            1_000_000_000 / cur_mhz.max(1) as u64,
            budget,
            chroma_now,
        ));
        a.ctl.set_status(|s| {
            s.link = format!("{link_name} ({:.0} Mbit/s)", bps as f64 / 1e6);
            s.detail = format!(
                "{width}x{height} @ {:.0} Hz on {}",
                cur_mhz as f64 / 1000.0,
                d.vout.name
            );
        });

        // Flow control: wait until fewer than max_in_flight frames are unacked.
        // Not capturing meanwhile lets the compositor accumulate damage.
        {
            let g = shared.ack_lock.lock().unwrap();
            let busy = frame_id.wrapping_sub(shared.last_ack.load(Ordering::SeqCst))
                >= opts.max_in_flight
                || shared.paused.load(Ordering::SeqCst);
            if busy {
                let _ = shared
                    .ack_cv
                    .wait_timeout(g, Duration::from_millis(100))
                    .unwrap();
                continue;
            }
        }
        if shared.want_full.swap(false, Ordering::SeqCst) {
            d.enc.force_full = true;
        }
        // Sending below the monitor's rate (prefer quality at 60 from a 90 Hz
        // monitor): pace captures. Skipped compositor frames aren't lost: the
        // next capture's damage covers everything since the last one.
        let interval = Duration::from_micros(1_000_000_000 / cur_mhz.max(1) as u64);
        let every = vsync_multiple(vout_mhz, cur_mhz);
        // At a whole fraction of the monitor's rate (45 of 90 Hz), request
        // each capture half a vsync before the one it should land on, timed
        // from when the last one was ready (itself right after a vsync), so
        // frames are fresh and land on every Nth vsync. (An early request
        // would complete on the very next vsync and then sit there going
        // stale until the pacing let us take it.)
        d.cap.early_request = every.is_none();
        if let Some(n) = every {
            let vsync = Duration::from_micros(1_000_000_000 / vout_mhz.max(1) as u64);
            let at = last_capture + vsync.mul_f64(n as f64 - 0.5);
            let now = Instant::now();
            if at > now {
                std::thread::sleep(at - now);
            }
        } else if cur_mhz + 500 < vout_mhz && last_frame.elapsed() < interval.mul_f64(0.9) {
            std::thread::sleep(interval.mul_f64(0.9) - last_frame.elapsed());
        }
        // The compositor sends nothing once the screen stops changing, so lossy
        // tiles would never be refined: after STILL_MS without damage the screen
        // counts as settled and they're refined each frame interval until done.
        // (STILL_MS is longer than a frame gap of 30 fps video.)
        const STILL_MS: u64 = 50;
        let lossy = d.enc.lossy_tiles() > 0;
        // Areas a striped part lost: the tablet shows the old picture there,
        // so they go again at once (unless a capture comes first).
        let lost = d.enc.has_lost();
        let wait = match (lossy, still) {
            _ if lost => Duration::from_millis(1),
            (false, _) => Duration::from_millis(100),
            (true, false) => Duration::from_millis(STILL_MS),
            (true, true) => interval,
        };
        let mut resend = false;
        let (updates, full, st, capture_us) = if d.cap.next_frame_timeout(wait)? {
            still = false;
            last_capture = Instant::now();
            let frame = d.cap.take_frame();
            acc.captured += 1;
            let capture_us = frame.time_us;
            let (updates, full, st) = d.enc.encode(&frame, budget);
            (updates, full, st, capture_us)
        } else if lost {
            // Over USB alone, at its budget: Wi-Fi just lost these.
            resend = true;
            d.enc.pieces = None;
            let t0 = proto::now_us();
            let (updates, st) = d.enc.resend_lost(usb_budget);
            debug!(
                "re-sending {} tiles a striped part lost ({} B lossless, {} B PyroWave)",
                st.changed_tiles, st.lossless_bytes, st.pyro_bytes
            );
            (updates, false, st, t0)
        } else if lossy {
            still = true;
            let t0 = proto::now_us();
            let updates = d.enc.idle_refinement(budget);
            let st = crate::encoder::EncodeStats {
                refine_bytes: updates.iter().map(|u| u.wire_len()).sum(),
                encode_us: proto::now_us() - t0,
                ..Default::default()
            };
            (updates, false, st, t0)
        } else {
            continue;
        };
        if updates.is_empty() {
            acc.skipped += 1;
            continue;
        }
        if let Some(&Update::Copy { src, dx, dy }) =
            updates.iter().find(|u| matches!(u, Update::Copy { .. }))
        {
            follow_copy(&mut striped, &late_wait, &mut d.enc, src, dx, dy);
        }
        frame_id = frame_id.wrapping_add(1);
        last_frame = Instant::now();
        unacked.push_back((frame_id, updates.iter().map(update_rect).collect()));
        if unacked.len() > 64 {
            unacked.pop_front();
        }
        let send_us = proto::now_us();
        // Striping: split the updates by when each link would deliver them,
        // and queue Wi-Fi's part before writing USB's (Wi-Fi is slower to start).
        let mut split = FrameSplit::default();
        let on_wifi = match (wifi_model.filter(|_| !resend), aux.as_ref()) {
            (Some(wm), Some(ax)) => {
                let sizes: Vec<Option<usize>> = updates
                    .iter()
                    .map(|u| (!matches!(u, Update::Copy { .. })).then(|| u.wire_len()))
                    .collect();
                let rtt = shared.clock.lock().unwrap().best().map_or(500, |c| c.0);
                let usb = crate::stripe::LinkModel {
                    bps: bps as f64,
                    latency_us: rtt as f64 / 2.0,
                    backlog: 0,
                    max_bytes: usize::MAX,
                };
                let on_wifi = crate::stripe::assign(&sizes, usb, wm);
                let mut rects = vec![];
                let mut pyro = vec![];
                let mut wifi_bytes = 0u64;
                for (u, _) in updates.iter().zip(&on_wifi).filter(|(_, w)| **w) {
                    let mut m = vec![];
                    wifi_bytes += write_update(&mut m, u).unwrap_or(0);
                    let rect = update_rect(u);
                    // Lossy parts: the tablet never shows them late (§8.3).
                    if matches!(u, Update::Pyro { .. } | Update::Half { .. }) {
                        pyro.push(rect);
                    }
                    ax.queue.push_urgent(auxlink::Item {
                        bytes: auxlink::stripe_msg(frame_id, cfg.config_id, &m),
                        rect,
                    });
                    rects.push(rect);
                }
                if !rects.is_empty() {
                    split = FrameSplit {
                        aux_updates: rects.len() as u32,
                        aux_wait_us: (interval_us / 2.0) as u32,
                        rects: rects.clone(),
                    };
                    striped.push_back(Striped {
                        frame_id,
                        rects,
                        moved: vec![],
                        pyro,
                    });
                    if striped.len() > 64 {
                        striped.pop_front();
                    }
                    last_stripe = Some(Instant::now());
                    acc.striped += 1;
                    acc.striped_bytes += wifi_bytes;
                }
                on_wifi
            }
            _ => vec![false; updates.len()],
        };
        let usb_part: Vec<&Update> = updates
            .iter()
            .zip(&on_wifi)
            .filter(|(_, w)| !**w)
            .map(|(u, _)| u)
            .collect();
        let bytes = match write_frame(
            &writer,
            frame_id,
            cfg.config_id,
            capture_us,
            full,
            &usb_part,
            split,
        ) {
            Ok(b) => b,
            Err(e) => {
                debug!("write failed: {e:#}");
                shared.closed.store(true, Ordering::SeqCst);
                continue;
            }
        };
        {
            let mut q = shared.sent.lock().unwrap();
            q.push_back((frame_id, send_us, bytes, capture_us));
            if q.len() > 64 {
                q.pop_front();
            }
        }
        let over = !full && (st.pyro_bytes > 0 || st.half_bytes > 0 || bytes as usize > budget);
        let bps = shared.link_bps.load(Ordering::SeqCst);
        if let Some(new) = rc.frame(Instant::now(), prefer_quality, over, bytes as usize, |m| {
            budget_at(bps, m)
        }) {
            switch_refresh(
                &writer,
                &mut cur_mhz,
                new,
                "prefer quality: lossless doesn't fit",
            );
        }
        acc.frames += 1;
        acc.bytes += bytes;
        acc.encode_us += st.encode_us;
        acc.pan_us += st.pan_us;
        acc.lossless_us += st.lossless_us;
        acc.pyro_us += st.pyro_us;
        acc.pyro += (st.pyro_bytes > 0) as u64;
        acc.half += (st.half_bytes > 0) as u64;
        acc.text_first += (st.text_bytes > 0) as u64;
        acc.copies += (st.copied_px > 0) as u64;
        acc.send_us += proto::now_us() - capture_us - st.encode_us;
        acc.queued_us += proto::now_us() - capture_us;
        debug!(
            "frame {frame_id}: {} updates, {} B, tiles {} text {} half {} pyro {} refine {} enc {}us (pan {} lz4 {} pyro {})",
            updates.len(),
            bytes,
            st.changed_tiles,
            st.text_bytes,
            st.half_bytes,
            st.pyro_bytes,
            st.refine_bytes,
            st.encode_us,
            st.pan_us,
            st.lossless_us,
            st.pyro_us
        );
    };
    a.ctl.set_status(|s| s.connected = false);
    drop(aux);
    shared.closed.store(true, Ordering::SeqCst);
    shutdown();
    if let Some(t) = reader_thread
        && let Ok(Err(e)) = t.join()
    {
        debug!("reader: {e:#}");
    }
    // Release any held pen buttons, touches or pan drag.
    if let Some(i) = d.inj.lock().unwrap().as_mut() {
        i.release_all();
    }
    Ok((end, None))
}

/// The rate to stream at: the tablet's native target (`modes[0]`, its
/// current display setting), or the highest mode under `--refresh`.
/// What dense packing to use: what the device decodes, unless turned off.
fn dense_packer(on: bool, device_codecs: u32) -> crate::pack::Packer {
    crate::pack::Packer {
        zstd: on && device_codecs & codec::TILE_ZSTD != 0,
        gdiff: on && device_codecs & codec::TILE_GDIFF != 0,
    }
}

fn target_refresh(modes: &[u32], max_mhz: u32) -> u32 {
    let cap = max_mhz.saturating_add(500);
    match modes.first() {
        Some(&r) if r <= cap => r,
        _ => modes
            .iter()
            .copied()
            .filter(|r| *r <= cap)
            .max()
            .or(modes.iter().copied().min())
            .unwrap_or(60_000),
    }
}

/// Change the rate we send frames at. SET_REFRESH only tells the tablet
/// (which keeps its panel mode), and the virtual monitor stays at the
/// tablet's native rate (input and apps run at full rate); only captures
/// are paced.
/// `Some(n)` when `cur` is the monitor's rate divided by a whole `n >= 2`
/// (45 of 90 Hz), so sends can land on every nth vsync.
fn vsync_multiple(vout_mhz: u32, cur_mhz: u32) -> Option<u32> {
    if cur_mhz == 0 || cur_mhz + 500 >= vout_mhz {
        return None;
    }
    let n = (vout_mhz as f64 / cur_mhz as f64).round() as u32;
    (n >= 2 && (vout_mhz / n).abs_diff(cur_mhz) < 500).then_some(n)
}

fn switch_refresh(writer: &Writer, cur: &mut u32, new: u32, why: &str) {
    if new == *cur {
        return;
    }
    info!(
        "refresh {:.0} → {:.0} Hz ({why})",
        *cur as f64 / 1000.0,
        new as f64 / 1000.0
    );
    let _ = send(writer, msg::SET_REFRESH, 0, &proto::encode_set_refresh(new));
    *cur = new;
}

/// Link throughput from frame timing: a large frame's size over the time it
/// took to arrive (from when it could start moving: after it was written and
/// after the previous frame had arrived, less one-way latency). Rises fast,
/// falls slowly, so a faster link (e.g. USB 3) is picked up mid-session.
///
/// Each sample is total bytes over total time of the last few frames, not
/// one frame's rate: after a Wi-Fi stall (power save, retries) the frames
/// queued behind it arrive in one burst, and the burst frame alone would
/// read as several times the link's rate (the stalled frame, as far less).
fn update_throughput(shared: &Shared, a: &FrameAck) {
    const MIN_BYTES: u64 = 128 * 1024;
    let Some((rtt, offset)) = shared.clock.lock().unwrap().best() else {
        return;
    };
    let recv_host = (a.received_us as i64 - offset).max(0) as u64;
    let prev = shared.prev_recv_host_us.swap(recv_host, Ordering::SeqCst);
    let mut q = shared.sent.lock().unwrap();
    while q
        .front()
        .is_some_and(|f| f.0 != a.frame_id && a.frame_id.wrapping_sub(f.0) < u32::MAX / 2)
    {
        q.pop_front();
    }
    let Some((_, send_us, bytes, capture_us)) = q.pop_front() else {
        return;
    };
    drop(q);
    if a.presented_us != 0 {
        let present_host = (a.presented_us as i64 - offset).max(0) as u64;
        shared
            .present_lat
            .lock()
            .unwrap()
            .add(present_host.saturating_sub(capture_us));
    }
    if bytes < MIN_BYTES || shared.link_fixed.load(Ordering::SeqCst) {
        return;
    }
    let start = send_us.max(prev) + rtt / 2;
    let dt = recv_host.saturating_sub(start);
    if dt < 500 {
        return;
    }
    let (wb, wt) = {
        let mut w = shared.tput_window.lock().unwrap();
        w.push_back((bytes, dt));
        if w.len() > TPUT_WINDOW {
            w.pop_front();
        }
        w.iter().fold((0, 0), |(b, t), (x, y)| (b + x, t + y))
    };
    let sample = wb as f64 * 8.0 / (wt as f64 / 1e6);
    let old = shared.link_bps.load(Ordering::SeqCst) as f64;
    let alpha = if sample > old { 0.5 } else { 0.15 };
    let new = (old + alpha * (sample - old)).clamp(1e6, 1e11);
    log::trace!(
        "throughput: frame {} {} B in {} us (send {} prev {} rtt {}) → sample {:.0} Mbit/s, estimate {:.0}",
        a.frame_id,
        bytes,
        dt,
        send_us,
        prev,
        rtt,
        sample / 1e6,
        new / 1e6
    );
    shared.link_bps.store(new as u64, Ordering::SeqCst);
}

fn link_end(shared: &Shared) -> End {
    match *shared.peer_bye.lock().unwrap() {
        Some(r) if r == proto::bye::USER => {
            info!("the tablet ended the session");
            End::UserEnded
        }
        Some(r) if r == proto::bye::VERSION || r == proto::bye::ERROR => End::Rejected,
        _ => End::LinkLost {
            device_asleep: shared.paused.load(Ordering::SeqCst),
        },
    }
}

/// Run a blocking read with a deadline, shutting the link down if it expires.
fn with_deadline<T>(
    shutdown: &Arc<dyn Fn() + Send + Sync>,
    d: Duration,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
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

fn new_desk(
    opts: &Options,
    dev: &HelloDevice,
    key: (u32, u32, u32),
    device_pyro: bool,
    chroma444: bool,
) -> Result<Desk> {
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
        width_mm: dev.physical_width_um as f32 / 1000.0
            * (width as f32 / dev.panel_width.max(1) as f32),
        height_mm: dev.physical_height_um as f32 / 1000.0
            * (height as f32 / dev.panel_height.max(1) as f32),
    };
    let injector = if opts.no_input {
        None
    } else {
        match Injector::new(geo) {
            Ok(mut i) => {
                i.pan_mode = opts.pan_mode;
                i.eraser_button = crate::settings::eraser_button();
                i.barrel_right_click = compositor::detect()
                    .ok()
                    .and_then(compositor::barrel_right_click_check);
                Some(i)
            }
            Err(e) => {
                warn!("input injection disabled: {e:#}");
                None
            }
        }
    };
    let kind = compositor::detect()?;
    let spec = OutputSpec {
        width,
        height,
        refresh_mhz,
        scale: opts.scale,
        position: opts.position,
    };
    let vout = VirtualOutput::create(kind, &spec, opts.output.as_deref())?;
    if injector.is_some() {
        for (p, n) in [
            (input::PRODUCT_PEN, input::PEN_NAME),
            (input::PRODUCT_TOUCH, input::TOUCH_NAME),
            (input::PRODUCT_POINTER, input::POINTER_NAME),
        ] {
            if let Err(e) = vout.map_input(&input::sway_identifier(p, n), n) {
                warn!("could not map {n} to {}: {e:#}", vout.name);
            }
        }
    }
    let cap = Capturer::new(&vout.name, opts.paint_cursor, opts.force_wlr)?;
    let enc = Encoder::new(width, height, 64, pyro, chroma444);
    Ok(Desk {
        key,
        cap,
        enc,
        inj: Arc::new(Mutex::new(injector)),
        vout,
    })
}

#[derive(Default)]
struct Acc {
    /// Frames captured (with or without changes).
    captured: u64,
    /// Captured but nothing to send.
    skipped: u64,
    frames: u64,
    bytes: u64,
    encode_us: u64,
    pan_us: u64,
    lossless_us: u64,
    pyro_us: u64,
    send_us: u64,
    /// Capture to last byte queued.
    queued_us: u64,
    pyro: u64,
    /// Frames with half-res blocks (§5.10).
    half: u64,
    /// Over-budget frames whose text and UI tiles went lossless first.
    text_first: u64,
    /// Frames that moved content with COPY (pan/scroll).
    copies: u64,
    /// Frames split across USB and Wi-Fi, and their Wi-Fi data bytes.
    striped: u64,
    striped_bytes: u64,
    /// Late striped parts (§8.3) the tablet showed or dropped, and frames
    /// whose reports didn't come in time.
    late_shown: u64,
    late_dropped: u64,
    late_overdue: u64,
}

struct ReportCtx {
    /// Wi-Fi assist: (estimated bit/s, bytes sent since the last report).
    aux: Option<(u64, u64)>,
    /// Striping option on, current level, seconds until a retry.
    stripe: Option<(crate::stripe::Level, Option<Duration>)>,
    link: &'static str,
    refresh_mhz: u32,
    lossy: usize,
    log: bool,
}

fn input_latency(shared: &Shared, t_dev: u64) {
    if t_dev == 0 {
        return;
    }
    if let Some((_, off)) = shared.clock.lock().unwrap().best() {
        let t_host = (t_dev as i64 - off).max(0) as u64;
        shared
            .input_lat
            .lock()
            .unwrap()
            .add(proto::now_us().saturating_sub(t_host));
    }
}

/// Once a second: send HOST_STATS to the tablet (for its overlay), refresh
/// the tray's stats lines, and log them (info with `--stats`, else debug).
fn report(shared: &Shared, w: &Writer, ctl: &Control, acc: &mut Acc, dt: Duration, cx: &ReportCtx) {
    let secs = dt.as_secs_f64();
    let clock = shared.clock.lock().unwrap().best();
    shared.acks.lock().unwrap().clear();
    let present = std::mem::take(&mut *shared.present_lat.lock().unwrap());
    let input = std::mem::take(&mut *shared.input_lat.lock().unwrap());
    let dev = shared.dev_stats.lock().unwrap().clone();
    let n = acc.frames.max(1);
    let link_bps = shared.link_bps.load(Ordering::SeqCst) as f64;
    let tx_bps = acc.bytes as f64 * 8.0 / secs;
    let hs = proto::HostStats {
        primary_budget_kbps: (link_bps * 0.85 / 1000.0) as u32,
        aux_budget_kbps: cx
            .aux
            .map(|a| (a.0 as f64 * 0.85 / 1000.0) as u32)
            .unwrap_or(0),
        rtt_us: clock.map(|c| c.0 as u32).unwrap_or(0),
        frames_captured: acc.captured as u32,
        clock_offset_us: clock.map(|c| c.1).unwrap_or(0),
        frames_sent: acc.frames as u32,
        frames_skipped: acc.skipped as u32,
        encode_mean_us: (acc.queued_us / n) as u32,
        input_mean_us: input.mean_us() as u32,
        primary_tx_kbps: (tx_bps / 1000.0) as u32,
        aux_tx_kbps: cx
            .aux
            .map(|a| (a.1 as f64 * 8.0 / secs / 1000.0) as u32)
            .unwrap_or(0),
        compressed_frames: acc.pyro as u32,
        refresh_mhz: cx.refresh_mhz,
        encode_cpu_us: (acc.encode_us / n) as u32,
        pan_us: (acc.pan_us / n) as u32,
        lossless_us: (acc.lossless_us / n) as u32,
        pyrowave_us: (acc.pyro_us / n) as u32,
    };
    let _ = send(w, msg::HOST_STATS, 0, &hs.encode());

    let ms = |us: u64| us as f64 / 1000.0;
    // Short lines: tray menus don't wrap or show tooltips, so each line has
    // to fit on its own (the log joins them with " | ").
    let mut lines = vec![
        format!(
            "{:.0} fps sent{} at {:.0} Hz",
            acc.frames as f64 / secs,
            dev.as_ref()
                .filter(|d| d.frames_presented > 0)
                .map(|d| format!(", {} shown", d.frames_presented))
                .unwrap_or_default(),
            cx.refresh_mhz as f64 / 1000.0
        ),
        if present.n > 0 {
            format!(
                "Capture to screen {:.1} ms (max {:.0})",
                ms(present.mean_us()),
                ms(present.max_us)
            )
        } else {
            "Capture to screen n/a".into()
        },
        format!("Encode + send {:.1} ms", ms(acc.queued_us / n)),
    ];
    if let Some(d) = dev.as_ref() {
        lines.push(format!(
            "Tablet decode {:.1} ms",
            ms(d.mean_decode_us as u64)
        ));
    }
    lines.extend([
        format!(
            "PyroWave {} of {} frames ({:.0}%)",
            acc.pyro,
            acc.frames,
            acc.pyro as f64 * 100.0 / n as f64
        ),
        format!(
            "Half-res {} of {} frames ({:.0}%)",
            acc.half,
            acc.frames,
            acc.half as f64 * 100.0 / n as f64
        ),
        format!(
            "Text kept lossless in {} over-budget frames",
            acc.text_first
        ),
        format!("Lossless pans {}", acc.copies),
        format!("Tiles to refine {}", cx.lossy),
        format!(
            "Sending {:.1} Mbit/s ({:.0}%)",
            tx_bps / 1e6,
            tx_bps * 100.0 / link_bps.max(1.0)
        ),
        format!("{} {:.0} Mbit/s", cx.link, link_bps / 1e6),
    ]);
    if let Some((bps, tx)) = cx.aux {
        lines.push(format!(
            "Wi-Fi assist {:.1} of {:.0} Mbit/s",
            tx as f64 * 8.0 / secs / 1e6,
            bps as f64 / 1e6
        ));
    }
    if let Some((level, retry)) = cx.stripe {
        use crate::stripe::Level;
        lines.push(match level {
            Level::Off => "Striping: waiting for Wi-Fi assist".into(),
            Level::Striping => format!(
                "Striping {} of {} frames, {:.1} Mbit/s on Wi-Fi",
                acc.striped,
                acc.frames,
                acc.striped_bytes as f64 * 8.0 / secs / 1e6
            ),
            Level::Paused => format!(
                "Striping paused (Wi-Fi late), retry in {:.0} s",
                retry.unwrap_or_default().as_secs_f64().ceil()
            ),
            Level::WifiStalled => "Wi-Fi stalling: refining over USB".into(),
        });
        if acc.late_shown + acc.late_dropped + acc.late_overdue > 0 {
            lines.push(format!(
                "Late Wi-Fi parts shown {}, dropped {}, overdue frames {}",
                acc.late_shown, acc.late_dropped, acc.late_overdue
            ));
        }
    }
    if let Some(c) = clock {
        lines.push(format!("Round trip {:.1} ms", ms(c.0)));
    }
    if input.n > 0 {
        lines.push(format!(
            "Pen to desktop {:.1} ms (max {:.0})",
            ms(input.mean_us()),
            ms(input.max_us)
        ));
    }
    let line = lines.join(" | ");
    if cx.log {
        info!("{line}");
    } else {
        debug!("{line}");
    }
    *ctl.stats.lock().unwrap() = lines;
    *acc = Acc::default();
}

/// Writes one update message (TILE, HALF_TILE, COPY or PYROWAVE) to `w`;
/// returns its data bytes (for stats).
fn write_update<W: Write + ?Sized>(w: &mut W, u: &Update) -> Result<u64> {
    let mut bytes = 0u64;
    match u {
        Update::Tile { hdr, data } => {
            let mut h = Buf::with_capacity(TileHeader::LEN);
            hdr.write(&mut h);
            w.write_all(&proto::header(msg::TILE, 0, TileHeader::LEN + data.len()))?;
            w.write_all(&h.0)?;
            w.write_all(data)?;
            bytes += data.len() as u64;
        }
        Update::Half { hdr, data } => {
            let mut h = Buf::with_capacity(crate::half::HalfHeader::LEN);
            hdr.write(&mut h);
            w.write_all(&proto::header(
                msg::HALF_TILE,
                0,
                crate::half::HalfHeader::LEN + data.len(),
            ))?;
            w.write_all(&h.0)?;
            w.write_all(data)?;
            bytes += data.len() as u64;
        }
        Update::Copy { src, dx, dy } => {
            let mut b = Buf::with_capacity(12);
            b.u16(src.x as u16)
                .u16(src.y as u16)
                .u16(src.w as u16)
                .u16(src.h as u16)
                .u16(*dx as i16 as u16)
                .u16(*dy as i16 as u16);
            proto::write_msg(w, msg::COPY, 0, &b.0)?;
        }
        Update::Pyro {
            rect,
            chroma,
            packets,
            mask,
        } => {
            let len = 16 + packets.iter().map(|p| 4 + p.len()).sum::<usize>() + mask.len();
            let mut h = Buf::with_capacity(16);
            h.u16(rect.x as u16)
                .u16(rect.y as u16)
                .u16(rect.w as u16)
                .u16(rect.h as u16)
                .u8(*chroma)
                .bytes(&[0; 3])
                .u32(packets.len() as u32);
            w.write_all(&proto::header(msg::PYROWAVE, 0, len))?;
            w.write_all(&h.0)?;
            for p in packets {
                w.write_all(&(p.len() as u32).to_le_bytes())?;
                w.write_all(p)?;
                bytes += p.len() as u64;
            }
            w.write_all(mask)?;
        }
    }
    Ok(bytes)
}

/// How a frame is split across links (§8.3).
#[derive(Clone, Default)]
struct FrameSplit {
    /// Updates sent over Wi-Fi as `STRIPE`s.
    aux_updates: u32,
    /// How long the device waits for them after this part's `FRAME_END`.
    aux_wait_us: u32,
    /// The areas those `STRIPE`s write, listed in `FRAME_BEGIN` so the
    /// device knows this frame changed them even if a part arrives late.
    rects: Vec<Rect>,
}

/// Writes the primary part of a frame: `updates` are the ones sent on this
/// link (COPY first, as the encoder orders them). Returns their data bytes.
fn write_frame(
    w: &Writer,
    frame_id: u32,
    config_id: u32,
    capture_us: u64,
    full: bool,
    updates: &[&Update],
    split: FrameSplit,
) -> Result<u64> {
    let mut w = w.lock().unwrap();
    let n = updates
        .iter()
        .filter(|u| !matches!(u, Update::Copy { .. }))
        .count();
    let mut b = Buf::with_capacity(28 + 8 * split.rects.len());
    b.u32(frame_id)
        .u32(config_id)
        .u64(capture_us)
        .u32(n as u32)
        .u32(split.aux_updates)
        .u32(split.aux_wait_us);
    for r in &split.rects {
        b.u16(r.x as u16)
            .u16(r.y as u16)
            .u16(r.w as u16)
            .u16(r.h as u16);
    }
    proto::write_msg(
        &mut *w,
        msg::FRAME_BEGIN,
        if full { proto::FRAME_FULL } else { 0 },
        &b.0,
    )?;
    let mut bytes = 0u64;
    for u in updates {
        bytes += write_update(&mut *w, u)?;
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
        c = shared
            .pong_cv
            .wait_timeout(c, Duration::from_millis(200))
            .unwrap()
            .0;
    }
    let done = proto::now_us();
    let dt = (done - t0) as f64 / 1e6;
    // The link is idle now. Any PING that went out during the probe queued
    // behind FILL; were it the only sample, the first throughput samples
    // would subtract half the probe's duration as "latency" and overshoot
    // (2.4x on USB 2.0). Seed the clock with a few clean round trips instead.
    c.ignore_before_us = done;
    c.samples.clear();
    drop(c);
    for i in 0..SYNC_PINGS {
        let mut b = Buf::default();
        b.u32(SYNC_SEQ + i).u32(0).u64(proto::now_us());
        send(w, msg::PING, 0, &b.0)?;
    }
    let deadline = Instant::now() + Duration::from_millis(300);
    let mut c = shared.clock.lock().unwrap();
    while c.samples.len() < SYNC_PINGS as usize && Instant::now() < deadline {
        if shared.closed.load(Ordering::SeqCst) {
            bail!("link closed");
        }
        c = shared
            .pong_cv
            .wait_timeout(c, Duration::from_millis(20))
            .unwrap()
            .0;
    }
    Ok(TOTAL as f64 * 8.0 / dt)
}

fn reader_loop(
    r: &mut Box<dyn std::io::Read + Send>,
    shared: &Shared,
    sink: &InputSink,
) -> Result<()> {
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
                if a.aux_done_us != 0 || a.aux_missing != 0 {
                    let gap = if a.aux_done_us != 0 {
                        a.aux_done_us as i64 - a.received_us as i64
                    } else {
                        0
                    };
                    shared.stripe_acks.lock().unwrap().push((
                        a.frame_id,
                        a.aux_missing,
                        gap,
                        m.flags & 1 != 0,
                    ));
                }
                let _g = shared.ack_lock.lock().unwrap();
                shared.ack_cv.notify_all();
                update_throughput(shared, &a);
                shared.acks.lock().unwrap().push(a);
            }
            msg::STRIPE_LATE => {
                let mut c = proto::Cur::new(&m.payload);
                let fid = c.u32()?;
                let applied = c.u8()? != 0;
                shared.stripe_late.lock().unwrap().push((fid, applied));
            }
            msg::PREFERENCES => {
                if let Some(&p) = m.payload.first() {
                    shared.peer_preset.store(p as u32, Ordering::SeqCst);
                }
            }
            msg::DISPLAY_MODES => {
                let mut c = proto::Cur::new(&m.payload);
                let n = c.u8()?;
                c.skip(3)?;
                let modes = (0..n).map(|_| c.u32()).collect::<Result<Vec<_>>>()?;
                if !modes.is_empty() {
                    *shared.display_modes.lock().unwrap() = Some(modes);
                }
            }
            msg::PEN | msg::TOUCH | msg::KEY | msg::MOUSE => {
                sink.handle(shared, m.ty, m.flags, &m.payload)?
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
                } else if host_us >= cs.ignore_before_us {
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
                let st = proto::DeviceStats::decode(&m.payload)?;
                let refresh = st.refresh_mhz;
                if refresh != 0
                    && shared.device_refresh_mhz.swap(refresh, Ordering::SeqCst) != refresh
                {
                    info!("tablet display now at {:.2} Hz", refresh as f64 / 1000.0);
                }
                debug!("device stats: {st:?}");
                *shared.pw_cost.lock().unwrap() = Some((st.pyrowave_gpu_us, st.pyrowave_kpx));
                *shared.dev_stats.lock().unwrap() = Some(st);
            }
            msg::BYE => {
                let mut c = proto::Cur::new(&m.payload);
                let reason = c.u32().unwrap_or(0);
                let text = c.string().unwrap_or_default();
                info!("tablet said bye ({reason}): {text}");
                *shared.peer_bye.lock().unwrap() = Some(reason);
                return Ok(());
            }
            msg::HELLO_DEVICE => {
                info!("the tablet app restarted (new HELLO mid-session); reconnecting");
                shared.peer_restarted.store(true, Ordering::SeqCst);
                return Ok(());
            }
            other => debug!("ignoring message 0x{other:04x}"),
        }
    }
}

/// Touch is off while the pen is on the screen (not while it hovers) and
/// back on the moment it lifts. Contacts that were down at any point while
/// the pen touched (including ones already down when it landed, which are
/// cancelled then) stay ignored until they lift, so a resting palm or finger
/// doesn't come back as a new touch when it next moves.
#[derive(Default)]
struct TouchGate {
    pen_down: bool,
    /// Contacts the tablet reports as down right now.
    down: std::collections::HashSet<u16>,
    /// Contacts to ignore until they lift.
    stale: std::collections::HashSet<u16>,
}

impl TouchGate {
    /// Pen state from a PEN sample. True when the pen just touched down:
    /// active touches must be cancelled.
    fn pen(&mut self, touching: bool) -> bool {
        let landed = touching && !self.pen_down;
        self.pen_down = touching;
        if landed {
            self.stale.extend(self.down.iter().copied());
        }
        landed
    }

    /// Drop the contacts the desktop must not see.
    fn filter(&mut self, t: &mut Touch) {
        t.contacts.retain(|c| {
            let is_down = c.state == proto::TOUCH_DOWN;
            if is_down {
                self.down.insert(c.id);
            } else {
                self.down.remove(&c.id);
            }
            let stale = self.pen_down || self.stale.contains(&c.id);
            if stale {
                if is_down {
                    self.stale.insert(c.id);
                } else {
                    self.stale.remove(&c.id);
                }
            }
            !stale
        });
    }
}

/// How often to offer Wi-Fi assist again after it failed or dropped
/// (multiplied by the number of failures in a row, up to 6×).
const AUX_RETRY: Duration = Duration::from_secs(10);
/// Refinement kept queued for the Wi-Fi link, in time at its rate.
const AUX_QUEUE: Duration = Duration::from_millis(150);
/// Wi-Fi assist counts as warm for striping when it carried at least
/// `WARM_BYTES` over the last `WARM_WINDOW`.
const WARM_WINDOW: Duration = Duration::from_millis(250);
const WARM_BYTES: u64 = 128 * 1024;
/// A Wi-Fi write blocked this long counts as a stall (fallback level 2).
const WIFI_STALL: Duration = Duration::from_millis(300);
/// No acknowledgement over Wi-Fi for this long (or two round trips, if
/// longer) with data outstanding: don't stripe the next frame (see
/// `Aux::model`).
const STRIPE_STALL_MIN: Duration = Duration::from_millis(4);
/// How long the host waits for STRIPE_LATE reports on a frame's late parts
/// before re-sending its striped areas (PROTOCOL.md §8.3).
const LATE_WAIT: Duration = Duration::from_millis(100);
/// After late parts were overdue, refinement goes over USB for this long.
const LATE_USB_REFINE: Duration = Duration::from_millis(500);

/// The parts of `rects` inside `src`, moved by (`dx`, `dy`).
fn shifted_within(rects: &[Rect], src: Rect, dx: i32, dy: i32) -> Vec<Rect> {
    rects
        .iter()
        .filter_map(|r| {
            let x0 = r.x.max(src.x);
            let y0 = r.y.max(src.y);
            let x1 = (r.x + r.w).min(src.x + src.w);
            let y1 = (r.y + r.h).min(src.y + src.h);
            (x1 > x0 && y1 > y0).then(|| Rect {
                x: (x0 as i32 + dx) as u32,
                y: (y0 as i32 + dy) as u32,
                w: x1 - x0,
                h: y1 - y0,
            })
        })
        .collect()
}

/// Most moved areas a striped frame keeps; past that, one box around them.
const MAX_MOVED: usize = 32;

/// A COPY moves the tablet's pixels, including any area whose striped part
/// hasn't arrived yet (then the old pixels move, and the late part or the
/// re-send only fixes the original place). Track where each such area went:
/// for frames not yet acknowledged, re-sent if they turn out to have missed
/// the deadline; for frames known to have missed it, marked at once.
fn follow_copy(
    striped: &mut VecDeque<Striped>,
    late_wait: &VecDeque<LateWait>,
    enc: &mut Encoder,
    src: Rect,
    dx: i32,
    dy: i32,
) {
    for Striped { rects, moved, .. } in striped.iter_mut() {
        let mut m = shifted_within(rects, src, dx, dy);
        m.extend(shifted_within(moved, src, dx, dy));
        moved.extend(m);
        if moved.len() > MAX_MOVED {
            // Too many pieces: keep one box around them all.
            let (x0, y0) = (
                moved.iter().map(|r| r.x).min().unwrap(),
                moved.iter().map(|r| r.y).min().unwrap(),
            );
            let (x1, y1) = (
                moved.iter().map(|r| r.x + r.w).max().unwrap(),
                moved.iter().map(|r| r.y + r.h).max().unwrap(),
            );
            *moved = vec![Rect {
                x: x0,
                y: y0,
                w: x1 - x0,
                h: y1 - y0,
            }];
        }
    }
    for w in late_wait {
        for r in shifted_within(&w.rects, src, dx, dy) {
            enc.mark_lost(&r);
        }
    }
}

/// A frame with a striped part, until the tablet acknowledges it.
struct Striped {
    frame_id: u32,
    /// Areas of its Wi-Fi part.
    rects: Vec<Rect>,
    /// Where later COPYs moved those areas (see `follow_copy`).
    moved: Vec<Rect>,
    /// The areas of `rects` sent lossy (PyroWave or half-res).
    pyro: Vec<Rect>,
}

/// A striped frame that missed its deadline, whose late parts the tablet
/// may still show.
struct LateWait {
    frame_id: u32,
    rects: Vec<Rect>,
    missing: u32,
    applied: u32,
    until: Instant,
}

/// While frames are being striped, refinement stays off Wi-Fi for this long
/// after the last striped frame, so it doesn't queue ahead of the next one.
const STRIPE_QUIET: Duration = Duration::from_millis(200);

/// Refinement sent over Wi-Fi this recently may still be in flight: re-sent
/// over the primary if the Wi-Fi link drops.
const AUX_IN_FLIGHT: Duration = Duration::from_secs(5);

fn random16() -> [u8; 16] {
    let mut id = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut id);
    }
    id
}

/// The area of the device's picture an update writes.
fn update_rect(u: &Update) -> Rect {
    match u {
        Update::Tile { hdr, .. } => Rect {
            x: hdr.x as u32,
            y: hdr.y as u32,
            w: hdr.w as u32,
            h: hdr.h as u32,
        },
        Update::Pyro { rect, .. } => *rect,
        Update::Half { hdr, .. } => hdr.rect(),
        Update::Copy { src, dx, dy } => Rect {
            x: (src.x as i64 + *dx as i64).max(0) as u32,
            y: (src.y as i64 + *dy as i64).max(0) as u32,
            w: src.w,
            h: src.h,
        },
    }
}

fn spawn_reader(
    mut r: Box<dyn Read + Send>,
    shared: Arc<Shared>,
    sink: Arc<InputSink>,
    name: &str,
) -> Result<std::thread::JoinHandle<Result<()>>> {
    Ok(std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            // Pen and touch are injected from this thread.
            crate::sched::latency_thread("input reader");
            let res = reader_loop(&mut r, &shared, &sink);
            shared.closed.store(true, Ordering::SeqCst);
            shared.ack_cv.notify_all();
            shared.pong_cv.notify_all();
            res
        })?)
}

/// PING every second on `w`; close the stream after `LINK_TIMEOUT_MS` with
/// nothing received on it.
fn spawn_heartbeat(
    w: Writer,
    s: Arc<Shared>,
    shut: Arc<dyn Fn() + Send + Sync>,
    what: &'static str,
) {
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
                    warn!(
                        "no data from the tablet over {what} for {} ms; dropping it",
                        silent / 1000
                    );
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

/// Tablet input for one connection. With Wi-Fi assist every input message
/// arrives over both links; each is injected once, in order, from whichever
/// link delivers it first, by its sequence number (header `flags`, §7).
struct InputSink {
    inj: Arc<Mutex<Option<Injector>>>,
    st: Mutex<InputState>,
}

struct InputState {
    gate: TouchGate,
    gestures: Option<crate::gestures::Recognizer>,
    last_seq: Option<u16>,
}

impl InputSink {
    fn new(
        inj: Arc<Mutex<Option<Injector>>>,
        gestures: Option<crate::gestures::Recognizer>,
    ) -> Self {
        InputSink {
            inj,
            st: Mutex::new(InputState {
                gate: TouchGate::default(),
                gestures,
                last_seq: None,
            }),
        }
    }

    /// True if `seq` is new (and records it); false for a duplicate.
    fn fresh(st: &mut InputState, seq: u16) -> bool {
        if st
            .last_seq
            .is_some_and(|last| !proto::seq16_after(seq, last))
        {
            return false;
        }
        st.last_seq = Some(seq);
        true
    }

    fn perform(&self, actions: Vec<crate::gestures::Action>) {
        if let Some(i) = self.inj.lock().unwrap().as_mut() {
            for a in &actions {
                if let Err(e) = i.gesture(a) {
                    warn!("gesture inject: {e:#}");
                }
            }
        }
    }

    fn handle(&self, shared: &Shared, ty: u16, seq: u16, payload: &[u8]) -> Result<()> {
        // Held while injecting, so the two links' readers inject in order.
        let mut guard = self.st.lock().unwrap();
        let st = &mut *guard;
        if !Self::fresh(st, seq) {
            return Ok(());
        }
        match ty {
            msg::PEN => {
                let p = Pen::decode(payload)?;
                // Touch is off while the pen is on the screen (not while it
                // hovers), and back on the moment it lifts.
                let touching = p.buttons & proto::pen::TOUCHING != 0;
                if st.gate.pen(touching) {
                    if let Some(g) = st.gestures.as_mut() {
                        self.perform(g.cancel_all());
                    } else if let Some(i) = self.inj.lock().unwrap().as_mut()
                        && let Err(e) = i.cancel_touches()
                    {
                        warn!("touch cancel: {e:#}");
                    }
                }
                if let Some(i) = self.inj.lock().unwrap().as_mut()
                    && let Err(e) = i.pen(&p)
                {
                    warn!("pen inject: {e:#}");
                }
                input_latency(shared, p.time_us);
            }
            msg::TOUCH => {
                let mut t = Touch::decode(payload)?;
                let t_dev = t.time_us;
                st.gate.filter(&mut t);
                // Palms are the tablet's job: it classifies each contact by size
                // and shape and sends palms as cancelled (or not at all).
                if let Some(g) = st.gestures.as_mut() {
                    let actions = g.feed(&t);
                    self.perform(actions);
                } else if let Some(i) = self.inj.lock().unwrap().as_mut()
                    && let Err(e) = i.touch(&t)
                {
                    warn!("touch inject: {e:#}");
                }
                input_latency(shared, t_dev);
            }
            msg::KEY => {
                let k = Key::decode(payload)?;
                if let Some(i) = self.inj.lock().unwrap().as_mut()
                    && let Err(e) = i.key(k.code, k.pressed)
                {
                    warn!("key inject: {e:#}");
                }
            }
            msg::MOUSE => {
                let m = Mouse::decode(payload)?;
                if let Some(i) = self.inj.lock().unwrap().as_mut()
                    && let Err(e) = i.mouse(&m)
                {
                    warn!("mouse inject: {e:#}");
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// The Wi-Fi assist stream (§8) of a USB session.
struct Aux {
    writer: Writer,
    shutdown: Arc<dyn Fn() + Send + Sync>,
    shared: Arc<Shared>,
    reader: Option<std::thread::JoinHandle<Result<()>>>,
    queue: Arc<auxlink::Queue>,
    sender: Option<std::thread::JoinHandle<()>>,
    stats: Arc<auxlink::SenderStats>,
    /// Throughput measured with FILL when it connected, bit/s.
    probe_bps: u64,
    /// Areas refined over it lately (see `AUX_IN_FLIGHT`).
    recent: VecDeque<(Instant, Rect)>,
    tx_prev: u64,
    promoted: bool,
    /// The socket, for how much it still has to send.
    sock: std::net::TcpStream,
    /// Bytes the tablet had acknowledged at the last `model` call, and when
    /// that last grew (or nothing was outstanding): how a stall shows while
    /// it happens.
    progress: Mutex<(u64, Instant)>,
    /// Bytes written to it so far, sampled at each `model` call over the
    /// last `WARM_WINDOW`: whether it is warm (see `stripe::COLD_BYTES`).
    sent: Mutex<VecDeque<(Instant, u64)>>,
}

/// An aux stream turned into the primary.
struct Promoted {
    writer: Writer,
    shutdown: Arc<dyn Fn() + Send + Sync>,
    shared: Arc<Shared>,
    reader: std::thread::JoinHandle<Result<()>>,
    /// Refinement that was still queued (never written): re-send it.
    unsent: Vec<Rect>,
    bps: u64,
}

impl Aux {
    fn alive(&self) -> bool {
        !self.shared.closed.load(Ordering::SeqCst)
    }

    /// Estimated throughput: measured while refinement was backlogged, else
    /// the probe at connect.
    fn bps(&self) -> u64 {
        match self.stats.busy_bps.load(Ordering::Relaxed) {
            0 => self.probe_bps,
            b => b,
        }
    }

    /// The scheduler's view of this link (§8.3), `margin_us` added to its latency.
    fn model(&self, margin_us: f64) -> crate::stripe::LinkModel {
        let rtt = self
            .shared
            .clock
            .lock()
            .unwrap()
            .best()
            .map_or(4000, |c| c.0);
        let outq = auxlink::unsent_bytes(&self.sock);
        // Stalled right now? Striped parts are written just after this is
        // called, so data still outstanding with no acknowledgement since the
        // last call (a frame interval ago) means the last frame's Wi-Fi part
        // is stuck. Healthy Wi-Fi acknowledges it within a round trip. Keeping
        // this frame off Wi-Fi spares it the same miss: without it, one stall
        // made two or three frames in a row miss their deadline.
        let acked = self
            .stats
            .tx_bytes
            .load(Ordering::Relaxed)
            .saturating_sub(outq as u64);
        let now = Instant::now();
        let stuck = {
            let mut p = self.progress.lock().unwrap();
            if outq == 0 || acked > p.0 {
                *p = (acked, now);
            }
            now.duration_since(p.1)
        };
        let stalled = outq > 0 && stuck > STRIPE_STALL_MIN.max(Duration::from_micros(2 * rtt));
        if stalled {
            log::trace!(
                "striping: Wi-Fi has acknowledged nothing for {} ms ({outq} B outstanding); frame stays on USB",
                stuck.as_millis()
            );
        }
        // Warm: it carried at least WARM_BYTES over the last WARM_WINDOW.
        let tx = self.stats.tx_bytes.load(Ordering::Relaxed);
        let warm = {
            let mut h = self.sent.lock().unwrap();
            while h.len() > 1 && h[1].0 + WARM_WINDOW <= now {
                h.pop_front();
            }
            let warm = h
                .front()
                .is_some_and(|f| f.0 + WARM_WINDOW <= now && tx.saturating_sub(f.1) >= WARM_BYTES);
            h.push_back((now, tx));
            warm
        };
        if !warm {
            log::trace!(
                "striping: Wi-Fi is cold; at most {} B of this frame on it",
                crate::stripe::COLD_BYTES
            );
        }
        crate::stripe::LinkModel {
            max_bytes: if warm {
                usize::MAX
            } else {
                crate::stripe::COLD_BYTES
            },
            bps: self.bps() as f64,
            // A stalled link is never picked (and adds nothing to the budget).
            latency_us: if stalled {
                1e12
            } else {
                rtt as f64 / 2.0 + margin_us
            },
            backlog: self.queue.queued_bytes() + outq,
        }
    }

    /// Level 2 trigger: a write has been blocked for long, or throughput
    /// fell far below what the probe measured.
    fn stalled(&self) -> bool {
        let busy = self.stats.busy_bps.load(Ordering::Relaxed);
        self.stats.blocked_for() > WIFI_STALL
            || (busy != 0 && busy < (self.probe_bps / 10).max(5_000_000))
    }

    fn push_refines(&mut self, base_frame_id: u32, config_id: u32, ups: Vec<Update>) {
        let now = Instant::now();
        while self
            .recent
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > AUX_IN_FLIGHT)
        {
            self.recent.pop_front();
        }
        for u in ups {
            let rect = update_rect(&u);
            if let Update::Tile { hdr, data } = u {
                self.queue.push(auxlink::Item {
                    bytes: auxlink::refine_msg(base_frame_id, config_id, &hdr, &data),
                    rect,
                });
                self.recent.push_back((now, rect));
            }
        }
    }

    /// (bit/s, bytes sent since the last call) for the stats.
    fn tick_stats(&mut self) -> (u64, u64) {
        let t = self.stats.tx_bytes.load(Ordering::Relaxed);
        let d = t - self.tx_prev;
        self.tx_prev = t;
        (self.bps(), d)
    }

    fn stop_sender(&mut self) -> Vec<Rect> {
        let unsent = self.queue.stop();
        if let Some(t) = self.sender.take() {
            let _ = t.join();
        }
        unsent
    }

    /// The link died: everything refined over it lately may not have arrived.
    fn lost_areas(&mut self) -> Vec<Rect> {
        let mut r = self.stop_sender();
        r.extend(self.recent.drain(..).map(|(_, r)| r));
        r
    }

    fn into_primary(mut self) -> Promoted {
        let unsent = self.stop_sender();
        self.promoted = true;
        Promoted {
            writer: self.writer.clone(),
            shutdown: self.shutdown.clone(),
            shared: self.shared.clone(),
            reader: self.reader.take().expect("aux reader"),
            unsent,
            bps: self.bps(),
        }
    }
}

impl Drop for Aux {
    fn drop(&mut self) {
        self.stop_sender();
        if self.promoted {
            return;
        }
        self.shared.closed.store(true, Ordering::SeqCst);
        (self.shutdown)();
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
    }
}

/// Waits for the tablet to connect to `offer`, starts the stream's reader
/// (input copies, PONGs) and heartbeat, measures it, and sends the result.
fn start_aux(
    offer: auxlink::Offer,
    sink: Arc<InputSink>,
    tx: std::sync::mpsc::Sender<Result<Aux>>,
) {
    std::thread::spawn(move || {
        let r = (|| -> Result<Aux> {
            let s = offer.accept(Duration::from_secs(5))?;
            let peer = s.peer_addr()?;
            let r = s.try_clone()?;
            let c = s.try_clone()?;
            let sock = s.try_clone()?;
            let shutdown: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                let _ = c.shutdown(std::net::Shutdown::Both);
            });
            let writer: Writer = Arc::new(Mutex::new(BufWriter::with_capacity(
                256 << 10,
                Box::new(s) as Box<dyn Write + Send>,
            )));
            let shared = Shared::new();
            let reader = spawn_reader(Box::new(r), shared.clone(), sink, "inkwire-aux-rx")?;
            spawn_heartbeat(
                writer.clone(),
                shared.clone(),
                shutdown.clone(),
                "Wi-Fi assist",
            );
            let mut ax = Aux {
                writer: writer.clone(),
                shutdown: shutdown.clone(),
                shared: shared.clone(),
                reader: Some(reader),
                queue: Arc::default(),
                sender: None,
                stats: Arc::default(),
                probe_bps: 0,
                recent: VecDeque::new(),
                tx_prev: 0,
                promoted: false,
                sock,
                progress: Mutex::new((0, Instant::now())),
                sent: Mutex::new(VecDeque::new()),
            };
            debug!("Wi-Fi assist: tablet connected from {peer}; measuring");
            ax.probe_bps = probe_throughput(&writer, &shared)? as u64;
            shared.link_bps.store(ax.probe_bps, Ordering::SeqCst);
            let (sh, sd) = (shared.clone(), shutdown.clone());
            ax.sender = Some(auxlink::spawn_sender(
                ax.queue.clone(),
                writer,
                ax.stats.clone(),
                move || {
                    sh.closed.store(true, Ordering::SeqCst);
                    sd();
                },
            ));
            Ok(ax)
        })();
        let _ = tx.send(r);
    });
}

const PROBE_SEQ: u32 = 0xFFFF_0000;
/// Frames per throughput sample (see `update_throughput`).
const TPUT_WINDOW: usize = 4;
/// Clock-sync PINGs right after the probe.
const SYNC_SEQ: u32 = 0xFFFF_0010;
const SYNC_PINGS: u32 = 3;

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "linux".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vsync_multiple_only_for_whole_fractions() {
        assert_eq!(vsync_multiple(90_000, 45_000), Some(2));
        assert_eq!(vsync_multiple(120_000, 60_000), Some(2));
        assert_eq!(vsync_multiple(120_000, 40_000), Some(3));
        assert_eq!(vsync_multiple(59_940, 29_970), Some(2));
        assert_eq!(vsync_multiple(90_000, 60_000), None);
        assert_eq!(vsync_multiple(90_000, 90_000), None);
        assert_eq!(vsync_multiple(60_000, 60_000), None);
    }
    use proto::{TOUCH_CANCELLED, TOUCH_DOWN, TOUCH_LIFTED, TouchContact};

    fn touch(contacts: &[(u16, u8)]) -> Touch {
        Touch {
            time_us: 0,
            contacts: contacts
                .iter()
                .map(|&(id, state)| TouchContact {
                    id,
                    state,
                    ..Default::default()
                })
                .collect(),
        }
    }

    fn ids(gate: &mut TouchGate, contacts: &[(u16, u8)]) -> Vec<u16> {
        let mut t = touch(contacts);
        gate.filter(&mut t);
        t.contacts.iter().map(|c| c.id).collect()
    }

    #[test]
    fn input_from_both_links_is_injected_once_in_order() {
        let mut st = InputState {
            gate: TouchGate::default(),
            gestures: None,
            last_seq: None,
        };
        // USB delivers 1..3, then Wi-Fi delivers the same 1..3, then 4 first.
        let got: Vec<u16> = [1u16, 2, 3, 1, 2, 3, 4, 4, 5]
            .into_iter()
            .filter(|&q| InputSink::fresh(&mut st, q))
            .collect();
        assert_eq!(got, vec![1, 2, 3, 4, 5]);
        // Wraps around.
        st.last_seq = Some(u16::MAX);
        assert!(InputSink::fresh(&mut st, 0));
        assert!(!InputSink::fresh(&mut st, u16::MAX));
    }

    /// The Wi-Fi assist stream end to end against a fake tablet: connect with
    /// the token, answer the throughput probe and pings, receive REFINE,
    /// deliver input copies, then promotion hands over the stream.
    #[test]
    fn aux_stream_connects_refines_and_promotes() {
        use std::net::TcpStream;
        let token = [5u8; 16];
        let offer = auxlink::Offer::listen("127.0.0.1", "127.0.0.1".into(), token).unwrap();
        let port = offer.port;
        let sink = Arc::new(InputSink::new(Arc::new(Mutex::new(None)), None));
        let (tx, rx) = std::sync::mpsc::channel();
        start_aux(offer, sink.clone(), tx);

        // Fake tablet: a wrong token first (rejected), then the right one.
        let mut bad = TcpStream::connect(("127.0.0.1", port)).unwrap();
        proto::write_msg(&mut bad, msg::AUX_HELLO, 0, &[0u8; 16]).unwrap();
        let mut dev = TcpStream::connect(("127.0.0.1", port)).unwrap();
        proto::write_msg(&mut dev, msg::AUX_HELLO, 0, &token).unwrap();
        let mut dev_w = dev.try_clone().unwrap();
        let (got_tx, got_rx) = std::sync::mpsc::channel();
        let tablet = std::thread::spawn(move || {
            while let Ok(m) = proto::read_msg(&mut dev) {
                if m.ty == msg::PING {
                    let mut c = proto::Cur::new(&m.payload);
                    let seq = c.u32().unwrap();
                    c.skip(4).unwrap();
                    let host_us = c.u64().unwrap();
                    let mut b = Buf::default();
                    b.u32(seq).u32(0).u64(host_us).u64(proto::now_us());
                    proto::write_msg(&mut dev_w, msg::PONG, 0, &b.0).unwrap();
                } else if m.ty != msg::FILL {
                    let _ = got_tx.send(m.ty);
                }
            }
        });

        let mut ax = rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        assert!(ax.alive());
        assert!(ax.bps() > 0);

        // Refinement goes out as REFINE.
        let hdr = TileHeader {
            x: 0,
            y: 0,
            w: 64,
            h: 64,
            encoding: proto::ENC_LZ4,
            format: proto::FMT_RGB888,
            raw_len: 64 * 64 * 3,
        };
        ax.push_refines(
            4,
            1,
            vec![Update::Tile {
                hdr,
                data: vec![1, 2, 3],
            }],
        );
        assert_eq!(
            got_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            msg::REFINE
        );
        // Everything refined lately counts as possibly lost if the link dies.
        assert_eq!(ax.recent.len(), 1);

        // Promotion: the stream keeps working as a primary (reader running).
        let p = ax.into_primary();
        assert!(p.unsent.is_empty());
        assert!(!p.shared.closed.load(Ordering::SeqCst));
        send(&p.writer, msg::AUX_PROMOTE, 0, &[]).unwrap();
        assert_eq!(
            got_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            msg::AUX_PROMOTE
        );
        (p.shutdown)();
        p.reader.join().unwrap().unwrap();
        tablet.join().unwrap();
    }

    /// Frames of `bytes` sent back to back on a `mbps` link, acked as they
    /// fully arrive; `stall_us` delays frame `stall_at` and everything queued
    /// behind it, which then arrives in one burst (as Wi-Fi does after
    /// retries or power save). Returns the estimate after each ack.
    fn estimate_run(mbps: f64, bytes: u64, n: u32, stall_at: u32, stall_us: u64) -> Vec<f64> {
        let shared = Shared::new();
        shared.link_bps.store((mbps * 1e6) as u64, Ordering::SeqCst);
        shared.clock.lock().unwrap().add(1000, 0);
        let per_frame = (bytes as f64 * 8.0 / mbps) as u64; // µs on the wire
        let t0 = 1_000_000u64;
        let mut out = vec![];
        let mut wire_free = t0;
        let mut last_arrival = 0;
        for i in 1..=n {
            let send = t0 + i as u64 * 11_111; // 90 Hz
            let start = send.max(wire_free) + 500;
            wire_free = start + per_frame;
            let mut arrival = wire_free;
            if i == stall_at {
                arrival += stall_us;
            }
            arrival = arrival.max(last_arrival);
            last_arrival = arrival;
            shared
                .sent
                .lock()
                .unwrap()
                .push_back((i, send, bytes, send));
            update_throughput(
                &shared,
                &FrameAck {
                    frame_id: i,
                    received_us: arrival,
                    decoded_us: arrival,
                    presented_us: 0,
                    ..Default::default()
                },
            );
            out.push(shared.link_bps.load(Ordering::SeqCst) as f64 / 1e6);
        }
        out
    }

    #[test]
    fn throughput_estimate_tracks_a_saturated_link() {
        let est = estimate_run(300.0, 400_000, 40, 0, 0);
        let last = *est.last().unwrap();
        assert!((last - 300.0).abs() < 15.0, "{est:?}");
    }

    #[test]
    fn a_burst_after_a_stall_does_not_inflate_the_estimate() {
        // A 40 ms stall on frame 10: frames 11.. pile up behind it and
        // arrive together.
        let est = estimate_run(300.0, 400_000, 40, 10, 40_000);
        let max = est.iter().copied().fold(0.0, f64::max);
        assert!(max < 330.0, "estimate overshot to {max:.0} Mbit/s: {est:?}");
        // And it comes back to the link's rate afterwards.
        assert!((est.last().unwrap() - 300.0).abs() < 20.0, "{est:?}");
    }

    #[test]
    fn pings_sent_during_the_probe_are_not_clock_samples() {
        let mut c = ClockSync {
            ignore_before_us: 5_000,
            ..Default::default()
        };
        // What the PONG handler does with a PING that left at 4_000 µs.
        let accept = |c: &ClockSync, host_us: u64| host_us >= c.ignore_before_us;
        assert!(!accept(&c, 4_000));
        assert!(accept(&c, 5_000));
        c.add(700, 0);
        assert_eq!(c.best(), Some((700, 0)));
    }

    #[test]
    fn copy_moves_pending_stripe_areas() {
        let r = |x, y, w, h| Rect { x, y, w, h };
        // Area 100..200 x 0..50; the copy takes 150..400 x 0..100 and moves it left by 120.
        let got = shifted_within(
            &[r(100, 0, 100, 50), r(500, 0, 10, 10)],
            r(150, 0, 250, 100),
            -120,
            0,
        );
        assert_eq!(got, vec![r(30, 0, 50, 50)]);
    }

    #[test]
    fn update_rect_covers_copy_destination() {
        let u = Update::Copy {
            src: Rect {
                x: 100,
                y: 50,
                w: 64,
                h: 32,
            },
            dx: -20,
            dy: 10,
        };
        let r = update_rect(&u);
        assert_eq!((r.x, r.y, r.w, r.h), (80, 60, 64, 32));
    }

    #[test]
    fn touch_resumes_the_moment_the_pen_lifts() {
        let mut g = TouchGate::default();
        assert!(!g.pen(false)); // hover doesn't block touch
        assert_eq!(ids(&mut g, &[(1, TOUCH_DOWN)]), vec![1]);
        assert_eq!(ids(&mut g, &[(1, TOUCH_LIFTED)]), vec![1]);
        assert!(g.pen(true));
        assert!(ids(&mut g, &[(2, TOUCH_DOWN)]).is_empty());
        assert!(!g.pen(false));
        // A new contact right after the lift counts.
        assert_eq!(ids(&mut g, &[(3, TOUCH_DOWN)]), vec![3]);
    }

    #[test]
    fn contacts_from_while_the_pen_touched_stay_ignored_until_they_lift() {
        let mut g = TouchGate::default();
        g.pen(true);
        assert!(ids(&mut g, &[(1, TOUCH_DOWN)]).is_empty());
        g.pen(false);
        assert!(ids(&mut g, &[(1, TOUCH_DOWN)]).is_empty());
        assert!(ids(&mut g, &[(1, TOUCH_LIFTED)]).is_empty());
        // The id is free again once it lifted.
        assert_eq!(ids(&mut g, &[(1, TOUCH_DOWN)]), vec![1]);
    }

    #[test]
    fn a_still_contact_cancelled_by_the_pen_does_not_come_back() {
        let mut g = TouchGate::default();
        assert_eq!(ids(&mut g, &[(1, TOUCH_DOWN)]), vec![1]);
        // Pen lands (the host cancels contact 1) and lifts while the resting
        // contact sends nothing.
        assert!(g.pen(true));
        g.pen(false);
        assert!(ids(&mut g, &[(1, TOUCH_DOWN), (2, TOUCH_DOWN)]) == vec![2]);
        assert!(ids(&mut g, &[(1, TOUCH_CANCELLED)]).is_empty());
        assert_eq!(ids(&mut g, &[(1, TOUCH_DOWN)]), vec![1]);
    }
}
