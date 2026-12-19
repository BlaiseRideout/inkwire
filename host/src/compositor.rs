//! Compositor integration: create a headless output sized for the tablet,
//! map the virtual input devices to it, and remove it on exit.
//!
//! - Sway: IPC via the `swayipc` crate (`create_output`, `output X unplug`).
//! - Hyprland: its request socket directly (`output create headless NAME`,
//!   `eval hl.monitor{...}` / `eval hl.device{...}` on Lua-configured
//!   Hyprland (0.55+), `keyword ...` on older versions, `output remove NAME`).
//!   The `hyprland` crate's 0.3 API can't name outputs and pulls in tokio,
//!   while the socket protocol is one line of text per request.

use anyhow::{Context, Result, bail};
use log::{info, warn};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Sway,
    Hyprland,
}

/// For [`crate::input::Injector::barrel_right_click`], where supported.
pub fn barrel_right_click_check(kind: Kind) -> Option<fn() -> bool> {
    match kind {
        Kind::Hyprland if crate::settings::barrel_right_click() => {
            Some(hypr::right_click_surface_at_cursor)
        }
        _ => None,
    }
}

pub fn detect() -> Result<Kind> {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        Ok(Kind::Hyprland)
    } else if std::env::var_os("SWAYSOCK").is_some() {
        Ok(Kind::Sway)
    } else {
        bail!("unsupported compositor: neither HYPRLAND_INSTANCE_SIGNATURE nor SWAYSOCK is set")
    }
}

#[derive(Debug, Clone, Copy)]
pub struct OutputSpec {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub scale: f64,
    pub position: Option<(i32, i32)>,
}

/// A monitor's area in the compositor's layout (logical pixels).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Horizontal alignment under the widest monitor for [`below_main`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BelowAlign {
    Left,
    Center,
    Right,
}

/// Default spot for the tablet's monitor: under the widest monitor (the main
/// one on most desks, e.g. an ultrawide), aligned left/center/right and
/// touching whatever is directly above it. Hyprland's "auto-center-down" puts
/// it under the whole layout instead, so a taller monitor elsewhere (a portrait
/// one) leaves a gap under the main monitor that the cursor can't cross.
pub fn below_main(monitors: &[LayoutRect], w: i32, align: BelowAlign) -> (i32, i32) {
    let Some(main) = monitors
        .iter()
        .max_by_key(|m| (m.w, m.h, std::cmp::Reverse(m.x)))
    else {
        return (0, 0);
    };
    let x = match align {
        BelowAlign::Left => main.x,
        BelowAlign::Center => main.x + (main.w - w) / 2,
        BelowAlign::Right => main.x + main.w - w,
    };
    // Flush with the lowest monitor above the tablet's span, so it overlaps none.
    let y = monitors
        .iter()
        .filter(|m| m.x < x + w && x < m.x + m.w)
        .map(|m| m.y + m.h)
        .max()
        .unwrap_or(main.y + main.h);
    (x, y)
}

pub struct VirtualOutput {
    pub name: String,
    kind: Kind,
    created: bool,
    spec: OutputSpec,
}

/// Output to remove if the process is killed (see `cleanup_on_signal`).
static CLEANUP: Mutex<Option<(Kind, String)>> = Mutex::new(None);

/// Install a SIGINT/SIGTERM handler that removes the virtual output and exits.
/// On SIGINT/SIGTERM, first call `graceful` (which should end the session
/// and quit, so the tablet gets a BYE and the output is removed normally).
/// If the process is still alive 2 s later, or on a second signal, remove
/// the virtual output directly and exit.
pub fn cleanup_on_signal(graceful: impl Fn() + Send + 'static) {
    let signalled = std::sync::atomic::AtomicBool::new(false);
    let _ = ctrlc::set_handler(move || {
        if !signalled.swap(true, std::sync::atomic::Ordering::SeqCst) {
            graceful();
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_secs(2));
                force_cleanup_and_exit();
            });
        } else {
            force_cleanup_and_exit();
        }
    });
}

