//! Desktop input-method compositions as full-editor snapshots.
//!
//! Windows (IMM32) reports a composition as its current string and, when text is
//! committed, a result string. Editors already apply full-editor snapshots
//! (`TextImeEvent`, the Android model): they show the composing text inline and group it
//! in their undo history. `ImeComposer` mirrors the focused editor as it was last
//! published and turns each composition step into such a snapshot, so the text being
//! composed appears in the editor at once instead of in the input method's own window.
//! Cocoa uses the same mirror for marked-text replacements and unmark/commit.

use crate::{area::Area, event::{ImePosition as Position, TextImeEvent}};
use std::rc::Rc;

/// One composition message from IMM32, XIM or Wayland text-input.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub struct CompositionUpdate {
    /// Text the input method committed (`GCS_RESULTSTR`).
    pub result: Option<String>,
    /// The new composition (`GCS_COMPSTR`); empty when it was cleared.
    pub composition: Option<String>,
    /// Caret in UTF-16 units (`GCS_CURSORPOS`), relative to the new or existing preedit.
    pub cursor: Option<usize>,
    /// The input method ended the composition (`WM_IME_ENDCOMPOSITION`).
    pub ended: bool,
}

/// What the platform must do after the focused editor republished itself.
#[derive(Debug, Default)]
pub(crate) struct Interruption {
    /// Discard the input method's composition: the editor moved on and keeps the text.
    pub cancel: bool,
    /// Tells the still-focused editor that its composition ended where it stands.
    pub notify: Option<TextImeEvent>,
}

/// Mirror of the focused editor. `A` identifies its drawn area (`Area`); its default
/// value means "no area".
#[derive(Default)]
pub(crate) struct ImeComposer<A = Area> {
    area: A,
    editor: Option<u64>,
    // Mutate the mirror in place between deliveries. A queued or retained
    // snapshot keeps its own revision, even during a commit + new preedit.
    event: TextImeEvent,
    selection: [Position; 2],
    composing: Option<[Position; 2]>,
}

impl<A: Copy + PartialEq + Default> ImeComposer<A> {
    pub fn area(&self) -> A {
        self.area
    }

    pub fn has_editor(&self) -> bool {
        self.editor.is_some()
    }

    #[cfg(all(target_os = "linux", not(linux_direct), not(target_env = "ohos")))]
    pub(crate) fn update_area(&mut self, old: A, new: A) {
        if self.area == old {
            self.area = new;
        }
    }

    /// Cocoa replaces either an explicit document range, the marked text, or the
    /// selection. A selected range inside the replacement marks it as composing.
    /// All incoming ranges are UTF-16; the mirror retains UTF-8 byte boundaries.
    #[cfg(any(target_os = "macos", test))]
    pub fn replace(&mut self, text: &str, replacement: Option<(usize, usize)>, selected: Option<(usize, usize)>) -> Option<TextImeEvent> {
        self.editor?;
        let [start, end] = if let Some((a, b)) = replacement {
            let [anchor, cursor] = self.selection;
            let start = at_unit_ceil(&self.event.text, a.min(b), &[anchor, cursor]);
            let end = at_unit_ceil(&self.event.text, a.max(b), &[start, anchor, cursor]);
            [start, end]
        } else {
            self.replacement_range()
        };
        Some(self.replace_range(start, end, text, selected.is_some(), selected))
    }

    /// `unmarkText` commits what is already visible; it does not insert it again.
    #[cfg(any(target_os = "macos", test))]
    pub fn finish(&mut self) -> Option<TextImeEvent> {
        self.composing.take()?;
        Some(self.snapshot((0, 0, 0)))
    }

    #[cfg(any(target_os = "macos", test))]
    pub fn marked_range(&self) -> Option<(usize, usize)> {
        self.composing.map(|[start, end]| (start.unit, end.unit))
    }

    #[cfg(any(target_os = "macos", test))]
    pub fn selected_range(&self) -> (usize, usize) {
        let [anchor, cursor] = self.selection;
        (anchor.unit.min(cursor.unit), anchor.unit.max(cursor.unit))
    }

