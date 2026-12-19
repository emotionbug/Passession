use super::{Event, Ime, ImePurpose, Signal, State};
use wayland_client::{
    protocol::{wl_seat::WlSeat, wl_surface::WlSurface},
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{ContentHint, ContentPurpose, Event as TextEvent, ZwpTextInputV3},
};

type Rect = (i32, i32, i32, i32);

#[derive(Default)]
pub(super) struct TextInput {
    proxy: Option<ZwpTextInputV3>,
    serial: u32,
    // The editor and the compositor can acquire focus in either order.
    target: Option<(WlSurface, ImePurpose, u64)>,
    caret: Option<Rect>,
    focus: Option<WlSurface>,
    session: Option<Session>,
}

#[derive(Default)]
struct Session {
    generation: u64,
    enabled_at: u32,
    sent: Option<Rect>,
    deferred: bool,
    composing: bool,
    pending: Batch,
}

#[derive(Default)]
struct Batch {
    commit: String,
    preedit: String,
    cursor: Option<(usize, usize)>,
}

impl Session {
    fn done(&mut self, serial: u32, current: u32, mut emit: impl FnMut(Ime)) {
        let batch = std::mem::take(&mut self.pending);
        // A caret update may have overtaken these edits. Deliver them, but
        // defer state requests until done catches up. Never retarget a batch
        // from a previous enable, even after the serial counter wraps.
        if serial.wrapping_sub(self.enabled_at) > current.wrapping_sub(self.enabled_at) {
            return;
        }
        self.deferred = serial != current;
        // Commit replaces the old preedit. The new preedit is a separate edit
        // at the resulting cursor, independent of the wire event order.
        if !batch.commit.is_empty() {
            emit(Ime::Commit(batch.commit));
            self.composing = false;
        }
        if self.composing || !batch.preedit.is_empty() {
            self.composing = !batch.preedit.is_empty();
            emit(Ime::Preedit(batch.preedit, batch.cursor));
        }
    }
}

impl TextInput {
    pub(super) fn update(
        &mut self,
        seat: &WlSeat,
        manager: Option<&ZwpTextInputManagerV3>,
        name: u32,
        qh: &QueueHandle<State>,
        signals: &mut Vec<Signal>,
    ) {
        if let Some(manager) = manager {
            self.proxy.get_or_insert_with(|| manager.get_text_input(seat, qh, name));
        } else if let Some(proxy) = self.proxy.take() {
            self.leave(signals);
            proxy.destroy();
            self.serial = 0;
        }
    }

    pub(super) fn set(
        &mut self,
        target: Option<(&WlSurface, ImePurpose, u64)>,
        reset: bool,
        caret: Option<Rect>,
    ) -> bool {
        let changed = reset || self.target.as_ref().map(|(s, p, g)| (s, *p, *g)) != target;
        if changed {
            self.disable();
            self.target = target.map(|(s, p, g)| (s.clone(), p, g));
        } else if self.caret == caret {
            return false;
        }
        self.caret = caret;
        self.sync();
        changed
    }

    fn sync(&mut self) {
        let (Some(proxy), Some((surface, purpose, generation))) = (&self.proxy, &self.target) else {
            return;
        };
        if self.focus.as_ref() != Some(surface) {
            return;
        }
        let enabling = self.session.is_none();
        let session = self.session.get_or_insert_with(|| {
            proxy.enable();
            let (hint, purpose) = match purpose {
                ImePurpose::Normal => (ContentHint::empty(), ContentPurpose::Normal),
                ImePurpose::Password => (
                    ContentHint::HiddenText | ContentHint::SensitiveData,
                    ContentPurpose::Password,
                ),
                ImePurpose::Terminal => (ContentHint::empty(), ContentPurpose::Terminal),
            };
            proxy.set_content_type(hint, purpose);
            // Omit set_surrounding_text: the editor snapshot stays local.
            Session {
                generation: *generation,
                enabled_at: self.serial.wrapping_add(1),
                ..Session::default()
            }
        });
        if session.deferred {
            return;
        }
        if let Some((x, y, width, height)) = self.caret.filter(|_| self.caret != session.sent) {
            proxy.set_cursor_rectangle(x, y, width, height);
            session.sent = self.caret;
        } else if !enabling {
            return;
        }
        proxy.commit();
        self.serial = self.serial.wrapping_add(1);
    }

