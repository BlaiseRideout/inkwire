//! Input injection: a virtual pen tablet and a virtual multitouch screen via
//! uinput (evdev crate). libinput picks them up like real tablets, and Sway
//! maps them to the tablet's output with `map_to_output`.
//!
//! A keyboard and mouse connected to the tablet (Bluetooth or USB) get their
//! own devices, "Inkwire Keyboard" and "Inkwire Mouse": a plain keyboard and a
//! relative mouse, not mapped to any output, so the mouse moves the cursor
//! across the whole desktop like any other mouse.

use crate::proto::{self, Mouse, Pen, Touch};
use anyhow::{Context, Result};
use evdev::{
    AbsInfo, AbsoluteAxisCode as Abs, AttributeSet, BusType, EventType, InputEvent, InputId,
    KeyCode, PropType, RelativeAxisCode as Rel, UinputAbsSetup, uinput::VirtualDevice,
};
use std::collections::{BTreeSet, HashMap};

// libinput "touch arbitration": a tablet pairs with the first touchscreen it
// sees (any device group) and drops that touchscreen's touches in a
// 200x250 mm box around the pen while it's in range (all of them when tilt X
// is exactly 0), which is nearly the whole tablet screen. Only a touchscreen
// in the pen's own device group replaces that pairing, so the host makes an
// idle decoy touchscreen, and the udev rule in data/90-inkwire-input.rules
// puts it in the pen's group and every other device in a group of its own.
// The real touchscreen is then never arbitrated; the tablet does palm
// rejection. (No `phys`: evdev 0.13's UI_SET_PHYS ioctl has the wrong size
// and fails with EINVAL.)
pub const VENDOR: u16 = 0x1209; // pid.codes open-source vendor id
pub const PRODUCT_PEN: u16 = 0x494b;
pub const PRODUCT_TOUCH: u16 = 0x494c;
pub const PRODUCT_KEYS: u16 = 0x494d;
pub const PEN_NAME: &str = "Inkwire Pen";
pub const TOUCH_NAME: &str = "Inkwire Touch";
pub const KEYS_NAME: &str = "Inkwire Keys";
pub const PRODUCT_POINTER: u16 = 0x494e;
pub const POINTER_NAME: &str = "Inkwire Pointer";
pub const PRODUCT_KEYBOARD: u16 = 0x494f;
pub const KEYBOARD_NAME: &str = "Inkwire Keyboard";
pub const PRODUCT_MOUSE: u16 = 0x4950;
pub const MOUSE_NAME: &str = "Inkwire Mouse";
pub const PRODUCT_DECOY: u16 = 0x4951;
pub const DECOY_NAME: &str = "Inkwire Pen Arbitration Decoy";

/// Key codes the keyboard device can send: the `KEY_*` range below the
/// buttons, and the extended keys after them (`KEY_OK` .. `KEY_KBD_LCD_MENU5`).
fn keyboard_code(code: u32) -> bool {
    (1..=0xff).contains(&code) || (0x160..=0x2bf).contains(&code)
}

const MOUSE_BUTTONS: [(u8, KeyCode); 5] = [
    (proto::mouse::LEFT, KeyCode::BTN_LEFT),
    (proto::mouse::RIGHT, KeyCode::BTN_RIGHT),
    (proto::mouse::MIDDLE, KeyCode::BTN_MIDDLE),
    (proto::mouse::BACK, KeyCode::BTN_SIDE),
    (proto::mouse::FORWARD, KeyCode::BTN_EXTRA),
];

/// How a one-finger drag pans the canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanMode {
    /// Hold the middle mouse button (Krita, GIMP, Inkscape, browsers).
    Middle,
    /// Hold Space and the left button (Clip Studio Paint, Photoshop-style apps).
    Space,
}

/// Sub-pixel units per stream pixel on the X/Y axes.
const SUB: f32 = 16.0;
const PRESSURE_MAX: i32 = 65535;
const DISTANCE_MAX: i32 = 1024;
const MAX_SLOTS: i32 = 16;
const BTN_STYLUS3: KeyCode = KeyCode(0x149);
const MT_TOOL_FINGER: i32 = 0;

