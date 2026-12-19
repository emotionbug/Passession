//! The source editor's text model (Flutter `SourceController` + the `TextEditingValue` it edits):
//! a `\n`-separated buffer with a line index, a selection in byte offsets, grapheme/word
//! navigation, grouped undo/redo and literal find/replace. All offsets are UTF-8 byte offsets on
//! char boundaries.

mod find;

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use makepad_widgets::event::TextImeEvent;
use makepad_widgets::text_input::{
    EditKind, InputMode, TextEditShortcut, TextInputKeyCommand, TextInputMotion,
    text_input_word_boundary,
};
use makepad_widgets::{
    Cx, DVec2, FingerDownEvent, FingerUpEvent, MouseButton, TextActionCapabilities, TextDrop,
    TextHandleEndpoint, TextInteraction, TextSelectionController, TextSelectionUnit,
};
use unicode_segmentation::UnicodeSegmentation;

use super::geometry::Geometry;
use find::{FindCache, Matches};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Selection {
    pub anchor: usize,
    pub head: usize,
}

impl Selection {
    pub fn caret(offset: usize) -> Selection {
        Selection {
            anchor: offset,
            head: offset,
        }
    }

    pub fn start(&self) -> usize {
        self.anchor.min(self.head)
    }

    pub fn end(&self) -> usize {
        self.anchor.max(self.head)
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

#[derive(Clone, Debug)]
struct Edit {
    start: usize,
    removed: String,
    inserted: String,
}

#[derive(Clone, Debug)]
struct Group {
    kind: EditKind,
    edits: Vec<Edit>,
    before: Selection,
    after: Selection,
}

#[derive(Default)]
pub struct TextBuffer {
    // Search and syntax highlighting can read the same revision on background threads.
    text: Arc<String>,
    line_starts: Vec<usize>,
    pub(super) geometry: Geometry,
    find: FindCache,
    pub selection: Selection,
    undo: Vec<Group>,
    redo: Vec<Group>,
    /// Typing into the last group extends it until this is cleared (caret moved, other edit).
    open_group: bool,
    /// Bumps on every text change.
    pub revision: u64,
    ime_composing: bool,
}

impl TextBuffer {
    pub fn new(text: String) -> TextBuffer {
        let mut buffer = TextBuffer {
            text: Arc::new(text),
            line_starts: Vec::new(),
            ..TextBuffer::default()
        };
        buffer.index();
        buffer
    }

    fn index(&mut self) {
        self.line_starts.clear();
        self.line_starts.push(0);
        self.line_starts.extend(newline_starts(&self.text, 0));
        self.geometry = Geometry::default();
    }

    pub(super) fn ensure_geometry(&mut self, cols: usize, font_size: f64) -> bool {
        self.geometry
            .update(&self.text, &self.line_starts, cols, font_size)
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn snapshot(&self) -> &Arc<String> {
        &self.text
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    pub fn line_start(&self, line: usize) -> usize {
        self.line_starts[line.min(self.line_starts.len() - 1)]
    }

    /// The end of `line`, before its `\n`.
    pub fn line_end(&self, line: usize) -> usize {
        match self.line_starts.get(line + 1) {
            Some(next) => next - 1,
            None => self.text.len(),
        }
    }

    pub fn line(&self, line: usize) -> &str {
        &self.text[self.line_start(line)..self.line_end(line)]
    }

    /// Zero-based line of a byte offset.
    pub fn line_of(&self, offset: usize) -> usize {
        match self.line_starts.binary_search(&offset.min(self.text.len())) {
            Ok(line) => line,
            Err(next) => next - 1,
        }
    }

    /// One-based (line, column) with the column in characters (Flutter `locationAt`).
    pub fn location(&self, offset: usize) -> (usize, usize) {
        let offset = floor_boundary(&self.text, offset.min(self.text.len()));
        let line = self.line_of(offset);
        let column = self.text[self.line_start(line)..offset].chars().count();
        (line + 1, column + 1)
    }

    /// Byte offset of a one-based (line, column), clamped into the line (Flutter `offsetAt`).
    pub fn offset_at(&self, line: usize, column: usize) -> usize {
        let line = (line.max(1) - 1).min(self.line_count() - 1);
        let start = self.line_start(line);
        let end = self.line_end(line);
        match self.text[start..end].char_indices().nth(column.max(1) - 1) {
            Some((index, _)) => start + index,
            None => end,
        }
    }

    pub fn selected_text(&self) -> &str {
        &self.text[self.selection.start()..self.selection.end()]
    }

    /// Replaces the whole text (a reload or a remote change); selection is clamped and history
    /// dropped, as a controller value replacement did.
    pub fn set_text(&mut self, text: String) {
        if text == *self.text {
            return;
        }
        self.text = Arc::new(text);
        self.index();
        let clamp = |offset: usize, text: &str| floor_boundary(text, offset.min(text.len()));
        self.selection = Selection {
            anchor: clamp(self.selection.anchor, &self.text),
            head: clamp(self.selection.head, &self.text),
        };
        self.undo.clear();
        self.redo.clear();
        self.end_composition();
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn set_selection(&mut self, selection: Selection) {
        let len = self.text.len();
        self.selection = Selection {
            anchor: floor_boundary(&self.text, selection.anchor.min(len)),
            head: floor_boundary(&self.text, selection.head.min(len)),
        };
        self.open_group = false;
    }

    /// Move one semantic endpoint without swapping the fixed end when handles cross.
    /// Layout hit tests use source byte offsets; clamp through the same UTF-8 boundary
    /// path as keyboard selection without editing text or disturbing IME composition.
    pub fn move_selection_handle(&mut self, endpoint: TextHandleEndpoint, offset: usize) {
        let (anchor, head) = TextSelectionController::handle_range(
            (self.selection.anchor, self.selection.head),
            endpoint,
            floor_boundary(&self.text, offset),
        );
        let composing_group = self.ime_composing && self.open_group;
        self.set_selection(Selection { anchor, head });
        if composing_group {
            self.open_group = true;
            if let Some(group) = self.undo.last_mut() {
                group.after = self.selection;
            }
        }
    }

    /// Moves the head, keeping the anchor when extending.
    pub fn move_head(&mut self, head: usize, extend: bool) {
        let head = floor_boundary(&self.text, head.min(self.text.len()));
        self.selection = if extend {
            Selection {
                anchor: self.selection.anchor,
                head,
            }
        } else {
            Selection::caret(head)
        };
        self.open_group = false;
    }

    fn replace_text(&mut self, start: usize, end: usize, inserted: &str) {
        let first = self.line_of(start);
        let last = if start == end {
            first
        } else {
            self.line_of(end)
        };
        // A start at `end` belongs to a newline consumed by the edit. Starts strictly
        // after `end` survive, and only their absolute byte offsets change.
        let following = &mut self.line_starts[last + 1..];
        if inserted.len() != end - start {
            for offset in following {
                *offset = *offset - (end - start) + inserted.len();
            }
        }
        let old_starts = first + 1..last + 1;
        let mut new_starts = newline_starts(inserted, start).peekable();
        let mut added = 0;
        if !old_starts.is_empty() || new_starts.peek().is_some() {
            // `splice` consumes the inserted starts without scanning any surviving text.
            self.line_starts
                .splice(old_starts, new_starts.inspect(|_| added += 1));
        }
        self.geometry.invalidate(first..last + 1, added + 1);
        Arc::make_mut(&mut self.text).replace_range(start..end, inserted);
    }

    /// Replaces `start..end` with `text`, recording undo; the caret lands after the insertion.
    pub fn replace(&mut self, start: usize, end: usize, text: &str, kind: EditKind) {
        let start = floor_boundary(&self.text, start.min(self.text.len()));
        let end = floor_boundary(&self.text, end.min(self.text.len())).max(start);
        if &self.text[start..end] == text {
            if start != end {
                self.set_selection(Selection::caret(end));
            }
            return;
        }
        self.ime_composing = false;
        self.record_edit(
            start..end,
            Cow::Borrowed(text),
            kind,
            Selection::caret(start + text.len()),
        );
    }

    fn record_edit(
        &mut self,
        range: Range<usize>,
        text: Cow<'_, str>,
        kind: EditKind,
        after: Selection,
    ) {
        let before = self.selection;
        let start = range.start;
        let removed = self.text[range.clone()].to_owned();
        self.replace_text(start, range.end, &text);
        self.revision = self.revision.wrapping_add(1);
        let edit = Edit {
            start,
            removed,
            inserted: text.into_owned(),
        };
        self.selection = after;
        self.redo.clear();
        let extend = self.open_group
            && kind != EditKind::Other
            && self
                .undo
                .last()
                .is_some_and(|group| group.kind == kind && group.after == before);
        if extend {
            let group = self.undo.last_mut().unwrap();
            group.edits.push(edit);
            group.after = after;
        } else {
            self.undo.push(Group {
                kind,
                edits: vec![edit],
                before,
                after,
            });
            if self.undo.len() > 500 {
                self.undo.remove(0);
            }
        }
        self.open_group = kind != EditKind::Other;
    }

    /// Inserts at the selection (typing, paste, IME commit).
    pub fn insert(&mut self, text: &str, kind: EditKind) {
        let (start, end) = (self.selection.start(), self.selection.end());
        self.replace(start, end, text, kind);
    }

    /// Apply a native editor snapshot without resetting undo history.
    pub fn apply_ime(&mut self, event: &TextImeEvent, single_line: bool) {
        let edit = InputMode::lines(single_line).ime_edit(
            event,
            &self.text,
            (self.selection.anchor, self.selection.head),
            self.ime_composing,
        );
        let (anchor, head) = edit.selection;
        let after = Selection { anchor, head };
        if edit.composing && !self.ime_composing {
            self.open_group = false;
        }
        if let Some(kind) = edit.kind {
            self.record_edit(edit.range, edit.replacement, kind, after);
        } else {
            self.selection = after;
            if self.ime_composing
                && self.open_group
                && let Some(group) = self.undo.last_mut()
                && group.kind == EditKind::Ime
            {
                group.after = after;
            }
        }
        self.ime_composing = edit.composing;
        if edit.close_group {
            self.open_group = false;
        }
    }

    pub(super) fn end_composition(&mut self) {
        self.ime_composing = false;
        self.open_group = false;
    }

    pub fn is_composing(&self) -> bool {
        self.ime_composing
    }

    pub(super) fn text_actions(&self, editable: bool) -> TextActionCapabilities {
        let selected = !self.selection.is_empty();
        TextActionCapabilities {
            copy: selected,
            cut: selected && editable,
            paste: editable,
            select_all: !self.is_empty(),
        }
    }

    /// A secondary click can target a new paste position without disturbing a
    /// selection under the pointer (including the trailing half of its last glyph).
    pub(super) fn context_click(&mut self, offset: usize) {
        if !(self.selection.start()..=self.selection.end()).contains(&offset) {
            self.move_head(offset, false);
        }
    }

    pub(super) fn begin_mouse_pointer(
        &mut self,
        drag: &mut TextSelectionController<usize>,
        event: &FingerDownEvent,
        shift: DVec2,
        offset: usize,
        allow_move: bool,
    ) {
        let unit = TextSelectionUnit::from_taps(event.tap_count);
        let abs = event.abs + shift;
        if allow_move
            && event.device.mouse_button() == Some(MouseButton::PRIMARY)
            && unit == TextSelectionUnit::Character
            && !event.modifiers.shift
            && !event.modifiers.alt
            && !self.is_composing()
            && drag.begin_move(abs, (self.selection.anchor, self.selection.head), offset)
        {
            return;
        }
        let initial = self.place_pointer(offset, unit, event.modifiers.shift);
        drag.begin(abs, false, unit, initial);
    }

    /// The controller holds offsets into the original revision. Never slice a
    /// replacement model, even if the mouse is released before the next draw.
    pub(super) fn release_move(
        &mut self,
        cx: &mut Cx,
        drag: &mut TextSelectionController<usize>,
        event: &FingerUpEvent,
        revision: u64,
    ) -> bool {
        if event.device.mouse_button() != Some(MouseButton::PRIMARY)
            || event.is_sweep
            || !event.is_over
            || revision != self.revision
            || self.is_composing()
        {
            return false;
        }
        let Some(drop) =
            drag.drop_text(cx, self.text(), TextInteraction::shortcut(event.modifiers))
        else {
            return false;
        };
        match drop {
            TextDrop::Keep => {}
            TextDrop::Caret(offset) => self.move_head(offset, false),
            TextDrop::Edit {
                start,
                end,
                text,
                selected: (anchor, head),
            } => {
                self.end_composition();
                self.record_edit(
                    start..end,
                    Cow::Owned(text),
                    EditKind::Other,
                    Selection { anchor, head },
                );
            }
        }
        true
    }

    pub(super) fn handle_shortcut(&mut self, shortcut: TextEditShortcut, editable: bool) {
        if self.is_composing() {
            return;
        }
        match shortcut {
            TextEditShortcut::SelectAll => self.set_selection(Selection {
                anchor: 0,
                head: self.len(),
            }),
            TextEditShortcut::Undo if editable => {
                self.undo();
            }
            TextEditShortcut::Redo if editable => {
                self.redo();
            }
            _ => {}
        }
    }

    /// Apply source-indexed commands; the view owns vertical visual-row movement.
    pub fn handle_edit_key(&mut self, command: TextInputKeyCommand, extend: bool, editable: bool) {
        use TextInputMotion::*;
        if self.ime_composing {
            return;
        }
        let (motion, delete) = match command {
            TextInputKeyCommand::Move(motion) => (motion, false),
            TextInputKeyCommand::Delete(motion) if editable => (motion, true),
            _ => return,
        };
        let head = self.selection.head;
        let target = match motion {
            Left if !delete && !extend && !self.selection.is_empty() => self.selection.start(),
            Right if !delete && !extend && !self.selection.is_empty() => self.selection.end(),
            Left => self.prev(head),
            Right => self.next(head),
            WordLeft | WordRight | NextWord => text_input_word_boundary(&self.text, head, motion),
            LineStart => self.line_start(self.line_of(head)),
            LineEnd => self.line_end(self.line_of(head)),
            DocumentStart => 0,
            DocumentEnd => self.len(),
            Up | Down => return,
        };
        if !delete {
            self.move_head(target, extend);
            return;
        }
        let (start, end) = if self.selection.is_empty() {
            (head.min(target), head.max(target))
        } else {
            (self.selection.start(), self.selection.end())
        };
        let kind = match motion {
            Left => EditKind::Backspace,
            Right => EditKind::Delete,
            _ => EditKind::Other,
        };
        self.replace(start, end, "", kind);
    }

    pub fn undo(&mut self) -> bool {
        let Some(group) = self.undo.pop() else {
            return false;
        };
        for edit in group.edits.iter().rev() {
            let end = edit.start + edit.inserted.len();
            self.replace_text(edit.start, end, &edit.removed);
        }
        self.revision = self.revision.wrapping_add(1);
        self.selection = group.before;
        self.redo.push(group);
        self.end_composition();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(group) = self.redo.pop() else {
            return false;
        };
        for edit in &group.edits {
            let end = edit.start + edit.removed.len();
            self.replace_text(edit.start, end, &edit.inserted);
        }
        self.revision = self.revision.wrapping_add(1);
        self.selection = group.after;
        self.undo.push(group);
        self.end_composition();
        true
    }

    pub fn close_group(&mut self) {
        self.open_group = false;
    }

    pub fn prev(&self, offset: usize) -> usize {
        prev_grapheme(&self.text, offset)
    }

    pub fn next(&self, offset: usize) -> usize {
        next_grapheme(&self.text, offset)
    }

    /// A paragraph is one logical source line, including its newline. Limit word
    /// segmentation to that line even when the file is large or visually wrapped.
    fn pointer_span(&self, unit: TextSelectionUnit, offset: usize) -> (usize, usize) {
        let line = self.line_of(offset);
        let start = self.line_start(line);
        if unit == TextSelectionUnit::Paragraph {
            let end = self
                .line_starts
                .get(line + 1)
                .copied()
                .unwrap_or(self.len());
            return (start, end);
        }
        let text = self.line(line);
        // A hit in the empty space after the source line is an insertion point.
        if offset == start + text.len() {
            return (offset, offset);
        }
        let (a, b) = unit.span(text, offset - start);
        (start + a, start + b)
    }

    pub(super) fn place_pointer(
        &mut self,
        offset: usize,
        unit: TextSelectionUnit,
        shift: bool,
    ) -> (usize, usize) {
        if unit == TextSelectionUnit::Character {
            self.move_head(offset, shift);
        } else {
            let (anchor, head) = self.pointer_span(unit, offset);
            self.set_selection(Selection { anchor, head });
        }
        (self.selection.anchor, self.selection.head)
    }

    pub(super) fn extend_pointer(
        &mut self,
        drag: &mut TextSelectionController<usize>,
        offset: usize,
    ) {
        if drag.is_moving_text() {
            drag.update_drop(offset);
        } else if let Some((anchor, head)) =
            drag.extend(offset, |unit| self.pointer_span(unit, offset))
        {
            self.set_selection(Selection { anchor, head });
        }
    }

    /// `None` until the current revision's scan is ready. Poll again on a UI signal.
    pub(in crate::features::files) fn matches(
        &mut self,
        needle: &str,
        match_case: bool,
    ) -> Option<&Matches> {
        self.find
            .matches(&self.text, self.revision, needle, match_case)
    }

    pub(in crate::features::files) fn cancel_find(&mut self) {
        self.find.cancel();
    }

    pub fn replace_match(&mut self, needle: &str, match_case: bool, replacement: &str) -> bool {
        let selection = self.selection;
        if selection.is_empty() {
            return false;
        }
        // A manually selected occurrence may overlap a search hit. Keep whole-string
        // lowercase here (including contextual final sigma), as in the original editor.
        let selected = self.selected_text();
        if selected != needle && (match_case || selected.to_lowercase() != needle.to_lowercase()) {
            return false;
        }
        self.replace(
            selection.start(),
            selection.end(),
            replacement,
            EditKind::Other,
        );
        true
    }

    pub fn replace_all(&mut self, needle: &str, match_case: bool, replacement: &str) -> bool {
        let Some(out) = self
            .find
            .matches(&self.text, self.revision, needle, match_case)
            .and_then(|matches| matches.replaced(&self.text, replacement))
        else {
            return false;
        };
        let caret = Selection::caret(floor_boundary(&out, self.selection.head));
        if out == *self.text {
            self.set_selection(caret);
        } else {
            self.ime_composing = false;
            self.record_edit(0..self.len(), Cow::Owned(out), EditKind::Other, caret);
        }
        true
    }
}

fn newline_starts(text: &str, start: usize) -> impl Iterator<Item = usize> + '_ {
    text.bytes()
        .enumerate()
        .filter(|&(_, byte)| byte == b'\n')
        .map(move |(index, _)| start + index + 1)
}

pub fn floor_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

pub fn prev_grapheme(text: &str, offset: usize) -> usize {
    if offset == 0 {
        return 0;
    }
    let start = text[..offset].rfind('\n').map(|i| i + 1).unwrap_or(0);
    if start == offset {
        return offset - 1;
    }
    text[start..offset]
        .grapheme_indices(true)
        .next_back()
        .map(|(i, _)| start + i)
        .unwrap_or(start)
}

pub fn next_grapheme(text: &str, offset: usize) -> usize {
    if offset >= text.len() {
        return text.len();
    }
    if text.as_bytes()[offset] == b'\n' {
        return offset + 1;
    }
    let end = text[offset..]
        .find('\n')
        .map(|i| offset + i)
        .unwrap_or(text.len());
    text[offset..end]
        .graphemes(true)
        .next()
        .map(|g| offset + g.len())
        .unwrap_or(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn pointer_selection_reverses_across_words_and_logical_lines_in_source_bytes() {
        use TextSelectionUnit::{Character, Paragraph, Word};
        use makepad_widgets::DVec2;

        let mut buffer = TextBuffer::new("한글\talpha beta\n다음\n끝".into());
        let mut drag = TextSelectionController::default();
        let initial = buffer.place_pointer("한글\ta".len(), Word, false);
        drag.begin(DVec2::default(), false, Word, initial);
        buffer.extend_pointer(&mut drag, 0);
        assert_eq!(buffer.selected_text(), "한글\talpha");
        assert_eq!(buffer.selection.head, 0);
        buffer.extend_pointer(&mut drag, "한글\talpha b".len());
        assert_eq!(buffer.selected_text(), "alpha beta");

        let end = buffer.line_end(0);
        buffer.place_pointer(end, Word, false);
        assert_eq!(buffer.selection, Selection::caret(end));

        let initial = buffer.place_pointer(buffer.line_start(1), Paragraph, false);
        drag.begin(DVec2::default(), false, Paragraph, initial);
        buffer.extend_pointer(&mut drag, 0);
        assert_eq!(buffer.selected_text(), "한글\talpha beta\n다음\n");
        buffer.extend_pointer(&mut drag, buffer.line_start(2));
        assert_eq!(buffer.selected_text(), "다음\n끝");

        let initial = buffer.place_pointer(0, Character, true);
        drag.begin(DVec2::default(), false, Character, initial);
        buffer.extend_pointer(&mut drag, "한글".len());
        assert_eq!(buffer.selected_text(), "\talpha beta\n");
        assert_eq!(buffer.selection.head, "한글".len());
    }

    #[test]
    fn selection_handles_cross_without_moving_the_opposite_endpoint_or_text() {
        use makepad_widgets::TextHandleEndpoint::{Anchor, Caret, Cursor};
        let mut buffer = TextBuffer::new("한😀글".into());
        buffer.set_selection(Selection { anchor: 0, head: 3 });
        let revision = buffer.revision;
        buffer.move_selection_handle(Anchor, 3);
        if makepad_widgets::TextInteraction::is_mobile() {
            assert_eq!(buffer.selection, Selection { anchor: 0, head: 3 });
        } else {
            assert_eq!(buffer.selection, Selection::caret(3));
        }
        buffer.move_selection_handle(Anchor, 8);
        let anchor = if makepad_widgets::TextInteraction::is_mobile() {
            assert_eq!(buffer.selected_text(), "한");
            0
        } else {
            assert_eq!(buffer.selected_text(), "😀");
            7
        };
        assert_eq!(buffer.selection, Selection { anchor, head: 3 });
        buffer.move_selection_handle(Cursor, usize::MAX);
        assert_eq!(buffer.selection, Selection { anchor, head: 10 });
        buffer.move_selection_handle(Caret, 5);
        assert_eq!(buffer.selection, Selection::caret(3));
        assert_eq!(buffer.revision, revision);
        assert_eq!(buffer.text(), "한😀글");
        assert!(!buffer.undo());
    }

    #[test]
    fn selection_handles_preserve_hangul_composition_undo_group() {
        let mut buffer = TextBuffer::new("A😀".into());
        buffer.set_selection(Selection::caret(buffer.len()));
        buffer.apply_ime(
            &TextImeEvent::new(1, 1, "A😀ㅎ".into(), (4, 4), Some((3, 4))),
            false,
        );
        buffer.move_selection_handle(makepad_widgets::TextHandleEndpoint::Caret, 1);
        assert!(buffer.ime_composing);
        buffer.apply_ime(
            &TextImeEvent::new(1, 2, "A😀한".into(), (4, 4), None),
            false,
        );
        assert_eq!(buffer.text(), "A😀한");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "A😀");
        assert_eq!(buffer.selection, Selection::caret(5));
        assert!(!buffer.undo());
        assert!(buffer.redo());
        assert_eq!(buffer.text(), "A😀한");
    }

    #[test]
    fn android_ime_composition_is_one_undo_group_and_commit_is_not_duplicated() {
        let mut buffer = TextBuffer::new("A😀Z\nunchanged\n".into());
        buffer.set_selection(Selection::caret(5));
        for (text, composing) in [
            ("A😀ㅎZ\nunchanged\n", true),
            ("A😀하Z\nunchanged\n", true),
            ("A😀한Z\nunchanged\n", true),
            ("A😀한Z\nunchanged\n", false),
        ] {
            buffer.apply_ime(
                &TextImeEvent::new(1, 1, text.into(), (4, 4), composing.then_some((3, 4))),
                false,
            );
            assert_full_line_index(&buffer);
        }
        assert_eq!(buffer.text(), "A😀한Z\nunchanged\n");
        assert_eq!(buffer.selection, Selection::caret(8));
        buffer.undo();
        assert_eq!(buffer.text(), "A😀Z\nunchanged\n");
        assert_eq!(buffer.selection, Selection::caret(5));
        assert_full_line_index(&buffer);
        buffer.redo();
        assert_eq!(buffer.text(), "A😀한Z\nunchanged\n");
        assert_full_line_index(&buffer);
    }

    #[test]
    fn ime_crlf_crossing_unchanged_lf_maps_reversed_selection_and_history() {
        let mut buffer = TextBuffer::new("a\n한😀".into());
        buffer.set_selection(Selection::caret(1));
        let edit = TextImeEvent::new(1, 1, "a😀\r\n한😀".into(), (6, 3), Some((1, 5)));
        buffer.apply_ime(&edit, false);
        assert_eq!(buffer.text(), "a😀\n한😀");
        assert_eq!(buffer.selected_text(), "\n한");
        assert_eq!(buffer.selection.head, "a😀".len());
        assert!(!buffer.is_composing());
        assert_full_line_index(&buffer);
        let revision = buffer.revision;
        buffer.apply_ime(&edit, false);
        assert_eq!(buffer.revision, revision);
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "a\n한😀");
        assert_eq!(buffer.selection, Selection::caret(1));
        assert!(!buffer.undo());
        assert!(buffer.redo());
        assert_eq!(buffer.selected_text(), "\n한");
        assert_full_line_index(&buffer);
    }

    #[test]
    fn ime_selection_only_composition_updates_do_not_split_undo_or_lose_redo_selection() {
        let mut buffer = TextBuffer::new("AB".into());
        buffer.set_selection(Selection::caret(1));
        for (revision, text, selection, composing) in [
            (1, "AㅎB", (2, 2), Some((1, 2))),
            (2, "AㅎB", (2, 1), Some((1, 2))),
            (3, "A한B", (2, 2), Some((1, 2))),
            (4, "A한B", (2, 1), None),
        ] {
            buffer.apply_ime(
                &TextImeEvent::new(1, revision, text.into(), selection, composing),
                false,
            );
        }
        assert_eq!(buffer.revision, 2);
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "AB");
        assert!(!buffer.undo());
        assert!(buffer.redo());
        assert_eq!(buffer.selected_text(), "한");
        assert_eq!(buffer.selection.head, 1);
    }

    #[test]
    fn android_ime_deletion_selection_and_ascii_paste() {
        let mut buffer = TextBuffer::new("한국어".into());
        for (text, start, end, composing) in [
            ("한국", 2, 2, true),
            ("한", 1, 1, false),
            ("한", 0, 1, false),
            ("ASCII paste 😀", 14, 14, false),
        ] {
            buffer.apply_ime(
                &TextImeEvent::new(
                    1,
                    1,
                    text.into(),
                    (start, end),
                    composing.then_some((0, end)),
                ),
                false,
            );
            assert_eq!(buffer.text(), text);
        }
        buffer.undo();
        assert_eq!(buffer.text(), "한");
        assert_eq!(buffer.selection, Selection { anchor: 0, head: 3 });
    }

    #[test]
    fn locations_and_offsets_round_trip() {
        let buffer = TextBuffer::new("ab\n한글x\n".into());
        assert_eq!(buffer.line_count(), 3);
        assert_eq!(buffer.location(0), (1, 1));
        let offset = buffer.offset_at(2, 3);
        assert_eq!(&buffer.text()[offset..offset + 1], "x");
        assert_eq!(buffer.location(offset), (2, 3));
        assert_eq!(buffer.offset_at(2, 99), buffer.line_end(1));
        assert_eq!(buffer.offset_at(9, 1), buffer.line_start(2));
    }

    #[test]
    fn typing_groups_and_undo_redo() {
        let mut buffer = TextBuffer::new(String::new());
        for c in ["a", "b", "c"] {
            buffer.insert(c, EditKind::Insert);
        }
        buffer.handle_edit_key(
            TextInputKeyCommand::Delete(TextInputMotion::Left),
            false,
            true,
        );
        assert_eq!(buffer.text(), "ab");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "abc");
        assert!(buffer.undo());
        assert_eq!(buffer.text(), "");
        assert!(buffer.redo());
        assert_eq!(buffer.text(), "abc");
    }

    fn assert_full_line_index(buffer: &TextBuffer) {
        let starts: Vec<_> = std::iter::once(0)
            .chain(
                buffer
                    .text()
                    .match_indices('\n')
                    .map(|(index, _)| index + 1),
            )
            .collect();
        assert_eq!(buffer.line_starts, starts);
        for (line, text) in buffer.text().split('\n').enumerate() {
            assert_eq!(buffer.line(line), text);
        }
    }

    #[test]
    fn incremental_line_index_matches_rebuild_through_edits_undo_and_redo() {
        let mut buffer = TextBuffer::new("한글\n😀 row\n끝\n".into());
        for (start, end, inserted) in [
            (0, 0, "\nα\n"),
            (0, "\nα\n".len(), ""),
            ("한글".len(), "한글\n".len(), "-"),
            ("한글-😀".len(), "한글-😀 row\n".len(), "\n\n"),
            (0, usize::MAX, "one\n\n끝"),
            (0, usize::MAX, ""),
        ] {
            let before = buffer.text().to_owned();
            buffer.replace(start, end, inserted, EditKind::Other);
            let after = buffer.text().to_owned();
            assert_full_line_index(&buffer);
            assert!(buffer.undo());
            assert_eq!(buffer.text(), before);
            assert_full_line_index(&buffer);
            assert!(buffer.redo());
            assert_eq!(buffer.text(), after);
            assert_full_line_index(&buffer);
        }
        buffer.set_text("one\n두\n".into());
        assert_full_line_index(&buffer);
    }

    // Reference: the previous eager char/offset-array search, including rejection
    // of matches that would finish partway through a source character's lowercase.
    fn legacy_matches(text: &str, needle: &str, match_case: bool) -> Vec<Range<usize>> {
        if needle.is_empty() {
            return Vec::new();
        }
        if match_case {
            return text
                .match_indices(needle)
                .map(|(start, _)| start..start + needle.len())
                .collect();
        }
        let needle: Vec<_> = needle.chars().flat_map(char::to_lowercase).collect();
        let chars: Vec<_> = text.char_indices().collect();
        let mut result = Vec::new();
        let mut i = 0;
        'candidate: while i < chars.len() {
            let mut j = 0;
            let mut k = i;
            while j < needle.len() {
                let Some(&(_, ch)) = chars.get(k) else {
                    break 'candidate;
                };
                for lower in ch.to_lowercase() {
                    if needle.get(j) != Some(&lower) {
                        i += 1;
                        continue 'candidate;
                    }
                    j += 1;
                }
                k += 1;
            }
            result.push(chars[i].0..chars.get(k).map_or(text.len(), |&(offset, _)| offset));
            i = k;
        }
        result
    }

