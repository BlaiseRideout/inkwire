//! Fake tablet for testing the host without Android: implements the device
//! side of the protocol, keeps a framebuffer, and can dump it as PNG.
//!
//!   inkwire-sim --size 2200x1440 --dump /tmp/fb.png
//!   inkwire-host --via tcp --addr 127.0.0.1

use anyhow::{Context, Result, bail};
use clap::Parser;
use inkwire_host::proto::{
    self, Buf, Configure, Cur, FrameAck, HelloDevice, Pen, TileHeader, codec, input_caps, msg,
    now_us,
};
use inkwire_host::pyrowave::{self, Planes};
use log::{debug, info, warn};
use std::io::{BufReader, BufWriter, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:47820")]
    listen: String,
    #[arg(long, default_value = "2200x1440")]
    size: String,
    #[arg(long, default_value = "90")]
    refresh: f64,
    /// Advertise no PyroWave support.
    #[arg(long)]
    no_pyrowave: bool,
    #[arg(long)]
    pyrowave_lib: Option<String>,
    /// Write the framebuffer here (PNG) on every FULL frame and at exit.
    #[arg(long)]
    dump: Option<String>,
    /// Exit after this many frames.
    #[arg(long)]
    frames: Option<u64>,
    /// Send a synthetic pen stroke after connecting.
    #[arg(long)]
    pen_test: bool,
    /// Accept this many connections in a row (to test reconnects).
    #[arg(long, default_value_t = 1)]
    connections: u32,
    /// Timed events per connection, e.g. "3:sleep,5:wake,8:mute,12:drop,15:end"
    /// (seconds after connect). mute = stop sending anything; drop = close without BYE;
    /// end = BYE 1 (user ended).
    #[arg(long, default_value = "")]
    script: String,
    /// Send PREFERENCES "prefer quality" after HELLO_DEVICE.
    #[arg(long)]
    prefer_quality: bool,
}

