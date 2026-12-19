use super::data::{self, Data};
use crate::{
    cursor::MouseCursor,
    cx::Cx,
    event::*,
    ime_composer::CompositionUpdate,
    makepad_math::{dvec2, DVec2},
    os::linux::x11::xlib_event::XlibEvent as InputEvent,
    window::WindowId,
};
use std::{cell::RefCell, rc::Rc};
use winit::{
    event::{ElementState, Ime, MouseButton as Button, MouseScrollDelta, TouchPhase, WindowEvent},
    keyboard::{KeyCode as Key, PhysicalKey},
    window::CursorIcon,
};

#[derive(Default)]
pub(super) struct Input {
    modifiers: KeyModifiers,
    pointer: DVec2,
    mark: Mark,
    ime_key: Option<KeyCode>,
}

// Winit sends an empty Preedit immediately before Commit. Applying both
// literally deletes and reinserts the syllable, splitting undo and notifying
// the draft twice. Defer just the clear, never the visible preedit.
#[derive(Default)]
struct Mark {
    composing: bool,
    pending_clear: bool,
    just_committed: bool,
}

impl Mark {
    fn update(&mut self, event: Ime) -> Option<CompositionUpdate> {
        match event {
            Ime::Preedit(text, _) | Ime::Commit(text) if text.is_empty() => {
                self.pending_clear = self.composing;
                None
            }
            Ime::Preedit(text, selection) => {
                self.composing = true;
                self.pending_clear = false;
                // text-input-v3 counts bytes, the shared snapshot counts UTF-16.
                let cursor = selection
                    .and_then(|(_, end)| text.get(..end))
                    .map(|prefix| prefix.encode_utf16().count());
                Some(CompositionUpdate { composition: Some(text), cursor, ..Default::default() })
            }
            Ime::Commit(text) => {
                *self = Self { just_committed: self.composing, ..Default::default() };
                Some(CompositionUpdate { result: Some(text), ..Default::default() })
            }
            Ime::Disabled => {
                self.pending_clear = self.composing;
                None
            }
            Ime::Enabled => None,
        }
    }

    fn owns_key(&self, key: &KeyEvent) -> bool {
        if key.modifiers.control || key.modifiers.logo || key.modifiers.alt {
            return false;
        }
        // A forwarded Return after Commit belongs to the editor, even in the
        // same batch. A clear without a commit must not submit a shorter draft.
        match key.key_code {
            KeyCode::ReturnKey | KeyCode::NumpadEnter => self.composing,
            KeyCode::Escape => self.composing || self.just_committed,
            _ => self.composing && !self.pending_clear,
        }
    }

    fn flush(&mut self) -> Option<CompositionUpdate> {
        self.just_committed = false;
        if !self.pending_clear {
            return None;
        }
        *self = Self::default();
        Some(CompositionUpdate { ended: true, ..Default::default() })
    }
}

impl Input {
    pub fn clear_mark(&mut self) {
        self.mark = Mark::default();
    }

    pub fn flush(&mut self, cx: &mut Cx, id: WindowId) {
        if let Some(update) = self.mark.flush() {
            cx.linux_compose(id, update);
        }
    }

