//! `gameinput.dll`: input devices from the host. Gamepads come from XInput
//! (host slots 0-3) and, in the slots XInput leaves empty, from HID
//! ([`playstation`]: DualShock 4, DualSense, DualSense Edge); while none is
//! connected, the keyboard drives one
//! stand-in gamepad (`FALLBACK_BUTTONS`). The keyboard is a device of its own
//! too. A poll thread turns host state into readings (a new one per change)
//! and runs device callbacks on connect and disconnect.
#![allow(non_snake_case)]
// Title code calls these through the objects, passing pointers the real API
// would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use victory_core::pad::{PadControl, PadInput, PadInputs, fallback_key};

use super::xasync::{E_INVALIDARG, E_NOTIMPL};
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleExport, HleModule};

// PS5 pads (DualSense, DualSense Edge) read straight from HID, USB or Bluetooth (from AnyXboxX's VIctory copy);
// PS4 pads (DualShock 4) and rumble from FrancescoGelosoEterea/VIscosity (d8db7a0).
#[cfg(any(windows, test))]
mod playstation;

/// Stops the motors of the PlayStation pads read over HID, before the
/// process ends (XInput pads stop by themselves when it does).
pub(crate) fn stop_rumble() {
    #[cfg(windows)]
    if playstation::stop_rumble() {
        // Their readers send it with their next report.
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The documented errors.
pub const DEVICE_DISCONNECTED: HRESULT = 0x838A_0001_u32 as i32;
pub const DEVICE_NOT_FOUND: HRESULT = 0x838A_0002_u32 as i32;
pub const READING_NOT_FOUND: HRESULT = 0x838A_0003_u32 as i32;
pub const REFERENCE_TOO_OLD: HRESULT = 0x838A_0004_u32 as i32;
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;

/// Input kinds (bits) our devices have.
const KEYBOARD_KIND: u32 = 0x10;
const MOUSE_KIND: u32 = 0x20;
const GAMEPAD_KIND: u32 = 0x4_0000;
/// Device status of a connected device: connected, input enabled.
const STATUS_CONNECTED: u32 = 0x3;
const ASYNC_ENUMERATION: u32 = 1;

/// Gamepad buttons; the title maps each bit to one of its pad buttons.
const MENU: u32 = 0x1;
const VIEW: u32 = 0x2;
const A: u32 = 0x4;
const B: u32 = 0x8;
const X: u32 = 0x10;
const Y: u32 = 0x20;
const UP: u32 = 0x40;
const DOWN: u32 = 0x80;
const LEFT: u32 = 0x100;
const RIGHT: u32 = 0x200;
const LEFT_SHOULDER: u32 = 0x400;
const RIGHT_SHOULDER: u32 = 0x800;
const LEFT_STICK: u32 = 0x1000;
const RIGHT_STICK: u32 = 0x2000;

#[cfg(windows)]
#[path = "mnk.rs"]
pub(super) mod mnk;

/// Devices: host pad slots, the keyboard's stand-in pad, the keyboard, and the mouse.
const PADS: usize = 4;
const FALLBACK: usize = PADS;
const KEYBOARD: usize = PADS + 1;
const MOUSE: usize = PADS + 2;
const DEVICES: usize = PADS + 3;

/// Readings kept per device for next/previous lookups.
const HISTORY: usize = 256;
const POLL: Duration = Duration::from_millis(8);

/// The keyboard's stand-in gamepad (key, button); README lists it.
/// Sticks: W/A/S/D left, I/J/K/L right; triggers Z and C. The letters are
/// where a US keyboard has them ([`pad_key`]): the same keys under the
/// fingers on every layout (Z/Q/S/D on AZERTY).
const FALLBACK_BUTTONS: [(u8, u32); 14] = [
    (fallback_key(PadControl::Menu), MENU),
    (fallback_key(PadControl::View), VIEW),
    (fallback_key(PadControl::A), A),
    (fallback_key(PadControl::B), B),
    (fallback_key(PadControl::X), X),
    (fallback_key(PadControl::Y), Y),
    (fallback_key(PadControl::Up), UP),
    (fallback_key(PadControl::Down), DOWN),
    (fallback_key(PadControl::Left), LEFT),
    (fallback_key(PadControl::Right), RIGHT),
    (fallback_key(PadControl::LeftShoulder), LEFT_SHOULDER),
    (fallback_key(PadControl::RightShoulder), RIGHT_SHOULDER),
    (fallback_key(PadControl::LeftStick), LEFT_STICK),
    (fallback_key(PadControl::RightStick), RIGHT_STICK),
];

/// Upstream's shooter keys, beside [`FALLBACK_BUTTONS`] while native mouse
/// aiming is on (`VICTORY_NATIVE_MOUSE=1`) and only then; each counts by
/// the key it is, and a key `VICTORY_PAD_KEYS` names is what it says there.
const NATIVE_BUTTONS: [(u8, u32); 6] = [
    (0x20, A),           // Space
    (b'R', B),           // Reload / Back
    (0xA0, LEFT_STICK),  // LShift
    (0xA1, LEFT_STICK),  // RShift
    (0xA2, RIGHT_STICK), // LCtrl
    (0xA3, RIGHT_STICK), // RCtrl
];

/// Where the stand-in pad's letters are on the keyboard: scan code (set 1)
/// and the letter a US layout prints there.
const LETTER_POSITIONS: [(u32, u8); 16] = [
    (0x10, b'Q'),
    (0x11, b'W'),
    (0x12, b'E'),
    (0x15, b'Y'),
    (0x17, b'I'),
    (0x1E, b'A'),
    (0x1F, b'S'),
    (0x20, b'D'),
    (0x21, b'F'),
    (0x23, b'H'),
    (0x24, b'J'),
    (0x25, b'K'),
    (0x26, b'L'),
    (0x2C, b'Z'),
    (0x2D, b'X'),
    (0x2E, b'C'),
];

/// The scan code of the stand-in pad's letter `vk` on a US layout.
fn letter_position(vk: u8) -> Option<u32> {
    LETTER_POSITIONS.iter().find(|(_, letter)| *letter == vk).map(|&(scan, _)| scan)
}

/// Which of the stand-in pad's keys `key` is. A letter key counts by where
/// it is, not by what the layout prints on it: with the virtual key, an
/// AZERTY keyboard had forward on the key marked W, in the bottom row. Other
/// keys (Esc, Enter, the arrows) are the same key on every layout. 0: a
/// letter key in none of the pad's places.
fn pad_key(key: &KeyState) -> u8 {
    match LETTER_POSITIONS.iter().find(|(scan, _)| *scan == key.scan_code) {
        Some(&(_, letter)) => letter,
        None if key.virtual_key.is_ascii_uppercase() => 0,
        None => key.virtual_key,
    }
}

/// A gamepad reading: triggers 0 to 1, sticks -1 to 1 (up positive).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadState {
    buttons: u32,
    left_trigger: f32,
    right_trigger: f32,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
}

/// One key held down: scan code (0xE0xx when extended), character, key.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct KeyState {
    scan_code: u32,
    code_point: u32,
    virtual_key: u8,
    dead_key: bool,
}

const _: () = assert!(size_of::<KeyState>() == 12 && size_of::<PadState>() == 28);

/// GameInput v0: cumulative motion; scroll axes are not sampled.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct MouseState {
    buttons: u32,
    position_x: i64,
    position_y: i64,
    wheel_x: i64,
    wheel_y: i64,
}
const _: () = assert!(size_of::<MouseState>() == 40);

/// Applies one captured mouse sample. While the F1 settings menu is open,
/// motion deltas are discarded and button bits are cleared while keeping the
/// virtual mouse connected at its last position (so closing the menu causes
/// no camera jump and no disconnect/reconnect churn).
fn apply_mouse_sample(
    mouse: &mut MouseState,
    (dx, dy): (i64, i64),
    buttons: u32,
    menu_open: bool,
) -> MouseState {
    if menu_open {
        mouse.buttons = 0;
    } else {
        mouse.position_x += dx;
        mouse.position_y += dy;
        mouse.buttons = buttons;
    }
    *mouse
}

#[cfg(windows)]
use crate::mousehook::VehicleSeat;
#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum VehicleSeat {
    #[default]
    None,
    Driver,
    AircraftPilot,
    Passenger,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadOverlay {
    pad: PadState,
    lt_override: Option<f32>,
    rt_override: Option<f32>,
    seat: VehicleSeat,
}

/// Host input, or a fake in tests.
trait Source: Send {
    fn mouse(&mut self) -> Option<MouseState> { None }
    /// The pad in host slot `slot`, `None` when the slot is empty.
    fn pad(&mut self, slot: usize) -> Option<PadState>;
    /// Extra pad overlay (mouse triggers & radial wheel while captured).
    fn pad_overlay(&mut self) -> PadState {
        PadState::default()
    }
    /// Extended overlay carrying radial-wheel trigger overrides and current vehicle seat.
    fn overlay(&mut self, _pads: &[Option<PadState>; PADS], _keys: &[KeyState]) -> PadOverlay {
        PadOverlay {
            pad: self.pad_overlay(),
            ..Default::default()
        }
    }
    /// Keys held down; none while the title's window lacks focus.
    fn keys(&mut self) -> Vec<KeyState>;
    /// Motor speeds: low frequency (left), high frequency (right).
    fn rumble(&mut self, slot: usize, low: u16, high: u16);
}

/// What a key of the stand-in pad is, where a start says so.
#[derive(Clone, Copy, Debug, PartialEq)]
enum PadKey {
    Button(u32),
    LeftTrigger,
    RightTrigger,
}

/// `VICTORY_PAD_KEYS=pc`: the keyboard as third-person games on a PC have
/// it, on the pad layout that is usual for them (A run, X jump, Y into a
/// vehicle, B reload, the left bumper the weapons, the right one cover, a
/// press of the left stick crouch, of the right one a look back). With the
/// mouse ([`Look`]): W/A/S/D walk, the mouse looks, its buttons shoot and
/// aim.
const PC_KEYS: &str = "LShift=A,Space=X,F=Y,R=B,Tab=LB,Q=RB,LCtrl=L3,C=R3,V=View";

/// The keys a start gives the stand-in pad (`VICTORY_PAD_KEYS=<key>=<button>,...`,
/// or `pc` for [`PC_KEYS`], or `pc` and more after it). A key named here is
/// that button alone: what [`FALLBACK_BUTTONS`], the sticks' letters and the
/// triggers' say of it no longer holds. Keys: a letter, a digit, `Space`,
/// `Enter`, `Tab`, `Esc`, `Back`, `Up`, `Down`, `Left`, `Right`, `CapsLock`,
/// `LShift`, `RShift`, `LCtrl`, `RCtrl`, `LAlt`, `RAlt`. Buttons: `A`, `B`,
/// `X`, `Y`, `LB`, `RB`, `LT`, `RT`, `L3`, `R3`, `Menu`, `View`, `Up`,
/// `Down`, `Left`, `Right`. What is not understood is said and left out.
fn parse_pad_keys(text: &str) -> Vec<(u8, PadKey)> {
    let key = |name: &str| -> Option<u8> {
        Some(match name.to_ascii_lowercase().as_str() {
            "space" => 0x20,
            "enter" => 0x0D,
            "tab" => 0x09,
            "esc" => 0x1B,
            "back" => 0x08,
            "up" => 0x26,
            "down" => 0x28,
            "left" => 0x25,
            "right" => 0x27,
            "capslock" => 0x14,
            "lshift" | "shift" => 0xA0,
            "rshift" => 0xA1,
            "lctrl" | "ctrl" => 0xA2,
            "rctrl" => 0xA3,
            "lalt" | "alt" => 0xA4,
            "ralt" => 0xA5,
            k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => k.as_bytes()[0].to_ascii_uppercase(),
            _ => return None,
        })
    };
    let button = |name: &str| -> Option<PadKey> {
        Some(match name.to_ascii_lowercase().as_str() {
            "a" => PadKey::Button(A),
            "b" => PadKey::Button(B),
            "x" => PadKey::Button(X),
            "y" => PadKey::Button(Y),
            "lb" => PadKey::Button(LEFT_SHOULDER),
            "rb" => PadKey::Button(RIGHT_SHOULDER),
            "l3" => PadKey::Button(LEFT_STICK),
            "r3" => PadKey::Button(RIGHT_STICK),
            "menu" => PadKey::Button(MENU),
            "view" => PadKey::Button(VIEW),
            "up" => PadKey::Button(UP),
            "down" => PadKey::Button(DOWN),
            "left" => PadKey::Button(LEFT),
            "right" => PadKey::Button(RIGHT),
            "lt" => PadKey::LeftTrigger,
            "rt" => PadKey::RightTrigger,
            _ => return None,
        })
    };
    let mut keys: Vec<(u8, PadKey)> = Vec::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        if part.eq_ignore_ascii_case("pc") {
            for (k, b) in parse_pad_keys(PC_KEYS) {
                keys.retain(|(known, _)| *known != k);
                keys.push((k, b));
            }
            continue;
        }
        match part.split_once('=').and_then(|(k, b)| Some((key(k.trim())?, button(b.trim())?))) {
            Some((k, b)) => {
                // The last word on a key holds.
                keys.retain(|(known, _)| *known != k);
                keys.push((k, b));
            }
            None => tracing::warn!(part, "VICTORY_PAD_KEYS: not a key and a button, left out"),
        }
    }
    keys
}

fn pad_keys() -> &'static [(u8, PadKey)] {
    static KEYS: LazyLock<Vec<(u8, PadKey)>> = LazyLock::new(|| {
        let keys = parse_pad_keys(&std::env::var("VICTORY_PAD_KEYS").unwrap_or_default());
        if !keys.is_empty() {
            tracing::info!(keys = keys.len(), "the keyboard's stand-in pad has keys of the start's (VICTORY_PAD_KEYS)");
        }
        keys
    });
    &KEYS
}

/// The stand-in pad; `native`: native mouse aiming is on
/// ([`native_mouse_enabled`]), which adds [`NATIVE_BUTTONS`].
fn fallback_for_seat(keys: &[KeyState], seat: VehicleSeat, native: bool) -> PadState {
    // The legacy sampler recenters the cursor; raw-input aiming owns it in native mode.
    #[cfg(windows)]
    if !native && let Some(state) = mnk::sample() {
        return state;
    }
    fallback_seated(keys, pad_keys(), seat, native)
}

/// [`fallback_seated`] on foot, native mouse aiming off.
#[cfg(test)]
fn fallback_with(keys: &[KeyState], given: &[(u8, PadKey)]) -> PadState {
    fallback_seated(keys, given, VehicleSeat::None, false)
}

/// The stand-in pad for the keys held, `given` being the start's own keys
/// ([`parse_pad_keys`]), in the vehicle seat `seat`, with upstream's
/// [`NATIVE_BUTTONS`] where `native`. On foot, as a passenger and as a
/// pilot the keys are as given; in the driver's seat W and S are the
/// throttle and the brake (right and left trigger) and the left Shift and
/// Ctrl keys the left stick up and down, with no button of their own (the
/// tables' or given).
fn fallback_seated(keys: &[KeyState], given: &[(u8, PadKey)], seat: VehicleSeat, native: bool) -> PadState {
    // What the tables name: a letter counts by where it is ([`pad_key`]), and
    // a letter in none of the pad's places presses nothing.
    let placed = |vk: u8| keys.iter().any(|k| pad_key(k) == vk);
    // What the start gave a button: a letter of the pad's places by where it
    // is too, and any other key by what it is (the letters the tables do not
    // know, R or V, have no place to go by).
    let held = |vk: u8| {
        keys.iter().any(|k| match pad_key(k) {
            0 => k.virtual_key == vk,
            place => place == vk,
        })
    };
    let given_key = |vk: u8| given.iter().any(|(k, _)| *k == vk);
    // A key the start gave a button is no longer what the tables say.
    let on = |vk: u8| -> f32 {
        if placed(vk) && !given_key(vk) {
            1.0
        } else {
            0.0
        }
    };
    let driving = seat == VehicleSeat::Driver;
    // The Shift and Ctrl keys, which tip the vehicle in the driver's seat.
    let seat_key = |vk: u8| driving && matches!(vk, 0xA0..=0xA3);
    let down = |vk: u8| -> f32 { if held(vk) { 1.0 } else { 0.0 } };
    let buttons = FALLBACK_BUTTONS
        .iter()
        .filter(|&&(vk, _)| !seat_key(vk) && on(vk) != 0.0)
        .chain(NATIVE_BUTTONS.iter().filter(|&&(vk, _)| native && !seat_key(vk) && !given_key(vk) && held(vk)))
        .fold(0, |all, (_, bit)| all | bit);
    // The stand-in pad's own key of a control ([`fallback_key`]).
    let control = |control| on(fallback_key(control));
    let (left_trigger, right_trigger, left_y) = if driving {
        (
            control(PadControl::LeftTrigger).max(control(PadControl::LeftStickDown)),
            control(PadControl::RightTrigger).max(control(PadControl::LeftStickUp)),
            down(0xA0) - down(0xA2),
        )
    } else {
        (
            control(PadControl::LeftTrigger),
            control(PadControl::RightTrigger),
            control(PadControl::LeftStickUp) - control(PadControl::LeftStickDown),
        )
    };
    let mut pad = PadState {
        buttons,
        left_trigger,
        right_trigger,
        left_x: control(PadControl::LeftStickRight) - control(PadControl::LeftStickLeft),
        left_y,
        right_x: control(PadControl::RightStickRight) - control(PadControl::RightStickLeft),
        right_y: control(PadControl::RightStickUp) - control(PadControl::RightStickDown),
    };
    for (_, key) in given.iter().filter(|(vk, _)| !seat_key(*vk) && held(*vk)) {
        match key {
            PadKey::Button(bit) => pad.buttons |= bit,
            PadKey::LeftTrigger => pad.left_trigger = 1.0,
            PadKey::RightTrigger => pad.right_trigger = 1.0,
        }
    }
    pad
}

#[cfg(test)]
fn fallback(keys: &[KeyState]) -> PadState {
    fallback_for_seat(keys, VehicleSeat::None, false)
}

fn apply_trigger_overrides(mut pad: PadState, lt: Option<f32>, rt: Option<f32>) -> PadState {
    if let Some(v) = lt {
        pad.left_trigger = v;
    }
    if let Some(v) = rt {
        pad.right_trigger = v;
    }
    pad
}

/// The triggers the poll will give, before the radial wheel's overrides;
/// asked only while native mouse aiming is on (the host's overlay).
fn effective_base_triggers(
    one_pad: bool,
    pads: &[Option<PadState>; PADS],
    keys: &[KeyState],
    seat: VehicleSeat,
    overlay_lt: f32,
    overlay_rt: f32,
) -> (f32, f32) {
    let base = if one_pad {
        pads.iter()
            .flatten()
            .fold(fallback_for_seat(keys, seat, true), |a, b| merged(a, *b))
    } else if let Some(first_pad) = pads.iter().flatten().next().copied() {
        first_pad
    } else {
        fallback_for_seat(keys, seat, true)
    };
    (
        base.left_trigger.max(overlay_lt),
        base.right_trigger.max(overlay_rt),
    )
}

/// Two pads as one: buttons of both, and of each axis and trigger the one
/// pushed further.
fn merged(a: PadState, b: PadState) -> PadState {
    let further = |x: f32, y: f32| if y.abs() > x.abs() { y } else { x };
    PadState {
        buttons: a.buttons | b.buttons,
        left_trigger: further(a.left_trigger, b.left_trigger),
        right_trigger: further(a.right_trigger, b.right_trigger),
        left_x: further(a.left_x, b.left_x),
        left_y: further(a.left_y, b.left_y),
        right_x: further(a.right_x, b.right_x),
        right_y: further(a.right_y, b.right_y),
    }
}

