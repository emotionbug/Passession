//! Markdown source → native block model (chat_markdown.dart PsessMarkdown):
//! GitHub-flavored Markdown without footnotes, GitHub alerts, linkified
//! http(s) URLs and file paths in prose, inline-code file links. Rendering is
//! `widget.rs`; this module never touches the GPU.

use super::super::links::{
    FileLinkSourceType, is_inline_code_file_link, linkify_ranges, parse_inline_path_token,
};
use super::directives::{self, Boundary, Directive};
use super::html::normalize_markdown_html;
use super::parser::{Markdown, StyleDepth};
use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Tag, TagEnd,
};
use regex::Regex;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Inline {
    Text {
        text: String,
        style: Style,
    },
    Code {
        text: String,
        style: Style,
    },
    Link {
        href: String,
        kind: FileLinkSourceType,
        children: Vec<Inline>,
    },
    Image {
        url: String,
        alt: String,
        link: Option<(String, FileLinkSourceType)>,
    },
    /// Hard or soft line break (softLineBreak: true renders soft breaks as newlines).
    Break,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ListItem {
    pub task: Option<bool>,
    pub blocks: Vec<Block>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
    Insight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Tabs,
    Columns,
    Cards,
    Stats,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Panel {
    pub title: Vec<Inline>,
    pub blocks: Vec<Block>,
    pub delta: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Done,
    Failed,
    Pending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Alert(AlertKind),
    Details,
    Step { number: usize, status: Step },
    Branch { directory: bool, last: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Paragraph(Vec<Inline>),
    Heading {
        level: u8,
        inlines: Vec<Inline>,
    },
    List {
        start: Option<u64>,
        items: Vec<ListItem>,
    },
    Quote(Vec<Block>),
    Section {
        kind: Section,
        title: Vec<Inline>,
        blocks: Vec<Block>,
    },
    Panels {
        kind: Group,
        panels: Vec<Panel>,
    },
    Code {
        lang: String,
        text: String,
        diff: Option<Box<directives::Diff>>,
    },
    Table {
        aligns: Vec<Alignment>,
        head: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    Rule,
}

#[derive(Default)]
struct Builder {
    /// Open containers, innermost last.
    stack: Vec<Frame>,
    style: Style,
    /// Open links: (href, kind, children collected so far).
    links: Vec<(String, FileLinkSourceType, Vec<Inline>)>,
    image: Option<(String, String)>,
    workspace_root: Option<String>,
    linkify_files: bool,
}

enum Frame {
    Root(Vec<Block>),
    Paragraph(Vec<Inline>),
    Heading(u8, Vec<Inline>),
    Quote(Option<AlertKind>, Vec<Block>),
    Directive(Directive, Vec<Block>),
    List(Option<u64>, Vec<ListItem>),
    Item(Option<bool>, Vec<Block>, Vec<Inline>),
    Code(String, String),
    Table(
        Vec<Alignment>,
        Vec<Vec<Inline>>,
        Vec<Vec<Vec<Inline>>>,
        bool,
    ),
    Row(Vec<Vec<Inline>>),
    Cell(Vec<Inline>),
}

impl Builder {
    fn push_block(&mut self, block: Block) {
        // A list item's loose text becomes its own paragraph first.
        if let Some(Frame::Item(_, blocks, inlines)) = self.stack.last_mut() {
            if !inlines.is_empty() {
                let label = std::mem::take(inlines);
                blocks.push(Block::Paragraph(if self.linkify_files {
                    linkify(label, self.workspace_root.as_deref())
                } else {
                    label
                }));
            }
            blocks.push(block);
            return;
        }
        if let Some(Frame::Root(blocks) | Frame::Quote(_, blocks) | Frame::Directive(_, blocks)) =
            self.stack.last_mut()
        {
            blocks.push(block);
        }
    }

    fn current_inlines(&mut self) -> Option<&mut Vec<Inline>> {
        if let Some((_, _, children)) = self.links.last_mut() {
            return Some(children);
        }
        match self.stack.last_mut() {
            Some(
                Frame::Paragraph(inlines)
                | Frame::Heading(_, inlines)
                | Frame::Cell(inlines)
                | Frame::Item(_, _, inlines),
            ) => Some(inlines),
            _ => None,
        }
    }

    fn push_inline(&mut self, inline: Inline) {
        if let Some(image) = &mut self.image {
            // Image alt text collects its text children.
            match &inline {
                Inline::Text { text, .. } | Inline::Code { text, .. } => image.1.push_str(text),
                Inline::Break => image.1.push(' '),
                _ => {}
            }
            return;
        }
        if let Some(inlines) = self.current_inlines() {
            inlines.push(inline);
        } else {
            // Tight content outside any paragraph: open one implicitly.
            self.stack.push(Frame::Paragraph(vec![inline]));
            self.close_paragraph();
        }
    }

    fn close_paragraph(&mut self) {
        if let Some(Frame::Paragraph(inlines)) = self.stack.pop() {
            let inlines = linkify(inlines, self.workspace_root.as_deref());
            if !inlines.is_empty() {
                self.push_block(Block::Paragraph(inlines));
            }
        }
    }

    fn text(&mut self, text: &str) {
        if let Some(Frame::Code(_, code)) = self.stack.last_mut() {
            code.push_str(text);
            return;
        }
        // CommonMark can split a bare URL at a literal `_` or an entity. Join
        // adjacent text before link detection, never across a style or code span.
        let style = self.style;
        if self.image.is_none()
            && let Some(inlines) = self.current_inlines()
        {
            if let Some(Inline::Text {
                text: tail,
                style: previous,
            }) = inlines.last_mut()
                && *previous == style
            {
                tail.push_str(text);
            } else {
                inlines.push(Inline::Text {
                    text: text.to_owned(),
                    style,
                });
            }
            return;
        }
        self.push_inline(Inline::Text {
            text: text.to_owned(),
            style,
        });
    }

    fn code(&mut self, code: &str) {
        let inline = Inline::Code {
            text: code.to_owned(),
            style: self.style,
        };
        if self.links.is_empty()
            && self.image.is_none()
            && is_inline_code_file_link(code, self.workspace_root.as_deref())
        {
            self.push_inline(Inline::Link {
                href: code.to_owned(),
                kind: FileLinkSourceType::InlineCode,
                children: vec![inline],
            });
        } else {
            self.push_inline(inline);
        }
    }
}

/// A fenced or indented block's code without the line break that ends its
/// last line, which would otherwise lay out as an empty last row.
fn code_block(lang: String, mut text: String) -> Block {
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    let diff = directives::diff(&lang, &text);
    Block::Code { lang, text, diff }
}

fn alert_kind(kind: BlockQuoteKind) -> AlertKind {
    match kind {
        BlockQuoteKind::Note => AlertKind::Note,
        BlockQuoteKind::Tip => AlertKind::Tip,
        BlockQuoteKind::Important => AlertKind::Important,
        BlockQuoteKind::Warning => AlertKind::Warning,
        BlockQuoteKind::Caution => AlertKind::Caution,
    }
}

/// `_LinkifySyntax`: prose text outside links and code gains recognized
/// http(s) URL and file path links.
fn linkify(inlines: Vec<Inline>, _workspace_root: Option<&str>) -> Vec<Inline> {
    let mut out = Vec::with_capacity(inlines.len());
    for inline in inlines {
        match inline {
            Inline::Text { text, style } => {
                let ranges = linkify_ranges(&text);
                if ranges.is_empty() {
                    out.push(Inline::Text { text, style });
                    continue;
                }
                let mut cursor = 0;
                for (start, end) in ranges {
                    if start > cursor {
                        out.push(Inline::Text {
                            text: text[cursor..start].to_owned(),
                            style,
                        });
                    }
                    let token = &text[start..end];
                    let location = !token.contains("://")
                        && token
                            .rsplit(['/', '\\'])
                            .next()
                            .is_some_and(|name| name.contains(':'));
                    if location && parse_inline_path_token(token).is_none() {
                        out.push(Inline::Text {
                            text: token.to_owned(),
                            style,
                        });
                        cursor = end;
                        continue;
                    }
                    let href = token.to_owned();
                    let child = if location {
                        Inline::Code {
                            text: token.to_owned(),
                            style,
                        }
                    } else {
                        Inline::Text {
                            text: token.to_owned(),
                            style,
                        }
                    };
                    out.push(Inline::Link {
                        href,
                        kind: FileLinkSourceType::Linkify,
                        children: vec![child],
                    });
                    cursor = end;
                }
                if cursor < text.len() {
                    out.push(Inline::Text {
                        text: text[cursor..].to_owned(),
                        style,
                    });
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Parses assistant/plan Markdown. `linkify_files`: chat messages recognize
/// file links (PsessMarkdown with onTapFileLink); other surfaces only follow
/// authored links.
pub fn parse(source: &str, workspace_root: Option<&str>, linkify_files: bool) -> Vec<Block> {
    if let Some((prepared, boundaries)) = directives::prepare(source)
        && let Some(blocks) = parse_markdown(&prepared, boundaries, workspace_root, linkify_files)
    {
        return blocks;
    }
    let plain = normalize_markdown_html(source);
    parse_markdown(&plain, Vec::new(), workspace_root, linkify_files)
        .expect("ordinary Markdown has no directive boundaries")
}

fn parse_markdown(
    normalized: &str,
    boundaries: Vec<(usize, Boundary)>,
    workspace_root: Option<&str>,
    linkify_files: bool,
) -> Option<Vec<Block>> {
    let mut boundaries = boundaries.into_iter().peekable();
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_GFM);
    let mut b = Builder {
        stack: vec![Frame::Root(Vec::new())],
        workspace_root: workspace_root.map(str::to_owned),
        linkify_files,
        ..Default::default()
    };
    let markdown = Markdown::new(normalized, options);
    let mut depth = StyleDepth::default();
    for (offset, event) in markdown.offset_events() {
        if matches!(event, Event::Rule)
            && let Some((_, boundary)) = boundaries.next_if(|(at, _)| *at == offset)
        {
            match boundary {
                Boundary::Open(directive) => {
                    b.stack.push(Frame::Directive(directive, Vec::new()));
                }
                Boundary::Close => {
                    let Frame::Directive(directive, blocks) = b.stack.pop()? else {
                        return None;
                    };
                    let (Frame::Root(parent) | Frame::Directive(_, parent)) = b.stack.last_mut()?
                    else {
                        return None;
                    };
                    directive.finish(blocks, parent);
                }
            }
            continue;
        }
        match &event {
            Event::Start(tag) => depth.start(tag),
            Event::End(tag) => depth.end(*tag),
            _ => {}
        }
        (b.style.bold, b.style.italic, b.style.strike) = depth.flags();
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => b.stack.push(Frame::Paragraph(Vec::new())),
                Tag::Heading { level, .. } => {
                    let level = match level {
                        HeadingLevel::H1 => 1,
                        HeadingLevel::H2 => 2,
                        HeadingLevel::H3 => 3,
                        HeadingLevel::H4 => 4,
                        HeadingLevel::H5 => 5,
                        HeadingLevel::H6 => 6,
                    };
                    b.stack.push(Frame::Heading(level, Vec::new()));
                }
                Tag::BlockQuote(kind) => {
                    b.stack.push(Frame::Quote(kind.map(alert_kind), Vec::new()))
                }
                Tag::CodeBlock(kind) => {
                    let lang = match kind {
                        CodeBlockKind::Fenced(info) => {
                            let language = info.split_whitespace().next().unwrap_or("");
                            if matches!(language, "diff" | "patch") {
                                info.to_string()
                            } else {
                                language.to_owned()
                            }
                        }
                        CodeBlockKind::Indented => String::new(),
                    };
                    b.stack.push(Frame::Code(lang, String::new()));
                }
                Tag::List(start) => b.stack.push(Frame::List(start, Vec::new())),
                Tag::Item => b.stack.push(Frame::Item(None, Vec::new(), Vec::new())),
                Tag::Table(aligns) => {
                    b.stack
                        .push(Frame::Table(aligns, Vec::new(), Vec::new(), false))
                }
                Tag::TableHead => {
                    if let Some(Frame::Table(_, _, _, in_head)) = b.stack.last_mut() {
                        *in_head = true;
                    }
                    b.stack.push(Frame::Row(Vec::new()));
                }
                Tag::TableRow => b.stack.push(Frame::Row(Vec::new())),
                Tag::TableCell => b.stack.push(Frame::Cell(Vec::new())),
                Tag::Link { dest_url, .. } => {
                    let kind = FileLinkSourceType::Markdown;
                    b.links.push((dest_url.to_string(), kind, Vec::new()));
                }
                Tag::Image { dest_url, .. } => {
                    b.image = Some((dest_url.to_string(), String::new()))
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => {
                    if linkify_files {
                        b.close_paragraph();
                    } else if let Some(Frame::Paragraph(inlines)) = b.stack.pop()
                        && !inlines.is_empty()
                    {
                        b.push_block(Block::Paragraph(inlines));
                    }
                }
                TagEnd::Heading(_) => {
                    if let Some(Frame::Heading(level, inlines)) = b.stack.pop() {
                        let inlines = if linkify_files {
                            linkify(inlines, workspace_root)
                        } else {
                            inlines
                        };
                        b.push_block(Block::Heading { level, inlines });
                    }
                }
                TagEnd::BlockQuote(_) => {
                    if let Some(Frame::Quote(kind, blocks)) = b.stack.pop() {
                        b.push_block(directives::quote(kind, blocks));
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(Frame::Code(lang, text)) = b.stack.pop() {
                        b.push_block(code_block(lang, text));
                    }
                }
                TagEnd::List(_) => {
                    if let Some(Frame::List(start, items)) = b.stack.pop() {
                        b.push_block(Block::List { start, items });
                    }
                }
                TagEnd::Item => {
                    if let Some(Frame::Item(task, mut blocks, inlines)) = b.stack.pop() {
                        if !inlines.is_empty() {
                            let inlines = if linkify_files {
                                linkify(inlines, workspace_root)
                            } else {
                                inlines
                            };
                            blocks.push(Block::Paragraph(inlines));
                        }
                        if let Some(Frame::List(_, items)) = b.stack.last_mut() {
                            items.push(ListItem { task, blocks });
                        }
                    }
                }
                TagEnd::TableHead => {
                    if let Some(Frame::Row(cells)) = b.stack.pop()
                        && let Some(Frame::Table(_, head, _, in_head)) = b.stack.last_mut()
                    {
                        *head = cells;
                        *in_head = false;
                    }
                }
                TagEnd::TableRow => {
                    if let Some(Frame::Row(cells)) = b.stack.pop()
                        && let Some(Frame::Table(_, _, rows, _)) = b.stack.last_mut()
                    {
                        rows.push(cells);
                    }
                }
                TagEnd::TableCell => {
                    if let Some(Frame::Cell(inlines)) = b.stack.pop() {
                        let inlines = if linkify_files {
                            linkify(inlines, workspace_root)
                        } else {
                            inlines
                        };
                        if let Some(Frame::Row(cells)) = b.stack.last_mut() {
                            cells.push(inlines);
                        }
                    }
                }
                TagEnd::Table => {
                    if let Some(Frame::Table(aligns, head, rows, _)) = b.stack.pop() {
                        b.push_block(Block::Table { aligns, head, rows });
                    }
                }
                TagEnd::Link => {
                    if let Some((href, kind, children)) = b.links.pop() {
                        let mut text = Vec::new();
                        for child in children {
                            if let Inline::Image { url, alt, .. } = child {
                                if !text.is_empty() {
                                    b.push_inline(Inline::Link {
                                        href: href.clone(),
                                        kind,
                                        children: std::mem::take(&mut text),
                                    });
                                }
                                b.push_inline(Inline::Image {
                                    url,
                                    alt,
                                    link: Some((href.clone(), kind)),
                                });
                            } else {
                                text.push(child);
                            }
                        }
                        if !text.is_empty() {
                            b.push_inline(Inline::Link {
                                href,
                                kind,
                                children: text,
                            });
                        }
                    }
                }
                TagEnd::Image => {
                    if let Some((url, alt)) = b.image.take() {
                        b.push_inline(Inline::Image {
                            url,
                            alt,
                            link: None,
                        });
                    }
                }
                _ => {}
            },
            Event::Text(text) => b.text(&text),
            Event::Code(code) => {
                if linkify_files {
                    b.code(&code);
                } else {
                    b.push_inline(Inline::Code {
                        text: code.to_string(),
                        style: b.style,
                    });
                }
            }
            Event::Html(html) | Event::InlineHtml(html) => b.text(&html),
            Event::FootnoteReference(label) => b.text(&format!("[^{label}]")),
            Event::SoftBreak | Event::HardBreak => {
                if let Some(Frame::Code(_, code)) = b.stack.last_mut() {
                    code.push('\n');
                } else {
                    b.push_inline(Inline::Break);
                }
            }
            Event::Rule => b.push_block(Block::Rule),
            Event::TaskListMarker(checked) => {
                // Loose task lists have a paragraph frame above their item.
                if let Some(Frame::Item(task, _, _)) = b
                    .stack
                    .iter_mut()
                    .rev()
                    .find(|f| matches!(f, Frame::Item(..)))
                {
                    *task = Some(checked);
                }
            }
            Event::InlineMath(math) => b.text(&format!("${math}$")),
            Event::DisplayMath(math) => b.text(&format!("$${math}$$")),
        }
    }
    if boundaries.next().is_some() {
        // A Markdown construct swallowed a delimiter: don't substitute the
        // synthetic rules for authored text.
        return None;
    }
    while b.stack.len() > 1 {
        // Unterminated containers (streaming text) close in order.
        match b.stack.pop() {
            Some(Frame::Paragraph(inlines)) => b.push_block(Block::Paragraph(inlines)),
            Some(Frame::Code(lang, text)) => b.push_block(code_block(lang, text)),
            _ => {}
        }
    }
    match b.stack.pop() {
        Some(Frame::Root(blocks)) => Some(blocks),
        _ => Some(Vec::new()),
    }
}

// ---- streaming (chat_markdown.dart markdownStableSplit) ----

static HTML_BLOCK_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^ {0,3}<[A-Za-z!/?]").unwrap());
static REFERENCE_DEFINITION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^ {0,3}\[[^\]\n]+\]:").unwrap());
static STREAM_FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(`{3,}|~{3,})").unwrap());
static LIST_MARKER_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[-*+]|\d{1,9}[.)])(?:\s|$)").unwrap());

/// Where the last top-level block of `source` starts, when the text before it
/// parses into exactly the blocks it forms in the whole text.
pub fn markdown_stable_split(source: &str) -> Option<usize> {
    // A later closer can reparent paragraphs; adjacent members can still
    // coalesce into a single tab set or grid across a blank line.
    if source.contains(":::")
        || HTML_BLOCK_LINE.is_match(source)
        || REFERENCE_DEFINITION.is_match(source)
    {
        return None;
    }
    let mut split = None;
    let mut fence: Option<String> = None;
    let mut previous_blank = false;
    let mut start = 0;
    while start < source.len() {
        let newline = source[start..].find('\n').map(|i| start + i);
        let end = newline.unwrap_or(source.len());
        let line = &source[start..end];
        let marker = STREAM_FENCE.captures(line).map(|c| c[1].to_owned());
        match &fence {
            Some(open) => {
                if let Some(m) = &marker
                    && m.as_bytes()[0] == open.as_bytes()[0]
                    && m.len() >= open.len()
                    && line.trim() == m
                {
                    fence = None;
                }
                previous_blank = false;
            }
            None => {
                if previous_blank
                    && start > 0
                    && !line.is_empty()
                    && line.trim_start().len() == line.len()
                    && !LIST_MARKER_LINE.is_match(line)
                {
                    split = Some(start);
                }
                if marker.is_some() {
                    fence = marker.clone();
                }
                previous_blank = marker.is_none() && line.trim().is_empty();
            }
        }
        match newline {
            Some(n) => start = n + 1,
            None => break,
        }
    }
    split
}

// ---- chat find (chat_markdown.dart chatFindPattern / chatFindMarkdownMatchCount) ----

/// chat-find/ranges.web.ts findRenderedMatches: the trimmed query's words
/// joined by any whitespace, case-insensitive.
pub fn find_pattern(query: &str) -> Option<Regex> {
    let words: Vec<String> = query.split_whitespace().map(regex::escape).collect();
    if words.is_empty() {
        return None;
    }
    Regex::new(&format!("(?i){}", words.join(r"\s+"))).ok()
}

/// The searchable text of each rendered text block, in document order.
pub fn text_blocks(blocks: &[Block], out: &mut Vec<String>) {
    for block in blocks {
        match block {
            Block::Paragraph(inlines) | Block::Heading { inlines, .. } => {
                out.push(inline_text(inlines))
            }
            Block::List { items, .. } => {
                for item in items {
                    text_blocks(&item.blocks, out);
                }
            }
            Block::Quote(blocks) => text_blocks(blocks, out),
            Block::Section { title, blocks, .. } => {
                if !title.is_empty() {
                    out.push(inline_text(title));
                }
                text_blocks(blocks, out);
            }
            Block::Panels { panels, .. } => {
                for panel in panels {
                    if !panel.title.is_empty() {
                        out.push(inline_text(&panel.title));
                    }
                    text_blocks(&panel.blocks, out);
                }
            }
            Block::Code { text, .. } => out.push(text.clone()),
            Block::Table { head, rows, .. } => {
                for cell in head.iter().chain(rows.iter().flatten()) {
                    out.push(inline_text(cell));
                }
            }
            Block::Rule => {}
        }
    }
}

pub fn inline_text(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            Inline::Text { text, .. } | Inline::Code { text, .. } => out.push_str(text),
            Inline::Link { children, .. } => out.push_str(&inline_text(children)),
            Inline::Image { .. } => {}
            Inline::Break => out.push('\n'),
        }
    }
    out
}

/// Occurrences of `query` in the rendered text of `source` (a match never
/// spans two blocks).
pub fn find_match_count(source: &str, query: &str) -> usize {
    let Some(pattern) = find_pattern(query) else {
        return 0;
    };
    let mut texts = Vec::new();
    text_blocks(&parse(source, None, false), &mut texts);
    texts.iter().map(|t| pattern.find_iter(t).count()).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paragraph(source: &str) -> Vec<Inline> {
        let mut blocks = parse(source, None, false);
        assert_eq!(blocks.len(), 1);
        match blocks.remove(0) {
            Block::Paragraph(inlines) => inlines,
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    fn styled_text(inlines: &[Inline], bold: bool, italic: bool) -> String {
        inlines
            .iter()
            .filter_map(|inline| match inline {
                Inline::Text { text, style } if style.bold == bold && style.italic == italic => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn table_inline_html_breaks_keep_six_columns_and_two_body_rows() {
        let source = r#"| 순위 | 후보 | 근거 | 효과 | 위험 | 규모 |
|---|---|---|---|---|---|
| 1 | **Git 감시를 보고 있는 프로젝트로 한정**<br>· Git 화면·Git 버튼이 열린 프로젝트만 전체 감시. Git이 추적하는 폴더만 감시<br>· 나머지 프로젝트는 `.git/HEAD`만 감시해 브랜치 이름 유지<br>· 열지 않은 프로젝트는 3분마다 원격 가져오기(`git fetch`) 중단. 열 때 1회 실행 | 감시 59,881개 / 한도 65,536개<br>모든 프로젝트에 3분마다 `git fetch`<br>로그의 99.6%가 감시 경고 | 파일 감시 한도 위험 해소<br>대기 중 CPU·네트워크 감소<br>로그 정상화 | 원격 새 커밋은 Git 화면을 열 때 반영 | 중 |
| 2 | **쓰지 않는 파일 정리** | 90 MB + 31 MB | 디스크 | 낮음 | 소 |"#;
        for linkify_files in [false, true] {
            let blocks = parse(source, None, linkify_files);
            let [Block::Table { aligns, head, rows }] = blocks.as_slice() else {
                panic!("expected one table, got {blocks:?}");
            };
            assert_eq!(aligns.len(), 6);
            assert_eq!(head.len(), 6);
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().all(|row| row.len() == 6));
            assert_eq!(inline_text(&head[0]), "순위");
            assert_eq!(inline_text(&head[5]), "규모");
            let candidate = &rows[0][1];
            assert_eq!(
                styled_text(candidate, true, false),
                "Git 감시를 보고 있는 프로젝트로 한정"
            );
            assert_eq!(
                candidate
                    .iter()
                    .filter(|inline| matches!(inline, Inline::Break))
                    .count(),
                3
            );
            assert_eq!(
                inline_text(candidate),
                "Git 감시를 보고 있는 프로젝트로 한정\n· Git 화면·Git 버튼이 열린 프로젝트만 전체 감시. Git이 추적하는 폴더만 감시\n· 나머지 프로젝트는 .git/HEAD만 감시해 브랜치 이름 유지\n· 열지 않은 프로젝트는 3분마다 원격 가져오기(git fetch) 중단. 열 때 1회 실행"
            );
            assert_eq!(inline_text(&rows[1][5]), "소");
        }
    }

    #[test]
    fn inline_html_breaks_preserve_blocks_and_header_defines_table_width() {
        for source in [
            "before<br>after",
            "# before<BR />after",
            "- before<br class=\"line\">after",
            "> before<br/>after",
        ] {
            let blocks = parse(source, None, false);
            let inlines = match blocks.as_slice() {
                [Block::Paragraph(inlines)] | [Block::Heading { inlines, .. }] => inlines,
                [Block::List { items, .. }] if items.len() == 1 => {
                    let [Block::Paragraph(inlines)] = items[0].blocks.as_slice() else {
                        panic!("list item split: {blocks:?}");
                    };
                    inlines
                }
                [Block::Quote(blocks)] => {
                    let [Block::Paragraph(inlines)] = blocks.as_slice() else {
                        panic!("quote split: {blocks:?}");
                    };
                    inlines
                }
                _ => panic!("block split for {source}: {blocks:?}"),
            };
            assert_eq!(inline_text(inlines), "before\nafter", "{source}");
            assert!(inlines.iter().any(|inline| matches!(inline, Inline::Break)));
        }
        let blocks = parse(
            "| a | b | c |\n|---|---|---|\n| short<br>line |\n| 1 | 2 | 3 | ignored |",
            None,
            false,
        );
        let [Block::Table { head, rows, .. }] = blocks.as_slice() else {
            panic!("expected table, got {blocks:?}");
        };
        assert_eq!(head.len(), 3);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.len() == head.len()));
        assert_eq!(inline_text(&rows[0][0]), "short\nline");
        assert!(rows[0][1].is_empty() && rows[0][2].is_empty());
        assert_eq!(inline_text(&rows[1][2]), "3");
    }

    #[test]
    fn multilingual_emphasis_keeps_display_and_find_text_exact() {
        let source = "첨부한 위치대로 **호스트 메뉴 맨 아래에 ‘버전’**을 추가하겠습니다.";
        let inlines = paragraph(source);
        assert_eq!(
            inline_text(&inlines),
            "첨부한 위치대로 호스트 메뉴 맨 아래에 ‘버전’을 추가하겠습니다."
        );
        assert_eq!(
            styled_text(&inlines, true, false),
            "호스트 메뉴 맨 아래에 ‘버전’"
        );
        assert_eq!(find_match_count(source, "‘버전’을"), 1);
        let code = paragraph(r"\*\*‘literal’\*\*을 and `**‘code’**을`");
        assert_eq!(inline_text(&code), "**‘literal’**을 and **‘code’**을");
        assert!(styled_text(&code, true, false).is_empty());
    }

    #[test]
    fn nested_styles_restore_outer_emphasis() {
        let inlines = paragraph("**outer __inner__ tail** and *outer _inner_ tail*");
        assert_eq!(styled_text(&inlines, true, false), "outer inner tail");
        assert_eq!(styled_text(&inlines, false, true), "outer inner tail");
        let both = paragraph("***‘both’***을");
        assert_eq!(styled_text(&both, true, true), "‘both’");
        assert_eq!(styled_text(&both, false, false), "을");
    }

    #[test]
    fn linked_images_keep_target_order_and_alt_content() {
        let inlines = paragraph("[before ![a `code`\nline](image.png) after](guide.md)");
        assert_eq!(inlines.len(), 3);
        assert!(matches!(&inlines[0], Inline::Link { href, children, .. }
            if href == "guide.md" && inline_text(children) == "before "));
        assert!(
            matches!(&inlines[1], Inline::Image { url, alt, link: Some((href, FileLinkSourceType::Markdown)) }
            if url == "image.png" && alt == "a code line" && href == "guide.md")
        );
        assert!(matches!(&inlines[2], Inline::Link { href, children, .. }
            if href == "guide.md" && inline_text(children) == " after"));
    }

    #[test]
    fn rich_reply_nested_panels_keep_references_titles_and_find_order() {
        let source = "Intro\n:::::tabs\n::::tab [First]\n:::hint **Read** this\n[open][ref]\n:::\n::::\n::::tab Other\n<details>\n<summary>Evidence</summary>\n\nMore evidence\n</details>\n::::\n:::::\n\n[ref]: src/main.rs#L5";
        let blocks = parse(source, Some("/repo"), true);
        let [
            Block::Paragraph(_),
            Block::Panels {
                kind: Group::Tabs,
                panels,
            },
        ] = blocks.as_slice()
        else {
            panic!("unexpected reply {blocks:?}");
        };
        assert_eq!(panels.len(), 2);
        let [
            Block::Section {
                kind: Section::Alert(AlertKind::Tip),
                title,
                blocks: body,
            },
        ] = panels[0].blocks.as_slice()
        else {
            panic!("expected a callout");
        };
        assert_eq!(styled_text(title, true, false), "Read");
        assert!(
            matches!(body.as_slice(), [Block::Paragraph(p)] if matches!(p.as_slice(),
            [Inline::Link { href, .. }] if href == "src/main.rs#L5"))
        );
        assert!(matches!(
            panels[1].blocks.as_slice(),
            [Block::Section {
                kind: Section::Details,
                ..
            }]
        ));
        let mut text = Vec::new();
        text_blocks(&blocks, &mut text);
        assert_eq!(
            text,
            [
                "Intro",
                "First",
                "Read this",
                "open",
                "Other",
                "Evidence",
                "More evidence"
            ]
        );
        assert_eq!(find_match_count(source, "evidence"), 2);
    }

    #[test]
    fn rich_reply_streaming_and_literal_delimiters_do_not_hide_source() {
        let open = ":::details Pending\n\nStill writing\n\n```text\n:::\n:::tip\n```";
        assert_eq!(markdown_stable_split(open), None);
        let partial = parse(open, None, false);
        assert!(
            matches!(partial.first(), Some(Block::Paragraph(p)) if inline_text(p).contains(":::details"))
        );
        let closed = parse(&format!("{open}\n:::"), None, false);
        let [
            Block::Section {
                kind: Section::Details,
                blocks,
                ..
            },
        ] = closed.as_slice()
        else {
            panic!("expected a complete fold");
        };
        assert!(matches!(blocks.last(), Some(Block::Code { text, .. }) if text == ":::\n:::tip"));
        let source = "~~~md\n:::card Example\nchild\n:::\n~~~\n\n:::mystery\nplain\n:::";
        let plain = parse(source, None, false);
        assert!(
            matches!(plain.as_slice(), [Block::Code { text, .. }, Block::Paragraph(p)]
            if text == ":::card Example\nchild\n:::" && inline_text(p).contains(":::mystery"))
        );
        let deep = ":::details\n".repeat(100) + "visible\n" + &":::\n".repeat(100);
        assert_eq!(find_match_count(&deep, "visible"), 1);
    }

    #[test]
    fn rich_reply_lists_preserve_nested_markdown_and_meaningful_deltas() {
        let source = ":::timeline\n- ✓ **built**\n- [!] failed\n- [ ] waiting\n:::\n:::tree\n- src/\n  - app.rs:7\n:::\n:::metrics\n- 8 ms → **4 ms** · latency\n- 0 -> 4 · count\n- 8 MB → 2 GB · storage\n:::";
        let blocks = parse(source, Some("/repo"), true);
        for (i, expected) in [Step::Done, Step::Failed, Step::Pending].iter().enumerate() {
            assert!(
                matches!(&blocks[i], Block::Section { kind: Section::Step { number, status }, .. }
                if *number == i + 1 && status == expected)
            );
        }
        let Block::Section {
            kind: Section::Branch {
                directory: true, ..
            },
            blocks: children,
            ..
        } = &blocks[3]
        else {
            panic!("expected a directory");
        };
        assert!(
            matches!(children.as_slice(), [Block::Section { kind: Section::Branch { last: true, .. }, title, .. }]
            if matches!(title.as_slice(), [Inline::Link { href, .. }] if href == "app.rs:7"))
        );
        let Block::Panels {
            kind: Group::Stats,
            panels,
        } = &blocks[4]
        else {
            panic!("expected tiles")
        };
        assert_eq!(panels[0].delta.as_deref(), Some("-50%"));
        assert_eq!(inline_text(&panels[0].title), "8 ms → 4 ms");
        assert!(panels[1].delta.is_none() && panels[2].delta.is_none());
        assert_eq!(find_match_count(source, "latency"), 1);
    }

    #[test]
    fn rich_reply_implicit_groups_and_quote_aliases() {
        let source = ":::column A\nOne\n:::\n\n:::column B\nTwo\n:::\n\n> [!insight] Why\n> Because\n\n:::grid\n:::card First\nA\n:::\n:::card Second\nB\n:::\n:::";
        let blocks = parse(source, None, false);
        assert!(
            matches!(&blocks[0], Block::Panels { kind: Group::Columns, panels } if panels.len() == 2)
        );
        assert!(
            matches!(&blocks[1], Block::Section { kind: Section::Alert(AlertKind::Insight), title, .. }
            if inline_text(title) == "Why")
        );
        assert!(
            matches!(&blocks[2], Block::Panels { kind: Group::Cards, panels } if panels.len() == 2)
        );
    }

    #[test]
    fn bare_links_leave_sentence_punctuation_while_authored_links_keep_it() {
        let blocks = parse(
            "한글 (https://example.org/book_(v2)). [문서](https://example.org/literal!)",
            None,
            true,
        );
        let [Block::Paragraph(inlines)] = blocks.as_slice() else {
            panic!("missing paragraph")
        };
        let hrefs: Vec<_> = inlines
            .iter()
            .filter_map(|inline| match inline {
                Inline::Link { href, .. } => Some(href.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            hrefs,
            [
                "https://example.org/book_(v2)",
                "https://example.org/literal!"
            ]
        );
        assert_eq!(
            inline_text(inlines),
            "한글 (https://example.org/book_(v2)). 문서"
        );
    }

    #[test]
    fn rich_reply_locations_route_first_range_without_absorbing_links_or_urls() {
        use crate::features::timeline::links::{
            AssistantFileLinkSource, Resolution, classify_for_resolution,
        };

        let inlines = parse(
            "See src/BUILD:3–7,11 or `src/example.xyz:12:4` and [app.rs:1](guide.md), https://example.org:443",
            Some("/repo"),
            true,
        );
        let [Block::Paragraph(p)] = inlines.as_slice() else {
            panic!("expected prose")
        };
        let links = p
            .iter()
            .filter_map(|inline| match inline {
                Inline::Link {
                    href,
                    kind,
                    children,
                } => Some((href, kind, children)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(links.len(), 4);
        for (index, (path, first, end)) in [
            ("/repo/src/BUILD", 3, Some(7)),
            ("/repo/src/example.xyz", 12, None),
        ]
        .iter()
        .enumerate()
        {
            let (href, kind, children) = links[index];
            assert!(matches!(children.as_slice(), [Inline::Code { .. }]));
            let source = AssistantFileLinkSource {
                href: href.clone(),
                text: Some(inline_text(children)),
                kind: *kind,
            };
            let target = match classify_for_resolution(&source, Some("/repo")) {
                Resolution::File(target) | Resolution::NeedsLookup { target, .. } => target,
                other => panic!("location lost its workspace target: {other:?}"),
            };
            assert_eq!(target.path, *path);
            assert_eq!((target.line_start, target.line_end), (Some(*first), *end));
        }
        assert_eq!(links[2].0, "guide.md");
        assert_eq!(links[3].0, "https://example.org:443");
        let invalid = parse("src/foo.rs:0", Some("/repo"), true);
        assert!(matches!(invalid.as_slice(), [Block::Paragraph(p)]
            if matches!(p.as_slice(), [Inline::Text { text, .. }] if text == "src/foo.rs:0")));
    }

    #[test]
    fn reference_labels_keep_destination_and_multilingual_bold() {
        for label in ["[**‘버전’**을][]", "[**‘버전’**을]", "[**‘버전’**을][ref]"]
        {
            let source = format!(
                "{label}\n\n[**‘버전’**을]: https://example.test/correct\n[ref]: https://example.test/correct\n[**‘버전한**을]: https://example.test/wrong\n",
            );
            let inlines = paragraph(&source);
            let [Inline::Link { href, children, .. }] = inlines.as_slice() else {
                panic!("reference link lost: {inlines:?}");
            };
            assert_eq!(href, "https://example.test/correct");
            assert_eq!(inline_text(children), "‘버전’을");
            assert_eq!(styled_text(children, true, false), "‘버전’");
            assert_eq!(styled_text(children, false, false), "을");
            assert!(source.starts_with(label));
        }
    }
}
