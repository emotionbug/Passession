//! Win32 input that must survive synchronous messages during a platform callback.

use crate::{
    cx::Cx,
    event::{Event, MouseButton, MouseDownEvent, MouseUpEvent},
    makepad_live_id::{live_id, LiveId},
    makepad_math::dvec2,
    window::WindowId,
};

#[derive(Debug)]
pub enum Win32Input {
    #[cfg(target_os = "windows")]
    Char(WindowId, u16),
    MouseDown(MouseDownEvent),
    MouseUp(MouseUpEvent),
    CaptureLost { window_id: WindowId, buttons: MouseButton, time: f64 },
}

/// A Unicode window receives a supplementary character as two WM_CHAR messages.
#[derive(Default)]
pub(crate) struct WmChar {
    high: Option<(WindowId, u16)>,
}

impl WmChar {
    pub(crate) fn reset(&mut self) {
        self.high = None;
    }

    pub(crate) fn push(&mut self, window_id: WindowId, unit: u16) -> Option<char> {
        let pending = self.high.take();
        match unit {
            0xd800..=0xdbff => {
                self.high = Some((window_id, unit));
                None
            }
            0xdc00..=0xdfff => {
                let (_, high) = pending.filter(|(owner, _)| *owner == window_id)?;
                char::decode_utf16([high, unit]).next()?.ok()
            }
            0..=0x1f => None,
            _ => char::from_u32(unit.into()),
        }
    }
}

#[derive(Default)]
pub(crate) struct MouseCapture {
    buttons: MouseButton,
}

impl MouseCapture {
    /// Only the first held button needs SetCapture.
    pub(crate) fn press(&mut self, button: MouseButton) -> bool {
        let first = self.buttons.is_empty();
        self.buttons.insert(button);
        first
    }

    /// Ignore late ups after capture loss. Clear the last button *before*
    /// ReleaseCapture synchronously sends WM_CAPTURECHANGED.
    pub(crate) fn release(&mut self, button: MouseButton) -> Option<bool> {
        if !self.buttons.contains(button) {
            return None;
        }
        self.buttons.remove(button);
        Some(self.buttons.is_empty())
    }

    pub(crate) fn cancel(&mut self) -> MouseButton {
        std::mem::take(&mut self.buttons)
    }
}

impl Cx {
    pub(crate) fn win32_input(&mut self, input: Win32Input) {
        match input {
            #[cfg(target_os = "windows")]
            Win32Input::Char(window_id, unit) => {
                if let Some(ch) = self.os.wm_char.push(window_id, unit) {
                    self.call_window_event_handler(window_id, &Event::TextInput(crate::event::TextInputEvent {
                        input: ch.to_string(),
                        was_paste: false,
                        replace_last: false,
                    }));
                }
            }
            Win32Input::MouseDown(e) => {
                self.fingers.process_tap_count(e.abs, e.time);
                self.fingers.mouse_down(e.button, e.window_id);
                self.call_event_handler(&Event::MouseDown(e));
            }
            Win32Input::MouseUp(e) => self.win32_mouse_up(e),
            Win32Input::CaptureLost { window_id, buttons, time } => {
                if self.fingers.first_mouse_button.is_some_and(|(_, owner)| owner != window_id) {
                    return;
                }
                self.fingers.cancel_mouse();
                for button in buttons {
                    self.win32_mouse_up(MouseUpEvent {
                        // Raw mouse handlers also need an off-target release, not a click.
                        abs: dvec2(-100000.0, -100000.0),
                        button,
                        window_id,
                        modifiers: Default::default(),
                        time,
                    });
                }
            }
        }
    }

