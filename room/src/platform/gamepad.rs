//! Gamepad input (ROG Ally / Ally X, Steam Deck, Xbox-style pads) through `gilrs`.
//!
//! The pad is turned into the same inputs the keyboard and mouse produce, so the engine needs
//! no changes: buttons push Doom key events onto [`KEY_QUEUE`] (using the live `m_controls`
//! bindings, so `[input]` rebinds move the pad buttons with them), the triggers and the ADS /
//! melee mouse bindings go through [`MOUSE`] buttons, and the right stick adds mouse motion.
//!
//! On the ROG Ally the built-in controller must be in Gamepad mode (Armoury Crate / the
//! Command Center on Windows, the default on SteamOS-style Linux images), where it reports
//! as an XInput pad.
//!
//! Layout (Xbox names; the Ally's face buttons are labelled the same):
//!
//! | Pad | In game | In menus |
//! |-----|---------|----------|
//! | Left stick | move / strafe | navigate |
//! | Right stick | look (MW2 default turn rates and acceleration) | — |
//! | RT / LT | fire / aim down sights | — |
//! | A | use | select (`y` on a yes/no prompt) |
//! | B | melee | back (`n` on a yes/no prompt) |
//! | X | reload | — |
//! | Y | last weapon | — |
//! | LB / RB | previous / next weapon | — |
//! | L3 / R3 | sprint (hold breath while aiming) / melee | — |
//! | D-pad | arrow keys | navigate |
//! | View | automap | back |
//! | Menu | open menu | close menu |

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_int;
use std::time::Instant;

use gilrs::{Axis, Button, EventType, GamepadId, Gilrs};

use room::dmw::config::GamepadCfg;
use room::doom::doomkeys::{
    KEY_DOWNARROW, KEY_ENTER, KEY_ESCAPE, KEY_LEFTARROW, KEY_RIGHTARROW, KEY_TAB, KEY_UPARROW,
};
use room::doom::m_controls as mc;

use super::{CAPTURE, KEY_QUEUE, MOUSE};

const TARGET: &str = "dmw::gamepad";

/// Stick deflection that counts as a digital press (movement and menu navigation).
const STICK_PRESS: f32 = 0.5;
/// Deflection below which a pressed stick direction is released (hysteresis).
const STICK_RELEASE: f32 = 0.4;

/// One digital pad input, including stick directions and triggers past their threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PadInput {
    Button(Button),
    LeftUp,
    LeftDown,
    LeftLeft,
    LeftRight,
}

/// What a pad input was turned into when it went down, so the release undoes exactly that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Output {
    Key(u8),
    Mouse(u8),
    /// Unbound: nothing is sent.
    None,
}

#[derive(Debug)]
struct Pad {
    gilrs: Gilrs,
    cfg: GamepadCfg,
    active: Option<GamepadId>,
    held: HashMap<PadInput, Output>,
    last_poll: Option<Instant>,
    look: LookRate,
}

thread_local! {
    static PAD: RefCell<Option<Pad>> = const { RefCell::new(None) };
}

/// Opens the controller backend. A failure only disables gamepads.
pub(crate) fn init(cfg: &GamepadCfg) {
    if !cfg.enabled {
        log::info!(target: TARGET, "gamepad disabled by [gamepad] enabled = false");
        return;
    }
    let gilrs = match Gilrs::new() {
        Ok(g) => g,
        Err(gilrs::Error::NotImplemented(g)) => {
            log::warn!(target: TARGET, "gamepads not supported on this platform");
            g
        }
        Err(e) => {
            log::warn!(target: TARGET, "cannot open gamepads: {e}");
            return;
        }
    };
    let active = gilrs.gamepads().next().map(|(id, gp)| {
        log::info!(target: TARGET, "gamepad: {} ({})", gp.name(), gp.os_name());
        id
    });
    PAD.with_borrow_mut(|p| {
        *p = Some(Pad {
            gilrs,
            cfg: cfg.clone(),
            active,
            held: HashMap::new(),
            last_poll: None,
            look: LookRate::default(),
        });
    });
}

/// Reads the pad and feeds keys, mouse buttons and look motion. Call once per frame.
pub(crate) fn poll() {
    PAD.with_borrow_mut(|p| {
        if let Some(pad) = p.as_mut() {
            pad.poll();
        }
    });
}

/// Releases everything the pad holds (focus loss).
pub(crate) fn release_all() {
    PAD.with_borrow_mut(|p| {
        if let Some(pad) = p.as_mut() {
            pad.release_all();
        }
    });
}

