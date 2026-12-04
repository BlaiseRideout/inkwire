//! Link emulator for testing the host and `inkwire-sim` over links that
//! behave like USB 2.0 or Wi-Fi, without root (no netem): a TCP proxy that
//! delays and paces what passes through it.
//!
//! Model, per direction: bytes leave at `--rate`, arrive `--delay` later
//! plus jitter, in order (a late chunk holds back the ones behind it, as on
//! a TCP stream). Jitter is `|N(0, --jitter)|`, plus with `--stall-prob` per
//! chunk a stall of `--stall` (Wi-Fi power save, retries, scans). At most
//! `--buffer` bytes wait to leave; beyond that the sender is not read, so
//! its socket fills and its writes block, as on a real link.
//!
//! Modes:
//!   --listen A --to B           plain proxy
//!   --listen A --dynamic        the client's first line is "host:port\n"
//!                               (what `inkwire-sim --aux-via` sends)
//!   --adb A --to B              fake adb server: `host:devices` lists one
//!                               USB device, `tcp:P` opens B through the link
//!                               (point the host at it with ADB_SERVER_SOCKET)
//!
//! `--events "10:cut,20:restore"` (seconds from start): cut closes every
//! connection and refuses new ones (and adb lists no device) until restore,
//! like a pulled cable. `freeze` stops forwarding without closing (silence).
//!
//! Presets: `--profile usb2` (300 Mbit/s, 0.25 ms, little
//! jitter), `--profile wifi` (a busy 5 GHz link: 250 Mbit/s, 2 ms, 1 ms
//! jitter, 1% of chunks stall 20–60 ms). Explicit options override them.

use anyhow::{Context, Result, bail};
use clap::Parser;
use log::{info, warn};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

#[derive(Parser, Clone)]
struct Args {
    #[arg(long)]
    listen: Option<String>,
    /// Fake adb server address (e.g. 127.0.0.1:5038).
    #[arg(long)]
    adb: Option<String>,
    #[arg(long)]
    to: Option<String>,
    #[arg(long)]
    dynamic: bool,
    /// usb2 | wifi | none
    #[arg(long, default_value = "none")]
    profile: String,
    /// Mbit/s per direction. 0 = unlimited. (The return direction carries
    /// only acks, pongs and input, so it needs no separate rate.)
    #[arg(long)]
    rate: Option<f64>,
    /// One-way delay, ms.
    #[arg(long)]
    delay: Option<f64>,
    /// Std-dev of extra one-way delay, ms.
    #[arg(long)]
    jitter: Option<f64>,
    /// Chance per chunk of a stall.
    #[arg(long)]
    stall_prob: Option<f64>,
    /// Stall length range, ms: "20-60".
    #[arg(long)]
    stall: Option<String>,
    /// Stalls in time instead of per chunk: on average one every this many
    /// ms (Poisson), whatever the traffic, lasting `--stall`. Anything due to
    /// arrive during one arrives when it ends. Real Wi-Fi stalls (scans,
    /// contention, retries) happen in time, not per byte sent.
    #[arg(long)]
    stall_every: Option<f64>,
    /// Bytes allowed to wait for the link before the sender is held back.
    #[arg(long)]
    buffer: Option<usize>,
    /// Max bytes per chunk (the unit of pacing and jitter).
    #[arg(long, default_value_t = 16 * 1024)]
    chunk: usize,
    #[arg(long, default_value = "")]
    events: String,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Log throughput every second.
    #[arg(long)]
    stats: bool,
}

#[derive(Clone, Debug)]
struct Profile {
    rate_bps: f64,
    delay_us: f64,
    jitter_us: f64,
    stall_prob: f64,
    stall_us: (f64, f64),
    /// Mean µs between time-based stalls (0 = none).
    stall_every_us: f64,
    buffer: usize,
    chunk: usize,
}

