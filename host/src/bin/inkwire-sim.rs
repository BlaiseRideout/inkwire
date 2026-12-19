//! Fake tablet for testing the host without Android: implements the device
//! side of the protocol, Wi-Fi assist included (PROTOCOL.md §8), keeps a
//! framebuffer, and can dump it as PNG.
//!
//!   inkwire-sim --size 2200x1440 --dump /tmp/fb.png
//!   inkwire-host --via tcp --addr 127.0.0.1
//!
//! For measurements, `--csv` writes one line per frame, refinement and
//! second (see `Metrics`). The sim and host share CLOCK_MONOTONIC when they
//! run on the same machine, so the latencies in it are exact.

use anyhow::{Context, Result, bail};
use clap::Parser;
use inkwire_host::proto::{
    self, Buf, Configure, Cur, FrameAck, HelloDevice, Pen, RawMsg, TileHeader, codec, input_caps,
    msg, now_us,
};
use inkwire_host::pyrowave::{self, Planes};
use log::{debug, info, warn};
use std::collections::VecDeque;
use std::io::{BufReader, BufWriter, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{FromRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex, mpsc};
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
    /// Advertise no HALF_TILE support (§5.10).
    #[arg(long)]
    no_half: bool,
    /// Don't advertise TILE_ZSTD and TILE_GDIFF (dense packing).
    #[arg(long)]
    no_dense: bool,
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
    /// Send pen input continuously at this rate (Hz) for the whole session,
    /// over both links when Wi-Fi assist is up.
    #[arg(long)]
    pen_hz: Option<f64>,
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
    /// Wi-Fi addresses to report in HELLO_DEVICE (ip:port, repeatable). The
    /// host offers Wi-Fi assist only to a device that reports one.
    #[arg(long)]
    wifi_addr: Vec<String>,
    /// Ignore AUX_OFFER (Wi-Fi assist off on the tablet).
    #[arg(long)]
    no_aux: bool,
    /// Don't connect to the host after AUX_OFFER, as if the host's firewall
    /// dropped it; wait for the host to dial us instead (§8 step 2b).
    #[arg(long)]
    aux_blocked: bool,
    /// Also accept connections here (the tablet's Wi-Fi listener: the host
    /// dials it for the aux link when it can't be reached). Bound to
    /// --bind-dev if given.
    #[arg(long)]
    wifi_listen: Option<String>,
    /// Reach the host's aux port through this relay (host:port), which reads
    /// a "host:port\n" line and connects there (inkwire-linkemu --dynamic).
    #[arg(long)]
    aux_via: Option<String>,
    /// Connect to this host address for the aux stream instead of the ones
    /// in AUX_OFFER.
    #[arg(long)]
    aux_host: Option<String>,
    /// Bind the listening socket and the aux connection to this network
    /// interface (SO_BINDTODEVICE), e.g. wlan0, so traffic crosses the air.
    #[arg(long)]
    bind_dev: Option<String>,
    /// Write per-frame, per-refinement and per-second metrics here.
    #[arg(long)]
    csv: Option<String>,
    /// Drop late striped parts instead of showing them and reporting
    /// STRIPE_LATE (PROTOCOL.md §8.3), like a device without that support.
    #[arg(long)]
    no_late_stripes: bool,
    /// Drop a REFINE whole when a newer frame touched any of its cells, like
    /// a tablet from before partial refinement (PROTOCOL.md §8).
    #[arg(long)]
    whole_refines: bool,
}

/// The simulated panel's actual refresh, reported in STATS.
static PANEL_MHZ: AtomicU32 = AtomicU32::new(0);

type Writer = Arc<Mutex<BufWriter<TcpStream>>>;

/// Where the device sends: the primary stream, and the aux stream if up.
#[derive(Default)]
struct Links {
    primary: Option<Writer>,
    aux: Option<Writer>,
}

enum Ev {
    /// A new connection from the host (also while a session runs: the host
    /// switching links, PROTOCOL.md §1.1).
    Accepted(TcpStream),
    /// Stream id, message, and when the reader got it (us): decoding here
    /// runs behind the link, and a tablet stamps arrival (FRAME_ACK.received_us).
    Msg(u32, RawMsg, u64),
    Closed(u32, String),
    /// A new aux stream, AUX_HELLO already sent.
    AuxUp(u32, TcpStream),
    AuxFailed(String),
}

fn write(w: &Writer, ty: u16, flags: u16, p: &[u8]) -> Result<()> {
    let mut w = w.lock().unwrap();
    proto::write_msg(&mut *w, ty, flags, p)?;
    w.flush()?;
    Ok(())
}

fn spawn_reader(id: u32, s: TcpStream, tx: mpsc::Sender<Ev>) {
    std::thread::spawn(move || {
        let mut r = BufReader::with_capacity(1 << 20, s);
        loop {
            match proto::read_msg(&mut r) {
                Ok(m) => {
                    if tx.send(Ev::Msg(id, m, now_us())).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Ev::Closed(id, format!("{e:#}")));
                    return;
                }
            }
        }
    });
}

fn bind_dev(fd: RawFd, dev: &str) -> Result<()> {
    let r = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            dev.as_ptr().cast(),
            dev.len() as libc::socklen_t,
        )
    };
    if r != 0 {
        bail!("SO_BINDTODEVICE {dev}: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

fn sockaddr(addr: std::net::SocketAddrV4) -> libc::sockaddr_in {
    libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: addr.port().to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from(*addr.ip()).to_be(),
        },
        sin_zero: [0; 8],
    }
}

fn v4(a: &str) -> Result<std::net::SocketAddrV4> {
    use std::net::ToSocketAddrs;
    a.to_socket_addrs()?
        .find_map(|a| match a {
            std::net::SocketAddr::V4(v) => Some(v),
            _ => None,
        })
        .with_context(|| format!("no IPv4 address for {a}"))
}