    #[test]
    fn direct_find_matches_legacy_unicode_and_overlap_rules() {
        for text in [
            "",
            "Foo foo FOO\nFoo",
            "aaaaaAbAaBa",
            "한글한글 한글 a한글",
            "İ i\u{307} I ı Iİİi\u{307}",
            "ẞ ß ss SS Σ ς ΟΣ Οσ",
            "ÉCOLE école K K 😺",
            "İi\u{307}\u{307}İiİi\u{307}i",
        ] {
            for query in [
                "",
                "foo",
                "Foo\n",
                "aa",
                "aba",
                "abaaa",
                "a한",
                "한글",
                "한글",
                "i",
                "İ",
                "i\u{307}",
                "\u{307}",
                "İi",
                "\u{307}i\u{307}",
                "i\u{307}i",
                "ss",
                "ß",
                "ẞ",
                "σ",
                "ς",
                "ΟΣ",
                "éc",
                "k",
                "😺",
            ] {
                for match_case in [false, true] {
                    assert_eq!(
                        find::find_matches(text, query, match_case, &AtomicBool::new(false))
                            .iter()
                            .collect::<Vec<_>>(),
                        legacy_matches(text, query, match_case),
                        "{text:?}, {query:?}, {match_case}",
                    );
                }
            }
        }
    }