    /// Mirrors the focused editor as drawn. A snapshot from `compose` leaves the editor
    /// exactly as mirrored, so any other difference while composing (typing elsewhere, a
    /// click, filtered input, another editor) ends the composition where it stands.
    pub fn publish(&mut self, area: A, editor: u64, text: &str, anchor: usize, cursor: usize) -> Interruption {
        let mut interruption = Interruption::default();
        let same = self.editor == Some(editor);
        self.area = area;
        let changed = self.event.text != text;
        let anchors = if changed { Default::default() } else { self.selection };
        let selection = Position::selection(text, (anchor, cursor), anchors);
        if same && !changed && self.selection == selection { return interruption; }
        self.editor = Some(editor);
        if changed {
            self.event.set_text(text);
        }
        self.selection = selection;
        if self.composing.take().is_some() {
            interruption.cancel = true;
            if same {
                interruption.notify = Some(self.snapshot((0, 0, 0)));
            }
        }
        interruption
    }

    /// The editor at `area` lost focus. Returns whether a composition must be discarded;
    /// the editor keeps the text composed so far.
    pub fn clear(&mut self, area: A) -> bool {
        if area == A::default() || self.area != area {
            return false;
        }
        self.area = A::default();
        self.editor = None;
        self.event.set_text("");
        self.selection = Default::default();
        self.composing.take().is_some()
    }

    /// Applies one composition message to the mirror and returns the snapshots to deliver,
    /// in order.
    #[cfg(any(target_os = "windows", target_os = "linux", test))]
    pub fn compose(&mut self, update: CompositionUpdate) -> Vec<TextImeEvent> {
        let mut events = Vec::new();
        if self.editor.is_none() {
            return events;
        }
        if let Some(result) = update.result {
            let [start, end] = self.replacement_range();
            events.push(self.replace_range(start, end, &result, false, None));
        }
        if let Some(composition) = update.composition {
            if !composition.is_empty() || self.composing.is_some() {
                let [start, end] = self.replacement_range();
                let selected = update.cursor.map(|pos| (pos, pos));
                events.push(self.replace_range(start, end, &composition, true, selected));
            }
        } else if let (Some(cursor), Some([start, end])) = (update.cursor, self.composing) {
            // IMM32 can move just the caret. Keep the marked run and its document
            // intact, even when the IME reports half a surrogate or a stale offset.
            let unit = start.unit + cursor.min(end.unit - start.unit);
            let pos = at_unit_ceil(&self.event.text, unit, &[start, end]);
            if !update.ended && self.selection != [pos; 2] {
                self.selection = [pos; 2];
                events.push(self.snapshot((0, 0, 0)));
            }
        }
        // Ending without a result discards what was still being composed.
        if update.ended {
            if let Some([start, end]) = self.composing {
                events.push(self.replace_range(start, end, "", false, None));
            }
        }
        events
    }

    fn replacement_range(&self) -> [Position; 2] {
        let [a, b] = self.composing.unwrap_or(self.selection);
        if a.byte <= b.byte { [a, b] } else { [b, a] }
    }

    fn replace_range(&mut self, start: Position, end: Position, text: &str, marked: bool,
        selected: Option<(usize, usize)>) -> TextImeEvent {
        let snapshot = Rc::make_mut(&mut self.event.0);
        if &snapshot.text[start.byte..end.byte] != text {
            snapshot.text.replace_range(start.byte..end.byte, text);
        }
        let offset = |p: Position| Position { byte: start.byte + p.byte, unit: start.unit + p.unit };
        // Only the inserted run needs decoding. Cocoa selects within it; IMM
        // and Linux default the caret to the end of the preedit.
        let mut local = [Position::default(); 2];
        if let Some((anchor, cursor)) = selected {
            let left = at_unit_ceil(text, anchor.min(cursor), &[]);
            let right = at_unit_ceil(text, anchor.max(cursor), &[left]);
            local = if anchor <= cursor { [left, right] } else { [right, left] };
        }
        let finish = offset(Position::at_byte(text, text.len(), &local));
        self.selection = if selected.is_some() { local.map(offset) } else { [finish; 2] };
        self.composing = (marked && !text.is_empty()).then_some([start, finish]);
        self.snapshot((start.byte, end.byte, finish.byte))
    }

    fn snapshot(&mut self, delta: (usize, usize, usize)) -> TextImeEvent {
        let snapshot = Rc::make_mut(&mut self.event.0);
        snapshot.revision += 1;
        let [a, b] = self.selection;
        snapshot.selection_bytes = (a.byte, b.byte);
        snapshot.selection_start = a.unit;
        snapshot.selection_end = b.unit;
        snapshot.composing = self.composing.map(|[start, end]| (start.unit, end.unit));
        snapshot.delta = Some(delta);
        self.event.clone()
    }
}

