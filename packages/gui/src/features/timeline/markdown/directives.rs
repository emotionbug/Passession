//! OMP 19.6 Markdown extensions. Only paired, out-of-code delimiters become
//! boundaries. The whole document still goes through one CommonMark parser so
//! reference definitions, inline styling and links work across panels.

use super::html::{HtmlTag, normalize_into, normalize_markdown_html, protected_ranges};
use super::model::{AlertKind, Block, Group, Inline, ListItem, Panel, Section, Step, inline_text};
use crate::common::rich_copy::ImageSize;
use regex::Regex;
use std::ops::Range;
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Alert(AlertKind),
    Details,
    Group(Group),
    Member(Group),
    Steps,
    Tree,
    Stats,
}

fn kind(name: &str) -> Option<Kind> {
    Some(match name.to_ascii_lowercase().as_str() {
        "note" | "info" => Kind::Alert(AlertKind::Note),
        "tip" | "hint" => Kind::Alert(AlertKind::Tip),
        "important" => Kind::Alert(AlertKind::Important),
        "warning" | "warn" => Kind::Alert(AlertKind::Warning),
        "caution" | "danger" | "error" => Kind::Alert(AlertKind::Caution),
        "insight" => Kind::Alert(AlertKind::Insight),
        "details" | "fold" => Kind::Details,
        "tabs" => Kind::Group(Group::Tabs),
        "tab" => Kind::Member(Group::Tabs),
        "columns" => Kind::Group(Group::Columns),
        "column" => Kind::Member(Group::Columns),
        "cards" | "grid" => Kind::Group(Group::Cards),
        "card" => Kind::Member(Group::Cards),
        "steps" | "timeline" => Kind::Steps,
        "tree" => Kind::Tree,
        "stats" | "metrics" => Kind::Stats,
        _ => return None,
    })
}

pub(super) struct Directive {
    kind: Kind,
    titled: bool,
    join: bool,
}

pub(super) enum Boundary {
    Open(Directive),
    Close,
    Html(HtmlTag, bool),
    Image(ImageSize),
}

struct Marker<'a> {
    range: Range<usize>,
    opener: Option<(Kind, &'a str)>,
}

struct Open {
    // Zero denotes HTML details; a colon fence cannot close one.
    colons: usize,
    marker: Option<usize>,
}

static OPENER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(:{3,})[ \t]*([A-Za-z][A-Za-z0-9-]*)((?:[ \t\[].*)?)$").unwrap()
});
static DETAILS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^<details(?:[ \t][^>\n]*)?>").unwrap());
static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:[ \t]*\r?\n)?[ \t]*<summary(?:[ \t][^>\n]*)?>(.*?)</summary>").unwrap()
});
static END_DETAILS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</details\s*>").unwrap());

