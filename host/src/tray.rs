//! System tray icon (StatusNotifierItem via `ksni`; shown by Waybar's tray,
//! KDE, GNOME with the AppIndicator extension, ...). Shows the connection
//! status and offers "End session" and "Quit" behind a confirmation submenu,
//! so they can't be hit by a stray click.

use crate::session::Control;
use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, MenuItem, StandardItem, SubMenu};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

struct Tray {
    ctl: Arc<Control>,
    status: crate::session::Status,
    idle: bool,
    autostart: bool,
}

impl ksni::Tray for Tray {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "inkwire".into()
    }
    fn title(&self) -> String {
        "Inkwire".into()
    }
    fn icon_name(&self) -> String {
        "input-tablet".into()
    }
    fn status(&self) -> ksni::Status {
        if self.status.connected { ksni::Status::Active } else { ksni::Status::Passive }
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: "Inkwire".into(), description: self.summary(), ..Default::default() }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = vec![
            StandardItem { label: self.summary(), enabled: false, ..Default::default() }.into(),
        ];
        if !self.status.detail.is_empty() && self.status.connected {
            items.push(StandardItem { label: self.status.detail.clone(), enabled: false, ..Default::default() }.into());
        }
        items.push(MenuItem::Separator);
        if self.idle {
            items.push(
                StandardItem {
                    label: "Start session".into(),
                    activate: Box::new(|t: &mut Self| t.ctl.connect.store(true, Ordering::SeqCst)),
                    ..Default::default()
                }
                .into(),
            );
        } else {
            items.push(
                SubMenu {
                    label: "End session…".into(),
                    submenu: vec![
                        StandardItem {
                            label: "Yes, end the session and remove the monitor".into(),
                            activate: Box::new(|t: &mut Self| t.ctl.end.store(true, Ordering::SeqCst)),
                            ..Default::default()
                        }
                        .into(),
                    ],
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(MenuItem::Separator);
        items.push(
            CheckmarkItem {
                label: "Launch at login".into(),
                checked: self.autostart,
                activate: Box::new(|t: &mut Self| {
                    let on = !t.autostart;
                    match crate::autostart::set(on) {
                        Ok(()) => t.autostart = on,
                        Err(e) => log::warn!("could not change launch at login: {e:#}"),
                    }
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            SubMenu {
                label: "Quit Inkwire…".into(),
                submenu: vec![
                    StandardItem {
                        label: "Yes, quit".into(),
                        activate: Box::new(|t: &mut Self| {
                            t.ctl.end.store(true, Ordering::SeqCst);
                            t.ctl.quit.store(true, Ordering::SeqCst);
                        }),
                        ..Default::default()
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

impl Tray {
    fn summary(&self) -> String {
        let s = &self.status;
        if s.connected {
            format!("Connected to {} over {}", s.device, s.link)
        } else if self.idle {
            "Session ended".into()
        } else if !s.detail.is_empty() {
            s.detail.clone()
        } else {
            "Waiting for the tablet".into()
        }
    }
}

/// Start the tray and keep it in sync with `ctl` (polls once a second).
pub fn spawn(ctl: Arc<Control>) -> anyhow::Result<()> {
    // assume_sni_available: keep the item exported even if no tray host
    // (e.g. Waybar) is running yet, so it shows up when one starts.
    let handle = Tray { ctl: ctl.clone(), status: Default::default(), idle: false, autostart: crate::autostart::is_enabled() }
        .assume_sni_available(true)
        .spawn()
        .map_err(|e| anyhow::anyhow!("starting tray icon: {e}"))?;
    std::thread::Builder::new().name("inkwire-tray".into()).spawn(move || {
        loop {
            let status = ctl.status.lock().unwrap().clone();
            let idle = ctl.idle.load(Ordering::SeqCst);
            let autostart = crate::autostart::is_enabled();
            if handle.update(|t| {
                t.status = status;
                t.idle = idle;
                t.autostart = autostart;
            })
            .is_none()
            {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    })?;
    Ok(())
}