pub struct Geometry {
    pub width: u32,
    pub height: u32,
    /// Physical size of the active area in mm (0 = unknown → assume 96 dpi).
    pub width_mm: f32,
    pub height_mm: f32,
}

impl Geometry {
    fn res(&self) -> (i32, i32) {
        let rx = if self.width_mm > 0.0 {
            self.width as f32 * SUB / self.width_mm
        } else {
            SUB * 96.0 / 25.4
        };
        let ry = if self.height_mm > 0.0 {
            self.height as f32 * SUB / self.height_mm
        } else {
            SUB * 96.0 / 25.4
        };
        (rx.round().max(1.0) as i32, ry.round().max(1.0) as i32)
    }
}

/// Whole units of `v` plus what was left over last time; keeps the new remainder.
fn split(v: f32, rem: &mut f32) -> i32 {
    if !v.is_finite() {
        return 0;
    }
    let total = v + *rem;
    let whole = total.trunc();
    *rem = total - whole;
    whole as i32
}

fn abs(code: Abs, min: i32, max: i32, res: i32) -> UinputAbsSetup {
    UinputAbsSetup::new(code, AbsInfo::new(0, min, max, 0, 0, res))
}

fn ev(ty: EventType, code: u16, value: i32) -> InputEvent {
    InputEvent::new(ty.0, code, value)
}
fn ev_abs(code: Abs, v: i32) -> InputEvent {
    ev(EventType::ABSOLUTE, code.0, v)
}
fn ev_key(code: KeyCode, v: bool) -> InputEvent {
    ev(EventType::KEY, code.0, v as i32)
}

pub struct Injector {
    pen: VirtualDevice,
    /// Never sends anything; see the comment at the top.
    _decoy: VirtualDevice,
    touch: VirtualDevice,
    keys: VirtualDevice,
    pointer: VirtualDevice,
    keyboard: VirtualDevice,
    mouse: VirtualDevice,
    /// Keys held on [Self::keyboard], released if the session ends first.
    held_keys: BTreeSet<u16>,
    mouse_buttons: u8,
    /// Sub-count motion and sub-notch (1/120) wheel left over, so slow
    /// fractional motion still adds up.
    mouse_rem: (f32, f32),
    mouse_wheel_rem: (f32, f32),
    mouse_wheel_notch_rem: (i32, i32),
    pub pan_mode: PanMode,
    panning: bool,
    wheel_rem: i32,
    geo: Geometry,
    pen_tool: u8,
    pen_buttons: u8,
    pen_touching: bool,
    /// Says whether a pen tap with the barrel button held, at the cursor,
    /// should be a right click (desktop shell surfaces like the tray, and
    /// apps the user listed), rather than a tap with the button held.
    pub barrel_right_click: Option<fn() -> bool>,
    /// Pen button bit (proto::pen::BUTTON*) that turns the pen into the
    /// eraser while held, as the eraser end would; 0 = none.
    pub eraser_button: u8,
    /// The current pen touch is being sent as a right click.
    right_clicking: bool,
    /// Android pointer id → slot.
    slots: HashMap<u16, i32>,
    next_tracking_id: i32,
}

