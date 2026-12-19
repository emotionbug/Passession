//! A session identifies one editor. Within it, Java revisions order local
//! edits. Java applies native patches for that revision in FIFO order and
//! acknowledges each before sending any edit based on it.
use crate::event::{keyboard::ime_replacement, TextImeEvent, TextImeSnapshot};
use std::{collections::VecDeque, rc::Rc};

#[derive(Debug)]
pub struct Edit {
    pub session: u64,
    pub revision: u64,
    pub range: (usize, usize),
    pub replacement: Option<Inserted>,
    pub selection: (usize, usize),
    pub composing: Option<(usize, usize)>,
}

#[derive(Debug)]
pub struct Inserted {
    pub text: String,
    pub units: usize,
}

pub(super) enum Admission {
    Stale,
    Resync,
    Dispatch(TextImeEvent),
}

#[derive(Debug)]
pub(super) struct Update {
    pub session: u64,
    /// Only apply to this Java revision.
    pub revision: u64,
    pub range: (usize, usize),
    /// None moves the selection, or clears the owner when restarting.
    pub replacement: Option<Vec<u16>>,
    pub selection: (usize, usize),
    pub composing: Option<(usize, usize)>,
    pub restart: bool,
}

#[derive(Clone, Copy, Default)]
struct Position {
    byte: usize,
    unit: usize,
}

// A caret, the other selection endpoint and the document end make nearby
// edits cheap without maintaining a per-character index for every document.
fn at_byte(text: &str, byte: usize, anchors: &[Position]) -> Position {
    let mut near = Position::default();
    for &anchor in anchors {
        if anchor.byte.abs_diff(byte) < near.byte.abs_diff(byte) { near = anchor; }
    }
    let unit = if byte >= near.byte {
        near.unit + text[near.byte..byte].encode_utf16().count()
    } else {
        near.unit - text[byte..near.byte].encode_utf16().count()
    };
    Position { byte, unit }
}

fn at_unit(text: &str, unit: usize, anchors: &[Position]) -> Position {
    let mut near = Position::default();
    for &anchor in anchors {
        if anchor.unit.abs_diff(unit) < near.unit.abs_diff(unit) { near = anchor; }
    }
    if near.unit > unit {
        for ch in text[..near.byte].chars().rev() {
            near.byte -= ch.len_utf8();
            near.unit -= ch.len_utf16();
            if near.unit <= unit { break; }
        }
    } else if near.unit < unit {
        for ch in text[near.byte..].chars() {
            if near.unit + ch.len_utf16() > unit { break; }
            near.byte += ch.len_utf8();
            near.unit += ch.len_utf16();
        }
    }
    near
}

#[derive(Clone, Copy, Default)]
struct Change {
    start: Position,
    end: Position,
    // Anchor, caret, length after the change.
    positions: [Position; 3],
}

impl Change {
    fn replace(&mut self, start: Position, end: Position, bytes: usize, units: usize) {
        self.start = start;
        self.end = end;
        let len = self.positions[2];
        self.positions = [
            start,
            Position { byte: start.byte + bytes, unit: start.unit + units },
            Position {
                byte: len.byte - (end.byte - start.byte) + bytes,
                unit: len.unit - (end.unit - start.unit) + units,
            },
        ];
    }

    fn between<'a>(old: &str, positions: [Position; 3], text: &'a str, selection: (usize, usize))
        -> (Self, Option<&'a str>, Option<Vec<u16>>) {
        let mut change = Self { positions, ..Default::default() };
        let (replacement, transfer) = if old == text {
            (None, None)
        } else {
            let (from, to, inserted) = ime_replacement(old, text);
            let start = at_byte(old, from, &positions);
            let end = at_byte(old, to, &[start, positions[0], positions[1], positions[2]]);
            let transfer: Vec<u16> = inserted.encode_utf16().collect();
            change.replace(start, end, inserted.len(), transfer.len());
            (Some(inserted), Some(transfer))
        };
        let [a, b, length] = change.positions;
        let anchor = at_byte(text, selection.0, &change.positions);
        let caret = at_byte(text, selection.1, &[anchor, a, b, length]);
        change.positions = [anchor, caret, length];
        (change, replacement, transfer)
    }

    fn update(self, session: u64, revision: u64, replacement: Option<Vec<u16>>) -> Update {
        Update {
            session, revision, replacement, composing: None, restart: false,
            range: (self.start.unit, self.end.unit),
            selection: (self.positions[0].unit, self.positions[1].unit),
        }
    }
}

