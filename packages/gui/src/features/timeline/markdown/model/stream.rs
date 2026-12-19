//! Split only between blocks. Within an open top-level fence, the parser can
//! resume at a line boundary; the renderer still sees a single code block.

use super::markdown_options;
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};
use regex::Regex;
use std::sync::LazyLock;

#[derive(Default)]
pub struct Split {
    pub stable: usize,
    pub open: Option<OpenFence>,
}

pub struct OpenFence {
    pub header_end: usize,
    pub resume: usize,
    /// Rendered bytes, including the last LF. Indentation and CRLF mean this
    /// is not in general the distance between the two source offsets.
    pub complete: usize,
}

fn needs_context(source: &str) -> bool {
    // Include escaped and multi-line reference labels. A later definition
    // can resolve an earlier link or footnote anywhere in the document.
    source.contains("]:") || source.contains('<') || source.contains(":::")
}

fn has_marker(source: &str) -> bool {
    source.contains("```") || source.contains("~~~")
}

/// `None` requires the original whole document, not a parse of this suffix.
pub fn scan(source: &str) -> Option<Split> {
    let fences = has_marker(source);
    let context = needs_context(source);
    if !fences && context && !source.contains('`') {
        return None;
    }
    let mut split = Split::default();
    if fences || context {
        let mut cursor = 0;
        // Trust CommonMark for fence ownership, indentation, info strings and
        // closers. A marker in a list, quote or raw HTML is not a restart point.
        let mut depth = 0_usize;
        let mut rendered = 0;
        let parser = Parser::new_ext(source, markdown_options());
        for (event, range) in parser.into_offset_iter() {
            match event {
                Event::Start(tag) => {
                    depth += 1;
                    if depth != 1 || !matches!(tag, Tag::CodeBlock(CodeBlockKind::Fenced(_))) {
                        continue;
                    }
                    if context && needs_context(&source[cursor..range.start]) {
                        return None;
                    }
                    // A standalone CR is not a line boundary for the reveal
                    // checkpoint. A final CR can still become a split CRLF.
                    let fence = &source[range.clone()];
                    if fence
                        .match_indices('\r')
                        .any(|(i, _)| fence.as_bytes().get(i + 1).is_some_and(|&b| b != b'\n'))
                    {
                        return None;
                    }
                    cursor = range.end;
                    let after = &source[cursor..];
                    if let Some(rest) = after
                        .strip_prefix("\r\n")
                        .or_else(|| after.strip_prefix('\n'))
                    {
                        // Only a terminated closer is immutable. At EOF an
                        // appended non-space could turn it back into code.
                        split.stable = source.len() - rest.len();
                        continue;
                    }
                    if !matches!(after, "" | "\r") {
                        return None;
                    }
                    let Some(newline) = fence.find('\n') else {
                        // The opener itself can still change or become invalid.
                        continue;
                    };
                    let line = source[..range.start].rfind('\n').map_or(0, |i| i + 1);
                    if !source[line..range.start].bytes().all(|b| b == b' ') {
                        return None;
                    }
                    split.stable = line;
                    split.open = Some(OpenFence {
                        header_end: range.start + newline + 1,
                        resume: source.rfind('\n').expect("terminated opener") + 1,
                        complete: 0,
                    });
                }
                Event::End(_) => depth -= 1,
                Event::Code(_) if context => {
                    if needs_context(&source[cursor..range.start]) {
                        return None;
                    }
                    cursor = range.end;
                }
                Event::Text(text) => {
                    if let Some(open) = &mut split.open {
                        if let Some(last) = text.rfind('\n') {
                            open.complete = rendered + last + 1;
                        }
                        rendered += text.len();
                    }
                }
                _ => {}
            }
        }
        if context && needs_context(&source[cursor..]) {
            return None;
        }
    }
    let tail = &source[split.stable..];
    if split.open.is_none() && (!fences || !has_marker(tail)) {
        split.stable += prose_split(tail);
    }
    Some(split)
}

fn prose_split(source: &str) -> usize {
    static LIST_MARKER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:[-*+]|[0-9]{1,9}[.)])(?:\s|$)").unwrap());
    let mut split = 0;
    let mut start = 0;
    let mut previous_blank = false;
    let mut definition = false;
    for raw in source.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\n', '\r']);
        let unfinished_number =
            !raw.ends_with('\n') && line.len() <= 9 && line.bytes().all(|b| b.is_ascii_digit());
        if previous_blank
            && !line.is_empty()
            && line.trim_start().len() == line.len()
            && !unfinished_number
            && !LIST_MARKER.is_match(line)
        {
            // A following term can still join the previous definition list.
            // Keep that list and its prospective next term mutable, not the
            // document before it. A completed ordinary paragraph ends it.
            if !definition
                && (!line.starts_with(':') || super::super::parser::protected_colon(line))
            {
                split = start;
            }
            definition = false;
        }
        let content = line.trim_start();
        if content.starts_with(':') && !super::super::parser::protected_colon(content) {
            definition = true;
        }
        previous_blank = line.trim_matches([' ', '\t']).is_empty();
        start += raw.len();
    }
    split
}