impl Injector {
    pub fn new(geo: Geometry) -> Result<Self> {
        let (rx, ry) = geo.res();
        let xmax = (geo.width as f32 * SUB) as i32 - 1;
        let ymax = (geo.height as f32 * SUB) as i32 - 1;
        let direct = {
            let mut p = AttributeSet::<PropType>::new();
            p.insert(PropType::DIRECT);
            p
        };

        let mut pen_keys = AttributeSet::<KeyCode>::new();
        for k in [
            KeyCode::BTN_TOOL_PEN,
            KeyCode::BTN_TOOL_RUBBER,
            KeyCode::BTN_TOUCH,
            KeyCode::BTN_STYLUS,
            KeyCode::BTN_STYLUS2,
            BTN_STYLUS3,
        ] {
            pen_keys.insert(k);
        }
        // Tilt in degrees; libinput reads the resolution as units per radian.
        let pen = VirtualDevice::builder()
            .context(
                "opening /dev/uinput (are you in the 'input' group / is the udev rule installed?)",
            )?
            .name(PEN_NAME)
            .input_id(InputId::new(BusType::BUS_VIRTUAL, VENDOR, PRODUCT_PEN, 1))
            .with_properties(&direct)?
            .with_keys(&pen_keys)?
            .with_absolute_axis(&abs(Abs::ABS_X, 0, xmax, rx))?
            .with_absolute_axis(&abs(Abs::ABS_Y, 0, ymax, ry))?
            .with_absolute_axis(&abs(Abs::ABS_PRESSURE, 0, PRESSURE_MAX, 0))?
            .with_absolute_axis(&abs(Abs::ABS_TILT_X, -90, 90, 57))?
            .with_absolute_axis(&abs(Abs::ABS_TILT_Y, -90, 90, 57))?
            .with_absolute_axis(&abs(Abs::ABS_DISTANCE, 0, DISTANCE_MAX, 0))?
            .build()?;

        let mut touch_keys = AttributeSet::<KeyCode>::new();
        touch_keys.insert(KeyCode::BTN_TOUCH);
        // Made before the real touchscreen so it's the first one libinput
        // sees even if the udev rule is missing.
        let decoy = VirtualDevice::builder()?
            .name(DECOY_NAME)
            .input_id(InputId::new(BusType::BUS_VIRTUAL, VENDOR, PRODUCT_DECOY, 1))
            .with_properties(&direct)?
            .with_keys(&touch_keys)?
            .with_absolute_axis(&abs(Abs::ABS_X, 0, xmax, rx))?
            .with_absolute_axis(&abs(Abs::ABS_Y, 0, ymax, ry))?
            .with_absolute_axis(&abs(Abs::ABS_MT_SLOT, 0, 1, 0))?
            .with_absolute_axis(&abs(Abs::ABS_MT_TRACKING_ID, 0, 65535, 0))?
            .with_absolute_axis(&abs(Abs::ABS_MT_POSITION_X, 0, xmax, rx))?
            .with_absolute_axis(&abs(Abs::ABS_MT_POSITION_Y, 0, ymax, ry))?
            .build()?;
        let touch = VirtualDevice::builder()?
            .name(TOUCH_NAME)
            .input_id(InputId::new(BusType::BUS_VIRTUAL, VENDOR, PRODUCT_TOUCH, 1))
            .with_properties(&direct)?
            .with_keys(&touch_keys)?
            .with_absolute_axis(&abs(Abs::ABS_X, 0, xmax, rx))?
            .with_absolute_axis(&abs(Abs::ABS_Y, 0, ymax, ry))?
            .with_absolute_axis(&abs(Abs::ABS_MT_SLOT, 0, MAX_SLOTS - 1, 0))?
            .with_absolute_axis(&abs(Abs::ABS_MT_TRACKING_ID, 0, 65535, 0))?
            .with_absolute_axis(&abs(Abs::ABS_MT_POSITION_X, 0, xmax, rx))?
            .with_absolute_axis(&abs(Abs::ABS_MT_POSITION_Y, 0, ymax, ry))?
            .with_absolute_axis(&abs(Abs::ABS_MT_PRESSURE, 0, 1023, 0))?
            .with_absolute_axis(&abs(Abs::ABS_MT_TOUCH_MAJOR, 0, xmax, rx))?
            .with_absolute_axis(&abs(Abs::ABS_MT_TOOL_TYPE, 0, 2, 0))?
            .build()?;

        let mut all_keys = AttributeSet::<KeyCode>::new();
        for code in 1..=248u16 {
            all_keys.insert(KeyCode(code));
        }
        let keys = VirtualDevice::builder()?
            .name(KEYS_NAME)
            .input_id(InputId::new(BusType::BUS_VIRTUAL, VENDOR, PRODUCT_KEYS, 1))
            .with_keys(&all_keys)?
            .build()?;

        let mut ptr_keys = AttributeSet::<KeyCode>::new();
        for k in [KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE] {
            ptr_keys.insert(k);
        }
        let mut rel = AttributeSet::<Rel>::new();
        for r in [
            Rel::REL_WHEEL,
            Rel::REL_HWHEEL,
            Rel::REL_WHEEL_HI_RES,
            Rel::REL_HWHEEL_HI_RES,
        ] {
            rel.insert(r);
        }
        // Absolute pointer (like a VM "tablet" mouse): udev classifies it as a mouse
        // with absolute motion, which compositors map to an output.
        let pointer = VirtualDevice::builder()?
            .name(POINTER_NAME)
            .input_id(InputId::new(
                BusType::BUS_VIRTUAL,
                VENDOR,
                PRODUCT_POINTER,
                1,
            ))
            .with_keys(&ptr_keys)?
            .with_relative_axes(&rel)?
            .with_absolute_axis(&abs(Abs::ABS_X, 0, xmax, rx))?
            .with_absolute_axis(&abs(Abs::ABS_Y, 0, ymax, ry))?
            .build()?;

        let mut kb_keys = AttributeSet::<KeyCode>::new();
        for code in (1..=0x2bfu16).filter(|c| keyboard_code(*c as u32)) {
            kb_keys.insert(KeyCode(code));
        }
        let keyboard = VirtualDevice::builder()?
            .name(KEYBOARD_NAME)
            .input_id(InputId::new(
                BusType::BUS_VIRTUAL,
                VENDOR,
                PRODUCT_KEYBOARD,
                1,
            ))
            .with_keys(&kb_keys)?
            .build()?;

        let mut mouse_keys = AttributeSet::<KeyCode>::new();
        for (_, k) in MOUSE_BUTTONS {
            mouse_keys.insert(k);
        }
        let mut mouse_rel = AttributeSet::<Rel>::new();
        for r in [
            Rel::REL_X,
            Rel::REL_Y,
            Rel::REL_WHEEL,
            Rel::REL_HWHEEL,
            Rel::REL_WHEEL_HI_RES,
            Rel::REL_HWHEEL_HI_RES,
        ] {
            mouse_rel.insert(r);
        }
        let mouse = VirtualDevice::builder()?
            .name(MOUSE_NAME)
            .input_id(InputId::new(BusType::BUS_VIRTUAL, VENDOR, PRODUCT_MOUSE, 1))
            .with_keys(&mouse_keys)?
            .with_relative_axes(&mouse_rel)?
            .build()?;

        Ok(Injector {
            pen,
            _decoy: decoy,
            touch,
            keys,
            pointer,
            keyboard,
            mouse,
            held_keys: BTreeSet::new(),
            mouse_buttons: 0,
            mouse_rem: (0.0, 0.0),
            mouse_wheel_rem: (0.0, 0.0),
            mouse_wheel_notch_rem: (0, 0),
            pan_mode: PanMode::Middle,
            panning: false,
            wheel_rem: 0,
            geo,
            pen_tool: 0,
            pen_buttons: 0,
            pen_touching: false,
            barrel_right_click: None,
            eraser_button: 0,
            right_clicking: false,
            slots: HashMap::new(),
            next_tracking_id: 1,
        })
    }

