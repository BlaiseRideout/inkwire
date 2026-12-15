//! Striped frames (PROTOCOL.md §8.3): with Wi-Fi assist up and the option on,
//! one frame's updates can be split across USB and Wi-Fi to fit more pixels
//! per frame during heavy motion. This module holds the pure parts: which
//! link each update goes over, and when to stop striping because Wi-Fi is
//! late too often.
//!
//! Fallback has two levels (agreed with the user):
//! 1. Wi-Fi parts arrive late or miss the device's deadline: stop striping and
//!    go back to the plain hybrid (USB carries frames, Wi-Fi refinement),
//!    retrying after a cooldown that grows with each failure.
//! 2. Wi-Fi stalls or its throughput collapses: refinement moves to USB's
//!    spare budget too; Wi-Fi keeps only the input copy and the stand-by role.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// What one link looks like to the scheduler.
#[derive(Clone, Copy, Debug)]
pub struct LinkModel {
    /// Throughput, bit/s.
    pub bps: f64,
    /// One-way latency plus margin, µs (half the best RTT, plus for Wi-Fi the
    /// measured lateness of earlier stripes).
    pub latency_us: f64,
    /// Bytes already queued ahead of this frame on the link.
    pub backlog: usize,
    /// Most bytes of one frame to put on the link (see [`COLD_BYTES`]).
    pub max_bytes: usize,
}

/// Per-frame cap on a Wi-Fi link that has carried little lately. After a
/// still screen the link has been idle: the TCP window has shrunk and the
/// tablet's radio may be dozing, so the first big part (half of a
/// full-screen change) took far longer than the model said and was lost.
/// Small parts warm it up within a few frames of motion.
pub const COLD_BYTES: usize = 32 * 1024;

impl LinkModel {
    fn start_us(&self) -> f64 {
        self.latency_us + self.backlog as f64 * 8e6 / self.bps.max(1.0)
    }
    fn us(&self, bytes: usize) -> f64 {
        bytes as f64 * 8e6 / self.bps.max(1.0)
    }
}

/// Splits a frame's updates between USB and Wi-Fi so the frame is complete
/// as early as possible: each update, largest first, goes to whichever link
/// would finish it sooner, counting that link's throughput, latency and what
/// it already has queued. `sizes[i] = None` must stay on USB (COPY: it is
/// ordered before the other updates). Returns `true` for updates to send
/// over Wi-Fi. Small frames stay on USB entirely, since USB finishes them
/// before Wi-Fi's latency is even over.
pub fn assign(sizes: &[Option<usize>], usb: LinkModel, wifi: LinkModel) -> Vec<bool> {
    let mut out = vec![false; sizes.len()];
    let mut order: Vec<usize> = (0..sizes.len()).filter(|&i| sizes[i].is_some()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(sizes[i].unwrap()));
    let mut t_usb = usb.start_us();
    let mut t_wifi = wifi.start_us();
    let mut on_wifi = 0;
    for i in order {
        let n = sizes[i].unwrap();
        let (fu, fw) = (t_usb + usb.us(n), t_wifi + wifi.us(n));
        if fw < fu && on_wifi + n <= wifi.max_bytes {
            out[i] = true;
            on_wifi += n;
            t_wifi = fw;
        } else {
            t_usb = fu;
        }
    }
    out
}