/// The captured mouse as the stand-in pad's right stick and triggers
/// (`VICTORY_MOUSE_LOOK`, on wherever the mouse is captured; `0`: the mouse
/// is the GameInput mouse device alone, as before). The title turns its
/// camera with a pad's right stick and with nothing else: with the pointer
/// captured and 2,700 pixels of motion delivered as the mouse device the
/// camera stood still, and it turned at once with the stand-in pad's stick
/// (the prologue's cell, Series S profile, 2026-11-27).
///
/// A stick is a speed and a mouse a distance. What the pointer has moved is
/// owed to the camera, and the stick is pushed to pay it within
/// [`LOOK_PAY`]: a slow hand holds the stick as far as its speed is of
/// `speed` pixels a second, and what a fast hand asks beyond the whole stick
/// is kept (up to `bank` seconds of the whole stick) and turned after it,
/// not lost. Any motion starts past the title's dead zone. The left button
/// is the right trigger, the right button the left one, the middle button a
/// press of the right stick.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Look {
    /// Pixels a second that push the stick all the way
    /// (`VICTORY_MOUSE_LOOK_SPEED`).
    speed: f32,
    /// Where the stick stands as soon as the pointer moves, 0 to 1
    /// (`VICTORY_MOUSE_LOOK_DEADZONE`, in percent).
    dead_zone: f32,
    /// The stick's way past the dead zone is the speed's share to this
    /// power (`VICTORY_MOUSE_LOOK_CURVE`, in percent; 100: in proportion).
    curve: f32,
    /// Up and down against left and right (`VICTORY_MOUSE_LOOK_VERTICAL`,
    /// in percent; negative: the other way up).
    vertical: f32,
    /// How much of a fast hand's motion is kept to be turned after it, in
    /// seconds of the whole stick (`VICTORY_MOUSE_LOOK_BANK`, in
    /// milliseconds; 0: none, the stick follows the pointer's speed alone).
    bank: f32,
}

/// The seconds within which the stick pays what the pointer has moved: a
/// frame and a half of the title at 30 a second, so each of its frames reads
/// what the pointer did during the one before, and the stick does not flicker
/// between the pointer's steps.
const LOOK_PAY: f32 = 0.05;

impl Look {
    const DEFAULT: Look = Look { speed: 2400.0, dead_zone: 0.2, curve: 1.0, vertical: 1.0, bank: 0.35 };

    /// What `get` (the environment) asks for; `None`: no mapping.
    fn from(get: impl Fn(&str) -> Option<String>) -> Option<Look> {
        if get("VICTORY_MOUSE_LOOK").is_some_and(|v| v.trim() == "0") {
            return None;
        }
        let number = |name: &str| get(name).and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite());
        let d = Look::DEFAULT;
        Some(Look {
            speed: number("VICTORY_MOUSE_LOOK_SPEED").map_or(d.speed, |v| v.clamp(100.0, 100_000.0)),
            dead_zone: number("VICTORY_MOUSE_LOOK_DEADZONE").map_or(d.dead_zone, |v| (v / 100.0).clamp(0.0, 0.9)),
            curve: number("VICTORY_MOUSE_LOOK_CURVE").map_or(d.curve, |v| (v / 100.0).clamp(0.2, 4.0)),
            vertical: number("VICTORY_MOUSE_LOOK_VERTICAL").map_or(d.vertical, |v| (v / 100.0).clamp(-4.0, 4.0)),
            bank: number("VICTORY_MOUSE_LOOK_BANK").map_or(d.bank, |v| (v / 1000.0).clamp(0.0, 3.0)),
        })
    }

    /// The stick for `share` (0 to 1) of the whole speed towards the unit
    /// vector (`x`, `y`), up positive.
    fn stick(&self, share: f32, x: f32, y: f32) -> (f32, f32) {
        let reach = self.dead_zone + (1.0 - self.dead_zone) * share.clamp(0.0, 1.0).powf(self.curve);
        (x * reach, y * reach)
    }
}

/// See [`Look`]; whether the pointer is put back to the middle after each
/// sample follows it (`lifecycle::captured_mouse_delta`).
pub(crate) fn mouse_look() -> bool {
    look().is_some()
}

fn look() -> Option<Look> {
    static LOOK: LazyLock<Option<Look>> = LazyLock::new(|| {
        let look = Look::from(|name| std::env::var(name).ok());
        if let Some(l) = look
            && super::lifecycle::enabled("VICTORY_MOUSE_CAPTURE")
        {
            tracing::info!(
                speed = l.speed,
                dead_zone = l.dead_zone,
                curve = l.curve,
                vertical = l.vertical,
                bank = l.bank,
                "the captured mouse is the stand-in pad's right stick and triggers (VICTORY_MOUSE_LOOK=0: the mouse device alone)"
            );
        }
        look
    });
    *LOOK
}

/// What the camera still owes the pointer.
#[derive(Default)]
struct MouseLook {
    /// Time and cumulative position of the sample before.
    last: Option<(u64, i64, i64)>,
    /// Pixels the pointer has moved that the stick has not turned yet, up
    /// positive.
    owed: (f32, f32),
}

impl MouseLook {
    /// What the mouse adds to the stand-in pad at `now` (microseconds).
    fn pad(&mut self, look: &Look, mouse: Option<&MouseState>, now: u64) -> PadState {
        let Some(mouse) = mouse else {
            *self = MouseLook::default();
            return PadState::default();
        };
        // Since the sample before: the stick is taken to stand as long again
        // (a long gap is not one long push).
        let (seconds, dx, dy) = match self.last {
            Some((t, x, y)) => (
                (now.saturating_sub(t) as f32 / 1e6).clamp(0.002, 0.032),
                (mouse.position_x - x) as f32,
                (mouse.position_y - y) as f32,
            ),
            None => (POLL.as_secs_f32(), 0.0, 0.0),
        };
        self.last = Some((now, mouse.position_x, mouse.position_y));
        let (mut x, mut y) = (self.owed.0 + dx, self.owed.1 - dy * look.vertical);
        let mut owed = x.hypot(y);
        // No more is kept than the whole stick turns in `bank` seconds.
        let most = look.speed * look.bank.max(LOOK_PAY);
        if owed > most {
            (x, y) = (x * most / owed, y * most / owed);
            owed = most;
        }
        let (right_x, right_y) = if owed < 0.05 {
            self.owed = (0.0, 0.0);
            (0.0, 0.0)
        } else {
            let share = (owed / (LOOK_PAY * look.speed)).min(1.0);
            let left = 1.0 - (share * look.speed * seconds).min(owed) / owed;
            self.owed = (x * left, y * left);
            look.stick(share, x / owed, y / owed)
        };
        let held = |bit: u32| if mouse.buttons & bit != 0 { 1.0 } else { 0.0 };
        PadState {
            buttons: if mouse.buttons & 0x4 != 0 { RIGHT_STICK } else { 0 },
            left_trigger: held(0x2),
            right_trigger: held(0x1),
            right_x,
            right_y,
            ..PadState::default()
        }
    }
}

/// Whether the title sees one pad that is always there, fed by the keyboard
/// and by every host pad (on by default; `VICTORY_ONE_PAD=0` shows each host
/// pad as a device of its own, and the stand-in only while there is none).
/// The title keeps to the pad it started with: with the stand-in taken away
/// when a pad was switched on, it showed its controller-disconnected screen
/// until the pad was off again. It also keeps a pad the host lists twice (its
/// own slot and a remapper's) from being two players.
fn one_pad() -> bool {
    std::env::var_os("VICTORY_ONE_PAD").is_none_or(|v| v != "0")
}

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

/// The input object; one per hub.
#[repr(C)]
pub struct Object {
    vtable: &'static Table<22>,
    hub: *const Hub,
}

#[repr(C)]
pub struct Device {
    vtable: &'static Table<21>,
    hub: *const Hub,
    index: usize,
    info: DeviceInfo,
}

/// What a device says about itself. The title reads `id` (+0x20); the rest
/// follows the public layout and is zero where we have nothing to say.
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)] // read by title code
struct DeviceInfo {
    size: u32,
    vendor: u16,
    product: u16,
    revision: u16,
    interface: u8,
    collection: u8,
    usage: [u16; 2],
    versions: [u16; 8],
    id: [u8; 32],
    root_id: [u8; 32],
    family: i32,
    capabilities: u32,
    supported_input: u32,
    rumble_motors: u32,
    /// Counts and optional detail pointers.
    rest: [u64; 26],
}

const _: () = assert!(std::mem::offset_of!(DeviceInfo, id) == 0x20);

fn kind(index: usize) -> u32 {
    if index == MOUSE { return MOUSE_KIND; }
    if index == KEYBOARD {
        KEYBOARD_KIND
    } else {
        GAMEPAD_KIND
    }
}

/// Whether `id` is one of our devices' (`APP_LOCAL_DEVICE_ID`), for
/// `XUserFindForDevice`.
pub(crate) fn is_device_id(id: &[u8; 32]) -> bool {
    (0..DEVICES).any(|i| Device::new(i).info.id == *id)
}

/// A device id of ours, for other modules' tests.
#[cfg(test)]
pub(crate) fn a_device_id() -> [u8; 32] {
    Device::new(0).info.id
}

impl Device {
    fn new(index: usize) -> Device {
        let mut id = [0; 32];
        id[..7].copy_from_slice(b"victory");
        id[31] = index as u8 + 1;
        let info = DeviceInfo {
            size: size_of::<DeviceInfo>() as u32,
            id,
            root_id: id,
            supported_input: kind(index),
            // Low and high frequency.
            rumble_motors: if index <= FALLBACK { 0x3 } else { 0 },
            ..Default::default()
        };
        Device {
            vtable: &DEVICE,
            hub: std::ptr::null(),
            index,
            info,
        }
    }

    fn hub(&self) -> &'static Hub {
        // SAFETY: set by `Hub::new`; hubs are never freed.
        unsafe { &*self.hub }
    }
}

#[derive(PartialEq)]
enum Value {
    Mouse(MouseState),
    Pad(PadState),
    Keys(Vec<KeyState>),
}

#[repr(C)]
pub struct Reading {
    vtable: &'static Table<25>,
    refs: AtomicU32,
    device: *const Device,
    sequence: u64,
    timestamp: u64,
    value: Value,
}

impl Reading {
    fn kind(&self) -> u32 {
        match self.value {
            Value::Mouse(_) => MOUSE_KIND,
            Value::Pad(_) => GAMEPAD_KIND,
            Value::Keys(_) => KEYBOARD_KIND,
        }
    }
}

/// A counted reference to a reading.
struct Ref(NonNull<Reading>);

impl Ref {
    fn new(reading: Reading) -> Ref {
        Ref(NonNull::from(Box::leak(Box::new(reading))))
    }

    /// Another reference, for the title.
    fn share(&self) -> *const Reading {
        reading_add_ref(self.0.as_ptr());
        self.0.as_ptr()
    }
}

impl Deref for Ref {
    type Target = Reading;
    fn deref(&self) -> &Reading {
        // SAFETY: we hold a reference, so it is alive.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Ref {
    fn drop(&mut self) {
        reading_release(self.0.as_ptr());
    }
}

type DeviceCallback = extern "system" fn(u64, *mut c_void, *const Device, u64, u32, u32);

#[derive(Clone, Copy)]
struct Registration {
    token: u64,
    /// One device's address, or 0 for any.
    device: usize,
    kind: u32,
    status: u32,
    context: usize,
    callback: DeviceCallback,
}

impl Registration {
    fn matches(&self, devices: &[Device; DEVICES], index: usize) -> bool {
        kind(index) & self.kind != 0
            && (self.device == 0 || self.device == &devices[index] as *const Device as usize)
    }

    fn event(&self, device: usize, timestamp: u64, current: u32, previous: u32) -> Event {
        Event {
            registration: *self,
            device,
            timestamp,
            current,
            previous,
        }
    }
}

struct Event {
    registration: Registration,
    device: usize,
    timestamp: u64,
    current: u32,
    previous: u32,
}

#[derive(Default)]
struct Slot {
    connected: bool,
    sequence: u64,
    history: VecDeque<Ref>,
}

struct State {
    slots: [Slot; DEVICES],
    callbacks: Vec<Registration>,
    /// Asynchronous enumerations, delivered by the next poll.
    pending: Vec<Event>,
    /// Device callbacks running now: token and thread.
    running: Vec<(u64, ThreadId)>,
    /// The mouse as the stand-in pad's stick ([`Look`]).
    look: MouseLook,
}

pub struct Hub {
    object: Object,
    devices: [Device; DEVICES],
    /// Apart from the state: XInput can be slow, and the title reads
    /// readings every frame.
    source: Mutex<Box<dyn Source>>,
    /// The title sees one pad ([`one_pad`]).
    one_pad: bool,
    /// Native mouse aiming is on ([`native_mouse_enabled`]): upstream's
    /// shooter keys on the stand-in pad, and no mouse look ([`Look`]) on its
    /// stick, which the camera hook turns instead.
    native: bool,
    state: Mutex<State>,
    /// A device callback returned.
    returned: Condvar,
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// SAFETY: the back pointers are set before the hub is shared and never
// change; what changes sits behind the mutex or is atomic.
unsafe impl Send for Hub {}
// SAFETY: as above.
unsafe impl Sync for Hub {}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Microseconds, the clock of every timestamp we hand out.
fn now() -> u64 {
    START.elapsed().as_micros() as u64
}

impl Hub {
    fn new(source: Box<dyn Source>, one_pad: bool, native: bool) -> &'static Hub {
        let hub = Box::into_raw(Box::new(Hub {
            object: Object {
                vtable: &INPUT,
                hub: std::ptr::null(),
            },
            devices: std::array::from_fn(Device::new),
            source: Mutex::new(source),
            one_pad,
            native,
            state: Mutex::new(State {
                slots: Default::default(),
                callbacks: Vec::new(),
                pending: Vec::new(),
                running: Vec::new(),
                look: MouseLook::default(),
            }),
            returned: Condvar::new(),
        }));
        // SAFETY: just allocated and never freed; nothing else sees it yet.
        unsafe {
            (*hub).object.hub = hub;
            for device in &mut (*hub).devices {
                device.hub = hub;
            }
            &*hub
        }
    }

    /// A hub over the host's input, polled from now on.
    fn start(source: Box<dyn Source>) -> &'static Hub {
        let hub = Hub::new(source, one_pad(), native_mouse_enabled());
        hub.poll();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(POLL);
                hub.poll();
            }
        });
        hub
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Reads the host once; device callbacks run on the calling thread.
    fn poll(&self) {
        let (pads, keys, mouse, overlay) = {
            let mut source = lock(&self.source);
            let pads: [_; PADS] = std::array::from_fn(|slot| source.pad(slot));
            let keys = source.keys();
            let mouse = source.mouse();
            let overlay = source.overlay(&pads, &keys);
            (pads, keys, mouse, overlay)
        };
        let events = self
            .state()
            .poll(&self.devices, self.one_pad, self.native, pads, keys, mouse, overlay);
        self.deliver(events);
    }

    /// Runs callbacks, never under our lock: they call back into us. One
    /// unregistered since the event was taken does not run, and
    /// `UnregisterCallback` waits for one that runs.
    fn deliver(&self, events: Vec<Event>) {
        let me = std::thread::current().id();
        for e in events {
            let r = e.registration;
            {
                let mut state = self.state();
                if !state.callbacks.iter().any(|c| c.token == r.token) {
                    continue;
                }
                state.running.push((r.token, me));
            }
            (r.callback)(
                r.token,
                r.context as *mut c_void,
                &self.devices[e.device],
                e.timestamp,
                e.current,
                e.previous,
            );
            let mut state = self.state();
            if let Some(i) = state.running.iter().position(|&x| x == (r.token, me)) {
                state.running.swap_remove(i);
            }
            self.returned.notify_all();
        }
    }

    fn index(&self, device: *const Device) -> Option<usize> {
        self.devices.iter().position(|d| std::ptr::eq(d, device))
    }
}

impl State {
    #[allow(clippy::too_many_arguments)]
    fn poll(
        &mut self,
        devices: &[Device; DEVICES],
        one_pad: bool,
        native: bool,
        pads: [Option<PadState>; PADS],
        keys: Vec<KeyState>,
        mouse: Option<MouseState>,
        overlay: PadOverlay,
    ) -> Vec<Event> {
        let now = now();
        let mut events = std::mem::take(&mut self.pending);
        // With native mouse aiming the camera hook turns the camera: the
        // mouse on the stick as well would turn it twice.
        let looked = match look() {
            Some(l) if !native => self.look.pad(&l, mouse.as_ref(), now),
            _ => PadState::default(),
        };
        self.update(devices, MOUSE, mouse.map(Value::Mouse), now, &mut events);
        let base_fallback = fallback_for_seat(&keys, overlay.seat, native);
        if one_pad {
            let pad = pads
                .into_iter()
                .flatten()
                .fold(merged(merged(base_fallback, looked), overlay.pad), merged);
            let pad = apply_trigger_overrides(pad, overlay.lt_override, overlay.rt_override);
            self.update(devices, FALLBACK, Some(Value::Pad(pad)), now, &mut events);
            self.update(devices, KEYBOARD, Some(Value::Keys(keys)), now, &mut events);
            return events;
        }
        let any_pad = pads.iter().any(Option::is_some);
        let mut first_merged = false;
        for (slot, pad) in pads.into_iter().enumerate() {
            let pad = pad.map(|p| {
                if !first_merged {
                    first_merged = true;
                    apply_trigger_overrides(
                        merged(p, overlay.pad),
                        overlay.lt_override,
                        overlay.rt_override,
                    )
                } else {
                    p
                }
            });
            self.update(devices, slot, pad.map(Value::Pad), now, &mut events);
        }
        let fallback = (!any_pad).then(|| {
            Value::Pad(apply_trigger_overrides(
                merged(merged(base_fallback, looked), overlay.pad),
                overlay.lt_override,
                overlay.rt_override,
            ))
        });
        self.update(devices, FALLBACK, fallback, now, &mut events);
        self.update(devices, KEYBOARD, Some(Value::Keys(keys)), now, &mut events);
        events
    }

    /// Records a device's state: a reading when it changed, callbacks when
    /// the device came or went.
    fn update(
        &mut self,
        devices: &[Device; DEVICES],
        index: usize,
        value: Option<Value>,
        now: u64,
        events: &mut Vec<Event>,
    ) {
        let slot = &mut self.slots[index];
        let was = slot.connected;
        slot.connected = value.is_some();
        if let Some(value) = value
            && (!was || slot.history.back().is_none_or(|r| r.value != value))
        {
            slot.sequence += 1;
            if slot.history.len() == HISTORY {
                slot.history.pop_front();
            }
            slot.history.push_back(Ref::new(Reading {
                vtable: &READING,
                refs: AtomicU32::new(1),
                device: &devices[index],
                sequence: slot.sequence,
                timestamp: now,
                value,
            }));
        }
        if was != slot.connected {
            tracing::info!(device = index, connected = !was, "input device");
            let (current, previous) = if was {
                (0, STATUS_CONNECTED)
            } else {
                (STATUS_CONNECTED, 0)
            };
            events.extend(
                self.callbacks
                    .iter()
                    .filter(|r| r.matches(devices, index) && r.status & STATUS_CONNECTED != 0)
                    .map(|r| r.event(index, now, current, previous)),
            );
        }
    }
}

