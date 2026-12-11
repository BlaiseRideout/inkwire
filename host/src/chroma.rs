//! Picks PyroWave's chroma (4:2:0 or 4:4:4) for motion while the session
//! runs. 4:2:0 halves the chroma samples: on the MovinkPad's Mali-G57 a
//! full-screen decode drops from ~38 ms to ~23 ms, and at low bits per pixel
//! it also looks better for the same bytes. Motion is refined to lossless
//! once it settles either way, so 4:4:4 only pays off when the tablet's GPU
//! and the link both have room for it.

use crate::pyrowave::{CHROMA_420, CHROMA_444};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Mode {
    /// Decide from the tablet's decode time and the link budget.
    #[default]
    Auto,
    Fixed420,
    Fixed444,
}

impl std::str::FromStr for Mode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Mode::Auto),
            "420" | "4:2:0" => Ok(Mode::Fixed420),
            "444" | "4:4:4" => Ok(Mode::Fixed444),
            _ => Err(format!("chroma must be auto, 420 or 444, not {s:?}")),
        }
    }
}

/// Decode cost of 4:2:0 relative to 4:4:4 (MovinkPad: 23 ms vs 38 ms).
const COST_420: f64 = 0.6;
/// 4:4:4 needs a full-screen decode within this share of the frame interval,
/// and leaves again above the higher one.
const GPU_ENTER_444: f64 = 0.55;
const GPU_LEAVE_444: f64 = 0.8;
/// Bits per screen pixel per frame the link must carry for 4:4:4.
const BPP_ENTER_444: f64 = 1.5;
const BPP_LEAVE_444: f64 = 1.0;
/// After a switch, stats still describe the old chroma for a while.
const SETTLE: Duration = Duration::from_secs(3);

pub struct ChromaCtl {
    mode: Mode,
    cur: i32,
    /// Device GPU ns per decoded pixel at 4:4:4 (converted if measured at 4:2:0).
    ns_per_px_444: Option<f64>,
    changed_at: Option<Instant>,
}

impl ChromaCtl {
    /// `can420` / `can444`: what the device decodes.
    pub fn new(mode: Mode, can420: bool, can444: bool) -> Self {
        let mode = match mode {
            _ if !can420 => Mode::Fixed444,
            _ if !can444 => Mode::Fixed420,
            m => m,
        };
        ChromaCtl {
            mode,
            // Until the tablet reports its decode time, assume it's slow.
            cur: if mode == Mode::Fixed444 {
                CHROMA_444
            } else {
                CHROMA_420
            },
            ns_per_px_444: None,
            changed_at: None,
        }
    }

    pub fn chroma(&self) -> i32 {
        self.cur
    }

    /// Both chromas may be used (CONFIGURE advertises both).
    pub fn switches(&self) -> bool {
        self.mode == Mode::Auto
    }

    /// A STATS window: `gpu_us` of PyroWave decodes over `kpx` thousand pixels.
    pub fn device_stats(&mut self, gpu_us: u32, kpx: u32, now: Instant) {
        if gpu_us == 0 || kpx < 100 {
            return; // too little PyroWave to judge
        }
        if self
            .changed_at
            .is_some_and(|t| now.duration_since(t) < SETTLE)
        {
            return;
        }
        let mut ns = gpu_us as f64 * 1000.0 / (kpx as f64 * 1000.0);
        if self.cur == CHROMA_420 {
            ns /= COST_420;
        }
        // Smooth: one window can be a small rect or a busy GPU.
        self.ns_per_px_444 = Some(match self.ns_per_px_444 {
            Some(old) => old * 0.6 + ns * 0.4,
            None => ns,
        });
    }