    #[test]
    fn find_cache_reuses_matches_and_replace_all_preserves_utf8_caret() {
        let mut buffer = TextBuffer::new("İ İ i".into());
        let hits = buffer.matches("i\u{307}", false).unwrap();
        assert!(hits.iter().eq([0..2, 3..5]));
        assert_eq!(buffer.matches("i\u{307}", false).unwrap().len(), 2);
        assert_eq!(buffer.find.scans, 1);

        buffer.set_selection(Selection::caret(2));
        assert!(buffer.replace_all("i\u{307}", false, "한"));
        assert_eq!(buffer.find.scans, 1);
        assert_eq!(buffer.text(), "한 한 i");
        assert_eq!(buffer.selection, Selection::caret(0));
        assert_eq!(buffer.matches("i\u{307}", false).unwrap().len(), 0);
        assert_eq!(buffer.find.scans, 2);

        assert!(buffer.undo());
        assert_eq!(buffer.selection, Selection::caret(2));
        let hits = buffer.matches("i\u{307}", false).unwrap();
        assert!(hits.iter().eq([0..2, 3..5]));
        assert_eq!(buffer.matches("i\u{307}", true).unwrap().len(), 0);
        assert!(buffer.matches("İ", true).unwrap().iter().eq([0..2, 3..5]));
        assert_eq!(buffer.find.scans, 5);
    }