/// The title's prompts as key caps (`Ok`: the inputs to show on foot and, with
/// native mouse aiming, in the driver's seat) or as its own gamepad pictures
/// (`Err`: why). `VICTORY_PROMPTS=keys` asks for key caps, `=gamepad` for the
/// pictures; unset, key caps are shown where the keyboard and mouse are what
/// the start set up to play with: a layout (`VICTORY_PAD_KEYS`) or native
/// mouse aiming (`VICTORY_NATIVE_MOUSE=1`). With neither, nothing of the
/// title is changed. Asked once, before the title runs.
#[cfg(windows)]
pub fn key_prompts() -> Result<Vec<PadInputs>, &'static str> {
    let mode = std::env::var("VICTORY_PROMPTS").unwrap_or_default();
    let native = native_mouse_enabled();
    let bindings_set = std::env::var_os("VICTORY_MNK_BINDINGS").is_some();
    // The layout is read only where the switch leaves it to decide.
    let layout = || !pad_keys().is_empty();
    prompt_choice(mode.trim(), layout, native, bindings_set)?;
    let given = pad_keys();
    let mouse = native || (look().is_some() && super::lifecycle::enabled("VICTORY_MOUSE_CAPTURE"));
    let mut sets = vec![prompt_inputs(given, native, mouse, VehicleSeat::None)];
    if native {
        sets.push(prompt_inputs(given, native, mouse, VehicleSeat::Driver));
    }
    Ok(sets)
}

/// The set of [`key_prompts`] for the seat the input poll saw last: the
/// driver's seat's (1) there, the one on foot (0) elsewhere. Reads no title
/// memory.
#[cfg(windows)]
pub fn key_prompt_set() -> usize {
    usize::from(crate::mousehook::last_seat() == VehicleSeat::Driver)
}

/// [`key_prompts`]' choice for the switch `mode`, whether the start gave a
/// layout, native mouse aiming and a bindings file.
#[cfg(windows)]
fn prompt_choice(
    mode: &str,
    layout: impl FnOnce() -> bool,
    native: bool,
    bindings_set: bool,
) -> Result<(), &'static str> {
    match mode {
        "gamepad" => Err("VICTORY_PROMPTS=gamepad"),
        "keys" | "" if !stock_key_prompts_for(native, bindings_set) => Err(
            "the F1 key bindings profile drives the keyboard (native mouse aiming off), and its keys are not shown",
        ),
        "keys" => Ok(()),
        "" if native || layout() => Ok(()),
        "" => Err(
            "no keyboard layout (VICTORY_PAD_KEYS) and no native mouse aiming (VICTORY_NATIVE_MOUSE=1); VICTORY_PROMPTS=keys shows the keys",
        ),
        _ => Err("VICTORY_PROMPTS is neither keys nor gamepad"),
    }
}

/// The control a button bit of [`PadState`] is.
#[cfg_attr(not(windows), allow(dead_code))]
fn button_control(bit: u32) -> Option<PadControl> {
    use PadControl as C;
    Some(match bit {
        MENU => C::Menu,
        VIEW => C::View,
        A => C::A,
        B => C::B,
        X => C::X,
        Y => C::Y,
        UP => C::Up,
        DOWN => C::Down,
        LEFT => C::Left,
        RIGHT => C::Right,
        LEFT_SHOULDER => C::LeftShoulder,
        RIGHT_SHOULDER => C::RightShoulder,
        LEFT_STICK => C::LeftStick,
        RIGHT_STICK => C::RightStick,
        _ => return None,
    })
}

/// What a prompt shows for each control: the input that drives it in
/// [`fallback_seated`] and the mouse's mapping, `given` being the start's
/// keys ([`pad_keys`]), `native` native mouse aiming, `mouse` whether the
/// mouse turns the camera and its buttons press (native aiming, or [`Look`]
/// with the pointer captured), in the vehicle seat `seat`. Where several
/// inputs drive a control the first found is shown: in the driver's seat its
/// throttle, brake and tipping keys; then the start's keys, in the order
/// given; then the mouse; then upstream's shooter keys ([`NATIVE_BUTTONS`]);
/// then the stand-in pad's own keys. A control nothing drives has none, and
/// its prompt keeps the title's picture.
#[cfg_attr(not(windows), allow(dead_code))]
fn prompt_inputs(given: &[(u8, PadKey)], native: bool, mouse: bool, seat: VehicleSeat) -> PadInputs {
    use PadControl as C;
    let driving = seat == VehicleSeat::Driver;
    let seat_key = |vk: u8| driving && matches!(vk, 0xA0..=0xA3);
    let given_key = |vk: u8| given.iter().any(|(k, _)| *k == vk);
    let mut inputs = PadInputs::none();
    let mut offer = |control: PadControl, input: PadInput| {
        if inputs.get(control).is_none() {
            inputs.set(control, Some(input));
        }
    };
    if driving {
        for (trigger, stick) in [(C::RightTrigger, C::LeftStickUp), (C::LeftTrigger, C::LeftStickDown)] {
            let vk = fallback_key(stick);
            if !given_key(vk) {
                offer(trigger, PadInput::Key(vk));
            }
        }
        offer(C::LeftStickUp, PadInput::Key(0xA0));
        offer(C::LeftStickDown, PadInput::Key(0xA2));
    }
    for &(vk, key) in given.iter().filter(|(vk, _)| !seat_key(*vk)) {
        let control = match key {
            PadKey::Button(bit) => button_control(bit),
            PadKey::LeftTrigger => Some(C::LeftTrigger),
            PadKey::RightTrigger => Some(C::RightTrigger),
        };
        if let Some(control) = control {
            offer(control, PadInput::Key(vk));
        }
    }
    if mouse {
        // As `overlay_mouse_mapping` and `MouseLook::pad` have the buttons.
        let (left, right) = if native && driving {
            (C::RightShoulder, C::LeftShoulder)
        } else {
            (C::RightTrigger, C::LeftTrigger)
        };
        offer(left, PadInput::MouseLeft);
        offer(right, PadInput::MouseRight);
        offer(C::RightStick, PadInput::MouseMiddle);
        for stick in [C::RightStickUp, C::RightStickDown, C::RightStickLeft, C::RightStickRight] {
            offer(stick, PadInput::MouseMove);
        }
    }
    let shooter = NATIVE_BUTTONS.iter().filter(|_| native);
    for &(vk, bit) in shooter.chain(&FALLBACK_BUTTONS) {
        if !seat_key(vk)
            && !given_key(vk)
            && let Some(control) = button_control(bit)
        {
            offer(control, PadInput::Key(vk));
        }
    }
    for &control in PadControl::ALL {
        let axis = matches!(
            control,
            C::LeftTrigger
                | C::RightTrigger
                | C::LeftStickUp
                | C::LeftStickDown
                | C::LeftStickLeft
                | C::LeftStickRight
                | C::RightStickUp
                | C::RightStickDown
                | C::RightStickLeft
                | C::RightStickRight
        );
        // In the driver's seat W and S are the triggers, not the stick.
        let replaced = driving && matches!(control, C::LeftStickUp | C::LeftStickDown);
        let vk = fallback_key(control);
        if axis && !replaced && !given_key(vk) {
            offer(control, PadInput::Key(vk));
        }
    }
    inputs
}

/// Whether the active input path reads the stand-in pad's keys, for native
/// mouse aiming and a bindings file.
#[cfg(windows)]
fn stock_key_prompts_for(native_mouse: bool, bindings_set: bool) -> bool {
    // With F1's MOUSE AND KEYBOARD the launcher supplies a bindings file. Only
    // the legacy sampler consumes that profile in fallback_for_seat, and only
    // with native mouse aiming off; the stand-in pad otherwise reads its own keys.
    native_mouse || !bindings_set
}

#[cfg(windows)]
fn host() -> Box<dyn Source> {
    Box::new(host::Host::default())
}

#[cfg(not(windows))]
fn host() -> Box<dyn Source> {
    struct Nothing;
    impl Source for Nothing {
        fn pad(&mut self, _: usize) -> Option<PadState> {
            None
        }
        fn keys(&mut self) -> Vec<KeyState> {
            Vec::new()
        }
        fn rumble(&mut self, _: usize, _: u16, _: u16) {}
    }
    Box::new(Nothing)
}

static HUB: LazyLock<&'static Hub> = LazyLock::new(|| Hub::start(host()));

type This = *const Object;
type Out = *mut *const c_void;

/// The DLL's only export (ordinal 1): the input object, static and shared.
pub extern "system" fn GameInputCreate(out: *mut This) -> HRESULT {
    tracing::info!("GameInputCreate");
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes room for a pointer.
    unsafe { out.write(&HUB.object) };
    S_OK
}

fn hub(this: This) -> &'static Hub {
    // SAFETY: `this` is a hub's object; hubs are never freed.
    unsafe { &*(*this).hub }
}

/// Clears a COM out pointer and returns `hr`.
fn fail(out: Out, hr: HRESULT) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null()) };
    }
    hr
}

/// Gives the title a reference to `reading`, or fails as with none.
fn hand(out: Out, reading: Option<&Ref>) -> HRESULT {
    match reading {
        _ if out.is_null() => E_INVALIDARG,
        Some(reading) => {
            // SAFETY: checked non-null; the title passes room for a pointer.
            unsafe { out.write(reading.share().cast()) };
            S_OK
        }
        None => fail(out, READING_NOT_FOUND),
    }
}

extern "system" fn no_interface(_: *const c_void, _iid: *const c_void, out: Out) -> HRESULT {
    tracing::warn!("input QueryInterface not implemented");
    fail(out, E_NOINTERFACE)
}
/// The input object and devices live as long as the process.
extern "system" fn add_ref(_: *const c_void) -> u32 {
    1
}

extern "system" fn timestamp(_: This) -> u64 {
    now()
}

extern "system" fn current_reading(
    this: This,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let state = hub.state();
    let newest = |i: usize| {
        state.slots[i]
            .history
            .back()
            .filter(|r| r.kind() & kind != 0)
    };
    let found = if device.is_null() {
        (0..DEVICES)
            .filter(|&i| state.slots[i].connected)
            .filter_map(newest)
            .max_by_key(|r| r.timestamp)
    } else {
        match hub.index(device) {
            None => return fail(out, E_INVALIDARG),
            Some(i) if !state.slots[i].connected => return fail(out, DEVICE_DISCONNECTED),
            Some(i) => newest(i),
        }
    };
    tracing::trace!(
        kind = format_args!("{kind:#x}"),
        device = ?hub.index(device),
        sequence = found.map(|r| r.sequence),
        "current reading"
    );
    hand(out, found)
}

/// The reading after (`forward`) or before `reference` on its device.
fn relative(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
    forward: bool,
) -> HRESULT {
    if reference.is_null() {
        return fail(out, E_INVALIDARG);
    }
    let hub = hub(this);
    // SAFETY: a reading we handed out and the title still holds.
    let reference = unsafe { &*reference };
    // shortcut: with no device given only the reference's device is walked,
    // not every device's readings in time order; the title walks
    // only keyboard readings (one device) and the current pad's previous one.
    let Some(index) = hub.index(reference.device) else {
        return fail(out, E_INVALIDARG);
    };
    if !device.is_null() && !std::ptr::eq(device, reference.device) {
        return fail(out, E_INVALIDARG);
    }
    let state = hub.state();
    let history = &state.slots[index].history;
    if history
        .front()
        .is_none_or(|oldest| reference.sequence < oldest.sequence)
    {
        return fail(out, REFERENCE_TOO_OLD);
    }
    let wanted = |r: &&Ref| r.kind() & kind != 0;
    let found = if forward {
        history
            .iter()
            .filter(|r| r.sequence > reference.sequence)
            .find(wanted)
    } else {
        history
            .iter()
            .rev()
            .filter(|r| r.sequence < reference.sequence)
            .find(wanted)
    };
    hand(out, found)
}
extern "system" fn next_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, true)
}
extern "system" fn previous_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, false)
}
/// The device's reading at `time`, among those still kept.
extern "system" fn temporal_reading(
    this: This,
    time: u64,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let Some(index) = hub.index(device) else {
        return fail(out, E_INVALIDARG);
    };
    let state = hub.state();
    let history = &state.slots[index].history;
    hand(out, history.iter().rev().find(|r| r.timestamp <= time))
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn token(out: *mut u64) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)) };
    }
    S_OK
}

// shortcut: reading callbacks never run; the title registers none
// (it polls).
extern "system" fn register_reading(
    _: This,
    _device: *const c_void,
    _kind: u32,
    _threshold: f32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    tracing::warn!("input reading callbacks are never called");
    token(out)
}

/// Device callbacks run on our poll thread when a device comes or goes.
/// Enumeration reports the devices already there: blocking on the caller's
/// thread before we return (the title registers holding a lock its callback
/// takes again), asynchronous on the next poll.
extern "system" fn register_device(
    this: This,
    device: *const Device,
    kind: u32,
    status: u32,
    enumeration: u32,
    context: *mut c_void,
    callback: Option<DeviceCallback>,
    out: *mut u64,
) -> HRESULT {
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let hub = hub(this);
    let registration = Registration {
        token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        device: device as usize,
        kind,
        status,
        context: context as usize,
        callback,
    };
    let mut found = Vec::new();
    {
        let mut state = hub.state();
        if enumeration != 0 && status & STATUS_CONNECTED != 0 {
            let now = now();
            found = (0..DEVICES)
                .filter(|&i| state.slots[i].connected && registration.matches(&hub.devices, i))
                .map(|i| registration.event(i, now, STATUS_CONNECTED, 0))
                .collect();
        }
        tracing::info!(
            kind = format_args!("{kind:#x}"),
            enumeration,
            devices = found.len(),
            "input device callback"
        );
        state.callbacks.push(registration);
        if enumeration == ASYNC_ENUMERATION {
            state.pending.append(&mut found);
        }
    }
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(registration.token) };
    }
    hub.deliver(found);
    S_OK
}
/// Guide button and keyboard layout callbacks: neither ever changes here.
extern "system" fn register_other(
    _: This,
    _device: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

fn forget(this: This, token: u64) {
    let mut state = hub(this).state();
    state.callbacks.retain(|r| r.token != token);
    state.pending.retain(|e| e.registration.token != token);
}
extern "system" fn stop_callback(this: This, token: u64) {
    forget(this, token);
}
/// Stops the callback, then waits up to `timeout` µs for a call of it that
/// is running; false on time-out, or from inside that callback (it cannot
/// wait for itself), as documented. Either way it is never called again.
extern "system" fn unregister_callback(this: This, token: u64, timeout: u64) -> bool {
    forget(this, token);
    let hub = hub(this);
    let me = std::thread::current().id();
    let deadline = Instant::now().checked_add(Duration::from_micros(timeout));
    let mut state = hub.state();
    loop {
        let running = state.running.iter().filter(|r| r.0 == token);
        if running.clone().any(|r| r.1 == me) {
            return false;
        }
        if running.count() == 0 {
            return true;
        }
        state = match deadline {
            None => hub.returned.wait(state).unwrap_or_else(PoisonError::into_inner),
            Some(deadline) => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let waited = hub.returned.wait_timeout(state, left);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
        };
    }
}

/// Dispatcher and aggregate device: no title of ours asks for them.
extern "system" fn create_dispatcher(_: This, out: Out) -> HRESULT {
    tracing::warn!("input dispatcher not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn create_aggregate(_: This, _kind: u32, out: Out) -> HRESULT {
    tracing::warn!("aggregate input device not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn find_by_id(this: This, id: *const [u8; 32], out: Out) -> HRESULT {
    if id.is_null() || out.is_null() {
        return fail(out, E_INVALIDARG);
    }
    // SAFETY: checked non-null; the title passes a device id.
    let id = unsafe { &*id };
    match hub(this).devices.iter().find(|d| d.info.id == *id
        && (d.index != MOUSE || hub(this).state().slots[MOUSE].connected)) {
        Some(device) => {
            // SAFETY: checked non-null.
            unsafe { out.write((device as *const Device).cast()) };
            S_OK
        }
        None => fail(out, DEVICE_NOT_FOUND),
    }
}
/// Lookup by object, platform handle or platform string: our devices have
/// none of these.
extern "system" fn find_device(_: This, _value: *const c_void, out: Out) -> HRESULT {
    fail(out, DEVICE_NOT_FOUND)
}
extern "system" fn enable_oem_device(
    _: This,
    _vendor: u16,
    _product: u16,
    _interface: u8,
    _collection: u8,
) -> HRESULT {
    S_OK
}
extern "system" fn set_focus_policy(_: This, _policy: u32) {}

static INPUT: Table<22> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    timestamp as *const (),           // 0x18
    current_reading as *const (),     // 0x20
    next_reading as *const (),        // 0x28
    previous_reading as *const (),    // 0x30
    temporal_reading as *const (),    // 0x38
    register_reading as *const (),    // 0x40
    register_device as *const (),     // 0x48
    register_other as *const (),      // 0x50 guide button
    register_other as *const (),      // 0x58 keyboard layout
    stop_callback as *const (),       // 0x60
    unregister_callback as *const (), // 0x68
    create_dispatcher as *const (),   // 0x70
    create_aggregate as *const (),    // 0x78
    find_by_id as *const (),          // 0x80
    find_device as *const (),         // 0x88 by object
    find_device as *const (),         // 0x90 by platform handle
    find_device as *const (),         // 0x98 by platform string
    enable_oem_device as *const (),   // 0xa0
    set_focus_policy as *const (),    // 0xa8
]);

extern "system" fn device_info(this: *const Device) -> *const DeviceInfo {
    // SAFETY: one of our devices.
    unsafe { &(*this).info }
}
extern "system" fn device_status(this: *const Device) -> u32 {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    if device.hub().state().slots[device.index].connected {
        STATUS_CONNECTED
    } else {
        0
    }
}
// shortcut: trigger motors are dropped (XInput has none). The host API that
// drives them without a redistributable is Windows.Gaming.Input (WinRT
// `Gamepad.Vibration`), which needs WinRT bindings this crate lacks outside
// diagnostics builds; the title sends trigger levels in slot 0x50.
extern "system" fn set_rumble(this: *const Device, params: *const [f32; 4]) {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    let one_pad = device.hub().one_pad;
    if device.index >= PADS && !(one_pad && device.index == FALLBACK) {
        return;
    }
    let [low, high, ..] = if params.is_null() {
        [0.0; 4]
    } else {
        // SAFETY: checked non-null; four motor levels.
        unsafe { *params }
    };
    let speed = |level: f32| (level.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;
    let mut source = lock(&device.hub().source);
    if one_pad {
        // The one pad is every host pad.
        for slot in 0..PADS {
            if source.pad(slot).is_some() {
                source.rumble(slot, speed(low), speed(high));
            }
        }
    } else {
        source.rumble(device.index, speed(low), speed(high));
    }
}
extern "system" fn unsupported<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device method not implemented"
    );
    E_NOTIMPL
}

static DEVICE: Table<21> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    device_info as *const (),         // 0x18
    device_status as *const (),       // 0x20
    unsupported::<0x28> as *const (), // battery
    unsupported::<0x30> as *const (), // force feedback
    unsupported::<0x38> as *const (), //
    unsupported::<0x40> as *const (), //
    unsupported::<0x48> as *const (), // haptics
    set_rumble as *const (),          // 0x50
    unsupported::<0x58> as *const (), // input synchronization
    unsupported::<0x60> as *const (), //
    unsupported::<0x68> as *const (), // power off
    unsupported::<0x70> as *const (), // raw device access
    unsupported::<0x78> as *const (), //
    unsupported::<0x80> as *const (), //
    unsupported::<0x88> as *const (), //
    unsupported::<0x90> as *const (), //
    unsupported::<0x98> as *const (), //
    unsupported::<0xa0> as *const (), //
]);