struct Correction {
    change: Change,
    replacement: Option<String>,
    transfer: Option<Vec<u16>>,
}

struct Pending {
    change: Change,
    removed: String,
    old_end: usize,
}

impl Pending {
    // Only the replaced run is retained until the UI thread accepts a patch.
    fn inverse(old: &str, positions: [Position; 3], change: Change) -> Self {
        let start = change.start;
        let len = change.positions[2];
        let end = Position {
            byte: len.byte - (positions[2].byte - change.end.byte),
            unit: len.unit - (positions[2].unit - change.end.unit),
        };
        Self {
            change: Change { start, end, positions },
            removed: old[start.byte..change.end.byte].to_owned(),
            old_end: change.end.unit,
        }
    }

    // Map a Java offset forward through this inverse patch.
    fn forward(&self, unit: usize) -> usize {
        let change = self.change;
        if unit < change.start.unit { unit }
        else if unit >= self.old_end { change.end.unit + (unit - self.old_end) }
        else { change.start.unit }
    }
}

struct JavaBase {
    text: String,
    positions: [Position; 3],
    selection: (usize, usize),
    composing: Option<(usize, usize)>,
}

fn apply_edit(text: &mut String, positions: &mut [Position; 3], edit: &Edit)
    -> Option<(usize, usize, usize)> {
    let mut change = Change { positions: *positions, ..Default::default() };
    let mut delta = (0, 0, 0);
    if let Some(replacement) = &edit.replacement {
        let (from, to) = edit.range;
        let start = at_unit(text, from, positions);
        let end = at_unit(text, to, &[start, positions[0], positions[1], positions[2]]);
        if from > to || start.unit != from || end.unit != to { return None; }
        change.replace(start, end, replacement.text.len(), replacement.units);
        text.replace_range(start.byte..end.byte, &replacement.text);
        delta = (start.byte, end.byte, start.byte + replacement.text.len());
    }
    let [a, b, length] = change.positions;
    let anchor = at_unit(text, edit.selection.0, &change.positions);
    let caret = at_unit(text, edit.selection.1, &[anchor, a, b, length]);
    *positions = [anchor, caret, length];
    Some(delta)
}

#[derive(Default)]
pub(super) struct Mirror {
    event: TextImeEvent,
    positions: [Position; 3],
    dispatching: bool,
    correction: Option<Correction>,
    pending: VecDeque<Pending>,
    // A second buffer is needed only when the two threads actually raced.
    concurrent: Option<JavaBase>,
}

impl Mirror {
    pub fn session(&self) -> u64 { self.event.session }
    pub fn revision(&self) -> u64 { self.event.revision }

    fn apply(&mut self, change: Change, replacement: Option<&str>) {
        let snapshot = Rc::make_mut(&mut self.event.0);
        if let Some(text) = replacement {
            snapshot.text.replace_range(change.start.byte..change.end.byte, text);
        }
        self.positions = change.positions;
        let [anchor, caret, _] = self.positions;
        snapshot.selection_bytes = (anchor.byte, caret.byte);
        snapshot.selection_start = anchor.unit;
        snapshot.selection_end = caret.unit;
        snapshot.delta = None;
    }

    pub fn applied(&mut self, session: u64, revision: u64, ended_composition: bool) -> Option<TextImeEvent> {
        if session != self.session() || revision != self.revision() { return None; }
        self.pending.pop_front()?;
        if !ended_composition { return None; }
        self.unmark()
    }