/// The simulated panel's actual refresh, reported in STATS.
static PANEL_MHZ: AtomicU32 = AtomicU32::new(0);
fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let a = Args::parse();
    let (w, h) = a.size.split_once('x').context("--size WxH")?;
    let (pw, ph): (u32, u32) = (w.parse()?, h.parse()?);

    let mut decoder = if a.no_pyrowave {
        None
    } else {
        match pyrowave::Device::open(a.pyrowave_lib.as_deref()) {
            Ok(d) => Some(pyrowave::Decoder::new(d)),
            Err(e) => {
                warn!("no PyroWave decoder: {e:#}");
                None
            }
        }
    };

    let listener = TcpListener::bind(&a.listen)?;
    info!("waiting for host on {}", a.listen);
    let mut fb: Vec<u8> = vec![];
    let (mut fw, mut fh) = (0u32, 0u32);
    let mut tile = 64u32;
    let mut dumping: Option<std::thread::JoinHandle<()>> = None;
    let mut last_session: Option<[u8; 16]> = None;
    for conn in 0..a.connections {
        let (sock, peer) = listener.accept()?;
        sock.set_nodelay(true)?;
        // Link timeout: the host pings every second.
        sock.set_read_timeout(Some(Duration::from_millis(proto::LINK_TIMEOUT_MS)))?;
        info!("host connected from {peer} (connection {})", conn + 1);
        let mut r = BufReader::with_capacity(1 << 20, sock.try_clone()?);
        let w = Arc::new(Mutex::new(BufWriter::new(sock.try_clone()?)));
        let muted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let send = |ty: u16, p: &[u8]| -> Result<()> {
            if muted.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            let mut w = w.lock().unwrap();
            proto::write_msg(&mut *w, ty, 0, p)?;
            w.flush()?;
            Ok(())
        };
        {
            let (w, sock, muted) = (w.clone(), sock.try_clone()?, muted.clone());
            let events: Vec<(f64, String)> = a
                .script
                .split(',')
                .filter_map(|e| e.split_once(':'))
                .filter_map(|(t, what)| Some((t.trim().parse().ok()?, what.trim().to_string())))
                .collect();
            std::thread::spawn(move || {
                let t0 = Instant::now();
                for (t, what) in events {
                    let dt = Duration::from_secs_f64(t).saturating_sub(t0.elapsed());
                    std::thread::sleep(dt);
                    info!("script: {what}");
                    let send = |ty: u16, p: &[u8]| {
                        let mut w = w.lock().unwrap();
                        let _ = proto::write_msg(&mut *w, ty, 0, p);
                        let _ = w.flush();
                    };
                    match what.as_str() {
                        "sleep" => send(msg::DEVICE_EVENT, &1u32.to_le_bytes()),
                        "wake" => send(msg::DEVICE_EVENT, &2u32.to_le_bytes()),
                        m if m.starts_with("modes") => {
                            // e.g. "modes60" -> DISPLAY_MODES [60000, 90000]: the user switched the tablet to 60 Hz
                            let first: u32 = m[5..].parse::<u32>().unwrap_or(60) * 1000;
                            let mut modes = vec![first];
                            modes.extend([90_000, 60_000].into_iter().filter(|r| *r != first));
                            let mut b = Buf::default();
                            b.u8(modes.len() as u8).bytes(&[0; 3]);
                            for r in &modes {
                                b.u32(*r);
                            }
                            send(msg::DISPLAY_MODES, &b.0);
                            // The panel switches with the user's setting; report its actual rate.
                            PANEL_MHZ.store(first, SeqCst);
                            send(
                                msg::STATS,
                                &proto::DeviceStats {
                                    refresh_mhz: first,
                                    ..Default::default()
                                }
                                .encode(),
                            );
                        }
                        "quality" => send(
                            msg::PREFERENCES,
                            &proto::encode_preferences(proto::preset::QUALITY, 0),
                        ),
                        "responsive" => send(
                            msg::PREFERENCES,
                            &proto::encode_preferences(proto::preset::RESPONSIVENESS, 0),
                        ),
                        "mute" => muted.store(true, std::sync::atomic::Ordering::SeqCst),
                        "drop" => {
                            let _ = sock.shutdown(std::net::Shutdown::Both);
                            return;
                        }
                        "end" => {
                            send(
                                msg::BYE,
                                &proto::encode_bye(proto::bye::USER, "ended on the tablet"),
                            );
                            let _ = sock.shutdown(std::net::Shutdown::Both);
                            return;
                        }
                        other => warn!("unknown script event {other}"),
                    }
                }
            });
        }

        let mut codecs = codec::TILE_RAW | codec::TILE_LZ4;
        if decoder.is_some() {
            codecs |= codec::PYROWAVE_420 | codec::PYROWAVE_444;
        }
        let hello = HelloDevice {
            major: proto::PROTO_MAJOR,
            minor: proto::PROTO_MINOR,
            panel_width: pw,
            panel_height: ph,
            physical_width_um: 243_000,
            physical_height_um: 159_000,
            codecs,
            input_caps: input_caps::TOUCH
                | input_caps::PEN
                | input_caps::PEN_PRESSURE
                | input_caps::PEN_TILT
                | input_caps::PEN_HOVER,
            max_touch_points: 10,
            pen_max_tilt_deg: 60,
            max_rx_kbps: 0,
            // Native (current) rate first, then the others the panel supports.
            refresh_mhz: {
                let native = (a.refresh * 1000.0) as u32;
                let mut v = vec![native];
                v.extend([90_000, 60_000].into_iter().filter(|r| *r != native));
                v
            },
            name: "inkwire-sim".into(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            wifi_addrs: vec![],
        };
        send(msg::HELLO_DEVICE, &hello.encode())?;
        if a.prefer_quality {
            send(
                msg::PREFERENCES,
                &proto::encode_preferences(proto::preset::QUALITY, 0),
            )?;
        }

        let mut frames = 0u64;
        let mut bytes = 0u64;
        let mut pyro_frames = 0u64;
        let mut stats_t = Instant::now();
        let mut lat_sum = 0u64;
        let mut cur_capture = 0u64;
        let mut pen_started = false;
        PANEL_MHZ.store((a.refresh * 1000.0) as u32, SeqCst);

        loop {
            let m = match proto::read_msg(&mut r) {
                Ok(m) => m,
                Err(e) => {
                    info!("host gone: {e:#}");
                    break;
                }
            };
            match m.ty {
                msg::HELLO_HOST => {
                    let mut c = Cur::new(&m.payload);
                    c.skip(8)?;
                    let name = c.string()?;
                    let _ver = c.string()?;
                    let sid: Option<[u8; 16]> = c.bytes(16).ok().map(|b| b.try_into().unwrap());
                    let same = sid.is_some() && sid == last_session;
                    info!(
                        "host: {name}, session {} ({})",
                        sid.map(|s| s
                            .iter()
                            .take(4)
                            .map(|b| format!("{b:02x}"))
                            .collect::<String>())
                            .unwrap_or_default(),
                        if same {
                            "same session: keeping framebuffer"
                        } else {
                            "new session"
                        }
                    );
                    last_session = sid;
                }
                msg::CONFIGURE => {
                    let cfg = Configure::decode(&m.payload)?;
                    tile = cfg.tile_size as u32;
                    info!(
                        "configure: {}x{} @ {:.2} Hz codecs {:#x} budget {} kbit/s",
                        cfg.width,
                        cfg.height,
                        cfg.refresh_mhz as f64 / 1000.0,
                        cfg.codecs,
                        cfg.link_budget_kbps
                    );
                    if (fw, fh) != (cfg.width, cfg.height) {
                        fw = cfg.width;
                        fh = cfg.height;
                        fb = vec![0; (fw * fh * 3) as usize];
                    }
                    let mut b = Buf::default();
                    b.u32(cfg.config_id).u32(0);
                    send(msg::CONFIGURE_ACK, &b.0)?;
                    // Report the panel's actual rate right away (the host follows it).
                    send(
                        msg::STATS,
                        &proto::DeviceStats {
                            refresh_mhz: PANEL_MHZ.load(SeqCst),
                            ..Default::default()
                        }
                        .encode(),
                    )?;
                    if a.pen_test && !pen_started {
                        pen_started = true;
                        let w2 = w.clone();
                        std::thread::spawn(move || pen_stroke(w2, fw, fh));
                    }
                }
                msg::PING => {
                    let mut c = Cur::new(&m.payload);
                    let seq = c.u32()?;
                    c.skip(4)?;
                    let host_us = c.u64()?;
                    let mut b = Buf::default();
                    b.u32(seq).u32(0).u64(host_us).u64(now_us());
                    send(msg::PONG, &b.0)?;
                }
                msg::FILL => {}
                msg::COPY => {
                    let mut c = Cur::new(&m.payload);
                    let (sx, sy, w, h) = (
                        c.u16()? as usize,
                        c.u16()? as usize,
                        c.u16()? as usize,
                        c.u16()? as usize,
                    );
                    let (dx, dy) = (c.u16()? as i16 as isize, c.u16()? as i16 as isize);
                    let (tx, ty) = (sx as isize + dx, sy as isize + dy);
                    if tx < 0
                        || ty < 0
                        || tx as usize + w > fw as usize
                        || ty as usize + h > fh as usize
                        || sx + w > fw as usize
                        || sy + h > fh as usize
                    {
                        bail!("COPY out of bounds");
                    }
                    let stride = fw as usize * 3;
                    let tmp: Vec<u8> = (sy..sy + h)
                        .flat_map(|y| fb[y * stride + sx * 3..][..w * 3].to_vec())
                        .collect();
                    for (i, row) in tmp.chunks(w * 3).enumerate() {
                        fb[(ty as usize + i) * stride + tx as usize * 3..][..w * 3]
                            .copy_from_slice(row);
                    }
                }
                msg::SET_REFRESH => {
                    let hz = Cur::new(&m.payload).u32()?;
                    // Informational: the panel keeps its mode.
                    info!(
                        "host streams at {:.2} Hz (panel stays at {:.2} Hz)",
                        hz as f64 / 1000.0,
                        PANEL_MHZ.load(SeqCst) as f64 / 1000.0
                    );
                }
                msg::HOST_STATS => {
                    let h = proto::HostStats::decode(&m.payload)?;
                    debug!("host stats: {h:?}");
                }
                msg::PREFERENCES => {
                    let p = m.payload.first().copied().unwrap_or(0);
                    info!(
                        "host: preset prefer {}",
                        if p == proto::preset::QUALITY {
                            "quality"
                        } else {
                            "responsiveness"
                        }
                    );
                }
                msg::FRAME_BEGIN => {
                    let mut c = Cur::new(&m.payload);
                    c.skip(8)?;
                    cur_capture = c.u64()?;
                }
                msg::TILE => {
                    let mut c = Cur::new(&m.payload);
                    let t = TileHeader::read(&mut c)?;
                    let data = c.rest();
                    bytes += data.len() as u64;
                    let raw = match t.encoding {
                        proto::ENC_RAW => data.to_vec(),
                        proto::ENC_LZ4 => lz4_flex::block::decompress(data, t.raw_len as usize)?,
                        e => bail!("unsupported tile encoding {e}"),
                    };
                    blit(
                        &mut fb, fw, t.x as u32, t.y as u32, t.w as u32, t.h as u32, &raw,
                    )?;
                }
                msg::PYROWAVE => {
                    let mut c = Cur::new(&m.payload);
                    let (x, y, pw, ph) = (
                        c.u16()? as u32,
                        c.u16()? as u32,
                        c.u16()? as u32,
                        c.u16()? as u32,
                    );
                    let chroma = c.u8()?;
                    c.skip(3)?;
                    let n = c.u32()?;
                    let mut packets = vec![];
                    for _ in 0..n {
                        let len = c.u32()? as usize;
                        packets.push(c.bytes(len)?);
                    }
                    bytes += packets.iter().map(|p| p.len() as u64).sum::<u64>();
                    pyro_frames += 1;
                    let dec = decoder
                        .as_mut()
                        .context("got PYROWAVE but have no decoder")?;
                    let mut planes = Planes::new(
                        pw as usize,
                        ph as usize,
                        if chroma == 1 {
                            pyrowave::CHROMA_444
                        } else {
                            pyrowave::CHROMA_420
                        },
                    );
                    dec.decode(&packets, &mut planes)?;
                    let mut rgb = vec![0u8; (pw * ph * 3) as usize];
                    pyrowave::planes_to_rgb(&planes, &mut rgb, pw as usize * 3);
                    // Write only the tiles in the mask; the rest keep their pixels.
                    let t = tile.max(1);
                    let (c0, r0, c1, r1) =
                        (x / t, y / t, (x + pw).div_ceil(t), (y + ph).div_ceil(t));
                    let mask = c.bytes((((c1 - c0) * (r1 - r0)) as usize).div_ceil(8))?;
                    let mut bit = 0usize;
                    for tr in r0..r1 {
                        for tc in c0..c1 {
                            if mask[bit / 8] & (1 << (bit % 8)) != 0 {
                                let (tx0, ty0) = ((tc * t).max(x), (tr * t).max(y));
                                let (tx1, ty1) =
                                    (((tc + 1) * t).min(x + pw), ((tr + 1) * t).min(y + ph));
                                let mut part =
                                    Vec::with_capacity(((tx1 - tx0) * (ty1 - ty0) * 3) as usize);
                                for yy in ty0..ty1 {
                                    let o = (((yy - y) * pw + (tx0 - x)) * 3) as usize;
                                    part.extend_from_slice(&rgb[o..o + ((tx1 - tx0) * 3) as usize]);
                                }
                                blit(&mut fb, fw, tx0, ty0, tx1 - tx0, ty1 - ty0, &part)?;
                            }
                            bit += 1;
                        }
                    }
                }
                msg::FRAME_END => {
                    let frame_id = Cur::new(&m.payload).u32()?;
                    let t = now_us();
                    lat_sum += t.saturating_sub(cur_capture); // same machine → same clock
                    send(
                        msg::FRAME_ACK,
                        &FrameAck {
                            frame_id,
                            received_us: t,
                            decoded_us: t,
                            presented_us: t,
                            ..Default::default()
                        }
                        .encode(),
                    )?;
                    frames += 1;
                    if stats_t.elapsed() >= Duration::from_secs(1) {
                        let s = stats_t.elapsed().as_secs_f64();
                        info!(
                            "{:.1} fps, {:.1} Mbit/s, capture→decoded {:.2} ms, pyro frames {}",
                            frames as f64 / s,
                            bytes as f64 * 8.0 / s / 1e6,
                            lat_sum as f64 / frames.max(1) as f64 / 1000.0,
                            pyro_frames
                        );
                        // PNG-encoding a full frame takes a few hundred ms: do it off
                        // the receive path so it doesn't show up as frame latency.
                        if let Some(p) = &a.dump
                            && dumping
                                .as_ref()
                                .is_none_or(|h: &std::thread::JoinHandle<()>| h.is_finished())
                        {
                            let (p, img) = (p.clone(), fb.clone());
                            dumping = Some(std::thread::spawn(move || {
                                if let Err(e) = dump(&p, &img, fw, fh) {
                                    log::warn!("dump: {e:#}");
                                }
                            }));
                        }
                        let st = proto::DeviceStats {
                            frames: frames as u32,
                            refresh_mhz: PANEL_MHZ.load(SeqCst),
                            frames_presented: frames as u32,
                            latency_mean_us: (lat_sum / frames.max(1)) as u32,
                            primary_rx_kbps: (bytes as f64 * 8.0 / s / 1000.0) as u32,
                            ..Default::default()
                        };
                        send(msg::STATS, &st.encode())?;
                        frames = 0;
                        bytes = 0;
                        pyro_frames = 0;
                        lat_sum = 0;
                        stats_t = Instant::now();
                    }
                    if let Some(max) = a.frames
                        && frame_id as u64 >= max
                    {
                        break;
                    }
                }
                msg::BYE => {
                    let mut c = Cur::new(&m.payload);
                    info!(
                        "host said bye: reason {} \"{}\"",
                        c.u32().unwrap_or(0),
                        c.string().unwrap_or_default()
                    );
                    break;
                }
                other => warn!("unexpected message 0x{other:04x}"),
            }
        }
    }
    if let Some(h) = dumping.take() {
        let _ = h.join();
    }
    if let Some(p) = &a.dump {
        dump(p, &fb, fw, fh)?;
        info!("framebuffer written to {p}");
    }
    Ok(())
}

