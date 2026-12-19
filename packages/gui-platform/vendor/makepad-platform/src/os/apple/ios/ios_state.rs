use crate::{
    area::Area,
    event::{TextImeEvent, TouchPoint, TouchState},
    makepad_math::DVec2,
};
use std::cell::Cell;
use std::sync::atomic::{AtomicU8, Ordering};

const ACTIVE: u8 = 1;
const QUEUED: u8 = 2;

/// Background work still sets Makepad's signal flags. Only the foreground pays
/// for a main-queue wake, and resuming always takes a pass over those flags.
#[derive(Default)]
pub(crate) struct WakeGate(AtomicU8);

impl WakeGate {
    pub const fn new() -> Self { Self(AtomicU8::new(0)) }

    pub fn set_active(&self, active: bool) {
        if active {
            self.0.fetch_or(ACTIVE, Ordering::AcqRel);
        } else {
            self.0.fetch_and(!ACTIVE, Ordering::AcqRel);
        }
    }

    pub fn request(&self) -> bool {
        self.0.compare_exchange(ACTIVE, ACTIVE | QUEUED, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    /// Clear the outstanding wake before draining, so concurrent posts can
    /// schedule another pass even if they miss the current channel drain.
    pub fn take(&self) -> bool {
        self.0.fetch_and(!QUEUED, Ordering::AcqRel) == (ACTIVE | QUEUED)
    }
}

pub(super) fn utf16_selection(text: &str, anchor: usize, cursor: usize) -> (usize, usize) {
    fn boundary(text: &str, mut byte: usize) -> usize {
        byte = byte.min(text.len());
        while !text.is_char_boundary(byte) { byte -= 1; }
        byte
    }
    let start = boundary(text, anchor.min(cursor));
    let end = boundary(text, anchor.max(cursor));
    let start_units = text[..start].encode_utf16().count();
    (start_units, start_units + text[start..end].encode_utf16().count())
}

/// Last mirror admitted from this native responder. UIKit performs range edits
/// on its UITextInput document; snapshots carry the result to the Rust editor.
pub(super) struct TextSession {
    pub id: u64,
    revision: u64,
    text: String,
    pub selection: (usize, usize),
    pub composing: Option<(usize, usize)>,
}

impl TextSession {
    pub fn new(id: u64, text: &str, selection: (usize, usize)) -> Self {
        Self { id, revision: 0, text: text.into(), selection, composing: None }
    }

    /// An unchanged Rust echo preserves the native mark. A changed text or
    /// selection is a new edit and ends the mark without reverting its text.
    pub fn publish(&mut self, text: &str, selection: (usize, usize)) -> Option<(bool, bool)> {
        let text_changed = self.text != text;
        if !text_changed && self.selection == selection { return None; }
        if text_changed {
            self.text.clear();
            self.text.push_str(text);
        }
        self.selection = selection;
        Some((text_changed, self.composing.take().is_some()))
    }

    pub fn observe(&mut self, text: String, selection: (usize, usize), composing: Option<(usize, usize)>) -> Option<TextImeEvent> {
        if self.text == text && self.selection == selection && self.composing == composing { return None; }
        self.text = text;
        self.selection = selection;
        self.composing = composing;
        Some(self.snapshot())
    }

    pub fn snapshot(&mut self) -> TextImeEvent {
        self.revision += 1;
        TextImeEvent::new(self.id, self.revision, self.text.clone(), self.selection, self.composing)
    }
}

pub(super) fn accepts_edit(active_session: u64, last_revision: u64, session: u64, revision: u64) -> bool {
    active_session == session && revision > last_revision
}

/// UIKit's changed set is unordered. Keep the identity of a UITouch for
/// its lifetime, not its ordinal in an NSSet or a Pencil estimation index.
#[derive(Default)]
pub(super) struct TouchTracker {
    active: Vec<(u64, DVec2)>,
    long_press: Option<u64>,
}

impl TouchTracker {
    pub fn update(&mut self, state: TouchState, time: f64,
        changed: impl Iterator<Item = (u64, DVec2)>) -> Vec<TouchPoint> {
        let mut points = Vec::new();
        for (uid, abs) in changed {
            let index = self.active.iter().position(|(id, _)| *id == uid);
            match (state, index) {
                (TouchState::Start, None) => {
                    // The installed recognizer requires one finger. Once a
                    // second contact joins, never retarget it to a survivor.
                    self.long_press = self.active.is_empty().then_some(uid);
                    self.active.push((uid, abs));
                }
                (TouchState::Move, Some(i)) => self.active[i].1 = abs,
                (TouchState::Stop, Some(i)) => {
                    self.active.swap_remove(i);
                    self.long_press = None;
                }
                // UIKit may still deliver cancellation after suspension.
                _ => continue,
            }
            points.push(Self::point(uid, abs, time, state));
        }
        points
    }

    pub fn cancel_all(&mut self, time: f64) -> Vec<TouchPoint> {
        self.long_press = None;
        self.active.drain(..).map(|(uid, abs)| Self::point(uid, abs, time, TouchState::Stop)).collect()
    }

    pub fn take_long_press(&mut self) -> Option<u64> {
        self.long_press.take()
    }

    fn point(uid: u64, abs: DVec2, time: f64, state: TouchState) -> TouchPoint {
        TouchPoint {
            state, abs, uid, time, rotation_angle: 0.0, force: 0.0, radius: DVec2::default(),
            handled: Cell::new(Area::Empty), sweep_lock: Cell::new(Area::Empty),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_touches_keep_identity_and_suspension_cancels_only_live_fingers() {
        let mut tracker = TouchTracker::default();
        let a = (71, DVec2 { x: 8., y: 9. });
        let b = (93, DVec2 { x: 2., y: 5. });
        tracker.update(TouchState::Start, 0., [a, b].into_iter());
        let moved = tracker.update(TouchState::Move, 1., [(b.0, a.1)].into_iter());
        assert!(matches!(moved.as_slice(), [p] if p.uid == b.0 && matches!(p.state, TouchState::Move)));
        tracker.update(TouchState::Stop, 2., [a].into_iter());
        assert_eq!(tracker.take_long_press(), None);
        let cancelled = tracker.cancel_all(3.);
        assert!(matches!(cancelled.as_slice(), [p] if p.uid == b.0 && p.abs == a.1 && matches!(p.state, TouchState::Stop)));
        assert!(tracker.update(TouchState::Stop, 4., [b].into_iter()).is_empty());
        tracker.update(TouchState::Start, 5., [a].into_iter());
        assert_eq!(tracker.take_long_press(), Some(a.0));
        assert_eq!(tracker.take_long_press(), None);
    }

    #[test]
    fn wakes_coalesce_and_can_be_requested_again_during_drain() {
        let wake = WakeGate::new();
        wake.set_active(true);
        assert!(wake.request());
        assert!(!wake.request());
        assert!(wake.take());
        assert!(wake.request());
        assert!(wake.take());
        assert!(!wake.take());
    }

    #[test]
    fn suspend_drops_a_dispatched_wake_but_resume_can_pick_up_work() {
        let wake = WakeGate::new();
        assert!(!wake.request());
        wake.set_active(true);
        assert!(wake.request());
        wake.set_active(false);
        assert!(!wake.take());
        assert!(!wake.request());
        wake.set_active(true);
        assert!(wake.request());
        wake.set_active(false);
        wake.set_active(true);
        assert!(!wake.request()); // the old block has not yet run
        assert!(wake.take());
    }

    #[test]
    fn reversed_selection_and_surrogate_pair_keep_character_boundaries() {
        assert_eq!(utf16_selection("A😀한z", 8, 1), (1, 4));
        assert_eq!(utf16_selection("A😀한z", 3, 99), (1, 5));
    }

    #[test]
    fn snapshots_replace_middle_text_and_finish_composition_without_reinserting() {
        let mut editor = String::from("A😀old!");
        let mut session = TextSession::new(9, &editor, (3, 6));
        for (text, selection, mark) in [
            ("A😀ㅎ!", (4, 4), Some((3, 4))),
            ("A😀한!", (4, 4), Some((3, 4))),
            ("A😀한!", (4, 4), None),
            ("A😀!", (3, 3), None),
        ] {
            let edit = session.observe(text.into(), selection, mark).unwrap();
            let (start, end, fragment) = edit.replacement(&editor);
            editor.replace_range(start..end, fragment);
            assert_eq!(editor, text);
            assert_eq!(edit.composing, mark);
        }
        assert_eq!(session.revision, 4);
        assert!(session.observe(editor, (3, 3), None).is_none());
    }

    #[test]
    fn rust_echo_preserves_a_mark_but_moving_selection_finishes_it() {
        let mut session = TextSession::new(1, "A😀", (3, 3));
        session.observe("A😀か".into(), (4, 4), Some((3, 4))).unwrap();
        assert_eq!(session.publish("A😀か", (4, 4)), None);
        assert_eq!(session.composing, Some((3, 4)));
        assert_eq!(session.publish("A😀か", (1, 1)), Some((false, true)));
        let edit = session.snapshot();
        assert_eq!((edit.text.as_str(), edit.composing), ("A😀か", None));
        assert_eq!(edit.selection_utf8(), (1, 1));
    }

    #[test]
    fn old_responder_and_already_delivered_revisions_cannot_edit() {
        assert!(!accepts_edit(2, 0, 1, 99));
        assert!(!accepts_edit(2, 3, 2, 3));
        assert!(accepts_edit(2, 3, 2, 4));
    }
}
