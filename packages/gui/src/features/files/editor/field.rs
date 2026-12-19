//! A single-line text field drawn inside a custom view (find, replace, remote location),
//! Flutter `TextField` with `psessInputDecoration(size: sm)`: surface2 fill, 6px radius, 8px
//! inset, optional trailing status text.

use makepad_widgets::makepad_draw::event::DigitId;
use makepad_widgets::makepad_draw::text::selection::Cursor;
use makepad_widgets::text_input::{
    EditKind, TextEditShortcut, TextInputKeyCommand, normalize_input_lines,
};
use makepad_widgets::*;

use crate::common::paint::Font;
use crate::theme::{Palette, with_alpha};

use super::buffer::{Selection, TextBuffer};
use crate::features::files::kit::{Kit, rect, spec};

#[derive(Clone, Debug, PartialEq)]
pub enum FieldEvent {
    None,
    Changed,
    /// Enter (with Shift held?).
    Submitted {
        shift: bool,
    },
    Escaped,
}

pub struct TextField {
    pub buffer: TextBuffer,
    pub focused: bool,
    blink: super::Blink,
    scroll_x: f64,
    text_rect: Rect,
    font_size: f64,
    drag: TextSelectionController<usize>,
    touch_focus: Option<(DigitId, u64)>,
    frame: Rect,
    ime_id: u64,
    ime_area: Area,
    ime_caret_area: Area,
    show_actions: bool,
    selection_invalidated: bool,
    owns_selection: bool,
    handles: Option<TextSelectionHandles>,
    handles_revision: u64,
    touch_handles: bool,
    owner_draw_pos: DVec2,
    max_scroll_x: f64,
    scroll_follows_anchor: bool,
}

impl TextField {
    pub fn new(text: &str) -> TextField {
        let mut buffer = TextBuffer::new(normalize_input_lines(text, true).into_owned());
        let len = buffer.len();
        buffer.set_selection(Selection::caret(len));
        TextField {
            buffer,
            focused: false,
            blink: super::Blink::default(),
            scroll_x: 0.0,
            text_rect: Rect::default(),
            font_size: 14.0,
            drag: TextSelectionController::default(),
            touch_focus: None,
            frame: Rect::default(),
            ime_id: LiveId::unique().0,
            ime_area: Area::Empty,
            ime_caret_area: Area::Empty,
            show_actions: false,
            selection_invalidated: false,
            owns_selection: false,
            handles: None,
            handles_revision: 0,
            touch_handles: false,
            owner_draw_pos: DVec2::default(),
            max_scroll_x: 0.0,
            scroll_follows_anchor: false,
        }
    }

    pub fn text(&self) -> &str {
        self.buffer.text()
    }

    pub fn set_text(&mut self, text: &str) {
        self.buffer
            .set_text(normalize_input_lines(text, true).into_owned());
        let len = self.buffer.len();
        self.buffer.set_selection(Selection::caret(len));
        self.touch_focus = None;
        self.show_actions = false;
        // Finish the drag with the next Cx so a live magnifier is dismissed too.
        self.selection_invalidated = true;
        self.touch_handles = false;
    }

    pub fn select_all(&mut self) {
        self.touch_focus = None;
        let len = self.buffer.len();
        self.buffer.set_selection(Selection {
            anchor: 0,
            head: len,
        });
    }

    pub fn set_focused(&mut self, cx: &mut Cx, focused: bool) {
        self.focused = focused;
        if !focused {
            self.buffer.end_composition();
            self.drag.finish(cx);
            self.blink.disarm(cx);
        }
    }

    pub fn clear_selection(&mut self, cx: &mut Cx) {
        self.cancel_selection_handles(cx);
        if self.owns_selection {
            cx.clear_text_selection(self.ime_area);
        }
        self.owns_selection = false;
        self.buffer
            .set_selection(Selection::caret(self.buffer.selection.head));
        self.touch_focus = None;
        self.show_actions = false;
        self.selection_invalidated = false;
    }