    fn win32_mouse_up(&mut self, event: MouseUpEvent) {
        let button = event.button;
        self.call_event_handler(&Event::MouseUp(event));
        self.fingers.mouse_up(button);
        self.fingers.cycle_hover_area(live_id!(mouse).into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        area::{Area, RectArea}, draw_list::CxRectArea, event::Hit, makepad_math::Rect,
    };
    use std::{cell::{Cell, RefCell}, rc::Rc};

    #[test]
    fn wm_char_decodes_pairs_and_recovers_after_broken_sequences() {
        let mut decoder = WmChar::default();
        let window = WindowId(1, 0);
        let units = [0xdc00, 0xd800, 0x41, 0xdc00, 0xd801, 0x0d, 0xdc37,
            0xd800, 0xd801, 0xdc37, 0x20, 0xdbff, 0xdfff, 0xd55c];
        let text: String = units.into_iter().filter_map(|unit| decoder.push(window, unit)).collect();
        assert_eq!(text, "A\u{10437} \u{10ffff}한");
    }

    #[test]
    fn wm_char_never_joins_units_across_focus_or_reused_windows() {
        let mut decoder = WmChar::default();
        let window = WindowId(1, 0);
        assert_eq!(decoder.push(window, 0xd801), None);
        decoder.reset();
        assert_eq!(decoder.push(window, 0xdc37), None);
        assert_eq!(decoder.push(window, 0xd801), None);
        assert_eq!(decoder.push(WindowId(1, 1), 0xdc37), None);
        assert_eq!(decoder.push(window, 0xdc37), None);
        assert_eq!(decoder.push(window, 0xd801), None);
        assert_eq!(decoder.push(window, 0xdc37), Some('\u{10437}'));
    }

    #[test]
    fn release_capture_and_late_ups_cannot_deliver_twice() {
        let mut capture = MouseCapture::default();
        assert!(capture.press(MouseButton::SECONDARY));
        assert!(!capture.press(MouseButton::BACK));
        assert_eq!(capture.release(MouseButton::PRIMARY), None);
        assert_eq!(capture.release(MouseButton::BACK), Some(false));
        assert_eq!(capture.release(MouseButton::SECONDARY), Some(true));
        assert!(capture.cancel().is_empty());
        assert!(capture.press(MouseButton::PRIMARY));
        assert!(!capture.press(MouseButton::FORWARD));
        assert_eq!(capture.cancel(), MouseButton::PRIMARY | MouseButton::FORWARD);
        assert!(capture.cancel().is_empty());
        assert_eq!(capture.release(MouseButton::PRIMARY), None);
        assert_eq!(capture.release(MouseButton::FORWARD), None);
        assert!(capture.press(MouseButton::MIDDLE));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn deferred_capture_loss_cannot_cancel_a_new_drag() {
        use crate::os::window_state::{PendingWindowState, WindowStateChange};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut pending = PendingWindowState::default();
        let window_id = WindowId(1, 0);
        let button = MouseButton::PRIMARY;
        cx.fingers.mouse_down(button, window_id);
        pending.input(Win32Input::CaptureLost { window_id, buttons: button, time: 1.1 });
        pending.input(Win32Input::MouseDown(MouseDownEvent {
            abs: dvec2(5., 5.), button: MouseButton::BACK, window_id,
            modifiers: Default::default(), time: 1.2, handled: Default::default(),
        }));
        while let Some(WindowStateChange::Input(input)) = pending.pop_front() {
            cx.win32_input(input);
        }
        assert_eq!(cx.fingers.first_mouse_button, Some((MouseButton::BACK, window_id)));
    }

    #[test]
    fn capture_loss_ends_the_owning_drag_without_clicking_or_poisoning_the_next_click() {
        let target = Rc::new(Cell::new(Area::Empty));
        let area = target.clone();
        let releases = Rc::new(RefCell::new(Vec::new()));
        let seen = releases.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| {
            if let Hit::FingerUp(up) = event.hits(cx, area.get()) {
                seen.borrow_mut().push((up.window_id, up.tap_cancelled, up.is_over, up.was_tap()));
            }
        }));
        let list = cx.draw_lists.alloc();
        let draw_list = &mut cx.draw_lists[list.id()];
        let rect = Rect { pos: dvec2(0., 0.), size: dvec2(10., 10.) };
        draw_list.rect_areas.push(CxRectArea { rect, draw_clip: (rect.pos, rect.size) });
        target.set(Area::Rect(RectArea { draw_list_id: list.id(), rect_id: 0, redraw_id: draw_list.redraw_id }));
        let window_id = WindowId(2, 0);
        let button = MouseButton::SECONDARY;
        let abs = dvec2(5., 5.);
        let press = |cx: &mut Cx, time| {
            cx.win32_input(Win32Input::MouseDown(MouseDownEvent {
                abs, button, window_id, modifiers: Default::default(), time, handled: Default::default(),
            }));
        };
        press(&mut cx, 1.0);
        cx.win32_input(Win32Input::CaptureLost { window_id: WindowId(1, 0), buttons: button, time: 1.01 });
        assert!(cx.fingers.is_area_captured(target.get()));
        cx.win32_input(Win32Input::CaptureLost { window_id, buttons: button | MouseButton::PRIMARY, time: 1.02 });
        assert_eq!(cx.fingers.first_mouse_button, None);
        assert!(!cx.fingers.any_areas_captured());
        press(&mut cx, 1.1);
        assert_eq!(cx.fingers.tap_count(), 1);
        cx.win32_input(Win32Input::MouseUp(MouseUpEvent {
            abs, button, window_id, modifiers: Default::default(), time: 1.2,
        }));
        assert_eq!(*releases.borrow(), [
            (window_id, true, false, false),
            (window_id, false, true, true),
        ]);
    }
}
