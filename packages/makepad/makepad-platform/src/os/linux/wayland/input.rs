use super::{
    data::{self, Data},
    keyboard::{Event as KeyInput, Ime},
    pointer::Event as Pointer,
};
use crate::{
    cx::Cx,
    event::*,
    ime_composer::CompositionUpdate,
    makepad_math::{dvec2, DVec2},
    os::linux::x11::xlib_event::XlibEvent as InputEvent,
    window::WindowId,
};
use std::{cell::RefCell, rc::Rc};
#[derive(Default)]
pub(super) struct Input {
    modifiers: KeyModifiers,
    pointer: DVec2,
    mark: Mark,
    ime_key: Option<KeyCode>,
}

// A compositor can clear preedit immediately before commit. Applying both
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

    pub fn keyboard(&mut self, cx: &mut Cx, id: WindowId, event: KeyInput, time: f64, data: &Data) {
        match event {
            KeyInput::Focus(focused) => {
                cx.set_window_keyboard_focus(id, focused);
                if focused {
                    cx.call_event_handler(&Event::AppGotFocus);
                } else {
                    *self = Self::default();
                    cx.call_event_handler(&Event::AppLostFocus);
                }
            }
            KeyInput::Ime(generation, ime) => {
                if generation == cx.os.focus_generation && cx.linux_ime_window() == Some(id) {
                    if let Some(update) = self.mark.update(ime) {
                        cx.linux_compose(id, update);
                    }
                }
            }
            KeyInput::Modifiers(modifiers) => self.modifiers = modifiers,
            KeyInput::Key { code, pressed, repeat, text } => {
                let modifiers = self.modifiers;
                let key = KeyEvent { key_code: code, is_repeat: repeat, modifiers, time };
                let owned = self.mark.owns_key(&key);
                self.flush(cx, id);
                if self.ime_key == Some(code) {
                    if repeat {
                        return;
                    }
                    self.ime_key = None;
                    if !pressed {
                        return;
                    }
                }
                if !pressed {
                    cx.linux_input(InputEvent::KeyUp(id, key));
                    return;
                }
                if owned {
                    self.ime_key = Some(code);
                    return;
                }
                if modifiers.control || modifiers.logo {
                    clipboard_shortcut(cx, id, &key, data);
                }
                cx.linux_input(InputEvent::KeyDown(id, key));
                if let Some(input) = text.filter(|s| s.starts_with(|c: char| !c.is_control())) {
                    cx.linux_input(InputEvent::TextInput(
                        id,
                        TextInputEvent { input, replace_last: false, was_paste: false },
                    ));
                }
            }
        }
    }

    pub fn pointer(
        &mut self,
        cx: &mut Cx,
        id: WindowId,
        event: Pointer,
        time: f64,
        modifiers: KeyModifiers,
    ) {
        let abs = self.pointer;
        match event {
            Pointer::Motion(pos) => {
                self.pointer = pos;
                cx.linux_input(InputEvent::MouseMove(MouseMoveEvent {
                    window_id: id,
                    abs: pos,
                    modifiers,
                    time,
                    handled: Default::default(),
                }));
            }
            Pointer::Leave => cx.call_event_handler(&Event::MouseLeave(MouseLeaveEvent {
                window_id: id,
                abs,
                modifiers,
                time,
                handled: Default::default(),
            })),
            Pointer::Button { pressed, button, pos, .. } => {
                self.flush(cx, id);
                self.pointer = pos;
                cx.linux_input(if pressed {
                    InputEvent::MouseDown(MouseDownEvent {
                        window_id: id,
                        abs: pos,
                        button,
                        modifiers,
                        time,
                        handled: Default::default(),
                    })
                } else {
                    InputEvent::MouseUp(MouseUpEvent {
                        window_id: id,
                        abs: pos,
                        button,
                        modifiers,
                        time,
                    })
                });
            }
            Pointer::Scroll { delta, is_mouse } => {
                let scroll =
                    if modifiers.shift && delta.x == 0. { dvec2(delta.y, 0.) } else { delta };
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
            Pointer::Touch { state, uid, pos, cancelled, .. } => {
                let touches = vec![TouchPoint {
                    state,
                    time,
                    uid,
                    abs: pos,
                    force: 1.,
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
                    cancelled,
                });
                cx.call_event_handler(&event);
                if let Event::TouchUpdate(update) = event {
                    cx.fingers.process_touch_update_end(&update.touches);
                }
            }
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
