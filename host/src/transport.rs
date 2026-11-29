//! Byte-stream transports. All carry the same framed protocol.
//! - adb: `adb forward tcp:P tcp:P`, then TCP to 127.0.0.1:P (dev default)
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
}

fn tcp(addr: SocketAddr, kind: &'static str) -> Result<Link> {
    let s = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).with_context(|| format!("connecting to {addr}"))?;
    s.set_nodelay(true)?;
    // Large socket buffers let a whole frame sit in the kernel while we encode the next.
    let _ = set_sndbuf(&s, 4 << 20);
    let r = s.try_clone()?;
    info!("connected over {kind} to {addr}");
    Ok(Link { reader: Box::new(r), writer: Box::new(s), kind })
}

fn set_sndbuf(s: &TcpStream, bytes: i32) -> std::io::Result<()> {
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
    if r != 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

pub fn connect_tcp(target: &str) -> Result<Link> {
    let target = if target.contains(':') { target.to_string() } else { format!("{target}:{}", crate::proto::DEFAULT_PORT) };
    let addr = target.to_socket_addrs()?.next().context("address did not resolve")?;
    tcp(addr, "tcp")
}

/// Set up `adb forward` for `serial` (or the only device) and connect.
pub fn connect_adb(serial: Option<&str>, port: u16) -> Result<Link> {
    let mut cmd = Command::new("adb");
    if let Some(s) = serial {
        cmd.args(["-s", s]);
    }
    let spec = format!("tcp:{port}");
    let out = cmd.args(["forward", &spec, &spec]).output().context("running adb (is android-tools-adb installed?)")?;
    if !out.status.success() {
        bail!("adb forward failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    // adb accepts the local connection even if nothing listens on the device;
    // the session fails at the handshake in that case.
    tcp(SocketAddr::from(([127, 0, 0, 1], port)), "adb")
}