impl Profile {
    fn from(a: &Args) -> Result<Profile> {
        let mut p = match a.profile.as_str() {
            // AOA bulk on USB 2.0 manages ~35 MB/s. The host controller
            // interleaves endpoints every microframe, so small messages the
            // other way don't queue behind frame data.
            "usb2" => Profile {
                rate_bps: 300e6,
                delay_us: 250.0,
                jitter_us: 60.0,
                stall_prob: 0.0,
                stall_us: (0.0, 0.0),
                stall_every_us: 0.0,
                buffer: 128 << 10,
                chunk: a.chunk,
            },
            "wifi" => Profile {
                rate_bps: 250e6,
                delay_us: 2000.0,
                jitter_us: 1000.0,
                stall_prob: 0.01,
                stall_us: (20e3, 60e3),
                stall_every_us: 0.0,
                // About one bandwidth-delay product: data held up by a stall
                // stays unacknowledged in the sender's socket, as it does on
                // real Wi-Fi (where only the tablet acknowledges it).
                buffer: 64 << 10,
                chunk: a.chunk,
            },
            "none" => Profile {
                rate_bps: 0.0,
                delay_us: 0.0,
                jitter_us: 0.0,
                stall_prob: 0.0,
                stall_us: (0.0, 0.0),
                stall_every_us: 0.0,
                buffer: 1 << 20,
                chunk: a.chunk,
            },
            o => bail!("unknown profile {o}"),
        };
        if let Some(r) = a.rate {
            p.rate_bps = r * 1e6;
        }
        if let Some(d) = a.delay {
            p.delay_us = d * 1e3;
        }
        if let Some(j) = a.jitter {
            p.jitter_us = j * 1e3;
        }
        if let Some(s) = a.stall_prob {
            p.stall_prob = s;
        }
        if let Some(s) = &a.stall {
            let (lo, hi) = s.split_once('-').unwrap_or((s, s));
            p.stall_us = (lo.parse::<f64>()? * 1e3, hi.parse::<f64>()? * 1e3);
        }
        if let Some(e) = a.stall_every {
            p.stall_every_us = e * 1e3;
            if a.stall_prob.is_none() {
                p.stall_prob = 0.0;
            }
        }
        if let Some(b) = a.buffer {
            p.buffer = b;
        }
        Ok(p)
    }
}

/// Small deterministic RNG (xorshift64*), so runs are repeatable.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn normal(&mut self) -> f64 {
        let (u1, u2) = (self.unit().max(1e-12), self.unit());
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}

/// One direction's wire: when it is next free (µs since start).
type Bus = Arc<Mutex<f64>>;

struct Global {
    t0: Instant,
    cut: AtomicBool,
    frozen: AtomicBool,
    /// Bumped on each cut: connections from before it close.
    epoch: AtomicU64,
    bytes: [AtomicU64; 2],
}

impl Global {
    fn now_us(&self) -> f64 {
        self.t0.elapsed().as_secs_f64() * 1e6
    }
}

fn sleep_until(g: &Global, t_us: f64) {
    let d = t_us - g.now_us();
    if d > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(d / 1e6));
    }
}