fn reading<'a>(this: *const Reading) -> &'a Reading {
    // SAFETY: a reading we handed out and the title still holds.
    unsafe { &*this }
}
extern "system" fn reading_add_ref(this: *const Reading) -> u32 {
    reading(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
extern "system" fn reading_release(this: *const Reading) -> u32 {
    let left = reading(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference is gone; `Ref::new` boxed it.
        drop(unsafe { Box::from_raw(this.cast_mut()) });
    }
    left
}
extern "system" fn input_kind(this: *const Reading) -> u32 {
    reading(this).kind()
}
extern "system" fn sequence_number(this: *const Reading, kind: u32) -> u64 {
    let reading = reading(this);
    if reading.kind() & kind != 0 {
        reading.sequence
    } else {
        0
    }
}
extern "system" fn reading_timestamp(this: *const Reading) -> u64 {
    reading(this).timestamp
}
extern "system" fn reading_device(this: *const Reading, out: *mut *const Device) {
    if !out.is_null() {
        // SAFETY: checked non-null; devices need no reference.
        unsafe { out.write(reading(this).device) };
    }
}
extern "system" fn key_count(this: *const Reading) -> u32 {
    match &reading(this).value {
        Value::Keys(keys) => keys.len() as u32,
        _ => 0,
    }
}
extern "system" fn key_state(this: *const Reading, count: u32, out: *mut KeyState) -> u32 {
    let Value::Keys(keys) = &reading(this).value else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    let n = keys.len().min(count as usize);
    // SAFETY: the title passes room for `count` keys.
    unsafe { std::ptr::copy_nonoverlapping(keys.as_ptr(), out, n) };
    n as u32
}
extern "system" fn gamepad_state(this: *const Reading, out: *mut PadState) -> bool {
    let r = reading(this);
    match &r.value {
        Value::Pad(state) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(*state) };
            PAD_DELIVERED_TS.fetch_max(r.timestamp, Ordering::Relaxed);
            true
        }
        _ => false,
    }
}
extern "system" fn mouse_state(this: *const Reading, out: *mut MouseState) -> bool {
    if let Value::Mouse(state) = &reading(this).value && !out.is_null() {
        // SAFETY: the caller supplies room for one v0 mouse state.
        unsafe { out.write(*state) };
        return true;
    }
    false
}
/// Kinds our devices do not have: no count, no state.
extern "system" fn nothing(_: *const c_void) -> usize {
    0
}

static READING: Table<25> = Table([
    no_interface as *const (),      // 0x00
    reading_add_ref as *const (),   // 0x08
    reading_release as *const (),   // 0x10
    input_kind as *const (),        // 0x18
    sequence_number as *const (),   // 0x20
    reading_timestamp as *const (), // 0x28
    reading_device as *const (),    // 0x30
    nothing as *const (),           // 0x38 raw report
    nothing as *const (),           // 0x40 controller axes, buttons, switches
    nothing as *const (),           // 0x48
    nothing as *const (),           // 0x50
    nothing as *const (),           // 0x58
    nothing as *const (),           // 0x60
    nothing as *const (),           // 0x68
    key_count as *const (),         // 0x70
    key_state as *const (),         // 0x78
    mouse_state as *const (),       // 0x80 mouse
    nothing as *const (),           // 0x88 touch
    nothing as *const (),           // 0x90
    nothing as *const (),           // 0x98 motion
    nothing as *const (),           // 0xa0 arcade stick
    nothing as *const (),           // 0xa8 flight stick
    gamepad_state as *const (),     // 0xb0
    nothing as *const (),           // 0xb8 racing wheel
    nothing as *const (),           // 0xc0 UI navigation
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "gameinput",
        dlls: &["gameinput.dll"],
        // Titles import it by ordinal only.
        exports: vec![HleExport {
            name: "#1",
            address: GameInputCreate as *const () as usize,
        }],
    }
}

/// Native mouse capture & radian-hook shared state (`#[cfg(windows)]` + tests).
const DEFAULT_MOUSE_SENS: f32 = 0.0015;
const MIN_MOUSE_SENS: f32 = 0.00005;
const MAX_MOUSE_SENS: f32 = 0.05;
const DEFAULT_WHEEL_SENS: f32 = 0.008;
const MIN_WHEEL_SENS: f32 = 0.0005;
const MAX_WHEEL_SENS: f32 = 0.1;
const WHEEL_DEADZONE: f32 = 0.28;
const WHEEL_MIN_DEFLECTION: f32 = 0.90;
const WHEEL_MIN_PHASE_US: u64 = 45_000;
const WHEEL_STALL_CAP_US: u64 = 500_000;

/// Native mouse aiming is asked for: `VICTORY_NATIVE_MOUSE=1`, and nothing
/// else (unset, the camera hook is not put in, the title's code is left as
/// it is, and the mouse is what it was: Neo's [`Look`] on the stick and
/// `VICTORY_MOUSE_CAPTURE`).
fn native_switch(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

static NATIVE_MOUSE_ON: LazyLock<bool> =
    LazyLock::new(|| native_switch(std::env::var_os("VICTORY_NATIVE_MOUSE").as_deref()));
static MOUSE_INVERT_Y: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_MOUSE_INVERT_Y").is_some_and(|v| v == "1"));
static WHEEL_SCROLL_INVERT: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VICTORY_WHEEL_SCROLL_INVERT").is_some_and(|v| v == "1"));
static MOUSE_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_MOUSE_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_MOUSE_SENS)
        .clamp(MIN_MOUSE_SENS, MAX_MOUSE_SENS);
    AtomicU32::new(sens.to_bits())
});
static WHEEL_SENS_BITS: LazyLock<AtomicU32> = LazyLock::new(|| {
    let sens = std::env::var("VICTORY_WHEEL_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_WHEEL_SENS)
        .clamp(MIN_WHEEL_SENS, MAX_WHEEL_SENS);
    AtomicU32::new(sens.to_bits())
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WheelPhase {
    #[default]
    Idle,
    PreRelease {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
    Pulse {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
    Gap {
        rt: bool,
        start_us: u64,
        start_engine_ms: Option<u32>,
    },
}

#[derive(Clone, Copy, Debug, Default)]
struct WheelState {
    active: bool,
    cursor_initialized: bool,
    cx: f32,
    cy: f32,
    wheel_rem: i32,
    scroll_steps: i32,
    phase: WheelPhase,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct RadialWheelOut {
    right_x: f32,
    right_y: f32,
    lt_override: Option<f32>,
    rt_override: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default)]
struct WheelStepCtx {
    now_us: u64,
    engine_time_ms: Option<u32>,
    pad_delivered_ts: u64,
    base_lt: f32,
    base_rt: f32,
}

static WHEEL_STATE: Mutex<WheelState> = Mutex::new(WheelState {
    active: false,
    cursor_initialized: false,
    cx: 0.0,
    cy: 0.0,
    wheel_rem: 0,
    scroll_steps: 0,
    phase: WheelPhase::Idle,
});

static PAD_DELIVERED_TS: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static WAS_MENU_OPEN: AtomicBool = AtomicBool::new(false);
static USER_WANT_CAPTURE: AtomicBool = AtomicBool::new(true);
static CAPTURED: AtomicBool = AtomicBool::new(false);
static SWALLOW_LMB: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static GAME_HWND: AtomicUsize = AtomicUsize::new(0);
static RAW_DX: AtomicI32 = AtomicI32::new(0);
static RAW_DY: AtomicI32 = AtomicI32::new(0);
static BLEND_LATCH: Mutex<(usize, u64, i32, i32)> = Mutex::new((0, 0, 0, 0));

fn should_capture_mouse(enabled: bool, user_wants: bool, focused: bool, in_menu: bool) -> bool {
    enabled && user_wants && focused && !in_menu
}

pub fn native_mouse_enabled() -> bool {
    *NATIVE_MOUSE_ON
}

pub fn mouse_captured() -> bool {
    CAPTURED.load(Ordering::Relaxed)
}

pub fn mouse_sensitivity() -> f32 {
    f32::from_bits(MOUSE_SENS_BITS.load(Ordering::Relaxed))
}

pub fn wheel_sensitivity() -> f32 {
    f32::from_bits(WHEEL_SENS_BITS.load(Ordering::Relaxed))
}

pub fn mouse_invert_y() -> bool {
    *MOUSE_INVERT_Y
}

pub fn wheel_scroll_invert() -> bool {
    *WHEEL_SCROLL_INVERT
}

pub fn adjust_mouse_sensitivity(factor: f32) -> f32 {
    let current = mouse_sensitivity();
    let next = (current * factor).clamp(MIN_MOUSE_SENS, MAX_MOUSE_SENS);
    MOUSE_SENS_BITS.store(next.to_bits(), Ordering::Relaxed);
    tracing::info!(sensitivity = format_args!("{next:.5}"), "native mouse sensitivity updated");
    next
}

fn overlay_mouse_mapping(
    seat: VehicleSeat,
    wheel_active: bool,
    lmb: bool,
    rmb: bool,
    mmb: bool,
) -> (u32, f32, f32) {
    let mmb_btn = if mmb { RIGHT_STICK } else { 0 };
    if seat == VehicleSeat::Driver {
        if wheel_active {
            (mmb_btn, 0.0, 0.0)
        } else {
            let mut buttons = mmb_btn;
            if rmb {
                buttons |= LEFT_SHOULDER;
            }
            if lmb {
                buttons |= RIGHT_SHOULDER;
            }
            (buttons, 0.0, 0.0)
        }
    } else {
        (
            mmb_btn,
            if rmb { 1.0 } else { 0.0 },
            if lmb { 1.0 } else { 0.0 },
        )
    }
}

fn phase_ready(
    start_us: u64,
    start_engine_ms: Option<u32>,
    ctx: WheelStepCtx,
    min_with_engine_us: u64,
    fallback_us: u64,
) -> bool {
    let elapsed_us = ctx.now_us.saturating_sub(start_us);
    if elapsed_us >= WHEEL_STALL_CAP_US {
        return true;
    }
    match (start_engine_ms, ctx.engine_time_ms) {
        (Some(start_ms), Some(cur_ms)) => {
            elapsed_us >= min_with_engine_us
                && cur_ms != start_ms
                && ctx.pad_delivered_ts >= start_us
        }
        _ => elapsed_us >= fallback_us,
    }
}

fn trigger_override(rt: bool, value: f32) -> (Option<f32>, Option<f32>) {
    if rt {
        (None, Some(value))
    } else {
        (Some(value), None)
    }
}

fn step_radial_wheel(
    ws: &mut WheelState,
    wheel_active: bool,
    dx: i32,
    dy: i32,
    sens: f32,
    ctx: WheelStepCtx,
) -> RadialWheelOut {
    if !wheel_active {
        *ws = WheelState::default();
        return RadialWheelOut::default();
    }
    let (rx, ry) = if !ws.cursor_initialized {
        ws.active = true;
        ws.cursor_initialized = true;
        ws.cx = 0.0;
        ws.cy = 0.0;
        (0.0, 0.0)
    } else {
        ws.cx += (dx as f32) * sens;
        ws.cy += -(dy as f32) * sens;
        let r = ws.cx.hypot(ws.cy);
        if r > 1.0 {
            ws.cx /= r;
            ws.cy /= r;
        }
        let r = ws.cx.hypot(ws.cy);
        if r < WHEEL_DEADZONE {
            (0.0, 0.0)
        } else {
            let out = r.clamp(WHEEL_MIN_DEFLECTION, 1.0);
            (ws.cx / r * out, ws.cy / r * out)
        }
    };

    let begin_notch = |rt: bool, already_zero: bool| -> (WheelPhase, (Option<f32>, Option<f32>)) {
        let trigger_down = if already_zero {
            false
        } else if rt {
            ctx.base_rt >= 0.5
        } else {
            ctx.base_lt >= 0.5
        };
        if trigger_down {
            (
                WheelPhase::PreRelease {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                },
                trigger_override(rt, 0.0),
            )
        } else {
            (
                WheelPhase::Pulse {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                },
                trigger_override(rt, 1.0),
            )
        }
    };

    let (lt_override, rt_override) = match ws.phase {
        WheelPhase::Idle => {
            if ws.scroll_steps != 0 {
                let rt = ws.scroll_steps < 0;
                if rt {
                    ws.scroll_steps += 1;
                } else {
                    ws.scroll_steps -= 1;
                }
                let (next_phase, ov) = begin_notch(rt, false);
                ws.phase = next_phase;
                ov
            } else {
                (None, None)
            }
        }
        WheelPhase::PreRelease {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(start_us, start_engine_ms, ctx, 0, WHEEL_MIN_PHASE_US) {
                ws.phase = WheelPhase::Pulse {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                };
                trigger_override(rt, 1.0)
            } else {
                trigger_override(rt, 0.0)
            }
        }
        WheelPhase::Pulse {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(
                start_us,
                start_engine_ms,
                ctx,
                WHEEL_MIN_PHASE_US,
                WHEEL_MIN_PHASE_US,
            ) {
                ws.phase = WheelPhase::Gap {
                    rt,
                    start_us: ctx.now_us,
                    start_engine_ms: ctx.engine_time_ms,
                };
                trigger_override(rt, 0.0)
            } else {
                trigger_override(rt, 1.0)
            }
        }
        WheelPhase::Gap {
            rt,
            start_us,
            start_engine_ms,
        } => {
            if phase_ready(
                start_us,
                start_engine_ms,
                ctx,
                WHEEL_MIN_PHASE_US,
                WHEEL_MIN_PHASE_US,
            ) {
                if ws.scroll_steps != 0 {
                    let next_rt = ws.scroll_steps < 0;
                    if next_rt {
                        ws.scroll_steps += 1;
                    } else {
                        ws.scroll_steps -= 1;
                    }
                    let (next_phase, ov) = begin_notch(next_rt, next_rt == rt);
                    ws.phase = next_phase;
                    ov
                } else {
                    ws.phase = WheelPhase::Idle;
                    (None, None)
                }
            } else {
                trigger_override(rt, 0.0)
            }
        }
    };

    RadialWheelOut {
        right_x: rx,
        right_y: ry,
        lt_override,
        rt_override,
    }
}

fn queue_wheel_scroll(ws: &mut WheelState, delta: i16, invert: bool) {
    if !ws.active || delta == 0 {
        return;
    }
    let signed = if invert {
        -i32::from(delta)
    } else {
        i32::from(delta)
    };
    ws.wheel_rem += signed;
    let notches = ws.wheel_rem / 120;
    if notches != 0 {
        ws.wheel_rem %= 120;
        ws.scroll_steps = (ws.scroll_steps + notches).clamp(-6, 6);
    }
}

pub fn on_mouse_wheel(delta: i16) {
    #[cfg(windows)]
    let radial = crate::mousehook::is_radial_wheel_active();
    #[cfg(not(windows))]
    let radial = false;
    if !mouse_captured() || !radial {
        return;
    }
    let mut ws = lock(&WHEEL_STATE);
    if !ws.active {
        ws.active = true;
    }
    queue_wheel_scroll(&mut ws, delta, wheel_scroll_invert());
}

/// Drains `(dx, dy)` mouse counts once per frame tick while still sharing the
/// exact same frame delta if a second blending camera reads a different
/// `LookInputBlock` within 1.5 ms.
pub fn take_mouse_delta_for_block(block_addr: usize) -> (i32, i32) {
    take_mouse_delta_at(block_addr, now())
}

fn take_mouse_delta_at(block_addr: usize, now_us: u64) -> (i32, i32) {
    if !mouse_captured() {
        RAW_DX.store(0, Ordering::Relaxed);
        RAW_DY.store(0, Ordering::Relaxed);
        return (0, 0);
    }
    #[cfg(windows)]
    if crate::mousehook::is_radial_wheel_active() {
        return (0, 0);
    }
    {
        let mut ws = lock(&WHEEL_STATE);
        if ws.active {
            *ws = WheelState::default();
            RAW_DX.store(0, Ordering::Relaxed);
            RAW_DY.store(0, Ordering::Relaxed);
            *lock(&BLEND_LATCH) = (0, 0, 0, 0);
            return (0, 0);
        }
    }
    let mut latch = lock(&BLEND_LATCH);
    let (last_block, last_us, last_dx, last_dy) = *latch;
    if block_addr != 0
        && last_block != 0
        && block_addr != last_block
        && now_us.saturating_sub(last_us) < 1_500
    {
        return (last_dx, last_dy);
    }
    let dx = RAW_DX.swap(0, Ordering::AcqRel);
    let dy = RAW_DY.swap(0, Ordering::AcqRel);
    *latch = (block_addr, now_us, dx, dy);
    (dx, dy)
}

#[cfg(windows)]
pub fn register_raw_mouse(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RegisterRawInputDevices};
    if !native_mouse_enabled() || hwnd.is_null() {
        return;
    }
    GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: 0,
        hwndTarget: hwnd,
    };
    // SAFETY: valid single RAWINPUTDEVICE entry pointing to `hwnd`.
    let ok = unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) };
    if ok == 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "RegisterRawInputDevices(mouse) failed"
        );
    } else {
        tracing::info!("registered raw mouse input on title window");
    }
}

#[cfg(windows)]
fn notify_window_cursor(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HTCLIENT, PostMessageW, WM_MOUSEMOVE, WM_SETCURSOR,
    };
    if hwnd.is_null() {
        return;
    }
    // SAFETY: triggers the title window thread to re-run `WM_SETCURSOR` immediately.
    unsafe {
        let _ = PostMessageW(
            hwnd,
            WM_SETCURSOR,
            hwnd as usize,
            (HTCLIENT as isize) | ((WM_MOUSEMOVE as isize) << 16),
        );
    }
}

#[cfg(windows)]
pub fn refresh_cursor_clip(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::{ClipCursor, GetClientRect};
    if !mouse_captured() || hwnd.is_null() {
        return;
    }
    let mut rect = RECT::default();
    // SAFETY: `hwnd` is a live title window handle.
    if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
        return;
    }
    let mut tl = POINT {
        x: rect.left,
        y: rect.top,
    };
    let mut br = POINT {
        x: rect.right,
        y: rect.bottom,
    };
    // SAFETY: valid window and POINT outputs.
    unsafe {
        if ClientToScreen(hwnd, &mut tl) == 0 || ClientToScreen(hwnd, &mut br) == 0 {
            return;
        }
    }
    if br.x - tl.x > 4 && br.y - tl.y > 4 {
        tl.x += 1;
        tl.y += 1;
        br.x -= 1;
        br.y -= 1;
    }
    let clip = RECT {
        left: tl.x,
        top: tl.y,
        right: br.x,
        bottom: br.y,
    };
    // SAFETY: valid screen rectangle.
    unsafe { ClipCursor(&clip) };
}

#[cfg(windows)]
pub fn apply_effective_capture(
    hwnd: windows_sys::Win32::Foundation::HWND,
    capture: bool,
    swallow_lmb: bool,
) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    use windows_sys::Win32::UI::WindowsAndMessaging::ClipCursor;
    let capture = capture && native_mouse_enabled();
    let prev = CAPTURED.swap(capture, Ordering::SeqCst);
    if prev == capture {
        return;
    }
    RAW_DX.store(0, Ordering::Relaxed);
    RAW_DY.store(0, Ordering::Relaxed);
    let target_hwnd = if !hwnd.is_null() {
        GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
        hwnd
    } else {
        GAME_HWND.load(Ordering::Relaxed) as windows_sys::Win32::Foundation::HWND
    };
    if capture {
        // SAFETY: plain virtual key query so exiting menu/clicking in cannot misfire.
        let lmb_down = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON)) } < 0;
        SWALLOW_LMB.store(swallow_lmb || lmb_down, Ordering::Relaxed);
        refresh_cursor_clip(target_hwnd);
        notify_window_cursor(target_hwnd);
        tracing::info!("native mouse capture ACTIVE");
    } else {
        SWALLOW_LMB.store(false, Ordering::Relaxed);
        *lock(&WHEEL_STATE) = WheelState::default();
        // SAFETY: releases desktop cursor clip immediately.
        unsafe { ClipCursor(std::ptr::null()) };
        notify_window_cursor(target_hwnd);
        tracing::info!("native mouse capture RELEASED");
    }
}