    /// Draws the field in `frame` with `placeholder` and an optional trailing status.
    /// `ime_area` owns keyboard focus; the caret has separate IME avoidance geometry.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        cx: &mut Cx2d,
        kit: &mut Kit,
        frame: Rect,
        placeholder: &str,
        trailing: Option<&str>,
        font_size: f64,
        p: &Palette,
        ime_area: Area,
    ) {
        self.ime_area = ime_area;
        if self.selection_invalidated {
            self.cancel_selection_handles(cx);
            if self.owns_selection {
                cx.clear_text_selection(self.ime_area);
            }
            self.owns_selection = false;
            self.selection_invalidated = false;
        }
        if self.frame != frame {
            self.touch_focus = None;
        }
        self.font_size = font_size;
        self.frame = frame;
        self.owner_draw_pos = ime_area.rect(cx).pos;
        if self.handles_revision != self.buffer.revision || !self.focused {
            self.drag.finish(cx);
            if let Some(handles) = self.handles.as_mut() {
                handles.cancel(cx);
            }
        }
        self.handles_revision = self.buffer.revision;
        // Focus shows on the surface2 fill (border_accent is ~1.1:1 against it).
        let border = if self.focused { p.muted } else { p.surface2 };
        kit.outline(cx, frame, p.surface2, border, 1.0, 6.0);
        let trailing_w = match trailing {
            Some(text) if !text.is_empty() => {
                kit.measure(cx, spec(Font::Regular, font_size - 2.0, p.muted), text)
                    .x
                    + 8.0
            }
            _ => 0.0,
        };
        let text_rect = rect(
            frame.pos.x + 8.0,
            frame.pos.y,
            frame.size.x - 16.0 - trailing_w,
            frame.size.y,
        );
        self.text_rect = text_rect;
        if let Some(text) = trailing.filter(|t| !t.is_empty()) {
            let r = rect(
                frame.pos.x + frame.size.x - 8.0 - trailing_w + 8.0,
                frame.pos.y,
                trailing_w - 8.0,
                frame.size.y,
            );
            kit.text_in(
                cx,
                r,
                spec(Font::Regular, font_size - 2.0, p.muted),
                text,
                1.0,
            );
        }
        cx.begin_turtle(Walk::abs_rect(text_rect), Layout::default());
        let s = spec(Font::Regular, font_size, p.foreground);
        if self.buffer.is_empty() {
            kit.text_in(
                cx,
                text_rect,
                spec(Font::Regular, font_size, p.muted),
                placeholder,
                0.0,
            );
        }
        let laid = kit.layout(cx, s, self.buffer.text(), None);
        let sel = self.buffer.selection;
        let x_of = |index: usize| {
            if laid.rows.is_empty() {
                return 0.0;
            }
            let cursor = Cursor {
                index,
                prefer_next_row: index != sel.end(),
            };
            laid.cursor_to_position(cursor).x_in_lpxs as f64
        };
        if self.focused && !self.owns_selection && !sel.is_empty() && cx.has_key_focus(ime_area) {
            cx.claim_text_selection(ime_area);
            self.owns_selection = true;
        }
        let caret_x = x_of(sel.head);
        self.max_scroll_x = (laid.size_in_lpxs.width as f64 - text_rect.size.x + 2.0).max(0.0);
        if !self.drag.is_active()
            && !self
                .handles
                .as_ref()
                .is_some_and(TextSelectionHandles::is_dragging)
        {
            let reveal_x = if self.scroll_follows_anchor {
                x_of(sel.anchor)
            } else {
                caret_x
            };
            if reveal_x - self.scroll_x > text_rect.size.x - 2.0 {
                self.scroll_x = reveal_x - text_rect.size.x + 2.0;
            } else if reveal_x < self.scroll_x {
                self.scroll_x = reveal_x;
            }
        }
        self.scroll_x = self.scroll_x.clamp(0.0, self.max_scroll_x);
        let x0 = text_rect.pos.x - self.scroll_x;
        let h = laid.size_in_lpxs.height as f64;
        let y = text_rect.pos.y + (text_rect.size.y - h.max(font_size * 1.2)) / 2.0;
        if !sel.is_empty() {
            let (a, b) = (x_of(sel.start()), x_of(sel.end()));
            kit.fill(
                cx,
                rect(x0 + a, y, b - a, h.max(font_size * 1.2)),
                with_alpha(p.accent, 0.35),
                0.0,
            );
        }
        if !self.buffer.is_empty() {
            kit.draw_laidout(cx, s, dvec2(x0, y), &laid);
        }
        if let Some(index) = self.drag.drop_at() {
            let marker = rect(x0 + x_of(index), y, 2.0, h.max(font_size * 1.2));
            kit.fill(cx, marker, p.accent, 0.0);
        }
        if self.focused && !self.drag.is_moving_text() {
            let caret = rect(x0 + caret_x, y, 1.5, h.max(font_size * 1.2));
            self.blink.draw(cx, &mut kit.painter, caret, p.foreground);
            // KeyboardView avoids the supplied area's bottom, not the relative
            // caret position. Using the owner area would pan the whole file pane.
            cx.add_aligned_rect_area(&mut self.ime_caret_area, caret);
            self.update_text_input(cx);
            cx.show_text_ime_caret(
                self.ime_caret_area,
                Rect {
                    pos: dvec2(0.0, 0.0),
                    size: caret.size,
                },
            );
        } else {
            self.blink.disarm(cx);
        }
        cx.end_turtle();
        if self.focused && self.touch_handles {
            self.handles
                .get_or_insert_with(|| TextSelectionHandles::new(cx))
                .draw(
                    cx,
                    self.ime_area,
                    text_rect,
                    rect(x0 + x_of(sel.anchor), y, 1.5, h.max(font_size * 1.2)),
                    rect(x0 + caret_x, y, 1.5, h.max(font_size * 1.2)),
                    sel.is_empty(),
                    true,
                );
        }
        if self.focused
            && TextInteraction::is_mobile()
            && !self
                .handles
                .as_ref()
                .is_some_and(TextSelectionHandles::is_dragging)
            && (self.show_actions || (self.owns_selection && cx.text_actions_active(self.ime_area)))
        {
            self.show_actions = false;
            let a = x_of(sel.start());
            let b = x_of(sel.end());
            let anchor = rect(x0 + a, y, (b - a).max(1.5), h.max(font_size * 1.2))
                .clip((text_rect.pos, text_rect.pos + text_rect.size));
            if anchor.size.x > 0.0 && anchor.size.y > 0.0 {
                cx.show_text_actions(self.ime_area, anchor, self.buffer.text_actions(true));
            } else {
                cx.clear_text_selection(self.ime_area);
                cx.claim_text_selection(self.ime_area);
            }
        }
    }

    fn index_at(&self, cx: &mut Cx, kit: &mut Kit, abs: DVec2) -> usize {
        let s = spec(Font::Regular, self.font_size, Vec4::default());
        let laid = kit.layout(cx, s, self.buffer.text(), None);
        let x = (abs.x - self.text_rect.pos.x + self.scroll_x).max(0.0);
        laid.rows
            .first()
            .map(|row| row.x_in_lpxs_to_index(x as f32))
            .unwrap_or(0)
            .min(self.buffer.len())
    }

    fn update_text_input(&self, cx: &mut Cx) {
        cx.update_text_input(
            self.ime_area,
            self.ime_id,
            self.buffer.text(),
            self.buffer.selection.anchor,
            self.buffer.selection.head,
            false,
            false,
            true,
        );
    }

    fn selection_viewport(&self, cx: &Cx) -> (DVec2, Rect) {
        cx.text_selection_viewport(self.ime_area, self.owner_draw_pos, self.text_rect)
    }

    pub fn cancel_selection_handles(&mut self, cx: &mut Cx) {
        self.drag.finish(cx);
        self.show_actions = false;
        if let Some(handles) = self.handles.as_mut() {
            handles.cancel(cx);
        }
        self.touch_handles = false;
    }

    /// Handle events are routed before ordinary owner hits, including frame-driven
    /// scrolling with a stationary pointer outside the field.
    pub fn handle_selection_handles(&mut self, cx: &mut Cx, kit: &mut Kit, event: &Event) -> bool {
        if self.selection_invalidated
            || !self.focused
            || self.handles_revision != self.buffer.revision
        {
            self.cancel_selection_handles(cx);
            return false;
        }
        if self.drag.is_active() {
            let (shift, viewport) = self.selection_viewport(cx);
            if let Some((point, delta)) = self.drag.frame(cx, event, viewport) {
                let old_scroll = self.scroll_x;
                self.scroll_x = (self.scroll_x + delta.x).clamp(0.0, self.max_scroll_x);
                if self.scroll_x == old_scroll {
                    self.drag.stop_scroll();
                    return false;
                }
                let selection = self.buffer.selection;
                let index = self.index_at(cx, kit, point - shift);
                self.buffer.extend_pointer(&mut self.drag, index);
                if self.buffer.selection != selection {
                    self.blink.restart(cx);
                    self.update_text_input(cx);
                }
                return true;
            }
        }
        let Some(action) = self
            .handles
            .as_mut()
            .and_then(|handles| handles.handle_event(cx, event, self.ime_area))
        else {
            return false;
        };
        self.touch_focus = None;
        self.drag.finish(cx);
        self.show_actions = false;
        if action.phase != TextHandlePhase::Cancel {
            self.scroll_x = (self.scroll_x + action.scroll.x).clamp(0.0, self.max_scroll_x);
            let (shift, _) = self.selection_viewport(cx);
            let index = self.index_at(cx, kit, action.abs - shift);
            self.buffer.move_selection_handle(action.endpoint, index);
            self.scroll_follows_anchor = action.endpoint == TextHandleEndpoint::Anchor;
            self.blink.restart(cx);
            self.update_text_input(cx);
            self.show_actions =
                action.phase == TextHandlePhase::End && TextInteraction::is_mobile();
        }
        true
    }

    pub fn cancel_touch_focus(&mut self) {
        self.touch_focus = None;
    }

    /// Owners route the captured gesture here even before this field has focus.
    pub fn wants_touch_focus(&self, hit: &Hit) -> bool {
        match hit {
            Hit::FingerUp(fe) => {
                self.touch_focus == Some((fe.digit_id, self.buffer.revision))
                    && fe.is_over
                    && fe.was_tap()
                    && self.frame.contains(fe.abs)
            }
            Hit::FingerLongPress(fe) => {
                self.touch_focus == Some((fe.digit_id, self.buffer.revision))
                    && self.frame.contains(fe.abs)
            }
            _ => false,
        }
    }

    pub fn observe_event(&mut self, event: &Event) {
        if matches!(event, Event::KeyFocus(_)) {
            self.touch_focus = None;
        }
        if matches!(event, Event::TouchUpdate(update) if update.cancelled)
            || matches!(
                event,
                Event::Pause | Event::Background | Event::Shutdown | Event::AppLostFocus
            )
        {
            self.touch_focus = None;
            self.show_actions = false;
        }
    }

    fn claim_pointer(&mut self, cx: &mut Cx) {
        cx.claim_text_selection(self.ime_area);
        self.owns_selection = true;
        self.show_actions = false;
        self.scroll_follows_anchor = false;
    }

    pub fn handle_hit(&mut self, cx: &mut Cx, kit: &mut Kit, hit: &Hit) -> FieldEvent {
        if self.selection_invalidated {
            self.cancel_selection_handles(cx);
            if self.owns_selection {
                cx.clear_text_selection(self.ime_area);
            }
            self.owns_selection = false;
            self.selection_invalidated = false;
        }
        let (revision, selection) = (self.buffer.revision, self.buffer.selection);
        let mut event = FieldEvent::None;
        match hit {
            Hit::FingerDown(fe) if fe.device.mouse_button().is_some_and(|b| b.is_secondary()) => {
                self.cancel_selection_handles(cx);
                self.touch_focus = None;
                let index = self.index_at(cx, kit, fe.abs);
                self.claim_pointer(cx);
                self.buffer.context_click(index);
                let (shift, _) = self.selection_viewport(cx);
                cx.show_text_context_menu(
                    self.ime_area,
                    fe.abs + shift,
                    self.buffer.text_actions(true),
                );
            }
            Hit::FingerDown(fe) if fe.device.is_primary_hit() => {
                self.touch_focus = fe
                    .device
                    .is_touch()
                    .then_some((fe.digit_id, self.buffer.revision));
                if fe.device.is_touch() {
                    self.drag.finish(cx);
                    return FieldEvent::None;
                }
                self.cancel_selection_handles(cx);
                self.claim_pointer(cx);
                let index = self.index_at(cx, kit, fe.abs);
                let (shift, _) = self.selection_viewport(cx);
                self.handles_revision = self.buffer.revision;
                self.buffer.begin_mouse_pointer(
                    &mut self.drag,
                    fe,
                    shift,
                    index,
                    self.text_rect.contains(fe.abs),
                );
            }
            Hit::FingerLongPress(fe) if self.wants_touch_focus(hit) => {
                self.touch_focus = None;
                self.touch_handles = TextInteraction::is_mobile();
                let unit = TextSelectionUnit::Word;
                self.claim_pointer(cx);
                let index = self.index_at(cx, kit, fe.abs);
                let initial = self.buffer.place_pointer(index, unit, false);
                let (shift, _) = self.selection_viewport(cx);
                self.drag.begin(fe.abs + shift, true, unit, initial);
                self.show_actions = TextInteraction::is_mobile();
                if !self.show_actions {
                    cx.show_text_context_menu(
                        self.ime_area,
                        fe.abs + shift,
                        self.buffer.text_actions(true),
                    );
                }
            }
            Hit::FingerMove(fe) => {
                if fe.device.is_touch() && (!fe.is_over || !self.frame.contains(fe.abs)) {
                    self.touch_focus = None;
                }
                if self.drag.is_active() {
                    let (shift, viewport) = self.selection_viewport(cx);
                    if let Some(point) = self.drag.pointer(cx, fe.abs + shift, viewport) {
                        self.show_actions = false;
                        let index = self.index_at(cx, kit, point - shift);
                        self.buffer.extend_pointer(&mut self.drag, index);
                    }
                }
            }
            Hit::FingerUp(fe) => {
                if self.drag.is_moving_text()
                    && self.focused
                    && self.ime_area.is_valid(cx)
                    && self.frame.contains(fe.abs)
                {
                    self.buffer
                        .release_move(cx, &mut self.drag, fe, self.handles_revision);
                } else if self.wants_touch_focus(hit) {
                    self.touch_handles = TextInteraction::is_mobile();
                    cx.clear_text_selection(self.ime_area);
                    self.claim_pointer(cx);
                    let index = self.index_at(cx, kit, fe.abs);
                    self.buffer.place_pointer(
                        index,
                        TextSelectionUnit::from_taps(fe.tap_count),
                        false,
                    );
                    if TextInteraction::is_mobile() && !self.buffer.selection.is_empty() {
                        self.show_actions = true;
                    }
                }
                self.touch_focus = None;
                if TextInteraction::is_mobile() && self.drag.is_touch() {
                    self.show_actions = true;
                }
                self.drag.finish(cx);
            }
            Hit::KeyDown(ke) if ke.key_code == KeyCode::Escape && self.drag.is_moving_text() => {
                self.drag.finish(cx);
            }
            Hit::KeyDown(ke) if !self.buffer.is_composing() => {
                let m = ke.modifiers;
                if let Some(shortcut) = TextEditShortcut::resolve(ke.key_code, m) {
                    self.cancel_selection_handles(cx);
                    self.touch_focus = None;
                    self.buffer.handle_shortcut(shortcut, true);
                    if matches!(shortcut, TextEditShortcut::SelectAll) {
                        self.touch_handles = TextInteraction::is_mobile();
                        self.show_actions = self.touch_handles && !self.buffer.selection.is_empty();
                    }
                } else if let Some(command) =
                    TextInputKeyCommand::resolve(ke.key_code, m, cfg!(target_vendor = "apple"))
                {
                    self.cancel_selection_handles(cx);
                    self.buffer.handle_edit_key(command, m.shift, true);
                } else {
                    match ke.key_code {
                        KeyCode::ReturnKey | KeyCode::NumpadEnter
                            if !m.control && !m.logo && !m.alt =>
                        {
                            return FieldEvent::Submitted { shift: m.shift };
                        }
                        KeyCode::Escape => return FieldEvent::Escaped,
                        _ => {}
                    }
                }
            }
            Hit::TextIme(edit) => {
                self.buffer.apply_ime(edit, true);
                if self.drag.is_moving_text()
                    && (self.buffer.is_composing() || self.buffer.selection != selection)
                {
                    self.drag.finish(cx);
                }
            }
            Hit::TextInput(te) => {
                let text = normalize_input_lines(&te.input, true);
                if !text.is_empty() {
                    self.buffer.insert(
                        &text,
                        if te.was_paste {
                            EditKind::Other
                        } else {
                            EditKind::Insert
                        },
                    );
                }
            }
            Hit::TextCopy(ce) if !self.buffer.selection.is_empty() => {
                *ce.response.borrow_mut() = Some(self.buffer.selected_text().to_owned());
            }
            Hit::TextCut(ce) if !self.buffer.selection.is_empty() => {
                *ce.response.borrow_mut() = Some(self.buffer.selected_text().to_owned());
                self.buffer.insert("", EditKind::Other);
            }
            Hit::KeyFocusLost(_) => {
                self.set_focused(cx, false);
                self.clear_selection(cx);
            }
            _ => {}
        }
        if self.buffer.selection != selection && !self.buffer.selection.is_empty() {
            cx.claim_text_selection(self.ime_area);
            self.owns_selection = true;
        }
        if self.buffer.revision != revision {
            self.drag.finish(cx);
            event = FieldEvent::Changed;
        }
        if self.buffer.revision != revision || self.buffer.selection != selection {
            self.scroll_follows_anchor = false;
            if self.focused {
                self.blink.restart(cx);
            }
        }
        if self.focused {
            self.update_text_input(cx);
        }
        event
    }
}