    fn xy(&self, x: f32, y: f32) -> (i32, i32) {
        let x = (x.clamp(0.0, self.geo.width as f32 - 1.0 / SUB) * SUB) as i32;
        let y = (y.clamp(0.0, self.geo.height as f32 - 1.0 / SUB) * SUB) as i32;
        (x, y)
    }

    pub fn pen(&mut self, p: &Pen) -> Result<()> {
        let barrel_held = p.buttons & proto::pen::BUTTON1 != 0;
        // The eraser side button: the pen becomes the eraser tool while it's
        // held (apps treat that as the eraser end), and the button itself
        // isn't pressed.
        let mut q = *p;
        if self.eraser_button != 0
            && q.tool == proto::pen::TOOL_PEN
            && q.buttons & self.eraser_button != 0
        {
            q.tool = proto::pen::TOOL_ERASER;
            q.buttons &= !self.eraser_button;
        }
        let p = &q;
        let mut evs = Vec::with_capacity(12);
        let tool_key = |t: u8| {
            if t == proto::pen::TOOL_ERASER {
                KeyCode::BTN_TOOL_RUBBER
            } else {
                KeyCode::BTN_TOOL_PEN
            }
        };
        let tool = if p.buttons & proto::pen::IN_RANGE != 0 {
            p.tool
        } else {
            proto::pen::TOOL_NONE
        };

        let touching_now = tool != proto::pen::TOOL_NONE && p.buttons & proto::pen::TOUCHING != 0;
        // Barrel button held as the pen lands on the tray or a panel: a right
        // click (those don't take tablet input, and Hyprland passes stylus
        // buttons on only as tablet events). Drawing apps keep the button.
        if touching_now
            && !self.pen_touching
            && barrel_held
            && self.barrel_right_click.is_some_and(|here| here())
        {
            self.move_to(p.x, p.y)?;
            self.pointer.emit(&[ev_key(KeyCode::BTN_RIGHT, true)])?;
            self.right_clicking = true;
        }
        self.pen_touching = touching_now;
        if self.right_clicking && !touching_now {
            self.pointer.emit(&[ev_key(KeyCode::BTN_RIGHT, false)])?;
            self.right_clicking = false;
        }

        // Tool changed (or left range): release everything on the old tool first.
        if self.pen_tool != proto::pen::TOOL_NONE && tool != self.pen_tool {
            evs.push(ev_key(KeyCode::BTN_TOUCH, false));
            evs.push(ev_abs(Abs::ABS_PRESSURE, 0));
            for (bit, k) in self.button_keys() {
                if self.pen_buttons & bit != 0 {
                    evs.push(ev_key(k, false));
                }
            }
            evs.push(ev_key(tool_key(self.pen_tool), false));
            self.pen.emit(&evs)?;
            evs.clear();
            self.pen_buttons = 0;
        }
        if tool == proto::pen::TOOL_NONE {
            self.pen_tool = tool;
            return Ok(());
        }

        let (x, y) = self.xy(p.x, p.y);
        evs.push(ev_abs(Abs::ABS_X, x));
        evs.push(ev_abs(Abs::ABS_Y, y));
        // While it's a right click, the pen itself only hovers.
        let touching = p.buttons & proto::pen::TOUCHING != 0 && !self.right_clicking;
        let pressure = if touching {
            (p.pressure.clamp(0.0, 1.0) * PRESSURE_MAX as f32) as i32
        } else {
            0
        };
        evs.push(ev_abs(Abs::ABS_PRESSURE, pressure));
        evs.push(ev_abs(
            Abs::ABS_TILT_X,
            p.tilt_x_deg.clamp(-90.0, 90.0).round() as i32,
        ));
        evs.push(ev_abs(
            Abs::ABS_TILT_Y,
            p.tilt_y_deg.clamp(-90.0, 90.0).round() as i32,
        ));
        if p.distance >= 0.0 {
            evs.push(ev_abs(
                Abs::ABS_DISTANCE,
                if touching {
                    0
                } else {
                    (p.distance.min(1.0) * DISTANCE_MAX as f32) as i32
                },
            ));
        }
        if tool != self.pen_tool {
            evs.push(ev_key(tool_key(tool), true));
        }
        evs.push(ev_key(KeyCode::BTN_TOUCH, touching));
        for (bit, k) in self.button_keys() {
            if (p.buttons ^ self.pen_buttons) & bit != 0 {
                evs.push(ev_key(k, p.buttons & bit != 0));
            }
        }
        self.pen.emit(&evs)?;
        self.pen_tool = tool;
        self.pen_buttons =
            p.buttons & (proto::pen::BUTTON1 | proto::pen::BUTTON2 | proto::pen::BUTTON3);
        Ok(())
    }