#[allow(clippy::too_many_arguments)]
/// Forward `src` → `dst` through the link model. `dir` 0 = toward the
/// listener's upstream (host → device for the primary), 1 = back.
fn pump(
    mut src: TcpStream,
    mut dst: TcpStream,
    p: Profile,
    bus: Bus,
    g: Arc<Global>,
    dir: usize,
    epoch: u64,
    seed: u64,
) {
    let (tx, rx) = mpsc::sync_channel::<(f64, Vec<u8>)>(4096);
    let g2 = g.clone();
    let dst2 = dst.try_clone().unwrap();
    let src2 = src.try_clone().unwrap();
    // Delivery: write each chunk at its arrival time.
    let deliver = std::thread::spawn(move || {
        for (at, buf) in rx {
            sleep_until(&g2, at);
            while g2.frozen.load(SeqCst) && g2.epoch.load(SeqCst) == epoch {
                std::thread::sleep(Duration::from_millis(5));
            }
            if g2.epoch.load(SeqCst) != epoch || dst.write_all(&buf).is_err() {
                break;
            }
            g2.bytes[dir].fetch_add(buf.len() as u64, SeqCst);
        }
        let _ = dst.shutdown(Shutdown::Both);
        let _ = src2.shutdown(Shutdown::Both);
    });
    let mut rng = Rng(seed | 1);
    let mut buf = vec![0u8; p.chunk];
    let mut last_arrival = 0.0f64;
    // Time-based stalls: the current or next one, [start, end) in µs.
    let mut stall_rng = Rng((seed ^ 0xA5A5_5A5A) | 1);
    let next_stall = |after: f64, r: &mut Rng| -> (f64, f64) {
        let gap = -p.stall_every_us * (1.0 - r.unit()).ln();
        let len = p.stall_us.0 + r.unit() * (p.stall_us.1 - p.stall_us.0);
        (after + gap, after + gap + len)
    };
    let mut stall = if p.stall_every_us > 0.0 {
        next_stall(0.0, &mut stall_rng)
    } else {
        (f64::INFINITY, f64::INFINITY)
    };
    loop {
        if g.epoch.load(SeqCst) != epoch {
            break;
        }
        let n = match src.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let now = g.now_us();
        // Serialization on the wire.
        let depart = if p.rate_bps > 0.0 {
            let mut free = bus.lock().unwrap();
            let start = free.max(now);
            *free = start + n as f64 * 8.0 / p.rate_bps * 1e6;
            *free
        } else {
            now
        };
        let mut extra = (rng.normal() * p.jitter_us).abs();
        if p.stall_prob > 0.0 && rng.unit() < p.stall_prob {
            extra += p.stall_us.0 + rng.unit() * (p.stall_us.1 - p.stall_us.0);
        }
        let mut arrival = (depart + p.delay_us + extra).max(last_arrival);
        while arrival >= stall.1 {
            stall = next_stall(stall.1, &mut stall_rng);
        }
        if arrival >= stall.0 {
            arrival = stall.1;
        }
        last_arrival = arrival;
        if tx.send((arrival, buf[..n].to_vec())).is_err() {
            break;
        }
        // Backpressure: don't read more while the link holds a full buffer.
        if p.rate_bps > 0.0 {
            let backlog_us = p.buffer as f64 * 8.0 / p.rate_bps * 1e6;
            sleep_until(&g, depart - backlog_us);
        }
    }
    drop(tx);
    let _ = deliver.join();
    let _ = dst2.shutdown(Shutdown::Both);
}

fn splice(a: TcpStream, b: TcpStream, p: &Profile, bus: &[Bus; 2], g: &Arc<Global>, seed: u64) {
    let epoch = g.epoch.load(SeqCst);
    for s in [&a, &b] {
        let _ = s.set_nodelay(true);
    }
    let (a2, b2) = (a.try_clone().unwrap(), b.try_clone().unwrap());
    let (p1, p2) = (p.clone(), p.clone());
    let (bus1, bus2) = (bus[0].clone(), bus[1].clone());
    let (g1, g2) = (g.clone(), g.clone());
    std::thread::spawn(move || pump(a, b, p1, bus1, g1, 0, epoch, seed));
    std::thread::spawn(move || pump(b2, a2, p2, bus2, g2, 1, epoch, seed.wrapping_mul(31)));
}

fn read_line(s: &mut TcpStream) -> Result<String> {
    let mut out = vec![];
    let mut b = [0u8; 1];
    while out.len() < 256 {
        s.read_exact(&mut b)?;
        if b[0] == b'\n' {
            return Ok(String::from_utf8(out)?);
        }
        out.push(b[0]);
    }
    bail!("header line too long")
}

fn adb_reply(s: &mut TcpStream, ok: bool, body: Option<&str>) -> Result<()> {
    s.write_all(if ok { b"OKAY" } else { b"FAIL" })?;
    if let Some(b) = body {
        s.write_all(format!("{:04x}{b}", b.len()).as_bytes())?;
    }
    Ok(())
}

