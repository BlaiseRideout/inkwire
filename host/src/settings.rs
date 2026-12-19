//! Settings changed from the tray or the tablet, kept across restarts in
//! `~/.config/inkwire/host.conf` (`key = value` lines). Command-line flags
//! override them for that run.

use log::warn;
use std::path::PathBuf;

fn path() -> PathBuf {
    crate::autostart::config_dir()
        .join("inkwire")
        .join("host.conf")
}

fn read() -> Vec<(String, String)> {
    std::fs::read_to_string(path())
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

fn get(key: &str) -> Option<String> {
    read()
        .into_iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

fn set(key: &str, value: &str) {
    let mut kv: Vec<(String, String)> = read().into_iter().filter(|(k, _)| k != key).collect();
    kv.push((key.to_string(), value.to_string()));
    let text: String = std::iter::once(
        "# Written by inkwire-host; changed from the tray or the tablet.\n".to_string(),
    )
    .chain(kv.iter().map(|(k, v)| format!("{k} = {v}\n")))
    .collect();
    let p = path();
    let r = std::fs::create_dir_all(p.parent().unwrap()).and_then(|_| std::fs::write(&p, text));
    if let Err(e) = r {
        warn!("could not save {}: {e}", p.display());
    }
}

/// An on/off feature setting, for the command line's on/off flags
/// (`half = off` is `--no-half`, `cursor = on` is `--cursor`; see
/// `host/README.md`). `None` if unset or unrecognized (with a warning).
pub fn flag(key: &str) -> Option<bool> {
    let v = get(key)?;
    let r = parse_flag(&v);
    if r.is_none() {
        warn!("host.conf {key}: expected on or off, got {v:?}");
    }
    r
}

fn parse_flag(v: &str) -> Option<bool> {
    match v.trim().to_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

/// USB serials of tablets the user chose to use in accessory mode (AOA).
pub fn aoa_paired() -> Vec<String> {
    get("aoa_paired")
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

pub fn set_aoa_paired(serials: &[String]) {
    set("aoa_paired", &serials.join(","));
}

/// Window classes (case-insensitive substrings) moved to the tablet's
/// workspace while the tablet monitor exists. `tablet_apps = none` turns it off.
pub fn tablet_apps() -> Vec<String> {
    match get("tablet_apps") {
        Some(v) if v.trim() == "none" => vec![],
        Some(v) => v
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
        None => vec!["krita".into(), "clipstudio".into()],
    }
}

/// Pen tap with the barrel button held on the tray, a bar or another shell
/// surface = right click (Hyprland). `barrel_right_click = off` turns it off.
/// Keep window animations on the tablet monitor (`tablet_animations = on`).
/// Off by default: see `compositor::hypr::no_animations_on`.
pub fn tablet_animations() -> bool {
    flag("tablet_animations").unwrap_or(false)
}

pub fn barrel_right_click() -> bool {
    get("barrel_right_click").is_none_or(|v| v.trim() != "off")
}

/// The pen side button that switches to the eraser while held, as a
/// `proto::pen::BUTTON*` bit: `eraser_button = 1` (lower, default), `2`,
/// `3`, or `off` to pass every button through as a stylus button.
pub fn eraser_button() -> u8 {
    eraser_button_from(get("eraser_button").as_deref())
}

fn eraser_button_from(v: Option<&str>) -> u8 {
    use crate::proto::pen;
    match v.map(str::trim) {
        None | Some("1") | Some("") => pen::BUTTON1,
        Some("2") => pen::BUTTON2,
        Some("3") => pen::BUTTON3,
        _ => 0,
    }
}

/// Window classes (case-insensitive substrings) that also get a right click
/// for a barrel-button tap, e.g. `barrel_right_click_apps = nautilus, firefox`.
/// Empty by default: in drawing apps the button keeps its own meaning.
pub fn barrel_right_click_apps() -> Vec<String> {
    get("barrel_right_click_apps")
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// "Prefer quality" (true) or "prefer responsiveness" (false), if saved.
pub fn prefer_quality() -> Option<bool> {
    match get("prefer")?.as_str() {
        "quality" => Some(true),
        "responsiveness" => Some(false),
        _ => None,
    }
}

pub fn set_prefer_quality(q: bool) {
    set("prefer", if q { "quality" } else { "responsiveness" });
}

/// How prefer quality lowers the frame rate, if saved.
pub fn step_down() -> Option<crate::rate::StepDown> {
    crate::rate::StepDown::parse(&get("step_down")?)
}

pub fn set_step_down(m: crate::rate::StepDown) {
    set("step_down", m.as_str());
}

/// Split frames across USB and Wi-Fi (striping), if saved.
/// Encoder pool size (`encode_threads = N`), see [`crate::sched`].
pub fn encode_threads() -> Option<usize> {
    get("encode_threads")?.parse().ok().filter(|n| *n > 0)
}

/// Encoder pool CPUs (`encode_cpus = auto | all | 16-23`), see [`crate::sched`].
pub fn encode_cpus() -> Option<crate::sched::CpuChoice> {
    let v = get("encode_cpus")?;
    v.parse()
        .map_err(|e| warn!("host.conf encode_cpus: {e}"))
        .ok()
}

pub fn stripe() -> Option<bool> {
    match get("stripe")?.as_str() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

pub fn set_stripe(on: bool) {
    set("stripe", if on { "on" } else { "off" });
}

/// While striping, split a PyroWave region too big for one link into a band
/// per link (`stripe_split = off` only caps it at one link's share, for A/B).
pub fn stripe_split() -> bool {
    get("stripe_split").is_none_or(|v| v.trim() != "off")
}

/// Whether the virtual monitor follows the tablet's panel when step-down
/// mode "panel" switches it (`panel_switch_monitor = off` keeps the monitor
/// at the native rate and only paces sends, in case the mode change hitches).
pub fn panel_switch_monitor() -> bool {
    get("panel_switch_monitor").is_none_or(|v| v.trim() != "off")
}

/// Stable id this host advertises for Wi-Fi discovery (see discovery.rs).
pub fn host_id() -> Option<String> {
    get("host_id").filter(|v| !v.is_empty())
}

pub fn set_host_id(id: &str) {
    set("host_id", id);
}

/// Where to place the virtual monitor (`position = below-center | below-right |
/// below-left | X,Y | XxY` in `~/.config/inkwire/host.conf`). Overridden by
/// `--position`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    BelowLeft,
    BelowCenter,
    BelowRight,
    Exact(i32, i32),
}

pub fn position() -> Option<Position> {
    let v = get("position")?;
    match parse_position(&v) {
        Some(p) => Some(p),
        None => {
            warn!("host.conf position: unrecognized value {v:?}");
            None
        }
    }
}

fn parse_position(v: &str) -> Option<Position> {
    let t = v.trim().to_lowercase();
    match t.as_str() {
        "below-left" => Some(Position::BelowLeft),
        "below-center" | "below-centre" => Some(Position::BelowCenter),
        "below-right" => Some(Position::BelowRight),
        _ => {
            let (x, y) = t.split_once(',').or_else(|| t.split_once('x'))?;
            Some(Position::Exact(
                x.trim().parse().ok()?,
                y.trim().parse().ok()?,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::pen;

    #[test]
    fn flag_setting() {
        assert_eq!(parse_flag("on"), Some(true));
        assert_eq!(parse_flag(" OFF "), Some(false));
        assert_eq!(parse_flag("yes"), Some(true));
        assert_eq!(parse_flag("0"), Some(false));
        assert_eq!(parse_flag("maybe"), None);
    }

    #[test]
    fn eraser_button_setting() {
        assert_eq!(eraser_button_from(None), pen::BUTTON1);
        assert_eq!(eraser_button_from(Some(" 2 ")), pen::BUTTON2);
        assert_eq!(eraser_button_from(Some("3")), pen::BUTTON3);
        assert_eq!(eraser_button_from(Some("off")), 0);
    }

    #[test]
    fn position_setting() {
        assert_eq!(parse_position("below-left"), Some(Position::BelowLeft));
        assert_eq!(parse_position("below-center"), Some(Position::BelowCenter));
        assert_eq!(parse_position(" below-right "), Some(Position::BelowRight));
        assert_eq!(
            parse_position("2920,1540"),
            Some(Position::Exact(2920, 1540))
        );
        assert_eq!(
            parse_position("2920x1540"),
            Some(Position::Exact(2920, 1540))
        );
        assert_eq!(parse_position("-100,200"), Some(Position::Exact(-100, 200)));
        assert_eq!(parse_position("invalid"), None);
    }
}
