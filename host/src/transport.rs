//! Byte-stream transports. All carry the same framed protocol.
//! - adb: through the adb server's socket (`host:transport-usb`, `tcp:P`)
//! - tcp: direct TCP (Wi-Fi / USB tethering)
//! - aoa: Android Open Accessory over libusb (TODO, next step)

use anyhow::{Context, Result, bail};
use log::info;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::Command;
use std::time::Duration;

pub struct Link {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    pub kind: &'static str,
    /// Unblocks the reader and writer (closes the connection).
    pub shutdown: Box<dyn Fn() + Send + Sync>,
}

impl Link {
    pub fn is_usb(&self) -> bool {
        self.kind != "tcp"
    }
}

fn tcp(addr: SocketAddr, kind: &'static str) -> Result<Link> {
    let s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .with_context(|| format!("connecting to {addr}"))?;
    s.set_nodelay(true)?;
    // Large socket buffers let a whole frame sit in the kernel while we encode the next.
    let _ = set_sndbuf(&s, 4 << 20);
    let r = s.try_clone()?;
    let c = s.try_clone()?;
    info!("connected over {kind} to {addr}");
    Ok(Link {
        reader: Box::new(r),
        writer: Box::new(s),
        kind,
        shutdown: Box::new(move || {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }),
    })
}

pub fn set_sndbuf(s: &TcpStream, bytes: i32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let r = unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&bytes as *const i32).cast(),
            std::mem::size_of::<i32>() as libc::socklen_t,
        )
    };
    if r != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn connect_tcp(target: &str) -> Result<Link> {
    let target = if target.contains(':') {
        target.to_string()
    } else {
        format!("{target}:{}", crate::proto::DEFAULT_PORT)
    };
    let addr = target
        .to_socket_addrs()?
        .next()
        .context("address did not resolve")?;
    tcp(addr, "tcp")
}

/// Try each Wi-Fi address in turn.
pub fn connect_any_tcp(addrs: &[String]) -> Result<Link> {
    let mut last = None;
    for a in addrs {
        match connect_tcp(a) {
            Ok(l) => return Ok(l),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no Wi-Fi address known for the tablet")))
}

// ---- adb, via the adb server's socket protocol (no `adb` subprocess) ----
//
// Requests are a 4-digit hex length plus the text; replies are "OKAY" or
// "FAIL" + hex length + message. After `host:transport…` and `tcp:PORT`
// succeed, the same socket is a byte stream to that port on the tablet, so
// no `adb forward` is needed. The protocol is documented in AOSP's
// packages/modules/adb/SERVICES.TXT and OVERVIEW.TXT.

fn adb_server_addr() -> SocketAddr {
    // ADB_SERVER_SOCKET=tcp:host:port, else ANDROID_ADB_SERVER_PORT, else 5037.
    if let Ok(v) = std::env::var("ADB_SERVER_SOCKET")
        && let Some(hp) = v.strip_prefix("tcp:")
        && let Ok(mut a) = hp.to_socket_addrs()
        && let Some(a) = a.next()
    {
        return a;
    }
    let port = std::env::var("ANDROID_ADB_SERVER_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(5037);
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn adb_open() -> Result<TcpStream> {
    let addr = adb_server_addr();
    match TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            // The adb server is a separate daemon; starting it is the one
            // thing that needs the adb binary. Try at most once a minute.
            static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
            {
                let mut last = LAST.lock().unwrap();
                if last.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
                    bail!("the adb server isn't running");
                }
                *last = Some(std::time::Instant::now());
            }
            info!("starting the adb server");
            let ok = Command::new("adb")
                .arg("start-server")
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                bail!(
                    "adb server not running and `adb start-server` failed (is android-tools installed?)"
                );
            }
            Ok(TcpStream::connect_timeout(&addr, Duration::from_secs(2))?)
        }
        Err(e) => Err(e).context("connecting to the adb server"),
    }
}

fn adb_send(s: &mut TcpStream, req: &str) -> Result<()> {
    s.write_all(format!("{:04x}{req}", req.len()).as_bytes())?;
    let mut status = [0u8; 4];
    s.read_exact(&mut status)?;
    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => bail!("adb: {}", adb_read_string(s).unwrap_or_default()),
        _ => bail!(
            "adb: unexpected reply {:?}",
            String::from_utf8_lossy(&status)
        ),
    }
}

fn adb_read_string(s: &mut TcpStream) -> Result<String> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len)?;
    let n = usize::from_str_radix(std::str::from_utf8(&len)?, 16)?;
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Serials of devices adb sees as ready ("device" state) over USB.
/// Wireless-debugging devices (`ip:port`, `adb-…._adb-tls-connect…`) are left out.
fn adb_usb_devices() -> Result<Vec<String>> {
    let mut s = adb_open()?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    adb_send(&mut s, "host:devices")?;
    Ok(adb_read_string(&mut s)?
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(serial, state)| {
            *state == "device" && !serial.contains(':') && !serial.contains("._adb-tls")
        })
        .map(|(serial, _)| serial.to_string())
        .collect())
}

/// Is the tablet reachable over USB right now (adb sees it as a device)?
pub fn usb_available(serial: Option<&str>) -> bool {
    match adb_usb_devices() {
        Ok(devs) => serial.map_or(!devs.is_empty(), |s| devs.iter().any(|d| d == s)),
        Err(_) => false,
    }
}

/// Connect to `port` on the tablet (`serial`, or the only USB device)
/// through the adb server.
pub fn connect_adb(serial: Option<&str>, port: u16) -> Result<Link> {
    let mut s = adb_open()?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    match serial {
        Some(id) => adb_send(&mut s, &format!("host:transport:{id}"))?,
        None => adb_send(&mut s, "host:transport-usb")?,
    }
    adb_send(&mut s, &format!("tcp:{port}"))
        .with_context(|| format!("opening port {port} on the tablet"))?;
    s.set_read_timeout(None)?;
    s.set_nodelay(true)?;
    let _ = set_sndbuf(&s, 4 << 20);
    let r = s.try_clone()?;
    let c = s.try_clone()?;
    info!("connected over adb (USB) to tablet port {port}");
    Ok(Link {
        reader: Box::new(r),
        writer: Box::new(s),
        kind: "adb",
        shutdown: Box::new(move || {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }),
    })
}