/// Extra bytes per frame Wi-Fi can deliver within one frame interval, after
/// its latency: added to USB's budget while striping.
pub fn wifi_budget(interval_us: f64, wifi: LinkModel) -> usize {
    let usable = (interval_us - wifi.start_us()).max(0.0);
    ((usable * wifi.bps / 8e6 * 0.7) as usize).min(wifi.max_bytes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Option off or no Wi-Fi assist: the plain hybrid.
    Off,
    /// Frames are split across both links.
    Striping,
    /// Level 1: Wi-Fi was late; plain hybrid until the cooldown ends.
    Paused,
    /// Level 2: Wi-Fi stalls; refinement goes over USB too.
    WifiStalled,
}

/// One acknowledged frame that had a part on Wi-Fi.
#[derive(Clone, Copy, Debug)]
struct Sample {
    /// Wi-Fi part finished this long after the USB part (device clock), µs.
    gap_us: i64,
    missed: bool,
}

/// Decides whether to stripe, from what the device reports about striped
/// frames and how the Wi-Fi sender is doing.
pub struct Ctl {
    samples: VecDeque<Sample>,
    /// Smoothed lateness of Wi-Fi parts, µs (scheduling margin).
    late_us: f64,
    paused_until: Option<Instant>,
    failures: u32,
    healthy_since: Option<Instant>,
    stalled_since: Option<Instant>,
    /// Last time the Wi-Fi sender looked stalled.
    last_stall: Option<Instant>,
}

/// Striped frames looked at to judge Wi-Fi.
const WINDOW: usize = 30;
/// Judge only with at least this many samples.
const MIN_SAMPLES: usize = 10;
/// More missed deadlines than this in the window: pause. A late part is
/// still shown when it arrives (§8.3), on real Wi-Fi typically 2-4 ms past
/// the deadline, and 3-5% of striped frames missed it with no worse
/// trouble; pausing at the second miss kept striping off most of the time.
const MAX_MISSED: usize = 3;
const BASE_COOLDOWN: Duration = Duration::from_secs(5);
const MAX_COOLDOWN: Duration = Duration::from_secs(60);
/// Striping this long without trouble forgets earlier failures.
const FORGIVE: Duration = Duration::from_secs(30);
/// Level 2 ends after Wi-Fi has been fine this long.
const STALL_RECOVERY: Duration = Duration::from_secs(10);

impl Default for Ctl {
    fn default() -> Self {
        Ctl {
            samples: VecDeque::new(),
            late_us: 0.0,
            paused_until: None,
            failures: 0,
            healthy_since: None,
            stalled_since: None,
            last_stall: None,
        }
    }
}

impl Ctl {
    /// Current level. `enabled`: the option is on and Wi-Fi assist is up.
    pub fn level(&self, enabled: bool, now: Instant) -> Level {
        if self.stalled_since.is_some() {
            Level::WifiStalled
        } else if !enabled {
            Level::Off
        } else if self.paused_until.is_some_and(|t| now < t) {
            Level::Paused
        } else {
            Level::Striping
        }
    }

    /// Seconds until striping is retried (level 1).
    pub fn retry_in(&self, now: Instant) -> Option<Duration> {
        self.paused_until
            .filter(|t| *t > now)
            .map(|t| t.duration_since(now))
    }

    /// Scheduling margin for Wi-Fi: how late its parts have been lately.
    pub fn margin_us(&self) -> f64 {
        self.late_us.max(0.0)
    }

    /// A striped frame was acknowledged. `gap_us`: when its Wi-Fi part
    /// finished minus when its USB part finished (device clock); `missed`:
    /// some of the Wi-Fi part didn't make the deadline. `interval_us`: the
    /// frame interval. Returns true if this pauses striping (level 1).
    pub fn on_ack(&mut self, gap_us: i64, missed: bool, interval_us: f64, now: Instant) -> bool {
        // Acks during a pause are from frames striped before it: ignore them.
        if self.paused_until.is_some_and(|t| now < t) || self.stalled_since.is_some() {
            return false;
        }
        let g = gap_us.clamp(-(interval_us as i64), 4 * interval_us as i64) as f64;
        self.late_us += 0.2 * (g - self.late_us);
        self.samples.push_back(Sample { gap_us, missed });
        if self.samples.len() > WINDOW {
            self.samples.pop_front();
        }
        let n_missed = self.samples.iter().filter(|s| s.missed).count();
        let too_late = self.samples.len() >= MIN_SAMPLES && {
            let mut g: Vec<i64> = self.samples.iter().map(|s| s.gap_us).collect();
            g.sort_unstable();
            let p90 = g[(g.len() * 9 / 10).min(g.len() - 1)];
            p90 as f64 > interval_us / 2.0
        };
        if n_missed > MAX_MISSED || too_late {
            let cooldown = (BASE_COOLDOWN * 2u32.pow(self.failures.min(4))).min(MAX_COOLDOWN);
            self.failures += 1;
            self.paused_until = Some(now + cooldown);
            self.samples.clear();
            self.late_us = 0.0;
            self.healthy_since = None;
            return true;
        }
        let since = *self.healthy_since.get_or_insert(now);
        if now.duration_since(since) >= FORGIVE {
            self.failures = 0;
        }
        false
    }

    /// Wi-Fi sender health, checked every loop: `stalled` when a write has
    /// been blocked for long or its throughput collapsed. Returns
    /// `Some(true)` on entering level 2, `Some(false)` on leaving it.
    pub fn wifi_health(&mut self, stalled: bool, now: Instant) -> Option<bool> {
        if stalled {
            self.last_stall = Some(now);
            if self.stalled_since.is_none() {
                self.stalled_since = Some(now);
                self.samples.clear();
                return Some(true);
            }
        } else if self.stalled_since.is_some()
            && self
                .last_stall
                .is_none_or(|t| now.duration_since(t) >= STALL_RECOVERY)
        {
            self.stalled_since = None;
            // Back to the hybrid; striping waits out a cooldown as after level 1.
            self.paused_until = Some(now + BASE_COOLDOWN);
            self.healthy_since = None;
            return Some(false);
        }
        None
    }

    /// Wi-Fi assist went away or came back: start over (keeps the backoff).
    pub fn reset_link(&mut self) {
        self.samples.clear();
        self.late_us = 0.0;
        self.stalled_since = None;
        self.last_stall = None;
        self.healthy_since = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USB: LinkModel = LinkModel {
        bps: 300e6,
        latency_us: 300.0,
        backlog: 0,
        max_bytes: usize::MAX,
    };
    const WIFI: LinkModel = LinkModel {
        bps: 200e6,
        latency_us: 2500.0,
        backlog: 0,
        max_bytes: usize::MAX,
    };

    #[test]
    fn a_stalled_wifi_link_gets_nothing_and_adds_no_budget() {
        // What `Aux::model` reports while Wi-Fi has stopped acknowledging.
        let stalled = LinkModel {
            latency_us: 1e12,
            ..WIFI
        };
        let sizes: Vec<Option<usize>> = (0..20).map(|_| Some(60_000)).collect();
        assert!(assign(&sizes, USB, WIFI).iter().any(|w| *w));
        assert!(assign(&sizes, USB, stalled).iter().all(|w| !*w));
        assert_eq!(wifi_budget(11_111.0, stalled), 0);
    }

    #[test]
    fn small_frames_stay_on_usb() {
        let a = assign(&[Some(5_000), Some(8_000), None], USB, WIFI);
        assert_eq!(a, vec![false, false, false]);
    }

    #[test]
    fn heavy_frames_split_by_throughput() {
        // 16 pieces of 40 KB = 640 KB: USB alone needs ~17 ms.
        let sizes = vec![Some(40_000); 16];
        let a = assign(&sizes, USB, WIFI);
        let w = a.iter().filter(|x| **x).count();
        assert!(w > 3 && w < 10, "{w} on Wi-Fi");
        // Both links finish within one piece of each other.
        let fu = USB.latency_us + USB.us(40_000 * (16 - w));
        let fw = WIFI.latency_us + WIFI.us(40_000 * w);
        assert!((fu - fw).abs() < USB.us(40_000) + WIFI.us(40_000));
    }

    #[test]
    fn cold_wifi_gets_only_a_small_part() {
        let cold = LinkModel {
            max_bytes: COLD_BYTES,
            ..WIFI
        };
        let sizes: Vec<Option<usize>> = (0..40).map(|_| Some(10_000)).collect();
        let on = assign(&sizes, USB, cold);
        let wifi: usize = on
            .iter()
            .zip(&sizes)
            .filter(|(w, _)| **w)
            .map(|(_, s)| s.unwrap())
            .sum();
        assert!(wifi > 0 && wifi <= COLD_BYTES, "{wifi}");
        assert!(assign(&sizes, USB, WIFI).iter().filter(|w| **w).count() > 4);
        assert!(wifi_budget(11_111.0, cold) <= COLD_BYTES);
    }

    #[test]
    fn copy_never_goes_over_wifi() {
        let mut sizes = vec![Some(100_000); 8];
        sizes.insert(0, None);
        let a = assign(&sizes, USB, WIFI);
        assert!(!a[0]);
        assert!(a.iter().any(|x| *x));
    }

    #[test]
    fn wifi_backlog_and_lateness_push_work_to_usb() {
        let sizes = vec![Some(40_000); 16];
        let busy = LinkModel {
            backlog: 200_000,
            ..WIFI
        };
        let late = LinkModel {
            latency_us: 12_000.0,
            ..WIFI
        };
        let base = assign(&sizes, USB, WIFI).iter().filter(|x| **x).count();
        assert!(assign(&sizes, USB, busy).iter().filter(|x| **x).count() < base);
        assert!(assign(&sizes, USB, late).iter().filter(|x| **x).count() < base);
    }

    #[test]
    fn wifi_budget_shrinks_with_latency() {
        let iv = 1e6 / 90.0;
        assert!(wifi_budget(iv, WIFI) > 150_000);
        let slow = LinkModel {
            latency_us: iv,
            ..WIFI
        };
        assert_eq!(wifi_budget(iv, slow), 0);
    }

    #[test]
    fn late_wifi_pauses_with_growing_cooldown() {
        let iv = 11_111.0;
        let mut c = Ctl::default();
        let t0 = Instant::now();
        assert_eq!(c.level(true, t0), Level::Striping);
        for _ in 0..9 {
            assert!(!c.on_ack(500, false, iv, t0));
        }
        // Mostly late by more than half a frame.
        let mut paused = false;
        for _ in 0..20 {
            paused |= c.on_ack(8_000, false, iv, t0);
        }
        assert!(paused);
        assert_eq!(c.level(true, t0), Level::Paused);
        let first = c.retry_in(t0).unwrap();
        assert_eq!(first, BASE_COOLDOWN);
        let t1 = t0 + first;
        assert_eq!(c.level(true, t1), Level::Striping);
        // Missed deadlines pause again, for longer.
        for _ in 0..MAX_MISSED {
            assert!(!c.on_ack(0, true, iv, t1));
        }
        assert!(c.on_ack(0, true, iv, t1));
        assert_eq!(c.retry_in(t1).unwrap(), BASE_COOLDOWN * 2);
    }

    #[test]
    fn on_time_wifi_keeps_striping_and_forgives() {
        let iv = 11_111.0;
        let mut c = Ctl::default();
        let t0 = Instant::now();
        c.failures = 3;
        for i in 0..200u64 {
            assert!(!c.on_ack(-200, false, iv, t0 + Duration::from_millis(i * 200)));
        }
        assert_eq!(c.failures, 0);
        assert_eq!(c.margin_us(), 0.0);
    }

    #[test]
    fn stalled_wifi_is_level_two_until_it_recovers() {
        let mut c = Ctl::default();
        let t0 = Instant::now();
        assert_eq!(c.wifi_health(true, t0), Some(true));
        assert_eq!(c.level(true, t0), Level::WifiStalled);
        assert_eq!(c.level(false, t0), Level::WifiStalled);
        assert_eq!(c.wifi_health(false, t0 + Duration::from_secs(5)), None);
        let t1 = t0 + STALL_RECOVERY;
        assert_eq!(c.wifi_health(false, t1), Some(false));
        // Back to the hybrid first; striping after a cooldown.
        assert_eq!(c.level(true, t1), Level::Paused);
        assert_eq!(c.level(true, t1 + BASE_COOLDOWN), Level::Striping);
    }
}