impl Pad {
    fn poll(&mut self) {
        let now = Instant::now();
        let dt = self
            .last_poll
            .map_or(0.0, |t| now.duration_since(t).as_secs_f32().min(0.1));
        self.last_poll = Some(now);

        while let Some(ev) = self.gilrs.next_event() {
            match ev.event {
                EventType::Connected => {
                    let gp = self.gilrs.gamepad(ev.id);
                    log::info!(target: TARGET, "gamepad connected: {} ({})", gp.name(), gp.os_name());
                    if self.active.is_none() {
                        self.active = Some(ev.id);
                    }
                }
                EventType::Disconnected => {
                    log::info!(target: TARGET, "gamepad disconnected");
                    if self.active == Some(ev.id) {
                        self.release_all();
                        self.active = self.gilrs.gamepads().map(|(id, _)| id).find(|&id| id != ev.id);
                    }
                }
                // The pad that was used last drives the game.
                EventType::ButtonPressed(..) => self.active = Some(ev.id),
                _ => {}
            }
        }

        let Some(id) = self.active else { return };
        let gp = self.gilrs.gamepad(id);
        if !gp.is_connected() {
            return;
        }

        let focused = CAPTURE.with_borrow(|c| c.focused);
        if !focused {
            self.release_all();
            return;
        }

        let trigger = |b: Button| gp.button_data(b).map_or(0.0, |d| d.value());
        let th = self.cfg.trigger_threshold;
        let (lx, ly) = (gp.value(Axis::LeftStickX), gp.value(Axis::LeftStickY));

        let mut down: Vec<PadInput> = [
            Button::South,
            Button::East,
            Button::West,
            Button::North,
            Button::LeftTrigger,
            Button::RightTrigger,
            Button::LeftThumb,
            Button::RightThumb,
            Button::Select,
            Button::Start,
            Button::DPadUp,
            Button::DPadDown,
            Button::DPadLeft,
            Button::DPadRight,
        ]
        .into_iter()
        .filter(|&b| gp.is_pressed(b))
        .map(PadInput::Button)
        .collect();
        for b in [Button::LeftTrigger2, Button::RightTrigger2] {
            let held = self.held.contains_key(&PadInput::Button(b));
            let v = trigger(b);
            if v >= th || (held && v >= th * 0.8) {
                down.push(PadInput::Button(b));
            }
        }
        let mut stick = |input: PadInput, v: f32| {
            let held = self.held.contains_key(&input);
            if v >= STICK_PRESS || (held && v >= STICK_RELEASE) {
                down.push(input);
            }
        };
        stick(PadInput::LeftUp, ly);
        stick(PadInput::LeftDown, -ly);
        stick(PadInput::LeftRight, lx);
        stick(PadInput::LeftLeft, -lx);

        let released: Vec<PadInput> = self
            .held
            .keys()
            .copied()
            .filter(|k| !down.contains(k))
            .collect();
        for input in released {
            if let Some(out) = self.held.remove(&input) {
                emit(out, false);
            }
        }

        let menu = menu_active();
        let any_new = down.iter().any(|k| !self.held.contains_key(k));
        for input in down {
            if self.held.contains_key(&input) {
                continue;
            }
            let out = map(input, menu);
            emit(out, true);
            self.held.insert(input, out);
        }
        if any_new {
            // A pad user never clicks the window, so the first press arms the cursor grab.
            CAPTURE.with_borrow_mut(|c| c.armed = true);
        }

        if menu {
            self.look = LookRate::default();
        } else {
            self.look(gp.value(Axis::RightStickX), gp.value(Axis::RightStickY), dt);
        }
    }

    /// Right stick: MW2's turn-rate model converted to the mouse counts the engine expects.
    fn look(&mut self, x: f32, y: f32, dt: f32) {
        if dt <= 0.0 {
            return;
        }
        let (ux, uy) = stick_response(x, y, self.cfg.deadzone);
        // SAFETY: engine globals read on the main thread.
        let (yaw_sens, pitch_sens) =
            unsafe { (room::doom::m_menu::mouseSensitivity, mc::mouse_dmw_pitch_sens) };
        let zoom_q16 = room::dmw::input::console_zoom_q16();
        let ads = zoom_q16 != 1 << 16;
        let (yaw_deg, pitch_deg) = self.look.step(
            ux,
            uy,
            turn_rates(ads, self.cfg.sensitivity),
            self.cfg.acceleration,
            dt,
        );
        // The engine scales mouse input by the ADS zoom; undo it so the MW2 ADS rates are exact.
        let zoom = zoom_q16 as f32 / 65536.0;
        let dx = yaw_deg / (DEG_PER_COUNT * mouse_scale(yaw_sens) * zoom);
        let mut dy = 0.0;
        if room::dmw::input::mouse_look_active() {
            let sign = if self.cfg.invert_y { 1.0 } else { -1.0 };
            dy = sign * pitch_deg / (DEG_PER_COUNT * mouse_scale(pitch_sens) * zoom);
        }
        MOUSE.with_borrow_mut(|m| m.add_motion(f64::from(dx), f64::from(dy)));
    }

