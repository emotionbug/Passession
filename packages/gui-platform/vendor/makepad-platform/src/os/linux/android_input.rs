//! The render thread keeps the last published Editable as the next patch base.
//! Widget corrections are asynchronous: an IME that typed ahead will not have
//! applied them, so the next Java revision identifies which base it used.
use crate::event::{keyboard::ime_replacement, TextImeEvent, TextImeSnapshot};
use std::rc::Rc;

#[derive(Debug)]
pub struct Edit {
    pub session: u64,
    pub revision: u64,
    pub corrected: bool,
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
    /// A correction targets this local revision; a new session replaces it.
    pub revision: u64,
    pub range: (usize, usize),
    /// None moves the selection, or clears the owner when restarting.
    pub replacement: Option<Vec<u16>>,
    pub selection: (usize, usize),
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

    fn update(self, session: u64, revision: u64, replacement: Option<Vec<u16>>) -> Update {
        Update {
            session, revision, replacement, restart: false,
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

impl Correction {
    fn matches(&self, base: &str, text: &str, selection: (usize, usize)) -> bool {
        let [anchor, caret, length] = self.change.positions;
        if selection != (anchor.byte, caret.byte) || length.byte != text.len() { return false; }
        let Some(inserted) = &self.replacement else { return base == text };
        let start = self.change.start.byte;
        let end = self.change.end.byte;
        text.starts_with(&base[..start]) && text[start..].starts_with(inserted.as_str())
            && text.ends_with(&base[end..])
    }
}

#[derive(Default)]
pub(super) struct Mirror {
    event: TextImeEvent,
    positions: [Position; 3],
    dispatching: bool,
    correction: Option<Correction>,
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
        snapshot.composing = None;
    }

    fn accept_correction(&mut self) {
        if let Some(correction) = self.correction.take() {
            self.apply(correction.change, correction.replacement.as_deref());
        }
    }

    pub fn receive(&mut self, edit: Edit) -> Admission {
        if edit.session != self.session() || edit.revision <= self.revision() {
            return Admission::Stale;
        }
        if edit.revision != self.revision() + 1 || (edit.corrected && self.correction.is_none()) {
            return Admission::Resync;
        }
        if edit.corrected { self.accept_correction(); }
        let mut change = Change { positions: self.positions, ..Default::default() };
        let old = &self.event.text;
        if let Some(replacement) = &edit.replacement {
            let (from, to) = edit.range;
            let start = at_unit(old, from, &self.positions);
            let end = at_unit(old, to, &[start, self.positions[0], self.positions[1], self.positions[2]]);
            if from > to || start.unit != from || end.unit != to { return Admission::Resync; }
            change.replace(start, end, replacement.text.len(), replacement.units);
        }
        self.correction = None;
        let snapshot = Rc::make_mut(&mut self.event.0);
        if let Some(replacement) = edit.replacement {
            snapshot.text.replace_range(change.start.byte..change.end.byte, &replacement.text);
        }
        let [a, b, length] = change.positions;
        let anchor = at_unit(&snapshot.text, edit.selection.0, &change.positions);
        let caret = at_unit(&snapshot.text, edit.selection.1, &[anchor, a, b, length]);
        self.positions = [anchor, caret, length];
        snapshot.revision = edit.revision;
        snapshot.selection_bytes = (anchor.byte, caret.byte);
        (snapshot.selection_start, snapshot.selection_end) = edit.selection;
        snapshot.composing = edit.composing;
        self.dispatching = true;
        Admission::Dispatch(self.event.clone())
    }

    pub fn finish(&mut self) -> Option<Update> {
        self.dispatching = false;
        let correction = self.correction.as_mut()?;
        Some(correction.change.update(self.event.session, self.event.revision, correction.transfer.take()))
    }

    fn reset(&mut self) {
        let session = self.session() + 1;
        self.dispatching = false;
        self.correction = None;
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
        } else if self.dispatching {
            // Multiple widget publications in one event have a single Java base.
            self.correction = None;
        } else if let Some(correction) = &self.correction {
            if correction.matches(&self.event.text, text, selection) { return None; }
            // Java applies posted updates in order. A newer local revision will
            // reject this base and request a complete snapshot instead.
            self.accept_correction();
        }
        let mut change = Change { positions: self.positions, ..Default::default() };
        let old = &self.event.text;
        let (replacement, transfer) = if !restart && old == text {
            if self.event.selection_bytes == selection
                && self.positions[0].unit == self.event.selection_start
                && self.positions[1].unit == self.event.selection_end { return None; }
            (None, None)
        } else {
            let (from, to, inserted) = ime_replacement(old, text);
            let start = at_byte(old, from, &self.positions);
            let end = at_byte(old, to, &[start, self.positions[0], self.positions[1], self.positions[2]]);
            let encoded: Vec<u16> = inserted.encode_utf16().collect();
            change.replace(start, end, inserted.len(), encoded.len());
            (Some(inserted), Some(encoded))
        };
        let [a, b, length] = change.positions;
        let anchor = at_byte(text, selection.0, &change.positions);
        let caret = at_byte(text, selection.1, &[anchor, a, b, length]);
        change.positions = [anchor, caret, length];
        if self.dispatching {
            self.correction = Some(Correction { change, replacement: replacement.map(str::to_owned), transfer });
            return None;
        }
        let revision = self.revision();
        self.apply(change, replacement);
        if !restart {
            let snapshot = Rc::make_mut(&mut self.event.0);
            snapshot.session += 1;
            snapshot.revision = 0;
        }
        Some(Update { restart, ..change.update(self.session(), revision, transfer) })
    }

    pub fn resync(&mut self) -> Update {
        self.accept_correction();
        let snapshot = Rc::make_mut(&mut self.event.0);
        snapshot.session += 1;
        snapshot.revision = 0;
        snapshot.composing = None;
        Update {
            session: snapshot.session, revision: 0, restart: true,
            range: (0, 0), replacement: Some(snapshot.text.encode_utf16().collect()),
            selection: (self.positions[0].unit, self.positions[1].unit),
        }
    }

    pub fn clear(&mut self) -> Update {
        self.reset();
        Update { session: self.session(), revision: 0, range: (0, 0), replacement: None, selection: (0, 0), restart: true }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(revision: u64, range: (usize, usize), replacement: Option<&str>, selection: (usize, usize)) -> Edit {
        let replacement = replacement.map(|text| Inserted {
            text: text.to_owned(), units: text.encode_utf16().count(),
        });
        Edit { session: 1, revision, corrected: false, range, replacement, selection, composing: None }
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
        assert_eq!((moved.session, moved.replacement, moved.selection), (2, None, (3, 1)));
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
            let mut next = edit(2, (end, end), Some("3"), (end + 1, end + 1));
            next.corrected = corrected;
            let Admission::Dispatch(next) = mirror.receive(next) else { panic!() };
            assert_eq!(next.text, if corrected { "123" } else { "12x3" });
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
        assert_eq!((moved.session, moved.revision, moved.selection), (2, 1, (1, 3)));
        assert!(moved.replacement.is_none());
        assert!(matches!(mirror.receive(edit(2, (6, 6), Some("x"), (7, 7))), Admission::Stale));
        assert_eq!(mirror.resync().replacement, encoded("A😀한 글Z"));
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