#[cfg(test)]
pub(super) mod touch_tests {
    use super::*;
    use makepad_widgets::makepad_draw::event::{TextImeEvent, TouchUpdateEvent};

    pub fn down() -> Hit {
        Hit::FingerDown(FingerDownEvent {
            window_id: WindowId(0, 0),
            abs: dvec2(5.0, 5.0),
            digit_id: live_id_num!(touch, 1).into(),
            device: DigitDevice::Touch { uid: 1 },
            tap_count: 2,
            modifiers: KeyModifiers::default(),
            time: 0.0,
            rect: rect(0.0, 0.0, 100.0, 100.0),
        })
    }

    pub fn up() -> FingerUpEvent {
        FingerUpEvent {
            window_id: WindowId(0, 0),
            abs: dvec2(5.0, 5.0),
            abs_start: dvec2(5.0, 5.0),
            capture_time: 0.0,
            time: 0.1,
            digit_id: live_id_num!(touch, 1).into(),
            device: DigitDevice::Touch { uid: 1 },
            has_long_press_occurred: false,
            tap_cancelled: false,
            tap_count: 2,
            modifiers: KeyModifiers::default(),
            rect: rect(0.0, 0.0, 100.0, 100.0),
            is_over: true,
            is_sweep: false,
        }
    }