    /// Per frame: `screen_px` of the stream, its `interval_us`, and the bytes
    /// the links carry per frame. Returns the chroma for this frame.
    pub fn update(&mut self, screen_px: u64, interval_us: u64, budget: usize, now: Instant) -> i32 {
        if self.mode != Mode::Auto {
            return self.cur;
        }
        let bpp = budget as f64 * 8.0 / screen_px.max(1) as f64;
        let gpu_share = self
            .ns_per_px_444
            .map(|ns| ns * screen_px as f64 / 1000.0 / interval_us.max(1) as f64);
        let want = if self.cur == CHROMA_444 {
            let leave = bpp < BPP_LEAVE_444 || gpu_share.is_some_and(|g| g > GPU_LEAVE_444);
            if leave { CHROMA_420 } else { CHROMA_444 }
        } else {
            let enter = bpp > BPP_ENTER_444 && gpu_share.is_some_and(|g| g < GPU_ENTER_444);
            if enter { CHROMA_444 } else { CHROMA_420 }
        };
        if want != self.cur {
            log::info!(
                "PyroWave chroma now {} (tablet full-screen decode {}, link {bpp:.2} bits per pixel)",
                if want == CHROMA_444 { "4:4:4" } else { "4:2:0" },
                gpu_share
                    .map(|g| format!("{:.0}% of a frame at 4:4:4", g * 100.0))
                    .unwrap_or_else(|| "not measured yet".into()),
            );
            self.cur = want;
            self.changed_at = Some(now);
        }
        self.cur
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PX: u64 = 2200 * 1440;
    const T90: u64 = 11_111;

    #[test]
    fn slow_tablet_stays_420() {
        let now = Instant::now();
        let mut c = ChromaCtl::new(Mode::Auto, true, true);
        assert_eq!(c.update(PX, T90, 2_000_000, now), CHROMA_420);
        // MovinkPad: ~23 ms for a full screen at 4:2:0.
        c.device_stats(23_000, (PX / 1000) as u32, now);
        assert_eq!(c.update(PX, T90, 2_000_000, now), CHROMA_420);
    }

    #[test]
    fn fast_tablet_on_fast_link_gets_444_and_leaves_on_slow_link() {
        let mut now = Instant::now();
        let mut c = ChromaCtl::new(Mode::Auto, true, true);
        c.device_stats(2_000, (PX / 1000) as u32, now); // 2 ms at 4:2:0
        let fast = (PX as f64 * 2.0 / 8.0) as usize; // 2 bits per pixel
        assert_eq!(c.update(PX, T90, fast, now), CHROMA_444);
        now += Duration::from_secs(1);
        let slow = (PX as f64 * 0.5 / 8.0) as usize;
        assert_eq!(c.update(PX, T90, slow, now), CHROMA_420);
        // Between the thresholds: stays where it is.
        let mid = (PX as f64 * 1.2 / 8.0) as usize;
        assert_eq!(c.update(PX, T90, mid, now), CHROMA_420);
    }

    #[test]
    fn stats_right_after_a_switch_are_ignored() {
        let now = Instant::now();
        let mut c = ChromaCtl::new(Mode::Auto, true, true);
        c.device_stats(2_000, (PX / 1000) as u32, now);
        let fast = (PX as f64 * 2.0 / 8.0) as usize;
        assert_eq!(c.update(PX, T90, fast, now), CHROMA_444);
        // Still a 4:2:0 window, but read as 4:4:4: must not count.
        c.device_stats(1_000, (PX / 1000) as u32, now + Duration::from_secs(1));
        assert!((c.ns_per_px_444.unwrap() - 2_000.0 / PX as f64 * 1000.0 / COST_420).abs() < 1e-6);
    }

    #[test]
    fn fixed_modes_and_device_limits() {
        let now = Instant::now();
        let mut c = ChromaCtl::new(Mode::Fixed444, true, true);
        assert_eq!(c.update(PX, T90, 1000, now), CHROMA_444);
        let mut c = ChromaCtl::new(Mode::Auto, false, true);
        assert_eq!(c.update(PX, T90, 1000, now), CHROMA_444);
        assert!(!c.switches());
        let c = ChromaCtl::new(Mode::Fixed444, true, false);
        assert_eq!(c.chroma(), CHROMA_420);
    }
}