    pub fn unmark(&mut self) -> Option<TextImeEvent> {
        self.event.composing?;
        // Native filtering may have removed the marked text. The editor must
        // see the unmark even if Java's text and selection now match exactly.
        let snapshot = Rc::make_mut(&mut self.event.0);
        snapshot.composing = None;
        snapshot.delta = Some((0, 0, 0));
        self.dispatching = true;
        Some(self.event.clone())
    }

    fn rebase(&mut self, edit: &mut Edit) -> Option<()> {
        let before = self.pending.front()?.change.positions;
        let mut java = JavaBase {
            text: self.event.text.clone(), positions: before,
            selection: edit.selection, composing: edit.composing,
        };
        for patch in self.pending.iter().rev() {
            let change = patch.change;
            if change.start.byte != change.end.byte || !patch.removed.is_empty() {
                java.text.replace_range(change.start.byte..change.end.byte, &patch.removed);
            }
        }
        let (from, to) = edit.range;
        if from > to || to > before[2].unit { return None; }
        let forward = |unit| self.pending.iter().fold(unit, |u, patch| patch.forward(u));
        let selection = |[a, b, _]: [Position; 3]| (a.unit.min(b.unit), a.unit.max(b.unit));
        let (left, right) = selection(before);
        let (anchor, caret) = selection(self.positions);
        let range = if let Some(inserted) = &edit.replacement {
            // Typing (including a batched commit) replaces the *current*
            // selection, not the obsolete one Java still had before Left etc.
            let (new_from, new_to) = if (from, to) == (left, right) {
                (anchor, caret)
            } else if left == right && anchor == caret && to == left && from < to {
                // A subsequent IME revision can replace the run just typed
                // ahead. Follow that run if it moved with the caret.
                let count = to - from;
                let prior = at_unit(&self.event.text, caret.saturating_sub(count), &self.positions);
                let old = at_unit(&java.text, from, &before);
                let same_run = caret - prior.unit == count
                    && self.event.text[prior.byte..self.positions[1].byte] == java.text[old.byte..before[1].byte];
                // Backspacing a rejected character must not delete the
                // accepted character immediately before it.
                if same_run || (inserted.text.is_empty() && forward(from) != forward(to)) {
                    (prior.unit, caret)
                } else {
                    (forward(from), forward(to))
                }
            } else if left == right && anchor == caret && from == left && inserted.text.is_empty() {
                let mut next = at_unit(&self.event.text, caret + (to - from), &self.positions);
                if next.unit == caret && caret < self.positions[2].unit {
                    next.unit += self.event.text[next.byte..].chars().next()?.len_utf16();
                }
                (caret, next.unit)
            } else {
                (forward(from), forward(to))
            };
            Some((new_from, new_to))
        } else { None };
        apply_edit(&mut java.text, &mut java.positions, edit)?;
        if let (Some((new_from, new_to)), Some(inserted)) = (range, &edit.replacement) {
            edit.range = (new_from, new_to);
            let map = |unit: usize| {
                if (from..=from + inserted.units).contains(&unit) {
                    return new_from + (unit - from);
                }
                if unit < from { return forward(unit).min(new_from); }
                let old = unit - inserted.units + (to - from);
                new_from + inserted.units + forward(old).saturating_sub(new_to)
            };
            edit.selection = (map(edit.selection.0), map(edit.selection.1));
            edit.composing = edit.composing.map(|(a, b)| (map(a), map(b)));
        } else {
            edit.selection = if edit.selection == (before[0].unit, before[1].unit) {
                (self.positions[0].unit, self.positions[1].unit)
            } else {
                (forward(edit.selection.0), forward(edit.selection.1))
            };
            edit.composing = edit.composing.map(|(a, b)| (forward(a), forward(b)));
        }
        self.pending.clear();
        self.concurrent = Some(java);
        Some(())
    }

