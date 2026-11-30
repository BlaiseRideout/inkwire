//! System tray icon (StatusNotifierItem via `ksni`; shown by Waybar's tray,
//! KDE, GNOME with the AppIndicator extension, ...). Shows the connection
//! status and offers "End session" and "Quit" behind a confirmation submenu,
//! so they can't be hit by a stray click.

use crate::session::Control;
use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, MenuItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

struct Tray {
    ctl: Arc<Control>,
    status: crate::session::Status,
    idle: bool,
    monitor: bool,
    autostart: bool,
    prefer_quality: bool,
    stats: Vec<String>,
    usb_candidates: Vec<crate::aoa::Candidate>,
}

impl ksni::Tray for Tray {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "inkwire".into()
    }
    fn title(&self) -> String {
        "Inkwire".into()
    }
    // A flat white glyph drawn here rather than a theme icon, so it matches
    // monochrome bars (Waybar/Noctalia style) whatever the icon theme;
    // dimmed while no tablet is connected.
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let alpha = if self.status.connected { 1.0 } else { 0.55 };
        [22, 32, 44, 64]
            .into_iter()
            .map(|px| glyph(px, alpha))
            .collect()
    }
    // Always Active: Passive tells hosts the item may be hidden, and Noctalia
    // (hide_passive) and Waybar (show-passive-items = false) hide it by
    // default. The tray is how a session is started, so it must stay
    // visible while idle; the dimmed glyph already shows "no tablet".
    fn status(&self) -> ksni::Status {
        ksni::Status::Active
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Inkwire".into(),
            description: self.summary(),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = vec![
            StandardItem {
                label: self.summary(),
                enabled: false,
                ..Default::default()
            }
            .into(),
        ];
        if self.status.connected {
            for line in [&self.status.link, &self.status.detail] {
                if !line.is_empty() {
                    items.push(
                        StandardItem {
                            label: line.clone(),
                            enabled: false,
                            ..Default::default()
                        }
                        .into(),
                    );
                }
            }
        }
        if self.status.connected && !self.stats.is_empty() {
            items.push(
                SubMenu {
                    label: "Stats".into(),
                    submenu: self
                        .stats
                        .iter()
                        .map(|l| {
                            StandardItem {
                                label: l.clone(),
                                enabled: false,
                                ..Default::default()
                            }
                            .into()
                        })
                        .collect(),
                    ..Default::default()
                }
                .into(),
            );
        }
        for c in &self.usb_candidates {
            let serial = c.serial.clone();
            items.push(
                StandardItem {
                    label: format!("Use {} over USB", c.name),
                    activate: Box::new(move |t: &mut Self| t.ctl.pair_aoa(&serial)),
                    ..Default::default()
                }
                .into(),
            );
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
        } else if self.status.connected || self.monitor {
            // Only while there is a session (connected, or the monitor is
            // kept while reconnecting). While just waiting for the tablet
            // there is nothing to end.
            items.push(
                SubMenu {
                    label: "End session…".into(),
                    submenu: vec![
                        StandardItem {
                            label: "Yes, end and remove monitor".into(),
                            activate: Box::new(|t: &mut Self| {
                                t.ctl.end.store(true, Ordering::SeqCst)
                            }),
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
            StandardItem {
                label: "When the link is busy:".into(),
                enabled: false,
                ..Default::default()
            }
            .into(),
        );
        items.push(
            RadioGroup {
                selected: self.prefer_quality as usize,
                select: Box::new(|t: &mut Self, i| {
                    t.prefer_quality = i == 1;
                    t.ctl.set_prefer_quality(i == 1);
                }),
                options: vec![
                    RadioItem {
                        label: "Responsiveness: keep refresh".into(),
                        ..Default::default()
                    },
                    RadioItem {
                        label: "Quality: drop to 60 Hz".into(),
                        ..Default::default()
                    },
                ],
            }
            .into(),
        );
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
            format!("Connected to {}", s.device)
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
    let handle = Tray {
        ctl: ctl.clone(),
        status: Default::default(),
        idle: false,
        monitor: false,
        autostart: crate::autostart::is_enabled(),
        prefer_quality: ctl.prefer_quality.load(Ordering::SeqCst),
        stats: Vec::new(),
        usb_candidates: Vec::new(),
    }
    .assume_sni_available(true)
    .spawn()
    .map_err(|e| anyhow::anyhow!("starting tray icon: {e}"))?;
    std::thread::Builder::new()
        .name("inkwire-tray".into())
        .spawn(move || {
            loop {
                let status = ctl.status.lock().unwrap().clone();
                let idle = ctl.idle.load(Ordering::SeqCst);
                let monitor = ctl.monitor.load(Ordering::SeqCst);
                let autostart = crate::autostart::is_enabled();
                let prefer_quality = ctl.prefer_quality.load(Ordering::SeqCst);
                let stats = ctl.stats.lock().unwrap().clone();
                let usb_candidates = ctl.aoa_candidates.lock().unwrap().clone();
                if handle
                    .update(|t| {
                        t.status = status;
                        t.idle = idle;
                        t.monitor = monitor;
                        t.autostart = autostart;
                        t.prefer_quality = prefer_quality;
                        t.stats = stats;
                        t.usb_candidates = usb_candidates;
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

/// Draw the tray glyph at `px` x `px`: a landscape tablet outline with a pen
/// crossing its lower right corner. 4x4 supersampled for anti-aliasing.
fn glyph(px: i32, alpha: f32) -> ksni::Icon {
    // Shapes in a 0..1 unit square.
    fn rounded_rect_dist(x: f32, y: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
        let qx = (x - cx).abs() - (hw - r);
        let qy = (y - cy).abs() - (hh - r);
        let ox = qx.max(0.0);
        let oy = qy.max(0.0);
        (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
    }
    fn segment_dist(x: f32, y: f32, (ax, ay): (f32, f32), (bx, by): (f32, f32)) -> f32 {
        let (px, py, dx, dy) = (x - ax, y - ay, bx - ax, by - ay);
        let t = ((px * dx + py * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        ((px - t * dx).powi(2) + (py - t * dy).powi(2)).sqrt()
    }
    let stroke = 0.075_f32.max(1.6 / px as f32);
    let inside = |x: f32, y: f32| -> bool {
        // Tablet outline, with a gap where the pen crosses it.
        let d = rounded_rect_dist(x, y, 0.44, 0.48, 0.38, 0.29, 0.08);
        let pen_a = (0.95, 0.12);
        let pen_b = (0.52, 0.66);
        let pen = segment_dist(x, y, pen_a, pen_b);
        let gap = pen < stroke * 2.2;
        (d.abs() < stroke / 2.0 && !gap) || pen < stroke * 0.85
    };
    let n = 4;
    let mut data = Vec::with_capacity((px * px * 4) as usize);
    for j in 0..px {
        for i in 0..px {
            let mut hits = 0;
            for sj in 0..n {
                for si in 0..n {
                    let x = (i as f32 + (si as f32 + 0.5) / n as f32) / px as f32;
                    let y = (j as f32 + (sj as f32 + 0.5) / n as f32) / px as f32;
                    hits += inside(x, y) as u32;
                }
            }
            let a = (hits as f32 / (n * n) as f32 * alpha * 255.0).round() as u8;
            data.extend_from_slice(&[a, 255, 255, 255]);
        }
    }
    ksni::Icon {
        width: px,
        height: px,
        data,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn glyph_has_ink_and_transparency() {
        let icon = super::glyph(22, 1.0);
        assert_eq!(icon.data.len(), 22 * 22 * 4);
        let alphas: Vec<u8> = icon.data.chunks(4).map(|p| p[0]).collect();
        assert!(alphas.contains(&255));
        assert!(alphas.iter().filter(|&&a| a == 0).count() > 22 * 22 / 2);
    }
}
