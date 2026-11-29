//! Inkwire wire protocol v0.1. See docs/PROTOCOL.md (normative).

use anyhow::{Context, Result, bail, ensure};
use std::io::{Read, Write};

pub const MAGIC: &[u8; 4] = b"INKW";
pub const PROTO_MAJOR: u16 = 0;
pub const PROTO_MINOR: u16 = 1;
pub const DEFAULT_PORT: u16 = 47820;
pub const MAX_PAYLOAD: u32 = 32 * 1024 * 1024;
pub const HEADER_LEN: usize = 8;

pub mod msg {
    pub const HELLO_DEVICE: u16 = 0x0001;
    pub const HELLO_HOST: u16 = 0x0002;
    pub const CONFIGURE: u16 = 0x0003;
    pub const CONFIGURE_ACK: u16 = 0x0004;
    pub const PING: u16 = 0x0005;
    pub const PONG: u16 = 0x0006;
    pub const BYE: u16 = 0x0007;
    pub const STATS: u16 = 0x0008;
    pub const FRAME_BEGIN: u16 = 0x0010;
    pub const TILE: u16 = 0x0011;
    pub const PYROWAVE: u16 = 0x0012;
    pub const FRAME_END: u16 = 0x0013;
    pub const FRAME_ACK: u16 = 0x0014;
    pub const FILL: u16 = 0x0015;
    pub const TOUCH: u16 = 0x0020;
    pub const PEN: u16 = 0x0021;
    pub const KEY: u16 = 0x0022;
    pub const DEVICE_EVENT: u16 = 0x0023;
    pub const AUX_OFFER: u16 = 0x0030;
    pub const AUX_HELLO: u16 = 0x0031;
    pub const REFINE: u16 = 0x0032;
}

pub mod codec {
    pub const TILE_RAW: u32 = 1 << 0;
    pub const TILE_LZ4: u32 = 1 << 1;
    pub const TILE_ZSTD: u32 = 1 << 2;
    pub const PYROWAVE_420: u32 = 1 << 3;
    pub const PYROWAVE_444: u32 = 1 << 4;
}

pub mod input_caps {
    pub const TOUCH: u32 = 1 << 0;
    pub const PEN: u32 = 1 << 1;
    pub const PEN_PRESSURE: u32 = 1 << 2;
    pub const PEN_TILT: u32 = 1 << 3;
    pub const PEN_HOVER: u32 = 1 << 4;
    pub const PEN_ERASER: u32 = 1 << 5;
    pub const PEN_BUTTONS: u32 = 1 << 6;
    pub const KEYBOARD: u32 = 1 << 7;
}

pub mod pen {
    pub const TOOL_NONE: u8 = 0;
    pub const TOOL_PEN: u8 = 1;
    pub const TOOL_ERASER: u8 = 2;
    pub const IN_RANGE: u8 = 1 << 0;
    pub const TOUCHING: u8 = 1 << 1;
    pub const BUTTON1: u8 = 1 << 2;
    pub const BUTTON2: u8 = 1 << 3;
    pub const BUTTON3: u8 = 1 << 4;
}

pub const ENC_RAW: u8 = 0;
pub const ENC_LZ4: u8 = 1;
pub const ENC_ZSTD: u8 = 2;
pub const FMT_RGB888: u8 = 0;
pub const FRAME_FULL: u16 = 1;

pub const TOUCH_LIFTED: u8 = 0;
pub const TOUCH_DOWN: u8 = 1;
pub const TOUCH_CANCELLED: u8 = 2;

// ---------------------------------------------------------------- writer

/// Little-endian payload builder.
#[derive(Default)]
pub struct Buf(pub Vec<u8>);

impl Buf {
    pub fn with_capacity(n: usize) -> Self {
        Buf(Vec::with_capacity(n))
    }
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn f32(&mut self, v: f32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.0.extend_from_slice(v);
        self
    }
    pub fn string(&mut self, s: &str) -> &mut Self {
        let b = s.as_bytes();
        let n = b.len().min(u16::MAX as usize);
        self.u16(n as u16);
        self.0.extend_from_slice(&b[..n]);
        self
    }
}