fn force_cleanup_and_exit() -> ! {
    if let Some((kind, name)) = CLEANUP.lock().unwrap().take() {
        remove(kind, &name);
    }
    std::process::exit(130);
}

fn remove(kind: Kind, name: &str) {
    let r = match kind {
        Kind::Sway => sway::run(&format!("output {name} unplug")),
        Kind::Hyprland => {
            hypr::return_tablet_apps();
            hypr::forget_rules();
            hypr::request(&format!("output remove {name}")).and_then(hypr::ok)
        }
    };
    match r {
        Ok(()) => info!("removed virtual output {name}"),
        Err(e) => warn!("could not remove {name}: {e:#}"),
    }
}

impl VirtualOutput {
    pub fn create(kind: Kind, spec: &OutputSpec, existing: Option<&str>) -> Result<Self> {
        let out = match kind {
            Kind::Sway => sway::create(spec, existing)?,
            Kind::Hyprland => hypr::create(spec, existing)?,
        };
        let vo = VirtualOutput {
            name: out.0,
            kind,
            created: out.1,
            spec: *spec,
        };
        if vo.created {
            *CLEANUP.lock().unwrap() = Some((kind, vo.name.clone()));
        }
        Ok(vo)
    }

    /// Change the virtual monitor's refresh rate (same size), so apps render
    /// at the rate we stream. Does nothing for an existing output we didn't create.
    pub fn set_refresh(&mut self, refresh_mhz: u32) -> Result<()> {
        if !self.created || self.spec.refresh_mhz == refresh_mhz {
            return Ok(());
        }
        let (w, h) = (self.spec.width, self.spec.height);
        let hz = refresh_mhz as f64 / 1000.0;
        match self.kind {
            Kind::Sway => sway::run(&format!("output {} mode {w}x{h}@{hz:.3}Hz", self.name))?,
            Kind::Hyprland => hypr::set_refresh(&self.name, w, h, hz, self.spec.scale)?,
        }
        self.spec.refresh_mhz = refresh_mhz;
        info!("virtual output {} now {hz:.2} Hz", self.name);
        Ok(())
    }

    /// Map an input device to this output. `sway_id` is "vendor:product:Name_With_Underscores",
    /// `name` the device's evdev name.
    pub fn map_input(&self, sway_id: &str, name: &str) -> Result<()> {
        match self.kind {
            Kind::Sway => sway::run(&format!("input {sway_id} map_to_output {}", self.name)),
            Kind::Hyprland => {
                let dev = name.to_lowercase().replace(' ', "-");
                hypr::set_device_output(&dev, &self.name)
            }
        }
    }
}

impl Drop for VirtualOutput {
    fn drop(&mut self) {
        if self.created {
            CLEANUP.lock().unwrap().take();
            remove(self.kind, &self.name);
        }
    }
}

mod sway {
    use super::*;
    use swayipc::Connection;

    pub fn run(cmd: &str) -> Result<()> {
        let mut conn = Connection::new().context("connecting to Sway IPC")?;
        log::debug!("swaymsg {cmd}");
        for r in conn
            .run_command(cmd)
            .with_context(|| format!("sway IPC: {cmd}"))?
        {
            r.with_context(|| format!("sway rejected: {cmd}"))?;
        }
        Ok(())
    }

