use anyhow::Result;
use clap::{Parser, ValueEnum};
use inkwire_host::gestures::parse_combo;
use inkwire_host::input::PanMode;
use inkwire_host::{session, transport};
use log::{error, info};
use std::time::Duration;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Via {
    Adb,
    Tcp,
}

/// Use an Android tablet as a display, pen tablet and touchscreen for Hyprland or Sway.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Transport to the tablet.
    #[arg(long, value_enum, default_value = "adb")]
    via: Via,
    /// adb device serial (when several are connected).
    #[arg(long)]
    serial: Option<String>,
    /// Address for --via tcp (host[:port]).
    #[arg(long)]
    addr: Option<String>,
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
    /// Path to libpyrowave-shared.so.
    #[arg(long)]
    pyrowave_lib: Option<String>,
    /// Use 4:2:0 chroma for PyroWave instead of 4:4:4.
    #[arg(long)]
    chroma420: bool,
    /// Don't create virtual input devices.
    #[arg(long)]
    no_input: bool,
    /// Max frames sent but not yet shown by the tablet.
    #[arg(long, default_value_t = 2)]
    max_in_flight: u32,
    /// Pass raw multitouch to apps instead of recognising gestures.
    #[arg(long)]
    raw_touch: bool,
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
    /// Exit after the first session instead of reconnecting.
    #[arg(long)]
    once: bool,
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s.split_once('x').ok_or("expected WxH")?;
    Ok((w.parse().map_err(|_| "bad width")?, h.parse().map_err(|_| "bad height")?))
}

fn parse_pos(s: &str) -> Result<(i32, i32), String> {
    let (x, y) = s.split_once(',').ok_or("expected X,Y")?;
    Ok((x.parse().map_err(|_| "bad x")?, y.parse().map_err(|_| "bad y")?))
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let a = Args::parse();
    inkwire_host::compositor::cleanup_on_signal();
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
        pyrowave_lib: a.pyrowave_lib.clone(),
        chroma444: !a.chroma420,
        no_input: a.no_input,
        max_in_flight: a.max_in_flight.max(1),
        gestures: !a.raw_touch,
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
    };
    loop {
        let link = match a.via {
            Via::Adb => transport::connect_adb(a.serial.as_deref(), a.port),
            Via::Tcp => transport::connect_tcp(a.addr.as_deref().unwrap_or("127.0.0.1")),
        };
        let r = link.and_then(|l| session::run(l, &opts));
        match &r {
            Ok(()) => info!("session ended"),
            Err(e) => error!("session failed: {e:#}"),
        }
        if a.once {
            return r;
        }
        std::thread::sleep(Duration::from_secs(2));
        info!("reconnecting…");
    }
}