pub fn header(ty: u16, flags: u16, len: usize) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[0..2].copy_from_slice(&ty.to_le_bytes());
    h[2..4].copy_from_slice(&flags.to_le_bytes());
    h[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    h
}

pub fn write_msg<W: Write + ?Sized>(w: &mut W, ty: u16, flags: u16, payload: &[u8]) -> Result<()> {
    w.write_all(&header(ty, flags, payload.len()))?;
    w.write_all(payload)?;
    Ok(())
}

// ---------------------------------------------------------------- reader

pub struct RawMsg {
    pub ty: u16,
    pub flags: u16,
    pub payload: Vec<u8>,
}

pub fn read_msg<R: Read + ?Sized>(r: &mut R) -> Result<RawMsg> {
    let mut h = [0u8; HEADER_LEN];
    r.read_exact(&mut h).context("reading message header")?;
    let ty = u16::from_le_bytes([h[0], h[1]]);
    let flags = u16::from_le_bytes([h[2], h[3]]);
    let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
    ensure!(len <= MAX_PAYLOAD, "message 0x{ty:04x} too large: {len} bytes");
    let mut payload = vec![0u8; len as usize];
    r.read_exact(&mut payload).context("reading message payload")?;
    Ok(RawMsg { ty, flags, payload })
}

/// Little-endian payload cursor. Reading past the end is an error.
pub struct Cur<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Cur<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Cur { b, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.pos + n > self.b.len() {
            bail!("payload truncated: need {} bytes at offset {}, have {}", n, self.pos, self.b.len());
        }
        let s = &self.b[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        self.take(n)
    }
    pub fn skip(&mut self, n: usize) -> Result<()> {
        self.take(n).map(|_| ())
    }
    pub fn string(&mut self) -> Result<String> {
        let n = self.u16()? as usize;
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
    pub fn rest(&mut self) -> &'a [u8] {
        let s = &self.b[self.pos..];
        self.pos = self.b.len();
        s
    }
}

// ---------------------------------------------------------------- messages

#[derive(Debug, Clone, Default)]
pub struct HelloDevice {
    pub major: u16,
    pub minor: u16,
    pub panel_width: u32,
    pub panel_height: u32,
    pub physical_width_um: u32,
    pub physical_height_um: u32,
    pub codecs: u32,
    pub input_caps: u32,
    pub max_touch_points: u16,
    pub pen_max_tilt_deg: u16,
    pub max_rx_kbps: u32,
    pub refresh_mhz: Vec<u32>,
    pub name: String,
    pub app_version: String,
    /// "ip:port" addresses the device accepts Wi-Fi connections on (may be empty).
    pub wifi_addrs: Vec<String>,
}

impl HelloDevice {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Buf::default();
        b.bytes(MAGIC)
            .u16(self.major)
            .u16(self.minor)
            .u32(self.panel_width)
            .u32(self.panel_height)
            .u32(self.physical_width_um)
            .u32(self.physical_height_um)
            .u32(self.codecs)
            .u32(self.input_caps)
            .u16(self.max_touch_points)
            .u16(self.pen_max_tilt_deg)
            .u32(self.max_rx_kbps)
            .u8(self.refresh_mhz.len() as u8)
            .bytes(&[0, 0, 0]);
        for r in &self.refresh_mhz {
            b.u32(*r);
        }
        b.string(&self.name).string(&self.app_version).string(&self.wifi_addrs.join(","));
        b.0
    }

    pub fn decode(p: &[u8]) -> Result<Self> {
        let mut c = Cur::new(p);
        ensure!(c.bytes(4)? == MAGIC, "bad magic in HELLO_DEVICE");
        let mut h = HelloDevice {
            major: c.u16()?,
            minor: c.u16()?,
            panel_width: c.u32()?,
            panel_height: c.u32()?,
            physical_width_um: c.u32()?,
            physical_height_um: c.u32()?,
            codecs: c.u32()?,
            input_caps: c.u32()?,
            max_touch_points: c.u16()?,
            pen_max_tilt_deg: c.u16()?,
            max_rx_kbps: c.u32()?,
            ..Default::default()
        };
        let n = c.u8()?;
        c.skip(3)?;
        for _ in 0..n {
            h.refresh_mhz.push(c.u32()?);
        }
        h.name = c.string()?;
        h.app_version = c.string()?;
        let a = c.string()?;
        h.wifi_addrs = a.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
        Ok(h)
    }
}