    pub fn handle(
        &mut self,
        cx: &mut Cx,
        id: WindowId,
        event: WindowEvent,
        time: f64,
        data: &Data,
    ) {
        let modifiers = self.modifiers;
        let dpi = cx.windows[id].window_geom.dpi_factor;
        let abs = self.pointer;
        match event {
            WindowEvent::Ime(ime) => {
                if cx.linux_ime_window() == Some(id) {
                    if let Some(update) = self.mark.update(ime) {
                        cx.linux_compose(id, update);
                    }
                }
            }
            WindowEvent::ModifiersChanged(state) => {
                let state = state.state();
                self.modifiers = KeyModifiers {
                    shift: state.shift_key(),
                    control: state.control_key(),
                    alt: state.alt_key(),
                    logo: state.super_key(),
                };
            }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                let key = KeyEvent {
                    key_code: key_code(event.physical_key),
                    is_repeat: event.repeat,
                    modifiers,
                    time,
                };
                let owned = self.mark.owns_key(&key);
                self.flush(cx, id);
                if self.ime_key == Some(key.key_code) {
                    if event.repeat {
                        return;
                    }
                    self.ime_key = None;
                    if event.state == ElementState::Released {
                        return;
                    }
                }
                if event.state == ElementState::Released {
                    cx.linux_input(InputEvent::KeyUp(id, key));
                    return;
                }
                if owned {
                    self.ime_key = Some(key.key_code);
                    return;
                }
                if modifiers.control || modifiers.logo {
                    clipboard_shortcut(cx, id, &key, data);
                }
                cx.linux_input(InputEvent::KeyDown(id, key));
                if !modifiers.control && !modifiers.logo && !modifiers.alt {
                    if let Some(text) =
                        event.text.filter(|s| s.starts_with(|c: char| !c.is_control()))
                    {
                        cx.linux_input(InputEvent::TextInput(
                            id,
                            TextInputEvent {
                                input: text.into(),
                                replace_last: false,
                                was_paste: false,
                            },
                        ));
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = dvec2(position.x, position.y) / dpi;
                cx.linux_input(InputEvent::MouseMove(MouseMoveEvent {
                    window_id: id,
                    abs: self.pointer,
                    modifiers,
                    time,
                    handled: Default::default(),
                }));
            }
            WindowEvent::CursorLeft { .. } => {
                cx.call_event_handler(&Event::MouseLeave(MouseLeaveEvent {
                    window_id: id,
                    abs,
                    modifiers,
                    time,
                    handled: Default::default(),
                }));
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.flush(cx, id);
                let button = match button {
                    Button::Left => MouseButton::PRIMARY,
                    Button::Right => MouseButton::SECONDARY,
                    Button::Middle => MouseButton::MIDDLE,
                    Button::Back => MouseButton::BACK,
                    Button::Forward => MouseButton::FORWARD,
                    Button::Other(_) => return,
                };
                cx.linux_input(match state {
                    ElementState::Pressed => InputEvent::MouseDown(MouseDownEvent {
                        window_id: id,
                        abs,
                        button,
                        modifiers,
                        time,
                        handled: Default::default(),
                    }),
                    ElementState::Released => InputEvent::MouseUp(MouseUpEvent {
                        window_id: id,
                        abs,
                        button,
                        modifiers,
                        time,
                    }),
                });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (mut scroll, is_mouse) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (dvec2(-x as f64, -y as f64) * 40., true),
                    MouseScrollDelta::PixelDelta(pos) => (dvec2(-pos.x, -pos.y) / dpi, false),
                };
                if modifiers.shift && scroll.x == 0. {
                    scroll = dvec2(scroll.y, 0.);
                }
                cx.linux_input(InputEvent::Scroll(ScrollEvent {
                    window_id: id,
                    abs,
                    scroll,
                    modifiers,
                    is_mouse,
                    time,
                    handled_x: Default::default(),
                    handled_y: Default::default(),
                }));
            }
            WindowEvent::Touch(touch) => {
                let state = match touch.phase {
                    TouchPhase::Started => TouchState::Start,
                    TouchPhase::Moved => TouchState::Move,
                    TouchPhase::Ended | TouchPhase::Cancelled => TouchState::Stop,
                };
                let touches = vec![TouchPoint {
                    state,
                    time,
                    uid: touch.id,
                    abs: dvec2(touch.location.x, touch.location.y) / dpi,
                    force: touch.force.map_or(1., |f| f.normalized()),
                    rotation_angle: 0.,
                    radius: DVec2::default(),
                    handled: Default::default(),
                    sweep_lock: Default::default(),
                }];
                cx.fingers.process_touch_update_start(time, &touches);
                let event = Event::TouchUpdate(TouchUpdateEvent {
                    window_id: id,
                    time,
                    modifiers,
                    touches,
                    cancelled: touch.phase == TouchPhase::Cancelled,
                });
                cx.call_event_handler(&event);
                if let Event::TouchUpdate(update) = event {
                    cx.fingers.process_touch_update_end(&update.touches);
                }
            }
            _ => {}
        }
    }
}

fn clipboard_shortcut(cx: &mut Cx, id: WindowId, key: &KeyEvent, data: &Data) {
    match key.key_code {
        KeyCode::KeyV => {
            let request = TextPasteShortcutEvent::new(key.modifiers);
            cx.linux_input(InputEvent::TextPasteShortcut(id, request.clone()));
            if request.allowed.get() {
                if let Err(error) = data.paste(id, cx.os.focus_generation) {
                    crate::warning!("Wayland paste: {error}");
                }
            }
        }
        KeyCode::KeyC | KeyCode::KeyX => {
            let response = Rc::new(RefCell::new(None));
            let event = TextClipboardEvent { response: response.clone() };
            cx.linux_input(if key.key_code == KeyCode::KeyC {
                InputEvent::TextCopy(id, event)
            } else {
                InputEvent::TextCut(id, event)
            });
            if let Some(text) = response.take() {
                if let Err(error) = data::copy_text(text) {
                    crate::warning!("Wayland copy: {error}");
                }
            }
        }
        _ => {}
    }
}

fn key_code(physical: PhysicalKey) -> KeyCode {
    let PhysicalKey::Code(code) = physical else { return KeyCode::Unknown };
    macro_rules! map_keys {
        ($($same:ident),*; $($from:ident => $to:ident),* $(,)?) => {
            match code {
                $(Key::$same => KeyCode::$same,)*
                $(Key::$from => KeyCode::$to,)*
                _ => KeyCode::Unknown,
            }
        };
    }
    map_keys! {
        KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM,
        KeyN, KeyO, KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
        Escape, Tab, Backspace, Space, Minus, Semicolon, Quote, Backslash, Comma, Period, Slash,
        F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12, PrintScreen, ScrollLock, Pause,
        Insert, Delete, Home, End, PageUp, PageDown, ArrowLeft, ArrowRight, ArrowUp, ArrowDown,
        Numpad0, Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8,
        Numpad9, NumpadAdd, NumpadSubtract, NumpadMultiply, NumpadDivide, NumpadDecimal, NumpadEnter;
        Digit0 => Key0, Digit1 => Key1, Digit2 => Key2, Digit3 => Key3, Digit4 => Key4,
        Digit5 => Key5, Digit6 => Key6, Digit7 => Key7, Digit8 => Key8, Digit9 => Key9,
        Backquote => Backtick, Equal => Equals, BracketLeft => LBracket, BracketRight => RBracket,
        Enter => ReturnKey, ShiftLeft => Shift, ShiftRight => Shift, ControlLeft => Control,
        ControlRight => Control, AltLeft => Alt, AltRight => Alt, SuperLeft => Logo, SuperRight => Logo,
        CapsLock => Capslock, NumLock => Numlock, NumpadEqual => NumpadEquals, BrowserBack => Back,
    }
}

