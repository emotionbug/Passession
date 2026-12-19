use crate::makepad_draw::event::TextImeEvent;
use std::{borrow::Cow, ops::Range};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditKind {
    Insert,
    Backspace,
    Delete,
    Ime,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Numeric,
    SingleLine,
    Multiline,
}

/// The text and both endpoints refer to the same, filtered document. A native
/// selection or composition update need not produce an undoable replacement.
pub struct ImeEdit<'a> {
    pub range: Range<usize>,
    pub replacement: Cow<'a, str>,
    pub kind: Option<EditKind>,
    pub selection: (usize, usize),
    pub composing: bool,
    pub close_group: bool,
}

pub fn normalize_input_lines(text: &str, single_line: bool) -> Cow<'_, str> {
    InputMode::lines(single_line).filter(text, "", 0..0, &mut (0, 0))
}

impl InputMode {
    pub fn lines(single_line: bool) -> Self {
        if single_line { Self::SingleLine } else { Self::Multiline }
    }

    pub(super) fn filter<'a>(
        self,
        input: &'a str,
        previous: &str,
        range: Range<usize>,
        selection: &mut (usize, usize),
    ) -> Cow<'a, str> {
        let mut decimal = match self {
            Self::Numeric if input.contains(['.', ',']) => {
                previous[..range.start].contains(['.', ',']) || previous[range.end..].contains(['.', ','])
            }
            Self::Multiline if !input.contains('\r') => return Cow::Borrowed(input),
            Self::SingleLine if !input.contains(['\r', '\n']) => return Cow::Borrowed(input),
            _ => false,
        };
        let (anchor, head) = *selection;
        let mut output = String::new();
        let mut copied = 0;
        for (index, ch) in input.char_indices() {
            let substitute = match self {
                Self::Numeric if ch.is_ascii_digit() => continue,
                Self::Numeric if !decimal && matches!(ch, '.' | ',') => {
                    decimal = true;
                    continue;
                }
                Self::Numeric => None,
                // A caret inside CRLF lands after the one resulting separator.
                _ if ch == '\n' && input[..index].ends_with('\r') => None,
                Self::SingleLine if matches!(ch, '\r' | '\n') => Some(' '),
                Self::Multiline if ch == '\r' => Some('\n'),
                _ => continue,
            };
            if copied == 0 && self != Self::Numeric {
                output.reserve(input.len());
            }
            output.push_str(&input[copied..index]);
            copied = index + ch.len_utf8();
            if let Some(replacement) = substitute {
                output.push(replacement);
            } else {
                let removed = range.start + index;
                if anchor > removed { selection.0 -= ch.len_utf8(); }
                if head > removed { selection.1 -= ch.len_utf8(); }
            }
        }
        if copied == 0 {
            return Cow::Borrowed(input);
        }
        output.push_str(&input[copied..]);
        Cow::Owned(output)
    }

    pub fn ime_edit<'a>(
        self,
        event: &'a TextImeEvent,
        previous: &str,
        before: (usize, usize),
        was_composing: bool,
    ) -> ImeEdit<'a> {
        let (mut start, mut end, raw) = event.replacement(previous);
        let mut limit = start + raw.len();
        if self == Self::Numeric {
            // A minimal diff can omit valid digits shared with the selection.
            // Keep them when deciding whether the whole replacement was invalid.
            let selected = before.0.min(before.1)..before.0.max(before.1);
            if !raw.is_empty() && selected.start <= start && end <= selected.end {
                start = selected.start;
                limit += selected.end - end;
                end = selected.end;
            }
        } else if start != end || !raw.is_empty() {
            // Include either half of a CRLF left outside the minimal diff, e.g.
            // inserting "x\r" immediately before an unchanged LF in a source file.
            if event.text[..start].ends_with('\r') && event.text[start..].starts_with('\n') {
                start -= 1;
            }
            if event.text[..limit].ends_with('\r') && event.text[limit..].starts_with('\n') {
                end += 1;
                limit += 1;
            }
        }
        let input = &event.text[start..limit];
        let mut selection = event.selection_utf8();
        let replacement = self.filter(input, previous, start..end, &mut selection);
        // Republish the corrected editor without a composing span. The native
        // mirror discards marked text on correction and may not send a commit.
        let composing = event.composing.is_some() && matches!(replacement, Cow::Borrowed(_));
        let kind = if !input.is_empty() && replacement.is_empty() {
            selection = before;
            None
        } else if &previous[start..end] == replacement.as_ref() {
            None
        } else if was_composing || event.composing.is_some() {
            Some(EditKind::Ime)
        } else if before.0 != before.1 || selection.0 != selection.1 {
            Some(EditKind::Other)
        } else if start == end && start == before.1 && selection.1 == start + replacement.len()
            && replacement.chars().nth(1).is_none()
        {
            Some(EditKind::Insert)
        } else if replacement.is_empty() && selection.1 == start && before.1 == end {
            Some(EditKind::Backspace)
        } else if replacement.is_empty() && selection.1 == start && before.1 == start {
            Some(EditKind::Delete)
        } else {
            Some(EditKind::Other)
        };
        let close_group = !composing && (was_composing || kind == Some(EditKind::Ime)
            || (kind.is_none() && selection != before));
        ImeEdit { range: start..end, replacement, kind, selection, composing, close_group }
    }
}
