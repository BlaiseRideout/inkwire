//! "Prefer quality" refresh control (PROTOCOL.md 4.7): when frames stop
//! fitting the link at the current refresh, step down to a lower rate (see
//! [`StepDown`]) before letting PyroWave compress; step back up once frames
//! would fit at the higher rate again.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Over-budget frames within this window that trigger a step down.
const DOWN_WINDOW: Duration = Duration::from_secs(1);
const DOWN_FRAMES: usize = 2;
/// Minimum time at a rate before stepping down again.
const DOWN_DWELL: Duration = Duration::from_secs(1);
/// Minimum time at a rate before stepping up.
const UP_DWELL: Duration = Duration::from_secs(4);
/// Calm needed before stepping up; doubles (to `MAX_CALM`) if a step up
/// had to be undone soon after, so a borderline link doesn't flap.
const BASE_CALM: Duration = Duration::from_secs(3);
const MAX_CALM: Duration = Duration::from_secs(60);
const FLAP_WINDOW: Duration = Duration::from_secs(10);
/// A frame counts as fitting the higher rate if it's under this share of
/// that rate's budget.
const UP_HEADROOM: f64 = 0.8;

/// How prefer quality lowers the frame rate (a host setting, chosen in the
/// tray or with `--step-down`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StepDown {
    /// Send at the panel's next lower rate (never below 60 Hz) while the
    /// panel and virtual monitor stay at the native rate. 60 fps on a 90 Hz
    /// panel lands on an uneven 2-1 vsync cadence.
    #[default]
    Pace60,
    /// Send at exactly half the native rate (45 fps on 90 Hz), every other
    /// vsync: lower, but evenly spaced.
    Half,
    /// Experimental: switch the tablet's panel (only when Android says the
    /// switch is seamless) and the virtual monitor to the panel's next lower
    /// rate (not below 60 Hz) during heavy motion, and back when it calms.
    /// Without a seamless switch it behaves like `Pace60`.
    Panel,
}

impl StepDown {
    pub const ALL: [StepDown; 3] = [StepDown::Pace60, StepDown::Half, StepDown::Panel];

    pub fn as_str(self) -> &'static str {
        match self {
            StepDown::Pace60 => "pace60",
            StepDown::Half => "half",
            StepDown::Panel => "panel",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == s.trim())
    }

    /// The mode actually used at native rate `native_mhz`: where half the
    /// rate is already at least 60 Hz (a 120 Hz tablet), pacing to 60 is the
    /// even half rate, so the two are the same option.
    pub fn effective(self, native_mhz: u32) -> Self {
        if self == StepDown::Pace60 && half_is_even_floor(native_mhz) {
            StepDown::Half
        } else {
            self
        }
    }

    /// The modes worth offering at `native_mhz` (0 = no tablet yet: all).
    pub fn options(native_mhz: u32) -> Vec<Self> {
        if half_is_even_floor(native_mhz) {
            vec![StepDown::Half, StepDown::Panel]
        } else {
            Self::ALL.to_vec()
        }
    }

    /// Menu label, with the rates of a tablet at `native_mhz` when known.
    pub fn label(self, native_mhz: u32) -> String {
        let hz = |m: u32| format!("{:.0}", m as f64 / 1000.0);
        match (self, native_mhz) {
            (StepDown::Pace60, 0) => "Sending 60 fps (uneven on a 90 Hz panel)".into(),
            (StepDown::Pace60, n) => format!("Sending 60 fps (uneven on {} Hz)", hz(n)),
            (StepDown::Half, 0) => "Sending half rate, evenly (45 fps on 90 Hz)".into(),
            (StepDown::Half, n) => {
                format!("Sending {} fps, evenly (half of {} Hz)", hz(n / 2), hz(n))
            }
            (StepDown::Panel, _) => "Switching the panel to a lower rate (experimental)".into(),
        }
    }

    pub fn to_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Self {
        Self::ALL.get(v as usize).copied().unwrap_or_default()
    }
}

fn half_is_even_floor(native_mhz: u32) -> bool {
    native_mhz != 0 && native_mhz / 2 + 500 >= crate::proto::QUALITY_MIN_REFRESH_MHZ
}

/// Half rate never goes below this.
const HALF_MIN_MHZ: u32 = 20_000;

pub struct RateCtl {
    /// Allowed rates, highest first; `rates[0]` is the session's rate.
    rates: Vec<u32>,
    idx: usize,
    last_switch: Instant,
    last_up: Option<Instant>,
    over: VecDeque<Instant>,
    calm_since: Instant,
    calm_need: Duration,
}