    fn release_all(&mut self) {
        for (_, out) in self.held.drain() {
            emit(out, false);
        }
    }
}

/// Degrees of yaw (and pitch) per mouse count at mouse sensitivity 5: `angleturn -= mousex * 8`
/// with 65536 angle units per turn.
const DEG_PER_COUNT: f32 = 8.0 * 360.0 / 65536.0;

/// MW2 (IW4) default controller turn rates in degrees per second, `aim_turnrate_*`.
const TURNRATE_YAW: f32 = 260.0;
const TURNRATE_PITCH: f32 = 90.0;
const TURNRATE_YAW_ADS: f32 = 90.0;
const TURNRATE_PITCH_ADS: f32 = 55.0;
/// MW2 `aim_accel_turnrate_lerp`: how fast the turn rate may rise, degrees per second squared.
const TURNRATE_ACCEL: f32 = 1200.0;
/// Exponent of the stick response curve (fine control near the centre, like CoD's standard curve).
const RESPONSE_EXPONENT: f32 = 2.0;

/// Doom's `(sensitivity + 5) / 10` mouse scale.
fn mouse_scale(sens: c_int) -> f32 {
    (sens.max(0) as f32 + 5.0) / 10.0
}

/// (yaw, pitch) turn rates at full deflection, degrees per second.
fn turn_rates(ads: bool, sensitivity: f32) -> (f32, f32) {
    let (yaw, pitch) = if ads {
        (TURNRATE_YAW_ADS, TURNRATE_PITCH_ADS)
    } else {
        (TURNRATE_YAW, TURNRATE_PITCH)
    };
    (yaw * sensitivity, pitch * sensitivity)
}

/// Radial deadzone and response curve. Returns each axis in -1..=1, direction preserved.
fn stick_response(x: f32, y: f32, deadzone: f32) -> (f32, f32) {
    let mag = x.hypot(y);
    if mag <= deadzone || mag <= 0.0 {
        return (0.0, 0.0);
    }
    let scaled = ((mag - deadzone) / (1.0 - deadzone)).min(1.0);
    let k = scaled.powf(RESPONSE_EXPONENT) / mag;
    (x * k, y * k)
}

/// Current turn rates. With acceleration on, a rate may only rise by [`TURNRATE_ACCEL`] per
/// second; it drops or reverses at once, so letting go of the stick stops the view.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct LookRate {
    yaw: f32,
    pitch: f32,
}

impl LookRate {
    /// Advances by `dt` seconds toward the stick's target rates; returns degrees turned.
    fn step(&mut self, ux: f32, uy: f32, max: (f32, f32), accel: bool, dt: f32) -> (f32, f32) {
        let ramp = |current: f32, target: f32| {
            let rising = target.signum() == current.signum() && target.abs() > current.abs()
                || current == 0.0;
            if accel && rising {
                let step = TURNRATE_ACCEL * dt;
                current + (target - current).clamp(-step, step)
            } else {
                target
            }
        };
        self.yaw = ramp(self.yaw, ux * max.0);
        self.pitch = ramp(self.pitch, uy * max.1);
        (self.yaw * dt, self.pitch * dt)
    }
}

/// `menuactive`, read on the engine thread.
fn menu_active() -> bool {
    // SAFETY: engine globals are only touched from the main thread, where this runs.
    unsafe { room::doom::m_menu::menuactive != 0 }
}

/// Reads one `m_controls` key binding; unbound keys (<= 0) produce nothing.
fn key(code: c_int) -> Output {
    u8::try_from(code)
        .ok()
        .filter(|&k| k != 0)
        .map_or(Output::None, Output::Key)
}

/// A mouse-button binding, falling back to its key binding when the button is unbound.
fn mouse_or_key(button: c_int, code: c_int) -> Output {
    match u8::try_from(button) {
        Ok(b) if b <= 4 => Output::Mouse(b),
        _ => key(code),
    }
}