    pub fn create(spec: &OutputSpec, existing: Option<&str>) -> Result<(String, bool)> {
        let mut conn = Connection::new().context("connecting to Sway IPC (is SWAYSOCK set?)")?;
        let before: Vec<String> = conn.get_outputs()?.into_iter().map(|o| o.name).collect();
        let (name, created) = match existing {
            Some(n) => (n.to_string(), false),
            None => {
                run("create_output")?;
                let new = conn
                    .get_outputs()?
                    .into_iter()
                    .find(|o| !before.contains(&o.name))
                    .map(|o| o.name)
                    .context("create_output succeeded but no new output appeared")?;
                (new, true)
            }
        };
        let (x, y) = match spec.position {
            Some(p) => p,
            None => {
                let others: Vec<LayoutRect> = conn
                    .get_outputs()?
                    .iter()
                    .filter(|o| o.active && o.name != name)
                    .map(|o| LayoutRect {
                        x: o.rect.x,
                        y: o.rect.y,
                        w: o.rect.width,
                        h: o.rect.height,
                    })
                    .collect();
                let w = (spec.width as f64 / spec.scale).round() as i32;
                match crate::settings::position() {
                    Some(crate::settings::Position::Exact(x, y)) => (x, y),
                    Some(crate::settings::Position::BelowLeft) => {
                        below_main(&others, w, BelowAlign::Left)
                    }
                    Some(crate::settings::Position::BelowCenter) => {
                        below_main(&others, w, BelowAlign::Center)
                    }
                    Some(crate::settings::Position::BelowRight) => {
                        below_main(&others, w, BelowAlign::Right)
                    }
                    None => (others.iter().map(|o| o.x + o.w).max().unwrap_or(0), 0),
                }
            }
        };
        let hz = spec.refresh_mhz as f64 / 1000.0;
        let r = (|| {
            run(&format!(
                "output {name} mode --custom {}x{}@{:.3}Hz",
                spec.width, spec.height, hz
            ))?;
            run(&format!(
                "output {name} scale {} position {x} {y}",
                spec.scale
            ))?;
            run(&format!("output {name} enable"))?;
            // swaymsg reports success even when an output commit fails: verify.
            let o = conn
                .get_outputs()?
                .into_iter()
                .find(|o| o.name == name)
                .context("virtual output vanished")?;
            match o.current_mode {
                Some(m) if m.width == spec.width as i32 && m.height == spec.height as i32 => {
                    info!(
                        "virtual output {name} {}x{}@{:.2}Hz at {x},{y} (scale {})",
                        m.width,
                        m.height,
                        m.refresh as f64 / 1000.0,
                        spec.scale
                    );
                    Ok(())
                }
                m => bail!(
                    "output {name} has mode {:?}, wanted {}x{}",
                    m.map(|m| (m.width, m.height)),
                    spec.width,
                    spec.height
                ),
            }
        })();
        if let Err(e) = r {
            if created {
                let _ = run(&format!("output {name} unplug"));
            }
            return Err(e);
        }
        Ok((name, created))
    }
}

mod hypr {
    use super::*;

    fn socket() -> Result<PathBuf> {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .context("HYPRLAND_INSTANCE_SIGNATURE not set")?;
        let rt = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
        let p = PathBuf::from(&rt)
            .join("hypr")
            .join(&sig)
            .join(".socket.sock");
        if p.exists() {
            Ok(p)
        } else {
            Ok(PathBuf::from("/tmp/hypr").join(sig).join(".socket.sock"))
        }
    }