    fn button_keys(&self) -> [(u8, KeyCode); 3] {
        [
            (proto::pen::BUTTON1, KeyCode::BTN_STYLUS),
            (proto::pen::BUTTON2, KeyCode::BTN_STYLUS2),
            (proto::pen::BUTTON3, BTN_STYLUS3),
        ]
    }

    pub fn touch(&mut self, t: &Touch) -> Result<()> {
        let mut evs = Vec::with_capacity(8 * t.contacts.len() + 4);
        let mut first: Option<(i32, i32)> = None;
        for c in &t.contacts {
            let slot = match self.slots.get(&c.id) {
                Some(s) => *s,
                None => {
                    if c.state != proto::TOUCH_DOWN {
                        continue;
                    }
                    let Some(free) = (0..MAX_SLOTS).find(|s| !self.slots.values().any(|v| v == s))
                    else {
                        continue;
                    };
                    self.slots.insert(c.id, free);
                    evs.push(ev_abs(Abs::ABS_MT_SLOT, free));
                    evs.push(ev_abs(Abs::ABS_MT_TRACKING_ID, self.next_tracking_id));
                    evs.push(ev_abs(Abs::ABS_MT_TOOL_TYPE, MT_TOOL_FINGER));
                    self.next_tracking_id = (self.next_tracking_id + 1) % 65535;
                    free
                }
            };
            evs.push(ev_abs(Abs::ABS_MT_SLOT, slot));
            match c.state {
                proto::TOUCH_DOWN => {
                    let (x, y) = self.xy(c.x, c.y);
                    evs.push(ev_abs(Abs::ABS_MT_POSITION_X, x));
                    evs.push(ev_abs(Abs::ABS_MT_POSITION_Y, y));
                    evs.push(ev_abs(
                        Abs::ABS_MT_PRESSURE,
                        (c.pressure.clamp(0.0, 1.0) * 1023.0) as i32,
                    ));
                    if c.major > 0.0 {
                        evs.push(ev_abs(Abs::ABS_MT_TOUCH_MAJOR, (c.major * SUB) as i32));
                    }
                    first.get_or_insert((x, y));
                }
                // Cancelled is lifted like any other touch. MT_TOOL_PALM would
                // make libinput send a touch cancel instead of an up, but
                // compositors don't all end the touch on that (Hyprland kept
                // it, so the next one-finger touch was a multi-finger one).
                _ => {
                    evs.push(ev_abs(Abs::ABS_MT_TRACKING_ID, -1));
                    self.slots.remove(&c.id);
                }
            }
        }
        if evs.is_empty() {
            return Ok(());
        }
        evs.push(ev_key(KeyCode::BTN_TOUCH, !self.slots.is_empty()));
        if let Some((x, y)) = first {
            evs.push(ev_abs(Abs::ABS_X, x));
            evs.push(ev_abs(Abs::ABS_Y, y));
        }
        self.touch.emit(&evs)?;
        Ok(())
    }

