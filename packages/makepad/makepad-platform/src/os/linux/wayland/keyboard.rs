mod text_input;
mod xkb;

use super::{Signal, State};
use crate::{
    event::{KeyCode, KeyModifiers},
    os::linux::ime::ImePurpose,
};
use std::time::{Duration, Instant};
use wayland_client::{
    protocol::{wl_keyboard, wl_seat::WlSeat, wl_surface::WlSurface},
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3;

pub(super) enum Event {
    Focus(bool),
    Modifiers(KeyModifiers),
    Key { code: KeyCode, pressed: bool, repeat: bool, text: Option<String> },
    Ime(u64, Ime),
}

pub(super) enum Ime {
    Preedit(String, Option<(usize, usize)>),
    Commit(String),
    Disabled,
}

#[derive(Default)]
pub(super) struct Keyboard {
    proxy: Option<wl_keyboard::WlKeyboard>,
    focus: Option<WlSurface>,
    map: Option<xkb::Keymap>,
    masks: [u32; 4],
    modifiers: KeyModifiers,
    repeat: Repeat,
    ime: text_input::TextInput,
}

impl Keyboard {
    pub(super) fn update(
        &mut self,
        seat: &WlSeat,
        available: bool,
        manager: Option<&ZwpTextInputManagerV3>,
        name: u32,
        qh: &QueueHandle<State>,
        signals: &mut Vec<Signal>,
    ) {
        self.ime.update(seat, manager, name, qh, signals);
        if available {
            if self.proxy.is_none() {
                let proxy = seat.get_keyboard(qh, name);
                if proxy.version() < 4 {
                    // Older compositors don't send repeat_info.
                    self.repeat.configure(25, 600);
                }
                self.proxy = Some(proxy);
            }
        } else if let Some(proxy) = self.proxy.take() {
            self.leave(signals);
            proxy.release();
            self.map = None;
            self.repeat = Repeat::default();
        }
    }

    pub(super) fn set_ime(
        &mut self,
        target: Option<(&WlSurface, ImePurpose, u64)>,
        reset: bool,
        caret: Option<(i32, i32, i32, i32)>,
    ) {
        if self.ime.set(target, reset, caret) {
            if let Some(map) = &mut self.map {
                map.reset_compose();
            }
        }
    }

    pub(super) fn modifiers(&self) -> KeyModifiers {
        self.modifiers
    }

    pub(super) fn forget(&mut self, surface: &WlSurface) -> bool {
        self.ime.forget(surface);
        if self.focus.as_ref() != Some(surface) {
            return false;
        }
        self.focus = None;
        self.reset();
        true
    }

    fn leave(&mut self, signals: &mut Vec<Signal>) {
        if let Some(surface) = self.focus.take() {
            signals.push(Signal::Keyboard(surface, Event::Focus(false)));
        }
        self.reset();
    }

    fn reset(&mut self) {
        self.repeat.held = None;
        self.modifiers = KeyModifiers::default();
        self.masks = [0; 4];
        if let Some(map) = &mut self.map {
            map.reset_compose();
            map.modifiers(self.masks);
        }
    }

    fn update_modifiers(&mut self, signals: &mut Vec<Signal>) {
        self.modifiers = self.map.as_mut().map(|map| map.modifiers(self.masks)).unwrap_or_default();
        if let Some(surface) = &self.focus {
            signals.push(Signal::Keyboard(surface.clone(), Event::Modifiers(self.modifiers)));
        }
    }

    fn key(&mut self, key: u32, pressed: bool, repeat: bool, signals: &mut Vec<Signal>) {
        let Some(surface) = &self.focus else { return };
        let mut text = None;
        if pressed {
            if let Some(map) = &mut self.map {
                if !repeat && map.repeats(key) {
                    self.repeat.press(key, Instant::now());
                }
                if !self.modifiers.control && !self.modifiers.logo && !self.modifiers.alt {
                    text = map.text(key, repeat);
                }
            }
        } else {
            self.repeat.release(key);
        }
        // Multiple seats can type into the same surface; the last modifiers
        // event seen by the view may belong to another keyboard.
        signals.push(Signal::Keyboard(surface.clone(), Event::Modifiers(self.modifiers)));
        signals.push(Signal::Keyboard(
            surface.clone(),
            Event::Key { code: key_code(key), pressed, repeat, text },
        ));
    }

    pub(super) fn repeat(&mut self, now: Instant, signals: &mut Vec<Signal>) -> Option<Instant> {
        let (key, deadline) = self.repeat.poll(now)?;
        if let Some(key) = key {
            self.key(key, true, true, signals);
        }
        Some(deadline)
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        if let Some(proxy) = self.proxy.take() {
            proxy.release();
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, u32> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_keyboard::{Event as Wire, KeyState, KeymapFormat};
        let Some(seat) = state.seats.iter_mut().find(|s| s.name == *name) else { return };
        let keyboard = &mut seat.keyboard;
        if keyboard.proxy.as_ref() != Some(proxy) {
            return;
        }
        match event {
            Wire::Keymap { format, fd, size } => {
                keyboard.repeat.held = None;
                keyboard.map = match format {
                    WEnum::Value(KeymapFormat::XkbV1) => xkb::Keymap::load(fd, size),
                    _ => None,
                };
                if keyboard.map.is_none() {
                    crate::warning!("Wayland: no usable XKB keymap for seat {name}");
                }
                keyboard.update_modifiers(&mut state.signals);
            }
            Wire::Enter { serial, surface, .. } => {
                seat.focused = true;
                keyboard.focus = Some(surface.clone());
                state.signals.push(Signal::Keyboard(surface, Event::Focus(true)));
                state.input(*name, serial);
            }
            Wire::Leave { surface, .. } if keyboard.focus.as_ref() == Some(&surface) => {
                seat.focused = false;
                keyboard.leave(&mut state.signals);
            }
            Wire::Key { serial, key, state: WEnum::Value(action), .. } => {
                let pressed = match action {
                    KeyState::Pressed => true,
                    KeyState::Released => false,
                    _ => return,
                };
                keyboard.key(key, pressed, false, &mut state.signals);
                state.input(*name, serial);
            }
            Wire::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. } => {
                keyboard.masks = [mods_depressed, mods_latched, mods_locked, group];
                keyboard.update_modifiers(&mut state.signals);
            }
            Wire::RepeatInfo { rate, delay } => keyboard.repeat.configure(rate, delay),
            _ => {}
        }
    }
}

#[derive(Default)]
struct Repeat {
    delay: Duration,
    interval: Duration,
    held: Option<(u32, Instant)>,
}

impl Repeat {
    fn configure(&mut self, rate: i32, delay: i32) {
        if rate == 0 {
            *self = Self::default();
        } else {
            self.delay = Duration::from_millis(delay as u64);
            self.interval = Duration::from_nanos(1_000_000_000u64.div_ceil(rate as u64));
        }
    }

    fn press(&mut self, key: u32, now: Instant) {
        if !self.interval.is_zero() {
            self.held = Some((key, now + self.delay));
        }
    }

    fn release(&mut self, key: u32) {
        if self.held.is_some_and(|(held, _)| held == key) {
            self.held = None;
        }
    }

    fn poll(&mut self, now: Instant) -> Option<(Option<u32>, Instant)> {
        let (key, deadline) = self.held.as_mut()?;
        let due = now >= *deadline;
        if due {
            // No burst of extra characters after a stalled frame.
            *deadline = now + self.interval;
        }
        Some((due.then_some(*key), *deadline))
    }
}

// Linux evdev positions, independent of the active XKB layout.
fn key_code(key: u32) -> KeyCode {
    use KeyCode::*;
    match key {
        1 => Escape,
        2 => Key1,
        3 => Key2,
        4 => Key3,
        5 => Key4,
        6 => Key5,
        7 => Key6,
        8 => Key7,
        9 => Key8,
        10 => Key9,
        11 => Key0,
        12 => Minus,
        13 => Equals,
        14 => Backspace,
        15 => Tab,
        16 => KeyQ,
        17 => KeyW,
        18 => KeyE,
        19 => KeyR,
        20 => KeyT,
        21 => KeyY,
        22 => KeyU,
        23 => KeyI,
        24 => KeyO,
        25 => KeyP,
        26 => LBracket,
        27 => RBracket,
        28 => ReturnKey,
        29 | 97 => Control,
        30 => KeyA,
        31 => KeyS,
        32 => KeyD,
        33 => KeyF,
        34 => KeyG,
        35 => KeyH,
        36 => KeyJ,
        37 => KeyK,
        38 => KeyL,
        39 => Semicolon,
        40 => Quote,
        41 => Backtick,
        42 | 54 => Shift,
        43 => Backslash,
        44 => KeyZ,
        45 => KeyX,
        46 => KeyC,
        47 => KeyV,
        48 => KeyB,
        49 => KeyN,
        50 => KeyM,
        51 => Comma,
        52 => Period,
        53 => Slash,
        55 => NumpadMultiply,
        56 | 100 => Alt,
        57 => Space,
        58 => Capslock,
        59 => F1,
        60 => F2,
        61 => F3,
        62 => F4,
        63 => F5,
        64 => F6,
        65 => F7,
        66 => F8,
        67 => F9,
        68 => F10,
        69 => Numlock,
        70 => ScrollLock,
        71 => Numpad7,
        72 => Numpad8,
        73 => Numpad9,
        74 => NumpadSubtract,
        75 => Numpad4,
        76 => Numpad5,
        77 => Numpad6,
        78 => NumpadAdd,
        79 => Numpad1,
        80 => Numpad2,
        81 => Numpad3,
        82 => Numpad0,
        83 => NumpadDecimal,
        87 => F11,
        88 => F12,
        96 => NumpadEnter,
        98 => NumpadDivide,
        99 => PrintScreen,
        102 => Home,
        103 => ArrowUp,
        104 => PageUp,
        105 => ArrowLeft,
        106 => ArrowRight,
        107 => End,
        108 => ArrowDown,
        109 => PageDown,
        110 => Insert,
        111 => Delete,
        117 => NumpadEquals,
        119 => Pause,
        125 | 126 => Logo,
        158 => Back,
        _ => Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_skips_missed_ticks_and_stops_on_release_or_disable() {
        let mut repeat = Repeat::default();
        let start = Instant::now();
        repeat.configure(20, 300);
        repeat.press(30, start);
        repeat.release(42);
        assert_eq!(repeat.poll(start), Some((None, start + Duration::from_millis(300))));
        let late = start + Duration::from_secs(1);
        let next = late + Duration::from_millis(50);
        assert_eq!(repeat.poll(late), Some((Some(30), next)));
        assert_eq!(repeat.poll(late), Some((None, next)));
        repeat.release(30);
        assert_eq!(repeat.poll(next), None);
        repeat.press(31, next);
        repeat.configure(0, 0);
        assert_eq!(repeat.poll(next + Duration::from_secs(1)), None);
    }
}