/// A listening socket, optionally bound to a network interface.
fn listen(addr: &str, dev: Option<&str>) -> Result<TcpListener> {
    let Some(dev) = dev else {
        return Ok(TcpListener::bind(addr)?);
    };
    let sa = sockaddr(v4(addr)?);
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        let l = TcpListener::from_raw_fd(fd);
        let one: libc::c_int = 1;
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&one as *const libc::c_int).cast(),
            4,
        );
        bind_dev(fd, dev)?;
        if libc::bind(
            fd,
            (&sa as *const libc::sockaddr_in).cast(),
            size_of_val(&sa) as u32,
        ) != 0
            || libc::listen(fd, 8) != 0
        {
            bail!("listening on {addr}: {}", std::io::Error::last_os_error());
        }
        Ok(l)
    }
}

/// An outgoing connection, optionally bound to a network interface.
fn connect(addr: &str, dev: Option<&str>) -> Result<TcpStream> {
    let Some(dev) = dev else {
        return Ok(TcpStream::connect_timeout(
            &std::net::SocketAddr::V4(v4(addr)?),
            Duration::from_secs(3),
        )?);
    };
    let sa = sockaddr(v4(addr)?);
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        let s = TcpStream::from_raw_fd(fd);
        bind_dev(fd, dev)?;
        if libc::connect(
            fd,
            (&sa as *const libc::sockaddr_in).cast(),
            size_of_val(&sa) as u32,
        ) != 0
        {
            bail!("connecting to {addr}: {}", std::io::Error::last_os_error());
        }
        Ok(s)
    }
}

/// Per-cell bookkeeping for REFINE (PROTOCOL.md §8) and for measuring
/// quality: the frame that last touched each cell, and whether its pixels
/// are lossy (PyroWave, not refined since).
struct Cells {
    tile: u32,
    cols: u32,
    rows: u32,
    frame: Vec<u32>,
    lossy: Vec<bool>,
}

impl Cells {
    fn new(w: u32, h: u32, tile: u32) -> Cells {
        let (cols, rows) = (w.div_ceil(tile), h.div_ceil(tile));
        let n = (cols * rows) as usize;
        Cells {
            tile,
            cols,
            rows,
            frame: vec![0; n],
            lossy: vec![false; n],
        }
    }
    fn range(&self, x: u32, y: u32, w: u32, h: u32) -> impl Iterator<Item = usize> + '_ {
        let t = self.tile;
        let (c0, r0) = (x / t, y / t);
        let (c1, r1) = (
            (x + w).div_ceil(t).min(self.cols),
            (y + h).div_ceil(t).min(self.rows),
        );
        (r0..r1).flat_map(move |r| (c0..c1).map(move |c| (r * self.cols + c) as usize))
    }
    fn touch(&mut self, x: u32, y: u32, w: u32, h: u32, frame: u32, lossy: bool) {
        let ix: Vec<usize> = self.range(x, y, w, h).collect();
        for i in ix {
            self.frame[i] = frame;
            self.lossy[i] = lossy;
        }
    }
    fn lossy_count(&self) -> usize {
        self.lossy.iter().filter(|l| **l).count()
    }
}

/// Wrapping "a is at or before b".
fn at_or_before(a: u32, b: u32) -> bool {
    (b.wrapping_sub(a) as i32) >= 0
}

/// CSV lines:
///   frame,<id>,<capture_us>,<begin_us>,<end_us>,<bytes>,<pyro_bytes>,<stream>,
///         <aux_parts>,<aux_missing>,<present_us>,<aux_bytes>
///   stripe_late,<frame>,<recv_us>
///   refine,<base>,<recv_us>,<bytes>,<result>      result: applied|stale|config
///   late_stripe,<frame>,<recv_us>,<bytes>,<result> a late part shown like a refine
///   sec,<t_us>,<lossy_cells>,<aux_rx_bytes>,<primary_rx_bytes>,<stream>
///   event,<t_us>,<what>
struct Metrics(Option<BufWriter<std::fs::File>>);
impl Metrics {
    fn line(&mut self, s: std::fmt::Arguments) {
        if let Some(f) = &mut self.0 {
            let _ = f.write_fmt(s);
            let _ = f.write_all(b"\n");
        }
    }
    fn flush(&mut self) {
        if let Some(f) = &mut self.0 {
            let _ = f.flush();
        }
    }
}

struct Refine {
    base: u32,
    config: u32,
    hdr: TileHeader,
    data: Vec<u8>,
    recv_us: u64,
    /// A late striped part (§8.3) rather than a REFINE: reported with
    /// STRIPE_LATE.
    late: bool,
}

/// A frame whose primary part has been read, waiting for its striped part.
struct Pending {
    frame_id: u32,
    need: u32,
    deadline_us: u64,
    received_us: u64,
    capture_us: u64,
    begin_us: u64,
    bytes: u64,
    pyro: u64,
    stream: u32,
}

/// Applies a TILE payload; returns its data bytes.
fn apply_tile(fb: &mut Fb, cells: &mut Cells, frame: u32, payload: &[u8]) -> Result<u64> {
    let mut c = Cur::new(payload);
    let t = TileHeader::read(&mut c)?;
    let data = c.rest();
    let raw = decode_tile(&t, data)?;
    blit(fb, t.x as u32, t.y as u32, t.w as u32, t.h as u32, &raw)?;
    cells.touch(t.x as u32, t.y as u32, t.w as u32, t.h as u32, frame, false);
    Ok(data.len() as u64)
}