pub(super) fn cursor_icon(cursor: MouseCursor) -> CursorIcon {
    macro_rules! cursors {
        ($($name:ident),*) => {
            match cursor {
                MouseCursor::Arrow | MouseCursor::Hidden => CursorIcon::Default,
                MouseCursor::Hand => CursorIcon::Pointer,
                $(MouseCursor::$name => CursorIcon::$name,)*
            }
        };
    }
    cursors! {
        Default, Crosshair, Move, Text, Wait, Help, NotAllowed, Grab, Grabbing,
        NResize, NeResize, EResize, SeResize, SResize, SwResize, WResize, NwResize,
        NsResize, NeswResize, EwResize, NwseResize, ColResize, RowResize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ime_composer::ImeComposer;

    #[test]
    fn hangul_is_visible_before_commit_and_clear_does_not_split_the_edit() {
        let mut editor = ImeComposer::default();
        editor.publish(1u32, 7, "A😀old!", 8, 5);
        let mut mark = Mark::default();
        for step in ["ㅎ", "하", "한"] {
            let update = mark.update(Ime::Preedit(step.into(), Some((3, 3)))).unwrap();
            let event = editor.compose(update).pop().unwrap();
            assert_eq!(event.text, format!("A😀{step}!"));
            assert_eq!(event.composing, Some((3, 4)));
            assert_eq!(event.selection_utf8(), (8, 8));
        }
        assert!(mark.update(Ime::Preedit(String::new(), None)).is_none());
        let committed = editor.compose(mark.update(Ime::Commit("한".into())).unwrap());
        assert_eq!((committed[0].text.as_str(), committed[0].composing), ("A😀한!", None));
        assert!(mark.flush().is_none());
        let next = editor.compose(mark.update(Ime::Preedit("ㄱ".into(), None)).unwrap());
        assert_eq!(next[0].text, "A😀한ㄱ!");
        mark.update(Ime::Preedit(String::new(), None));
        assert_eq!(editor.compose(mark.flush().unwrap())[0].text, "A😀한!");
    }

    #[test]
    fn forwarded_return_reaches_the_editor_after_the_final_hangul_syllable() {
        for key_code in [KeyCode::ReturnKey, KeyCode::NumpadEnter] {
            for shift in [false, true] {
                let key = KeyEvent {
                    key_code,
                    modifiers: KeyModifiers { shift, ..Default::default() },
                    ..Default::default()
                };
                let mut editor = ImeComposer::default();
                editor.publish(1u32, 7, "한", 3, 3);
                let mut mark = Mark::default();
                editor.compose(mark.update(Ime::Preedit("글".into(), None)).unwrap());
                mark.update(Ime::Preedit(String::new(), None));
                let edit = editor.compose(mark.update(Ime::Commit("글".into())).unwrap());
                mark.update(Ime::Preedit(String::new(), None));
                assert_eq!((edit[0].text.as_str(), edit[0].composing), ("한글", None));
                assert!(!mark.owns_key(&key));
                assert!(!mark.owns_key(&KeyEvent { key_code: KeyCode::Space, ..key }));
                assert!(mark.owns_key(&KeyEvent { key_code: KeyCode::Escape, ..key }));
                assert!(mark.flush().is_none());
                assert!(!mark.owns_key(&key));
            }
        }
    }

    #[test]
    fn a_new_preedit_or_cancellation_still_owns_return() {
        let enter = KeyEvent { key_code: KeyCode::ReturnKey, ..Default::default() };
        let mut mark = Mark::default();
        mark.update(Ime::Commit("한".into()));
        mark.update(Ime::Preedit("ㄱ".into(), None));
        assert!(mark.owns_key(&enter));
        mark.update(Ime::Preedit(String::new(), None));
        assert!(mark.owns_key(&enter));
        mark.update(Ime::Commit(String::new()));
        assert!(mark.owns_key(&enter));
        assert!(mark.flush().unwrap().ended);
        assert!(!mark.owns_key(&enter));
    }

    #[test]
    fn candidate_caret_is_a_utf8_byte_offset_not_a_character_count() {
        let mut mark = Mark::default();
        let update = mark.update(Ime::Preedit("가😀글".into(), Some((3, 7)))).unwrap();
        assert_eq!(update.cursor, Some(3));
    }
}
