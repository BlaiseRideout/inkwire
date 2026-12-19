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

const ICON_SIZES: [i32; 4] = [22, 32, 44, 64];

struct Tray {
    ctl: Arc<Control>,
    status: crate::session::Status,
    idle: bool,
    monitor: bool,
    autostart: bool,
    prefer_quality: bool,
    step_down: crate::rate::StepDown,
    stripe: bool,
    native_mhz: u32,
    stats: Vec<String>,
    usb_candidates: Vec<crate::aoa::Candidate>,
    /// A new version was installed; it takes over when the session ends.
    update_pending: bool,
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
        ICON_SIZES.into_iter().map(|px| glyph(px, alpha)).collect()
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
        if self.update_pending {
            items.push(
                StandardItem {
                    label: "Update installed: applies when this session ends".into(),
                    enabled: false,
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
                        label: "Quality: lower the frame rate".into(),
                        ..Default::default()
                    },
                ],
            }
            .into(),
        );
        // How quality lowers the frame rate (only used under quality).
        let q = self.prefer_quality;
        let opts = crate::rate::StepDown::options(self.native_mhz);
        let cur = self.step_down.effective(self.native_mhz);
        let labels: Vec<RadioItem> = opts
            .iter()
            .map(|m| RadioItem {
                label: m.label(self.native_mhz),
                ..Default::default()
            })
            .collect();
        items.push(
            SubMenu {
                label: "Lower the frame rate by…".into(),
                enabled: q,
                submenu: vec![
                    RadioGroup {
                        selected: opts.iter().position(|m| *m == cur).unwrap_or(0),
                        select: Box::new(move |t: &mut Self, i| {
                            let m = crate::rate::StepDown::options(t.native_mhz)
                                .get(i)
                                .copied()
                                .unwrap_or_default();
                            t.step_down = m;
                            t.ctl.set_step_down(m);
                        }),
                        options: labels,
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
        );
        items.push(
            CheckmarkItem {
                label: "Split frames across USB and Wi-Fi".into(),
                checked: self.stripe,
                activate: Box::new(|t: &mut Self| {
                    t.stripe = !t.stripe;
                    t.ctl.set_stripe(t.stripe);
                }),
                ..Default::default()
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
        step_down: ctl.step_down(),
        stripe: ctl.stripe.load(Ordering::SeqCst),
        native_mhz: 0,
        stats: Vec::new(),
        usb_candidates: Vec::new(),
        update_pending: false,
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
                let step_down = ctl.step_down();
                let stripe = ctl.stripe.load(Ordering::SeqCst);
                let native_mhz = ctl.native_mhz.load(Ordering::SeqCst);
                let stats = ctl.stats.lock().unwrap().clone();
                let usb_candidates = ctl.aoa_candidates.lock().unwrap().clone();
                let update_pending = crate::restart::requested();
                if handle
                    .update(|t| {
                        t.status = status;
                        t.idle = idle;
                        t.monitor = monitor;
                        t.autostart = autostart;
                        t.prefer_quality = prefer_quality;
                        t.step_down = step_down;
                        t.stripe = stripe;
                        t.native_mhz = native_mhz;
                        t.stats = stats;
                        t.usb_candidates = usb_candidates;
                        t.update_pending = update_pending;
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
    // Artwork coordinates are relative to the center of the tablet.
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
    let (tablet_half_width, tablet_half_height) = (0.38, 0.29);
    let (tablet_stroke, pen_radius) = (stroke / 2.0, stroke * 0.85);
    let pen_a: (f32, f32) = (0.51, -0.36);
    let pen_b: (f32, f32) = (0.08, 0.18);

    // Center the combined painted bounds, including the stroke and pen caps.
    let tablet_right = tablet_half_width + tablet_stroke;
    let tablet_bottom = tablet_half_height + tablet_stroke;
    let left = (-tablet_right).min(pen_a.0.min(pen_b.0) - pen_radius);
    let right = tablet_right.max(pen_a.0.max(pen_b.0) + pen_radius);
    let top = (-tablet_bottom).min(pen_a.1.min(pen_b.1) - pen_radius);
    let bottom = tablet_bottom.max(pen_a.1.max(pen_b.1) + pen_radius);
    let center_x = (left + right) / 2.0;
    let center_y = (top + bottom) / 2.0;

    let inside = |x: f32, y: f32| -> bool {
        // Tablet outline, with a gap where the pen crosses it.
        let d = rounded_rect_dist(x, y, 0.0, 0.0, tablet_half_width, tablet_half_height, 0.08);
        let pen = segment_dist(x, y, pen_a, pen_b);
        let gap = pen < stroke * 2.2;
        (d.abs() < tablet_stroke && !gap) || pen < pen_radius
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
                    hits += inside(x - 0.5 + center_x, y - 0.5 + center_y) as u32;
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

    #[test]
    fn glyph_has_balanced_margins_at_every_tray_size() {
        for size in super::ICON_SIZES {
            let icon = super::glyph(size, 1.0);
            let (mut left, mut right, mut top, mut bottom) = (size, 0, size, 0);
            for (i, pixel) in icon.data.as_chunks::<4>().0.iter().enumerate() {
                if pixel[0] != 0 {
                    let (x, y) = (i as i32 % size, i as i32 / size);
                    left = left.min(x);
                    right = right.max(x);
                    top = top.min(y);
                    bottom = bottom.max(y);
                }
            }
            // Supersampling can round the visible edge to an adjacent pixel.
            assert!((left - (size - 1 - right)).abs() <= 1, "size {size}");
            assert!((top - (size - 1 - bottom)).abs() <= 1, "size {size}");
        }
    }
}