    pub fn moved_out() -> Hit {
        Hit::FingerMove(FingerMoveEvent {
            window_id: WindowId(0, 0),
            abs: dvec2(-1.0, 5.0),
            abs_start: dvec2(5.0, 5.0),
            digit_id: live_id_num!(touch, 1).into(),
            device: DigitDevice::Touch { uid: 1 },
            tap_count: 2,
            modifiers: KeyModifiers::default(),
            time: 0.05,
            rect: rect(0.0, 0.0, 100.0, 100.0),
            is_over: true,
        })
    }

    pub fn cancel() -> Event {
        Event::TouchUpdate(TouchUpdateEvent {
            window_id: WindowId(0, 0),
            time: 0.05,
            modifiers: KeyModifiers::default(),
            touches: Vec::new(),
            cancelled: true,
        })
    }
    #[test]
    fn single_line_ime_composition_submits_exact_path_and_paste_stays_text() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut kit = Kit::new(&mut cx);
        let mut field = TextField::new("/home/");
        for (revision, text, composing) in [
            (1, "/home/ㅎ", Some((6, 7))),
            (2, "/home/한", Some((6, 7))),
            (3, "/home/한", None),
        ] {
            let event = field.handle_hit(
                &mut cx,
                &mut kit,
                &Hit::TextIme(TextImeEvent::new(
                    1,
                    revision,
                    text.into(),
                    (7, 7),
                    composing,
                )),
            );
            assert_ne!(event, FieldEvent::Submitted { shift: false });
        }
        // Android editor actions are translated to the same Return as hardware.
        for key_code in [KeyCode::ReturnKey, KeyCode::NumpadEnter] {
            assert_eq!(
                field.handle_hit(
                    &mut cx,
                    &mut kit,
                    &Hit::KeyDown(KeyEvent {
                        key_code,
                        ..Default::default()
                    })
                ),
                FieldEvent::Submitted { shift: false }
            );
            assert_eq!(field.text(), "/home/한");
        }
        assert_eq!(
            field.handle_hit(
                &mut cx,
                &mut kit,
                &Hit::TextInput(TextInputEvent {
                    input: "\nnext\r\nline".into(),
                    was_paste: true,
                    replace_last: false,
                })
            ),
            FieldEvent::Changed
        );
        assert_eq!(field.text(), "/home/한 next line");
        assert_eq!(
            field.handle_hit(
                &mut cx,
                &mut kit,
                &Hit::TextIme(TextImeEvent::new(1, 4, "a\nb".into(), (3, 3), None))
            ),
            FieldEvent::Changed
        );
        assert_eq!(field.text(), "a b");
    }

    #[test]
    fn single_line_field_normalizes_whitespace_paste_and_ime_selection_identically() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut kit = Kit::new(&mut cx);
        let mut field = TextField::new("a\r\nb\rc");
        assert_eq!(field.text(), "a b c");
        field.set_text("a\r\n한");
        assert_eq!(field.text(), "a 한");
        field.buffer.set_selection(Selection::caret(1));
        let paste = Hit::TextInput(TextInputEvent {
            input: " \r\n\t".into(),
            was_paste: true,
            replace_last: false,
        });
        assert_eq!(
            field.handle_hit(&mut cx, &mut kit, &paste),
            FieldEvent::Changed
        );
        assert_eq!(field.text(), "a  \t 한");
        assert_eq!(field.buffer.selection, Selection::caret(4));
        assert!(field.buffer.undo());
        let ime = Hit::TextIme(TextImeEvent::new(1, 1, "a \r\n\t 한".into(), (5, 5), None));
        assert_eq!(
            field.handle_hit(&mut cx, &mut kit, &ime),
            FieldEvent::Changed
        );
        assert_eq!(field.text(), "a  \t 한");
        assert_eq!(field.buffer.selection, Selection::caret(4));
        assert_eq!(field.handle_hit(&mut cx, &mut kit, &ime), FieldEvent::None);
        assert!(field.buffer.undo());
        assert_eq!(field.text(), "a 한");
        assert!(!field.buffer.undo());
    }

    #[test]
    fn field_drop_replaces_the_path_once_and_escape_keeps_editing() {
        if TextInteraction::is_mobile() {
            return;
        }
        let mut cx = Cx::new(Box::new(|_, _| {}));
        crate::app::App::register_main_module(&mut cx);
        crate::app::live_design(&mut cx);
        cx.live_expand();
        cx.live_scan_dependencies();
        cx.native_load_dependencies();
        let module = Kit::live_type_info(&mut cx).module_id;
        let mut kit = Kit::new_from_module(&mut cx, module, live_id!(FilesKit)).unwrap();
        let list = DrawList::new(&mut cx);
        let frame = rect(0.0, 0.0, 200.0, 30.0);
        cx.draw_lists[list.id()].rect_areas.push(CxRectArea {
            rect: frame,
            draw_clip: (frame.pos, frame.pos + frame.size),
        });
        let mut field = TextField::new("home/한글");
        field.ime_area = Area::Rect(RectArea {
            draw_list_id: list.id(),
            rect_id: 0,
            redraw_id: cx.draw_lists[list.id()].redraw_id,
        });
        field.focused = true;
        field.frame = frame;
        field.text_rect = frame;
        let selected = Selection {
            anchor: 5,
            head: 11,
        };
        field.buffer.set_selection(selected);
        let mut release = up();
        release.device = DigitDevice::Mouse {
            button: MouseButton::PRIMARY,
        };
        release.abs = dvec2(0.0, 10.0);
        for key_code in [KeyCode::Escape, KeyCode::Control] {
            let start = dvec2(60.0, 10.0);
            assert!(field.drag.begin_move(start, (5, 11), 8));
            let Hit::FingerMove(mut motion) = moved_out() else {
                unreachable!()
            };
            motion.abs_start = start;
            motion.abs = release.abs;
            motion.device = release.device.clone();
            field.handle_hit(&mut cx, &mut kit, &Hit::FingerMove(motion));
            assert_eq!(field.buffer.selection, selected);
            assert_eq!(field.drag.drop_at(), Some(0));
            let key = Hit::KeyDown(KeyEvent {
                key_code,
                ..Default::default()
            });
            assert_eq!(field.handle_hit(&mut cx, &mut kit, &key), FieldEvent::None);
            release.modifiers.control = key_code == KeyCode::Control;
            let event = field.handle_hit(&mut cx, &mut kit, &Hit::FingerUp(release.clone()));
            if key_code == KeyCode::Escape {
                assert_eq!(event, FieldEvent::None);
                assert_eq!(field.text(), "home/한글");
                assert_eq!(field.buffer.selection, selected);
            } else {
                assert_eq!(event, FieldEvent::Changed);
                assert_eq!(field.text(), "한글home/한글");
                assert_eq!(field.buffer.selected_text(), "한글");
                assert!(field.buffer.undo());
                assert_eq!(field.text(), "home/한글");
                assert_eq!(field.buffer.selection, selected);
            }
        }
    }

    #[test]
    fn field_redo_accepts_both_pc_shortcuts_but_not_altgr_or_ime_confirmation() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut kit = Kit::new(&mut cx);
        let mut field = TextField::new("/old");
        field.select_all();
        field.buffer.insert("/새", EditKind::Other);
        let key = |key_code, shift, alt| {
            Hit::KeyDown(KeyEvent {
                key_code,
                modifiers: KeyModifiers {
                    control: true,
                    shift,
                    alt,
                    ..Default::default()
                },
                ..Default::default()
            })
        };
        for (code, shift) in [(KeyCode::KeyY, false), (KeyCode::KeyZ, true)] {
            field.handle_hit(&mut cx, &mut kit, &key(KeyCode::KeyZ, false, false));
            assert_eq!(field.buffer.selected_text(), "/old");
            field.handle_hit(&mut cx, &mut kit, &key(code, shift, true));
            assert_eq!(field.buffer.selected_text(), "/old");
            field.handle_hit(&mut cx, &mut kit, &key(code, shift, false));
            assert_eq!(field.text(), "/새");
        }
        field.buffer.apply_ime(
            &TextImeEvent::new(1, 1, "/새ㅎ".into(), (3, 3), Some((2, 3))),
            true,
        );
        field.handle_hit(&mut cx, &mut kit, &key(KeyCode::KeyZ, false, false));
        let enter = Hit::KeyDown(KeyEvent {
            key_code: KeyCode::ReturnKey,
            ..Default::default()
        });
        assert_eq!(
            field.handle_hit(&mut cx, &mut kit, &enter),
            FieldEvent::None
        );
        assert_eq!(field.text(), "/새ㅎ");
        assert!(field.buffer.is_composing());
    }

    #[test]
    fn manual_field_defers_even_double_tap_selection_until_inside_release() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut kit = Kit::new(&mut cx);
        let mut field = TextField::new("한글 text");
        field.frame = rect(0.0, 0.0, 100.0, 100.0);
        let selection = field.buffer.selection;
        assert!(!field.wants_touch_focus(&Hit::FingerUp(up())));
        field.handle_hit(&mut cx, &mut kit, &down());
        assert!(!field.focused);
        assert_eq!(field.buffer.selection, selection);
        assert!(field.wants_touch_focus(&Hit::FingerUp(up())));
        let mut outside = up();
        // The owner's pane still contains the release, but the field does not.
        outside.abs.x = -1.0;
        field.handle_hit(&mut cx, &mut kit, &Hit::FingerUp(outside));
        assert!(!field.focused);
        assert_eq!(field.buffer.selection, selection);
        assert!(!field.wants_touch_focus(&Hit::FingerUp(up())));
    }

    #[test]
    fn manual_field_rejects_stale_cancelled_and_returned_gestures() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut kit = Kit::new(&mut cx);
        for transition in 0..7 {
            let mut field = TextField::new("한글 text");
            field.frame = rect(0.0, 0.0, 100.0, 100.0);
            field.handle_hit(&mut cx, &mut kit, &down());
            let mut release = up();
            match transition {
                0 => {
                    field.handle_hit(&mut cx, &mut kit, &moved_out());
                }
                1 => field.observe_event(&cancel()),
                2 => field.set_text("new model"),
                3 => field.observe_event(&Event::KeyFocus(KeyFocusEvent {
                    prev: Area::Empty,
                    focus: Area::Empty,
                })),
                4 => field.frame.pos.x = 20.0,
                5 => release.tap_cancelled = true,
                _ => field.buffer.insert("model edit", EditKind::Other),
            }
            let selection = field.buffer.selection;
            assert!(!field.wants_touch_focus(&Hit::FingerUp(release.clone())));
            field.handle_hit(&mut cx, &mut kit, &Hit::FingerUp(release));
            assert!(!field.focused);
            assert_eq!(field.buffer.selection, selection);
        }
    }
}