#[cfg(windows)]
pub fn on_client_lbutton_down(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    if !native_mouse_enabled() {
        return false;
    }
    if !hwnd.is_null() {
        GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
    }
    USER_WANT_CAPTURE.store(true, Ordering::SeqCst);
    if crate::mousehook::is_menu_or_paused() {
        apply_effective_capture(hwnd, false, false);
        return false;
    }
    if !mouse_captured() {
        apply_effective_capture(hwnd, true, true);
        return true;
    }
    false
}

#[cfg(windows)]
pub fn toggle_user_mouse_capture(hwnd: windows_sys::Win32::Foundation::HWND) {
    if !native_mouse_enabled() {
        return;
    }
    let next = !USER_WANT_CAPTURE.load(Ordering::SeqCst);
    USER_WANT_CAPTURE.store(next, Ordering::SeqCst);
    let in_menu = crate::mousehook::is_menu_or_paused();
    apply_effective_capture(hwnd, should_capture_mouse(true, next, true, in_menu), false);
    tracing::info!(user_enabled = next, in_menu, "native mouse capture toggled (F5)");
}

#[cfg(windows)]
pub fn on_window_unfocused(destroyed_hwnd: windows_sys::Win32::Foundation::HWND) {
    if !destroyed_hwnd.is_null() {
        let _ = GAME_HWND.compare_exchange(
            destroyed_hwnd as usize,
            0,
            Ordering::SeqCst,
            Ordering::Relaxed,
        );
    }
    apply_effective_capture(std::ptr::null_mut(), false, false);
}

#[cfg(windows)]
pub fn on_lbutton_up() {
    SWALLOW_LMB.store(false, Ordering::Relaxed);
}

#[cfg(windows)]
pub fn on_raw_input(hwnd: windows_sys::Win32::Foundation::HWND, lparam: isize) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTHEADER, RID_INPUT,
        RIM_TYPEMOUSE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, SetCursorPos};
    if !mouse_captured() {
        return;
    }
    let mut buf = [0u64; 8];
    let mut size = size_of_val(&buf) as u32;
    let handle = lparam as HRAWINPUT;
    // SAFETY: stack buffer large enough for standard `RAWINPUT` (48 bytes on x64).
    let read = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            buf.as_mut_ptr().cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX || (read as usize) < size_of::<RAWINPUTHEADER>() {
        return;
    }
    // SAFETY: `buf` is 8-byte aligned and contains at least `RAWINPUTHEADER`.
    let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
    if raw.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // SAFETY: `dwType == RIM_TYPEMOUSE`.
    let mouse = unsafe { &raw.data.mouse };
    if (mouse.usFlags & MOUSE_MOVE_ABSOLUTE) == 0 {
        RAW_DX.fetch_add(mouse.lLastX, Ordering::Relaxed);
        RAW_DY.fetch_add(mouse.lLastY, Ordering::Relaxed);
    } else if !hwnd.is_null() {
        let mut rect = RECT::default();
        let mut cur = POINT::default();
        // SAFETY: queries window center and cursor screen position for absolute-pointer fallback.
        unsafe {
            if GetClientRect(hwnd, &mut rect) != 0 && GetCursorPos(&mut cur) != 0 {
                let mut center = POINT {
                    x: (rect.right - rect.left) / 2,
                    y: (rect.bottom - rect.top) / 2,
                };
                if ClientToScreen(hwnd, &mut center) != 0 {
                    RAW_DX.fetch_add(cur.x - center.x, Ordering::Relaxed);
                    RAW_DY.fetch_add(cur.y - center.y, Ordering::Relaxed);
                    SetCursorPos(center.x, center.y);
                }
            }
        }
    }
}

/// Host input: XInput pads, the keyboard while our process has focus.
#[cfg(windows)]
mod host {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK,
        XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT,
        XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB,
        XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_START,
        XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE, XINPUT_VIBRATION, XInputGetState,
        XInputSetState,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::*;