/// Applies a HALF_TILE payload (§5.10): upscales the half-res block into its
/// rectangle, which stays lossy until refined. Returns its data bytes.
fn apply_half(fb: &mut Fb, cells: &mut Cells, frame: u32, payload: &[u8]) -> Result<u64> {
    let mut c = Cur::new(payload);
    let h = inkwire_host::half::HalfHeader::read(&mut c)?;
    if !h.valid(fb.w, fb.h) {
        bail!("bad HALF_TILE {h:?}");
    }
    let data = c.rest();
    let t = TileHeader {
        x: 0,
        y: 0,
        w: h.sw,
        h: h.sh,
        encoding: h.encoding,
        format: h.format,
        raw_len: h.raw_len,
    };
    let half = decode_tile(&t, data)?;
    let px = inkwire_host::half::upscale(&h, &half);
    let r = h.rect();
    blit(fb, r.x, r.y, r.w, r.h, &px)?;
    cells.touch(r.x, r.y, r.w, r.h, frame, true);
    Ok(data.len() as u64)
}

/// Applies a PYROWAVE payload; returns its packet bytes.
fn apply_pyro(
    decoder: Option<&mut pyrowave::Decoder>,
    fb: &mut Fb,
    cells: &mut Cells,
    tile: u32,
    frame: u32,
    payload: &[u8],
) -> Result<u64> {
    let mut c = Cur::new(payload);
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
    let pb = packets.iter().map(|p| p.len() as u64).sum::<u64>();
    let dec = decoder.context("got PYROWAVE but have no decoder")?;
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
    let (c0, r0, c1, r1) = (x / t, y / t, (x + pw).div_ceil(t), (y + ph).div_ceil(t));
    let mask = c.bytes((((c1 - c0) * (r1 - r0)) as usize).div_ceil(8))?;
    let mut bit = 0usize;
    for tr in r0..r1 {
        for tc in c0..c1 {
            if mask[bit / 8] & (1 << (bit % 8)) != 0 {
                let (tx0, ty0) = ((tc * t).max(x), (tr * t).max(y));
                let (tx1, ty1) = (((tc + 1) * t).min(x + pw), ((tr + 1) * t).min(y + ph));
                let mut part = Vec::with_capacity(((tx1 - tx0) * (ty1 - ty0) * 3) as usize);
                for yy in ty0..ty1 {
                    let o = (((yy - y) * pw + (tx0 - x)) * 3) as usize;
                    part.extend_from_slice(&rgb[o..o + ((tx1 - tx0) * 3) as usize]);
                }
                blit(fb, tx0, ty0, tx1 - tx0, ty1 - ty0, &part)?;
                cells.touch(tx0, ty0, tx1 - tx0, ty1 - ty0, frame, true);
            }
            bit += 1;
        }
    }
    Ok(pb)
}

