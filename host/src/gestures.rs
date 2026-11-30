//! Touch gesture recognition on the host, kept separate from the pen.
//!
//! - 1-finger tap → left click, 2-finger tap → undo, 3-finger tap → redo
//! - 1-finger drag → pan (middle-button drag, or Space+drag)
//! - 2-finger pinch → zoom (Ctrl + hi-res wheel)
//!
//! A cancelled contact (palm) aborts the gesture without any action, and
//! touches are ignored while the pen is in range.

use crate::proto::{TOUCH_CANCELLED, TOUCH_DOWN, Touch};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Click {
        x: f32,
        y: f32,
    },
    /// Key combination (evdev key codes), pressed in order and released in reverse.
    Combo(Vec<u16>),
    PanStart {
        x: f32,
        y: f32,
    },
    PanMove {
        x: f32,
        y: f32,
    },
    PanEnd,
    /// Zoom by wheel notches in 1/120 units (positive = zoom in), at a point.
    Zoom {
        x: f32,
        y: f32,
        hi_res: i32,
    },
}

#[derive(Debug, Clone)]
pub struct Config {
    pub undo: Vec<u16>,
    pub redo: Vec<u16>,
    /// Movement (stream px) before a touch stops being a tap.
    pub slop: f32,
    pub tap_max_us: u64,
    /// Scale change for one full wheel notch while pinching.
    pub zoom_step: f32,
    pub one_finger_tap_clicks: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            undo: vec![29, 44],     // KEY_LEFTCTRL, KEY_Z
            redo: vec![29, 42, 44], // KEY_LEFTCTRL, KEY_LEFTSHIFT, KEY_Z
            slop: 12.0,
            tap_max_us: 300_000,
            zoom_step: 0.10,
            one_finger_tap_clicks: true,
        }
    }
}

type Point = (f32, f32);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    /// Fingers down, not yet moved past slop.
    Pending,
    Pan,
    Pinch,
    /// Gesture we don't act on (3+ fingers moving, palm, ...): wait for all up.
    Swallow,
}

pub struct Recognizer {
    pub cfg: Config,
    phase: Phase,
    /// id → (start, current)
    touches: HashMap<u16, (Point, Point)>,
    max_fingers: usize,
    start_us: u64,
    pinch_ref_dist: f32,
    zoom_accum: f32,
    last_centroid: (f32, f32),
}

impl Recognizer {
    pub fn new(cfg: Config) -> Self {
        Recognizer {
            cfg,
            phase: Phase::Idle,
            touches: HashMap::new(),
            max_fingers: 0,
            start_us: 0,
            pinch_ref_dist: 0.0,
            zoom_accum: 0.0,
            last_centroid: (0.0, 0.0),
        }
    }

    /// The pen touched the screen: drop any touch gesture in progress.
    pub fn cancel_all(&mut self) -> Vec<Action> {
        let mut out = vec![];
        if self.phase == Phase::Pan {
            out.push(Action::PanEnd);
        }
        self.touches.clear();
        self.phase = Phase::Idle;
        out
    }

