use anyhow::Result;
use clap::{Parser, ValueEnum};
use inkwire_host::gestures::parse_combo;
use inkwire_host::input::PanMode;
use inkwire_host::rate::StepDown;
use inkwire_host::session::{Control, End};
use inkwire_host::{session, transport};
use log::{error, info, warn};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Via {
    /// USB accessory (AOA) if a paired tablet is plugged in, else adb, else Wi-Fi.
    Auto,
    /// USB accessory mode only (then Wi-Fi as a fallback).
    Aoa,
    /// adb only (then Wi-Fi as a fallback).
    Adb,
    /// Wi-Fi / TCP only.
    Tcp,
}

/// Use an Android tablet as a display, pen tablet and touchscreen for Hyprland or Sway.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Transport to the tablet.
    #[arg(long, value_enum, default_value = "auto")]
    via: Via,
    /// adb device serial (when several are connected).
    #[arg(long)]
    serial: Option<String>,
    /// Tablet's Wi-Fi address (host[:port]); used for --via tcp, and as a fallback when USB is unplugged.
    #[arg(long)]
    addr: Option<String>,
    /// Don't advertise this computer on the network or look for tablets
    /// there (mDNS). Wi-Fi then needs --addr, or a USB connection first.
    #[arg(long)]
    no_discovery: bool,
    /// Don't use Wi-Fi alongside USB (by default, when the tablet allows
    /// Wi-Fi, refinement and a copy of the input also go over it, and it
    /// takes over at once if the cable is pulled).
    #[arg(long)]
    no_wifi_assist: bool,
    /// TCP port.
    #[arg(long, default_value_t = inkwire_host::proto::DEFAULT_PORT)]
    port: u16,
    /// Stream size WxH (default: the tablet's panel size).
    #[arg(long, value_parser = parse_size)]
    size: Option<(u32, u32)>,
    /// Highest refresh rate to use, Hz (default: the tablet's highest).
    #[arg(long)]
    refresh: Option<f64>,
    /// Capture an existing output instead of creating a headless one.
    #[arg(long)]
    output: Option<String>,
    /// Position of the virtual output in the Sway layout, X,Y (default: right of all outputs).
    #[arg(long, value_parser = parse_pos)]
    position: Option<(i32, i32)>,
    /// Output scale for the virtual output.
    #[arg(long, default_value_t = 1.0)]
    scale: f64,
    /// Draw the cursor into the stream.
    #[arg(long)]
    cursor: bool,
    /// Use wlr-screencopy even if ext-image-copy-capture is available.
    #[arg(long)]
    wlr_screencopy: bool,
    /// Link throughput in Mbit/s (default: measured at connect).
    #[arg(long)]
    link_mbps: Option<f64>,
    /// Disable PyroWave (lossless tiles only).
    #[arg(long)]
    no_pyrowave: bool,
    /// Never send big fresh changes (a dialog opening) at half resolution
    /// first; they go full-res if they fit, else PyroWave.
    #[arg(long)]
    no_half: bool,
    /// Send changes too big for plain LZ4 with LZ4's plain RGB only: no
    /// zstd, no GDIFF planes (more of them then go half-res or PyroWave).
    #[arg(long)]
    no_dense: bool,
    /// Path to libpyrowave-shared.so.
    #[arg(long)]
    pyrowave_lib: Option<String>,
    /// PyroWave chroma for motion: auto (4:2:0 unless the tablet's GPU and
    /// the link have room for 4:4:4), 420 or 444. Refinement ends lossless
    /// either way.
    #[arg(long, default_value = "auto")]
    chroma: inkwire_host::chroma::Mode,
    /// Same as --chroma 420.
    #[arg(long, hide = true)]
    chroma420: bool,
    /// Don't create virtual input devices.
    #[arg(long)]
    no_input: bool,
    /// Max frames sent but not yet shown by the tablet.
    #[arg(long, default_value_t = 2)]
    max_in_flight: u32,
    /// Turn touch gestures into shortcuts and pointer actions on the host
    /// (for apps that don't handle touchscreens). By default touch is passed
    /// through as a multitouch touchscreen, so apps like Clip Studio Paint
    /// handle gestures with their own bindings. The options below apply
    /// only with this flag.
    #[arg(long)]
    touch_gestures: bool,
    /// Shortcut for a two-finger tap.
    #[arg(long, default_value = "ctrl+z")]
    undo: String,
    /// Shortcut for a three-finger tap (Clip Studio Paint uses ctrl+y).
    #[arg(long, default_value = "ctrl+shift+z")]
    redo: String,
    /// How one-finger drags pan: "middle" (middle-button drag) or "space" (Space+drag, e.g. Clip Studio Paint).
    #[arg(long, default_value = "middle")]
    pan: String,
    /// Don't click on a one-finger tap.
    #[arg(long)]
    no_tap_click: bool,
    /// Don't show a tray icon (the process then exits when the session is ended).
    #[arg(long)]
    no_tray: bool,
    /// Don't ask "Start a session?" on the desktop when the tablet app is
    /// opened while no session runs (use "Start session" in the tray).
    #[arg(long)]
    no_prompt: bool,
    /// Exit after the first session instead of reconnecting.
    #[arg(long)]
    once: bool,
    /// When the link can't carry lossless frames at the tablet's refresh:
    /// "responsiveness" keeps the refresh and compresses (PyroWave);
    /// "quality" first steps the refresh down (not below 60 Hz). Default:
    /// the last choice from the tray or tablet, else responsiveness.
    #[arg(long, value_enum)]
    prefer: Option<Prefer>,
    /// How "quality" lowers the frame rate: "pace60" sends 60 fps while the
    /// monitor stays at the tablet's rate (uneven on 90 Hz); "half" sends
    /// evenly at half the rate (45 fps on 90 Hz); "panel" (experimental)
    /// switches the tablet's panel and the virtual monitor to 60 Hz during
    /// heavy motion when the tablet can do so seamlessly, else like pace60.
    /// On a 120 Hz tablet pace60 and half are the same (60 fps, even).
    /// Default: the last choice from the tray, else pace60.
    #[arg(long, value_enum)]
    step_down: Option<StepDownArg>,
    /// Split each frame's updates across USB and Wi-Fi while Wi-Fi assist is
    /// up, for more bandwidth during heavy motion (experimental). Falls back
    /// to USB frames with Wi-Fi refinement while Wi-Fi is late. Default: the
    /// last choice from the tray, else off.
    #[arg(long, value_enum, value_name = "on|off")]
    stripe: Option<OnOff>,
    /// Encoder threads (default: 2 to 4, see host/README.md). Also
    /// `encode_threads` in host.conf.
    #[arg(long, value_name = "N")]
    encode_threads: Option<usize>,
    /// CPUs for the encoder threads: auto (E-cores on hybrid Intel CPUs,
    /// else any), all, or a list like 16-23. Also `encode_cpus` in host.conf.
    #[arg(long, value_name = "auto|all|LIST")]
    encode_cpus: Option<inkwire_host::sched::CpuChoice>,
    /// Log debug stats (frame rate, latency, compression, bitrate, link use)
    /// every second. They're always in the tray's Stats submenu.
    #[arg(long)]
    stats: bool,
    /// Turn launch at login on or off, then exit (also in the tray menu).
    #[arg(long, value_enum, value_name = "on|off")]
    autostart: Option<OnOff>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Prefer {
    Quality,
    Responsiveness,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StepDownArg {
    Pace60,
    Half,
    Panel,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OnOff {
    On,
    Off,
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s.split_once('x').ok_or("expected WxH")?;
    Ok((
        w.parse().map_err(|_| "bad width")?,
        h.parse().map_err(|_| "bad height")?,
    ))
}

fn parse_pos(s: &str) -> Result<(i32, i32), String> {
    let (x, y) = s.split_once(',').ok_or("expected X,Y")?;
    Ok((
        x.parse().map_err(|_| "bad x")?,
        y.parse().map_err(|_| "bad y")?,
    ))
}

/// The on/off flags, settable in host.conf too: (key, flag, the flag turns
/// the feature off). `half = off` = `--no-half`, `cursor = on` = `--cursor`.
/// A flag given on the command line wins; one not given takes the file's
/// value, else the default.
fn config_flags(a: &mut Args) -> [(&'static str, &mut bool, bool); 14] {
    [
        ("discovery", &mut a.no_discovery, true),
        ("wifi_assist", &mut a.no_wifi_assist, true),
        ("cursor", &mut a.cursor, false),
        ("wlr_screencopy", &mut a.wlr_screencopy, false),
        ("pyrowave", &mut a.no_pyrowave, true),
        ("half", &mut a.no_half, true),
        ("dense", &mut a.no_dense, true),
        ("input", &mut a.no_input, true),
        ("touch_gestures", &mut a.touch_gestures, false),
        ("tap_click", &mut a.no_tap_click, true),
        ("tray", &mut a.no_tray, true),
        ("prompt", &mut a.no_prompt, true),
        ("once", &mut a.once, false),
        ("stats", &mut a.stats, false),
    ]
}

fn apply_config_flags(a: &mut Args, setting: impl Fn(&str) -> Option<bool>) {
    for (key, flag, negated) in config_flags(a) {
        if !*flag && let Some(on) = setting(key) {
            *flag = on != negated;
        }
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let mut a = Args::parse();
    apply_config_flags(&mut a, inkwire_host::settings::flag);
    let a = a;
    if let Some(v) = a.autostart {
        return inkwire_host::autostart::set(matches!(v, OnOff::On));
    }
    // Before any thread starts (reads and clears an environment variable).
    let start_idle = inkwire_host::restart::take_start_idle();
    inkwire_host::restart::init();
    let Some(_lock) = inkwire_host::autostart::single_instance() else {
        info!("inkwire-host is already running");
        return Ok(());
    };
    let opts = session::Options {
        size: a.size,
        max_refresh: a.refresh,
        output: a.output.clone(),
        position: a.position,
        scale: a.scale,
        paint_cursor: a.cursor,
        force_wlr: a.wlr_screencopy,
        link_mbps: a.link_mbps,
        pyrowave: !a.no_pyrowave,
        half: !a.no_half,
        dense: !a.no_dense,
        pyrowave_lib: a.pyrowave_lib.clone(),
        chroma: if a.chroma420 {
            inkwire_host::chroma::Mode::Fixed420
        } else {
            a.chroma
        },
        no_input: a.no_input,
        max_in_flight: a.max_in_flight.max(1),
        gestures: a.touch_gestures,
        gesture_cfg: inkwire_host::gestures::Config {
            undo: parse_combo(&a.undo).map_err(anyhow::Error::msg)?,
            redo: parse_combo(&a.redo).map_err(anyhow::Error::msg)?,
            one_finger_tap_clicks: !a.no_tap_click,
            ..Default::default()
        },
        pan_mode: match a.pan.as_str() {
            "middle" => PanMode::Middle,
            "space" => PanMode::Space,
            other => anyhow::bail!("--pan must be middle or space, not {other}"),
        },
        stats_log: a.stats,
        wifi_assist: !a.no_wifi_assist,
    };
    // A few low-priority encoder threads, kept off the painting app's cores
    // (see sched.rs); input threads are raised instead.
    inkwire_host::sched::init_encoder_pool(inkwire_host::sched::plan(
        a.encode_threads
            .or_else(inkwire_host::settings::encode_threads),
        &a.encode_cpus
            .clone()
            .or_else(inkwire_host::settings::encode_cpus)
            .unwrap_or_default(),
    ));
    let ctl = Arc::new(Control::default());
    let prefer_quality = match a.prefer {
        Some(p) => matches!(p, Prefer::Quality),
        None => inkwire_host::settings::prefer_quality().unwrap_or(false),
    };
    ctl.prefer_quality.store(prefer_quality, Ordering::SeqCst);
    let step_down = match a.step_down {
        Some(StepDownArg::Pace60) => StepDown::Pace60,
        Some(StepDownArg::Half) => StepDown::Half,
        Some(StepDownArg::Panel) => StepDown::Panel,
        None => inkwire_host::settings::step_down().unwrap_or_default(),
    };
    ctl.step_down.store(step_down.to_u8(), Ordering::SeqCst);
    let stripe = match a.stripe {
        Some(o) => matches!(o, OnOff::On),
        None => inkwire_host::settings::stripe().unwrap_or(false),
    };
    ctl.stripe.store(stripe, Ordering::SeqCst);
    if start_idle {
        // Restarted on a new version after the session was ended on purpose.
        ctl.idle.store(true, Ordering::SeqCst);
    }
    *ctl.aoa_paired.lock().unwrap() = inkwire_host::settings::aoa_paired();
    if !matches!(a.via, Via::Adb | Via::Tcp) {
        watch_usb_candidates(ctl.clone());
    }
    info!(
        "prefer {} (steps down by {}){}",
        if prefer_quality {
            "quality"
        } else {
            "responsiveness"
        },
        step_down.as_str(),
        if stripe {
            "; frames striped across USB and Wi-Fi"
        } else {
            ""
        }
    );
    {
        let ctl = ctl.clone();
        inkwire_host::compositor::cleanup_on_signal(move || {
            info!("signal received; ending the session");
            ctl.end.store(true, Ordering::SeqCst);
            ctl.quit.store(true, Ordering::SeqCst);
        });
    }
    if !a.no_tray
        && let Err(e) = inkwire_host::tray::spawn(ctl.clone())
    {
        warn!("no tray icon: {e:#}");
    }
    if let Err(e) = inkwire_host::sleep::watch(ctl.clone()) {
        warn!("not watching for desktop suspend: {e:#}");
    }

    // Tablets on Wi-Fi that picked this computer in the app (no typing of
    // addresses). Failure is not fatal: USB and --addr still work.
    let discovery = if a.no_discovery {
        None
    } else {
        let name = session::hostname();
        inkwire_host::discovery::Discovery::start(&inkwire_host::discovery::host_id(), &name)
            .inspect_err(|e| warn!("Wi-Fi discovery is off: {e:#}"))
            .ok()
    };
    let mut wifi: Vec<String> = a.addr.iter().cloned().collect();
    let mut session_id = new_session_id();
    let mut desk: Option<session::Desk> = None;
    let mut grace_until: Option<Instant> = None;
    let mut old: Option<session::OldLink> = None;
    // Link kind we last left for a "better" one, and until when not to try
    // that again (the better link was offered but didn't connect).
    let mut upgrade_from: Option<&'static str> = None;
    let upgrade_block = Arc::new(std::sync::Mutex::new(None::<Instant>));
    let mut waiting_logged = false;
    let mut restart_logged = false;
    // While idle: the tablet's accessory, watched for the app being opened.
    let mut idle_watch: Option<inkwire_host::idlewatch::IdleWatch> = None;
    // A stream to use next (accepted from the prompt), or a HELLO_DEVICE the
    // tablet already sent to replay on the next accessory link.
    let mut ready_link: Option<transport::Link> = None;
    let mut pending_hello: Option<Vec<u8>> = None;
    loop {
        if ctl.quit.load(Ordering::SeqCst) {
            break;
        }
        if ctl.suspend.load(Ordering::SeqCst) {
            ctl.suspend_handled.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        // A new binary was installed (install.sh sent SIGUSR1). Switch to it
        // only between sessions: never while the virtual monitor exists,
        // including the grace period while the tablet reconnects.
        if inkwire_host::restart::requested() {
            if desk.is_none() && old.is_none() && grace_until.is_none() {
                info!(
                    "switching to the newly installed {}",
                    inkwire_host::restart::exe_path().display()
                );
                let e = inkwire_host::restart::reexec(ctl.idle.load(Ordering::SeqCst));
                error!("could not start the new version ({e}); keeping this one");
                restart_logged = false;
            } else if !restart_logged {
                info!("a new version was installed; switching to it when this session ends");
                restart_logged = true;
            }
        }
        if ctl.idle.load(Ordering::SeqCst) {
            if idle_watch.is_none() && !matches!(a.via, Via::Adb | Via::Tcp) && !a.no_prompt {
                idle_watch = Some(inkwire_host::idlewatch::IdleWatch::start());
            }
            let accepted = idle_watch.as_ref().and_then(|w| w.accepted());
            if accepted.is_some() || ctl.connect.swap(false, Ordering::SeqCst) {
                if accepted.is_some() {
                    info!("starting a session (accepted on the desktop)");
                }
                if let Some(w) = idle_watch.take() {
                    pending_hello = w.stop();
                }
                ready_link = accepted;
                ctl.idle.store(false, Ordering::SeqCst);
                ctl.end.store(false, Ordering::SeqCst);
            } else {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        }
        if let Some(t) = grace_until {
            if Instant::now() >= t {
                info!("the tablet didn't come back; removing the virtual monitor");
                desk = None;
                grace_until = None;
                session_id = new_session_id();
            } else {
                ctl.set_status(|s| {
                    s.detail = format!("Reconnecting… ({} s left)", (t - Instant::now()).as_secs())
                });
            }
        }
        ctl.monitor.store(desk.is_some(), Ordering::SeqCst);
        if ctl.end.swap(false, Ordering::SeqCst) && desk.is_some() {
            // Ended from the tray while disconnected.
            desk = None;
            grace_until = None;
            ctl.idle.store(true, Ordering::SeqCst);
            continue;
        }

        // USB first (accessory mode, then adb); fall back to Wi-Fi addresses
        // the tablet told us about.
        let paired = paired_serials(&ctl, a.serial.as_deref());
        // Wi-Fi: --addr and addresses the tablet sent earlier, then tablets
        // found on the network that picked this computer.
        let mut targets = wifi.clone();
        if let Some(d) = &discovery {
            for t in d.addrs_for_us() {
                if !targets.contains(&t) {
                    targets.push(t);
                }
            }
        }
        let wifi_fallback = |e: anyhow::Error| {
            if targets.is_empty() {
                Err(e)
            } else {
                transport::connect_any_tcp(&targets)
            }
        };
        let link = if let Some(l) = ready_link.take() {
            Ok(l)
        } else {
            match a.via {
                Via::Auto => {
                    let aoa = if inkwire_host::aoa::available(&paired) {
                        inkwire_host::aoa::connect(&paired)
                            .inspect_err(|e| warn_once(&format!("USB accessory: {e:#}")))
                    } else {
                        Err(anyhow::anyhow!("no tablet in accessory mode"))
                    };
                    aoa.or_else(|_| transport::connect_adb(a.serial.as_deref(), a.port))
                        .or_else(wifi_fallback)
                }
                Via::Aoa => inkwire_host::aoa::connect(&paired).or_else(wifi_fallback),
                Via::Adb => {
                    transport::connect_adb(a.serial.as_deref(), a.port).or_else(wifi_fallback)
                }
                Via::Tcp => transport::connect_any_tcp(&targets),
            }
        };
        // The tablet sent HELLO_DEVICE to the idle watcher already: replay
        // it on this attempt's accessory link (only this one: a later link
        // may be a re-plugged tablet that sends a new one).
        let hello = pending_hello.take();
        let link = match link {
            Ok(l) if l.kind == "aoa" && hello.is_some() => {
                inkwire_host::idlewatch::replay(l, hello.unwrap())
            }
            Ok(l) => l,
            Err(e) => {
                // Mid-switch with nothing to switch to: close the old stream
                // too, and keep the monitor for the usual grace period.
                if old.take().is_some() && desk.is_some() && grace_until.is_none() {
                    grace_until = Some(Instant::now() + Duration::from_millis(RECONNECT_MS));
                }
                if !waiting_logged {
                    info!("waiting for the tablet ({e:#})");
                    waiting_logged = true;
                }
                if grace_until.is_none() {
                    ctl.set_status(|s| s.detail = String::new());
                }
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        waiting_logged = false;
        if let Some(from) = upgrade_from.take()
            && link_rank(link.kind) <= link_rank(from)
        {
            // E.g. adb sees another Android device, or USB is plugged in but
            // unusable: don't tear the stream down every 2 s retrying.
            warn!(
                "switching from {from} found no faster link (got {}); not trying again for {} s",
                link.kind,
                UPGRADE_BACKOFF.as_secs()
            );
            *upgrade_block.lock().unwrap() = Some(Instant::now() + UPGRADE_BACKOFF);
        }
        let link_kind = link.kind;
        // Upgrades while connected: Wi-Fi → USB (accessory or adb), adb → accessory.
        let via = a.via;
        let serial = a.serial.clone();
        let ctl2 = ctl.clone();
        let block = upgrade_block.clone();
        let better_link = move |kind: &str| -> bool {
            if block.lock().unwrap().is_some_and(|t| Instant::now() < t) {
                return false;
            }
            let paired = paired_serials(&ctl2, serial.as_deref());
            let aoa = !matches!(via, Via::Adb) && inkwire_host::aoa::available(&paired);
            match kind {
                "tcp" => {
                    aoa || (!matches!(via, Via::Aoa) && transport::usb_available(serial.as_deref()))
                }
                "adb" => aoa,
                _ => false,
            }
        };
        let args = session::SessionArgs {
            opts: &opts,
            ctl: &ctl,
            session_id,
            better_link: if matches!(a.via, Via::Tcp) {
                None
            } else {
                Some(&better_link)
            },
        };
        let r = session::run(link, &args, &mut desk, old.take(), &mut wifi);
        let mut upgrading = false;
        match r {
            Ok((End::UserEnded, _)) => {
                desk = None;
                grace_until = None;
                session_id = new_session_id();
                info!("session ended");
                if a.once || a.no_tray {
                    break;
                }
                ctl.idle.store(true, Ordering::SeqCst);
            }
            Ok((End::LinkLost { device_asleep }, _)) => {
                if desk.is_some() {
                    let ms = if device_asleep {
                        RECONNECT_SLEEP_MS
                    } else {
                        RECONNECT_MS
                    };
                    info!(
                        "link lost; keeping the monitor for {} s while reconnecting",
                        ms / 1000
                    );
                    grace_until = Some(Instant::now() + Duration::from_millis(ms));
                }
            }
            Ok((End::Suspended, _)) => {
                ctl.suspend_handled.store(true, Ordering::SeqCst);
                grace_until = Some(Instant::now() + Duration::from_millis(RECONNECT_SLEEP_MS));
            }
            Ok((End::Upgrade, o)) => {
                // After AUX_PROMOTE a session that connected over USB runs
                // on Wi-Fi: judge the switch by the link it was really on.
                upgrade_from = Some(o.as_ref().map_or(link_kind, |o| o.kind));
                old = o;
                upgrading = true;
            }
            Ok((End::Rejected, _)) => {
                desk = None;
                grace_until = None;
                std::thread::sleep(Duration::from_secs(5));
            }
            Err(e) => {
                error!("session failed: {e:#}");
                if desk.is_some() && grace_until.is_none() {
                    grace_until = Some(Instant::now() + Duration::from_millis(RECONNECT_MS));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        if !upgrading && grace_until.is_some() && desk.is_none() {
            grace_until = None;
        }
        ctl.monitor.store(desk.is_some(), Ordering::SeqCst);
        if a.once && !upgrading {
            break;
        }
    }
    drop(desk);
    Ok(())
}

/// How long not to look for a faster link after a switch found none.
const UPGRADE_BACKOFF: Duration = Duration::from_secs(60);

/// Faster links rank higher.
fn link_rank(kind: &str) -> u8 {
    match kind {
        "aoa" => 2,
        "adb" => 1,
        _ => 0,
    }
}

const RECONNECT_MS: u64 = inkwire_host::proto::RECONNECT_GRACE_MS;
const RECONNECT_SLEEP_MS: u64 = inkwire_host::proto::SLEEP_GRACE_MS;

/// Log a warning unless it's the same as the previous one (connection
/// attempts repeat every second).
fn warn_once(msg: &str) {
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    let mut last = LAST.lock().unwrap();
    if *last != msg {
        warn!("{msg}");
        *last = msg.to_string();
    }
}

/// Tablets that may be switched to accessory mode: paired in the tray (or
/// host.conf), plus `--serial` if given.
fn paired_serials(ctl: &Control, serial: Option<&str>) -> Vec<String> {
    let mut v = ctl.aoa_paired.lock().unwrap().clone();
    v.extend(serial.map(String::from));
    v
}

/// Keep the tray's list of Android devices that could be paired for
/// accessory mode up to date (every 2 s), and save new pairings.
fn watch_usb_candidates(ctl: Arc<Control>) {
    std::thread::Builder::new()
        .name("inkwire-usb".into())
        .spawn(move || {
            loop {
                let paired = ctl.aoa_paired.lock().unwrap().clone();
                let c: Vec<_> = inkwire_host::aoa::candidates()
                    .into_iter()
                    .filter(|c| !paired.contains(&c.serial))
                    .collect();
                *ctl.aoa_candidates.lock().unwrap() = c;
                std::thread::sleep(Duration::from_secs(2));
            }
        })
        .ok();
}

fn new_session_id() -> [u8; 16] {
    use std::io::Read;
    let mut id = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut id);
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_sets_flags_the_command_line_left_alone() {
        let conf = |k: &str| match k {
            "half" => Some(false),
            "cursor" => Some(true),
            "pyrowave" => Some(true),
            "tray" => Some(false),
            _ => None,
        };
        let mut a = Args::parse_from(["inkwire-host"]);
        apply_config_flags(&mut a, conf);
        assert!(a.no_half && a.cursor && !a.no_pyrowave && a.no_tray && !a.once);
        // On the command line, a flag wins over the file.
        let mut a = Args::parse_from(["inkwire-host", "--no-pyrowave"]);
        apply_config_flags(&mut a, conf);
        assert!(a.no_pyrowave);
        // Every on/off flag of Args is in the table (a new one must be
        // added there), named after its key.
        use clap::CommandFactory;
        let mut want: Vec<String> = Args::command()
            .get_arguments()
            .filter(|x| matches!(x.get_action(), clap::ArgAction::SetTrue) && !x.is_hide_set())
            .map(|x| x.get_id().to_string())
            .collect();
        let mut a = Args::parse_from(["inkwire-host"]);
        let mut have: Vec<String> = config_flags(&mut a)
            .into_iter()
            .map(|(k, _, neg)| {
                if neg {
                    format!("no_{k}")
                } else {
                    k.to_string()
                }
            })
            .collect();
        want.sort();
        have.sort();
        assert_eq!(want, have);
    }
}