    /// A key on the tablet's external keyboard (`KEY`, §7.3).
    pub fn key(&mut self, code: u32, pressed: bool) -> Result<()> {
        if !keyboard_code(code) {
            return Ok(());
        }
        let k = code as u16;
        // A repeated press or a release of a key that isn't down changes nothing.
        if pressed == self.held_keys.contains(&k) {
            return Ok(());
        }
        self.keyboard.emit(&[ev_key(KeyCode(k), pressed)])?;
        if pressed {
            self.held_keys.insert(k);
        } else {
            self.held_keys.remove(&k);
        }
        Ok(())
    }

    /// The tablet's external mouse (`MOUSE`, §7.5): relative motion, buttons, wheels.
    pub fn mouse(&mut self, m: &Mouse) -> Result<()> {
        let mut evs = Vec::with_capacity(10);
        let dx = split(m.dx, &mut self.mouse_rem.0);
        let dy = split(m.dy, &mut self.mouse_rem.1);
        if dx != 0 {
            evs.push(ev(EventType::RELATIVE, Rel::REL_X.0, dx));
        }
        if dy != 0 {
            evs.push(ev(EventType::RELATIVE, Rel::REL_Y.0, dy));
        }
        for (v, rem, notch_rem, hi, lo) in [
            (
                m.wheel_v,
                &mut self.mouse_wheel_rem.0,
                &mut self.mouse_wheel_notch_rem.0,
                Rel::REL_WHEEL_HI_RES,
                Rel::REL_WHEEL,
            ),
            (
                m.wheel_h,
                &mut self.mouse_wheel_rem.1,
                &mut self.mouse_wheel_notch_rem.1,
                Rel::REL_HWHEEL_HI_RES,
                Rel::REL_HWHEEL,
            ),
        ] {
            if !v.is_finite() || v == 0.0 {
                continue;
            }
            let hi_res = split(v * 120.0, rem);
            if hi_res == 0 {
                continue;
            }
            evs.push(ev(EventType::RELATIVE, hi.0, hi_res));
            // Whole notches too, for apps that ignore hi-res scrolling.
            *notch_rem += hi_res;
            let notches = *notch_rem / 120; // toward zero: a reversal doesn't skip a notch
            *notch_rem -= notches * 120;
            if notches != 0 {
                evs.push(ev(EventType::RELATIVE, lo.0, notches));
            }
        }
        for (bit, k) in MOUSE_BUTTONS {
            if (m.buttons ^ self.mouse_buttons) & bit != 0 {
                evs.push(ev_key(k, m.buttons & bit != 0));
            }
        }
        self.mouse_buttons = m.buttons & MOUSE_BUTTONS.iter().fold(0, |a, (b, _)| a | b);
        if !evs.is_empty() {
            self.mouse.emit(&evs)?;
        }
        Ok(())
    }

