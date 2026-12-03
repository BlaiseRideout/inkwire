//! Wi-Fi discovery over mDNS/DNS-SD (PROTOCOL.md §1.2), so nobody types
//! addresses:
//! - The host advertises `_inkwire-host._tcp` (TXT `v`, `id`, `name`). The
//!   tablet app lists these and picks one: the last one it used, or the only
//!   one it sees, or the one the user taps.
//! - The tablet advertises `_inkwire._tcp` with TXT `host=<id>` naming the
//!   host it picked. The host connects only to tablets that picked it, so two
//!   computers on one network don't fight over a tablet.

use log::{info, warn};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

pub const HOST_SERVICE: &str = "_inkwire-host._tcp.local.";
pub const DEVICE_SERVICE: &str = "_inkwire._tcp.local.";

/// A tablet seen on the network.
#[derive(Clone, Debug, PartialEq)]
pub struct Tablet {
    pub name: String,
    /// `ip:port` to connect to, IPv4 first.
    pub addrs: Vec<String>,
    /// Id of the host the tablet picked ("" if none yet).
    pub host: String,
}

pub struct Discovery {
    _daemon: ServiceDaemon,
    id: String,
    tablets: Arc<Mutex<HashMap<String, Tablet>>>,
}

impl Discovery {
    /// Starts advertising this host and browsing for tablets.
    pub fn start(id: &str, name: &str) -> anyhow::Result<Self> {
        let daemon = ServiceDaemon::new()?;
        // Our own `.local` name, distinct from the one avahi may publish for
        // this machine, so the two never answer for the same record.
        let host_name = format!("{}-inkwire.local.", sanitize(name));
        let props = [("v", "0.1"), ("id", id), ("name", name)];
        let svc = ServiceInfo::new(
            HOST_SERVICE,
            name,
            &host_name,
            (),
            crate::proto::DEFAULT_PORT,
            &props[..],
        )?
        .enable_addr_auto();
        daemon.register(svc)?;
        info!("advertising this computer on the network as \"{name}\"");

        let tablets = Arc::new(Mutex::new(HashMap::new()));
        let rx = daemon.browse(DEVICE_SERVICE)?;
        let t = tablets.clone();
        std::thread::Builder::new()
            .name("inkwire-mdns".into())
            .spawn(move || {
                while let Ok(ev) = rx.recv() {
                    match ev {
                        ServiceEvent::ServiceResolved(s) => {
                            let mut ips: Vec<IpAddr> = s
                                .addresses
                                .iter()
                                .map(|a| a.to_ip_addr())
                                .filter(usable)
                                .collect();
                            ips.sort_by_key(|ip| (ip.is_ipv6(), *ip));
                            let tablet = Tablet {
                                name: s
                                    .txt_properties
                                    .get_property_val_str("name")
                                    .map(String::from)
                                    .unwrap_or_else(|| {
                                        mdns_sd::instance_name_unescaped(&s.fullname)
                                    }),
                                addrs: ips.iter().map(|ip| fmt_addr(*ip, s.port)).collect(),
                                host: s
                                    .txt_properties
                                    .get_property_val_str("host")
                                    .unwrap_or("")
                                    .to_string(),
                            };
                            let mut map = t.lock().unwrap();
                            if map.get(&s.fullname) != Some(&tablet) {
                                info!(
                                    "tablet \"{}\" on the network at {} (picked host: {})",
                                    tablet.name,
                                    tablet.addrs.join(", "),
                                    if tablet.host.is_empty() {
                                        "none"
                                    } else {
                                        &tablet.host
                                    }
                                );
                                map.insert(s.fullname.clone(), tablet);
                            }
                        }
                        ServiceEvent::ServiceRemoved(_, fullname) => {
                            if let Some(tab) = t.lock().unwrap().remove(&fullname) {
                                info!("tablet \"{}\" left the network", tab.name);
                            }
                        }
                        _ => {}
                    }
                }
            })?;
        Ok(Self {
            _daemon: daemon,
            id: id.to_string(),
            tablets,
        })
    }

    /// Addresses of tablets that picked this host, to connect to over Wi-Fi.
    pub fn addrs_for_us(&self) -> Vec<String> {
        let map = self.tablets.lock().unwrap();
        let mut v: Vec<&Tablet> = map.values().filter(|t| t.host == self.id).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v.into_iter()
            .flat_map(|t| t.addrs.iter().cloned())
            .collect()
    }

    /// Tablets on the network that picked another host (for status text).
    pub fn others(&self) -> Vec<String> {
        let map = self.tablets.lock().unwrap();
        map.values()
            .filter(|t| t.host != self.id)
            .map(|t| t.name.clone())
            .collect()
    }
}

/// Loopback and link-local IPv6 (needs a scope id) can't be dialled as-is.
fn usable(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_unspecified(),
        IpAddr::V6(v6) => {
            !v6.is_loopback() && !v6.is_unspecified() && (v6.segments()[0] & 0xffc0) != 0xfe80
        }
    }
}

fn fmt_addr(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("{v4}:{port}"),
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    }
}

/// A DNS label from the machine's name: letters, digits and '-'.
fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let s = s.trim_matches('-');
    if s.is_empty() {
        "inkwire".into()
    } else {
        s.chars().take(40).collect()
    }
}

/// This host's stable discovery id, created on first use and kept in host.conf.
pub fn host_id() -> String {
    if let Some(id) = crate::settings::host_id() {
        return id;
    }
    let mut b = [0u8; 8];
    if let Err(e) = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b))
    {
        warn!("no /dev/urandom ({e}); using the time for the host id");
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        b = t.to_le_bytes();
    }
    let id: String = b.iter().map(|x| format!("{x:02x}")).collect();
    crate::settings::set_host_id(&id);
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_addresses() {
        assert_eq!(sanitize("nhuto"), "nhuto");
        assert_eq!(sanitize("my box.lan"), "my-box-lan");
        assert_eq!(sanitize("..."), "inkwire");
        assert_eq!(
            fmt_addr("192.168.1.5".parse().unwrap(), 47820),
            "192.168.1.5:47820"
        );
        assert_eq!(fmt_addr("fd00::5".parse().unwrap(), 1), "[fd00::5]:1");
        assert!(!usable(&"fe80::1".parse().unwrap()));
        assert!(usable(&"fd00::1".parse().unwrap()));
        assert!(!usable(&"127.0.0.1".parse().unwrap()));
    }
}
