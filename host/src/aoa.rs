//! USB transport via Android Open Accessory (AOA), using `nusb` (pure Rust).
//!
//! An Android tablet in its normal USB mode (MTP, maybe adb) is switched
//! into accessory mode with three vendor control requests (GET_PROTOCOL,
//! SEND_STRING ×6, START). It then re-enumerates as Google's accessory
//! device (18d1:2d00, or 2d01 with adb kept), whose first interface has a
//! bulk IN/OUT pair that carries the framed protocol, exactly like TCP. The
//! Inkwire app opens it from `USB_ACCESSORY_ATTACHED` (matching the
//! manufacturer/model strings below).
//!
//! Switching costs the tablet its MTP connection while Inkwire runs, so we
//! only switch tablets the user has chosen ("paired", saved in host.conf)
//! or ones already in accessory mode; the tray offers unpaired Android
//! devices.

use crate::transport::Link;
use anyhow::{Context, Result, bail};
use log::{debug, info};
use nusb::MaybeFuture;
use nusb::descriptors::TransferType;
use nusb::transfer::{Bulk, ControlIn, ControlOut, ControlType, Direction, In, Out, Recipient};
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const MANUFACTURER: &str = "Inkwire";
pub const MODEL: &str = "InkwireDesktop";
const DESCRIPTION: &str = "Inkwire desktop";
const VERSION: &str = "1";
const URI: &str = "https://github.com/BlaiseRideout/inkwire";

const GOOGLE: u16 = 0x18d1;
/// Accessory-mode product IDs: 2d00 accessory, 2d01 accessory + adb
/// (2d02-2d05 add audio, which we don't request).
fn is_accessory(vid: u16, pid: u16) -> bool {
    vid == GOOGLE && (0x2d00..=0x2d05).contains(&pid)
}

const GET_PROTOCOL: u8 = 51;
const SEND_STRING: u8 = 52;
const START: u8 = 53;

/// An Android device on USB, not (yet) in accessory mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// USB serial number (same as adb's serial).
    pub serial: String,
    pub name: String,
}

/// Looks like an Android device: has an adb (ff/42/01), MTP/PTP (06/01/01)
/// or MTP-as-vendor-class interface.
fn looks_android(d: &nusb::DeviceInfo) -> bool {
    d.interfaces().any(|i| {
        (i.class(), i.subclass(), i.protocol()) == (0xff, 0x42, 0x01)
            || (i.class(), i.subclass(), i.protocol()) == (0x06, 0x01, 0x01)
            || i.interface_string().is_some_and(|s| s == "MTP")
    })
}

fn list() -> Vec<nusb::DeviceInfo> {
    nusb::list_devices()
        .wait()
        .map(|it| it.collect())
        .unwrap_or_default()
}

/// Android devices that could be switched to accessory mode.
pub fn candidates() -> Vec<Candidate> {
    list()
        .iter()
        .filter(|d| !is_accessory(d.vendor_id(), d.product_id()) && looks_android(d))
        .filter_map(|d| {
            let serial = d.serial_number()?.to_string();
            let name = match (d.manufacturer_string(), d.product_string()) {
                (_, Some(p)) if !p.is_empty() => p.to_string(),
                (Some(m), _) => m.to_string(),
                _ => format!("{:04x}:{:04x}", d.vendor_id(), d.product_id()),
            };
            Some(Candidate { serial, name })
        })
        .collect()
}

/// Is a tablet we may use reachable over AOA (already in accessory mode, or
/// a paired one waiting to be switched)?
pub fn available(paired: &[String]) -> bool {
    list().iter().any(|d| {
        is_accessory(d.vendor_id(), d.product_id())
            || (looks_android(d)
                && d.serial_number()
                    .is_some_and(|s| paired.iter().any(|p| p == s)))
    })
}

/// Open a device that is already in accessory mode (never switches one).
pub fn open_existing() -> Option<Result<Link>> {
    list()
        .into_iter()
        .find(|d| is_accessory(d.vendor_id(), d.product_id()))
        .map(|d| open_accessory(&d))
}

/// Connect over AOA: use a device already in accessory mode, else switch a
/// paired one (by USB serial) and wait for it to come back.
pub fn connect(paired: &[String]) -> Result<Link> {
    if let Some(d) = list()
        .into_iter()
        .find(|d| is_accessory(d.vendor_id(), d.product_id()))
    {
        return open_accessory(&d);
    }
    let Some(d) = list().into_iter().find(|d| {
        looks_android(d)
            && d.serial_number()
                .is_some_and(|s| paired.iter().any(|p| p == s))
    }) else {
        bail!("no paired tablet on USB");
    };
    switch_to_accessory(&d)?;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        if let Some(d) = list()
            .into_iter()
            .find(|d| is_accessory(d.vendor_id(), d.product_id()))
        {
            // Give udev a moment to apply permissions to the new node.
            std::thread::sleep(Duration::from_millis(300));
            return open_accessory(&d);
        }
    }
    bail!("the tablet didn't come back in accessory mode (is the Inkwire app installed?)")
}

fn hint(e: nusb::Error) -> anyhow::Error {
    if e.kind() == nusb::ErrorKind::PermissionDenied {
        anyhow::anyhow!(
            "{e}: no permission to open the tablet's USB device (run `install.sh --usb` to add the udev rule)"
        )
    } else {
        e.into()
    }
}