// Desktop composition ranges historically snap a split surrogate to the
// following boundary. Android and UIKit selection snapshots round down.
fn at_unit_ceil(text: &str, unit: usize, anchors: &[Position]) -> Position {
    let mut pos = Position::at_unit(text, unit, anchors);
    if pos.unit < unit && pos.byte < text.len() {
        let ch = text[pos.byte..].chars().next().unwrap();
        pos.unit += ch.len_utf16();
        pos.byte += ch.len_utf8();
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cocoa_marked_text_is_visible_at_each_hangul_step_and_commits_once() {
        let mut ime = composer("A😀", 5, 5);
        let mut editor = "A😀".to_owned();
        for step in ["ㅎ", "하", "한"] {
            let event = ime.replace(step, None, Some((1, 1))).unwrap();
            assert_eq!(event.text, format!("A😀{step}"));
            assert_eq!(event.composing, Some((3, 4)));
            assert_eq!(ime.marked_range(), Some((3, 4)));
            assert_eq!(ime.selected_range(), (4, 4));
            apply(&mut editor, vec![event]);
            assert!(!ime.publish(1, 7, &editor, editor.len(), editor.len()).cancel);
        }
        let event = ime.replace("한", None, None).unwrap();
        assert_eq!((event.text.as_str(), event.composing), ("A😀한", None));
        apply(&mut editor, vec![event]);
        assert!(ime.finish().is_none());
        apply(&mut editor, vec![ime.replace("ㄱ", None, Some((1, 1))).unwrap()]);
        apply(&mut editor, vec![ime.replace("글", None, Some((1, 1))).unwrap()]);
        let event = ime.finish().unwrap();
        assert_eq!((event.text.as_str(), event.composing), ("A😀한글", None));
        apply(&mut editor, vec![event]);
        assert_eq!(editor, "A😀한글");
        assert!(ime.marked_range().is_none());
    }

    #[test]
    fn cocoa_replacement_and_marked_selection_use_document_utf16_ranges() {
        let mut ime = composer("x😀old!", 8, 5);
        let mut editor = "x😀old!".to_owned();
        let event = ime.replace("ㅎ", None, Some((1, 1))).unwrap();
        assert_eq!(event.text, "x😀ㅎ!");
        apply(&mut editor, vec![event]);
        let event = ime.replace("한😀", Some((3, 4)), Some((1, 3))).unwrap();
        assert_eq!(event.text, "x😀한😀!");
        assert_eq!(event.composing, Some((3, 6)));
        assert_eq!(ime.selected_range(), (4, 6));
        apply(&mut editor, vec![event]);
        let event = ime.replace("한글", Some((3, 6)), None).unwrap();
        apply(&mut editor, vec![event]);
        assert_eq!(editor, "x😀한글!");
        assert_eq!(ime.selected_range(), (5, 5));
    }

    #[test]
    fn moving_a_reversed_selection_retains_prior_hits_and_marks_the_exact_repeated_run() {
        let mut ime = composer("😀한한", 10, 10);
        let first = ime.replace("ㅎ", None, Some((1, 1))).unwrap();
        let moved = ime.publish(2, 7, &first.text, 7, 4).notify.unwrap();
        assert_eq!((moved.selection_start, moved.selection_end), (3, 2));
        assert_eq!(moved.selection_utf8(), (7, 4));
        assert_eq!(ime.selected_range(), (2, 3));
        let next = ime.replace("한한", None, Some((2, 0))).unwrap();
        assert_eq!(next.replacement(&moved.text), (7, 7, "한"));
        assert_eq!(next.selection_utf8(), (10, 4));
        assert_eq!(next.composing, Some((2, 4)));
        assert_eq!((first.text.as_str(), first.selection_utf8(), first.composing), ("😀한한ㅎ", (13, 13), Some((4, 5))));
        assert_eq!(moved.composing, None);
    }

    #[test]
    fn split_surrogate_caret_rounds_up_and_explicit_replacement_uses_updated_offsets() {
        let mut ime = composer("a😀끝", 5, 5);
        let first = ime.replace("한😀", None, Some((2, 1))).unwrap();
        assert_eq!(first.selection_utf8(), (12, 8));
        assert_eq!(ime.selected_range(), (4, 6));
        let next = ime.replace("글", Some((5, 2)), None).unwrap();
        assert_eq!((next.text.as_str(), next.selection_utf8()), ("a😀글끝", (8, 8)));
        assert_eq!(ime.selected_range(), (4, 4));
    }

    #[test]
    fn cocoa_cancel_and_editor_switch_do_not_restore_stale_composition() {
        let mut ime = composer("ab", 2, 2);
        ime.replace("ㅎ", None, Some((1, 1))).unwrap();
        let event = ime.replace("", None, Some((0, 0))).unwrap();
        assert_eq!((event.text.as_str(), event.composing), ("ab", None));
        assert!(ime.finish().is_none());
        ime.replace("ㅎ", None, Some((1, 1))).unwrap();
        let interruption = ime.publish(2, 8, "other", 5, 5);
        assert!(interruption.cancel && interruption.notify.is_none());
        assert!(ime.finish().is_none());
        assert_eq!(ime.replace("한", None, None).unwrap().text, "other한");
        ime.clear(2);
        assert!(ime.replace("stale", None, None).is_none());
    }

    fn composing(text: &str) -> CompositionUpdate {
        CompositionUpdate { composition: Some(text.into()), ..Default::default() }
    }

    /// Applies snapshots the way editors do (`replacement` on their own text) and checks
    /// each one reproduces the snapshot's text.
    fn apply(editor: &mut String, events: Vec<TextImeEvent>) -> Vec<TextImeEvent> {
        for event in &events {
            let (start, end, replacement) = event.replacement(editor);
            editor.replace_range(start..end, replacement);
            assert_eq!(editor, &event.text);
        }
        events
    }

    /// Editor 7 drawn at area 1; areas are plain numbers here, 0 being "no area".
    fn composer(text: &str, anchor: usize, cursor: usize) -> ImeComposer<u32> {
        let mut composer = ImeComposer::default();
        assert!(!composer.publish(1, 7, text, anchor, cursor).cancel);
        composer
    }

    #[test]
    fn hangul_appears_while_composing_and_commits_into_the_next_syllable() {
        let mut ime = composer("ab", 2, 2);
        let mut editor = "ab".to_owned();
        for (step, text) in [("ㅎ", "abㅎ"), ("하", "ab하"), ("한", "ab한")] {
            let events = apply(&mut editor, ime.compose(composing(step)));
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].text, text);
            assert_eq!(events[0].composing, Some((2, 3)));
            assert_eq!((events[0].selection_start, events[0].selection_end), (3, 3));
        }
        // 한 + ㄱ: the IME commits 한 and starts ㄱ in one message.
        let events = apply(&mut editor, ime.compose(CompositionUpdate {
            result: Some("한".into()),
            composition: Some("ㄱ".into()),
            ..Default::default()
        }));
        assert_eq!(events.len(), 2);
        assert_eq!((events[0].text.as_str(), events[0].composing), ("ab한", None));
        assert_eq!((events[1].text.as_str(), events[1].composing), ("ab한ㄱ", Some((3, 4))));
        for step in ["그", "글"] {
            apply(&mut editor, ime.compose(composing(step)));
        }
        let events = apply(&mut editor, ime.compose(CompositionUpdate {
            result: Some("글".into()),
            ended: true,
            ..Default::default()
        }));
        assert_eq!(events.len(), 1);
        assert_eq!((events[0].text.as_str(), events[0].composing), ("ab한글", None));
        assert_eq!(editor, "ab한글");
    }

    #[test]
    fn windows_caret_and_attribute_updates_preserve_preedit_until_commit_or_cancel() {
        let mut ime = composer("a한z", 4, 4);
        let mut editor = "a한z".to_owned();
        let cursor = |pos| CompositionUpdate { cursor: Some(pos), ..Default::default() };
        assert!(ime.compose(cursor(1)).is_empty());
        let first = apply(&mut editor, ime.compose(composing("ab\u{10437}c")));
        assert!(ime.compose(CompositionUpdate::default()).is_empty());
        let moved = apply(&mut editor, ime.compose(cursor(3)));
        assert_eq!((moved[0].text.as_str(), moved[0].composing), ("a한ab\u{10437}cz", Some((2, 7))));
        assert_eq!(moved[0].selection_utf8(), (10, 10));
        assert_eq!((moved[0].selection_start, moved[0].selection_end), (6, 6));
        assert_eq!(first[0].selection_utf8(), (11, 11));
        assert!(ime.compose(cursor(4)).is_empty());
        assert!(!ime.publish(1, 7, &editor, 10, 10).cancel);
        let clamped = apply(&mut editor, ime.compose(cursor(usize::MAX)));
        assert_eq!(clamped[0].selection_utf8(), (11, 11));
        let start = apply(&mut editor, ime.compose(cursor(0)));
        assert_eq!(start[0].selection_utf8(), (4, 4));
        let commit = apply(&mut editor, ime.compose(CompositionUpdate {
            result: Some("字".into()), cursor: Some(0), ..Default::default()
        }));
        assert_eq!(commit.len(), 1);
        assert_eq!((editor.as_str(), commit[0].composing), ("a한字z", None));
        assert!(ime.compose(cursor(1)).is_empty());

        apply(&mut editor, ime.compose(composing("かな")));
        apply(&mut editor, ime.compose(cursor(1)));
        apply(&mut editor, ime.compose(CompositionUpdate { ended: true, ..Default::default() }));
        assert_eq!(editor, "a한字z");
    }

    #[test]
    fn clearing_or_cancelling_a_composition_removes_it() {
        let mut ime = composer("ab", 2, 2);
        let mut editor = "ab".to_owned();
        apply(&mut editor, ime.compose(composing("ㅎ")));
        let events = apply(&mut editor, ime.compose(composing("")));
        assert_eq!((events[0].text.as_str(), events[0].composing), ("ab", None));
        assert!(ime.compose(CompositionUpdate { ended: true, ..Default::default() }).is_empty());

        apply(&mut editor, ime.compose(composing("か")));
        let events = apply(&mut editor, ime.compose(CompositionUpdate { ended: true, ..Default::default() }));
        assert_eq!((events[0].text.as_str(), events[0].composing), ("ab", None));
        assert_eq!(editor, "ab");
    }

    #[test]
    fn composition_replaces_a_reversed_selection_in_utf16_units() {
        let mut ime = composer("x😀yz", 6, 5);
        let mut editor = "x😀yz".to_owned();
        let events = apply(&mut editor, ime.compose(composing("한")));
        assert_eq!(events[0].text, "x😀한z");
        assert_eq!(events[0].composing, Some((3, 4)));
        assert_eq!((events[0].selection_start, events[0].selection_end), (4, 4));
        let events = apply(&mut editor, ime.compose(CompositionUpdate {
            composition: Some("かな😀".into()),
            cursor: Some(1),
            ..Default::default()
        }));
        assert_eq!(events[0].composing, Some((3, 7)));
        assert_eq!((events[0].selection_start, events[0].selection_end), (4, 4));
    }

    #[test]
    fn editor_changes_end_the_composition_where_it_stands() {
        let mut ime = composer("ab", 2, 2);
        ime.compose(composing("ㅎ"));
        // Republishing the snapshot just applied (caret after ㅎ, UTF-8 byte 5) is not an
        // interruption.
        assert!(!ime.publish(1, 7, "abㅎ", 5, 5).cancel);
        // A click moves the caret: the editor keeps the syllable and leaves composition.
        let interruption = ime.publish(1, 7, "abㅎ", 0, 0);
        assert!(interruption.cancel);
        let notify = interruption.notify.unwrap();
        assert_eq!((notify.text.as_str(), notify.composing, notify.selection_start), ("abㅎ", None, 0));
        // The next composition starts at the new caret.
        assert_eq!(ime.compose(composing("ㄱ"))[0].text, "ㄱabㅎ");

        // Focus moves to another editor: nothing to tell the old one.
        let interruption = ime.publish(2, 8, "other", 5, 5);
        assert!(interruption.cancel && interruption.notify.is_none());
    }

    #[test]
    fn blurring_the_editor_discards_only_an_active_composition() {
        let mut ime = composer("ab", 2, 2);
        assert_eq!(ime.area(), 1);
        assert!(!ime.clear(0), "no area never matches the published editor");
        assert!(!ime.clear(2), "another area is not the published editor");
        ime.compose(composing("ㅎ"));
        assert!(ime.clear(1));
        assert!(!ime.has_editor());
        assert!(ime.compose(composing("ㅎ")).is_empty(), "nothing is composed without an editor");
        let mut ime = composer("ab", 2, 2);
        assert!(!ime.clear(1), "no composition to discard");
    }
}