    fn disable(&mut self) {
        if let (Some(_), Some(proxy)) = (self.session.take(), &self.proxy) {
            proxy.disable();
            proxy.commit();
            self.serial = self.serial.wrapping_add(1);
        }
    }

    fn leave(&mut self, signals: &mut Vec<Signal>) {
        // Requests after leave are ignored. Invalidate the session locally.
        if let (Some(surface), Some(session)) = (self.focus.take(), self.session.take()) {
            if session.composing {
                signals.push(Signal::Keyboard(surface, Event::Ime(session.generation, Ime::Disabled)));
            }
        }
    }

    pub(super) fn forget(&mut self, surface: &WlSurface) {
        if self.focus.as_ref() == Some(surface) {
            self.disable();
            self.focus = None;
        }
        if self.target.as_ref().is_some_and(|(s, ..)| s == surface) {
            self.target = None;
            self.caret = None;
        }
    }

    fn event(&mut self, event: TextEvent, signals: &mut Vec<Signal>) {
        match event {
            TextEvent::Enter { surface } => {
                self.focus = Some(surface);
                self.sync();
            }
            TextEvent::Leave { surface } if self.focus.as_ref() == Some(&surface) => {
                self.leave(signals);
            }
            TextEvent::PreeditString { text, cursor_begin, cursor_end } => {
                if let Some(session) = &mut self.session {
                    let text = text.unwrap_or_default();
                    let (begin, end) = (cursor_begin as usize, cursor_end as usize);
                    // -1 hides the cursor. Only expose valid UTF-8 byte offsets.
                    session.pending.cursor = (text.is_char_boundary(begin) && text.is_char_boundary(end))
                        .then_some((begin, end));
                    session.pending.preedit = text;
                }
            }
            TextEvent::CommitString { text } => {
                if let Some(session) = &mut self.session {
                    session.pending.commit = text.unwrap_or_default();
                }
            }
            TextEvent::Done { serial } => {
                if let (Some(surface), Some(session)) = (&self.focus, &mut self.session) {
                    let generation = session.generation;
                    session.done(serial, self.serial, |ime| {
                        signals.push(Signal::Keyboard(surface.clone(), Event::Ime(generation, ime)));
                    });
                    self.sync();
                }
            }
            _ => {}
        }
    }
}

impl Drop for TextInput {
    fn drop(&mut self) {
        if let Some(proxy) = self.proxy.take() {
            proxy.destroy();
        }
    }
}

impl Dispatch<ZwpTextInputV3, u32> for State {
    fn event(
        state: &mut Self,
        proxy: &ZwpTextInputV3,
        event: TextEvent,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(seat) = state.seats.iter_mut().find(|s| s.name == *name) {
            let input = &mut seat.keyboard.ime;
            if input.proxy.as_ref() == Some(proxy) {
                input.event(event, &mut state.signals);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caret_race_preserves_edits_but_a_previous_editor_cannot_commit() {
        let mut session = Session { enabled_at: u32::MAX, ..Session::default() };
        let mut edits = Vec::new();
        session.pending.commit = "stale".into();
        session.done(u32::MAX - 1, 0, |edit| edits.push(edit));
        session.pending.preedit = "한".into();
        session.pending.cursor = Some((3, 3));
        session.done(u32::MAX, 0, |edit| edits.push(edit));
        assert!(session.deferred);
        session.pending.preedit = "ㄱ".into();
        session.pending.commit = "한".into();
        session.done(0, 0, |edit| edits.push(edit));
        assert!(!session.deferred);
        assert!(matches!(
            edits.as_slice(),
            [Ime::Preedit(first, Some((3, 3))), Ime::Commit(result), Ime::Preedit(next, None)]
                if first == "한" && result == "한" && next == "ㄱ"
        ));
    }
}