fn switch_to_accessory(info: &nusb::DeviceInfo) -> Result<()> {
    let dev = info.open().wait().map_err(hint)?;
    let t = Duration::from_millis(1000);
    let proto = dev
        .control_in(
            ControlIn {
                control_type: ControlType::Vendor,
                recipient: Recipient::Device,
                request: GET_PROTOCOL,
                value: 0,
                index: 0,
                length: 2,
            },
            t,
        )
        .wait()
        .context("AOA GET_PROTOCOL")?;
    let version = proto.first().copied().unwrap_or(0) as u16
        | (proto.get(1).copied().unwrap_or(0) as u16) << 8;
    if version < 1 {
        bail!("device doesn't support Android Open Accessory");
    }
    for (i, s) in [MANUFACTURER, MODEL, DESCRIPTION, VERSION, URI, ""]
        .iter()
        .enumerate()
    {
        let mut data = s.as_bytes().to_vec();
        data.push(0);
        dev.control_out(
            ControlOut {
                control_type: ControlType::Vendor,
                recipient: Recipient::Device,
                request: SEND_STRING,
                value: 0,
                index: i as u16,
                data: &data,
            },
            t,
        )
        .wait()
        .with_context(|| format!("AOA SEND_STRING {i}"))?;
    }
    dev.control_out(
        ControlOut {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request: START,
            value: 0,
            index: 0,
            data: &[],
        },
        t,
    )
    .wait()
    .context("AOA START")?;
    info!(
        "switched {} to accessory mode (AOA v{version})",
        info.product_string().unwrap_or("the tablet")
    );
    Ok(())
}

fn open_accessory(info: &nusb::DeviceInfo) -> Result<Link> {
    let dev = info.open().wait().map_err(hint)?;
    let cfg = dev
        .active_configuration()
        .context("reading the accessory's configuration")?;
    // The accessory interface: the first one with a bulk IN and a bulk OUT endpoint.
    let mut found = None;
    for intf in cfg.interfaces() {
        for alt in intf.alt_settings() {
            let bulk = |dir: Direction| {
                alt.endpoints()
                    .find(|e| e.transfer_type() == TransferType::Bulk && e.direction() == dir)
                    .map(|e| e.address())
            };
            if let (Some(i), Some(o)) = (bulk(Direction::In), bulk(Direction::Out)) {
                found = Some((intf.interface_number(), i, o));
                break;
            }
        }
        if found.is_some() {
            break;
        }
    }
    let (num, ep_in, ep_out) = found.context("accessory has no bulk endpoints")?;
    let intf = dev.detach_and_claim_interface(num).wait().map_err(hint)?;
    debug!(
        "AOA interface {num}: in {ep_in:#04x} out {ep_out:#04x}, speed {:?}",
        dev.speed()
    );
    let reader = intf
        .endpoint::<Bulk, In>(ep_in)?
        .reader(16 * 1024)
        .with_num_transfers(8)
        .with_read_timeout(Duration::from_millis(250));
    let writer = intf
        .endpoint::<Bulk, Out>(ep_out)?
        .writer(64 * 1024)
        .with_num_transfers(4)
        .with_write_timeout(Duration::from_millis(250));
    let stop = Arc::new(AtomicBool::new(false));
    info!(
        "connected over USB accessory ({:?} speed)",
        dev.speed()
            .map(|s| format!("{s:?}"))
            .unwrap_or_else(|| "unknown".into())
    );
    Ok(Link {
        reader: Box::new(StopRead {
            inner: reader,
            stop: stop.clone(),
        }),
        writer: Box::new(StopWrite {
            inner: writer,
            stop: stop.clone(),
        }),
        kind: "aoa",
        shutdown: Box::new(move || stop.store(true, Ordering::SeqCst)),
    })
}

/// nusb's blocking reader/writer, retried across short timeouts so a
/// `shutdown()` from another thread can end them (USB has no socket shutdown).
struct StopRead {
    inner: nusb::io::EndpointRead<Bulk>,
    stop: Arc<AtomicBool>,
}

impl Read for StopRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            match self.inner.read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
                r => return r,
            }
        }
    }
}

/// How long a USB write may make no progress before the link counts as dead
/// (the same limit as the heartbeat's silence timeout).
const WRITE_STALL: Duration = Duration::from_millis(crate::proto::LINK_TIMEOUT_MS);

struct StopWrite {
    inner: nusb::io::EndpointWrite<Bulk>,
    stop: Arc<AtomicBool>,
}

impl StopWrite {
    /// Retry `f` across nusb's short timeouts. Gives up once the tablet has
    /// taken nothing for `WRITE_STALL`: when the app is closed or killed the
    /// accessory stays attached but nobody reads, so a write would otherwise
    /// wait forever, holding the writer lock, and neither the heartbeat nor
    /// "End session" could get past it.
    fn retry<T>(
        &mut self,
        mut f: impl FnMut(&mut nusb::io::EndpointWrite<Bulk>) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let start = Instant::now();
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            match f(&mut self.inner) {
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    if start.elapsed() >= WRITE_STALL {
                        self.stop.store(true, Ordering::SeqCst);
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!(
                                "the tablet read nothing over USB for {} ms",
                                WRITE_STALL.as_millis()
                            ),
                        ));
                    }
                }
                r => return r,
            }
        }
    }
}

impl Write for StopWrite {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.retry(|w| w.write(buf))
    }
    /// End with a short or zero-length packet, so the tablet's read
    /// completes even when a message ends on a packet boundary.
    fn flush(&mut self) -> std::io::Result<()> {
        self.retry(|w| w.flush_end())
    }
}