    /// Release every key and mouse button the tablet's keyboard and mouse
    /// have down, so nothing (a modifier above all) stays stuck on the desktop.
    pub fn release_keyboard_mouse(&mut self) {
        let keys: Vec<u16> = std::mem::take(&mut self.held_keys).into_iter().collect();
        if !keys.is_empty() {
            let evs: Vec<_> = keys
                .iter()
                .rev()
                .map(|k| ev_key(KeyCode(*k), false))
                .collect();
            let _ = self.keyboard.emit(&evs);
        }
        let _ = self.mouse(&Mouse::default());
        self.mouse_rem = (0.0, 0.0);
        self.mouse_wheel_rem = (0.0, 0.0);
        self.mouse_wheel_notch_rem = (0, 0);
    }
}

impl Injector {
    /// Cancel every active touch as a palm (no click, no gesture): used when
    /// the pen touches the screen.
    pub fn cancel_touches(&mut self) -> Result<()> {
        let ids: Vec<u16> = self.slots.keys().copied().collect();
        if ids.is_empty() {
            return Ok(());
        }
        let t = Touch {
            time_us: 0,
            contacts: ids
                .into_iter()
                .map(|id| proto::TouchContact {
                    id,
                    state: proto::TOUCH_CANCELLED,
                    ..Default::default()
                })
                .collect(),
        };
        self.touch(&t)
    }

    /// Lift the pen, all touches and any held buttons (link lost mid-stroke).
    pub fn release_all(&mut self) {
        let _ = self.pen(&Pen::default());
        let ids: Vec<u16> = self.slots.keys().copied().collect();
        if !ids.is_empty() {
            let t = Touch {
                time_us: 0,
                contacts: ids
                    .into_iter()
                    .map(|id| proto::TouchContact {
                        id,
                        state: proto::TOUCH_LIFTED,
                        ..Default::default()
                    })
                    .collect(),
            };
            let _ = self.touch(&t);
        }
        let _ = self.gesture(&crate::gestures::Action::PanEnd);
        self.release_keyboard_mouse();
    }

    fn move_to(&mut self, x: f32, y: f32) -> Result<()> {
        let (x, y) = self.xy(x, y);
        self.pointer
            .emit(&[ev_abs(Abs::ABS_X, x), ev_abs(Abs::ABS_Y, y)])?;
        Ok(())
    }