struct Fb {
    px: Vec<u8>,
    w: u32,
    h: u32,
}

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
    let mut metrics = Metrics(match &a.csv {
        Some(p) => Some(BufWriter::new(std::fs::File::create(p)?)),
        None => None,
    });

    // A loopback listener is the emulated USB link: never bound to Wi-Fi.
    let listen_dev = a
        .bind_dev
        .as_deref()
        .filter(|_| !v4(&a.listen).is_ok_and(|s| s.ip().is_loopback()));
    let listener = listen(&a.listen, listen_dev)?;
    info!(
        "waiting for host on {}{}",
        a.listen,
        listen_dev
            .map(|d| format!(" (bound to {d})"))
            .unwrap_or_default()
    );
    let mut fb = Fb {
        px: vec![],
        w: 0,
        h: 0,
    };
    let mut tile = 64u32;
    let mut cells = Cells::new(1, 1, 64);
    let mut dumping: Option<std::thread::JoinHandle<()>> = None;
    let mut last_session: Option<[u8; 16]> = None;
    let mut total_frames = 0u64;
    let (tx, rx) = mpsc::channel::<Ev>();
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                if tx.send(Ev::Accepted(s)).is_err() {
                    return;
                }
            }
        });
    }
    if let Some(wl) = &a.wifi_listen {
        let l2 = listen(wl, a.bind_dev.as_deref())?;
        info!("also accepting on {wl}");
        let tx = tx.clone();
        std::thread::spawn(move || {
            for s in l2.incoming().flatten() {
                if tx.send(Ev::Accepted(s)).is_err() {
                    return;
                }
            }
        });
    }
    // Stream ids: one per connection (primary or aux), never reused.
    let mut next_id = 0u32;
    let mut sessions = 0u32;
    while sessions < a.connections {
        let sock = loop {
            match rx.recv()? {
                Ev::Accepted(s) => break s,
                _ => continue, // leftovers of the previous session
            }
        };
        sessions += 1;
        sock.set_nodelay(true)?;
        info!(
            "host connected from {} (connection {sessions})",
            sock.peer_addr()?
        );
        metrics.line(format_args!("event,{},connect", now_us()));
        let mut primary_id = next_id;
        next_id += 1;
        let mut aux_id: Option<u32> = None;
        // Token of the last AUX_OFFER: the host may dial us with it (§8 2b).
        let mut offered_token: Option<[u8; 16]> = None;
        // Every open stream of this session, to answer PINGs on each.
        let mut streams: std::collections::HashMap<u32, Writer> = Default::default();
        spawn_reader(primary_id, sock.try_clone()?, tx.clone());
        let first: Writer = Arc::new(Mutex::new(BufWriter::new(sock.try_clone()?)));
        streams.insert(primary_id, first.clone());
        let links = Arc::new(Mutex::new(Links {
            primary: Some(first),
            aux: None,
        }));
        let muted = Arc::new(AtomicBool::new(false));
        let send_f = |ty: u16, flags: u16, p: &[u8]| -> Result<()> {
            if muted.load(SeqCst) {
                return Ok(());
            }
            let w = links.lock().unwrap().primary.clone();
            match w {
                Some(w) => write(&w, ty, flags, p),
                None => Ok(()),
            }
        };
        let send = |ty: u16, p: &[u8]| send_f(ty, 0, p);
        // STRIPE_LATE (§8.3): what became of a late striped part.
        let report_late = |reports: Vec<(u32, bool)>| -> Result<()> {
            for (frame, applied) in reports {
                let mut b = proto::Buf::default();
                b.u32(frame).u8(applied as u8).u8(0).u8(0).u8(0);
                send_f(msg::STRIPE_LATE, 0, &b.0)?;
            }
            Ok(())
        };
        spawn_script(&a.script, links.clone(), sock.try_clone()?, muted.clone());

        let mut codecs = codec::TILE_RAW | codec::TILE_LZ4;
        if !a.no_half {
            codecs |= codec::TILE_HALF;
        }
        if !a.no_dense {
            codecs |= codec::TILE_ZSTD | codec::TILE_GDIFF;
        }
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
            wifi_addrs: a.wifi_addr.clone(),
        };
        let greet = |w: &Writer| -> Result<()> {
            write(w, msg::HELLO_DEVICE, 0, &hello.encode())?;
            if a.prefer_quality {
                write(
                    w,
                    msg::PREFERENCES,
                    0,
                    &proto::encode_preferences(proto::preset::QUALITY, 0),
                )?;
            }
            Ok(())
        };
        greet(&streams[&primary_id])?;

        let mut frames = 0u64;
        let mut bytes = 0u64;
        let mut aux_bytes = 0u64;
        let mut pyro_frames = 0u64;
        let mut stats_t = Instant::now();
        let mut lat_sum = 0u64;
        let mut cur_capture = 0u64;
        let mut cur_frame = 0u32;
        let mut cur_begin = 0u64;
        let mut cur_bytes = 0u64;
        let mut cur_pyro = 0u64;
        let mut last_read = 0u32;
        let mut config_id = 0u32;
        let mut pen_started = false;
        let mut waiting: VecDeque<Refine> = VecDeque::new();
        // Striping (§8.3): STRIPEs by frame id, the frame waiting for its
        // striped part, and primary messages held back meanwhile.
        let mut stripes: std::collections::HashMap<u32, Vec<(u16, Vec<u8>, u64)>> =
            Default::default();
        let mut pending: Option<Pending> = None;
        let mut held: VecDeque<(u32, RawMsg, u64)> = VecDeque::new();
        let mut presented: Option<u32> = None;
        let (mut cur_aux_n, mut cur_aux_wait) = (0u32, 0u32);
        let (mut striped_frames, mut stripe_missing, mut stripe_late) = (0u64, 0u64, 0u64);
        // Primary died with an aux stream up: wait this long for AUX_PROMOTE.
        let mut promote_deadline: Option<Instant> = None;
        let mut last_rx = Instant::now();
        PANEL_MHZ.store((a.refresh * 1000.0) as u32, SeqCst);

        'conn: loop {
            if let Some(p) = &pending {
                let got = stripes.get(&p.frame_id).map_or(0, |v| v.len() as u32);
                let now = now_us();
                if got >= p.need || now >= p.deadline_us {
                    let p = pending.take().unwrap();
                    let parts = stripes.remove(&p.frame_id).unwrap_or_default();
                    let mut aux_b = 0u64;
                    let mut done = 0u64;
                    for (ty, body, at) in &parts {
                        done = done.max(*at);
                        aux_b += match *ty {
                            msg::TILE => apply_tile(&mut fb, &mut cells, p.frame_id, body)?,
                            msg::HALF_TILE => apply_half(&mut fb, &mut cells, p.frame_id, body)?,
                            msg::PYROWAVE => apply_pyro(
                                decoder.as_mut(),
                                &mut fb,
                                &mut cells,
                                tile,
                                p.frame_id,
                                body,
                            )?,
                            other => bail!("STRIPE carries message 0x{other:04x}"),
                        };
                    }
                    // Anything still filed under this or older frames is late.
                    stripes.retain(|f, v| {
                        let old = at_or_before(*f, p.frame_id);
                        if old {
                            stripe_late += v.len() as u64;
                        }
                        !old
                    });
                    let missing = p.need.saturating_sub(parts.len() as u32);
                    if p.need > 0 {
                        striped_frames += 1;
                        stripe_missing += missing as u64;
                    }
                    let t = now_us();
                    last_read = p.frame_id;
                    presented = Some(p.frame_id);
                    lat_sum += t.saturating_sub(p.capture_us); // same machine → same clock
                    metrics.line(format_args!(
                        "frame,{},{},{},{},{},{},{},{},{missing},{t},{aux_b}",
                        p.frame_id,
                        p.capture_us,
                        p.begin_us,
                        p.received_us,
                        p.bytes,
                        p.pyro,
                        p.stream,
                        p.need
                    ));
                    let reports_late = missing > 0 && !a.no_late_stripes;
                    send_f(
                        msg::FRAME_ACK,
                        reports_late as u16,
                        &FrameAck {
                            frame_id: p.frame_id,
                            aux_missing: missing,
                            received_us: p.received_us,
                            decoded_us: t,
                            presented_us: t,
                            aux_done_us: if p.need > 0 && missing == 0 { done } else { 0 },
                        }
                        .encode(),
                    )?;
                    // Refinement that was waiting for this frame.
                    report_late(apply_refines(
                        &mut waiting,
                        last_read,
                        config_id,
                        &mut fb,
                        &mut cells,
                        &mut metrics,
                        !a.whole_refines,
                    )?)?;
                    frames += 1;
                    total_frames += 1;
                    if let Some(max) = a.frames
                        && total_frames >= max
                    {
                        break 'conn;
                    }
                }
            }
            let timeout = match &pending {
                Some(p) => Duration::from_micros(p.deadline_us.saturating_sub(now_us()).max(100)),
                None => Duration::from_millis(200),
            };
            let ev = if pending.is_none()
                && let Some((id, m, at)) = held.pop_front()
            {
                Ev::Msg(id, m, at)
            } else {
                match rx.recv_timeout(timeout.min(Duration::from_millis(200))) {
                    Ok(ev) => ev,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(t) = promote_deadline
                            && Instant::now() >= t
                        {
                            info!("primary lost and no AUX_PROMOTE came; link lost");
                            break 'conn;
                        }
                        if last_rx.elapsed() > Duration::from_millis(proto::LINK_TIMEOUT_MS) {
                            info!("host silent for 3 s; link lost");
                            break 'conn;
                        }
                        continue;
                    }
                    Err(_) => break 'conn,
                }
            };
            let (id, m, arrived) = match ev {
                Ev::Accepted(s) => {
                    // The host is moving the session to another link; the
                    // new stream becomes the primary at its HELLO_HOST.
                    let id = next_id;
                    next_id += 1;
                    info!(
                        "second connection from {:?} (a link switch?)",
                        s.peer_addr()
                    );
                    metrics.line(format_args!("event,{},accept_second", now_us()));
                    let _ = s.set_nodelay(true);
                    spawn_reader(id, s.try_clone()?, tx.clone());
                    let w: Writer = Arc::new(Mutex::new(BufWriter::new(s)));
                    greet(&w)?;
                    streams.insert(id, w);
                    continue;
                }
                Ev::Msg(id, m, at) => (id, m, at),
                Ev::Closed(id, why) => {
                    streams.remove(&id);
                    if id == primary_id {
                        if aux_id.is_some() {
                            info!("primary stream closed ({why}); waiting for AUX_PROMOTE");
                            metrics.line(format_args!("event,{},primary_closed", now_us()));
                            links.lock().unwrap().primary = None;
                            promote_deadline = Some(
                                Instant::now() + Duration::from_millis(proto::LINK_TIMEOUT_MS),
                            );
                            continue;
                        }
                        info!("host gone: {why}");
                        break 'conn;
                    }
                    if Some(id) == aux_id {
                        info!("aux stream closed: {why}");
                        metrics.line(format_args!("event,{},aux_closed", now_us()));
                        aux_id = None;
                        links.lock().unwrap().aux = None;
                        if promote_deadline.is_some() {
                            info!("both links lost");
                            break 'conn;
                        }
                    }
                    continue;
                }
                Ev::AuxUp(id, s) => {
                    info!("Wi-Fi assist stream up");
                    metrics.line(format_args!("event,{},aux_up", now_us()));
                    spawn_reader(id, s.try_clone()?, tx.clone());
                    aux_id = Some(id);
                    let w: Writer = Arc::new(Mutex::new(BufWriter::new(s)));
                    streams.insert(id, w.clone());
                    links.lock().unwrap().aux = Some(w);
                    continue;
                }
                Ev::AuxFailed(e) => {
                    warn!("Wi-Fi assist: {e}");
                    continue;
                }
            };
            last_rx = Instant::now();
            let rx_us = arrived;
            // PINGs are answered on the stream they came on, whatever it is.
            if m.ty == msg::PING {
                if let Some(w) = streams.get(&id) {
                    let _ = write(w, msg::PONG, 0, &pong(&m.payload)?);
                }
                continue;
            }
            let on_aux = Some(id) == aux_id;
            if !on_aux && id != primary_id {
                match m.ty {
                    msg::HELLO_HOST => {
                        // Same session on a new link: switch to it; the old
                        // primary gets BYE 5 or just closes.
                        info!("switching to the new stream");
                        metrics.line(format_args!("event,{},switched", now_us()));
                        primary_id = id;
                        links.lock().unwrap().primary = streams.get(&id).cloned();
                        promote_deadline = None;
                    }
                    msg::AUX_HELLO => {
                        // The host dialled us for the aux link (§8 step 2b).
                        let ok = aux_id.is_none()
                            && !a.no_aux
                            && offered_token.is_some_and(|t| m.payload.get(..16) == Some(&t[..]));
                        let Some(w) = streams.get(&id).cloned().filter(|_| ok) else {
                            warn!("unexpected AUX_HELLO; closing that stream");
                            streams.remove(&id);
                            continue;
                        };
                        write(&w, msg::AUX_HELLO, 0, &m.payload[..16])?;
                        info!("Wi-Fi assist stream up (the host dialled us)");
                        metrics.line(format_args!("event,{},aux_up_dialled", now_us()));
                        aux_id = Some(id);
                        links.lock().unwrap().aux = Some(w);
                        continue;
                    }
                    msg::BYE => {
                        debug!("old stream said bye");
                        streams.remove(&id);
                        continue;
                    }
                    _ => continue, // FILL, or an old primary
                }
            }
            if on_aux {
                aux_bytes += m.payload.len() as u64;
                match m.ty {
                    msg::FILL => {}
                    msg::STRIPE => {
                        let mut c = Cur::new(&m.payload);
                        let frame = c.u32()?;
                        let config = c.u32()?;
                        let inner = proto::read_msg(&mut c.rest())?;
                        let shown = presented.is_some_and(|p| at_or_before(frame, p));
                        if config == config_id
                            && shown
                            && !a.no_late_stripes
                            && inner.ty == msg::TILE
                        {
                            // Late lossless part: shown like a refinement
                            // based on its frame, if nothing newer touched it.
                            stripe_late += 1;
                            let mut c = Cur::new(&inner.payload);
                            let hdr = TileHeader::read(&mut c)?;
                            waiting.push_back(Refine {
                                base: frame,
                                config,
                                hdr,
                                data: c.rest().to_vec(),
                                recv_us: rx_us,
                                late: true,
                            });
                            report_late(apply_refines(
                                &mut waiting,
                                last_read,
                                config_id,
                                &mut fb,
                                &mut cells,
                                &mut metrics,
                                !a.whole_refines,
                            )?)?;
                        } else if config != config_id || shown {
                            stripe_late += 1;
                            metrics.line(format_args!("stripe_late,{frame},{rx_us}"));
                            if config == config_id && !a.no_late_stripes {
                                report_late(vec![(frame, false)])?;
                            }
                        } else {
                            stripes.entry(frame).or_default().push((
                                inner.ty,
                                inner.payload,
                                rx_us,
                            ));
                        }
                    }
                    msg::REFINE => {
                        let mut c = Cur::new(&m.payload);
                        let base = c.u32()?;
                        let config = c.u32()?;
                        let hdr = TileHeader::read(&mut c)?;
                        waiting.push_back(Refine {
                            base,
                            config,
                            hdr,
                            data: c.rest().to_vec(),
                            recv_us: rx_us,
                            late: false,
                        });
                        report_late(apply_refines(
                            &mut waiting,
                            last_read,
                            config_id,
                            &mut fb,
                            &mut cells,
                            &mut metrics,
                            !a.whole_refines,
                        )?)?;
                    }
                    msg::AUX_PROMOTE => {
                        info!("AUX_PROMOTE: Wi-Fi is the primary now");
                        metrics.line(format_args!("event,{},promoted", now_us()));
                        let mut l = links.lock().unwrap();
                        l.primary = l.aux.take();
                        primary_id = id;
                        aux_id = None;
                        promote_deadline = None;
                    }
                    other => warn!("unexpected message 0x{other:04x} on the aux stream"),
                }
                continue;
            }
            if pending.is_some() {
                held.push_back((id, m, rx_us));
                continue;
            }
            bytes += m.payload.len() as u64;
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
                    config_id = cfg.config_id;
                    info!(
                        "configure: {}x{} @ {:.2} Hz codecs {:#x} budget {} kbit/s",
                        cfg.width,
                        cfg.height,
                        cfg.refresh_mhz as f64 / 1000.0,
                        cfg.codecs,
                        cfg.link_budget_kbps
                    );
                    if (fb.w, fb.h) != (cfg.width, cfg.height) || cells.tile != tile {
                        fb.w = cfg.width;
                        fb.h = cfg.height;
                        fb.px = vec![0; (fb.w * fb.h * 3) as usize];
                        cells = Cells::new(fb.w, fb.h, tile);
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
                    if (a.pen_test || a.pen_hz.is_some()) && !pen_started {
                        pen_started = true;
                        let (l, fw, fh) = (links.clone(), fb.w, fb.h);
                        let hz = a.pen_hz;
                        std::thread::spawn(move || pen_input(l, fw, fh, hz));
                    }
                }
                msg::FILL => {}
                msg::AUX_OFFER => {
                    if a.no_aux || aux_id.is_some() {
                        continue;
                    }
                    let mut c = Cur::new(&m.payload);
                    let port = c.u16()?;
                    c.skip(2)?;
                    let token: [u8; 16] = c.bytes(16)?.try_into().unwrap();
                    let addrs = c.string()?;
                    offered_token = Some(token);
                    if a.aux_blocked {
                        debug!("AUX_OFFER: {addrs} port {port}; not connecting (--aux-blocked)");
                        continue;
                    }
                    let host = a
                        .aux_host
                        .clone()
                        .or_else(|| addrs.split(',').next().map(str::to_string))
                        .unwrap_or_default();
                    let id = next_id;
                    next_id += 1;
                    let (via, dev, tx) = (a.aux_via.clone(), a.bind_dev.clone(), tx.clone());
                    debug!("AUX_OFFER: {addrs} port {port}");
                    std::thread::spawn(move || {
                        let target = format!("{host}:{port}");
                        let r = (|| -> Result<TcpStream> {
                            let mut s = match &via {
                                Some(v) => {
                                    let mut s = connect(v, dev.as_deref())?;
                                    s.write_all(format!("{target}\n").as_bytes())?;
                                    s
                                }
                                None => connect(&target, dev.as_deref())?,
                            };
                            s.set_nodelay(true)?;
                            proto::write_msg(&mut s, msg::AUX_HELLO, 0, &token)?;
                            Ok(s)
                        })();
                        let _ = tx.send(match r {
                            Ok(s) => Ev::AuxUp(id, s),
                            Err(e) => Ev::AuxFailed(format!("{target}: {e:#}")),
                        });
                    });
                }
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
                    let fw = fb.w as usize;
                    if tx < 0
                        || ty < 0
                        || tx as usize + w > fw
                        || ty as usize + h > fb.h as usize
                        || sx + w > fw
                        || sy + h > fb.h as usize
                    {
                        bail!("COPY out of bounds");
                    }
                    let stride = fw * 3;
                    let tmp: Vec<u8> = (sy..sy + h)
                        .flat_map(|y| fb.px[y * stride + sx * 3..][..w * 3].to_vec())
                        .collect();
                    for (i, row) in tmp.chunks(w * 3).enumerate() {
                        fb.px[(ty as usize + i) * stride + tx as usize * 3..][..w * 3]
                            .copy_from_slice(row);
                    }
                    // The destination inherits lossiness from its source.
                    let lossy = cells
                        .range(sx as u32, sy as u32, w as u32, h as u32)
                        .any(|i| cells.lossy[i]);
                    cells.touch(tx as u32, ty as u32, w as u32, h as u32, cur_frame, lossy);
                }
                msg::SET_REFRESH => {
                    let hz = Cur::new(&m.payload).u32()?;
                    // Informational: the panel keeps its mode.
                    info!(
                        "host streams at {:.2} Hz (panel stays at {:.2} Hz)",
                        hz as f64 / 1000.0,
                        PANEL_MHZ.load(SeqCst) as f64 / 1000.0
                    );
                    metrics.line(format_args!("event,{},refresh_{}", now_us(), hz));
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
                    cur_frame = c.u32()?;
                    c.skip(4)?;
                    cur_capture = c.u64()?;
                    c.skip(4)?; // num_updates
                    cur_aux_n = c.u32().unwrap_or(0);
                    cur_aux_wait = c.u32().unwrap_or(0);
                    cur_begin = rx_us;
                    cur_bytes = 0;
                    cur_pyro = 0;
                }
                msg::TILE => {
                    cur_bytes += apply_tile(&mut fb, &mut cells, cur_frame, &m.payload)?;
                }
                msg::HALF_TILE => {
                    cur_bytes += apply_half(&mut fb, &mut cells, cur_frame, &m.payload)?;
                }
                msg::PYROWAVE => {
                    let n = apply_pyro(
                        decoder.as_mut(),
                        &mut fb,
                        &mut cells,
                        tile,
                        cur_frame,
                        &m.payload,
                    )?;
                    cur_bytes += n;
                    cur_pyro += n;
                    pyro_frames += 1;
                }
                msg::FRAME_END => {
                    // Shown once its striped part (§8.3) is in, or at the deadline.
                    let frame_id = Cur::new(&m.payload).u32()?;
                    let t = now_us();
                    pending = Some(Pending {
                        frame_id,
                        need: cur_aux_n,
                        deadline_us: t + cur_aux_wait as u64,
                        received_us: rx_us,
                        capture_us: cur_capture,
                        begin_us: cur_begin,
                        bytes: cur_bytes,
                        pyro: cur_pyro,
                        stream: id,
                    });
                }
                msg::BYE => {
                    let mut c = Cur::new(&m.payload);
                    info!(
                        "host said bye: reason {} \"{}\"",
                        c.u32().unwrap_or(0),
                        c.string().unwrap_or_default()
                    );
                    break 'conn;
                }
                other => warn!("unexpected message 0x{other:04x}"),
            }
            if stats_t.elapsed() >= Duration::from_secs(1) {
                let s = stats_t.elapsed().as_secs_f64();
                let lossy = cells.lossy_count();
                info!(
                    "{:.1} fps, {:.1} Mbit/s (+{:.1} Wi-Fi assist), capture→decoded {:.2} ms, pyro frames {}, lossy cells {}",
                    frames as f64 / s,
                    bytes as f64 * 8.0 / s / 1e6,
                    aux_bytes as f64 * 8.0 / s / 1e6,
                    lat_sum as f64 / frames.max(1) as f64 / 1000.0,
                    pyro_frames,
                    lossy
                );
                if striped_frames > 0 || stripe_late > 0 {
                    info!(
                        "striped frames {striped_frames}, parts missed {stripe_missing}, late parts dropped {stripe_late}"
                    );
                    striped_frames = 0;
                    stripe_missing = 0;
                    stripe_late = 0;
                }
                metrics.line(format_args!(
                    "sec,{},{lossy},{aux_bytes},{bytes},{primary_id}",
                    now_us()
                ));
                metrics.flush();
                // PNG-encoding a full frame takes a few hundred ms: do it off
                // the receive path so it doesn't show up as frame latency.
                if let Some(p) = &a.dump
                    && dumping
                        .as_ref()
                        .is_none_or(|h: &std::thread::JoinHandle<()>| h.is_finished())
                {
                    let (p, img, w, h) = (p.clone(), fb.px.clone(), fb.w, fb.h);
                    dumping = Some(std::thread::spawn(move || {
                        if let Err(e) = dump(&p, &img, w, h) {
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
                aux_bytes = 0;
                pyro_frames = 0;
                lat_sum = 0;
                stats_t = Instant::now();
            }
        }
        metrics.line(format_args!("event,{},disconnect", now_us()));
        metrics.flush();
        // Close everything of this connection (readers end on their own).
        let _ = sock.shutdown(std::net::Shutdown::Both);
        let mut l = links.lock().unwrap();
        l.primary = None;
        l.aux = None;
        for w in streams.values() {
            let _ = w
                .lock()
                .unwrap()
                .get_ref()
                .shutdown(std::net::Shutdown::Both);
        }
        if a.frames.is_some_and(|max| total_frames >= max) {
            break;
        }
    }
    if let Some(h) = dumping.take() {
        let _ = h.join();
    }
    if let Some(p) = &a.dump {
        dump(p, &fb.px, fb.w, fb.h)?;
        info!("framebuffer written to {p}");
    }
    metrics.flush();
    Ok(())
}

fn pong(ping: &[u8]) -> Result<Vec<u8>> {
    let mut c = Cur::new(ping);
    let seq = c.u32()?;
    c.skip(4)?;
    let host_us = c.u64()?;
    let mut b = Buf::default();
    b.u32(seq).u32(0).u64(host_us).u64(now_us());
    Ok(b.0)
}

fn decode_tile(t: &TileHeader, data: &[u8]) -> Result<Vec<u8>> {
    inkwire_host::pack::unpack(t.encoding, t.format, data, t.raw_len as usize)
}

/// Apply (or drop) queued refinement whose base frame has been read
/// (PROTOCOL.md §8). Returns what became of late striped parts among them:
/// (frame, applied), for STRIPE_LATE.
fn apply_refines(
    q: &mut VecDeque<Refine>,
    last_read: u32,
    config_id: u32,
    fb: &mut Fb,
    cells: &mut Cells,
    m: &mut Metrics,
    partial: bool,
) -> Result<Vec<(u32, bool)>> {
    let mut keep = VecDeque::new();
    let mut reports = vec![];
    while let Some(r) = q.pop_front() {
        if r.config != config_id {
            if r.late {
                reports.push((r.base, false));
            }
            m.line(format_args!(
                "refine,{},{},{},config",
                r.base,
                r.recv_us,
                r.data.len()
            ));
            continue;
        }
        if !at_or_before(r.base, last_read) {
            keep.push_back(r);
            continue;
        }
        let (x, y, w, h) = (
            r.hdr.x as u32,
            r.hdr.y as u32,
            r.hdr.w as u32,
            r.hdr.h as u32,
        );
        let fresh = cells
            .range(x, y, w, h)
            .all(|i| at_or_before(cells.frame[i], r.base));
        let what = if fresh {
            let raw = decode_tile(&r.hdr, &r.data)?;
            blit(fb, x, y, w, h, &raw)?;
            for i in cells.range(x, y, w, h).collect::<Vec<_>>() {
                cells.lossy[i] = false;
            }
            "applied"
        } else if partial && !r.late {
            // A newer frame touched some of its cells: apply it to the
            // others (§8), as the tablet does.
            let raw = decode_tile(&r.hdr, &r.data)?;
            let t = cells.tile;
            let mut any = false;
            for i in cells.range(x, y, w, h).collect::<Vec<_>>() {
                if !at_or_before(cells.frame[i], r.base) {
                    continue;
                }
                let (cx, cy) = (i as u32 % cells.cols * t, i as u32 / cells.cols * t);
                let (x0, y0) = (x.max(cx), y.max(cy));
                let (x1, y1) = ((x + w).min(cx + t), (y + h).min(cy + t));
                let mut sub = Vec::with_capacity(((x1 - x0) * (y1 - y0) * 3) as usize);
                for yy in y0..y1 {
                    let s = (((yy - y) * w + (x0 - x)) * 3) as usize;
                    sub.extend_from_slice(&raw[s..s + ((x1 - x0) * 3) as usize]);
                }
                blit(fb, x0, y0, x1 - x0, y1 - y0, &sub)?;
                cells.lossy[i] = false;
                any = true;
            }
            if any { "partial" } else { "stale" }
        } else {
            "stale"
        };
        if r.late {
            reports.push((r.base, fresh));
        }
        m.line(format_args!(
            "{},{},{},{},{what}",
            if r.late { "late_stripe" } else { "refine" },
            r.base,
            r.recv_us,
            r.data.len()
        ));
    }
    *q = keep;
    Ok(reports)
}

fn blit(fb: &mut Fb, x: u32, y: u32, w: u32, h: u32, src: &[u8]) -> Result<()> {
    let fw = fb.w;
    if src.len() != (w * h * 3) as usize
        || (x + w) * 3 > fw * 3
        || ((y + h) * fw * 3) as usize > fb.px.len()
    {
        bail!("update {x},{y} {w}x{h} out of bounds or wrong size");
    }
    for row in 0..h {
        let d = (((y + row) * fw + x) * 3) as usize;
        let s = (row * w * 3) as usize;
        fb.px[d..d + (w * 3) as usize].copy_from_slice(&src[s..s + (w * 3) as usize]);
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

fn spawn_script(script: &str, links: Arc<Mutex<Links>>, sock: TcpStream, muted: Arc<AtomicBool>) {
    let events: Vec<(f64, String)> = script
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
                let w = links.lock().unwrap().primary.clone();
                if let Some(w) = w {
                    let _ = write(&w, ty, 0, p);
                }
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
                "mute" => muted.store(true, SeqCst),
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

/// Pen input: one diagonal stroke (`hz` None), or strokes back and forth at
/// `hz` until the session ends. Like the app, each message goes over Wi-Fi
/// assist first (when up), then the primary, with the same sequence number
/// in `flags` (PROTOCOL.md §7), so the host can take whichever arrives first.
fn pen_input(links: Arc<Mutex<Links>>, fw: u32, fh: u32, hz: Option<f64>) {
    std::thread::sleep(Duration::from_millis(500));
    static SEQ: AtomicU16 = AtomicU16::new(0);
    let send = |p: Pen| -> bool {
        let seq = SEQ.fetch_add(1, SeqCst).wrapping_add(1);
        let (pri, aux) = {
            let l = links.lock().unwrap();
            (l.primary.clone(), l.aux.clone())
        };
        let body = p.encode();
        if let Some(w) = aux {
            let _ = write(&w, msg::PEN, seq, &body);
        }
        match pri {
            Some(w) => write(&w, msg::PEN, seq, &body).is_ok(),
            // Between a lost primary and AUX_PROMOTE: keep going.
            None => true,
        }
    };
    let n = 120;
    let period = Duration::from_secs_f64(1.0 / hz.unwrap_or(250.0));
    let mut next = Instant::now();
    let mut stroke = 0u32;
    loop {
        for i in 0..=n + 20 {
            let t = i as f32 / n as f32;
            let t = if stroke % 2 == 1 {
                1.0 - t.min(1.0)
            } else {
                t.min(1.0)
            };
            let touching = (10..=n).contains(&i);
            let buttons = proto::pen::IN_RANGE | if touching { proto::pen::TOUCHING } else { 0 };
            let ok = send(Pen {
                time_us: now_us(),
                tool: proto::pen::TOOL_PEN,
                buttons,
                x: fw as f32 * (0.2 + 0.6 * t),
                y: fh as f32 * (0.2 + 0.6 * t),
                pressure: if touching { t.max(0.1) } else { 0.0 },
                tilt_x_deg: 20.0,
                tilt_y_deg: -10.0,
                distance: if touching { 0.0 } else { 0.3 },
                rotation_deg: -1.0,
            });
            if !ok {
                return;
            }
            next += period;
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        stroke += 1;
        if hz.is_none() {
            break;
        }
    }
    send(Pen {
        time_us: now_us(),
        ..Default::default()
    });
    info!("pen test stroke sent");
}