    pub fn feed(&mut self, t: &Touch) -> Vec<Action> {
        let mut out = vec![];
        let mut lifted_any = false;
        for c in &t.contacts {
            match c.state {
                TOUCH_DOWN => {
                    let e = self.touches.entry(c.id).or_insert(((c.x, c.y), (c.x, c.y)));
                    e.1 = (c.x, c.y);
                }
                TOUCH_CANCELLED => {
                    // A contact the tablet rejected as a palm. One we never saw
                    // down (rejected from the start) is ignored.
                    if self.touches.remove(&c.id).is_some() {
                        if self.phase == Phase::Pan {
                            out.push(Action::PanEnd);
                        }
                        self.phase = Phase::Swallow;
                    }
                }
                _ => {
                    self.touches.remove(&c.id);
                    lifted_any = true;
                }
            }
        }
        let n = self.touches.len();

        if self.phase == Phase::Idle && n > 0 {
            self.phase = Phase::Pending;
            self.start_us = t.time_us;
            self.max_fingers = 0;
        }
        self.max_fingers = self.max_fingers.max(n);

        match self.phase {
            Phase::Pending => {
                if n == 0 {
                    // All lifted without moving: a tap?
                    if t.time_us.saturating_sub(self.start_us) <= self.cfg.tap_max_us {
                        match self.max_fingers {
                            1 if self.cfg.one_finger_tap_clicks => {
                                if let Some(c) = t.contacts.first() {
                                    out.push(Action::Click { x: c.x, y: c.y });
                                }
                            }
                            2 => out.push(Action::Combo(self.cfg.undo.clone())),
                            3 => out.push(Action::Combo(self.cfg.redo.clone())),
                            _ => {}
                        }
                    }
                } else if lifted_any {
                    // A finger lifted while others stay: still a candidate tap; keep waiting.
                } else if self.moved() {
                    match (self.max_fingers, n) {
                        (1, 1) => {
                            let p = self.centroid();
                            self.phase = Phase::Pan;
                            out.push(Action::PanStart { x: p.0, y: p.1 });
                            out.push(Action::PanMove { x: p.0, y: p.1 });
                        }
                        (2, 2) => {
                            self.phase = Phase::Pinch;
                            self.pinch_ref_dist = self.dist();
                            self.zoom_accum = 0.0;
                            self.last_centroid = self.centroid();
                        }
                        _ => self.phase = Phase::Swallow,
                    }
                }
            }
            Phase::Pan => {
                if n == 1 {
                    let p = self.centroid();
                    out.push(Action::PanMove { x: p.0, y: p.1 });
                } else {
                    out.push(Action::PanEnd);
                    self.phase = if n == 0 { Phase::Idle } else { Phase::Swallow };
                }
            }
            Phase::Pinch => {
                if n == 2 {
                    let p = self.centroid();
                    self.last_centroid = p;
                    let d = self.dist();
                    if self.pinch_ref_dist > 1.0 {
                        let ratio = d / self.pinch_ref_dist;
                        let notches = ratio.ln() / (1.0 + self.cfg.zoom_step).ln();
                        let hi_res = ((notches - self.zoom_accum) * 120.0) as i32;
                        if hi_res.abs() >= 15 {
                            self.zoom_accum += hi_res as f32 / 120.0;
                            out.push(Action::Zoom {
                                x: p.0,
                                y: p.1,
                                hi_res,
                            });
                        }
                    }
                } else {
                    self.phase = if n == 0 { Phase::Idle } else { Phase::Swallow };
                }
            }
            Phase::Swallow | Phase::Idle => {}
        }
        if n == 0 {
            self.phase = Phase::Idle;
        }
        out
    }

    fn moved(&self) -> bool {
        self.touches
            .values()
            .any(|(s, c)| ((c.0 - s.0).powi(2) + (c.1 - s.1).powi(2)).sqrt() > self.cfg.slop)
    }

    fn centroid(&self) -> (f32, f32) {
        let n = self.touches.len().max(1) as f32;
        let (sx, sy) = self
            .touches
            .values()
            .fold((0.0, 0.0), |a, (_, c)| (a.0 + c.0, a.1 + c.1));
        (sx / n, sy / n)
    }

    fn dist(&self) -> f32 {
        let v: Vec<_> = self.touches.values().map(|(_, c)| *c).collect();
        if v.len() < 2 {
            return 0.0;
        }
        ((v[0].0 - v[1].0).powi(2) + (v[0].1 - v[1].1).powi(2)).sqrt()
    }
}

