//! "Launch at login".
//!
//! Writes an XDG autostart entry (`~/.config/autostart/inkwire.desktop`),
//! which KDE, GNOME, and Hyprland/Sway sessions that run `dex -a`, uwsm or
//! systemd's xdg-autostart generator pick up. Plain Hyprland ignores XDG
//! autostart, so if the Hyprland config (`hyprland.lua`, or `hyprland.conf`
//! before 0.55) doesn't run one of those we also add one marked startup line
//! to it (and remove it again when turned off).
//! Starting twice is harmless: the host is single-instance.

use anyhow::{Context, Result};
use log::{info, warn};
use std::path::{Path, PathBuf};

const MARK: &str = "inkwire-autostart";

pub(crate) fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        })
}

pub fn desktop_entry_path() -> PathBuf {
    config_dir().join("autostart").join("inkwire.desktop")
}

/// Hyprland 0.55+ reads `hyprland.lua` (0.57 only that); older versions
/// read `hyprland.conf`.
fn hyprland_conf() -> PathBuf {
    let dir = config_dir().join("hypr");
    let lua = dir.join("hyprland.lua");
    if lua.exists() {
        lua
    } else {
        dir.join("hyprland.conf")
    }
}

fn is_lua(conf: &Path) -> bool {
    conf.extension().is_some_and(|e| e == "lua")
}

/// Does a command word run XDG autostart entries?
fn runs_autostart(text: &str) -> bool {
    text.split(|c: char| !(c.is_alphanumeric() || "-_./".contains(c)))
        .any(|w| {
            let w = w.rsplit('/').next().unwrap_or(w);
            w == "dex" || w == "uwsm" || w.contains("xdg-autostart")
        })
}

pub fn is_enabled() -> bool {
    desktop_entry_path().exists()
}

fn exe() -> String {
    // The path as of startup, so it stays right after an install replaced
    // the binary of a running host.
    crate::restart::exe_path()
        .to_str()
        .map(str::to_string)
        .unwrap_or_else(|| "inkwire-host".into())
}

pub fn set(enabled: bool) -> Result<()> {
    let entry = desktop_entry_path();
    let exe = exe();
    if enabled {
        let body = format!(
            "[Desktop Entry]\nType=Application\nName=Inkwire\nComment=Use an Android tablet as a pen display\n\
             Exec={exe}\nIcon=input-tablet\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
        );
        std::fs::create_dir_all(entry.parent().unwrap())?;
        std::fs::write(&entry, body).with_context(|| format!("writing {}", entry.display()))?;
        info!("launch at login: on ({})", entry.display());
    } else {
        match std::fs::remove_file(&entry) {
            Ok(()) => info!("launch at login: off"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", entry.display())),
        }
    }
    let conf = hyprland_conf();
    if conf.exists()
        && let Err(e) = set_hyprland(&conf, enabled, &exe)
    {
        warn!(
            "could not update {} ({e:#}); add `exec-once = {exe}` to your Hyprland config yourself",
            conf.display()
        );
    }
    Ok(())
}

/// Does this Hyprland config (or a file it `source`s) already run XDG
/// autostart entries, via dex, uwsm or systemd's xdg-autostart?
fn hyprland_runs_xdg_autostart(conf: &Path) -> bool {
    if is_lua(conf) {
        return lua_runs_xdg_autostart(conf);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let mut todo = vec![conf.to_path_buf()];
    let mut seen = Vec::new();
    while let Some(f) = todo.pop() {
        if seen.contains(&f) || seen.len() > 64 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&f) else {
            continue;
        };
        let dir = f.parent().map(Path::to_path_buf).unwrap_or_default();
        seen.push(f);
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let (key, val) = (key.trim(), val.trim());
            if key.starts_with("exec") && runs_autostart(val) {
                return true;
            } else if key == "source" && !val.contains('*') {
                let p = val
                    .strip_prefix("~/")
                    .map(|r| PathBuf::from(&home).join(r))
                    .unwrap_or_else(|| dir.join(val));
                todo.push(p);
            }
        }
    }
    false
}