    pub fn receive(&mut self, mut edit: Edit) -> Admission {
        if edit.session != self.session() || edit.revision <= self.revision() {
            return Admission::Stale;
        }
        if edit.revision != self.revision() + 1 || (!self.pending.is_empty() && self.rebase(&mut edit).is_none()) {
            return Admission::Resync;
        }
        let snapshot = Rc::make_mut(&mut self.event.0);
        let Some(delta) = apply_edit(&mut snapshot.text, &mut self.positions, &edit) else {
            return Admission::Resync;
        };
        snapshot.delta = Some(delta);
        snapshot.revision = edit.revision;
        snapshot.selection_bytes = (self.positions[0].byte, self.positions[1].byte);
        (snapshot.selection_start, snapshot.selection_end) = edit.selection;
        snapshot.composing = edit.composing;
        self.dispatching = true;
        Admission::Dispatch(self.event.clone())
    }

    pub fn finish(&mut self) -> Option<Update> {
        self.dispatching = false;
        let corrected = self.correction.is_some();
        if let Some(patch) = self.correction.take() {
            if self.concurrent.is_none() {
                return Some(self.send(patch.change, patch.replacement.as_deref(), patch.transfer));
            }
            self.apply(patch.change, patch.replacement.as_deref());
        }
        let java = self.concurrent.take()?;
        let (change, _, transfer) = Change::between(&java.text, java.positions,
            &self.event.text, self.event.selection_bytes);
        let composing = if corrected { None } else { self.event.composing };
        if transfer.is_none() && java.selection == (self.positions[0].unit, self.positions[1].unit)
            && composing == java.composing { return None; }
        self.pending.push_back(Pending::inverse(&java.text, java.positions, change));
        Some(Update { composing, ..change.update(self.session(), self.revision(), transfer) })
    }

    fn send(&mut self, change: Change, replacement: Option<&str>, transfer: Option<Vec<u16>>) -> Update {
        self.pending.push_back(Pending::inverse(&self.event.text, self.positions, change));
        self.apply(change, replacement);
        change.update(self.session(), self.revision(), transfer)
    }

    fn reset(&mut self) {
        let session = self.session() + 1;
        self.dispatching = false;
        self.correction = None;
        self.concurrent = None;
        self.pending.clear();
        self.positions = Default::default();
        let snapshot = TextImeSnapshot { session, ..Default::default() };
        if let Some(current) = Rc::get_mut(&mut self.event.0) {
            *current = snapshot;
        } else {
            self.event = TextImeEvent(Rc::new(snapshot));
        }
    }

    pub fn publish(&mut self, text: &str, selection: (usize, usize), restart: bool) -> Option<Update> {
        if restart {
            self.reset();
            let (change, _, transfer) = Change::between("", self.positions, text, selection);
            self.apply(change, Some(text));
            return Some(Update { restart: true, ..change.update(self.session(), 0, Some(transfer.unwrap_or_default())) });
        }
        // Multiple publications during one dispatch share a single Java base.
        self.correction = None;
        let (change, replacement, transfer) = Change::between(&self.event.text, self.positions, text, selection);
        if replacement.is_none() && self.event.selection_bytes == selection
            && self.positions[0].unit == self.event.selection_start
            && self.positions[1].unit == self.event.selection_end { return None; }
        if self.dispatching {
            self.correction = Some(Correction { change, replacement: replacement.map(str::to_owned), transfer });
            return None;
        }
        Some(self.send(change, replacement, transfer))
    }

    pub fn resync(&mut self) -> Update {
        self.pending.clear();
        self.concurrent = None;
        let snapshot = Rc::make_mut(&mut self.event.0);
        snapshot.session += 1;
        snapshot.revision = 0;
        snapshot.delta = None;
        snapshot.composing = None;
        Update {
            session: snapshot.session, revision: 0, restart: true, composing: None,
            range: (0, 0), replacement: Some(snapshot.text.encode_utf16().collect()),
            selection: (self.positions[0].unit, self.positions[1].unit),
        }
    }