/// Parse "ctrl+shift+z" style combos into evdev key codes.
pub fn parse_combo(s: &str) -> Result<Vec<u16>, String> {
    s.split('+')
        .map(|k| {
            let k = k.trim().to_lowercase();
            Ok(match k.as_str() {
                "ctrl" | "control" => 29,
                "shift" => 42,
                "alt" => 56,
                "super" | "meta" | "logo" => 125,
                "space" => 57,
                "tab" => 15,
                "esc" | "escape" => 1,
                "enter" | "return" => 28,
                "backspace" => 14,
                "delete" | "del" => 111,
                _ => {
                    let name = format!("KEY_{}", k.to_uppercase());
                    name.parse::<evdev::KeyCode>()
                        .map_err(|_| format!("unknown key '{k}' in '{s}'"))?
                        .code()
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{TOUCH_LIFTED, TouchContact};

    fn t(us: u64, cs: &[(u16, u8, f32, f32)]) -> Touch {
        Touch {
            time_us: us,
            contacts: cs
                .iter()
                .map(|&(id, state, x, y)| TouchContact {
                    id,
                    state,
                    x,
                    y,
                    pressure: 1.0,
                    major: 0.0,
                })
                .collect(),
        }
    }

    #[test]
    fn two_finger_tap_is_undo() {
        let mut r = Recognizer::new(Config::default());
        assert!(r.feed(&t(0, &[(0, TOUCH_DOWN, 100.0, 100.0)])).is_empty());
        assert!(
            r.feed(&t(
                30_000,
                &[(0, TOUCH_DOWN, 101.0, 100.0), (1, TOUCH_DOWN, 200.0, 100.0)]
            ))
            .is_empty()
        );
        assert!(
            r.feed(&t(
                120_000,
                &[
                    (0, TOUCH_LIFTED, 101.0, 100.0),
                    (1, TOUCH_DOWN, 200.0, 100.0)
                ]
            ))
            .is_empty()
        );
        let a = r.feed(&t(150_000, &[(1, TOUCH_LIFTED, 200.0, 100.0)]));
        assert_eq!(a, vec![Action::Combo(vec![29, 44])]);
    }

    #[test]
    fn three_finger_tap_is_redo() {
        let mut r = Recognizer::new(Config::default());
        r.feed(&t(
            0,
            &[
                (0, TOUCH_DOWN, 1.0, 1.0),
                (1, TOUCH_DOWN, 50.0, 1.0),
                (2, TOUCH_DOWN, 99.0, 1.0),
            ],
        ));
        let a = r.feed(&t(
            100_000,
            &[
                (0, TOUCH_LIFTED, 1.0, 1.0),
                (1, TOUCH_LIFTED, 50.0, 1.0),
                (2, TOUCH_LIFTED, 99.0, 1.0),
            ],
        ));
        assert_eq!(a, vec![Action::Combo(vec![29, 42, 44])]);
    }

    #[test]
    fn slow_tap_does_nothing_and_palm_aborts() {
        let mut r = Recognizer::new(Config::default());
        r.feed(&t(
            0,
            &[(0, TOUCH_DOWN, 1.0, 1.0), (1, TOUCH_DOWN, 50.0, 1.0)],
        ));
        assert!(
            r.feed(&t(
                900_000,
                &[(0, TOUCH_LIFTED, 1.0, 1.0), (1, TOUCH_LIFTED, 50.0, 1.0)]
            ))
            .is_empty()
        );
        r.feed(&t(
            1_000_000,
            &[(0, TOUCH_DOWN, 1.0, 1.0), (1, TOUCH_DOWN, 50.0, 1.0)],
        ));
        r.feed(&t(
            1_010_000,
            &[(0, TOUCH_CANCELLED, 1.0, 1.0), (1, TOUCH_DOWN, 50.0, 1.0)],
        ));
        assert!(
            r.feed(&t(1_050_000, &[(1, TOUCH_LIFTED, 50.0, 1.0)]))
                .is_empty()
        );
    }

    #[test]
    fn one_finger_drag_pans() {
        let mut r = Recognizer::new(Config::default());
        r.feed(&t(0, &[(0, TOUCH_DOWN, 100.0, 100.0)]));
        let a = r.feed(&t(10_000, &[(0, TOUCH_DOWN, 140.0, 100.0)]));
        assert_eq!(a[0], Action::PanStart { x: 140.0, y: 100.0 });
        let a = r.feed(&t(20_000, &[(0, TOUCH_DOWN, 160.0, 110.0)]));
        assert_eq!(a, vec![Action::PanMove { x: 160.0, y: 110.0 }]);
        let a = r.feed(&t(30_000, &[(0, TOUCH_LIFTED, 160.0, 110.0)]));
        assert_eq!(a, vec![Action::PanEnd]);
    }

    #[test]
    fn pinch_out_zooms_in() {
        let mut r = Recognizer::new(Config::default());
        r.feed(&t(
            0,
            &[(0, TOUCH_DOWN, 100.0, 100.0), (1, TOUCH_DOWN, 200.0, 100.0)],
        ));
        r.feed(&t(
            10_000,
            &[(0, TOUCH_DOWN, 80.0, 100.0), (1, TOUCH_DOWN, 220.0, 100.0)],
        ));
        let a = r.feed(&t(
            20_000,
            &[(0, TOUCH_DOWN, 50.0, 100.0), (1, TOUCH_DOWN, 250.0, 100.0)],
        ));
        assert!(
            a.iter()
                .any(|a| matches!(a, Action::Zoom { hi_res, .. } if *hi_res > 0)),
            "{a:?}"
        );
    }

    #[test]
    fn combos_parse() {
        assert_eq!(parse_combo("ctrl+shift+z").unwrap(), vec![29, 42, 44]);
        assert_eq!(parse_combo("ctrl+y").unwrap(), vec![29, 21]);
        assert!(parse_combo("ctrl+nope").is_err());
    }
}