pub fn encode_hello_host(name: &str, version: &str, session_id: &[u8; 16]) -> Vec<u8> {
    let mut b = Buf::default();
    b.bytes(MAGIC).u16(PROTO_MAJOR).u16(PROTO_MINOR).string(name).string(version).bytes(session_id);
    b.0
}

pub mod bye {
    pub const NORMAL: u32 = 0;
    pub const USER: u32 = 1;
    pub const VERSION: u32 = 2;
    pub const ERROR: u32 = 3;
    pub const HOST_SUSPEND: u32 = 4;
    pub const REPLACED: u32 = 5;
}

pub const PING_INTERVAL_MS: u64 = 1000;
pub const LINK_TIMEOUT_MS: u64 = 3000;
pub const RECONNECT_GRACE_MS: u64 = 30_000;
pub const SLEEP_GRACE_MS: u64 = 600_000;

pub fn encode_bye(reason: u32, text: &str) -> Vec<u8> {
    let mut b = Buf::default();
    b.u32(reason).string(text);
    b.0
}

#[derive(Debug, Clone, Default)]
pub struct Configure {
    pub config_id: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub codecs: u32,
    pub tile_size: u16,
    pub color: u8,
    pub scale_mode: u8,
    pub link_budget_kbps: u32,
}

impl Configure {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Buf::default();
        b.u32(self.config_id)
            .u32(self.width)
            .u32(self.height)
            .u32(self.refresh_mhz)
            .u32(self.codecs)
            .u16(self.tile_size)
            .u8(self.color)
            .u8(self.scale_mode)
            .u32(self.link_budget_kbps);
        b.0
    }
    pub fn decode(p: &[u8]) -> Result<Self> {
        let mut c = Cur::new(p);
        Ok(Configure {
            config_id: c.u32()?,
            width: c.u32()?,
            height: c.u32()?,
            refresh_mhz: c.u32()?,
            codecs: c.u32()?,
            tile_size: c.u16()?,
            color: c.u8()?,
            scale_mode: c.u8()?,
            link_budget_kbps: c.u32()?,
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FrameAck {
    pub frame_id: u32,
    pub received_us: u64,
    pub decoded_us: u64,
    pub presented_us: u64,
}

impl FrameAck {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Buf::default();
        b.u32(self.frame_id).u32(0).u64(self.received_us).u64(self.decoded_us).u64(self.presented_us);
        b.0
    }
    pub fn decode(p: &[u8]) -> Result<Self> {
        let mut c = Cur::new(p);
        let frame_id = c.u32()?;
        c.skip(4)?;
        Ok(FrameAck { frame_id, received_us: c.u64()?, decoded_us: c.u64()?, presented_us: c.u64()? })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TouchContact {
    pub id: u16,
    pub state: u8,
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
    pub major: f32,
}

#[derive(Debug, Clone, Default)]
pub struct Touch {
    pub time_us: u64,
    pub contacts: Vec<TouchContact>,
}

impl Touch {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Buf::default();
        b.u64(self.time_us).u8(self.contacts.len() as u8).bytes(&[0, 0, 0]);
        for t in &self.contacts {
            b.u16(t.id).u8(t.state).u8(0).f32(t.x).f32(t.y).f32(t.pressure).f32(t.major);
        }
        b.0
    }
    pub fn decode(p: &[u8]) -> Result<Self> {
        let mut c = Cur::new(p);
        let time_us = c.u64()?;
        let n = c.u8()?;
        c.skip(3)?;
        let mut contacts = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let id = c.u16()?;
            let state = c.u8()?;
            c.skip(1)?;
            contacts.push(TouchContact { id, state, x: c.f32()?, y: c.f32()?, pressure: c.f32()?, major: c.f32()? });
        }
        Ok(Touch { time_us, contacts })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Pen {
    pub time_us: u64,
    pub tool: u8,
    pub buttons: u8,
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
    pub tilt_x_deg: f32,
    pub tilt_y_deg: f32,
    pub distance: f32,
    pub rotation_deg: f32,
}

impl Pen {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Buf::default();
        b.u64(self.time_us)
            .u8(self.tool)
            .u8(self.buttons)
            .u16(0)
            .f32(self.x)
            .f32(self.y)
            .f32(self.pressure)
            .f32(self.tilt_x_deg)
            .f32(self.tilt_y_deg)
            .f32(self.distance)
            .f32(self.rotation_deg);
        b.0
    }
    pub fn decode(p: &[u8]) -> Result<Self> {
        let mut c = Cur::new(p);
        let time_us = c.u64()?;
        let tool = c.u8()?;
        let buttons = c.u8()?;
        c.skip(2)?;
        Ok(Pen {
            time_us,
            tool,
            buttons,
            x: c.f32()?,
            y: c.f32()?,
            pressure: c.f32()?,
            tilt_x_deg: c.f32()?,
            tilt_y_deg: c.f32()?,
            distance: c.f32()?,
            rotation_deg: c.f32()?,
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Key {
    pub time_us: u64,
    pub code: u32,
    pub pressed: bool,
}

impl Key {
    pub fn decode(p: &[u8]) -> Result<Self> {
        let mut c = Cur::new(p);
        Ok(Key { time_us: c.u64()?, code: c.u32()?, pressed: c.u8()? != 0 })
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Buf::default();
        b.u64(self.time_us).u32(self.code).u8(self.pressed as u8);
        b.0
    }
}

/// TILE / REFINE rectangle header (16 bytes), followed by data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TileHeader {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub encoding: u8,
    pub format: u8,
    pub raw_len: u32,
}

impl TileHeader {
    pub const LEN: usize = 16;
    pub fn write(&self, b: &mut Buf) {
        b.u16(self.x).u16(self.y).u16(self.w).u16(self.h).u8(self.encoding).u8(self.format).u16(0).u32(self.raw_len);
    }
    pub fn read(c: &mut Cur) -> Result<Self> {
        let x = c.u16()?;
        let y = c.u16()?;
        let w = c.u16()?;
        let h = c.u16()?;
        let encoding = c.u8()?;
        let format = c.u8()?;
        c.skip(2)?;
        Ok(TileHeader { x, y, w, h, encoding, format, raw_len: c.u32()? })
    }
}

pub fn now_us() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_roundtrip_and_layout() {
        let h = HelloDevice {
            major: 0,
            minor: 1,
            panel_width: 2200,
            panel_height: 1440,
            codecs: codec::TILE_RAW | codec::TILE_LZ4,
            refresh_mhz: vec![60000, 90000],
            name: "Test".into(),
            app_version: "0".into(),
            ..Default::default()
        };
        let e = h.encode();
        // 44-byte fixed part + 2 refresh rates + 3 strings
        assert_eq!(e.len(), 44 + 8 + 2 + 4 + 2 + 1 + 2);
        let d = HelloDevice::decode(&e).unwrap();
        assert_eq!(d.panel_width, 2200);
        assert_eq!(d.refresh_mhz, vec![60000, 90000]);
        assert_eq!(d.name, "Test");
    }

    #[test]
    fn sizes_match_c_header() {
        assert_eq!(Configure::default().encode().len(), 28);
        assert_eq!(FrameAck::default().encode().len(), 32);
        assert_eq!(Pen::default().encode().len(), 40);
        assert_eq!(Key::default().encode().len(), 13);
        let t = Touch { time_us: 1, contacts: vec![TouchContact::default(); 2] };
        assert_eq!(t.encode().len(), 12 + 40);
        let mut b = Buf::default();
        TileHeader::default().write(&mut b);
        assert_eq!(b.0.len(), TileHeader::LEN);
    }

    #[test]
    fn pen_roundtrip() {
        let p = Pen { time_us: 5, tool: 1, buttons: 3, x: 1.5, y: 2.5, pressure: 0.5, tilt_x_deg: 10.0, ..Default::default() };
        assert_eq!(Pen::decode(&p.encode()).unwrap(), p);
    }
}
