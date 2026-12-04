//! Wi-Fi auxiliary link plumbing (PROTOCOL.md §8): the listener the tablet
//! connects to after `AUX_OFFER`, and a queue plus sender thread that keep
//! refinement writes over Wi-Fi off the video loop, so a slow or stalled
//! Wi-Fi link never delays frames on USB.

use crate::capture::Rect;
use crate::proto::{self, msg};
use anyhow::{Context, Result, bail};
use log::debug;
use std::collections::VecDeque;
use std::io::Write;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A listening socket offered to the tablet with `AUX_OFFER`.
pub struct Offer {
    pub listener: TcpListener,
    pub port: u16,
    pub token: [u8; 16],
    /// Our addresses the tablet can reach, comma-separated.
    pub addrs: String,
    /// The tablet's own Wi-Fi addresses ("ip:port"), dialled if it can't
    /// reach us (a firewall that drops incoming connections).
    pub device_addrs: Vec<String>,
}

/// How long to wait for the tablet to connect before also dialling it.
const DIAL_AFTER: Duration = Duration::from_millis(1000);

impl Offer {
    /// Listens on an ephemeral port. `device_addrs` ("ip:port" from
    /// `HELLO_DEVICE`) pick which of our addresses to offer: the ones the
    /// kernel would use to reach the tablet.
    pub fn new(device_addrs: &[String], token: [u8; 16]) -> Result<Offer> {
        let mut addrs: Vec<String> = vec![];
        for a in device_addrs {
            let Some(ip) = parse_ip(a) else { continue };
            if let Some(l) = local_addr_towards(ip)
                && !addrs.contains(&l)
            {
                addrs.push(l);
            }
        }
        if addrs.is_empty() {
            bail!("no local address routes to the tablet's Wi-Fi addresses {device_addrs:?}");
        }
        let mut o = Self::listen("0.0.0.0", addrs.join(","), token)?;
        o.device_addrs = device_addrs.to_vec();
        Ok(o)
    }

    /// Listens on `bind` (port chosen by the kernel), offering `addrs`.
    pub fn listen(bind: &str, addrs: String, token: [u8; 16]) -> Result<Offer> {
        let listener = TcpListener::bind((bind, 0)).context("listening for the Wi-Fi link")?;
        let port = listener.local_addr()?.port();
        Ok(Offer {
            listener,
            port,
            token,
            addrs,
            device_addrs: vec![],
        })
    }

    pub fn payload(&self) -> Vec<u8> {
        proto::encode_aux_offer(self.port, &self.token, &self.addrs)
    }