/// One adb client connection: answer requests until `tcp:P`, then splice.
fn adb_client(
    mut s: TcpStream,
    to: String,
    p: Profile,
    bus: [Bus; 2],
    g: Arc<Global>,
    seed: u64,
) -> Result<()> {
    loop {
        let mut len = [0u8; 4];
        s.read_exact(&mut len)?;
        let n = usize::from_str_radix(std::str::from_utf8(&len)?, 16)?;
        let mut req = vec![0u8; n];
        s.read_exact(&mut req)?;
        let req = String::from_utf8(req)?;
        let cut = g.cut.load(SeqCst);
        if req == "host:devices" || req == "host:devices-l" {
            let list = if cut { "" } else { "SIMUSB2\tdevice\n" };
            adb_reply(&mut s, true, Some(list))?;
            return Ok(());
        } else if req == "host:version" {
            adb_reply(&mut s, true, Some("0029"))?;
            return Ok(());
        } else if req.starts_with("host:transport") {
            if cut {
                adb_reply(&mut s, false, Some("device not found"))?;
                return Ok(());
            }
            adb_reply(&mut s, true, None)?;
        } else if req.starts_with("tcp:") {
            match TcpStream::connect(&to) {
                Ok(up) if !cut => {
                    adb_reply(&mut s, true, None)?;
                    info!("adb: tcp stream to {to} through the link");
                    splice(s, up, &p, &bus, &g, seed);
                }
                _ => adb_reply(&mut s, false, Some("connection refused"))?,
            }
            return Ok(());
        } else {
            adb_reply(&mut s, false, Some("unsupported"))?;
            return Ok(());
        }
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let a = Args::parse();
    let p = Profile::from(&a)?;
    info!("link: {p:?}");
    let g = Arc::new(Global {
        t0: Instant::now(),
        cut: AtomicBool::new(false),
        frozen: AtomicBool::new(false),
        epoch: AtomicU64::new(0),
        bytes: Default::default(),
    });
    // One link: all connections through it share each direction's wire.
    let bus: [Bus; 2] = Default::default();

    // Timed events.
    {
        let g = g.clone();
        let mut events: Vec<(f64, String)> = a
            .events
            .split(',')
            .filter_map(|e| e.split_once(':'))
            .filter_map(|(t, w)| Some((t.trim().parse().ok()?, w.trim().to_string())))
            .collect();
        events.sort_by(|x, y| x.0.total_cmp(&y.0));
        std::thread::spawn(move || {
            for (t, what) in events {
                sleep_until(&g, t * 1e6);
                info!("event: {what}");
                match what.as_str() {
                    "cut" => {
                        g.cut.store(true, SeqCst);
                        g.epoch.fetch_add(1, SeqCst);
                    }
                    "restore" => g.cut.store(false, SeqCst),
                    "freeze" => g.frozen.store(true, SeqCst),
                    "thaw" => g.frozen.store(false, SeqCst),
                    o => warn!("unknown event {o}"),
                }
            }
        });
    }
    if a.stats {
        let g = g.clone();
        std::thread::spawn(move || {
            let mut prev = [0u64; 2];
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let cur = [g.bytes[0].load(SeqCst), g.bytes[1].load(SeqCst)];
                info!(
                    "fwd {:.1} Mbit/s, back {:.2} Mbit/s",
                    (cur[0] - prev[0]) as f64 * 8e-6,
                    (cur[1] - prev[1]) as f64 * 8e-6
                );
                prev = cur;
            }
        });
    }

    let mut seed = a.seed;
    let (addr, adb) = match (&a.listen, &a.adb) {
        (Some(l), None) => (l.clone(), false),
        (None, Some(l)) => (l.clone(), true),
        _ => bail!("give exactly one of --listen or --adb"),
    };
    let l = TcpListener::bind(&addr).with_context(|| format!("binding {addr}"))?;
    info!("listening on {addr}");
    for s in l.incoming() {
        let Ok(mut s) = s else { continue };
        seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let bus = bus.clone();
        if adb {
            let (to, p, g) = (
                a.to.clone().context("--adb needs --to")?,
                p.clone(),
                g.clone(),
            );
            std::thread::spawn(move || {
                if let Err(e) = adb_client(s, to, p, bus, g, seed) {
                    log::debug!("adb client: {e:#}");
                }
            });
            continue;
        }
        if g.cut.load(SeqCst) {
            continue; // dropped: refused while cut
        }
        let target = if a.dynamic {
            match read_line(&mut s) {
                Ok(t) => t,
                Err(e) => {
                    warn!("dynamic: {e:#}");
                    continue;
                }
            }
        } else {
            a.to.clone().context("--listen needs --to or --dynamic")?
        };
        match TcpStream::connect(&target) {
            Ok(up) => {
                info!("connection → {target}");
                splice(s, up, &p, &bus, &g, seed);
            }
            Err(e) => warn!("connecting to {target}: {e}"),
        }
    }
    Ok(())
}
