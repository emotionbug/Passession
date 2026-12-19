//! Xlib runs XIM callbacks inside event filtering, lookup and IC lifecycle calls.
//! Copy native edits into a window-scoped queue; only the outer loop may call Cx.

use super::{
    x11_sys as x,
    xlib_app::{get_xlib_app_global, XlibApp},
    xlib_event::XlibEvent,
    xlib_window::XlibWindow,
};
use crate::{event::KeyCode, ime_composer::CompositionUpdate, window::WindowId};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::VecDeque,
    ffi::{c_char, c_int, c_ulong, CStr},
    ptr,
    rc::Rc,
    slice,
};

const END: *const c_char = ptr::null();

#[derive(Default)]
pub(super) struct Events {
    pending: RefCell<VecDeque<(WindowId, CompositionUpdate)>>,
    disconnected: Cell<bool>,
}

impl Events {
    pub(super) unsafe fn open(&self, display: *mut x::Display) -> x::XIM {
        let im = x::XOpenIM(display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        if !im.is_null() {
            let callback = x::XIMCallback {
                client_data: ptr::from_ref(self).cast_mut().cast(),
                callback: disconnected,
            };
            x::XSetIMValues(im, c"destroyCallback".as_ptr(), &callback, END);
        }
        im
    }

    fn discard(&self, id: WindowId) {
        self.pending.borrow_mut().retain(|(owner, _)| *owner != id);
    }

    // XIM often sends an empty DRAW and DONE on separate ClientMessages
    // before the keycode-zero COMMIT. Only delay that trailing clear. An
    // actual deletion (e.g. Backspace) still takes effect before painting.
    fn pop(&self, flush: bool) -> Option<(WindowId, CompositionUpdate)> {
        let mut pending = self.pending.borrow_mut();
        if !flush && pending.len() == 1 && pending[0].1.ended {
            return None;
        }
        pending.pop_front()
    }
}

unsafe extern "C" fn disconnected(_: x::XIM, data: x::XPointer, _: x::XPointer) {
    // Xlib frees the IM and every IC itself when the server goes away.
    (*data.cast::<Events>()).disconnected.set(true);
}

impl XlibApp {
    pub(super) fn drain_xim(&mut self, flush: bool) {
        if self.xim_events.disconnected.replace(false) {
            self.xim = ptr::null_mut();
            for &window in self.window_map.values() {
                let window = unsafe { &mut *window };
                window.xic = None;
                if let Some(callbacks) = window.ime.callbacks.take() {
                    callbacks.borrow_mut().done();
                }
            }
        }
        while !self.display.is_null() {
            let Some((id, update)) = self.xim_events.pop(flush) else { break };
            self.do_callback(XlibEvent::TextComposition(id, update));
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct InputContext {
    focused: bool,
    enabled: bool,
    // The allocation, not the movable window or a stack frame, is XIC client_data.
    callbacks: Option<Rc<RefCell<Preedit>>>,
}

impl InputContext {
    pub(super) fn composing(&self) -> bool {
        self.callbacks.as_ref().is_some_and(|state| state.borrow().active)
    }

    pub(super) fn filtered_press(&self, event: &x::XKeyEvent, was_composing: bool) {
        let Some(callbacks) = &self.callbacks else { return };
        let mut preedit = callbacks.borrow_mut();
        preedit.set_filtered(event.keycode, true);
        // IBus can return a key *after* sending an empty draw, done and commit.
        // Remember the initiating press, not a blanket "drop the next Return".
        preedit.pending_press = Some(FilteredPress {
            keycode: event.keycode,
            time: event.time,
            composing: was_composing || preedit.active,
            committed: false,
        });
    }

    pub(super) fn owns_press(&self, event: &x::XKeyEvent, code: &KeyCode, shortcut: bool) -> bool {
        let Some(callbacks) = &self.callbacks else { return false };
        let mut preedit = callbacks.borrow_mut();
        let forwarded = preedit.pending_press.take_if(|press| {
            press.keycode == event.keycode && (event.time == press.time || event.time == 0)
        });
        let enter = matches!(code, KeyCode::ReturnKey | KeyCode::NumpadEnter);
        // XIM_COMMIT is delivered before a forwarded Return. DONE alone can
        // also mean cancellation, which must not send the remaining draft.
        let composing = preedit.active
            || forwarded.is_some_and(|press| press.composing && !(enter && press.committed));
        let editing = matches!(
            code,
            KeyCode::Backspace
                | KeyCode::Delete
                | KeyCode::Tab
                | KeyCode::ArrowLeft
                | KeyCode::ArrowRight
                | KeyCode::ArrowUp
                | KeyCode::ArrowDown
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::PageUp
                | KeyCode::PageDown
        );
        let owned = !shortcut && composing && (enter || *code == KeyCode::Escape || editing);
        preedit.set_filtered(event.keycode, owned);
        owned
    }

    pub(super) fn owns_release(&self, event: &x::XKeyEvent) -> bool {
        let Some(callbacks) = &self.callbacks else { return false };
        let mut preedit = callbacks.borrow_mut();
        preedit.pending_press.take_if(|press| press.keycode == event.keycode);
        preedit.set_filtered(event.keycode, false)
    }
}

impl XlibWindow {
    pub fn set_ime_target(&mut self, enabled: bool, reset: bool) {
        self.sync_ime(enabled, self.ime.focused, reset);
    }

    pub(super) fn set_ime_focus(&mut self, focused: bool) {
        self.sync_ime(self.ime.enabled, focused, false);
    }

    fn sync_ime(&mut self, enabled: bool, focused: bool, reset: bool) {
        if !reset && (self.ime.enabled, self.ime.focused) == (enabled, focused) {
            return;
        }
        self.ime.enabled = enabled;
        self.ime.focused = focused;
        self.release_ime();
        // XCreateIC itself registers a key filter. Do not let Hangul consume keys
        // intended for a non-editor, even before the first XSetICFocus.
        if !enabled || !focused {
            return;
        }
        let Some(window) = self.window else { return };
        let app = get_xlib_app_global();
        if app.xim.is_null() {
            return;
        }
        let preedit = Rc::new(RefCell::new(Preedit::new(self.window_id, app.xim_events.clone())));
        unsafe {
            let Some((ic, inline)) = create_ic(app.xim, window, &preedit) else { return };
            self.xic = Some(ic);
            self.ime.callbacks = inline.then_some(preedit);
            x::XSetICFocus(ic);
        }
        self.apply_ime_spot();
    }

    pub(super) fn release_ime(&mut self) {
        let Some(ic) = self.xic.take() else { return };
        // An IBus reset/focus-out can itself commit the old syllable. Retire the
        // protocol IC ID as well, so even asynchronous replies can't edit the next field.
        let callbacks = self.ime.callbacks.take();
        unsafe {
            let discarded = x::Xutf8ResetIC(ic);
            if !discarded.is_null() {
                x::XFree(discarded.cast());
            }
            x::XUnsetICFocus(ic);
            x::XDestroyIC(ic);
        }
        if let Some(callbacks) = callbacks {
            callbacks.borrow().events.discard(self.window_id);
        }
    }

    pub(super) unsafe fn lookup(&self, event: &mut x::XKeyEvent) -> Option<String> {
        let mut local = [0u8; 64];
        let mut keysym = 0;
        let text = if let Some(ic) = self.xic {
            let mut status = 0;
            let mut read = |buffer: &mut [u8]| {
                let count = x::Xutf8LookupString(
                    ic,
                    event,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as c_int,
                    &mut keysym,
                    &mut status,
                );
                (count, status)
            };
            let (count, status) = read(&mut local);
            if status == x::XBufferOverflow && count > local.len() as c_int {
                let mut overflow = vec![0u8; count as usize];
                let (written, status) = read(&mut overflow);
                if !matches!(status, x::XLookupChars | x::XLookupBoth)
                    || written as usize > overflow.len()
                {
                    return None;
                }
                overflow.truncate(written as usize);
                String::from_utf8(overflow).ok()?
            } else {
                if !matches!(status, x::XLookupChars | x::XLookupBoth) {
                    return None;
                }
                let bytes = local.get(..count as usize)?;
                if bytes.first()?.is_ascii_control() {
                    return None;
                }
                std::str::from_utf8(bytes).ok()?.to_owned()
            }
        } else {
            if event.keycode == 0 {
                return None;
            }
            let count = x::XLookupString(
                event,
                local.as_mut_ptr().cast(),
                local.len() as c_int,
                &mut keysym,
                ptr::null_mut(),
            );
            // Core XLookupString, unlike Xutf8LookupString, returns Latin-1.
            let bytes = local.get(..count as usize)?;
            if bytes.first()?.is_ascii_control() {
                return None;
            }
            bytes.iter().copied().map(char::from).collect()
        };
        if text.chars().next()?.is_control() {
            return None;
        }
        // Xlib delivers XIM_COMMIT as a keycode-zero KeyPress. Ordinary printable
        // keys and non-callback IMs keep the existing TextInput path.
        if event.keycode == 0 {
            if let Some(callbacks) = &self.ime.callbacks {
                callbacks.borrow_mut().commit(text);
                return None;
            }
        }
        Some(text)
    }

    pub(super) fn apply_ime_spot(&self) {
        let Some(ic) = self.xic else { return };
        let dpi = self.last_window_geom.dpi_factor;
        let point = [(self.ime_spot.x * dpi) as i16, (self.ime_spot.y * dpi) as i16];
        unsafe {
            let list = x::XVaCreateNestedList(0, c"spotLocation".as_ptr(), point.as_ptr(), END);
            if !list.is_null() {
                // Some callback-style servers also accept a candidate-list position.
                x::XSetICValues(ic, c"preeditAttributes".as_ptr(), list, END);
                x::XFree(list);
            }
        }
    }
}

unsafe fn create_ic(
    im: x::XIM,
    window: x::Window,
    preedit: &Rc<RefCell<Preedit>>,
) -> Option<(x::XIC, bool)> {
    let mut styles: *mut x::XIMStyles = ptr::null_mut();
    let error = x::XGetIMValues(im, c"queryInputStyle".as_ptr(), &mut styles, END);
    let supported = match styles.as_ref() {
        Some(list) if error.is_null() && !list.supported_styles.is_null() => {
            slice::from_raw_parts(list.supported_styles, list.count_styles as usize)
        }
        _ => &[],
    };
    let fallback = x::XIMPreeditNothing | x::XIMStatusNothing;
    let mut result = None;
    for style in [
        x::XIMPreeditCallbacks | x::XIMStatusNothing,
        x::XIMPreeditCallbacks | x::XIMStatusNone,
        fallback,
        x::XIMPreeditNothing | x::XIMStatusNone,
        x::XIMPreeditNone | x::XIMStatusNothing,
        x::XIMPreeditNone | x::XIMStatusNone,
    ] {
        if !(supported.contains(&c_ulong::from(style))
            || (supported.is_empty() && style == fallback))
        {
            continue;
        }
        let inline = style & x::XIMPreeditCallbacks != 0;
        let ic = if inline {
            // XCreateIC copies the callback descriptors, but retains their client_data.
            let callback = |callback: x::XICProc| x::XICCallback {
                client_data: Rc::as_ptr(preedit).cast_mut().cast(),
                callback,
            };
            let start = callback(start);
            let draw = callback(draw);
            let caret = callback(caret);
            let done = callback(done);
            let list = x::XVaCreateNestedList(
                0,
                c"preeditStartCallback".as_ptr(),
                &start,
                c"preeditDrawCallback".as_ptr(),
                &draw,
                c"preeditCaretCallback".as_ptr(),
                &caret,
                c"preeditDoneCallback".as_ptr(),
                &done,
                END,
            );
            if list.is_null() {
                continue;
            }
            let ic = x::XCreateIC(
                im,
                x::XNInputStyle.as_ptr(),
                c_ulong::from(style),
                x::XNClientWindow.as_ptr(),
                window,
                x::XNFocusWindow.as_ptr(),
                window,
                c"preeditAttributes".as_ptr(),
                list,
                END,
            );
            x::XFree(list);
            ic
        } else {
            x::XCreateIC(
                im,
                x::XNInputStyle.as_ptr(),
                c_ulong::from(style),
                x::XNClientWindow.as_ptr(),
                window,
                x::XNFocusWindow.as_ptr(),
                window,
                END,
            )
        };
        if !ic.is_null() {
            result = Some((ic, inline));
            break;
        }
    }
    if !styles.is_null() {
        x::XFree(styles.cast());
    }
    result
}

struct FilteredPress {
    keycode: u32,
    time: x::Time,
    composing: bool,
    committed: bool,
}

// XIM offsets count characters, not UTF-8 bytes or the editor's UTF-16 units.
struct Preedit {
    owner: WindowId,
    events: Rc<Events>,
    text: String,
    cursor: usize,
    active: bool,
    pending_press: Option<FilteredPress>,
    filtered: [u64; 4],
}

impl Preedit {
    fn new(owner: WindowId, events: Rc<Events>) -> Self {
        Self {
            owner,
            events,
            text: String::new(),
            cursor: 0,
            active: false,
            pending_press: None,
            filtered: [0; 4],
        }
    }

    // X keycodes are eight bits. An IM can forward a release without forwarding
    // the corresponding press, which must not produce an orphan terminal key-up.
    fn set_filtered(&mut self, keycode: u32, value: bool) -> bool {
        let Some(bits) = self.filtered.get_mut((keycode / 64) as usize) else { return false };
        let bit = 1u64 << (keycode % 64);
        let previous = *bits & bit != 0;
        if value {
            *bits |= bit;
        } else {
            *bits &= !bit;
        }
        previous
    }

    fn push(&self, update: CompositionUpdate) {
        let mut pending = self.events.pending.borrow_mut();
        if pending.back().is_some_and(|(id, last)| *id == self.owner && last.ended) {
            pending.pop_back();
        }
        pending.push_back((self.owner, update));
    }

    fn byte(&self, offset: usize) -> usize {
        self.text.char_indices().nth(offset).map_or(self.text.len(), |(byte, _)| byte)
    }

    fn draw(&mut self, first: c_int, length: c_int, text: &str, caret: c_int) {
        let first = first.max(0) as usize;
        let start = self.byte(first);
        let end = self.byte(first + length.max(0) as usize);
        self.text.replace_range(start..end, text);
        self.active = !self.text.is_empty();
        if self.active {
            if let Some(press) = &mut self.pending_press {
                press.composing = true;
                press.committed = false;
            }
        }
        self.set_cursor(caret.max(0) as usize);
    }

    fn set_cursor(&mut self, cursor: usize) {
        let (chars, units) = self
            .text
            .chars()
            .take(cursor)
            .fold((0, 0), |(chars, units), ch| (chars + 1, units + ch.len_utf16()));
        self.cursor = chars;
        if self.text.is_empty() {
            self.push(CompositionUpdate { ended: true, ..Default::default() });
        } else {
            self.push(CompositionUpdate {
                composition: Some(self.text.clone()),
                cursor: Some(units),
                ..Default::default()
            });
        }
    }

    fn move_cursor(&mut self, direction: c_int, position: c_int) -> c_int {
        let next = match direction {
            x::XIMAbsolutePosition => position.max(0) as usize,
            x::XIMForwardChar => self.cursor + 1,
            x::XIMBackwardChar => self.cursor.saturating_sub(1),
            x::XIMLineStart => 0,
            x::XIMLineEnd => self.text.chars().count(),
            x::XIMForwardWord => {
                let mut chars = self.text[self.byte(self.cursor)..].chars().peekable();
                while chars.next_if(|ch| ch.is_whitespace()).is_some() {}
                while chars.next_if(|ch| !ch.is_whitespace()).is_some() {}
                self.text.chars().count() - chars.count()
            }
            x::XIMBackwardWord => {
                let mut chars = self.text[..self.byte(self.cursor)].chars().rev().peekable();
                while chars.next_if(|ch| ch.is_whitespace()).is_some() {}
                while chars.next_if(|ch| !ch.is_whitespace()).is_some() {}
                chars.count()
            }
            _ => self.cursor,
        };
        if next != self.cursor {
            self.set_cursor(next);
        }
        self.cursor as c_int
    }

    fn done(&mut self) {
        if !self.text.is_empty() {
            self.push(CompositionUpdate { ended: true, ..Default::default() });
        }
        self.text.clear();
        self.cursor = 0;
        self.active = false;
    }

    fn commit(&mut self, result: String) {
        if let Some(press) = &mut self.pending_press {
            press.committed = true;
        }
        self.text.clear();
        self.cursor = 0;
        self.active = false;
        self.push(CompositionUpdate { result: Some(result), ..Default::default() });
    }
}

// Xlib calls these synchronously on the display thread. No RefCell borrow is
// held across a call into Xlib, including reset and destruction.
unsafe fn state<'a>(data: x::XPointer) -> std::cell::RefMut<'a, Preedit> {
    (*data.cast::<RefCell<Preedit>>()).borrow_mut()
}

unsafe extern "C" fn start(_: x::XIC, data: x::XPointer, _: x::XPointer) -> c_int {
    let mut preedit = state(data);
    preedit.done();
    preedit.active = true;
    -1 // No preedit length limit.
}

unsafe extern "C" fn done(_: x::XIC, data: x::XPointer, _: x::XPointer) -> c_int {
    state(data).done();
    0
}

unsafe extern "C" fn draw(_: x::XIC, data: x::XPointer, call: x::XPointer) -> c_int {
    let edit = &*call.cast::<x::XIMPreeditDrawCallbackStruct>();
    let mut preedit = state(data);
    if let Some(text) = decode(edit.text.as_ref()) {
        preedit.draw(edit.chg_first, edit.chg_length, &text, edit.caret);
    } else {
        // A feedback-only update changes attributes, not the underlying text.
        preedit.move_cursor(x::XIMAbsolutePosition, edit.caret);
    }
    0
}

unsafe extern "C" fn caret(_: x::XIC, data: x::XPointer, call: x::XPointer) -> c_int {
    let edit = &mut *call.cast::<x::XIMPreeditCaretCallbackStruct>();
    edit.position = state(data).move_cursor(edit.direction, edit.position);
    0
}

unsafe fn decode(text: Option<&x::XIMText>) -> Option<Cow<'_, str>> {
    let Some(text) = text.filter(|t| t.length != 0) else { return Some(Cow::Borrowed("")) };
    if text.string.is_null() {
        return None;
    }
    let len = text.length as usize;
    if text.encoding_is_wchar != 0 {
        let chars = slice::from_raw_parts(text.string.cast::<u32>(), len);
        return Some(Cow::Owned(
            chars.iter().copied().map(char::from_u32).collect::<Option<String>>()?,
        ));
    }
    // libX11 NUL-terminates its locale string. length is *not* a byte count.
    let bytes = CStr::from_ptr(text.string.cast());
    if let Ok(s) = bytes.to_str() {
        return Some(Cow::Borrowed(s));
    }
    extern "C" {
        fn mbstowcs(dst: *mut u32, src: *const c_char, count: usize) -> usize;
    }
    let mut wide = vec![0u32; len];
    let count = mbstowcs(wide.as_mut_ptr(), bytes.as_ptr(), len);
    Some(Cow::Owned(
        wide.get(..count)?.iter().copied().map(char::from_u32).collect::<Option<String>>()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ime_composer::ImeComposer;

    #[test]
    fn hangul_is_visible_before_commit_and_backspace_does_not_erase_surrounding_text() {
        let events = Rc::new(Events::default());
        let mut preedit = Preedit::new(WindowId(2, 1), events.clone());
        let mut mirror = ImeComposer::<usize>::default();
        mirror.publish(1, 7, "A𐐷old!", 8, 5);
        let mut next = || {
            let (_, update) = events.pop(true).unwrap();
            mirror.compose(update).pop().unwrap()
        };
        for (old_len, step) in [(0, "ㅎ"), (1, "하"), (1, "한")] {
            preedit.draw(0, old_len, step, 1);
            let snapshot = next();
            assert_eq!(snapshot.text, format!("A𐐷{step}!"));
            assert_eq!(snapshot.composing, Some((3, 4)));
        }
        // IBus hides the preedit before XIM_COMMIT; other servers commit first.
        preedit.draw(0, 1, "", 0);
        assert!(events.pop(false).is_none());
        preedit.done();
        assert!(events.pop(false).is_none());
        preedit.commit("한".into());
        let committed = next();
        assert_eq!(committed.text, "A𐐷한!");
        assert_eq!(committed.composing, None);
        preedit.draw(0, 0, "ㄱ", 1);
        assert_eq!(next().text, "A𐐷한ㄱ!");
        preedit.draw(0, 1, "", 0);
        assert_eq!(next().text, "A𐐷한!");
        preedit.draw(0, 0, "글", 1);
        assert_eq!(next().composing, Some((4, 5)));
        preedit.commit("글".into());
        preedit.done();
        let committed = next();
        assert_eq!(committed.text, "A𐐷한글!");
        assert_eq!(committed.composing, None);
        assert!(events.pending.borrow().is_empty());
    }

    #[test]
    fn multibyte_and_wide_partial_edits_use_scalar_ranges_and_utf16_carets() {
        let events = Rc::new(Events::default());
        let mut preedit = Preedit::new(WindowId(1, 1), events.clone());
        let mut text = x::XIMText {
            length: 3,
            encoding_is_wchar: 0,
            string: c"한𐐷글".as_ptr().cast(),
            feedback: ptr::null(),
        };
        preedit.draw(0, 0, &unsafe { decode(Some(&text)) }.unwrap(), 2);
        let first = events.pending.borrow_mut().pop_front().unwrap().1;
        assert_eq!(first.composition.as_deref(), Some("한𐐷글"));
        assert_eq!(first.cursor, Some(3));
        let wide = ['가' as u32, '𐐷' as u32];
        text.encoding_is_wchar = 1;
        text.string = wide.as_ptr().cast();
        text.length = 2;
        preedit.draw(1, 1, &unsafe { decode(Some(&text)) }.unwrap(), 3);
        assert_eq!(preedit.text, "한가𐐷글");
        assert_eq!(preedit.move_cursor(x::XIMBackwardChar, 0), 2);
        assert_eq!(events.pending.borrow().back().unwrap().1.cursor, Some(2));
        preedit.draw(1, 2, &unsafe { decode(None) }.unwrap(), 1);
        assert_eq!(preedit.text, "한글");
        assert_eq!(preedit.move_cursor(x::XIMAbsolutePosition, 99), 2);
    }

    #[test]
    fn forwarded_return_and_release_reach_the_editor_only_after_commit() {
        for code in [KeyCode::ReturnKey, KeyCode::NumpadEnter] {
            let callbacks = Rc::new(RefCell::new(Preedit::new(WindowId(0, 2), Rc::default())));
            let ime =
                InputContext { callbacks: Some(callbacks.clone()), focused: true, enabled: true };
            let mut key: x::XKeyEvent = unsafe { std::mem::zeroed() };
            key.keycode = 36;
            for commit in [true, false] {
                key.time += 1;
                callbacks.borrow_mut().draw(0, 0, "한", 1);
                ime.filtered_press(&key, ime.composing());
                callbacks.borrow_mut().done();
                if commit {
                    callbacks.borrow_mut().commit("한".into());
                }
                assert_eq!(ime.owns_press(&key, &code, false), !commit);
                assert_eq!(ime.owns_release(&key), !commit);
            }
            key.time += 1;
            ime.filtered_press(&key, ime.composing());
            assert!(!ime.owns_press(&key, &code, false));
            assert!(!ime.owns_release(&key));
        }
    }

    #[test]
    fn reset_discards_only_the_retired_window_generation() {
        let events = Rc::new(Events::default());
        let mut old = Preedit::new(WindowId(1, 2), events.clone());
        let mut current = Preedit::new(WindowId(1, 3), events.clone());
        old.draw(0, 0, "하", 1);
        current.draw(0, 0, "나", 1);
        old.commit("하".into());
        events.discard(old.owner);
        current.done();
        let mut pending = events.pending.borrow_mut();
        let (owner, update) = pending.pop_front().unwrap();
        assert_eq!(owner, current.owner);
        assert_eq!(update.composition.as_deref(), Some("나"));
        assert!(pending.pop_front().unwrap().1.ended);
        assert!(pending.is_empty());
    }
}
