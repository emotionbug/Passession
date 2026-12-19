//! The window system owns composition; the focused editor owns the actual text.
use crate::{
    area::Area,
    cx::Cx,
    event::{Event, TextImeEvent},
    ime_composer::{CompositionUpdate, ImeComposer},
    window::WindowId,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ImePurpose {
    #[default]
    Normal,
    Password,
    Terminal,
}

#[derive(Default)]
pub(super) struct LinuxIme {
    mirror: ImeComposer,
    pub(super) purpose: ImePurpose,
    reset: bool,
    notify: Option<TextImeEvent>,
}

impl Cx {
    pub(crate) fn linux_update_text_input(
        &mut self,
        area: Area,
        editor: u64,
        text: &str,
        anchor: usize,
        cursor: usize,
        purpose: ImePurpose,
    ) {
        if !self.has_key_focus(area) || !area.is_valid(self) {
            return;
        }
        let ime = &mut self.os.ime;
        ime.purpose = purpose;
        let change = ime.mirror.publish(area, editor, text, anchor, cursor);
        if change.cancel {
            ime.reset = true;
            ime.notify = change.notify;
        }
    }

    pub(crate) fn linux_remap_text_input(&mut self, old: Area, new: Area) {
        self.os.ime.mirror.update_area(old, new);
    }

    pub(crate) fn linux_clear_text_input(&mut self, area: Area) {
        let ime = &mut self.os.ime;
        if ime.mirror.has_editor() && ime.mirror.area() == area {
            ime.reset |= ime.mirror.clear(area);
            ime.notify = None;
        }
    }

    pub(super) fn linux_ime_window(&self) -> Option<WindowId> {
        let area = self.os.ime.mirror.area();
        if !self.has_key_focus(area) || !area.is_valid(self) {
            return None;
        }
        self.area_window_id(area).filter(|id| self.keyboard_window == Some(*id))
    }

    /// Run outside editor callbacks. Native reset may itself generate callbacks.
    pub(super) fn linux_ime_target(&mut self) -> (Option<WindowId>, bool) {
        if let Some(event) = self.os.ime.notify.take() {
            if let Some(window) = self.linux_ime_window() {
                self.call_window_event_handler(window, &Event::TextIme(event));
            }
        }
        (self.linux_ime_window(), std::mem::take(&mut self.os.ime.reset))
    }

    pub(crate) fn linux_compose(&mut self, window: WindowId, mut update: CompositionUpdate) {
        if self.os.ime.reset || self.linux_ime_window() != Some(window) {
            return;
        }
        // Commit and a following preedit are separate edits. A callback may
        // move focus, filter text or close a window before the second edit.
        if update.composition.is_some() && update.result.is_some() {
            let generation = self.os.focus_generation;
            self.linux_compose(
                window,
                CompositionUpdate { result: update.result.take(), ..Default::default() },
            );
            if generation != self.os.focus_generation || self.linux_ime_window() != Some(window) {
                return;
            }
        }
        for snapshot in self.os.ime.mirror.compose(update) {
            self.call_window_event_handler(window, &Event::TextIme(snapshot));
        }
    }
}
