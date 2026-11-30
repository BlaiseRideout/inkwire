//! Desktop suspend handling via systemd-logind (D-Bus, `zbus`): hold a
//! "delay" sleep inhibitor so we get a moment to tell the tablet (BYE 4)
//! before the machine sleeps, and reconnect after resume.

use crate::session::Control;
use anyhow::Result;
use log::{info, warn};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedFd;

pub fn watch(ctl: Arc<Control>) -> Result<()> {
    let conn = Connection::system()?;
    let proxy = Proxy::new(
        &conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    let inhibit = |p: &Proxy| -> Option<OwnedFd> {
        match p.call(
            "Inhibit",
            &(
                "sleep",
                "Inkwire",
                "Tell the tablet the desktop is going to sleep",
                "delay",
            ),
        ) {
            Ok(fd) => Some(fd),
            Err(e) => {
                warn!("could not take a sleep inhibitor: {e}");
                None
            }
        }
    };
    let mut lock = inhibit(&proxy);
    let signals = proxy.receive_signal("PrepareForSleep")?;
    std::thread::Builder::new()
        .name("inkwire-sleep".into())
        .spawn(move || {
            for msg in signals {
                let Ok(going) = msg.body().deserialize::<bool>() else {
                    continue;
                };
                if going {
                    info!("desktop is going to sleep");
                    ctl.suspend_handled.store(false, Ordering::SeqCst);
                    ctl.suspend.store(true, Ordering::SeqCst);
                    // Give the session up to 1.5 s to send BYE 4, then let the system sleep.
                    let t = Instant::now();
                    while !ctl.suspend_handled.load(Ordering::SeqCst)
                        && t.elapsed() < Duration::from_millis(1500)
                    {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    drop(lock.take());
                } else {
                    info!("desktop resumed");
                    ctl.suspend.store(false, Ordering::SeqCst);
                    lock = inhibit(&proxy);
                }
            }
        })?;
    Ok(())
}