    /// Asking XInput about an empty slot is slow; look again this often.
    const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);

    type GetState = unsafe extern "system" fn(u32, *mut XINPUT_STATE) -> u32;
    type SetState = unsafe extern "system" fn(u32, *const XINPUT_VIBRATION) -> u32;

    fn gameinput_shim() -> Option<(GetState, SetState)> {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        static API: std::sync::OnceLock<Option<(GetState, SetState)>> = std::sync::OnceLock::new();
        *API.get_or_init(|| {
            if !std::env::var_os("VICTORY_GAMEPAD_SHIM").is_some_and(|v| v == "1") {
                return None;
            }
            // Load only the installed GameInput DLL. Keep it loaded for the
            // lifetime of the cached, ABI-compatible XInput function pointers.
            unsafe {
                let module = LoadLibraryW(windows_sys::w!(r"C:\Program Files\Microsoft GameInput\x64\XInput1_3.dll"));
                if module.is_null() {
                    return None;
                }
                match (GetProcAddress(module, c"XInputGetState".as_ptr().cast()),
                       GetProcAddress(module, c"XInputSetState".as_ptr().cast())) {
                    (Some(get), Some(set)) => Some((
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, GetState>(get),
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, SetState>(set),
                    )),
                    _ => {
                        FreeLibrary(module);
                        None
                    }
                }
            }
        })
    }

    const BUTTONS: [(u16, u32); 14] = [
        (XINPUT_GAMEPAD_START, MENU),
        (XINPUT_GAMEPAD_BACK, VIEW),
        (XINPUT_GAMEPAD_A, A),
        (XINPUT_GAMEPAD_B, B),
        (XINPUT_GAMEPAD_X, X),
        (XINPUT_GAMEPAD_Y, Y),
        (XINPUT_GAMEPAD_DPAD_UP, UP),
        (XINPUT_GAMEPAD_DPAD_DOWN, DOWN),
        (XINPUT_GAMEPAD_DPAD_LEFT, LEFT),
        (XINPUT_GAMEPAD_DPAD_RIGHT, RIGHT),
        (XINPUT_GAMEPAD_LEFT_SHOULDER, LEFT_SHOULDER),
        (XINPUT_GAMEPAD_RIGHT_SHOULDER, RIGHT_SHOULDER),
        (XINPUT_GAMEPAD_LEFT_THUMB, LEFT_STICK),
        (XINPUT_GAMEPAD_RIGHT_THUMB, RIGHT_STICK),
    ];

    /// Raw values, no dead zone: titles apply their own.
    pub(super) fn convert(pad: &XINPUT_GAMEPAD) -> PadState {
        let stick = |v: i16| (f32::from(v) / 32767.0).max(-1.0);
        PadState {
            buttons: BUTTONS
                .iter()
                .filter(|(host, _)| pad.wButtons & host != 0)
                .fold(0, |all, (_, bit)| all | bit),
            left_trigger: f32::from(pad.bLeftTrigger) / 255.0,
            right_trigger: f32::from(pad.bRightTrigger) / 255.0,
            left_x: stick(pad.sThumbLX),
            left_y: stick(pad.sThumbLY),
            right_x: stick(pad.sThumbRX),
            right_y: stick(pad.sThumbRY),
        }
    }

    #[derive(Default)]
    pub(super) struct Host {
        empty_until: [Option<Instant>; PADS],
        shim_slots: [bool; PADS],
        mouse: MouseState,
        /// The input snapshot for this poll and the HID connection owning each slot.
        pads: [Option<PadState>; PADS],
        hid_slots: [Option<u64>; PADS],
    }

    impl Host {
        fn xinput(&mut self, slot: usize) -> Option<PadState> {
            if !super::native_mouse_enabled() && super::mnk::enabled() {
                return None;
            }
            if self.empty_until[slot].is_some_and(|until| Instant::now() < until) {
                return None;
            }
            let mut state = XINPUT_STATE::default();
            // SAFETY: room for the state.
            let through_shim = gameinput_shim()
                .is_some_and(|(get, _)| unsafe { get(slot as u32, &mut state) } == 0);
            self.shim_slots[slot] = through_shim;
            // `VICTORY_GAMEPAD_LOG=1`: say which path answered each slot, once per slot, so a pad
            // that does not work can be told apart from a pad that is not there. GameInput's own
            // XInput says 1167 for every slot when the system one does not see the pad at all.
            if std::env::var_os("VICTORY_GAMEPAD_LOG").is_some_and(|v| v == "1") {
                use std::sync::atomic::{AtomicU8, Ordering};
                static SAID: AtomicU8 = AtomicU8::new(0);
                if SAID.load(Ordering::Relaxed) & (1 << slot) == 0 {
                    let system = unsafe { XInputGetState(slot as u32, &mut state) };
                    SAID.fetch_or(1 << slot, Ordering::Relaxed);
                    if through_shim || system == 0 {
                        tracing::info!(
                            slot,
                            through = if through_shim { "Microsoft GameInput's XInput" } else { "the system XInput" },
                            buttons = format_args!("{:#x}", state.Gamepad.wButtons),
                            left_x = state.Gamepad.sThumbLX,
                            right_x = state.Gamepad.sThumbRX,
                            "VICTORY_GAMEPAD_LOG: a pad answered this slot"
                        );
                    } else {
                        tracing::info!(
                            slot,
                            system = system,
                            gameinput = "no pad in this slot either",
                            "VICTORY_GAMEPAD_LOG: no pad answered this slot"
                        );
                    }
                }
            }
            if !self.shim_slots[slot] && unsafe { XInputGetState(slot as u32, &mut state) } != 0 {
                self.empty_until[slot] = Some(Instant::now() + EMPTY_SLOT_RECHECK);
                return None;
            }
            self.empty_until[slot] = None;
            Some(convert(&state.Gamepad))
        }
    }

    impl Source for Host {
        fn mouse(&mut self) -> Option<MouseState> {
            let delta = crate::modules::lifecycle::captured_mouse_delta()?;
            let menu_open = victory_gpu::input_taken();
            let buttons = if menu_open {
                0
            } else {
                [0x01, 0x02, 0x04, 0x05, 0x06].into_iter().enumerate()
                    // SAFETY: virtual-key state query.
                    .fold(0, |bits, (i, vk)| bits | ((unsafe { GetAsyncKeyState(vk) } < 0) as u32) << i)
            };
            Some(super::apply_mouse_sample(&mut self.mouse, delta, buttons, menu_open))
        }
        fn overlay(&mut self, pads: &[Option<PadState>; PADS], keys: &[KeyState]) -> PadOverlay {
            // Off (`VICTORY_NATIVE_MOUSE` unset): nothing over the pads, and
            // nothing of the title read.
            if !super::native_mouse_enabled() {
                return PadOverlay::default();
            }
            let f1_open = victory_gpu::input_taken();
            let prev_f1_open = super::WAS_MENU_OPEN.swap(f1_open, Ordering::Relaxed);
            if f1_open || prev_f1_open {
                crate::mousehook::sync_vehicle_auto_center_from_env();
            }
            let focused = focused_window();
            if let Some(hwnd) = focused {
                super::GAME_HWND.store(hwnd as usize, Ordering::Relaxed);
            }
            let in_menu = crate::mousehook::is_menu_or_paused();
            let want = super::should_capture_mouse(
                super::native_mouse_enabled(),
                super::USER_WANT_CAPTURE.load(Ordering::Relaxed),
                focused.is_some(),
                in_menu,
            );
            super::apply_effective_capture(focused.unwrap_or(std::ptr::null_mut()), want, false);
            let seat = crate::mousehook::vehicle_seat();
            if !super::mouse_captured() {
                return PadOverlay {
                    seat,
                    ..Default::default()
                };
            }
            let wheel_active = crate::mousehook::is_radial_wheel_active();
            // SAFETY: queries async button states for LMB/RMB/MMB.
            let (buttons, left_trigger, right_trigger) = unsafe {
                let lmb_down = GetAsyncKeyState(i32::from(VK_LBUTTON)) < 0;
                if !lmb_down {
                    super::on_lbutton_up();
                }
                let lmb = lmb_down && !super::SWALLOW_LMB.load(Ordering::Relaxed);
                let rmb = GetAsyncKeyState(i32::from(VK_RBUTTON)) < 0;
                let mmb = GetAsyncKeyState(i32::from(VK_MBUTTON)) < 0;
                super::overlay_mouse_mapping(seat, wheel_active, lmb, rmb, mmb)
            };
            let wheel = {
                let mut ws = super::lock(&super::WHEEL_STATE);
                if wheel_active || ws.active {
                    let dx = super::RAW_DX.swap(0, Ordering::AcqRel);
                    let dy = super::RAW_DY.swap(0, Ordering::AcqRel);
                    *super::lock(&super::BLEND_LATCH) = (0, 0, 0, 0);
                    let (base_lt, base_rt) = super::effective_base_triggers(
                        super::one_pad(),
                        pads,
                        keys,
                        seat,
                        left_trigger,
                        right_trigger,
                    );
                    let ctx = super::WheelStepCtx {
                        now_us: super::now(),
                        engine_time_ms: crate::mousehook::engine_time_ms(),
                        pad_delivered_ts: super::PAD_DELIVERED_TS.load(Ordering::Relaxed),
                        base_lt,
                        base_rt,
                    };
                    super::step_radial_wheel(
                        &mut ws,
                        wheel_active,
                        dx,
                        dy,
                        super::wheel_sensitivity(),
                        ctx,
                    )
                } else {
                    super::RadialWheelOut::default()
                }
            };
            PadOverlay {
                pad: PadState {
                    buttons,
                    left_trigger,
                    right_trigger,
                    right_x: wheel.right_x,
                    right_y: wheel.right_y,
                    ..Default::default()
                },
                lt_override: wheel.lt_override,
                rt_override: wheel.rt_override,
                seat,
            }
        }

        fn pad(&mut self, slot: usize) -> Option<PadState> {
            // XInput first; HID PlayStation pads (PS4 and PS5) take the slots XInput leaves free
            // (`VICTORY_DUALSENSE`: 0 off, 1 both).
            if slot == 0 {
                let xinput = std::array::from_fn(|slot| self.xinput(slot));
                self.pads = super::playstation::slots(
                    super::playstation::mode(),
                    xinput,
                    &mut self.hid_slots,
                    super::playstation::pads,
                );
            }
            #[allow(unused_mut)]
            let mut pad = self.pads[slot]?;
            // The scripted keys (`VICTORY_KEYS`) also press the first
            // pad's buttons, by the stand-in pad's table: with a real pad
            // connected the stand-in is not there, and a title that listens
            // to the pad (the title's start screen) saw nothing.
            if slot == 0 {
                for vk in scripted() {
                    if let Some(&(_, button)) = super::FALLBACK_BUTTONS.iter().find(|(key, _)| *key == vk) {
                        pad.buttons |= button;
                    }
                }
            }
            Some(pad)
        }

        fn keys(&mut self) -> Vec<KeyState> {
            // The F1 settings menu takes the keyboard while it is shown.
            if victory_gpu::input_taken() {
                return Vec::new();
            }
            let mut down = scripted();
            let scripted_keys = down.len();
            if focused() {
                // Left/right modifier keys only, as devices report them; no
                // mouse buttons (below 0x08).
                let held: Vec<u8> = (0x08..=0xFE_u8)
                    .filter(|vk| !(0x10..=0x12).contains(vk) && !down.contains(vk))
                    // SAFETY: plain queries.
                    .filter(|&vk| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0)
                    .collect();
                down.extend(held);
            }
            down.into_iter()
                .enumerate()
                .map(|(i, vk)| KeyState {
                    // A scripted letter is the stand-in pad's key of that
                    // name, where a US layout has it (`pad_key`).
                    scan_code: (i < scripted_keys).then_some(vk).and_then(super::letter_position).unwrap_or_else(|| {
                        // SAFETY: plain query.
                        unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) }
                    }),
                    virtual_key: vk,
                    // shortcut: no characters (code point 0);
                    // the title reads scan codes and virtual keys only.
                    ..Default::default()
                })
                .collect()
        }

        fn rumble(&mut self, slot: usize, low: u16, high: u16) {
            // A slot a HID pad has is one XInput left empty.
            if let Some(id) = self.hid_slots[slot] {
                super::playstation::rumble(id, low, high);
                return;
            }
            let speeds = XINPUT_VIBRATION {
                wLeftMotorSpeed: low,
                wRightMotorSpeed: high,
            };
            // SAFETY: a valid vibration; an empty slot just fails.
            unsafe {
                if self.shim_slots[slot] && let Some((_, set)) = gameinput_shim() {
                    set(slot as u32, &speeds);
                } else {
                    XInputSetState(slot as u32, &speeds);
                }
            }
        }
    }

    /// A scripted key's virtual key: a letter, a digit, or `Enter`, `Esc`,
    /// `Tab`, `Back`, `Up`, `Down`, `Left`, `Right`.
    fn key_code(name: &str) -> Option<u8> {
        Some(match name.trim() {
            "Enter" => 0x0D,
            "Esc" => 0x1B,
            "Tab" => 0x09,
            "Back" => 0x08,
            "Up" => 0x26,
            "Down" => 0x28,
            "Left" => 0x25,
            "Right" => 0x27,
            k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => k.as_bytes()[0].to_ascii_uppercase(),
            _ => return None,
        })
    }

    /// Debugging aid: `VICTORY_KEYS=<seconds>:<key>,...` holds each key for
    /// 0.2 s that long after input starts (`<from>-<to>:<key>`: all that
    /// time), with or without focus. Keys as [`key_code`] names them (the
    /// stand-in pad's table maps them to buttons). Also the keys of
    /// [`live`] (`VICTORY_KEYS_FILE`).
    fn scripted() -> Vec<u8> {
        static SCRIPT: LazyLock<(Instant, Vec<(Duration, Duration, u8)>)> = LazyLock::new(|| {
            let list = std::env::var("VICTORY_KEYS").unwrap_or_default();
            let keys = list.split(',').filter_map(|entry| {
                let (at, key) = entry.split_once(':')?;
                let vk = key_code(key)?;
                let time = |t: &str| Duration::try_from_secs_f64(t.trim().parse().ok()?).ok();
                let (from, to) = match at.split_once('-') {
                    Some((from, to)) => (time(from)?, time(to)?),
                    None => (time(at)?, time(at)? + Duration::from_millis(200)),
                };
                Some((from, to, vk))
            });
            (Instant::now(), keys.collect())
        });
        let (start, keys) = &*SCRIPT;
        let now = start.elapsed();
        let mut down: Vec<u8> = keys
            .iter()
            .filter(|&&(from, to, _)| (from..to).contains(&now))
            .map(|&(_, _, vk)| vk)
            .collect();
        for vk in live() {
            if !down.contains(&vk) {
                down.push(vk);
            }
        }
        down
    }

    /// A key [`live`] holds: from `from` for `hold`.
    struct LiveKey {
        from: Instant,
        hold: Duration,
        vk: u8,
    }

    /// One line of `VICTORY_KEYS_FILE`: `<key> [<hold s> [<after s>]]`, held
    /// 0.2 s by default, starting `after` seconds after it is read (0 by
    /// default). `None` for a line that says nothing of the kind.
    fn live_line(line: &str, read: Instant) -> Option<LiveKey> {
        let mut words = line.split_whitespace();
        let vk = key_code(words.next()?)?;
        let mut seconds = || words.next().and_then(|w| w.parse::<f64>().ok()).and_then(|s| Duration::try_from_secs_f64(s).ok());
        let hold = seconds().unwrap_or(Duration::from_millis(200)).min(Duration::from_secs(60));
        let after = seconds().unwrap_or_default().min(Duration::from_secs(600));
        Some(LiveKey { from: read + after, hold, vk })
    }

    /// Debugging aid for a driver outside the process:
    /// `VICTORY_KEYS_FILE=<file>`, a text file the driver appends lines to
    /// while the title runs, each `<key> [<hold seconds> [<after seconds>]]`
    /// (keys as [`key_code`] names them), e.g. `Enter`, `W 3` (walk ahead for
    /// three seconds) or `Enter 0.2 5`. A thread of ours reads what was
    /// appended every 50 ms; lines in the file before the run are skipped.
    /// With or without focus, as [`scripted`]. The keys held now.
    fn live() -> Vec<u8> {
        use std::io::{Read, Seek, SeekFrom};
        use std::sync::Mutex;
        static KEYS: Mutex<Vec<LiveKey>> = Mutex::new(Vec::new());
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let Some(path) = std::env::var_os("VICTORY_KEYS_FILE") else { return };
            tracing::info!(file = %std::path::Path::new(&path).display(), "keys are read from a file as it grows (VICTORY_KEYS_FILE)");
            let _ = std::thread::Builder::new().name("victory-keys-file".into()).spawn(move || {
                // Skip what is there already.
                let mut at = std::fs::metadata(&path).map_or(0, |m| m.len());
                let mut rest = String::new();
                loop {
                    std::thread::sleep(Duration::from_millis(50));
                    let Ok(mut file) = std::fs::File::open(&path) else { continue };
                    let len = file.metadata().map_or(0, |m| m.len());
                    if len < at {
                        // Emptied or replaced: read it from the start.
                        at = 0;
                        rest.clear();
                    }
                    if len == at || file.seek(SeekFrom::Start(at)).is_err() {
                        continue;
                    }
                    let mut bytes = Vec::new();
                    let Ok(n) = file.read_to_end(&mut bytes) else { continue };
                    at += n as u64;
                    rest.push_str(&String::from_utf8_lossy(&bytes));
                    let read = Instant::now();
                    // Whole lines only; a line still being written waits.
                    let Some(end) = rest.rfind('\n') else { continue };
                    let lines: String = rest.drain(..=end).collect();
                    let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
                    for line in lines.lines().filter(|l| !l.trim().is_empty()) {
                        match live_line(line, read) {
                            Some(key) => keys.push(key),
                            None => tracing::warn!(line, "VICTORY_KEYS_FILE: not a key line"),
                        }
                    }
                }
            });
        });
        let now = Instant::now();
        let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
        keys.retain(|k| now < k.from + k.hold);
        keys.iter().filter(|k| k.from <= now).map(|k| k.vk).collect()
    }

    #[test]
    fn live_key_lines() {
        let t = Instant::now();
        let k = live_line("Enter", t).unwrap();
        assert_eq!((k.vk, k.from, k.hold), (0x0D, t, Duration::from_millis(200)));
        let k = live_line("  w 3  ", t).unwrap();
        assert_eq!((k.vk, k.hold), (b'W', Duration::from_secs(3)));
        let k = live_line("Up 0.5 2", t).unwrap();
        assert_eq!((k.vk, k.from, k.hold), (0x26, t + Duration::from_secs(2), Duration::from_millis(500)));
        // Holds are kept to a minute; unknown keys and bad numbers say nothing or fall back.
        assert_eq!(live_line("S 999", t).unwrap().hold, Duration::from_secs(60));
        assert_eq!(live_line("D x", t).unwrap().hold, Duration::from_millis(200));
        assert!(live_line("Shift", t).is_none());
        assert!(live_line("", t).is_none());
    }

    /// The foreground window is one of ours (the title's or our fallback).
    fn focused() -> bool {
        focused_window().is_some()
    }

    fn focused_window() -> Option<HWND> {
        let mut process = 0;
        // SAFETY: plain queries; a null window gives process 0.
        unsafe {
            let window = GetForegroundWindow();
            GetWindowThreadProcessId(window, &mut process);
            (process == GetCurrentProcessId()).then_some(window)
        }
    }

    #[test]
    fn host_pads_convert_to_console_pads() {
        let pad = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_START | XINPUT_GAMEPAD_DPAD_LEFT,
            bLeftTrigger: 255,
            sThumbLX: -32768,
            sThumbLY: 32767,
            ..Default::default()
        };
        let state = convert(&pad);
        assert_eq!(state.buttons, A | MENU | LEFT);
        assert_eq!(
            (
                state.left_trigger,
                state.left_x,
                state.left_y,
                state.right_x
            ),
            (1.0, -1.0, 1.0, 0.0)
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::HleResolver;
    use crate::HostPolicy;
    use victory_loader::Provenance;
    use victory_pe::ImportSymbol;

    #[derive(Default)]
    struct FakeHost {
        mouse: Option<MouseState>,
        pads: [Option<PadState>; PADS],
        overlay: PadState,
        lt_override: Option<f32>,
        rt_override: Option<f32>,
        seat: VehicleSeat,
        keys: Vec<KeyState>,
        rumble: Vec<(usize, u16, u16)>,
    }

    struct Fake(Arc<Mutex<FakeHost>>);

    impl Source for Fake {
        fn mouse(&mut self) -> Option<MouseState> { self.0.lock().unwrap().mouse }
        fn pad_overlay(&mut self) -> PadState {
            self.0.lock().unwrap().overlay
        }
        fn overlay(&mut self, _pads: &[Option<PadState>; PADS], _keys: &[KeyState]) -> PadOverlay {
            let h = self.0.lock().unwrap();
            PadOverlay {
                pad: h.overlay,
                lt_override: h.lt_override,
                rt_override: h.rt_override,
                seat: h.seat,
            }
        }

        fn pad(&mut self, slot: usize) -> Option<PadState> {
            self.0.lock().unwrap().pads[slot]
        }
        fn keys(&mut self) -> Vec<KeyState> {
            self.0.lock().unwrap().keys.clone()
        }
        fn rumble(&mut self, slot: usize, low: u16, high: u16) {
            self.0.lock().unwrap().rumble.push((slot, low, high));
        }
    }

    fn fake() -> (&'static Hub, Arc<Mutex<FakeHost>>) {
        fake_with(false)
    }

    fn fake_with(one_pad: bool) -> (&'static Hub, Arc<Mutex<FakeHost>>) {
        fake_hub(one_pad, false)
    }

    /// A hub as with `VICTORY_NATIVE_MOUSE=1`.
    fn fake_native(one_pad: bool) -> (&'static Hub, Arc<Mutex<FakeHost>>) {
        fake_hub(one_pad, true)
    }

    fn fake_hub(one_pad: bool, native: bool) -> (&'static Hub, Arc<Mutex<FakeHost>>) {
        let host = Arc::new(Mutex::new(FakeHost::default()));
        let hub = Hub::new(Box::new(Fake(Arc::clone(&host))), one_pad, native);
        hub.poll();
        (hub, host)
    }

    fn key(virtual_key: u8) -> KeyState {
        KeyState {
            scan_code: letter_position(virtual_key).unwrap_or(u32::from(virtual_key) + 0x100),
            virtual_key,
            ..Default::default()
        }
    }

    fn slot<F: Copy, T>(object: *const T, offset: usize) -> F {
        // SAFETY: our objects start with their table, which has the slot.
        let f = unsafe { *(*(object as *const *const *const ())).add(offset / 8) };
        // SAFETY: the caller names the slot's signature.
        unsafe { std::mem::transmute_copy(&f) }
    }

    /// Device callbacks seen: device index, current and previous status.
    type Log = Mutex<Vec<(usize, u32, u32)>>;

    extern "system" fn record(
        _token: u64,
        context: *mut c_void,
        device: *const Device,
        _timestamp: u64,
        current: u32,
        previous: u32,
    ) {
        // SAFETY: the test passes its log and one of the hub's devices.
        let (log, index) = unsafe { (&*(context as *const Log), (*device).index) };
        log.lock().unwrap().push((index, current, previous));
    }

    fn register(hub: &Hub, kind: u32, enumeration: u32, log: &Log) -> u64 {
        type Register = extern "system" fn(
            This,
            *const Device,
            u32,
            u32,
            u32,
            *mut c_void,
            Option<DeviceCallback>,
            *mut u64,
        ) -> HRESULT;
        let mut token = 0;
        let context = log as *const Log as *mut c_void;
        let register = slot::<Register, _>(&hub.object, 0x48);
        let hr = register(
            &hub.object,
            std::ptr::null(),
            kind,
            1,
            enumeration,
            context,
            Some(record),
            &mut token,
        );
        assert_eq!(hr, S_OK);
        assert_ne!(token, 0);
        token
    }

    fn result(hr: HRESULT, out: *const c_void) -> Result<*const Reading, HRESULT> {
        if hr == S_OK {
            Ok(out.cast())
        } else {
            assert!(out.is_null());
            Err(hr)
        }
    }

    fn current(hub: &Hub, kind: u32, device: usize) -> Result<*const Reading, HRESULT> {
        type Current = extern "system" fn(This, u32, *const Device, Out) -> HRESULT;
        let mut out = std::ptr::null();
        let hr = slot::<Current, _>(&hub.object, 0x20)(
            &hub.object,
            kind,
            &hub.devices[device],
            &mut out,
        );
        result(hr, out)
    }

    fn walk(hub: &Hub, offset: usize, from: *const Reading) -> Result<*const Reading, HRESULT> {
        type Walk = extern "system" fn(This, *const Reading, u32, *const Device, Out) -> HRESULT;
        let mut out = std::ptr::null();
        let device = reading(from).device;
        let hr =
            slot::<Walk, _>(&hub.object, offset)(&hub.object, from, GAMEPAD_KIND, device, &mut out);
        result(hr, out)
    }

    fn pad(reading: *const Reading) -> PadState {
        let mut state = PadState::default();
        let get =
            slot::<extern "system" fn(*const Reading, *mut PadState) -> bool, _>(reading, 0xb0);
        assert!(get(reading, &mut state));
        state
    }

    fn stamp(reading: *const Reading) -> (u64, u64) {
        let time = slot::<extern "system" fn(*const Reading) -> u64, _>(reading, 0x28);
        let sequence = slot::<extern "system" fn(*const Reading, u32) -> u64, _>(reading, 0x20);
        (time(reading), sequence(reading, GAMEPAD_KIND))
    }

    fn release(reading: *const Reading) {
        slot::<extern "system" fn(*const Reading) -> u32, _>(reading, 0x10)(reading);
    }

    #[test]
    fn ordinal_one_resolves_to_create() {
        let r = HleResolver::new(HostPolicy::none());
        assert_eq!(
            r.classify("GameInput.dll", &ImportSymbol::Ordinal(1)),
            Some(Provenance::Hle)
        );
        assert_eq!(r.classify("GameInput.dll", &ImportSymbol::Ordinal(2)), None);
    }

    #[test]
    fn mouse_readings_connect_and_disconnect_in_both_pad_modes() {
        for one_pad in [false, true] {
            let (hub, host) = fake_with(one_pad);
            let log = Log::default();
            register(hub, MOUSE_KIND, 2, &log);
            assert!(log.lock().unwrap().is_empty());
            let sample = MouseState { position_x: 30, position_y: -12, buttons: 1, ..Default::default() };
            host.lock().unwrap().mouse = Some(sample);
            hub.poll();
            let r = current(hub, MOUSE_KIND, MOUSE).unwrap();
            let mut got = MouseState::default();
            let get = slot::<extern "system" fn(*const Reading, *mut MouseState) -> bool, _>(r, 0x80);
            assert!(get(r, &mut got));
            assert_eq!(got, sample);
            assert!(!get(r, std::ptr::null_mut()));
            release(r);
            host.lock().unwrap().mouse = None;
            hub.poll();
            assert_eq!(current(hub, MOUSE_KIND, MOUSE), Err(DEVICE_DISCONNECTED));
            assert_eq!(*log.lock().unwrap(), [(MOUSE, STATUS_CONNECTED, 0), (MOUSE, 0, STATUS_CONNECTED)]);
        }
    }

    #[test]
    fn mouse_motion_and_buttons_are_suppressed_while_settings_menu_is_open() {
        let mut mouse = MouseState::default();
        let active = apply_mouse_sample(&mut mouse, (12, -5), 0b11, false);
        assert_eq!(active, MouseState { position_x: 12, position_y: -5, buttons: 0b11, ..Default::default() });

        // Opening the F1 menu drops motion deltas and clears buttons while keeping position.
        let paused = apply_mouse_sample(&mut mouse, (40, 25), 0b01, true);
        assert_eq!(paused, MouseState { position_x: 12, position_y: -5, buttons: 0, ..Default::default() });

        // Closing the F1 menu resumes cleanly from the preserved position with no jump.
        let resumed = apply_mouse_sample(&mut mouse, (3, 4), 0b10, false);
        assert_eq!(resumed, MouseState { position_x: 15, position_y: -1, buttons: 0b10, ..Default::default() });
    }

    fn mouse_at(x: i64, y: i64) -> MouseState {
        MouseState { position_x: x, position_y: y, ..Default::default() }
    }

    /// A slow hand holds the stick as far as its speed is of `speed`, past
    /// the dead zone as soon as it moves, and the stick is at rest again
    /// soon after the pointer is.
    #[test]
    fn the_captured_mouse_is_the_right_stick() {
        let look = Look { speed: 2000.0, dead_zone: 0.25, curve: 1.0, vertical: 1.0, bank: 0.5 };
        let mut m = MouseLook::default();
        assert_eq!(m.pad(&look, Some(&mouse_at(0, 0)), 0), PadState::default());
        // 8 pixels every 8 ms to the right: 1,000 pixels a second, half the way past the dead zone.
        let mut pad = PadState::default();
        for i in 1..=60 {
            pad = m.pad(&look, Some(&mouse_at(8 * i, 0)), 8_000 * i as u64);
        }
        assert!((pad.right_x - 0.625).abs() < 0.005 && pad.right_y == 0.0, "{pad:?}");
        assert_eq!((pad.buttons, pad.left_trigger, pad.right_trigger, pad.left_x, pad.left_y), (0, 0.0, 0.0, 0.0, 0.0));
        // The first step is past the dead zone at once, and not a jump to the whole stick.
        let mut first = MouseLook::default();
        first.pad(&look, Some(&mouse_at(0, 0)), 0);
        let step = first.pad(&look, Some(&mouse_at(8, 0)), 8_000);
        assert!(step.right_x > 0.25 && step.right_x < 0.4, "{step:?}");
        // The pointer stands still: the stick falls back and is at rest within half a second.
        for i in 61..=120 {
            pad = m.pad(&look, Some(&mouse_at(480, 0)), 8_000 * i as u64);
        }
        assert_eq!(pad, PadState::default());
        // No mouse (not captured, or the window not in front): nothing, and nothing kept.
        m.pad(&look, Some(&mouse_at(880, 0)), 8_000 * 121);
        assert_eq!(m.pad(&look, None, 8_000 * 122), PadState::default());
        assert_eq!(m.pad(&look, Some(&mouse_at(9_000, 0)), 8_000 * 123), PadState::default());
    }

    /// What a fast hand asks beyond the whole stick is turned after it: the
    /// stick's pushes add up to the pointer's way, up to the bank.
    #[test]
    fn a_fast_hand_is_turned_after_and_not_lost() {
        let look = Look { speed: 2000.0, dead_zone: 0.25, curve: 1.0, vertical: 1.0, bank: 0.5 };
        // The pixels a pad's stick turns in one 8 ms sample, from its reach.
        let turned = |pad: &PadState| {
            let reach = pad.right_x.hypot(pad.right_y);
            if reach == 0.0 { 0.0 } else { (reach - 0.25) / 0.75 * 2000.0 * 0.008 }
        };
        let mut m = MouseLook::default();
        m.pad(&look, Some(&mouse_at(0, 0)), 0);
        // 600 pixels in 80 ms (7,500 a second, nearly four times the whole stick), then rest.
        let (mut sum, mut full) = (0.0, 0);
        for i in 1..=200_i64 {
            let pad = m.pad(&look, Some(&mouse_at(60 * i.min(10), 0)), 8_000 * i as u64);
            assert!(pad.right_x >= 0.0 && pad.right_x <= 1.0 && pad.right_y == 0.0, "{pad:?}");
            full += i64::from(pad.right_x == 1.0);
            sum += turned(&pad);
        }
        assert!((sum - 600.0).abs() < 2.0, "{sum}");
        // The whole stick for about (600 - 100) / 16 samples, a quarter of a second, and at rest after.
        assert!((28..=36).contains(&full), "{full}");
        assert_eq!(m.pad(&look, Some(&mouse_at(600, 0)), 8_000 * 201), PadState::default());
        // More than the bank holds (half a second of the whole stick: 1,000 pixels) is let go.
        let mut m = MouseLook::default();
        m.pad(&look, Some(&mouse_at(0, 0)), 0);
        let mut sum = turned(&m.pad(&look, Some(&mouse_at(5_000, 0)), 8_000));
        for i in 2..=300 {
            sum += turned(&m.pad(&look, Some(&mouse_at(5_000, 0)), 8_000 * i));
        }
        assert!((sum - 1000.0).abs() < 2.0, "{sum}");
        // With no bank the stick follows the pointer's speed alone: at rest 0.2 s after the same fast move.
        let none = Look { bank: 0.0, ..look };
        let mut m = MouseLook::default();
        m.pad(&none, Some(&mouse_at(0, 0)), 0);
        let mut pad = PadState::default();
        for i in 1..=35_i64 {
            pad = m.pad(&none, Some(&mouse_at(60 * i.min(10), 0)), 8_000 * i as u64);
        }
        assert!(pad.right_x < 0.3, "{pad:?}");
    }

    /// Up on the mouse is up on the stick (the pointer's y grows downwards),
    /// the direction is kept, and the settings turn and scale it.
    #[test]
    fn the_mouse_stick_keeps_the_direction() {
        let look = Look { speed: 1000.0, dead_zone: 0.0, curve: 1.0, vertical: 1.0, bank: 0.5 };
        // 3 left and 4 up every 8 ms, steadily: 625 pixels a second, three parts left to four up.
        let steady = |look: &Look, dx: i64, dy: i64| {
            let mut m = MouseLook::default();
            m.pad(look, Some(&mouse_at(0, 0)), 0);
            let mut pad = PadState::default();
            for i in 1..=80_i64 {
                pad = m.pad(look, Some(&mouse_at(dx * i, dy * i)), 8_000 * i as u64);
            }
            (pad.right_x, pad.right_y)
        };
        let (x, y) = steady(&look, -3, -4);
        assert!((x + 0.375).abs() < 0.005 && (y - 0.5).abs() < 0.005, "{x} {y}");
        let inverted = Look { vertical: -1.0, ..look };
        let (x, y) = steady(&inverted, 0, -4);
        assert!(x == 0.0 && (y + 0.5).abs() < 0.005, "{x} {y}");
        let half = Look { vertical: 0.5, ..look };
        assert!((steady(&half, 0, -4).1 - 0.25).abs() < 0.005);
        // A curve below 1 lifts slow motion, the dead zone is where it starts.
        let curved = Look { curve: 0.5, dead_zone: 0.2, ..look };
        let (x, y) = curved.stick(0.25, 1.0, 0.0);
        assert!((x - (0.2 + 0.8 * 0.5)).abs() < 1e-4 && y == 0.0, "{x} {y}");
    }

    /// Left button: right trigger; right button: left trigger; middle: the
    /// right stick's press.
    #[test]
    fn the_mouse_buttons_are_the_triggers() {
        let mut m = MouseLook::default();
        let held = |buttons| MouseState { buttons, ..Default::default() };
        let pad = m.pad(&Look::DEFAULT, Some(&held(0b001)), 0);
        assert_eq!((pad.right_trigger, pad.left_trigger, pad.buttons), (1.0, 0.0, 0));
        let pad = m.pad(&Look::DEFAULT, Some(&held(0b110)), 8_000);
        assert_eq!((pad.right_trigger, pad.left_trigger, pad.buttons), (0.0, 1.0, RIGHT_STICK));
    }

    /// The mapping is there unless `VICTORY_MOUSE_LOOK=0`, with its numbers
    /// from the environment, kept within sense.
    #[test]
    fn the_mouse_look_settings() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).to_owned())
        };
        assert_eq!(Look::from(env(&[])), Some(Look::DEFAULT));
        assert_eq!(Look::from(env(&[("VICTORY_MOUSE_LOOK", "0")])), None);
        assert_eq!(Look::from(env(&[("VICTORY_MOUSE_LOOK", "1")])), Some(Look::DEFAULT));
        let set = Look::from(env(&[
            ("VICTORY_MOUSE_LOOK_SPEED", "4500"),
            ("VICTORY_MOUSE_LOOK_DEADZONE", "15"),
            ("VICTORY_MOUSE_LOOK_CURVE", "60"),
            ("VICTORY_MOUSE_LOOK_VERTICAL", "-80"),
            ("VICTORY_MOUSE_LOOK_BANK", "250"),
        ]));
        assert_eq!(set, Some(Look { speed: 4500.0, dead_zone: 0.15, curve: 0.6, vertical: -0.8, bank: 0.25 }));
        let wild = Look::from(env(&[("VICTORY_MOUSE_LOOK_SPEED", "1"), ("VICTORY_MOUSE_LOOK_DEADZONE", "x")])).unwrap();
        assert_eq!((wild.speed, wild.dead_zone), (100.0, Look::DEFAULT.dead_zone));
    }

    /// `VICTORY_PAD_KEYS`: a key given a button is that button alone, the
    /// other keys stay what the tables say, `pc` is the PC layout, and the
    /// last word on a key holds.
    #[test]
    fn the_start_can_give_the_stand_in_pad_its_keys() {
        // Keys of a US keyboard: a letter of the pad's places comes with its place.
        let down = |vks: &[u8]| -> Vec<KeyState> {
            vks.iter()
                .map(|&vk| KeyState { virtual_key: vk, scan_code: letter_position(vk).unwrap_or(0), ..Default::default() })
                .collect()
        };
        // Nothing given: as the tables say (C the right trigger, F the left stick's press).
        let pad = fallback_with(&down(b"CFW"), &[]);
        assert_eq!((pad.right_trigger, pad.buttons, pad.left_y), (1.0, LEFT_STICK, 1.0));
        let pc = parse_pad_keys("pc");
        assert_eq!(pc.len(), 9);
        // The PC layout: C looks back and is no trigger, F is Y, Shift runs, Space jumps.
        let pad = fallback_with(&down(&[b'C', b'F', 0xA0, 0x20, b'W']), &pc);
        assert_eq!((pad.right_trigger, pad.left_y), (0.0, 1.0));
        assert_eq!(pad.buttons, RIGHT_STICK | Y | A | X);
        // Keys it does not name stay: Enter is A, E the right bumper, Z the left trigger.
        let pad = fallback_with(&down(&[0x0D, b'E', b'Z']), &pc);
        assert_eq!((pad.buttons, pad.left_trigger), (A | RIGHT_SHOULDER, 1.0));
        // Triggers can be given, a later word replaces an earlier one, nonsense is left out.
        let keys = parse_pad_keys("pc, G=RT ,f=lt, nonsense, Q=, 7=Up, F=Down");
        assert_eq!(keys.iter().filter(|(k, _)| *k == b'F').copied().collect::<Vec<_>>(), [(b'F', PadKey::Button(DOWN))]);
        let pad = fallback_with(&down(b"G7F"), &keys);
        assert_eq!((pad.right_trigger, pad.buttons), (1.0, UP | DOWN));
        assert!(parse_pad_keys("").is_empty());
        // A given letter of the pad's places goes by its place, as the tables' letters do: on an
        // AZERTY keyboard the key at Q's place is marked A, and is the PC layout's Q all the same.
        // A given letter the tables do not know (R) goes by what it is.
        let at = |scan_code, virtual_key| KeyState { scan_code, virtual_key, ..Default::default() };
        assert_eq!(fallback_with(&[at(0x10, b'A')], &pc).buttons, RIGHT_SHOULDER);
        assert_eq!(fallback_with(&[at(0x13, b'R')], &pc).buttons, B);
        // And the tables' letters stay by their place beside the given ones: the key above S walks.
        assert_eq!(fallback_with(&[at(0x11, b'Z')], &pc).left_y, 1.0);
    }

    /// The stand-in pad carries the mouse's stick beside the keyboard's keys.
    #[test]
    fn the_stand_in_pad_takes_the_mouse_and_the_keys() {
        let keys = [KeyState { virtual_key: b'W', scan_code: 0x11, ..Default::default() }];
        let mut m = MouseLook::default();
        let look = Look { speed: 1000.0, dead_zone: 0.0, curve: 1.0, vertical: 1.0, bank: 0.5 };
        m.pad(&look, Some(&mouse_at(0, 0)), 0);
        let mouse = m.pad(&look, Some(&MouseState { buttons: 1, ..mouse_at(25, 0) }), 8_000);
        let pad = merged(fallback_with(&keys, &[]), mouse);
        assert_eq!((pad.left_y, pad.right_trigger), (1.0, 1.0));
        assert!((pad.right_x - 0.5).abs() < 0.01, "{pad:?}");
    }

    #[test]
    fn pads_connect_report_and_disconnect() {
        let (hub, host) = fake();
        let log = Log::default();
        register(hub, GAMEPAD_KIND, 2, &log);
        // Blocking enumeration ran before registration returned: with no
        // host pad the keyboard's stand-in is the only one.
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

        host.lock().unwrap().pads[1] = Some(PadState {
            buttons: A,
            left_x: 0.5,
            ..Default::default()
        });
        hub.poll();
        assert_eq!(
            log.lock().unwrap()[1..],
            [(1, STATUS_CONNECTED, 0), (FALLBACK, 0, STATUS_CONNECTED)]
        );

        let first = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(pad(first).buttons, A);
        assert_eq!(pad(first).left_x, 0.5);
        // No change, no new reading.
        hub.poll();
        let again = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(again, first);
        release(again);

        std::thread::sleep(Duration::from_millis(2));
        host.lock().unwrap().pads[1].as_mut().unwrap().buttons = B;
        hub.poll();
        let second = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(pad(second).buttons, B);
        let (t1, s1) = stamp(first);
        let (t2, s2) = stamp(second);
        assert!(t2 > t1 && s2 == s1 + 1);
        assert!(t2 <= now());

        // The title's edge check: previous of current, and back again.
        assert_eq!(walk(hub, 0x30, second), Ok(first));
        assert_eq!(walk(hub, 0x28, first), Ok(second));
        assert_eq!(walk(hub, 0x28, second), Err(READING_NOT_FOUND));
        assert_eq!(walk(hub, 0x30, first), Err(READING_NOT_FOUND));
        for r in [first, first, second, second] {
            release(r);
        }

        host.lock().unwrap().pads[1] = None;
        hub.poll();
        assert_eq!(
            log.lock().unwrap()[3..],
            [(1, 0, STATUS_CONNECTED), (FALLBACK, STATUS_CONNECTED, 0)]
        );
        assert_eq!(current(hub, GAMEPAD_KIND, 1), Err(DEVICE_DISCONNECTED));
        // The stand-in is back, at rest.
        let rest = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        assert_eq!(pad(rest), PadState::default());
        release(rest);
    }

    #[cfg(windows)]
    #[test]
    fn prompt_art_matches_the_active_input_path() {
        use super::stock_key_prompts_for;
        assert!(stock_key_prompts_for(false, false));
        assert!(stock_key_prompts_for(true, false));
        // Native mouse aiming reads the stand-in pad, whatever the profile.
        assert!(stock_key_prompts_for(true, true));
        // The legacy sampler reads the profile, whose keys may differ.
        assert!(!stock_key_prompts_for(false, true));
    }

    #[cfg(windows)]
    #[test]
    fn prompts_are_key_caps_where_the_start_plays_with_keys_and_mouse() {
        use super::prompt_choice;
        let unasked = || -> bool { panic!("the layout is not read") };
        // A pad player: no layout, no native mouse aiming.
        assert!(prompt_choice("", || false, false, false).is_err());
        assert!(prompt_choice("", || true, false, false).is_ok());
        assert!(prompt_choice("", unasked, true, false).is_ok());
        // Native mouse aiming reads the stand-in pad whatever the profile.
        assert!(prompt_choice("", unasked, true, true).is_ok());
        // The legacy sampler reads the profile, whose keys are not known here.
        assert!(prompt_choice("", unasked, false, true).is_err());
        assert!(prompt_choice("keys", unasked, false, true).is_err());
        // Forced either way.
        assert!(prompt_choice("keys", unasked, false, false).is_ok());
        assert!(prompt_choice("gamepad", unasked, true, false).is_err());
        assert!(prompt_choice("other", unasked, true, false).is_err());
    }

    const RIGHT_STICK_WAYS: [PadControl; 4] = [
        PadControl::RightStickUp,
        PadControl::RightStickDown,
        PadControl::RightStickLeft,
        PadControl::RightStickRight,
    ];

    #[test]
    fn pc_layout_prompts_show_its_keys_and_the_mouse() {
        use super::{VehicleSeat, parse_pad_keys, prompt_inputs};
        use victory_core::pad::{PadControl as C, PadInput as I};
        let pc = parse_pad_keys("pc");

        // Neo's mouse look on the stick, native mouse aiming off.
        let shown = prompt_inputs(&pc, false, true, VehicleSeat::None);

        assert_eq!(shown.get(C::A), Some(I::Key(0xA0)), "left Shift");
        assert_eq!(shown.get(C::X), Some(I::Key(0x20)), "Space");
        // Q (the layout's) and E (the stand-in's) are both RB: the layout's first.
        assert_eq!(shown.get(C::RightShoulder), Some(I::Key(b'Q')));
        for way in RIGHT_STICK_WAYS {
            assert_eq!(shown.get(way), Some(I::MouseMove), "{way:?}");
        }
        assert_eq!(shown.get(C::Y), Some(I::Key(b'F')));
        assert_eq!(shown.get(C::B), Some(I::Key(b'R')));
        assert_eq!(shown.get(C::LeftShoulder), Some(I::Key(0x09)), "Tab");
        assert_eq!(shown.get(C::LeftStick), Some(I::Key(0xA2)), "left Ctrl");
        assert_eq!(shown.get(C::RightStick), Some(I::Key(b'C')));
        assert_eq!(shown.get(C::View), Some(I::Key(b'V')));
        assert_eq!(shown.get(C::Menu), Some(I::Key(0x1B)), "Esc");
        assert_eq!(shown.get(C::RightTrigger), Some(I::MouseLeft));
        assert_eq!(shown.get(C::LeftTrigger), Some(I::MouseRight));
        assert_eq!(shown.get(C::LeftStickUp), Some(I::Key(b'W')));
        assert_eq!(shown.get(C::LeftStickLeft), Some(I::Key(b'A')));
        assert_eq!(shown.get(C::Up), Some(I::Key(0x26)), "up arrow");

        // Without the mouse the right stick is the stand-in's letters and
        // the triggers its keys.
        let keys_only = prompt_inputs(&pc, false, false, VehicleSeat::None);
        assert_eq!(keys_only.get(C::RightStickUp), Some(I::Key(b'I')));
        assert_eq!(keys_only.get(C::LeftTrigger), Some(I::Key(b'Z')));
        // C is R3 in the layout: the right trigger has no key left.
        assert_eq!(keys_only.get(C::RightTrigger), None);
    }

    #[test]
    fn the_drivers_seat_with_native_mouse_shows_w_and_s_on_the_triggers() {
        use super::{VehicleSeat, parse_pad_keys, prompt_inputs};
        use victory_core::pad::{PadControl as C, PadInput as I};

        for given in [Vec::new(), parse_pad_keys("pc")] {
            let shown = prompt_inputs(&given, true, true, VehicleSeat::Driver);

            assert_eq!(shown.get(C::RightTrigger), Some(I::Key(b'W')), "{given:?}");
            assert_eq!(shown.get(C::LeftTrigger), Some(I::Key(b'S')), "{given:?}");
            assert_eq!(shown.get(C::LeftStickUp), Some(I::Key(0xA0)), "{given:?}");
            assert_eq!(shown.get(C::LeftStickDown), Some(I::Key(0xA2)), "{given:?}");
            assert_eq!(shown.get(C::LeftStickLeft), Some(I::Key(b'A')), "{given:?}");
            for way in RIGHT_STICK_WAYS {
                assert_eq!(shown.get(way), Some(I::MouseMove), "{way:?}");
            }
        }
        let stock = prompt_inputs(&[], true, true, VehicleSeat::Driver);
        // The mouse buttons are the bumpers in the driver's seat.
        assert_eq!(stock.get(C::RightShoulder), Some(I::MouseLeft));
        assert_eq!(stock.get(C::LeftShoulder), Some(I::MouseRight));

        let pc = prompt_inputs(&parse_pad_keys("pc"), true, true, VehicleSeat::Driver);
        assert_eq!(pc.get(C::RightShoulder), Some(I::Key(b'Q')));
        // Left Shift tips the vehicle there: A is the stand-in's Enter.
        assert_eq!(pc.get(C::A), Some(I::Key(0x0D)));
        // Left Ctrl tips it too, and F is Y: nothing presses the left stick.
        assert_eq!(pc.get(C::LeftStick), None);
    }

    #[test]
    fn native_mouse_aiming_on_foot_shows_the_shooter_keys_and_the_mouse() {
        use super::{VehicleSeat, prompt_inputs};
        use victory_core::pad::{PadControl as C, PadInput as I};

        let shown = prompt_inputs(&[], true, true, VehicleSeat::None);

        assert_eq!(shown.get(C::A), Some(I::Key(0x20)), "Space");
        assert_eq!(shown.get(C::B), Some(I::Key(b'R')));
        assert_eq!(shown.get(C::LeftStick), Some(I::Key(0xA0)), "left Shift");
        assert_eq!(shown.get(C::RightStick), Some(I::MouseMiddle));
        assert_eq!(shown.get(C::RightTrigger), Some(I::MouseLeft));
        assert_eq!(shown.get(C::LeftTrigger), Some(I::MouseRight));
        assert_eq!(shown.get(C::RightShoulder), Some(I::Key(b'E')));
        assert_eq!(shown.get(C::LeftStickUp), Some(I::Key(b'W')));
    }

    #[test]
    fn the_stand_in_pad_alone_shows_its_own_keys() {
        use super::{VehicleSeat, prompt_inputs};
        use victory_core::pad::PadInputs;

        assert_eq!(prompt_inputs(&[], false, false, VehicleSeat::None), PadInputs::stock());
    }

    #[test]
    fn keys_feed_the_keyboard_and_the_stand_in_pad() {
        let (hub, host) = fake();
        let log = Log::default();
        register(hub, KEYBOARD_KIND, 2, &log);
        assert_eq!(*log.lock().unwrap(), [(KEYBOARD, STATUS_CONNECTED, 0)]);

        let keys = vec![key(b'W'), key(0x0D), key(b'L'), key(b'C')];
        host.lock().unwrap().keys = keys.clone();
        hub.poll();
        let r = current(hub, KEYBOARD_KIND, KEYBOARD).unwrap();
        let count = slot::<extern "system" fn(*const Reading) -> u32, _>(r, 0x70);
        let state =
            slot::<extern "system" fn(*const Reading, u32, *mut KeyState) -> u32, _>(r, 0x78);
        assert_eq!(count(r), 4);
        let mut got = [KeyState::default(); 8];
        assert_eq!(state(r, 8, got.as_mut_ptr()), 4);
        assert_eq!(got[..4], keys[..]);
        release(r);

        let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        assert_eq!(
            pad(r),
            PadState {
                buttons: A,
                left_y: 1.0,
                right_x: 1.0,
                right_trigger: 1.0,
                ..Default::default()
            }
        );
        release(r);
        // A keyboard reading is no gamepad reading.
        assert_eq!(current(hub, GAMEPAD_KIND, KEYBOARD), Err(READING_NOT_FOUND));
    }

    #[test]
    fn the_stand_in_pad_reads_letters_by_their_place() {
        // An AZERTY keyboard: the key above S is marked Z, the one left of S is Q.
        let at = |scan_code, virtual_key| KeyState { scan_code, virtual_key, ..Default::default() };
        let pad = fallback(&[at(0x11, b'Z'), at(0x1E, b'Q')]);
        assert_eq!((pad.left_x, pad.left_y, pad.left_trigger), (-1.0, 1.0, 0.0));
        // Its key marked W is in the bottom row, where the left trigger is; the one marked A is
        // the left shoulder's.
        let pad = fallback(&[at(0x2C, b'W'), at(0x10, b'A')]);
        assert_eq!((pad.left_x, pad.left_y, pad.left_trigger), (0.0, 0.0, 1.0));
        assert_eq!(pad.buttons, LEFT_SHOULDER);
        // A letter in none of the pad's places presses nothing (Dvorak's S, right of L).
        assert_eq!(fallback(&[at(0x27, b'S')]), PadState::default());
        // Keys that are no letters are the same on every layout.
        assert_eq!(fallback(&[at(0x1C, 0x0D)]).buttons, A);
    }

    #[test]
    fn a_host_pad_feeds_the_one_pad_which_never_goes() {
        let (hub, host) = fake_with(true);
        let log = Log::default();
        register(hub, GAMEPAD_KIND, 2, &log);
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);
        let pad = |hub: &Hub| match &hub.state().slots[FALLBACK].history.back().unwrap().value {
            Value::Pad(p) => *p,
            _ => unreachable!(),
        };
        host.lock().unwrap().keys = vec![key(b'D')];
        hub.poll();
        assert_eq!(pad(hub).left_x, 1.0);
        // A pad is switched on, in any slot: its input arrives, beside the
        // keyboard's, and no device comes or goes.
        host.lock().unwrap().pads[2] = Some(PadState { buttons: A, left_y: -0.5, ..Default::default() });
        hub.poll();
        let p = pad(hub);
        assert_eq!((p.buttons, p.left_x, p.left_y), (A, 1.0, -0.5));
        let device: *const Device = &hub.devices[FALLBACK];
        set_rumble(device, &[1.0, 0.0, 0.0, 0.0]);
        assert_eq!(host.lock().unwrap().rumble, [(2, u16::MAX, 0)]);
        // And off again.
        host.lock().unwrap().pads[2] = None;
        host.lock().unwrap().keys.clear();
        hub.poll();
        assert_eq!(pad(hub), PadState::default());
        assert_eq!(log.lock().unwrap().len(), 1);
        assert!(!hub.state().slots[2].connected);
    }

    #[test]
    fn async_enumeration_waits_for_the_poll_and_unregistering_stops_callbacks() {
        let (hub, host) = fake();
        let log = Log::default();
        let token = register(hub, GAMEPAD_KIND, ASYNC_ENUMERATION, &log);
        assert!(log.lock().unwrap().is_empty());
        hub.poll();
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

        let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
        assert!(unregister(&hub.object, token, 5000));
        host.lock().unwrap().pads[0] = Some(PadState::default());
        hub.poll();
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[test]
    fn unregistering_waits_for_a_running_callback() {
        use std::sync::atomic::AtomicBool;
        static INSIDE: AtomicBool = AtomicBool::new(false);
        static LEAVE: AtomicBool = AtomicBool::new(false);
        static FROM_INSIDE: AtomicU32 = AtomicU32::new(0);
        extern "system" fn slow(
            token: u64,
            context: *mut c_void,
            _: *const Device,
            _: u64,
            _: u32,
            _: u32,
        ) {
            // From inside its own callback, unregistering fails at once.
            let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(context, 0x68);
            if !unregister(context.cast(), token, 0) {
                FROM_INSIDE.fetch_add(1, Ordering::SeqCst);
            }
            INSIDE.store(true, Ordering::SeqCst);
            while !LEAVE.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let (hub, host) = fake();
        type Register = extern "system" fn(
            This,
            *const Device,
            u32,
            u32,
            u32,
            *mut c_void,
            Option<DeviceCallback>,
            *mut u64,
        ) -> HRESULT;
        let register = slot::<Register, _>(&hub.object, 0x48);
        let mut token = 0;
        let context = (&raw const hub.object).cast_mut().cast();
        assert_eq!(
            register(&hub.object, std::ptr::null(), GAMEPAD_KIND, 1, 0, context, Some(slow), &mut token),
            S_OK
        );
        host.lock().unwrap().pads[1] = Some(PadState::default());
        let poller = std::thread::spawn(|| hub.poll());
        while !INSIDE.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
        assert!(!unregister(&hub.object, token, 5000), "times out while it runs");
        let leave = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            LEAVE.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        assert!(unregister(&hub.object, token, u64::MAX), "waits for it");
        assert!(start.elapsed() >= Duration::from_millis(40));
        assert_eq!(FROM_INSIDE.load(Ordering::SeqCst), 1);
        poller.join().unwrap();
        leave.join().unwrap();
    }

    #[test]
    fn devices_are_found_by_id_and_rumble_reaches_the_host() {
        let (hub, host) = fake();
        host.lock().unwrap().pads[2] = Some(PadState::default());
        hub.poll();
        let device = &hub.devices[2] as *const Device;
        let info = slot::<extern "system" fn(*const Device) -> *const u8, _>(device, 0x18);
        // SAFETY: the info has the id at +0x20.
        let id = unsafe { *(info(device).add(0x20) as *const [u8; 32]) };
        assert_ne!(id, [0; 32]);

        type Find = extern "system" fn(This, *const [u8; 32], Out) -> HRESULT;
        let find = slot::<Find, _>(&hub.object, 0x80);
        let mut out = std::ptr::null();
        assert_eq!(find(&hub.object, &id, &mut out), S_OK);
        assert_eq!(out, device.cast());
        assert_eq!(find(&hub.object, &[1; 32], &mut out), DEVICE_NOT_FOUND);
        assert!(out.is_null());

        type Rumble = extern "system" fn(*const Device, *const [f32; 4]);
        let rumble = slot::<Rumble, _>(device, 0x50);
        rumble(device, &[0.5, 1.0, 1.0, 1.0]);
        rumble(&hub.devices[FALLBACK], &[1.0; 4]);
        rumble(device, std::ptr::null());
        assert_eq!(host.lock().unwrap().rumble, [(2, 32767, 65535), (2, 0, 0)]);
    }

    #[test]
    fn shooter_keys_and_overlay_merge_into_pads() {
        let (hub, host) = fake_native(true);
        host.lock().unwrap().keys = vec![key(0x20), key(b'R'), key(0xA0), key(0xA2)];
        host.lock().unwrap().overlay = PadState {
            buttons: RIGHT_STICK,
            left_trigger: 1.0,
            right_trigger: 1.0,
            ..Default::default()
        };
        hub.poll();
        let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        assert_eq!(
            pad(r),
            PadState {
                buttons: A | B | LEFT_STICK | RIGHT_STICK,
                left_trigger: 1.0,
                right_trigger: 1.0,
                ..Default::default()
            }
        );
        release(r);

        // Multi-pad mode also merges overlay onto the active first pad.
        let (hub2, host2) = fake_with(false);
        host2.lock().unwrap().pads[1] = Some(PadState {
            buttons: X,
            ..Default::default()
        });
        host2.lock().unwrap().overlay = PadState {
            right_trigger: 1.0,
            ..Default::default()
        };
        hub2.poll();
        let r2 = current(hub2, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(pad(r2).buttons, X);
        assert_eq!(pad(r2).right_trigger, 1.0);
        release(r2);
    }

    #[test]
    fn mouse_delta_shares_across_blending_cameras_in_same_tick() {
        CAPTURED.store(false, Ordering::SeqCst);
        RAW_DX.store(12, Ordering::SeqCst);
        RAW_DY.store(-7, Ordering::SeqCst);
        assert_eq!(take_mouse_delta_at(0x1000, 10_000), (0, 0));

        CAPTURED.store(true, Ordering::SeqCst);
        RAW_DX.store(24, Ordering::SeqCst);
        RAW_DY.store(-9, Ordering::SeqCst);
        assert_eq!(take_mouse_delta_at(0x1000, 20_000), (24, -9));
        // Second camera blending in the same tick gets the same delta.
        assert_eq!(take_mouse_delta_at(0x2000, 20_500), (24, -9));
        // Next frame for camera 1 consumes fresh delta (now 0).
        assert_eq!(take_mouse_delta_at(0x1000, 36_000), (0, 0));
        CAPTURED.store(false, Ordering::SeqCst);
    }

    #[test]
    fn menu_and_pause_states_release_and_recapture_mouse() {
        assert!(should_capture_mouse(true, true, true, false));
        assert!(!should_capture_mouse(true, true, true, true));
        assert!(!should_capture_mouse(true, true, false, false));
        assert!(!should_capture_mouse(true, false, true, false));
        assert!(!should_capture_mouse(false, true, true, false));
    }

    #[test]
    fn radial_wheel_cursor_selects_sectors_clamps_and_holds_steady() {
        let mut ws = WheelState::default();
        let ctx = |now_us| WheelStepCtx {
            now_us,
            ..Default::default()
        };
        // Opening frame initializes wheel state and ignores pre-open mouse deltas.
        assert_eq!(
            step_radial_wheel(&mut ws, true, 120, -80, 0.008, ctx(1_000)),
            RadialWheelOut::default()
        );
        assert!(ws.active && ws.cursor_initialized);

        // Small tremor inside deadzone stays neutral.
        assert_eq!(
            step_radial_wheel(&mut ws, true, 10, 0, 0.008, ctx(17_000)),
            RadialWheelOut::default()
        );

        // Moving right deflects to >= 0.90 on right_x.
        let out = step_radial_wheel(&mut ws, true, 80, 0, 0.008, ctx(33_000));
        assert!(
            out.right_x >= 0.90
                && out.right_y.abs() < 1e-5
                && out.lt_override.is_none()
                && out.rt_override.is_none(),
            "got {out:?}"
        );

        // Holding mouse still preserves the selected sector.
        let held = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(49_000));
        assert_eq!(held, out);

        // Overshooting far right clamps to unit disk so moving up-left switches without wind-up lag.
        let _ = step_radial_wheel(&mut ws, true, 500, 0, 0.008, ctx(65_000));
        assert!((ws.cx - 1.0).abs() < 1e-5);
        let up_left = step_radial_wheel(&mut ws, true, -160, -160, 0.008, ctx(81_000));
        assert!(
            up_left.right_x < 0.0 && up_left.right_y > 0.7,
            "expected upper-left switch, got {up_left:?}"
        );

        // Closing resets state completely.
        assert_eq!(
            step_radial_wheel(&mut ws, false, 50, 50, 0.008, ctx(97_000)),
            RadialWheelOut::default()
        );
        assert!(!ws.active && !ws.cursor_initialized && ws.cx == 0.0 && ws.cy == 0.0);
    }

    #[test]
    fn radial_wheel_scroll_down_pulses_rt_and_up_pulses_lt_with_invert() {
        let mut ws = WheelState::default();
        let ctx = |now_us| WheelStepCtx {
            now_us,
            ..Default::default()
        };
        let _ = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(10_000));

        // Scroll down (delta < 0) -> RT (1.0), then Gap (0.0), then Idle (None).
        queue_wheel_scroll(&mut ws, -120, false);
        let p1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(20_000));
        assert_eq!((p1.lt_override, p1.rt_override), (None, Some(1.0)));
        assert_eq!(
            step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(50_000)).rt_override,
            Some(1.0)
        );
        // After >= 45ms -> Gap(0.0)
        assert_eq!(
            step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(70_000)).rt_override,
            Some(0.0)
        );
        // After >= 45ms gap -> Idle(None)
        let idle = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(120_000));
        assert_eq!((idle.lt_override, idle.rt_override), (None, None));

        // Scroll up (delta > 0) -> LT (1.0), invertible with invert=true -> RT (1.0).
        queue_wheel_scroll(&mut ws, 120, false);
        let up = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(130_000));
        assert_eq!((up.lt_override, up.rt_override), (Some(1.0), None));
        assert_eq!(
            step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(180_000)).lt_override,
            Some(0.0)
        );
        assert_eq!(
            step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(230_000)).lt_override,
            None
        );

        queue_wheel_scroll(&mut ws, -120, true);
        let inv = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx(240_000));
        assert_eq!((inv.lt_override, inv.rt_override), (Some(1.0), None));
    }

    #[test]
    fn radial_wheel_scroll_inserts_pre_release_when_trigger_held_by_throttle() {
        let mut ws = WheelState::default();
        let ctx_held = |now_us, engine_time_ms, pad_delivered_ts| WheelStepCtx {
            now_us,
            engine_time_ms: Some(engine_time_ms),
            pad_delivered_ts,
            base_lt: 0.0,
            base_rt: 1.0, // e.g. W held while driving
        };
        // Idle while W is held: no trigger override, throttle stays untouched.
        let idle = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(10_000, 100, 10_000));
        assert_eq!((idle.lt_override, idle.rt_override), (None, None));

        // Scroll down 2 notches while W is still held: PreRelease(0.0) -> Pulse(1.0) -> Gap(0.0) -> Pulse(1.0) -> Gap(0.0) -> Idle(None).
        queue_wheel_scroll(&mut ws, -240, false);
        let pre = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(20_000, 100, 10_000));
        assert_eq!(pre.rt_override, Some(0.0));
        // Still holding PreRelease until game both reads it and steps sim frame.
        let pre_wait = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(28_000, 100, 20_000));
        assert_eq!(pre_wait.rt_override, Some(0.0));

        // Game read PreRelease (ts=20_000) and sim frame advanced (100 -> 116): Pulse(1.0) begins.
        let pulse1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(36_000, 116, 20_000));
        assert_eq!(pulse1.rt_override, Some(1.0));
        // Before 45ms, even with sim advance + delivery, Pulse holds 1.0.
        let pulse1_early = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(60_000, 133, 36_000));
        assert_eq!(pulse1_early.rt_override, Some(1.0));
        // At 15 FPS (>= 45ms elapsed, e.g. 85ms, but sim frame still 116 or not delivered yet): Pulse STILL holds!
        let pulse1_slow = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(85_000, 116, 36_000));
        assert_eq!(pulse1_slow.rt_override, Some(1.0));
        // Once >= 45ms AND sim frame advanced AND delivered: Gap(0.0).
        let gap1 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(90_000, 166, 36_000));
        assert_eq!(gap1.rt_override, Some(0.0));

        // Second notch skips PreRelease because Gap already held RT at 0.0.
        let pulse2 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(140_000, 216, 90_000));
        assert_eq!(pulse2.rt_override, Some(1.0));
        let gap2 = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(190_000, 266, 140_000));
        assert_eq!(gap2.rt_override, Some(0.0));
        let done = step_radial_wheel(&mut ws, true, 0, 0, 0.008, ctx_held(240_000, 316, 190_000));
        assert_eq!(done.rt_override, None);
    }

    #[test]
    fn radial_wheel_scroll_before_first_poll_does_not_pollute_cursor() {
        // Simulates `on_mouse_wheel` firing before first `step_radial_wheel` poll.
        let mut ws = WheelState {
            active: true,
            ..Default::default()
        };
        queue_wheel_scroll(&mut ws, -120, false);

        // Pre-open camera deltas (500, -300) must be discarded while queued scroll still pulses RT.
        let first = step_radial_wheel(
            &mut ws,
            true,
            500,
            -300,
            0.008,
            WheelStepCtx {
                now_us: 10_000,
                ..Default::default()
            },
        );
        assert_eq!(first.right_x, 0.0);
        assert_eq!(first.right_y, 0.0);
        assert_eq!(first.rt_override, Some(1.0));
        assert_eq!((ws.cx, ws.cy), (0.0, 0.0));
        assert!(ws.cursor_initialized);
    }

    #[test]
    fn driver_vs_passenger_seat_remaps_throttle_pitch_and_mouse_buttons() {
        let keys = vec![key(b'W'), key(b'F'), key(0x20), key(0xA0), key(0xA2)];
        // On foot / passenger: W drives left_y, LShift/LCtrl press L3/R3.
        let on_foot = fallback_for_seat(&keys, VehicleSeat::None, true);
        assert_eq!(on_foot.left_y, 1.0);
        assert_eq!(on_foot.right_trigger, 0.0);
        assert_eq!(on_foot.buttons, A | LEFT_STICK | RIGHT_STICK);

        let passenger = fallback_for_seat(&keys, VehicleSeat::Passenger, true);
        assert_eq!(passenger, on_foot);

        // Driver: W/S -> RT/LT, disconnected from left_y; LShift/LCtrl -> left_y (+1/-1) with L3/R3 suppressed; F -> L3 horn kept.
        let driver = fallback_for_seat(&[key(b'W'), key(b'F'), key(0x20)], VehicleSeat::Driver, true);
        assert_eq!(driver.right_trigger, 1.0);
        assert_eq!(driver.left_trigger, 0.0);
        assert_eq!(driver.left_y, 0.0);
        assert_eq!(driver.buttons, A | LEFT_STICK);

        let driver_brake = fallback_for_seat(&[key(b'S'), key(0xA2)], VehicleSeat::Driver, true);
        assert_eq!(driver_brake.left_trigger, 1.0);
        assert_eq!(driver_brake.left_y, -1.0);
        assert_eq!(driver_brake.buttons, 0); // LCtrl -> R3 suppressed

        let driver_pitch = fallback_for_seat(&[key(0xA0), key(0xA1), key(0xA3)], VehicleSeat::Driver, true);
        assert_eq!(driver_pitch.left_y, 1.0);
        assert_eq!(driver_pitch.buttons, 0); // LShift/RShift -> L3 & RCtrl -> R3 suppressed

        // Driver mouse buttons when wheel closed: RMB -> LB, LMB -> RB, MMB -> R3.
        assert_eq!(
            overlay_mouse_mapping(VehicleSeat::Driver, false, true, true, true),
            (LEFT_SHOULDER | RIGHT_SHOULDER | RIGHT_STICK, 0.0, 0.0)
        );
        // Driver mouse buttons when wheel open: LB/RB and LT/RT stay unmapped.
        assert_eq!(
            overlay_mouse_mapping(VehicleSeat::Driver, true, true, true, false),
            (0, 0.0, 0.0)
        );
        // Passenger / None / AircraftPilot keep RMB -> LT, LMB -> RT.
        assert_eq!(
            overlay_mouse_mapping(VehicleSeat::Passenger, false, true, true, false),
            (0, 1.0, 1.0)
        );
        assert_eq!(
            overlay_mouse_mapping(VehicleSeat::None, false, true, false, true),
            (RIGHT_STICK, 0.0, 1.0)
        );
        assert_eq!(
            overlay_mouse_mapping(VehicleSeat::AircraftPilot, false, true, true, true),
            (RIGHT_STICK, 1.0, 1.0)
        );

        // AircraftPilot keeps stock VIctory flight mapping: W/S -> left_y pitch, Z/C -> LT/RT, Shift/Ctrl -> L3/R3.
        let pilot = fallback_for_seat(&keys, VehicleSeat::AircraftPilot, true);
        assert_eq!(pilot, on_foot);
        let pilot_pitch_down = fallback_for_seat(
            &[key(b'S'), key(b'Z'), key(b'C')],
            VehicleSeat::AircraftPilot,
            true,
        );
        assert_eq!(pilot_pitch_down.left_y, -1.0);
        assert_eq!(pilot_pitch_down.left_trigger, 1.0);
        assert_eq!(pilot_pitch_down.right_trigger, 1.0);
    }

    #[test]
    fn state_poll_applies_trigger_overrides_over_held_throttle() {
        let (hub, host) = fake_with(true);
        {
            let mut h = host.lock().unwrap();
            h.seat = VehicleSeat::Driver;
            h.keys = vec![key(b'W')];
            h.rt_override = Some(0.0);
            h.lt_override = Some(1.0);
        }
        hub.poll();
        let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        let p = pad(r);
        assert_eq!(p.right_trigger, 0.0);
        assert_eq!(p.left_trigger, 1.0);
        assert_eq!(p.left_y, 0.0);
        release(r);
    }

    #[test]
    fn effective_base_triggers_matches_one_pad_and_multi_pad_poll_rules() {
        let keys = vec![key(b'W')];
        let pad0 = PadState::default();
        let pads_with_real = [Some(pad0), None, None, None];
        let no_pads = [None, None, None, None];

        // one_pad=true merges keyboard driver W -> rt=1.0 even with a real pad idle.
        assert_eq!(
            effective_base_triggers(true, &pads_with_real, &keys, VehicleSeat::Driver, 0.0, 0.0),
            (0.0, 1.0)
        );
        // one_pad=false with a real pad uses the real pad (0.0), avoiding false PreRelease stalls.
        assert_eq!(
            effective_base_triggers(false, &pads_with_real, &keys, VehicleSeat::Driver, 0.0, 0.0),
            (0.0, 0.0)
        );
        // one_pad=false with no real pad uses fallback_for_seat (W -> rt=1.0).
        assert_eq!(
            effective_base_triggers(false, &no_pads, &keys, VehicleSeat::Driver, 0.0, 0.0),
            (0.0, 1.0)
        );
    }

    /// `VICTORY_NATIVE_MOUSE`: on with `1` alone.
    #[test]
    fn native_mouse_aiming_is_off_unless_asked() {
        use std::ffi::OsStr;
        assert!(!native_switch(None));
        for off in ["", "0", "true", "on", " 1"] {
            assert!(!native_switch(Some(OsStr::new(off))), "{off:?}");
        }
        assert!(native_switch(Some(OsStr::new("1"))));
        assert_eq!(native_mouse_enabled(), native_switch(std::env::var_os("VICTORY_NATIVE_MOUSE").as_deref()));
    }

    /// The switch unset: Neo's mouse look turns the stand-in pad's right
    /// stick and the keys are Neo's tables; on: the stick is left to the
    /// camera hook (no second turn) and upstream's shooter keys are there.
    #[test]
    fn unset_native_mouse_keeps_neos_mouse_look_and_keys() {
        assert!(look().is_some(), "these tests run without VICTORY_MOUSE_LOOK=0");
        let stick = |hub: &'static Hub, host: &Arc<Mutex<FakeHost>>| {
            host.lock().unwrap().mouse = Some(mouse_at(0, 0));
            hub.poll();
            {
                let mut h = host.lock().unwrap();
                h.mouse = Some(mouse_at(40, 0));
                h.keys = vec![key(0x20)];
            }
            hub.poll();
            let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
            let p = pad(r);
            release(r);
            p
        };
        let (hub, host) = fake_with(true);
        let neo = stick(hub, &host);
        assert!(neo.right_x > 0.2, "{neo:?}");
        assert_eq!(neo.buttons, 0, "Space is no button of Neo's tables");
        let (hub, host) = fake_native(true);
        let native = stick(hub, &host);
        assert_eq!((native.right_x, native.right_y), (0.0, 0.0), "{native:?}");
        assert_eq!(native.buttons, A);
    }
}