fn blit(fb: &mut [u8], fw: u32, x: u32, y: u32, w: u32, h: u32, src: &[u8]) -> Result<()> {
    if src.len() != (w * h * 3) as usize
        || (x + w) * 3 > fw * 3
        || ((y + h) * fw * 3) as usize > fb.len()
    {
        bail!("update {x},{y} {w}x{h} out of bounds or wrong size");
    }
    for row in 0..h {
        let d = (((y + row) * fw + x) * 3) as usize;
        let s = (row * w * 3) as usize;
        fb[d..d + (w * 3) as usize].copy_from_slice(&src[s..s + (w * 3) as usize]);
    }
    Ok(())
}

fn dump(path: &str, fb: &[u8], w: u32, h: u32) -> Result<()> {
    let f = std::fs::File::create(path)?;
    let mut e = png::Encoder::new(std::io::BufWriter::new(f), w, h);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    e.write_header()?.write_image_data(fb)?;
    Ok(())
}

/// A diagonal pen stroke with rising pressure, hover before and after.
fn pen_stroke(w: Arc<Mutex<BufWriter<std::net::TcpStream>>>, fw: u32, fh: u32) {
    std::thread::sleep(Duration::from_millis(500));
    // Input messages carry a sequence number in `flags` (PROTOCOL.md §7).
    let seq = std::cell::Cell::new(0u16);
    let send = |p: Pen| {
        seq.set(seq.get().wrapping_add(1));
        let mut w = w.lock().unwrap();
        let _ = proto::write_msg(&mut *w, msg::PEN, seq.get(), &p.encode());
        let _ = w.flush();
    };
    let n = 120;
    for i in 0..=n + 20 {
        let t = i as f32 / n as f32;
        let touching = (10..=n).contains(&i);
        let buttons = proto::pen::IN_RANGE | if touching { proto::pen::TOUCHING } else { 0 };
        send(Pen {
            time_us: now_us(),
            tool: proto::pen::TOOL_PEN,
            buttons,
            x: fw as f32 * (0.2 + 0.6 * t.min(1.0)),
            y: fh as f32 * (0.2 + 0.6 * t.min(1.0)),
            pressure: if touching { t.min(1.0) } else { 0.0 },
            tilt_x_deg: 20.0,
            tilt_y_deg: -10.0,
            distance: if touching { 0.0 } else { 0.3 },
            rotation_deg: -1.0,
        });
        std::thread::sleep(Duration::from_millis(4));
    }
    send(Pen {
        time_us: now_us(),
        ..Default::default()
    });
    info!("pen test stroke sent");
}