fn markers(source: &str) -> Option<Vec<Marker<'_>>> {
    let protected = protected_ranges(source);
    let mut ranges = protected.into_iter().peekable();
    let mut stack: Vec<Open> = Vec::new();
    let mut marks = Vec::new();
    let mut offset = 0;
    let mut fence = None;
    for raw in source.split_inclusive('\n') {
        let start = offset;
        offset += raw.len();
        let line = raw.trim_end_matches(['\n', '\r']);
        let content = line.trim_start_matches(' ');
        let indent = line.len() - content.len();
        if indent > 3 {
            continue;
        }
        let at = start + indent;
        // CommonMark treats a <details> body as raw HTML up to a blank
        // line. Its code fences still protect both kinds of delimiter.
        if let Some((ch, count)) = fence {
            let len = content.bytes().take_while(|&b| b == ch).count();
            if len >= count && content[len..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        while ranges.next_if(|&(_, end)| end <= at).is_some() {}
        if ranges.peek().is_some_and(|&(begin, _)| begin <= at) {
            continue;
        }
        if let Some(ch @ (b'`' | b'~')) = content.as_bytes().first().copied() {
            let count = content.bytes().take_while(|&b| b == ch).count();
            if count >= 3 && (ch == b'~' || !content[count..].contains('`')) {
                fence = Some((ch, count));
                continue;
            }
        }
        let mut body = start;
        if let Some(open) = DETAILS.find(content) {
            let after = at + open.end();
            let summary = SUMMARY.captures(&source[after..]);
            body = after + summary.as_ref().map_or(0, |s| s[0].len());
            let title = summary
                .and_then(|s| s.get(1))
                .map_or("", |m| m.as_str().trim());
            stack.push(Open {
                colons: 0,
                marker: Some(marks.len()),
            });
            marks.push(Marker {
                range: start..body,
                opener: Some((Kind::Details, title)),
            });
        } else if content.starts_with(":::") {
            let colons = content.bytes().take_while(|&b| b == b':').count();
            if content[colons..].trim().is_empty() {
                let mut nested = stack
                    .iter()
                    .enumerate()
                    .rev()
                    .take_while(|(_, o)| o.colons > 0);
                let target = nested
                    .clone()
                    .find(|(_, o)| o.colons == colons)
                    .or_else(|| nested.find(|(_, o)| o.colons < colons));
                if let Some((index, _)) = target {
                    // A longer exact closer also terminates its shorter
                    // children, as in Pandoc's nested fence notation.
                    for open in stack.drain(index..).rev() {
                        if open.marker.is_some() {
                            marks.push(Marker {
                                range: start..start,
                                opener: None,
                            });
                        }
                    }
                    if let Some(last) = marks.last_mut().filter(|m| m.range.start == start) {
                        last.range.end = offset;
                    }
                }
            } else if let Some(caps) = OPENER.captures(content) {
                let marker = kind(&caps[2]).map(|kind| {
                    let title = caps.get(3).unwrap().as_str().trim();
                    let title = title
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .map_or(title, str::trim);
                    marks.push(Marker {
                        range: start..offset,
                        opener: Some((kind, title)),
                    });
                    marks.len() - 1
                });
                // Unknown names still own their closer.
                stack.push(Open { colons, marker });
            }
        }
        if stack.len() > 32 {
            // The renderer descends recursively. Pathological nesting is
            // ordinary text, not an unbounded call stack on a mobile client.
            return None;
        }
        if stack.last().is_some_and(|o| o.colons == 0) {
            let first = marks.last().map_or(body, |m| body.max(m.range.end));
            if first < offset
                && let Some(close) = END_DETAILS.find(&source[first..offset])
            {
                let at = first + close.start();
                while ranges.next_if(|&(_, end)| end <= at).is_some() {}
                if !ranges.peek().is_some_and(|&(begin, _)| begin <= at) {
                    stack.pop();
                    marks.push(Marker {
                        range: at..first + close.end(),
                        opener: None,
                    });
                }
            }
        }
    }
    if let Some(unclosed) = stack.iter().find_map(|open| open.marker) {
        // No partial fold or tab group may hide the tail of a live reply.
        marks.truncate(unclosed);
    }
    (!marks.is_empty()).then_some(marks)
}

/// Use rules at known offsets, not a textual sentinel that a message can
/// spoof. Heading syntax lets the normal inline parser shape each title.
pub(super) fn prepare(source: &str) -> Option<(String, Vec<(usize, Boundary)>)> {
    let marks = if source.contains(":::") || (source.contains('<') && END_DETAILS.is_match(source))
    {
        markers(source)
    } else {
        None
    };
    if marks.is_none() && !source.contains('<') {
        return None;
    }
    let marks = marks.unwrap_or_default();
    let mut output = String::with_capacity(source.len());
    let mut boundaries = Vec::with_capacity(marks.len());
    let mut end = 0;
    for marker in marks {
        let before = &source[end..marker.range.start];
        normalize_into(before, &mut output, Some(&mut boundaries));
        output.push_str("\n\n");
        let offset = output.len();
        output.push_str("---\n\n");
        let boundary = match marker.opener {
            Some((kind, title)) => {
                let titled = !title.is_empty();
                if titled {
                    output.push_str("# ");
                    output.push_str(&normalize_markdown_html(title));
                    output.push_str("\n\n");
                }
                Boundary::Open(Directive {
                    kind,
                    titled,
                    join: before.trim().is_empty(),
                })
            }
            None => Boundary::Close,
        };
        boundaries.push((offset, boundary));
        end = marker.range.end;
    }
    normalize_into(&source[end..], &mut output, Some(&mut boundaries));
    Some((output, boundaries))
}

impl Directive {
    pub(super) fn finish(self, mut blocks: Vec<Block>, out: &mut Vec<Block>) {
        let title = if self.titled && matches!(blocks.first(), Some(Block::Heading { .. })) {
            let Block::Heading { inlines, .. } = blocks.remove(0) else {
                unreachable!()
            };
            inlines
        } else {
            Vec::new()
        };
        match self.kind {
            Kind::Alert(kind) => out.push(Block::Section {
                kind: Section::Alert(kind),
                title,
                blocks,
            }),
            Kind::Details => out.push(Block::Section {
                kind: Section::Details,
                title,
                blocks,
            }),
            Kind::Member(group) => {
                let panel = Panel {
                    title,
                    blocks,
                    delta: None,
                };
                if self.join
                    && let Some(Block::Panels { kind, panels }) = out.last_mut()
                    && *kind == group
                {
                    panels.push(panel);
                } else {
                    out.push(Block::Panels {
                        kind: group,
                        panels: vec![panel],
                    });
                }
            }
            other => {
                if !title.is_empty() {
                    out.push(Block::Heading {
                        level: 5,
                        inlines: title,
                    });
                }
                if let Kind::Group(group) = other {
                    group_panels(group, blocks, out);
                } else {
                    let mut number = 0;
                    list_blocks(other, blocks, out, &mut number);
                }
            }
        }
    }
}

fn group_panels(kind: Group, blocks: Vec<Block>, out: &mut Vec<Block>) {
    let mut panels: Vec<Panel> = Vec::new();
    let mut leading = Vec::new();
    for block in blocks {
        match block {
            Block::Panels {
                kind: member,
                panels: members,
            } if member == kind => panels.extend(members),
            other => match panels.last_mut() {
                Some(panel) => panel.blocks.push(other),
                None => leading.push(other),
            },
        }
    }
    let Some(first) = panels.first_mut() else {
        out.extend(leading);
        return;
    };
    if !leading.is_empty() {
        leading.append(&mut first.blocks);
        first.blocks = leading;
    }
    out.push(Block::Panels { kind, panels });
}

// CommonMark can emit unmatched brackets as individual text events. Never
// consume a status or alert marker from code, an image, or a link label.
fn text_prefix(inlines: &[Inline]) -> String {
    let mut result = String::new();
    for inline in inlines {
        let Inline::Text { text, .. } = inline else {
            break;
        };
        result.extend(text.chars().take(20));
        if result.len() >= 20 {
            break;
        }
    }
    result
}

fn trim_prefix(inlines: &mut Vec<Inline>, mut bytes: usize) {
    let mut count = 0;
    for inline in inlines.iter_mut() {
        let Inline::Text { text, .. } = inline else {
            break;
        };
        if bytes < text.len() {
            text.drain(..bytes);
            break;
        }
        bytes -= text.len();
        count += 1;
    }
    inlines.drain(..count);
}

pub(super) fn quote(alert: Option<AlertKind>, mut blocks: Vec<Block>) -> Block {
    if let Some(kind) = alert {
        return Block::Section {
            kind: Section::Alert(kind),
            title: Vec::new(),
            blocks,
        };
    }
    if let Some(Block::Paragraph(first)) = blocks.first_mut() {
        let prefix = text_prefix(first);
        if let Some((name, tail)) = prefix.strip_prefix("[!").and_then(|s| s.split_once(']'))
            && let Some(Kind::Alert(alert)) = kind(name)
        {
            trim_prefix(first, prefix.len() - tail.trim_start().len());
            let end = first
                .iter()
                .position(|i| matches!(i, Inline::Break))
                .unwrap_or(first.len());
            let title = first.drain(..end).collect();
            if first.is_empty() {
                blocks.remove(0);
            } else {
                first.remove(0);
            }
            return Block::Section {
                kind: Section::Alert(alert),
                title,
                blocks,
            };
        }
    }
    Block::Quote(blocks)
}

fn step_status(item: &mut ListItem) -> Step {
    if let Some(done) = item.task {
        return if done { Step::Done } else { Step::Pending };
    }
    let Some(Block::Paragraph(first)) = item.blocks.first_mut() else {
        return Step::Pending;
    };
    let prefix = text_prefix(first);
    let Some((marker, rest)) = prefix.split_once(char::is_whitespace) else {
        return Step::Pending;
    };
    let status = match marker {
        "✓" | "✔" | "[x]" | "[X]" => Step::Done,
        "✗" | "✘" | "[!]" => Step::Failed,
        "○" => Step::Pending,
        _ => return Step::Pending,
    };
    trim_prefix(first, prefix.len() - rest.trim_start().len());
    status
}

fn list_blocks(kind: Kind, blocks: Vec<Block>, out: &mut Vec<Block>, number: &mut usize) {
    for block in blocks {
        let Block::List { items, .. } = block else {
            out.push(block);
            continue;
        };
        if kind == Kind::Stats {
            out.push(Block::Panels {
                kind: Group::Stats,
                panels: items.into_iter().map(stat).collect(),
            });
            continue;
        }
        let len = items.len();
        for (index, mut item) in items.into_iter().enumerate() {
            if kind == Kind::Steps {
                *number += 1;
                let status = step_status(&mut item);
                out.push(Block::Section {
                    kind: Section::Step {
                        number: *number,
                        status,
                    },
                    title: Vec::new(),
                    blocks: item.blocks,
                });
                continue;
            }
            let title = take_label(&mut item.blocks);
            let directory = item.blocks.iter().any(|b| matches!(b, Block::List { .. }))
                || inline_text(&title).trim_end().ends_with('/');
            let mut children = Vec::new();
            list_blocks(Kind::Tree, item.blocks, &mut children, number);
            out.push(Block::Section {
                kind: Section::Branch {
                    directory,
                    last: index + 1 == len,
                },
                title,
                blocks: children,
            });
        }
    }
}

fn take_label(blocks: &mut Vec<Block>) -> Vec<Inline> {
    if matches!(blocks.first(), Some(Block::Paragraph(_)))
        && let Block::Paragraph(label) = blocks.remove(0)
    {
        return label;
    }
    Vec::new()
}

fn stat(mut item: ListItem) -> Panel {
    let mut title = take_label(&mut item.blocks);
    for index in (0..title.len()).rev() {
        if let Inline::Text { text, style } = &mut title[index]
            && let Some(cut) = text.rfind(" · ")
        {
            let after = text.split_off(cut + " · ".len());
            text.truncate(cut);
            let mut label = Vec::new();
            if !after.is_empty() {
                label.push(Inline::Text {
                    text: after,
                    style: *style,
                });
            }
            label.extend(title.drain(index + 1..));
            if !label.is_empty() {
                item.blocks.insert(0, Block::Paragraph(label));
            }
            break;
        }
    }
    let delta = stat_delta(&inline_text(&title));
    Panel {
        title,
        blocks: item.blocks,
        delta,
    }
}

fn stat_delta(value: &str) -> Option<String> {
    static VALUE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([-+]?[0-9]+(?:\.[0-9]+)?)(.*)$").unwrap());
    let (before, after) = value
        .split_once(" → ")
        .or_else(|| value.split_once(" -> "))?;
    let from = VALUE.captures(before.trim())?;
    let to = VALUE.captures(after.trim())?;
    let base: f64 = from[1].parse().ok()?;
    if base == 0.0 || from[2].trim() != to[2].trim() {
        return None;
    }
    let delta = (((to[1].parse::<f64>().ok()? - base) / base) * 100.0 + 0.5).floor();
    (delta.is_finite() && delta != 0.0).then(|| format!("{delta:+.0}%"))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum LineKind {
    Header,
    Hunk,
    Added,
    Removed,
    Note,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct DiffLine {
    pub bytes: Range<usize>,
    pub kind: LineKind,
    pub file: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Diff {
    pub(super) files: Vec<Option<String>>,
    pub(super) lines: Vec<DiffLine>,
}

/// Keep offsets into the original fence. Selection and copy use that one
/// unmodified source, including whitespace and all file headers.
pub(super) fn diff(info: &str, text: &str) -> Option<Box<Diff>> {
    let mut words = info.split_whitespace();
    if !matches!(words.next(), Some("diff" | "patch")) {
        return None;
    }
    let named = words.next();
    let mut diff = Diff {
        files: vec![None],
        lines: Vec::new(),
    };
    let mut lines = text.split_inclusive('\n').peekable();
    let mut hunks = false;
    let mut start = 0;
    while let Some(line) = lines.next() {
        let git = line.starts_with("diff ");
        let pair = hunks
            && line.starts_with("--- ")
            && lines.peek().is_some_and(|l| l.starts_with("+++ "));
        if start > 0 && (git || pair) {
            diff.files.push(None);
            hunks = false;
        }
        let file = diff.files.len() - 1;
        let end = start + line.len();
        let bytes = start..end;
        start = end;
        let kind = if !hunks
            && [
                "diff ",
                "index ",
                "--- ",
                "+++ ",
                "new file",
                "deleted file",
                "similarity",
                "rename",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            let path = if git {
                line.strip_prefix("diff --git a/")
                    .and_then(|s| s.split_whitespace().nth(1))
                    .and_then(|s| s.strip_prefix("b/"))
            } else if line.starts_with("--- ") || line.starts_with("+++ ") {
                let path = line[4..].split('\t').next().unwrap().trim();
                Some(
                    path.strip_prefix(if line.starts_with('+') { "b/" } else { "a/" })
                        .unwrap_or(path),
                )
            } else {
                None
            };
            if let Some(path) = path.filter(|p| !p.is_empty() && *p != "/dev/null") {
                diff.files[file] = Some(path.to_owned());
            }
            LineKind::Header
        } else if line.starts_with("@@") {
            hunks = true;
            LineKind::Hunk
        } else {
            match line.as_bytes()[0] {
                b'+' => LineKind::Added,
                b'-' => LineKind::Removed,
                b'\\' => LineKind::Note,
                _ => continue,
            }
        };
        diff.lines.push(DiffLine { bytes, kind, file });
    }
    if let Some(path) = named {
        diff.files[0] = Some(path.to_owned());
    }
    Some(Box::new(diff))
}