    #[test]
    fn find_reuses_long_prefix_after_mismatch_and_skips_consumed_matches() {
        let prefix = "a".repeat(4096);
        let text = format!("{prefix}{prefix}{prefix}B{prefix}b");
        let mut buffer = TextBuffer::new(text);
        let query = format!("{prefix}b");
        let hits = buffer.matches(&query, false).unwrap();
        assert!(hits.iter().eq([8192..12289, 12289..16386]));
        assert!(buffer.replace_all(&query, false, "!"));
        assert_eq!(buffer.text(), format!("{prefix}{prefix}!!"));
    }

    #[test]
    fn find_navigates_dense_variable_width_matches_and_wraps_across_gaps() {
        let gap = " ".repeat(300);
        let text = format!("{}{gap}{}", "İi\u{307}".repeat(80), "İ".repeat(90));
        let expected = legacy_matches(&text, "İ", false);
        let mut buffer = TextBuffer::new(text.clone());
        let hits = buffer.matches("İ", false).unwrap();
        assert!(hits.iter().eq(expected.iter().cloned()));
        for offset in (0..=text.len()).filter(|&i| text.is_char_boundary(i)) {
            let selection = Selection::caret(offset);
            let at = expected.partition_point(|r| r.start < offset);
            let next = at % expected.len();
            let prev = at.checked_sub(1).unwrap_or(expected.len() - 1);
            assert_eq!(
                hits.navigate(selection, false),
                Some((next, expected[next].clone()))
            );
            assert_eq!(
                hits.navigate(selection, true),
                Some((prev, expected[prev].clone()))
            );
        }
        assert!(buffer.replace_all("İ", false, "x"));
        assert_eq!(
            buffer.text(),
            format!("{}{gap}{}", "x".repeat(160), "x".repeat(90))
        );
        assert!(buffer.undo());
        assert_eq!(buffer.text(), text);
    }