    /// Waits up to `timeout` for the tablet to connect and send the right
    /// `AUX_HELLO`. Other connections are closed. If it hasn't connected
    /// after `DIAL_AFTER`, also dials the tablet's Wi-Fi addresses (§8 step
    /// 2b), so a host whose firewall drops incoming connections still gets
    /// the aux link. Whichever comes up first is used.
    pub fn accept(&self, timeout: Duration) -> Result<TcpStream> {
        let start = Instant::now();
        let deadline = start + timeout;
        self.listener.set_nonblocking(true)?;
        let (tx, rx) = std::sync::mpsc::channel::<TcpStream>();
        let mut dialing = false;
        loop {
            match self.listener.accept() {
                Ok((s, from)) => match self.check(s) {
                    Ok(s) => return Ok(s),
                    Err(e) => debug!("aux link: rejected {from}: {e:#}"),
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Ok(s) = rx.try_recv() {
                        return finish(s);
                    }
                    if Instant::now() >= deadline {
                        bail!(
                            "the tablet didn't connect over Wi-Fi, and couldn't be reached on it"
                        );
                    }
                    if !dialing && start.elapsed() >= DIAL_AFTER && !self.device_addrs.is_empty() {
                        dialing = true;
                        let (addrs, token, tx) =
                            (self.device_addrs.clone(), self.token, tx.clone());
                        std::thread::spawn(move || {
                            for a in &addrs {
                                match dial(a, &token) {
                                    Ok(s) => {
                                        debug!("aux link: dialled the tablet at {a}");
                                        let _ = tx.send(s);
                                        return;
                                    }
                                    Err(e) => debug!("aux link: dialling {a}: {e:#}"),
                                }
                            }
                        });
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn check(&self, mut s: TcpStream) -> Result<TcpStream> {
        s.set_nonblocking(false)?;
        s.set_read_timeout(Some(Duration::from_secs(2)))?;
        let m = proto::read_msg(&mut s)?;
        if m.ty != msg::AUX_HELLO || m.payload.len() < 16 || m.payload[..16] != self.token {
            bail!("bad AUX_HELLO");
        }
        finish(s)
    }
}

/// Connects to the tablet's Wi-Fi listener, sends `AUX_HELLO`, and waits for
/// the tablet to answer with the same token (skipping the `HELLO_DEVICE` a
/// tablet may send first on any connection).
fn dial(addr: &str, token: &[u8; 16]) -> Result<TcpStream> {
    let sa: SocketAddr = addr.parse().context("bad address")?;
    let mut s = TcpStream::connect_timeout(&sa, Duration::from_millis(1500))?;
    s.set_nodelay(true)?;
    proto::write_msg(&mut s, msg::AUX_HELLO, 0, token)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("no AUX_HELLO back");
        }
        s.set_read_timeout(Some(left))?;
        let m = proto::read_msg(&mut s)?;
        if m.ty == msg::AUX_HELLO {
            if m.payload.len() < 16 || m.payload[..16] != *token {
                bail!("bad AUX_HELLO");
            }
            return Ok(s);
        }
    }
}

fn finish(s: TcpStream) -> Result<TcpStream> {
    s.set_read_timeout(None)?;
    s.set_nodelay(true)?;
    // A small send buffer keeps queued refinement in our queue, where it can
    // be taken back if the link is promoted or lost, and makes write times
    // track the real link rate.
    let _ = crate::transport::set_sndbuf(&s, 256 << 10);
    Ok(s)
}

fn parse_ip(addr: &str) -> Option<IpAddr> {
    addr.parse::<SocketAddr>()
        .map(|s| s.ip())
        .ok()
        .or_else(|| addr.parse::<IpAddr>().ok())
}

/// The source address the kernel picks to reach `ip` (no packet is sent).
fn local_addr_towards(ip: IpAddr) -> Option<String> {
    let bind = if ip.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let s = UdpSocket::bind(bind).ok()?;
    s.connect(SocketAddr::new(ip, 9)).ok()?;
    let l = s.local_addr().ok()?.ip();
    // The tablet only connects to IPv4 for now.
    (l.is_ipv4() && !l.is_loopback()).then(|| l.to_string())
}

/// One `REFINE` message, ready to write, and the area it covers.
pub struct Item {
    pub bytes: Vec<u8>,
    pub rect: Rect,
}

#[derive(Default)]
struct QueueInner {
    /// Striped frame parts (§8.3): written before any refinement.
    urgent: VecDeque<Item>,
    items: VecDeque<Item>,
    bytes: usize,
    stop: bool,
}

/// Striped frame parts and refinement waiting to go out over the Wi-Fi link.
#[derive(Default)]
pub struct Queue {
    inner: Mutex<QueueInner>,
    cv: Condvar,
}

impl Queue {
    pub fn push(&self, item: Item) {
        let mut q = self.inner.lock().unwrap();
        q.bytes += item.bytes.len();
        q.items.push_back(item);
        self.cv.notify_one();
    }

    /// Queues part of a striped frame, ahead of all refinement.
    pub fn push_urgent(&self, item: Item) {
        let mut q = self.inner.lock().unwrap();
        q.bytes += item.bytes.len();
        q.urgent.push_back(item);
        self.cv.notify_one();
    }

    pub fn queued_bytes(&self) -> usize {
        self.inner.lock().unwrap().bytes
    }

    /// Takes back the refinement not yet written (the sender keeps running):
    /// its areas must be refined some other way.
    pub fn take_refinement(&self) -> Vec<Rect> {
        let mut q = self.inner.lock().unwrap();
        let items: Vec<Item> = q.items.drain(..).collect();
        q.bytes -= items.iter().map(|i| i.bytes.len()).sum::<usize>();
        items.into_iter().map(|i| i.rect).collect()
    }

    /// Stops the sender and returns the areas whose refinement or striped
    /// updates were never written (they must be sent again some other way).
    pub fn stop(&self) -> Vec<Rect> {
        let mut q = self.inner.lock().unwrap();
        q.stop = true;
        q.bytes = 0;
        self.cv.notify_all();
        let mut r: Vec<Rect> = q.urgent.drain(..).map(|i| i.rect).collect();
        r.extend(q.items.drain(..).map(|i| i.rect));
        r
    }

    fn pop(&self) -> Option<(Item, bool)> {
        let mut q = self.inner.lock().unwrap();
        loop {
            if q.stop {
                return None;
            }
            if let Some(i) = q.urgent.pop_front().or_else(|| q.items.pop_front()) {
                q.bytes -= i.bytes.len();
                let more = !q.items.is_empty() || !q.urgent.is_empty();
                return Some((i, more));
            }
            q = self.cv.wait(q).unwrap();
        }
    }
}

pub type Writer = Arc<Mutex<std::io::BufWriter<Box<dyn Write + Send>>>>;

/// Counters the sender keeps for the video loop and stats.
#[derive(Default)]
pub struct SenderStats {
    /// Bytes written (for the tx rate in HOST_STATS).
    pub tx_bytes: AtomicU64,
    /// Rate measured while the queue stayed non-empty, bit/s (0 = none yet).
    pub busy_bps: AtomicU64,
    /// Host µs when the write in progress began (0 = not writing): a write
    /// blocked for long means Wi-Fi has stalled.
    pub writing_since_us: AtomicU64,
}

impl SenderStats {
    /// How long the current write has been blocked.
    pub fn blocked_for(&self) -> Duration {
        match self.writing_since_us.load(Ordering::Relaxed) {
            0 => Duration::ZERO,
            t => Duration::from_micros(proto::now_us().saturating_sub(t)),
        }
    }
}

/// Writes queued items to `w` until the queue is stopped or a write fails
/// (then calls `on_error`). Each item is written under the writer's lock, so
/// heartbeat PINGs on the same stream slot in between.
pub fn spawn_sender(
    queue: Arc<Queue>,
    w: Writer,
    stats: Arc<SenderStats>,
    on_error: impl FnOnce() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("inkwire-aux-tx".into())
        .spawn(move || {
            const SAMPLE_BYTES: u64 = 1 << 20;
            let mut busy: Option<(Instant, u64)> = None;
            while let Some((item, more)) = queue.pop() {
                let start = busy.get_or_insert((Instant::now(), 0));
                let r = {
                    let mut w = w.lock().unwrap();
                    stats
                        .writing_since_us
                        .store(proto::now_us().max(1), Ordering::Relaxed);
                    let r = w
                        .write_all(&item.bytes)
                        .and_then(|_| if more { Ok(()) } else { w.flush() });
                    stats.writing_since_us.store(0, Ordering::Relaxed);
                    r
                };
                if let Err(e) = r {
                    debug!("aux link write failed: {e}");
                    on_error();
                    return;
                }
                let n = item.bytes.len() as u64;
                stats.tx_bytes.fetch_add(n, Ordering::Relaxed);
                start.1 += n;
                if !more {
                    busy = None;
                } else if start.1 >= SAMPLE_BYTES {
                    let dt = start.0.elapsed().as_secs_f64().max(1e-4);
                    let sample = start.1 as f64 * 8.0 / dt;
                    let old = stats.busy_bps.load(Ordering::Relaxed) as f64;
                    let new = if old == 0.0 {
                        sample
                    } else {
                        old + 0.25 * (sample - old)
                    };
                    stats.busy_bps.store(new as u64, Ordering::Relaxed);
                    busy = None;
                }
            }
        })
        .expect("spawning the aux sender")
}

/// A `STRIPE` message (§8.3): one update (`TILE` or `PYROWAVE` message,
/// header included) of frame `frame_id`, sent over Wi-Fi.
pub fn stripe_msg(frame_id: u32, config_id: u32, inner: &[u8]) -> Vec<u8> {
    let len = 8 + inner.len();
    let mut out = Vec::with_capacity(proto::HEADER_LEN + len);
    out.extend_from_slice(&proto::header(msg::STRIPE, 0, len));
    out.extend_from_slice(&frame_id.to_le_bytes());
    out.extend_from_slice(&config_id.to_le_bytes());
    out.extend_from_slice(inner);
    out
}

/// Bytes written to a socket that it hasn't sent yet (Linux `SIOCOUTQ`).
pub fn unsent_bytes(s: &TcpStream) -> usize {
    use std::os::fd::AsRawFd;
    let mut n: libc::c_int = 0;
    let r = unsafe { libc::ioctl(s.as_raw_fd(), libc::TIOCOUTQ, &mut n) };
    if r == 0 { n.max(0) as usize } else { 0 }
}

/// A `REFINE` message (§8) for one lossless tile update.
pub fn refine_msg(
    base_frame_id: u32,
    config_id: u32,
    hdr: &proto::TileHeader,
    data: &[u8],
) -> Vec<u8> {
    let len = 8 + proto::TileHeader::LEN + data.len();
    let mut out = Vec::with_capacity(proto::HEADER_LEN + len);
    out.extend_from_slice(&proto::header(msg::REFINE, 0, len));
    out.extend_from_slice(&base_frame_id.to_le_bytes());
    out.extend_from_slice(&config_id.to_le_bytes());
    let mut h = proto::Buf::with_capacity(proto::TileHeader::LEN);
    hdr.write(&mut h);
    out.extend_from_slice(&h.0);
    out.extend_from_slice(data);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u32) -> Rect {
        Rect {
            x,
            y: 0,
            w: 64,
            h: 64,
        }
    }

    #[test]
    fn stop_returns_unsent_areas() {
        let q = Queue::default();
        q.push(Item {
            bytes: vec![0; 10],
            rect: rect(0),
        });
        q.push(Item {
            bytes: vec![0; 5],
            rect: rect(64),
        });
        assert_eq!(q.queued_bytes(), 15);
        let r = q.stop();
        assert_eq!(r.len(), 2);
        assert_eq!(r[1].x, 64);
        assert_eq!(q.queued_bytes(), 0);
        assert!(q.pop().is_none());
    }

    #[test]
    fn sender_writes_in_order_and_counts() {
        let q = Arc::new(Queue::default());
        let buf: Arc<Mutex<Vec<u8>>> = Arc::default();
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let w: Writer = Arc::new(Mutex::new(std::io::BufWriter::new(Box::new(Sink(
            buf.clone(),
        )))));
        let stats = Arc::new(SenderStats::default());
        let t = spawn_sender(q.clone(), w, stats.clone(), || {});
        q.push(Item {
            bytes: vec![1, 2],
            rect: rect(0),
        });
        q.push(Item {
            bytes: vec![3],
            rect: rect(0),
        });
        for _ in 0..100 {
            if stats.tx_bytes.load(Ordering::Relaxed) == 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        q.stop();
        t.join().unwrap();
        assert_eq!(*buf.lock().unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn stripes_go_before_refinement_and_can_be_taken_back() {
        let q = Queue::default();
        q.push(Item {
            bytes: vec![0; 10],
            rect: rect(0),
        });
        q.push_urgent(Item {
            bytes: vec![1; 4],
            rect: rect(128),
        });
        let (first, more) = q.pop().unwrap();
        assert_eq!(first.rect.x, 128);
        assert!(more);
        q.push(Item {
            bytes: vec![0; 3],
            rect: rect(64),
        });
        let back = q.take_refinement();
        assert_eq!(back.len(), 2);
        assert_eq!(q.queued_bytes(), 0);
    }

    #[test]
    fn stripe_msg_layout() {
        let inner = proto::header(msg::TILE, 0, 3)
            .into_iter()
            .chain([7, 8, 9])
            .collect::<Vec<u8>>();
        let m = stripe_msg(42, 3, &inner);
        let r = proto::read_msg(&mut &m[..]).unwrap();
        assert_eq!(r.ty, msg::STRIPE);
        assert_eq!(&r.payload[0..4], &42u32.to_le_bytes());
        assert_eq!(&r.payload[4..8], &3u32.to_le_bytes());
        let i = proto::read_msg(&mut &r.payload[8..]).unwrap();
        assert_eq!(i.ty, msg::TILE);
        assert_eq!(i.payload, vec![7, 8, 9]);
    }

    #[test]
    fn refine_msg_layout() {
        let hdr = proto::TileHeader {
            x: 64,
            y: 128,
            w: 64,
            h: 64,
            encoding: proto::ENC_LZ4,
            format: proto::FMT_RGB888,
            raw_len: 64 * 64 * 3,
        };
        let m = refine_msg(7, 1, &hdr, &[9, 9]);
        let r = proto::read_msg(&mut &m[..]).unwrap();
        assert_eq!(r.ty, msg::REFINE);
        assert_eq!(r.payload.len(), 8 + proto::TileHeader::LEN + 2);
        assert_eq!(&r.payload[0..4], &7u32.to_le_bytes());
        assert_eq!(&r.payload[4..8], &1u32.to_le_bytes());
        assert_eq!(&r.payload[r.payload.len() - 2..], &[9, 9]);
    }

    #[test]
    fn offer_picks_a_routable_local_address() {
        let o = Offer::new(&["127.0.0.1:47820".into()], [0; 16]);
        // Loopback is never offered (the tablet can't reach it over Wi-Fi).
        assert!(o.is_err());
    }
}
