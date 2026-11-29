//! Sway integration over IPC (swayipc crate): create a headless output sized
//! for the tablet, map the virtual input devices to it, remove it on exit.

use anyhow::{Context, Result, bail};
use log::{info, warn};
use swayipc::Connection;

pub struct VirtualOutput {
    pub name: String,
    created: bool,
}

fn run(conn: &mut Connection, cmd: &str) -> Result<()> {
    log::debug!("swaymsg {cmd}");
    for r in conn.run_command(cmd).with_context(|| format!("sway IPC: {cmd}"))? {
        r.with_context(|| format!("sway rejected: {cmd}"))?;
    }
    Ok(())
}

impl VirtualOutput {
    /// Create a new headless output, or reuse `existing` if given.
    /// `position` is "X Y" in layout coordinates, or None to place it right of everything.
    pub fn create(width: u32, height: u32, refresh_mhz: u32, scale: f64, position: Option<(i32, i32)>, existing: Option<&str>) -> Result<Self> {
        let mut conn = Connection::new().context("connecting to Sway IPC (is SWAYSOCK set?)")?;
        let before: Vec<String> = conn.get_outputs()?.into_iter().map(|o| o.name).collect();
        let (name, created) = match existing {
            Some(n) => (n.to_string(), false),
            None => {
                run(&mut conn, "create_output")?;
                let after = conn.get_outputs()?;
                let new = after
                    .iter()
                    .find(|o| !before.contains(&o.name))
                    .map(|o| o.name.clone())
                    .context("create_output succeeded but no new output appeared")?;
                (new, true)
            }
        };
        let out = VirtualOutput { name, created };

        let (x, y) = match position {
            Some(p) => p,
            None => {
                let max_x = conn
                    .get_outputs()?
                    .iter()
                    .filter(|o| o.active && o.name != out.name)
                    .map(|o| o.rect.x + o.rect.width)
                    .max()
                    .unwrap_or(0);
                (max_x, 0)
            }
        };
        let hz = refresh_mhz as f64 / 1000.0;
        run(&mut conn, &format!("output {} mode --custom {}x{}@{:.3}Hz", out.name, width, height, hz))?;
        run(&mut conn, &format!("output {} scale {} position {} {}", out.name, scale, x, y))?;
        run(&mut conn, &format!("output {} enable", out.name))?;

        // swaymsg reports success even when an output commit fails: verify.
        let o = conn.get_outputs()?.into_iter().find(|o| o.name == out.name).context("virtual output vanished")?;
        match o.current_mode {
            Some(m) if m.width == width as i32 && m.height == height as i32 => {
                info!("virtual output {} {}x{}@{:.2}Hz at {},{} (scale {})", out.name, m.width, m.height, m.refresh as f64 / 1000.0, x, y, scale);
                if (m.refresh - refresh_mhz as i32).abs() > 1000 {
                    warn!("requested {:.2}Hz, compositor uses {:.2}Hz", hz, m.refresh as f64 / 1000.0);
                }
            }
            m => bail!("output {} has mode {:?}, wanted {}x{}", out.name, m.map(|m| (m.width, m.height)), width, height),
        }
        Ok(out)
    }

    /// Map an input device (sway identifier) to this output. Sway applies
    /// `input` config to devices that appear later too.
    pub fn map_input(&self, identifier: &str) -> Result<()> {
        let mut conn = Connection::new()?;
        run(&mut conn, &format!("input {identifier} map_to_output {}", self.name))
    }
}

impl Drop for VirtualOutput {
    fn drop(&mut self) {
        if !self.created {
            return;
        }
        if let Ok(mut conn) = Connection::new() {
            match run(&mut conn, &format!("output {} unplug", self.name)) {
                Ok(()) => info!("removed virtual output {}", self.name),
                Err(e) => warn!("could not remove {}: {e:#}", self.name),
            }
        }
    }
}