fn map(input: PadInput, menu: bool) -> Output {
    // SAFETY: plain ints read on the engine thread.
    unsafe {
        if menu {
            let prompt = room::doom::m_menu::messageNeedsInput != 0;
            return match input {
                PadInput::Button(Button::South) if prompt => key(mc::key_menu_confirm),
                PadInput::Button(Button::South) => Output::Key(KEY_ENTER),
                PadInput::Button(Button::East) if prompt => key(mc::key_menu_abort),
                PadInput::Button(Button::East | Button::Select) => key(mc::key_menu_back),
                PadInput::Button(Button::Start) => Output::Key(KEY_ESCAPE),
                PadInput::Button(Button::DPadUp) | PadInput::LeftUp => Output::Key(KEY_UPARROW),
                PadInput::Button(Button::DPadDown) | PadInput::LeftDown => {
                    Output::Key(KEY_DOWNARROW)
                }
                PadInput::Button(Button::DPadLeft) | PadInput::LeftLeft => {
                    Output::Key(KEY_LEFTARROW)
                }
                PadInput::Button(Button::DPadRight) | PadInput::LeftRight => {
                    Output::Key(KEY_RIGHTARROW)
                }
                _ => Output::None,
            };
        }
        match input {
            PadInput::LeftUp => key(mc::key_up),
            PadInput::LeftDown => key(mc::key_down),
            PadInput::LeftLeft => key(mc::key_strafeleft),
            PadInput::LeftRight => key(mc::key_straferight),
            PadInput::Button(b) => match b {
                Button::RightTrigger2 => key(mc::key_fire),
                Button::LeftTrigger2 => mouse_or_key(mc::mouseb_dmw_ads, mc::key_dmw_ads),
                Button::South => key(mc::key_use),
                Button::East | Button::RightThumb => {
                    mouse_or_key(mc::mouseb_dmw_melee, mc::key_dmw_melee)
                }
                Button::West => key(mc::key_dmw_reload),
                Button::North => key(mc::key_dmw_swap),
                Button::LeftTrigger => key(mc::key_prevweapon),
                Button::RightTrigger => key(mc::key_nextweapon),
                Button::LeftThumb => key(mc::key_dmw_sprint),
                Button::Select => Output::Key(KEY_TAB),
                Button::Start => Output::Key(KEY_ESCAPE),
                Button::DPadUp => Output::Key(KEY_UPARROW),
                Button::DPadDown => Output::Key(KEY_DOWNARROW),
                Button::DPadLeft => Output::Key(KEY_LEFTARROW),
                Button::DPadRight => Output::Key(KEY_RIGHTARROW),
                _ => Output::None,
            },
        }
    }
}

fn emit(out: Output, pressed: bool) {
    match out {
        Output::Key(k) => KEY_QUEUE.with_borrow_mut(|q| q.push_back((pressed, k))),
        Output::Mouse(bit) => MOUSE.with_borrow_mut(|m| m.set_button(bit, pressed)),
        Output::None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadzone_and_curve() {
        assert_eq!(stick_response(0.1, 0.0, 0.15), (0.0, 0.0));
        let (x, _) = stick_response(1.0, 0.0, 0.15);
        assert!((x - 1.0).abs() < 1e-6);
        // Half the live range gives a quarter of the speed.
        let (x, _) = stick_response(0.575, 0.0, 0.15);
        assert!((x - 0.25).abs() < 1e-4);
    }

    #[test]
    fn full_stick_ramps_to_mw2_rate() {
        let mut r = LookRate::default();
        let dt = 1.0 / 60.0;
        let (first, _) = r.step(1.0, 0.0, turn_rates(false, 1.0), true, dt);
        assert!((first - TURNRATE_ACCEL * dt * dt).abs() < 1e-4);
        for _ in 0..30 {
            r.step(1.0, 0.0, turn_rates(false, 1.0), true, dt);
        }
        assert!((r.yaw - TURNRATE_YAW).abs() < 1e-3);
        // Letting go stops at once.
        r.step(0.0, 0.0, turn_rates(false, 1.0), true, dt);
        assert_eq!(r.yaw, 0.0);
    }

    #[test]
    fn no_acceleration_is_immediate() {
        let mut r = LookRate::default();
        r.step(1.0, -1.0, turn_rates(true, 1.0), false, 0.01);
        assert_eq!((r.yaw, r.pitch), (TURNRATE_YAW_ADS, -TURNRATE_PITCH_ADS));
    }
}