    fn keys_down(&mut self, keys: &[u16], down: bool) -> Result<()> {
        let evs: Vec<_> = if down {
            keys.iter().map(|k| ev_key(KeyCode(*k), true)).collect()
        } else {
            keys.iter()
                .rev()
                .map(|k| ev_key(KeyCode(*k), false))
                .collect()
        };
        self.keys.emit(&evs)?;
        Ok(())
    }

    /// Perform a recognised touch gesture.
    pub fn gesture(&mut self, a: &crate::gestures::Action) -> Result<()> {
        use crate::gestures::Action;
        match *a {
            Action::Click { x, y } => {
                self.move_to(x, y)?;
                self.pointer.emit(&[ev_key(KeyCode::BTN_LEFT, true)])?;
                self.pointer.emit(&[ev_key(KeyCode::BTN_LEFT, false)])?;
            }
            Action::Combo(ref keys) => {
                let keys = keys.clone();
                self.keys_down(&keys, true)?;
                self.keys_down(&keys, false)?;
            }
            Action::PanStart { x, y } => {
                self.move_to(x, y)?;
                match self.pan_mode {
                    PanMode::Middle => self.pointer.emit(&[ev_key(KeyCode::BTN_MIDDLE, true)])?,
                    PanMode::Space => {
                        self.keys_down(&[KeyCode::KEY_SPACE.code()], true)?;
                        self.pointer.emit(&[ev_key(KeyCode::BTN_LEFT, true)])?;
                    }
                }
                self.panning = true;
            }
            Action::PanMove { x, y } => self.move_to(x, y)?,
            Action::PanEnd => {
                if self.panning {
                    match self.pan_mode {
                        PanMode::Middle => {
                            self.pointer.emit(&[ev_key(KeyCode::BTN_MIDDLE, false)])?
                        }
                        PanMode::Space => {
                            self.pointer.emit(&[ev_key(KeyCode::BTN_LEFT, false)])?;
                            self.keys_down(&[KeyCode::KEY_SPACE.code()], false)?;
                        }
                    }
                    self.panning = false;
                }
            }
            Action::Zoom { x, y, hi_res } => {
                self.move_to(x, y)?;
                self.keys_down(&[KeyCode::KEY_LEFTCTRL.code()], true)?;
                // Legacy REL_WHEEL clicks for apps that ignore hi-res scrolling.
                self.wheel_rem += hi_res;
                let notches = self.wheel_rem / 120;
                self.wheel_rem -= notches * 120;
                let mut evs = vec![ev(EventType::RELATIVE, Rel::REL_WHEEL_HI_RES.0, hi_res)];
                if notches != 0 {
                    evs.push(ev(EventType::RELATIVE, Rel::REL_WHEEL.0, notches));
                }
                self.pointer.emit(&evs)?;
                self.keys_down(&[KeyCode::KEY_LEFTCTRL.code()], false)?;
            }
        }
        Ok(())
    }
}

/// Sway input identifier ("vendor:product:name" with spaces as underscores).
pub fn sway_identifier(product: u16, name: &str) -> String {
    format!("{}:{}:{}", VENDOR, product, name.replace(' ', "_"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_motion_adds_up() {
        let mut rem = 0.0;
        let total: i32 = (0..10).map(|_| split(0.25, &mut rem)).sum();
        assert_eq!(total, 2);
        assert!((rem - 0.5).abs() < 1e-6);
        let mut rem = 0.0;
        assert_eq!(split(-1.5, &mut rem), -1);
        assert_eq!(split(-0.5, &mut rem), -1);
        assert_eq!(split(f32::NAN, &mut rem), 0);
    }

    #[test]
    fn keyboard_codes_skip_buttons() {
        assert!(keyboard_code(KeyCode::KEY_LEFTMETA.code() as u32));
        assert!(keyboard_code(KeyCode::KEY_F24.code() as u32));
        assert!(!keyboard_code(KeyCode::BTN_LEFT.code() as u32));
        assert!(!keyboard_code(0));
    }
}