impl RateCtl {
    /// `panel` is the device's rate list, `max` the session's chosen rate.
    pub fn new(panel: &[u32], max: u32, mode: StepDown, now: Instant) -> Self {
        let mut rates: Vec<u32> = if mode.effective(max) == StepDown::Half {
            // Only native and exactly half of it: anything in between lands
            // on an uneven vsync cadence.
            if max / 2 >= HALF_MIN_MHZ {
                vec![max / 2]
            } else {
                vec![]
            }
        } else {
            let lowest = panel.iter().copied().min().unwrap_or(max);
            let floor = crate::proto::QUALITY_MIN_REFRESH_MHZ.max(lowest);
            panel
                .iter()
                .copied()
                .filter(|&r| r <= max && r + 500 >= floor)
                .collect()
        };
        rates.push(max);
        rates.sort_unstable_by(|a, b| b.cmp(a));
        rates.dedup_by(|a, b| a.abs_diff(*b) < 500);
        RateCtl {
            rates,
            idx: 0,
            last_switch: now,
            last_up: None,
            over: VecDeque::new(),
            calm_since: now,
            calm_need: BASE_CALM,
        }
    }

    pub fn current(&self) -> u32 {
        self.rates[self.idx]
    }

    fn go(&mut self, idx: usize, now: Instant) -> Option<u32> {
        if idx < self.idx {
            self.last_up = Some(now);
        }
        self.idx = idx;
        self.last_switch = now;
        self.calm_since = now;
        self.over.clear();
        Some(self.current())
    }

    /// After each sent frame. `over`: it didn't fit the budget losslessly
    /// (compressed, or sent oversized). `bytes`: its size on the wire.
    /// `budget_for(mhz)`: per-frame budget at that rate. Returns a new rate
    /// to switch to.
    pub fn frame(
        &mut self,
        now: Instant,
        prefer_quality: bool,
        over: bool,
        bytes: usize,
        budget_for: impl Fn(u32) -> usize,
    ) -> Option<u32> {
        if !prefer_quality {
            return self.tick(now, false);
        }
        if over {
            self.over.push_back(now);
            self.calm_since = now;
        } else if self.idx > 0
            && bytes as f64 > budget_for(self.rates[self.idx - 1]) as f64 * UP_HEADROOM
        {
            self.calm_since = now;
        }
        while self
            .over
            .front()
            .is_some_and(|t| now.duration_since(*t) > DOWN_WINDOW)
        {
            self.over.pop_front();
        }
        if self.idx + 1 < self.rates.len()
            && self.over.len() >= DOWN_FRAMES
            && now.duration_since(self.last_switch) >= DOWN_DWELL
        {
            if self
                .last_up
                .is_some_and(|t| now.duration_since(t) < FLAP_WINDOW)
            {
                self.calm_need = (self.calm_need * 2).min(MAX_CALM);
            }
            return self.go(self.idx + 1, now);
        }
        None
    }