/// Lua configs can `require` files by module name, so rather than resolve
/// modules, look at every `.lua` file in the config's directory tree.
fn lua_runs_xdg_autostart(conf: &Path) -> bool {
    let mut todo = vec![conf.parent().map(Path::to_path_buf).unwrap_or_default()];
    let mut files = 0;
    while let Some(d) = todo.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if todo.len() < 64 {
                    todo.push(p);
                }
            } else if is_lua(&p) && files < 256 {
                files += 1;
                let Ok(text) = std::fs::read_to_string(&p) else {
                    continue;
                };
                if text
                    .lines()
                    .any(|l| runs_autostart(l.split("--").next().unwrap_or("")))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Add or remove our marked `exec-once` line. Writes through symlinks, so a
/// config kept in a dotfiles repo is edited in place.
fn set_hyprland(conf: &Path, enabled: bool, exe: &str) -> Result<()> {
    let target = std::fs::canonicalize(conf)?;
    let text = std::fs::read_to_string(&target)?;
    let mut kept: Vec<&str> = text
        .lines()
        .filter(|l| !l.trim_end().ends_with(MARK))
        .collect();
    let had = kept.len() != text.lines().count();
    let enabled = enabled && !hyprland_runs_xdg_autostart(conf);
    if enabled {
        let line = if is_lua(conf) {
            format!("hl.on(\"hyprland.start\", function() hl.exec_cmd({exe:?}) end)  -- {MARK}")
        } else {
            format!("exec-once = {exe}  # {MARK}")
        };
        kept.push(&line);
        let out = kept.join("\n") + "\n";
        if out != text {
            std::fs::write(&target, out)?;
            info!("added an exec-once line to {}", target.display());
        }
    } else if had {
        std::fs::write(&target, kept.join("\n") + "\n")?;
        info!("removed the exec-once line from {}", target.display());
    }
    Ok(())
}

/// Hold an exclusive lock for the life of the process. Returns `None` if
/// another inkwire-host already holds it.
pub fn single_instance() -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("inkwire-host.lock"))
        .ok()?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Some(f)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hyprland_line_round_trip() {
        let dir = std::env::temp_dir().join(format!("inkwire-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("hyprland.conf");
        let orig = "monitor = , preferred, auto, 1\nexec-once = waybar\n";
        std::fs::write(&conf, orig).unwrap();
        set_hyprland(&conf, true, "/usr/bin/inkwire-host").unwrap();
        set_hyprland(&conf, true, "/usr/bin/inkwire-host").unwrap();
        let on = std::fs::read_to_string(&conf).unwrap();
        assert_eq!(on.matches(MARK).count(), 1);
        assert!(on.starts_with(orig));
        set_hyprland(&conf, false, "/usr/bin/inkwire-host").unwrap();
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), orig);

        // With dex in a sourced file, the XDG entry is enough: no edit.
        std::fs::write(
            dir.join("autostart.conf"),
            "exec-once = /usr/bin/dex -a -s ~/.config/autostart\n",
        )
        .unwrap();
        std::fs::write(&conf, format!("{orig}source = autostart.conf\n")).unwrap();
        set_hyprland(&conf, true, "/usr/bin/inkwire-host").unwrap();
        assert!(!std::fs::read_to_string(&conf).unwrap().contains(MARK));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hyprland_lua() {
        let dir = std::env::temp_dir().join(format!("inkwire-test-lua-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("conf")).unwrap();
        let conf = dir.join("hyprland.lua");
        let orig = "require(\"conf.binds\")\n-- dex -a would go here\n";
        std::fs::write(&conf, orig).unwrap();
        std::fs::write(
            dir.join("conf/binds.lua"),
            "hl.bind(\"SUPER + Q\", hl.dsp.exec_cmd(\"foot\"))\n",
        )
        .unwrap();
        set_hyprland(&conf, true, "/usr/bin/inkwire-host").unwrap();
        let on = std::fs::read_to_string(&conf).unwrap();
        assert!(
            on.contains(
                "hl.on(\"hyprland.start\", function() hl.exec_cmd(\"/usr/bin/inkwire-host\") end)"
            ),
            "{on}"
        );
        set_hyprland(&conf, false, "/usr/bin/inkwire-host").unwrap();
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), orig);
        // dex started from a required module: leave the config alone.
        std::fs::write(
            dir.join("conf/autostart.lua"),
            "hl.on(\"hyprland.start\", function() hl.exec_cmd(\"dex -a\") end)\n",
        )
        .unwrap();
        set_hyprland(&conf, true, "/usr/bin/inkwire-host").unwrap();
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), orig);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