    #[test]
    fn find_replace_selection_accepts_overlapping_manual_ranges_and_contextual_lowercase() {
        let mut buffer = TextBuffer::new("aaa ΟΣ".into());
        let hits = buffer.matches("aa", false).unwrap();
        assert_eq!(hits.navigate(Selection::caret(0), false), Some((0, 0..2)));
        buffer.set_selection(Selection { anchor: 3, head: 1 });
        assert!(buffer.replace_match("AA", false, "b"));
        buffer.set_selection(Selection { anchor: 3, head: 7 });
        assert!(buffer.replace_match("ος", false, "x"));
        assert_eq!(buffer.text(), "ab x");
    }

    #[test]
    fn context_click_preserves_reverse_selection_and_targets_paste_outside_it() {
        let mut buffer = TextBuffer::new("a한글!".to_owned());
        let range = Selection { anchor: 7, head: 1 };
        buffer.set_selection(range);
        buffer.context_click(4);
        buffer.context_click(7);
        assert_eq!(buffer.selection, range);
        buffer.context_click(8);
        assert!(!buffer.text_actions(true).cut);
        buffer.insert("?", EditKind::Other);
        assert_eq!(buffer.text(), "a한글!?");
    }

    #[test]
    fn pc_line_and_document_commands_extend_from_the_original_utf8_anchor() {
        use makepad_widgets::{KeyCode, KeyModifiers};
        for apple in [false, true] {
            let mut buffer = TextBuffer::new("abc\n한글\nend".to_owned());
            let middle = "abc\n한".len();
            buffer.move_head(middle, false);
            for (key, control, expected) in [
                (KeyCode::Home, false, "한"),
                (KeyCode::End, false, "글"),
                (KeyCode::Home, true, "abc\n한"),
                (KeyCode::End, true, "글\nend"),
            ] {
                let modifiers = KeyModifiers {
                    control,
                    shift: true,
                    ..Default::default()
                };
                let motion = TextInputKeyCommand::resolve(key, modifiers, apple).unwrap();
                buffer.handle_edit_key(motion, true, false);
                assert_eq!(buffer.selection.anchor, middle);
                assert_eq!(buffer.selected_text(), expected);
            }
        }
    }

