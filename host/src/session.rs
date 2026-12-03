//! One host session: handshake, video loop with flow control, input handling.

use crate::capture::Capturer;
use crate::compositor::{self, OutputSpec, VirtualOutput};
use crate::encoder::{Encoder, Update};
use crate::input::{self, Geometry, Injector};
use crate::proto::{
    self, Buf, Configure, FrameAck, HelloDevice, Key, Pen, TileHeader, Touch, codec, msg,
};
use crate::pyrowave;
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
    /// Log the debug stats every second (otherwise at debug level).
    pub stats_log: bool,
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
    /// Capture → presented on the tablet (from FRAME_ACK), this window.
    present_lat: Mutex<LatAcc>,
    /// Tablet input event → injected on the desktop, this window.
    input_lat: Mutex<LatAcc>,
    /// Latest STATS from the device.
    dev_stats: Mutex<Option<proto::DeviceStats>>,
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
        kind,
        shutdown,
    } = link;
    let shutdown: Arc<dyn Fn() + Send + Sync> = Arc::from(shutdown);
    let writer: Writer = Arc::new(Mutex::new(BufWriter::with_capacity(1 << 20, writer)));

    // ---- handshake (bounded by the link timeout)
    let m = with_deadline(
        &shutdown,
        Duration::from_millis(proto::LINK_TIMEOUT_MS * 2),
        || proto::read_msg(&mut reader),
    )
    .context("waiting for HELLO_DEVICE")?;
    if m.ty != msg::HELLO_DEVICE {
        bail!("expected HELLO_DEVICE, got 0x{:04x}", m.ty);
    }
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
    let chroma444 = if opts.chroma444 {
        dev.codecs & codec::PYROWAVE_444 != 0
    } else {
        dev.codecs & codec::PYROWAVE_420 == 0
    };
    if desk.is_none() {
        *desk = Some(new_desk(opts, &dev, key, device_pyro, chroma444)?);
    }
    let d = desk.as_mut().unwrap();
    d.key = key;
    if let Err(e) = d.vout.set_refresh(refresh_mhz) {
        warn!("could not set the virtual monitor's refresh: {e:#}");
    }
    d.enc.force_full = true;
    if !device_pyro {
        d.enc.disable_pyro();
    }
    let mut codecs = codec::TILE_LZ4 | codec::TILE_RAW;
    if d.enc.has_pyro() {
        codecs |= if chroma444 {
            codec::PYROWAVE_444
        } else {
            codec::PYROWAVE_420
        };
    }

    // ---- reader thread (acks, clock, input)
    let shared = Arc::new(Shared::default());
    shared.last_rx_us.store(proto::now_us(), Ordering::SeqCst);
    shared.peer_preset.store(u32::MAX, Ordering::SeqCst);
    let reader_shared = shared.clone();
    let recognizer = opts
        .gestures
        .then(|| crate::gestures::Recognizer::new(opts.gesture_cfg.clone()));
    let inj = d.inj.clone();
    let reader_thread = std::thread::Builder::new()
        .name("inkwire-rx".into())
        .spawn(move || {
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
                    let silent =
                        proto::now_us().saturating_sub(s.last_rx_us.load(Ordering::SeqCst));
                    if silent > proto::LINK_TIMEOUT_MS * 1000 {
                        warn!(
                            "no data from the tablet for {} ms; dropping the link",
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
    let preset_of = |q: bool| {
        if q {
            proto::preset::QUALITY
        } else {
            proto::preset::RESPONSIVENESS
        }
    };
    let mut sent_gen = a.ctl.prefer_gen.load(Ordering::SeqCst);
    send(
        &writer,
        msg::PREFERENCES,
        0,
        &proto::encode_preferences(preset_of(a.ctl.prefer_quality.load(Ordering::SeqCst))),
    )?;
    let link_name = if is_usb { "USB" } else { "Wi-Fi" };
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
    let mut rc = crate::rate::RateCtl::new(&dev.refresh_mhz, refresh_mhz, Instant::now());
    let mut target_mhz = refresh_mhz;
    let mut cur_mhz = refresh_mhz;
    // The tablet's refresh options and its panel's actual rate (from STATS).
    // The tablet never changes its panel for us: we follow it.
    let mut modes = dev.refresh_mhz.clone();
    let mut last_panel = 0u32;
    let mut last_frame = Instant::now();
    let mut still = false;
    let end = loop {
        if shared.closed.load(Ordering::SeqCst) {
            break link_end(&shared);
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
                    writer: writer.clone(),
                    shutdown: shutdown.clone(),
                    shared: shared.clone(),
                    reader: Some(reader_thread),
                };
                a.ctl.set_status(|s| s.connected = false);
                return Ok((End::Upgrade, Some(old)));
            }
        }
        if stats_t.elapsed() >= Duration::from_secs(1) {
            let ctx = ReportCtx {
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
            rc = crate::rate::RateCtl::new(&modes, t, Instant::now());
            target_mhz = t;
        }
        let panel = shared.device_refresh_mhz.load(Ordering::SeqCst);
        if panel != 0 && panel != last_panel {
            last_panel = panel;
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
                rc = crate::rate::RateCtl::new(&modes, t, Instant::now());
                target_mhz = t;
            }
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
            let _ = send(
                &writer,
                msg::PREFERENCES,
                0,
                &proto::encode_preferences(preset_of(a.ctl.prefer_quality.load(Ordering::SeqCst))),
            );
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
            switch_refresh(&writer, d, &mut cur_mhz, new, why);
        }
        let bps = shared.link_bps.load(Ordering::SeqCst);
        budget = budget_at(bps, cur_mhz);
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
        // Pacing below the compositor's rate, in case the virtual monitor's
        // mode couldn't be changed (e.g. prefer quality at 60 into a 90 Hz panel).
        let interval = Duration::from_micros(1_000_000_000 / cur_mhz.max(1) as u64);
        if cur_mhz < refresh_mhz.max(target_mhz) && last_frame.elapsed() < interval.mul_f64(0.9) {
            std::thread::sleep(interval.mul_f64(0.9) - last_frame.elapsed());
        }
        // The compositor sends nothing once the screen stops changing, so lossy
        // tiles would never be refined: after STILL_MS without damage the screen
        // counts as settled and they're refined each frame interval until done.
        // (STILL_MS is longer than a frame gap of 30 fps video.)
        const STILL_MS: u64 = 50;
        let lossy = d.enc.lossy_tiles() > 0;
        let wait = match (lossy, still) {
            (false, _) => Duration::from_millis(100),
            (true, false) => Duration::from_millis(STILL_MS),
            (true, true) => interval,
        };
        let (updates, full, st, capture_us) = if d.cap.next_frame_timeout(wait)? {
            still = false;
            let frame = d.cap.take_frame();
            acc.captured += 1;
            let capture_us = frame.time_us;
            let (updates, full, st) = d.enc.encode(&frame, budget);
            (updates, full, st, capture_us)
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
        frame_id = frame_id.wrapping_add(1);
        last_frame = Instant::now();
        let send_us = proto::now_us();
        let bytes = match write_frame(&writer, frame_id, cfg.config_id, capture_us, full, &updates)
        {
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
        let over = !full && (st.pyro_bytes > 0 || bytes as usize > budget);
        let bps = shared.link_bps.load(Ordering::SeqCst);
        if let Some(new) = rc.frame(Instant::now(), prefer_quality, over, bytes as usize, |m| {
            budget_at(bps, m)
        }) {
            switch_refresh(
                &writer,
                d,
                &mut cur_mhz,
                new,
                "prefer quality: lossless doesn't fit",
            );
        }
        acc.frames += 1;
        acc.bytes += bytes;
        acc.encode_us += st.encode_us;
        acc.pyro += (st.pyro_bytes > 0) as u64;
        acc.copies += (st.copied_px > 0) as u64;
        acc.send_us += proto::now_us() - capture_us - st.encode_us;
        acc.queued_us += proto::now_us() - capture_us;
        debug!(
            "frame {frame_id}: {} updates, {} B, tiles {} pyro {} refine {} enc {}us",
            updates.len(),
            bytes,
            st.changed_tiles,
            st.pyro_bytes,
            st.refine_bytes,
            st.encode_us
        );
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

/// The rate to stream at: the tablet's native target (`modes[0]`, its
/// current display setting), or the highest mode under `--refresh`.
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

/// Change the rate we stream at. SET_REFRESH only tells the tablet (which
/// keeps its panel mode); the virtual monitor follows so we capture at it.
fn switch_refresh(writer: &Writer, d: &mut Desk, cur: &mut u32, new: u32, why: &str) {
    if new == *cur {
        return;
    }
    info!(
        "refresh {:.0} → {:.0} Hz ({why})",
        *cur as f64 / 1000.0,
        new as f64 / 1000.0
    );
    let _ = send(writer, msg::SET_REFRESH, 0, &proto::encode_set_refresh(new));
    if let Err(e) = d.vout.set_refresh(new) {
        warn!("could not change the virtual monitor's refresh: {e:#}");
    }
    *cur = new;
}

/// Link throughput from frame timing: a large frame's size over the time it
/// took to arrive (from when it could start moving: after it was written and
/// after the previous frame had arrived, less one-way latency). Rises fast,
/// falls slowly, so a faster link (e.g. USB 3) is picked up mid-session.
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
    let sample = bytes as f64 * 8.0 / (dt as f64 / 1e6);
    let old = shared.link_bps.load(Ordering::SeqCst) as f64;
    let alpha = if sample > old { 0.5 } else { 0.15 };
    let new = (old + alpha * (sample - old)).clamp(1e6, 1e11);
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
    send_us: u64,
    /// Capture to last byte queued.
    queued_us: u64,
    pyro: u64,
    /// Frames that moved content with COPY (pan/scroll).
    copies: u64,
}

struct ReportCtx {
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
        aux_budget_kbps: 0,
        rtt_us: clock.map(|c| c.0 as u32).unwrap_or(0),
        frames_captured: acc.captured as u32,
        clock_offset_us: clock.map(|c| c.1).unwrap_or(0),
        frames_sent: acc.frames as u32,
        frames_skipped: acc.skipped as u32,
        encode_mean_us: (acc.queued_us / n) as u32,
        input_mean_us: input.mean_us() as u32,
        primary_tx_kbps: (tx_bps / 1000.0) as u32,
        aux_tx_kbps: 0,
        compressed_frames: acc.pyro as u32,
        refresh_mhz: cx.refresh_mhz,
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
        format!("Lossless pans {}", acc.copies),
        format!("Tiles to refine {}", cx.lossy),
        format!(
            "Sending {:.1} Mbit/s ({:.0}%)",
            tx_bps / 1e6,
            tx_bps * 100.0 / link_bps.max(1.0)
        ),
        format!("{} {:.0} Mbit/s", cx.link, link_bps / 1e6),
    ]);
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

fn write_frame(
    w: &Writer,
    frame_id: u32,
    config_id: u32,
    capture_us: u64,
    full: bool,
    updates: &[Update],
) -> Result<u64> {
    let mut w = w.lock().unwrap();
    let mut b = Buf::with_capacity(20);
    b.u32(frame_id)
        .u32(config_id)
        .u64(capture_us)
        .u32(updates.len() as u32);
    proto::write_msg(
        &mut *w,
        msg::FRAME_BEGIN,
        if full { proto::FRAME_FULL } else { 0 },
        &b.0,
    )?;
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
            Update::Copy { src, dx, dy } => {
                let mut b = Buf::with_capacity(12);
                b.u16(src.x as u16)
                    .u16(src.y as u16)
                    .u16(src.w as u16)
                    .u16(src.h as u16)
                    .u16(*dx as i16 as u16)
                    .u16(*dy as i16 as u16);
                proto::write_msg(&mut *w, msg::COPY, 0, &b.0)?;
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
    let dt = (proto::now_us() - t0) as f64 / 1e6;
    Ok(TOTAL as f64 * 8.0 / dt)
}

fn reader_loop(
    r: &mut Box<dyn std::io::Read + Send>,
    shared: &Shared,
    inj: &Mutex<Option<Injector>>,
    mut gestures: Option<crate::gestures::Recognizer>,
) -> Result<()> {
    let perform = |inj: &Mutex<Option<Injector>>, actions: Vec<crate::gestures::Action>| {
        if let Some(i) = inj.lock().unwrap().as_mut() {
            for a in &actions {
                if let Err(e) = i.gesture(a) {
                    warn!("gesture inject: {e:#}");
                }
            }
        }
    };
    let mut gate = TouchGate::default();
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
                update_throughput(shared, &a);
                shared.acks.lock().unwrap().push(a);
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
            msg::PEN => {
                let p = Pen::decode(&m.payload)?;
                let t_dev = p.time_us;
                // Touch is off while the pen is on the screen (not while it
                // hovers), and back on the moment it lifts.
                let touching = p.buttons & proto::pen::TOUCHING != 0;
                if gate.pen(touching) {
                    if let Some(g) = gestures.as_mut() {
                        perform(inj, g.cancel_all());
                    } else if let Some(i) = inj.lock().unwrap().as_mut()
                        && let Err(e) = i.cancel_touches()
                    {
                        warn!("touch cancel: {e:#}");
                    }
                }
                if let Some(i) = inj.lock().unwrap().as_mut()
                    && let Err(e) = i.pen(&p)
                {
                    warn!("pen inject: {e:#}");
                }
                input_latency(shared, t_dev);
            }
            msg::TOUCH => {
                let mut t = Touch::decode(&m.payload)?;
                let t_dev = t.time_us;
                gate.filter(&mut t);
                // Palms are the tablet's job: it classifies each contact by size
                // and shape and sends palms as cancelled (or not at all).
                if let Some(g) = gestures.as_mut() {
                    let actions = g.feed(&t);
                    perform(inj, actions);
                } else if let Some(i) = inj.lock().unwrap().as_mut()
                    && let Err(e) = i.touch(&t)
                {
                    warn!("touch inject: {e:#}");
                }
                input_latency(shared, t_dev);
            }
            msg::KEY => {
                let k = Key::decode(&m.payload)?;
                if let Some(i) = inj.lock().unwrap().as_mut()
                    && let Err(e) = i.key(k.code, k.pressed)
                {
                    warn!("key inject: {e:#}");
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
                let st = proto::DeviceStats::decode(&m.payload)?;
                let refresh = st.refresh_mhz;
                if refresh != 0
                    && shared.device_refresh_mhz.swap(refresh, Ordering::SeqCst) != refresh
                {
                    info!("tablet display now at {:.2} Hz", refresh as f64 / 1000.0);
                }
                debug!("device stats: {st:?}");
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

const PROBE_SEQ: u32 = 0xFFFF_0000;

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "linux".into())
}

#[cfg(test)]
mod tests {
    use super::*;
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