    pub fn request(cmd: &str) -> Result<String> {
        log::debug!("hyprctl {cmd}");
        let mut s = UnixStream::connect(socket()?).context("connecting to Hyprland socket")?;
        s.write_all(cmd.as_bytes())?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out)
    }

    pub fn ok(reply: String) -> Result<()> {
        if reply.trim() == "ok" {
            Ok(())
        } else {
            bail!("hyprland: {}", reply.trim())
        }
    }

    /// Quote a string as a Lua literal.
    fn lua_str(s: &str) -> String {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }

    /// Hyprland 0.55+ is configured in Lua and dropped `keyword` (0.57 has
    /// only `eval`); older versions only have `keyword`. Try `eval`, and fall
    /// back to the legacy keyword if `eval` isn't understood.
    fn eval_or_keyword(lua: &str, keyword: &str) -> Result<()> {
        let reply = request(&format!("eval {lua}"))?;
        let t = reply.trim();
        if t == "ok" {
            remember(lua);
            return Ok(());
        }
        if t.contains("only supported with the lua") || t.to_lowercase().contains("unknown request")
        {
            return ok(request(&format!("keyword {keyword}"))?);
        }
        bail!("hyprland: {t}")
    }

    /// `pos: None` leaves the position to the user's own rule for this
    /// output, if their config has one (else Hyprland's "auto").
    fn set_monitor(
        name: &str,
        mode: &str,
        pos: Option<&str>,
        scale: f64,
        legacy_rule: &str,
    ) -> Result<()> {
        let pos = pos
            .map(|p| format!(", position = {}", lua_str(p)))
            .unwrap_or_default();
        let lua = format!(
            "hl.monitor({{ output = {}, mode = {}{pos}, scale = {} }})",
            lua_str(name),
            lua_str(mode),
            lua_str(&scale.to_string())
        );
        eval_or_keyword(&lua, &format!("monitor {legacy_rule}"))
    }

    pub fn set_refresh(name: &str, w: u32, h: u32, hz: f64, scale: f64) -> Result<()> {
        let mode = format!("{w}x{h}@{hz:.3}");
        let pos = APPLIED_POS.lock().unwrap().clone();
        let legacy_pos = pos.as_deref().unwrap_or("auto-right");
        set_monitor(
            name,
            &mode,
            pos.as_deref(),
            scale,
            &format!("{name},{mode},{legacy_pos},{scale}"),
        )
    }

    pub fn set_device_output(dev: &str, output: &str) -> Result<()> {
        let lua = format!(
            "hl.device({{ name = {}, output = {} }})",
            lua_str(dev),
            lua_str(output)
        );
        eval_or_keyword(&lua, &format!("device[{dev}]:output {output}"))
    }

    // A config reload (hyprctl reload, or saving hyprland.lua) clears rules
    // set at runtime, which would drop the tablet monitor back to the
    // catch-all mode and unmap the pen. Watch the event socket and apply
    // ours again after each reload.
    static REAPPLY: Mutex<Vec<String>> = Mutex::new(Vec::new());
    /// Position applied by `create`, kept so `set_refresh` doesn't drop it
    /// (Hyprland replaces the monitor rule wholesale on each `hl.monitor`).
    static APPLIED_POS: Mutex<Option<String>> = Mutex::new(None);

    fn remember(lua: &str) {
        // One entry per target: a later rule for the same output or device
        // (e.g. a new refresh rate) replaces the earlier one.
        let key = |l: &str| l.split(',').next().unwrap_or(l).to_string();
        let mut v = REAPPLY.lock().unwrap();
        v.retain(|l| key(l) != key(lua));
        v.push(lua.to_string());
        static WATCH: std::sync::Once = std::sync::Once::new();
        WATCH.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("inkwire-hypr-events".into())
                .spawn(watch_reloads);
        });
    }

    pub fn forget_rules() {
        REAPPLY.lock().unwrap().clear();
        *APPLIED_POS.lock().unwrap() = None;
        *TABLET.lock().unwrap() = None;
        MOVED.lock().unwrap().clear();
    }

    // Drawing apps (Krita, Clip Studio Paint by default; `tablet_apps` in
    // host.conf) go to the tablet monitor's workspace while it exists: ones
    // already open when it appears, and new windows as they open.
    static TABLET: Mutex<Option<String>> = Mutex::new(None);
    /// Windows moved to the tablet: (address, workspace they came from).
    static MOVED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

    fn addr_of(a: &str) -> String {
        if a.starts_with("0x") {
            a.to_string()
        } else {
            format!("0x{a}")
        }
    }

    /// A workspace as Hyprland's move takes it: its id for numbered ones,
    /// `name:` for named ones.
    fn ws_ref(name: &str) -> String {
        if name.parse::<i64>().is_ok() || name.starts_with("name:") {
            name.to_string()
        } else {
            format!("name:{name}")
        }
    }

    fn dispatch_move(ws: &str, addr: &str) -> Result<()> {
        // Hyprland 0.55+ (Lua): `dispatch` evaluates hl.dispatch(<arg>).
        // Older versions take the classic dispatcher syntax.
        let lua = format!(
            "hl.dsp.window.move({{ workspace = {}, follow = false, window = {} }})",
            lua_str(ws),
            lua_str(&format!("address:{addr}"))
        );
        request(&format!("dispatch {lua}"))
            .and_then(ok)
            .or_else(|e| {
                log::debug!("Lua dispatch failed ({e:#}); trying the classic dispatcher");
                request(&format!(
                    "dispatch movetoworkspacesilent {ws},address:{addr}"
                ))
                .and_then(ok)
            })
    }

    /// Before the tablet monitor goes: put moved windows back where they came
    /// from (else they'd follow its workspace to a monitor showing another one).
    pub fn return_tablet_apps() {
        let moved = std::mem::take(&mut *MOVED.lock().unwrap());
        let Some(mon) = TABLET.lock().unwrap().clone() else {
            return;
        };
        let Some(mid) = monitor_id(&mon) else { return };
        let clients: serde_json::Value =
            match request("j/clients").map(|s| serde_json::from_str(&s)) {
                Ok(Ok(v)) => v,
                _ => return,
            };
        for (addr, origin) in moved {
            let on_tablet = clients
                .as_array()
                .into_iter()
                .flatten()
                .any(|c| c["address"] == addr.as_str() && c["monitor"].as_i64() == Some(mid));
            if !on_tablet {
                continue;
            }
            match dispatch_move(&ws_ref(&origin), &addr) {
                Ok(()) => info!("moved {addr} back to workspace {origin}"),
                Err(e) => warn!("could not move {addr} back: {e:#}"),
            }
        }
    }

    /// Is the cursor over a desktop shell surface (bar, tray, launcher,
    /// notification: any layer surface above the wallpaper) or a window of
    /// an app listed in `barrel_right_click_apps`?
    pub fn right_click_surface_at_cursor() -> bool {
        let get = |cmd: &str| -> Option<serde_json::Value> {
            request(cmd)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
        };
        let Some(pos) = get("j/cursorpos") else {
            return false;
        };
        let (cx, cy) = (
            pos["x"].as_f64().unwrap_or(-1.0),
            pos["y"].as_f64().unwrap_or(-1.0),
        );
        let inside =
            |x: f64, y: f64, w: f64, h: f64| cx >= x && cy >= y && cx < x + w && cy < y + h;
        // Logical monitor sizes, to spot layers that cover a whole monitor.
        let mut mon_size = std::collections::HashMap::new();
        for m in get("j/monitors")
            .and_then(|v| v.as_array().cloned())
            .into_iter()
            .flatten()
        {
            let scale = m["scale"].as_f64().filter(|s| *s > 0.0).unwrap_or(1.0);
            let (w, h) = (
                m["width"].as_f64().unwrap_or(0.0),
                m["height"].as_f64().unwrap_or(0.0),
            );
            let (w, h) = match m["transform"].as_i64().unwrap_or(0) % 2 {
                1 => (h, w),
                _ => (w, h),
            };
            if let Some(name) = m["name"].as_str() {
                mon_size.insert(name.to_string(), (w / scale, h / scale));
            }
        }
        if let Some(layers) = get("j/layers").and_then(|v| v.as_object().cloned()) {
            for (mon_name, mon) in &layers {
                let Some(levels) = mon["levels"].as_object() else {
                    continue;
                };
                let full = mon_size.get(mon_name).copied();
                for (level, list) in levels {
                    // Only the top and overlay levels sit above windows; background
                    // and bottom layers are under whatever window is there.
                    if level != "2" && level != "3" {
                        continue;
                    }
                    for l in list.as_array().into_iter().flatten() {
                        let f = |k: &str| l[k].as_f64().unwrap_or(0.0);
                        // A layer as big as the monitor is almost always a click-through
                        // overlay (screen corners, dimming, notification areas): over
                        // it the pen is really on the window below.
                        if full.is_some_and(|(mw, mh)| f("w") >= mw - 1.0 && f("h") >= mh - 1.0) {
                            continue;
                        }
                        if inside(f("x"), f("y"), f("w"), f("h")) {
                            log::info!("barrel tap on {}: right click", l["namespace"]);
                            return true;
                        }
                    }
                }
            }
        }
        let apps = crate::settings::barrel_right_click_apps();
        if apps.is_empty() {
            return false;
        }
        // The active window under the cursor (the pen focuses what it hovers).
        let Some(w) = get("j/activewindow") else {
            return false;
        };
        let class = w["class"].as_str().unwrap_or("").to_lowercase();
        let (at, size) = (&w["at"], &w["size"]);
        let n = |v: &serde_json::Value, i| v[i].as_f64().unwrap_or(0.0);
        !class.is_empty()
            && apps.iter().any(|a| class.contains(a.as_str()))
            && inside(n(at, 0), n(at, 1), n(size, 0), n(size, 1))
    }

    fn is_tablet_app(class: &str) -> bool {
        let c = class.to_lowercase();
        crate::settings::tablet_apps()
            .iter()
            .any(|a| c.contains(a.as_str()))
    }

    fn move_to_tablet(address: &str, class: &str, origin: &str) {
        let Some(mon) = TABLET.lock().unwrap().clone() else {
            return;
        };
        let ws = monitors()
            .ok()
            .and_then(|m| m.into_iter().find(|m| m["name"] == mon.as_str()))
            .and_then(|m| m["activeWorkspace"]["id"].as_i64());
        let Some(ws) = ws else { return };
        let addr = addr_of(address);
        // Each window once (the open-window event and the initial sweep can
        // both see it). Hyprland reuses addresses, so closewindow forgets them.
        {
            let mut m = MOVED.lock().unwrap();
            if m.iter().any(|(a, _)| *a == addr) {
                return;
            }
            m.push((addr.clone(), origin.to_string()));
        }
        match dispatch_move(&ws.to_string(), &addr) {
            Ok(()) => info!("moved {class} to the tablet (workspace {ws})"),
            Err(e) => warn!("could not move {class} to the tablet: {e:#}"),
        }
    }

    fn adopt_tablet_apps(monitor: &str) {
        *TABLET.lock().unwrap() = Some(monitor.to_string());
        if crate::settings::tablet_apps().is_empty() {
            return;
        }
        let clients: serde_json::Value =
            match request("j/clients").map(|s| serde_json::from_str(&s)) {
                Ok(Ok(v)) => v,
                _ => return,
            };
        for c in clients.as_array().into_iter().flatten() {
            let (Some(addr), Some(class)) = (c["address"].as_str(), c["class"].as_str()) else {
                continue;
            };
            if is_tablet_app(class) && c["monitor"].as_i64() != monitor_id(monitor) {
                // By id: workspace names aren't unique (configs often rename several to the same icon).
                let origin = c["workspace"]["id"]
                    .as_i64()
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| "1".into());
                move_to_tablet(addr, class, &origin);
            }
        }
    }

    /// Window animations off for windows on the tablet monitor's workspaces
    /// (`tablet_animations = on` in host.conf keeps them). A dialog's
    /// pop-in and fade change all of it on every frame for a few hundred ms:
    /// the encoder sees content that keeps changing and sends it as lossy
    /// PyroWave, text and all, then refines it once it settles. Without the
    /// animation it arrives in one frame, which goes lossless or half-res.
    /// The rule matches only that monitor (gone with it), and is applied
    /// again after a config reload like the monitor rule.
    fn no_animations_on(monitor: &str) {
        let sel = format!("m[{monitor}]");
        let lua = format!(
            "hl.window_rule({{ name = {}, match = {{ workspace = {} }}, no_anim = true }})",
            lua_str(&format!("inkwire-no-anim-{monitor}")),
            lua_str(&sel)
        );
        match eval_or_keyword(&lua, &format!("windowrulev2 noanim,onworkspace:{sel}")) {
            Ok(()) => info!("window animations off on {monitor}"),
            Err(e) => warn!("could not turn window animations off on {monitor}: {e:#}"),
        }
    }

    fn monitor_id(name: &str) -> Option<i64> {
        monitors().ok()?.into_iter().find(|m| m["name"] == name)?["id"].as_i64()
    }

    fn watch_reloads() {
        use std::io::BufRead;
        loop {
            let path = match socket() {
                Ok(p) => p.with_file_name(".socket2.sock"),
                Err(_) => return,
            };
            match UnixStream::connect(&path) {
                Ok(s) => {
                    for line in std::io::BufReader::new(s).lines() {
                        let Ok(line) = line else { break };
                        if let Some(rest) = line.strip_prefix("openwindow>>") {
                            // ADDRESS,WORKSPACE,CLASS,TITLE
                            let mut f = rest.splitn(4, ',');
                            let (addr, ws, class) = (
                                f.next().unwrap_or(""),
                                f.next().unwrap_or("1"),
                                f.next().unwrap_or(""),
                            );
                            if is_tablet_app(class) {
                                // The event names the workspace; record its id (names repeat).
                                let a = format!("0x{}", addr.trim_start_matches("0x"));
                                let id = request("j/clients")
                                    .ok()
                                    .and_then(|r| {
                                        serde_json::from_str::<serde_json::Value>(&r).ok()
                                    })
                                    .and_then(|v| {
                                        v.as_array()?
                                                .iter()
                                                .find(|c| c["address"] == a.as_str())?["workspace"]
                                                ["id"]
                                                .as_i64()
                                    });
                                let origin =
                                    id.map(|i| i.to_string()).unwrap_or_else(|| ws.to_string());
                                move_to_tablet(addr, class, &origin);
                            }
                        }
                        if let Some(addr) = line.strip_prefix("closewindow>>") {
                            let a = addr_of(addr.trim());
                            MOVED.lock().unwrap().retain(|(m, _)| *m != a);
                        }
                        if line.starts_with("configreloaded>>") {
                            let cmds = REAPPLY.lock().unwrap().clone();
                            if !cmds.is_empty() {
                                info!(
                                    "Hyprland config reloaded; applying the tablet monitor's rules again"
                                );
                            }
                            for c in cmds {
                                if let Err(e) = request(&format!("eval {c}")).and_then(ok) {
                                    warn!("re-applying {c}: {e:#}");
                                }
                            }
                        }
                    }
                }
                Err(e) => log::debug!("Hyprland event socket: {e}"),
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    /// `below_main` over the other enabled monitors.
    fn default_position(name: &str, spec: &OutputSpec, align: BelowAlign) -> Option<(i32, i32)> {
        let rects: Vec<LayoutRect> = monitors()
            .ok()?
            .iter()
            .filter(|m| m["name"] != name && m["disabled"] != true)
            .filter_map(|m| {
                let scale = m["scale"].as_f64().filter(|s| *s > 0.0).unwrap_or(1.0);
                let (mut w, mut h) = (m["width"].as_f64()?, m["height"].as_f64()?);
                if m["transform"].as_i64().unwrap_or(0) % 2 == 1 {
                    std::mem::swap(&mut w, &mut h);
                }
                Some(LayoutRect {
                    x: m["x"].as_i64()? as i32,
                    y: m["y"].as_i64()? as i32,
                    w: (w / scale).round() as i32,
                    h: (h / scale).round() as i32,
                })
            })
            .collect();
        if rects.is_empty() {
            return None;
        }
        let w = (spec.width as f64 / spec.scale).round() as i32;
        Some(below_main(&rects, w, align))
    }

    pub fn monitors() -> Result<Vec<serde_json::Value>> {
        let v: serde_json::Value = serde_json::from_str(&request("j/monitors all")?)?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }

    pub fn create(spec: &OutputSpec, existing: Option<&str>) -> Result<(String, bool)> {
        let (name, created) = match existing {
            Some(n) => (n.to_string(), false),
            None => {
                let name = "INKWIRE-1".to_string();
                if monitors()?.iter().any(|m| m["name"] == name.as_str()) {
                    warn!("{name} already exists (left over?); reusing it");
                    (name, true)
                } else {
                    ok(request(&format!("output create headless {name}"))?)?;
                    (name, true)
                }
            }
        };
        let resolved = spec.position.or_else(|| match crate::settings::position() {
            Some(crate::settings::Position::Exact(x, y)) => Some((x, y)),
            Some(crate::settings::Position::BelowLeft) => {
                default_position(&name, spec, BelowAlign::Left)
            }
            Some(crate::settings::Position::BelowRight) => {
                default_position(&name, spec, BelowAlign::Right)
            }
            Some(crate::settings::Position::BelowCenter) | None => {
                default_position(&name, spec, BelowAlign::Center)
            }
        });
        let user_pos = resolved.map(|(x, y)| format!("{x}x{y}"));
        *APPLIED_POS.lock().unwrap() = user_pos.clone();
        let pos = user_pos.clone().unwrap_or_else(|| "auto-right".into());
        let hz = spec.refresh_mhz as f64 / 1000.0;
        let rule = format!(
            "{name},{}x{}@{:.3},{pos},{}",
            spec.width, spec.height, hz, spec.scale
        );
        let mode = format!("{}x{}@{:.3}", spec.width, spec.height, hz);
        let r = set_monitor(&name, &mode, user_pos.as_deref(), spec.scale, &rule).and_then(|_| {
            // Monitor rules apply asynchronously, and a config reload meanwhile
            // drops them: poll for 3 s, re-sending the rule every 500 ms.
            for i in 1..=60 {
                if i % 10 == 0 {
                    set_monitor(&name, &mode, user_pos.as_deref(), spec.scale, &rule)?;
                }
                if let Some(m) = monitors()?.into_iter().find(|m| m["name"] == name.as_str())
                    && m["width"] == spec.width
                    && m["height"] == spec.height
                {
                    info!(
                        "virtual output {name} {}x{}@{:.2}Hz at {},{} (scale {})",
                        spec.width,
                        spec.height,
                        m["refreshRate"].as_f64().unwrap_or(0.0),
                        m["x"],
                        m["y"],
                        spec.scale
                    );
                    adopt_tablet_apps(&name);
                    if !crate::settings::tablet_animations() {
                        no_animations_on(&name);
                    }
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            bail!("Hyprland did not apply monitor rule {rule}")
        });
        if let Err(e) = r {
            if created {
                let _ = request(&format!("output remove {name}"));
            }
            return Err(e);
        }
        Ok((name, created))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> LayoutRect {
        LayoutRect { x, y, w, h }
    }

    #[test]
    fn tablet_goes_flush_under_the_ultrawide_not_under_the_portrait_monitor() {
        // Portrait 1080x1920 on the left, 5120x1440 ultrawide beside it.
        let mons = [r(0, 0, 1080, 1920), r(1080, 240, 5120, 1440)];
        let (x, y) = below_main(&mons, 2200, BelowAlign::Center);
        assert_eq!(x, 1080 + (5120 - 2200) / 2);
        assert_eq!(y, 240 + 1440); // touching the ultrawide's bottom edge
    }

    #[test]
    fn tablet_below_right_meets_portrait_monitor_without_overlapping() {
        // 5120x1440 ultrawide at 0x100, portrait 1080x1920 to its right at 5120x0.
        let mons = [r(0, 100, 5120, 1440), r(5120, 0, 1080, 1920)];
        assert_eq!(below_main(&mons, 2200, BelowAlign::Right), (2920, 1540));
        assert_eq!(below_main(&mons, 2200, BelowAlign::Left), (0, 1540));
    }

    #[test]
    fn tablet_never_overlaps_a_monitor_above_it() {
        // A portrait monitor reaching under the main one's left end.
        let mons = [r(0, 0, 2560, 1440), r(-500, 0, 1080, 1920)];
        let (x, y) = below_main(&mons, 2200, BelowAlign::Center);
        assert_eq!((x, y), (180, 1920));
    }

    #[test]
    fn no_monitors() {
        assert_eq!(below_main(&[], 100, BelowAlign::Center), (0, 0));
    }
}