    pub fn clear(&mut self) -> Update {
        self.reset();
        Update { session: self.session(), revision: 0, range: (0, 0), replacement: None,
            selection: (0, 0), composing: None, restart: true }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(revision: u64, range: (usize, usize), replacement: Option<&str>, selection: (usize, usize)) -> Edit {
        let replacement = replacement.map(|text| Inserted {
            text: text.to_owned(), units: text.encode_utf16().count(),
        });
        Edit { session: 1, revision, range, replacement, selection, composing: None }
    }

    fn encoded(text: &str) -> Option<Vec<u16>> {
        Some(text.encode_utf16().collect())
    }

    #[test]
    fn native_moves_and_replacements_use_old_utf16_ranges_and_new_selection() {
        let mut mirror = Mirror::default();
        let first = mirror.publish("A😀하Z", (8, 5), true).unwrap();
        assert_eq!((first.restart, first.replacement, first.selection), (true, encoded("A😀하Z"), (4, 3)));
        let moved = mirror.publish("A😀하Z", (5, 1), false).unwrap();
        assert_eq!((moved.session, moved.replacement, moved.selection), (1, None, (3, 1)));
        let update = mirror.publish("A😀한\0𐐷Z", (13, 8), false).unwrap();
        assert_eq!((update.range, update.replacement, update.selection), ((3, 4), encoded("한\0𐐷"), (7, 4)));
        let delete = mirror.publish("AZ", (1, 1), false).unwrap();
        assert_eq!((delete.range, delete.replacement), ((1, 7), encoded("")));
        let clear = mirror.clear();
        assert!(clear.restart && clear.replacement.is_none());
        assert!(matches!(mirror.receive(edit(1, (0, 0), Some("stale"), (5, 5))), Admission::Stale));
        let empty = mirror.publish("", (0, 0), true).unwrap();
        assert!(empty.restart && empty.replacement == encoded(""));
    }

    #[test]
    fn composing_selection_and_unmark_do_not_echo_or_mutate_retained_hits() {
        let mut mirror = Mirror::default();
        mirror.publish("A😀Z", (5, 5), true);
        let mut syllable = edit(1, (3, 3), Some("한"), (4, 4));
        syllable.composing = Some((3, 4));
        let Admission::Dispatch(first) = mirror.receive(syllable) else { panic!() };
        assert_eq!((first.text.as_str(), first.selection_utf8(), first.composing), ("A😀한Z", (8, 8), Some((3, 4))));
        assert!(mirror.publish(&first.text, first.selection_utf8(), false).is_none());
        assert!(mirror.finish().is_none());
        let Admission::Dispatch(second) = mirror.receive(edit(2, (0, 0), None, (4, 1))) else { panic!() };
        assert_eq!((second.text.as_str(), second.selection_utf8(), second.composing), ("A😀한Z", (8, 1), None));
        assert_eq!(first.composing, Some((3, 4)));
        assert!(mirror.finish().is_none());
    }

    #[test]
    fn delayed_filter_correction_does_not_change_the_base_of_typed_ahead_text() {
        for corrected in [false, true] {
            let mut mirror = Mirror::default();
            mirror.publish("12", (2, 2), true);
            assert!(matches!(mirror.receive(edit(1, (2, 2), Some("x"), (3, 3))), Admission::Dispatch(_)));
            mirror.publish("12", (2, 2), false);
            let correction = mirror.finish().unwrap();
            assert_eq!((correction.session, correction.revision, correction.range, correction.replacement), (1, 1, (2, 3), encoded("")));
            assert!(mirror.publish("12", (2, 2), false).is_none());
            let end = if corrected { 2 } else { 3 };
            if corrected { mirror.applied(1, 1, false); }
            let next = edit(2, (end, end), Some("3"), (end + 1, end + 1));
            let Admission::Dispatch(next) = mirror.receive(next) else { panic!() };
            assert_eq!(next.text, "123");
            assert_eq!(next.selection_utf8(), (3, 3));
            let fix = mirror.finish();
            if corrected { assert!(fix.is_none()); }
            else { assert_eq!(fix.unwrap().range, (2, 3)); }
        }
    }

    #[test]
    fn corrected_multiline_paste_is_the_base_of_the_next_native_cursor_move() {
        let mut mirror = Mirror::default();
        mirror.publish("A😀Z", (5, 5), true);
        let paste = edit(1, (3, 3), Some("한\n글"), (6, 6));
        let Admission::Dispatch(snapshot) = mirror.receive(paste) else { panic!() };
        assert_eq!(snapshot.text, "A😀한\n글Z");
        mirror.publish("A😀한 글Z", (12, 12), false);
        let correction = mirror.finish().unwrap();
        assert_eq!((correction.range, correction.replacement), ((4, 5), encoded(" ")));
        let moved = mirror.publish("A😀한 글Z", (1, 5), false).unwrap();
        assert_eq!((moved.session, moved.revision, moved.selection), (1, 1, (1, 3)));
        assert!(moved.replacement.is_none());
        let Admission::Dispatch(next) = mirror.receive(edit(2, (6, 6), Some("x"), (7, 7))) else { panic!() };
        assert_eq!(next.text, "Ax한 글Z");
        assert_eq!(next.selection_utf8(), (2, 2));
        let fix = mirror.finish().unwrap();
        assert_eq!((fix.range, fix.replacement), ((1, 7), encoded("x한 글")));
    }

    #[test]
    fn typing_ahead_tracks_native_cursor_and_reconciles_only_the_latest_revision() {
        let mut mirror = Mirror::default();
        mirror.publish("a😀b", (6, 6), true);
        mirror.publish("a😀b", (5, 5), false);
        let Admission::Dispatch(first) = mirror.receive(edit(1, (4, 4), Some("한"), (5, 5))) else { panic!() };
        assert_eq!(first.text, "a😀한b");
        let fix = mirror.finish().unwrap();
        assert_eq!((fix.range, fix.replacement), ((3, 5), encoded("한b")));
        let Admission::Dispatch(next) = mirror.receive(edit(2, (5, 5), Some("글"), (6, 6))) else { panic!() };
        assert_eq!(next.text, "a😀한글b");
        assert_eq!(next.selection_utf8(), (11, 11));
        let fix = mirror.finish().unwrap();
        assert_eq!((fix.range, fix.replacement), ((3, 6), encoded("한글b")));
        mirror.applied(1, 2, false);
        assert!(matches!(mirror.receive(edit(2, (5, 5), Some("글"), (6, 6))), Admission::Stale));
        let Admission::Dispatch(next) = mirror.receive(edit(3, (5, 5), Some("!"), (6, 6))) else { panic!() };
        assert_eq!(next.text, "a😀한글!b");
        assert!(mirror.finish().is_none());
    }

    #[test]
    fn acknowledged_prefix_and_unfinished_batch_use_the_right_selection_and_owner() {
        let mut mirror = Mirror::default();
        mirror.publish("abc", (3, 3), true);
        mirror.publish("axc", (2, 2), false);
        mirror.publish("axc", (2, 1), false);
        mirror.applied(1, 0, false);
        let mut batch = edit(1, (2, 2), Some("h😀"), (5, 3));
        batch.composing = Some((2, 5));
        let Admission::Dispatch(next) = mirror.receive(batch) else { panic!() };
        assert_eq!(next.text, "ah😀c");
        assert_eq!(next.selection_utf8(), (6, 2));
        let fix = mirror.finish().unwrap();
        assert_eq!((fix.selection, fix.composing), ((4, 2), Some((1, 4))));
        mirror.publish("other", (5, 5), true);
        assert!(mirror.applied(1, 1, true).is_none());
        assert!(matches!(mirror.receive(edit(2, (0, 1), Some("x"), (1, 1))), Admission::Stale));
        assert_eq!(mirror.resync().replacement, encoded("other"));
    }

    #[test]
    fn composing_correction_unmarks_once_and_keeps_the_filtered_widget_text() {
        let mut mirror = Mirror::default();
        mirror.publish("12", (2, 2), true);
        let mut input = edit(1, (2, 2), Some("x"), (3, 3));
        input.composing = Some((2, 3));
        assert!(matches!(mirror.receive(input), Admission::Dispatch(_)));
        mirror.publish("12", (2, 2), false);
        let update = mirror.finish().unwrap();
        let unmark = mirror.applied(update.session, update.revision, true).unwrap();
        assert_eq!((unmark.text.as_str(), unmark.composing), ("12", None));
        assert!(mirror.publish("12", (2, 2), false).is_none());
        assert!(mirror.finish().is_none());
        assert!(mirror.applied(1, 1, true).is_none());
    }

    #[test]
    fn delta_preserves_repeated_edit_position_and_checks_different_widget_bases() {
        let mut mirror = Mirror::default();
        mirror.publish("aa😀", (1, 1), true);
        let Admission::Dispatch(edit) = mirror.receive(edit(1, (1, 1), Some("a"), (2, 2))) else { panic!() };
        assert_eq!(edit.replacement("aa😀"), (1, 1, "a"));
        for previous in ["aaa😀", "ba😀", "aa😁", "é😀", "a"] {
            let (from, to, text) = edit.replacement(previous);
            let mut widget = previous.to_owned();
            widget.replace_range(from..to, text);
            assert_eq!(widget, edit.text);
        }
    }

    #[test]
    fn typing_after_native_paste_and_composing_rewrite_never_replays_the_old_document() {
        let mut mirror = Mirror::default();
        mirror.publish("ab", (2, 2), true);
        mirror.publish("a😀b", (5, 5), false);
        let mut first = edit(1, (2, 2), Some("ㅎ"), (3, 3));
        first.composing = Some((2, 3));
        let Admission::Dispatch(first) = mirror.receive(first) else { panic!() };
        assert_eq!(first.text, "a😀ㅎb");
        assert_eq!(mirror.finish().unwrap().composing, Some((3, 4)));
        let mut next = edit(2, (2, 3), Some("하"), (3, 3));
        next.composing = Some((2, 3));
        let Admission::Dispatch(next) = mirror.receive(next) else { panic!() };
        assert_eq!(next.text, "a😀하b");
        assert_eq!(next.composing, Some((3, 4)));
        assert_eq!(next.selection_utf8(), (8, 8));
        let fix = mirror.finish().unwrap();
        assert_eq!((fix.range, fix.replacement), ((1, 3), encoded("😀하b")));
    }

    #[test]
    fn backspace_of_a_filtered_character_does_not_delete_an_accepted_digit() {
        let mut mirror = Mirror::default();
        mirror.publish("12", (2, 2), true);
        assert!(matches!(mirror.receive(edit(1, (2, 2), Some("x"), (3, 3))), Admission::Dispatch(_)));
        mirror.publish("12", (2, 2), false);
        mirror.finish();
        let Admission::Dispatch(next) = mirror.receive(edit(2, (2, 3), Some(""), (2, 2))) else { panic!() };
        assert_eq!(next.text, "12");
        assert!(mirror.finish().is_none());
    }

    #[test]
    fn selection_only_batch_supersedes_an_unacknowledged_cursor_move() {
        let mut mirror = Mirror::default();
        mirror.publish("abc", (3, 3), true);
        mirror.publish("abc", (1, 1), false);
        let Admission::Dispatch(next) = mirror.receive(edit(1, (0, 0), None, (2, 0))) else { panic!() };
        assert_eq!(next.selection_utf8(), (2, 0));
        assert!(mirror.finish().is_none());
    }

    #[test]
    fn missing_revisions_and_split_surrogates_never_patch_the_wrong_text() {
        let mut mirror = Mirror::default();
        mirror.publish("😀", (4, 4), true);
        assert!(matches!(mirror.receive(edit(2, (0, 0), Some("a"), (1, 1))), Admission::Resync));
        assert!(matches!(mirror.receive(edit(1, (1, 2), Some("x"), (2, 2))), Admission::Resync));
        let reset = mirror.resync();
        assert_eq!((reset.session, reset.replacement, reset.selection), (2, encoded("😀"), (2, 2)));
        assert!(matches!(mirror.receive(edit(1, (0, 2), None, (0, 0))), Admission::Stale));
    }
}