    /// Call regularly (also when nothing is being sent: an idle screen is calm).
    pub fn tick(&mut self, now: Instant, prefer_quality: bool) -> Option<u32> {
        if self.idx == 0 {
            if now.duration_since(self.last_switch) > MAX_CALM {
                self.calm_need = BASE_CALM;
            }
            return None;
        }
        if !prefer_quality {
            return self.go(0, now);
        }
        if now.duration_since(self.calm_since) >= self.calm_need
            && now.duration_since(self.last_switch) >= UP_DWELL
        {
            return self.go(self.idx - 1, now);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATES: [u32; 4] = [30_000, 60_000, 90_000, 120_000];

    fn budget(mhz: u32) -> usize {
        (100_000_000.0 / (mhz as f64 / 1000.0)) as usize // 100 MB/s link
    }

    #[test]
    fn rates_respect_max_and_60hz_floor() {
        let t = Instant::now();
        assert_eq!(
            RateCtl::new(&RATES, 90_000, StepDown::Pace60, t).rates,
            vec![90_000, 60_000]
        );
        assert_eq!(
            RateCtl::new(&[60_000, 90_000], 60_000, StepDown::Pace60, t).rates,
            vec![60_000]
        );
        // Panel whose lowest rate is above 60 Hz: that is the floor.
        assert_eq!(
            RateCtl::new(&[90_000, 120_000], 120_000, StepDown::Panel, t).rates,
            vec![120_000, 90_000]
        );
        // (Pace60 at 120 Hz is the even half rate, 60, which needs no panel mode.)
        assert_eq!(
            RateCtl::new(&[90_000, 120_000], 120_000, StepDown::Pace60, t).rates,
            vec![120_000, 60_000]
        );
        // 59.94 counts as 60.
        assert_eq!(
            RateCtl::new(&[59_940, 90_000], 90_000, StepDown::Pace60, t).rates,
            vec![90_000, 59_940]
        );
    }

    #[test]
    fn half_rate_is_exactly_half() {
        let t = Instant::now();
        let r = |max| RateCtl::new(&RATES, max, StepDown::Half, t).rates;
        assert_eq!(r(90_000), vec![90_000, 45_000]);
        assert_eq!(r(120_000), vec![120_000, 60_000]);
        assert_eq!(r(59_940), vec![59_940, 29_970]);
        // Panel mode uses the panel's own rates, like Pace60.
        assert_eq!(
            RateCtl::new(&RATES, 90_000, StepDown::Panel, t).rates,
            vec![90_000, 60_000]
        );
        assert_eq!(StepDown::parse("half"), Some(StepDown::Half));
        // On 120 Hz, pacing to 60 is the even half rate: one option.
        assert_eq!(
            RateCtl::new(&RATES, 120_000, StepDown::Pace60, t).rates,
            vec![120_000, 60_000]
        );
        assert_eq!(
            StepDown::options(120_000),
            vec![StepDown::Half, StepDown::Panel]
        );
        assert_eq!(StepDown::options(90_000).len(), 3);
        assert_eq!(StepDown::Pace60.effective(90_000), StepDown::Pace60);
        assert_eq!(StepDown::from_u8(StepDown::Panel.to_u8()), StepDown::Panel);
    }

    #[test]
    fn half_rate_steps_down_and_up() {
        let t0 = Instant::now();
        let mut rc = RateCtl::new(&RATES, 90_000, StepDown::Half, t0);
        let ms = |n| t0 + Duration::from_millis(n);
        rc.frame(ms(1100), true, true, 0, budget);
        assert_eq!(rc.frame(ms(1200), true, true, 0, budget), Some(45_000));
        assert_eq!(rc.frame(ms(6000), true, false, 1000, budget), None);
        assert_eq!(rc.tick(ms(9100), true), Some(90_000));
    }

    #[test]
    fn steps_down_before_compressing_then_back_up() {
        let t0 = Instant::now();
        let mut rc = RateCtl::new(&RATES, 90_000, StepDown::Pace60, t0);
        let ms = |n| t0 + Duration::from_millis(n);
        // One over-budget frame is a blip; two within a second step down.
        assert_eq!(rc.frame(ms(1100), true, true, 0, budget), None);
        assert_eq!(rc.frame(ms(1200), true, true, 0, budget), Some(60_000));
        // At the floor, more over-budget frames just compress.
        assert_eq!(rc.frame(ms(2300), true, true, 0, budget), None);
        assert_eq!(rc.frame(ms(2400), true, true, 0, budget), None);
        // Big-but-lossless frames (too big for 90 Hz) keep it at 60.
        assert_eq!(
            rc.frame(ms(5000), true, false, budget(90_000), budget),
            None
        );
        assert_eq!(rc.tick(ms(7000), true), None);
        // Small frames for 3 s (and 4 s since the switch): back up.
        assert_eq!(rc.frame(ms(6000), true, false, 1000, budget), None);
        assert_eq!(rc.tick(ms(8100), true), Some(90_000));
    }

    #[test]
    fn responsiveness_never_steps_down_and_returns_to_max() {
        let t0 = Instant::now();
        let mut rc = RateCtl::new(&RATES, 90_000, StepDown::Pace60, t0);
        let ms = |n| t0 + Duration::from_millis(n);
        assert_eq!(rc.frame(ms(1100), false, true, 0, budget), None);
        assert_eq!(rc.frame(ms(1200), false, true, 0, budget), None);
        assert_eq!(rc.current(), 90_000);
        rc.frame(ms(1300), true, true, 0, budget);
        assert_eq!(rc.frame(ms(1400), true, true, 0, budget), Some(60_000));
        // Switching the preset back goes straight to the top.
        assert_eq!(rc.tick(ms(1500), false), Some(90_000));
    }

    #[test]
    fn flapping_backs_off() {
        let t0 = Instant::now();
        let mut rc = RateCtl::new(&RATES, 90_000, StepDown::Pace60, t0);
        let ms = |n| t0 + Duration::from_millis(n);
        rc.frame(ms(1100), true, true, 0, budget);
        assert_eq!(rc.frame(ms(1200), true, true, 0, budget), Some(60_000));
        assert_eq!(rc.tick(ms(5300), true), Some(90_000));
        // Over budget again right after stepping up: back down, and the next
        // step up needs 6 s of calm instead of 3.
        rc.frame(ms(6400), true, true, 0, budget);
        assert_eq!(rc.frame(ms(6500), true, true, 0, budget), Some(60_000));
        assert_eq!(rc.tick(ms(11_000), true), None);
        assert_eq!(rc.tick(ms(12_600), true), Some(90_000));
    }
}