    #[test]
    fn native_edit_keys_preserve_source_selection_history_and_ime() {
        use makepad_widgets::{KeyCode, KeyModifiers};
        for apple in [false, true] {
            let word = KeyModifiers {
                alt: apple,
                control: !apple,
                ..Default::default()
            };
            let key = |buffer: &mut TextBuffer, code, modifiers: KeyModifiers, editable| {
                if let Some(command) = TextInputKeyCommand::resolve(code, modifiers, apple) {
                    buffer.handle_edit_key(command, modifiers.shift, editable);
                }
            };
            let mut buffer = TextBuffer::new("한글 👩‍💻\nlast".into());
            buffer.move_head("한글 👩‍💻".len(), false);
            key(
                &mut buffer,
                KeyCode::ArrowLeft,
                KeyModifiers {
                    shift: true,
                    ..word
                },
                true,
            );
            assert_eq!(buffer.selected_text(), "👩‍💻");
            key(&mut buffer, KeyCode::Backspace, word, false);
            assert_eq!(buffer.text(), "한글 👩‍💻\nlast");
            key(&mut buffer, KeyCode::Backspace, word, true);
            assert_eq!(buffer.text(), "한글 \nlast");
            assert!(buffer.undo());
            assert_eq!(buffer.selected_text(), "👩‍💻");
            key(
                &mut buffer,
                KeyCode::ArrowRight,
                KeyModifiers::default(),
                true,
            );
            assert_eq!(buffer.selection, Selection::caret("한글 👩‍💻".len()));
            key(
                &mut buffer,
                KeyCode::ArrowLeft,
                KeyModifiers {
                    control: true,
                    alt: true,
                    ..Default::default()
                },
                true,
            );
            assert_eq!(buffer.selection, Selection::caret("한글 👩‍💻".len()));
            buffer.ime_composing = true;
            key(&mut buffer, KeyCode::Backspace, word, true);
            assert_eq!(buffer.text(), "한글 👩‍💻\nlast");
            buffer.ime_composing = false;
            key(
                &mut buffer,
                if apple {
                    KeyCode::ArrowLeft
                } else {
                    KeyCode::Home
                },
                KeyModifiers {
                    logo: apple,
                    ..Default::default()
                },
                true,
            );
            assert_eq!(buffer.selection, Selection::caret(0));
            key(&mut buffer, KeyCode::ArrowRight, word, true);
            assert_eq!(
                buffer.selection.head,
                if apple {
                    "한글".len()
                } else {
                    "한글 ".len()
                }
            );
        }
    }
}
