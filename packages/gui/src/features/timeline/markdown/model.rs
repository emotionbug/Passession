//! Markdown source → native block model (chat_markdown.dart PsessMarkdown):
//! GitHub-flavored Markdown with footnotes, GitHub alerts, linkified
//! http(s) URLs and file paths in prose, inline-code file links. Rendering is
//! `widget.rs`; this module never touches the GPU.

use super::super::images::ImageUri;
use super::super::links::{
    FileLinkSourceType, is_inline_code_file_link, linkify_ranges, parse_inline_path_token,
};
use super::directives::{self, Boundary, Directive};
use super::html::{HtmlTag, normalize_markdown_html};
use super::parser::{Markdown, StyleDepth};
use crate::common::rich_copy::ImageSize;
use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Tag, TagEnd,
};
use regex::Regex;
use std::collections::HashMap;
use std::sync::Arc;

mod html_blocks;

pub(super) mod stream;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Math {
    Inline,
    Display,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub highlight: bool,
    pub underline: bool,
    pub subscript: bool,
    pub superscript: bool,
    pub small: bool,
    pub kbd: bool,
    /// Inline code representing a math expression, without its delimiters.
    pub math: Option<Math>,
    /// A numbered reference in flattened text, not an interactive external link.
    pub footnote: bool,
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
    FootnoteRef {
        label: String,
        number: usize,
    },
    Link {
        href: String,
        kind: FileLinkSourceType,
        children: Vec<Inline>,
    },
    Image {
        url: ImageUri,
        alt: String,
        size: ImageSize,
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
pub enum Definition {
    Term(Vec<Inline>),
    Detail(Vec<Block>),
}

/// Sparse row: only cell origins are stored, including for HTML row spans.
#[derive(Clone, Debug, PartialEq)]
pub struct TableCell {
    pub column: usize,
    pub colspan: usize,
    pub rowspan: usize,
    pub header: bool,
    pub align: Alignment,
    pub inlines: Vec<Inline>,
}

impl TableCell {
    pub fn new(column: usize, header: bool, align: Alignment, inlines: Vec<Inline>) -> Self {
        Self {
            column,
            colspan: 1,
            rowspan: 1,
            header,
            align,
            inlines,
        }
    }
}

/// Keep the delimited spelling for the code-copy button. Selection and
/// highlighting operate on just the body, in the same coordinates as code.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayMath {
    pub(super) source: Arc<str>,
}

impl DisplayMath {
    fn new(raw: &str, body: &str) -> Self {
        // CommonMark can normalize CRLF or remove container prefixes.
        let source = if raw
            .strip_prefix("$$")
            .and_then(|s| s.strip_prefix(body))
            .is_some_and(|rest| rest.starts_with("$$"))
        {
            Arc::from(&raw[..body.len() + 4])
        } else {
            Arc::from(format!("$${body}$$"))
        };
        Self { source }
    }

    pub(super) fn raw_body(&self) -> &str {
        &self.source[2..self.source.len() - 2]
    }

    pub(super) fn body(&self) -> &str {
        // A delimiter on its own line is not an extra line in the code box.
        let body = self.raw_body();
        let body = body
            .strip_prefix("\r\n")
            .or_else(|| body.strip_prefix('\n'))
            .unwrap_or(body);
        body.strip_suffix("\r\n")
            .or_else(|| body.strip_suffix('\n'))
            .unwrap_or(body)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Paragraph(Vec<Inline>),
    Aligned(Alignment, Vec<Inline>),
    Definitions(Vec<Definition>),
    Footnotes(Vec<ListItem>),
    DisplayMath(DisplayMath),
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
        caption: Vec<Inline>,
        columns: usize,
        head_rows: usize,
        rows: Vec<Vec<TableCell>>,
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
    image: Option<(String, String, ImageSize)>,
    numbers: HashMap<String, usize>,
    footnotes: HashMap<String, (usize, ListItem)>,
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
    Definitions(Vec<Definition>),
    Footnote(String, Vec<Block>),
    Table(Vec<Alignment>, Vec<Vec<TableCell>>),
    Row(Vec<TableCell>),
    Cell(Vec<Inline>),
    Html(HtmlTag, Vec<Block>),
    HtmlTable(html_blocks::Table),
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
        if let Some(
            Frame::Root(blocks)
            | Frame::Quote(_, blocks)
            | Frame::Directive(_, blocks)
            | Frame::Footnote(_, blocks)
            | Frame::Html(_, blocks),
        ) = self.stack.last_mut()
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
                Inline::FootnoteRef { number, .. } => image.1.push_str(&number.to_string()),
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
            let inlines = if self.linkify_files {
                linkify(inlines, self.workspace_root.as_deref())
            } else {
                inlines
            };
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
        && let Some(blocks) =
            parse_markdown(&prepared, boundaries, workspace_root, linkify_files, None)
    {
        return blocks;
    }
    let plain = source
        .contains('<')
        .then(|| normalize_markdown_html(source));
    parse_plain(
        plain.as_deref().unwrap_or(source),
        workspace_root,
        linkify_files,
        None,
    )
}

pub(super) fn parse_plain(
    source: &str,
    workspace_root: Option<&str>,
    linkify_files: bool,
    complete_lines: Option<&str>,
) -> Vec<Block> {
    parse_markdown(
        source,
        Vec::new(),
        workspace_root,
        linkify_files,
        complete_lines,
    )
    .expect("ordinary Markdown has no directive boundaries")
}

pub(super) fn markdown_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_MATH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_DEFINITION_LIST
        | Options::ENABLE_HEADING_ATTRIBUTES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM
}

/// Pulldown compares footnote labels with Unicode case folding, not a
/// context-sensitive lowercase conversion. Fold through uppercase so final
/// sigma, ligatures and sharp S share their expanded spelling. Dotless i
/// is distinct under the default (non-Turkic) fold.
fn footnote_key(label: &str) -> String {
    if label.is_ascii() {
        return label.to_ascii_lowercase();
    }
    let mut key = String::with_capacity(label.len());
    for ch in label.chars() {
        match ch {
            'ı' => key.push(ch),
            'ẞ' => key.push_str("ss"),
            _ => key.extend(ch.to_uppercase().flat_map(char::to_lowercase)),
        }
    }
    key
}

fn parse_markdown(
    normalized: &str,
    boundaries: Vec<(usize, Boundary)>,
    workspace_root: Option<&str>,
    linkify_files: bool,
    mut complete_lines: Option<&str>,
) -> Option<Vec<Block>> {
    let mut boundaries = boundaries.into_iter().peekable();
    let mut b = Builder {
        stack: vec![Frame::Root(Vec::new())],
        workspace_root: workspace_root.map(str::to_owned),
        linkify_files,
        ..Default::default()
    };
    let markdown = Markdown::new(normalized, markdown_options());
    let mut depth = StyleDepth::default();
    let mut delimiters = markdown.delimiters().into_iter().peekable();
    let mut in_url = false;
    let mut after_display = false;
    let mut duplicate_note = false;
    for (offset, event) in markdown.offset_events() {
        if duplicate_note {
            duplicate_note = !matches!(event, Event::End(TagEnd::FootnoteDefinition));
            continue;
        }
        if !matches!(event, Event::Text(_)) {
            in_url = false;
        }
        if std::mem::take(&mut after_display) && matches!(event, Event::SoftBreak) {
            continue;
        }
        if matches!(event, Event::Rule)
            && let Some((_, boundary)) = boundaries.next_if(|(at, _)| *at == offset)
        {
            match boundary {
                Boundary::Html(tag, closing) => b.html(tag, closing)?,
                Boundary::Image(_) => return None,
                Boundary::Open(directive) => {
                    b.stack.push(Frame::Directive(directive, Vec::new()));
                }
                Boundary::Close => {
                    b.finish_html()?;
                    let Frame::Directive(directive, blocks) = b.stack.pop()? else {
                        return None;
                    };
                    let (Frame::Root(parent)
                    | Frame::Directive(_, parent)
                    | Frame::Html(_, parent)) = b.stack.last_mut()?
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
        b.style = depth.style();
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
                    // A resumed fence replays only its opener and mutable line.
                    // Restore the newline hidden by code_block on the last pass.
                    let mut code = String::new();
                    if let Some(prefix) = complete_lines.take() {
                        code.reserve_exact(prefix.len() + 1 + normalized.len());
                        code.push_str(prefix);
                        code.push('\n');
                    }
                    b.stack.push(Frame::Code(lang, code));
                }
                Tag::List(start) => b.stack.push(Frame::List(start, Vec::new())),
                Tag::Item => b.stack.push(Frame::Item(None, Vec::new(), Vec::new())),
                Tag::DefinitionList => b.stack.push(Frame::Definitions(Vec::new())),
                Tag::DefinitionListTitle => b.stack.push(Frame::Cell(Vec::new())),
                Tag::DefinitionListDefinition => {
                    b.stack.push(Frame::Item(None, Vec::new(), Vec::new()))
                }
                Tag::FootnoteDefinition(label) => {
                    let key = footnote_key(&label);
                    if b.footnotes.contains_key(&key) {
                        duplicate_note = true;
                    } else {
                        b.stack.push(Frame::Footnote(key, Vec::new()));
                    }
                }
                Tag::Table(aligns) => b.stack.push(Frame::Table(aligns, Vec::new())),
                Tag::TableHead | Tag::TableRow => b.stack.push(Frame::Row(Vec::new())),
                Tag::TableCell => b.stack.push(Frame::Cell(Vec::new())),
                Tag::Link { dest_url, .. } => {
                    let kind = FileLinkSourceType::Markdown;
                    b.links.push((dest_url.to_string(), kind, Vec::new()));
                }
                Tag::Image { dest_url, .. } => {
                    let size = match boundaries.next_if(|(at, boundary)| {
                        *at == offset && matches!(boundary, Boundary::Image(_))
                    }) {
                        Some((_, Boundary::Image(size))) => size,
                        _ => ImageSize::default(),
                    };
                    b.image = Some((dest_url.to_string(), String::new(), size))
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => b.close_paragraph(),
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
                TagEnd::DefinitionList => {
                    if let Some(Frame::Definitions(items)) = b.stack.pop() {
                        b.push_block(Block::Definitions(items));
                    }
                }
                TagEnd::FootnoteDefinition => {
                    if let Some(Frame::Footnote(label, blocks)) = b.stack.pop() {
                        let order = b.footnotes.len();
                        b.footnotes
                            .insert(label, (order, ListItem { task: None, blocks }));
                    }
                }
                TagEnd::Item | TagEnd::DefinitionListDefinition => {
                    if let Some(Frame::Item(task, mut blocks, inlines)) = b.stack.pop() {
                        if !inlines.is_empty() {
                            let inlines = if linkify_files {
                                linkify(inlines, workspace_root)
                            } else {
                                inlines
                            };
                            blocks.push(Block::Paragraph(inlines));
                        }
                        match b.stack.last_mut() {
                            Some(Frame::List(_, items)) => items.push(ListItem { task, blocks }),
                            Some(Frame::Definitions(items)) => {
                                items.push(Definition::Detail(blocks))
                            }
                            _ => {}
                        }
                    }
                }
                TagEnd::TableHead | TagEnd::TableRow => {
                    if let Some(Frame::Row(cells)) = b.stack.pop()
                        && let Some(Frame::Table(_, rows)) = b.stack.last_mut()
                    {
                        rows.push(cells);
                    }
                }
                TagEnd::TableCell | TagEnd::DefinitionListTitle => {
                    if let Some(Frame::Cell(inlines)) = b.stack.pop() {
                        let inlines = if linkify_files {
                            linkify(inlines, workspace_root)
                        } else {
                            inlines
                        };
                        match b.stack.as_mut_slice() {
                            [.., Frame::Table(aligns, rows), Frame::Row(cells)] => {
                                let column = cells.len();
                                cells.push(TableCell::new(
                                    column,
                                    rows.is_empty(),
                                    aligns[column],
                                    inlines,
                                ));
                            }
                            [.., Frame::Definitions(items)] => {
                                items.push(Definition::Term(inlines))
                            }
                            _ => {}
                        }
                    }
                }
                TagEnd::Table => {
                    if let Some(Frame::Table(aligns, rows)) = b.stack.pop() {
                        b.push_block(Block::Table {
                            caption: Vec::new(),
                            columns: aligns.len(),
                            head_rows: 1,
                            rows,
                        });
                    }
                }
                TagEnd::Link => {
                    if let Some((href, kind, children)) = b.links.pop() {
                        let mut text = Vec::new();
                        for child in children {
                            if let Inline::Image { url, alt, size, .. } = child {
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
                                    size,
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
                    if let Some((url, alt, size)) = b.image.take() {
                        b.push_inline(Inline::Image {
                            url: url.into(),
                            alt,
                            size,
                            link: None,
                        });
                    }
                }
                _ => {}
            },
            Event::Text(text)
                if matches!(b.stack.last(), Some(Frame::Code(..)))
                    || (!in_url
                        && !text.contains(':')
                        && !text.contains("www.")
                        && delimiters.peek().is_none()) =>
            {
                b.text(&text)
            }
            Event::Text(text) => {
                let mut cursor = 0;
                let mut file_ranges = None;
                for (at, token) in super::parser::tokens(normalized, offset, &text, &mut in_url) {
                    let position = offset + at;
                    let replacement = if !token.starts_with(':') {
                        while delimiters.next_if(|&at| at < position).is_some() {}
                        if delimiters.next_if_eq(&position).is_none() {
                            continue;
                        }
                        None
                    } else {
                        let Some(emoji) = super::parser::emoji(&token[1..token.len() - 1]) else {
                            continue;
                        };
                        let before = &normalized[..position];
                        let after = &normalized[position + token.len()..];
                        if !super::parser::shortcode_boundary(before, after) {
                            continue;
                        }
                        // A colon may be part of a file location, including
                        // a range or column suffix. Never rewrite the target.
                        let ranges = file_ranges.get_or_insert_with(|| linkify_ranges(&text));
                        let next = ranges.partition_point(|&(_, end)| end <= at);
                        if ranges
                            .get(next)
                            .is_some_and(|&(start, _)| start < at + token.len())
                        {
                            continue;
                        }
                        Some(emoji)
                    };
                    if cursor < at {
                        b.text(&text[cursor..at]);
                    }
                    if let Some(emoji) = replacement {
                        b.text(emoji);
                    } else {
                        depth.toggle(token);
                        b.style = depth.style();
                    }
                    cursor = at + token.len();
                }
                if cursor < text.len() {
                    b.text(&text[cursor..]);
                }
            }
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
            Event::InlineHtml(html) if depth.html(&html) => {}
            Event::Html(html) | Event::InlineHtml(html) => b.text(&html),
            Event::FootnoteReference(label) => {
                let next = b.numbers.len() + 1;
                let number = *b.numbers.entry(footnote_key(&label)).or_insert(next);
                b.push_inline(Inline::FootnoteRef {
                    label: label.to_string(),
                    number,
                });
            }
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
            Event::InlineMath(math) => b.push_inline(Inline::Code {
                text: math.into_string(),
                style: Style {
                    math: Some(Math::Inline),
                    ..b.style
                },
            }),
            Event::DisplayMath(math) => {
                // A display expression is an inline event, even on its own line.
                // Split prose around it, but don't escape a cell, link or heading.
                if b.links.is_empty()
                    && b.image.is_none()
                    && matches!(b.stack.last(), Some(Frame::Paragraph(_) | Frame::Item(..)))
                    && !matches!(
                        b.stack.as_slice(),
                        [
                            ..,
                            Frame::Html(HtmlTag::Cell { .. }, _),
                            Frame::Paragraph(_)
                        ]
                    )
                {
                    // The block gap replaces its adjacent line breaks.
                    if let Some(line) = b.current_inlines()
                        && matches!(line.last(), Some(Inline::Break))
                    {
                        line.pop();
                    }
                    after_display = true;
                    let paragraph = matches!(b.stack.last(), Some(Frame::Paragraph(_)));
                    if paragraph {
                        b.close_paragraph();
                    }
                    b.push_block(Block::DisplayMath(DisplayMath::new(
                        &normalized[offset..],
                        &math,
                    )));
                    if paragraph {
                        b.stack.push(Frame::Paragraph(Vec::new()));
                    }
                } else {
                    b.push_inline(Inline::Code {
                        text: math.into_string(),
                        style: Style {
                            math: Some(Math::Display),
                            ..b.style
                        },
                    });
                }
            }
        }
    }
    if boundaries.next().is_some() {
        // A Markdown construct swallowed a delimiter: don't substitute the
        // synthetic rules for authored text.
        return None;
    }
    // Close only unfinished HTML; keep earlier completed directives.
    b.finish_html()?;
    if b.stack.len() != 1 {
        return None;
    }
    match b.stack.pop() {
        Some(Frame::Root(mut blocks)) => {
            if !b.footnotes.is_empty() {
                let mut notes: Vec<_> = b
                    .footnotes
                    .into_iter()
                    .map(|(label, (order, item))| {
                        let number = b.numbers.get(&label).copied().unwrap_or(usize::MAX);
                        (number, order, item)
                    })
                    .collect();
                notes.sort_unstable_by_key(|&(number, order, _)| (number, order));
                blocks.push(Block::Footnotes(
                    notes.into_iter().map(|(_, _, item)| item).collect(),
                ));
            }
            Some(blocks)
        }
        _ => Some(Vec::new()),
    }
}

// ---- streaming (chat_markdown.dart markdownStableSplit) ----

/// A stable block boundary with a nonempty tail for the synchronous renderer.
pub fn markdown_stable_split(source: &str) -> Option<usize> {
    let split = stream::scan(source)?.stable;
    (!source[..split].trim().is_empty() && !source[split..].trim().is_empty()).then_some(split)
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
            Block::Paragraph(inlines)
            | Block::Aligned(_, inlines)
            | Block::Heading { inlines, .. } => out.push(inline_text(inlines)),
            Block::Definitions(items) => {
                for item in items {
                    match item {
                        Definition::Term(text) => out.push(inline_text(text)),
                        Definition::Detail(blocks) => text_blocks(blocks, out),
                    }
                }
            }
            Block::List { items, .. } | Block::Footnotes(items) => {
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
            Block::DisplayMath(math) => out.push(math.body().to_owned()),
            Block::Table { caption, rows, .. } => {
                if !caption.is_empty() {
                    out.push(inline_text(caption));
                }
                for cell in rows.iter().flatten() {
                    out.push(inline_text(&cell.inlines));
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
            Inline::FootnoteRef { number, .. } => out.push_str(&number.to_string()),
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

    #[test]
    fn notes_follow_first_reference_then_unused_definitions_and_leave_missing_text() {
        let source = "A[^b] B[^a] C[^B] absent[^missing]\n\n[^a]: Alpha\n\n[^unused]: Extra\n\n[^b]: **Beta**\n\n[^last]: Last";
        let blocks = parse(source, None, false);
        let [Block::Paragraph(text), Block::Footnotes(notes)] = blocks.as_slice() else {
            panic!("{blocks:?}");
        };
        assert_eq!(inline_text(text), "A1 B2 C1 absent[^missing]");
        assert_eq!(notes.len(), 4);
        let mut find = Vec::new();
        text_blocks(&blocks[1..], &mut find);
        assert_eq!(find, ["Beta", "Alpha", "Extra", "Last"]);
        assert!(
            matches!(notes[0].blocks.as_slice(), [Block::Paragraph(items)]
            if styled_text(items, true, false) == "Beta")
        );
    }

    #[test]
    fn line_leading_emoji_and_literal_directives_are_not_definitions() {
        let blocks = parse(
            "intro\n:rocket: go\n:::unknown\nbody\n:::\n\nTerm\n: detail",
            None,
            false,
        );
        assert!(
            matches!(blocks.as_slice(), [Block::Paragraph(p), Block::Definitions(_)]
            if inline_text(p) == "intro\n🚀 go\n:::unknown\nbody\n:::"),
            "{blocks:?}"
        );
    }

    #[test]
    fn definition_lists_keep_multiple_details_and_nested_blocks() {
        let source = "Term *one*\n: first\n: second\n\n    - nested\n\nTerm two\n: third";
        let blocks = parse(source, None, true);
        let [Block::Definitions(items)] = blocks.as_slice() else {
            panic!("{blocks:?}")
        };
        let [
            Definition::Term(term),
            Definition::Detail(first),
            Definition::Detail(second),
            Definition::Term(next),
            Definition::Detail(last),
        ] = items.as_slice()
        else {
            panic!("{items:?}")
        };
        assert_eq!(styled_text(term, false, true), "one");
        assert_eq!(inline_text(next), "Term two");
        assert!(matches!(first.as_slice(), [Block::Paragraph(p)] if inline_text(p) == "first"));
        assert!(
            matches!(second.as_slice(), [Block::Paragraph(p), Block::List { .. }] if inline_text(p) == "second")
        );
        assert!(matches!(last.as_slice(), [Block::Paragraph(p)] if inline_text(p) == "third"));
    }

    #[test]
    fn heading_attributes_are_not_visible_and_display_math_splits_prose() {
        let blocks = parse(
            "### A *title* {#key .class}\n\nbefore $$x < y$$ after",
            None,
            false,
        );
        assert!(
            matches!(blocks.as_slice(), [Block::Heading { level: 3, inlines },
            Block::Paragraph(before), Block::DisplayMath(math), Block::Paragraph(after)]
            if inline_text(inlines) == "A title" && inline_text(before) == "before "
                && math.body() == "x < y" && inline_text(after) == " after"),
            "{blocks:?}"
        );
    }

    #[test]
    fn display_math_removes_just_the_delimiter_lines() {
        // Blank lines separate CommonMark paragraphs; exercise the body
        // transformation independently for that case.
        let padded = DisplayMath::new("$$\n\nx\n\n$$", "\n\nx\n\n");
        assert_eq!(padded.body(), "\nx\n");
        assert_eq!(&*padded.source, "$$\n\nx\n\n$$");
        for (source, visible) in [
            ("$$\nx\n$$", "x"),
            ("$$\nx\ny\n$$", "x\ny"),
            ("$$ x $$", " x "),
        ] {
            let blocks = parse(source, None, false);
            assert!(
                matches!(blocks.as_slice(), [Block::DisplayMath(math)] if math.body() == visible && &*math.source == source),
                "{blocks:?}"
            );
        }
    }

    #[test]
    fn pending_html_keeps_completed_directives_and_the_live_tail() {
        for tail in ["<div>live", "<ul><li>live", "<table><tr><td>live"] {
            let blocks = parse(&format!(":::tip\nfinished\n:::\n\n{tail}"), None, false);
            assert!(
                matches!(
                    blocks.first(),
                    Some(Block::Section {
                        kind: Section::Alert(AlertKind::Tip),
                        ..
                    })
                ),
                "{blocks:?}"
            );
            let mut text = Vec::new();
            text_blocks(&blocks, &mut text);
            assert_eq!(text, ["finished", "live"]);
        }
    }

    #[test]
    fn html_table_keeps_caption_and_cell_punctuation_and_bounds_each_row_group() {
        let source = "<table><caption><b>Entries</b></caption><thead><tr><th rowspan='4'># Tag</th></tr></thead>\n<tbody><tr><td rowspan='3'>---</td></tr><tr></tr></tbody><tbody><tr><td rowspan='2'>1. item</td></tr></tbody><tfoot><tr><td>- end</td></tr></tfoot></table>";
        let blocks = parse(source, None, false);
        let [
            Block::Table {
                caption,
                columns: 1,
                rows,
                head_rows: 1,
            },
        ] = blocks.as_slice()
        else {
            panic!("{blocks:?}")
        };
        assert_eq!(styled_text(caption, true, false), "Entries");
        assert_eq!(
            rows.iter()
                .flatten()
                .map(|c| (c.column, c.rowspan))
                .collect::<Vec<_>>(),
            [(0, 1), (0, 2), (0, 1), (0, 1)]
        );
        let mut text = Vec::new();
        text_blocks(&blocks, &mut text);
        assert_eq!(text, ["Entries", "# Tag", "---", "1. item", "- end"]);
    }

    #[test]
    fn footnote_image_is_not_protected_as_a_link_definition() {
        let blocks = parse(
            "A[^n]\n\n[^n]: <img src='image.png' alt='footnote' width='32'>",
            None,
            false,
        );
        let Some(Block::Footnotes(notes)) = blocks.last() else {
            panic!("{blocks:?}")
        };
        assert!(
            matches!(notes[0].blocks.as_slice(), [Block::Paragraph(items)] if matches!(items.as_slice(), [Inline::Image { alt, size, .. }] if alt == "footnote" && size.width == Some(crate::common::rich_copy::ImageLength::Pixels(32)))),
            "{blocks:?}"
        );
    }

    #[test]
    fn html_table_places_merged_cells_across_headers_and_ragged_rows() {
        let blocks = parse(
            r#"<table>
<thead><tr><th rowspan="2">Phase</th><th colspan="2">Deliverables</th></tr>
<tr><th>Document</th><th>Verification</th></tr></thead>
<tbody><tr><td rowspan="99">Delivery</td><td align="right"><b>Guide</b></td><td>Steps</td></tr>
<tr><td>Example<br>files</td></tr></tbody></table>"#,
            None,
            false,
        );
        let [
            Block::Table {
                columns: 3,
                head_rows: 2,
                rows,
                ..
            },
        ] = blocks.as_slice()
        else {
            panic!("{blocks:?}")
        };
        assert_eq!(rows[0][0].rowspan, 2);
        assert_eq!(rows[0][1].colspan, 2);
        assert_eq!(rows[1][0].column, 1);
        assert_eq!(rows[1][1].column, 2);
        assert_eq!(rows[2][0].rowspan, 2);
        assert_eq!(rows[2][1].align, Alignment::Right);
        assert_eq!(styled_text(&rows[2][1].inlines, true, false), "Guide");
        assert_eq!(rows[3][0].column, 1);
        assert_eq!(inline_text(&rows[3][0].inlines), "Example\nfiles");
    }

    #[test]
    fn html_lists_images_quotes_and_literal_pre_keep_their_structure() {
        use crate::common::rich_copy::ImageLength::Pixels;
        let source = r#"<div><h4>Heading</h4><ol start="3"><li>One<ul><li>nested</li></ul></li><li>Two</li></ol>
<p align="center"><a href="guide.md"><img src="logo.png" alt="Logo" width="96" height="64px"></a></p>
<hr><blockquote>Quote</blockquote><pre><code>a &lt; b
  **literal**</code></pre></div>"#;
        let blocks = parse(source, None, true);
        let [
            Block::Heading { level: 4, .. },
            Block::List {
                start: Some(3),
                items,
            },
            Block::Aligned(Alignment::Center, image),
            Block::Rule,
            Block::Quote(quote),
            Block::Code { text, .. },
        ] = blocks.as_slice()
        else {
            panic!("{blocks:?}")
        };
        assert_eq!(items.len(), 2);
        assert!(matches!(
            items[0].blocks.as_slice(),
            [Block::Paragraph(_), Block::List { start: None, .. }]
        ));
        assert!(
            matches!(image.as_slice(), [Inline::Image { url, alt, size, link: Some((href, _)) }]
            if &**url == "logo.png" && alt == "Logo" && href == "guide.md" && size.width == Some(Pixels(96)) && size.height == Some(Pixels(64)))
        );
        assert!(matches!(quote.as_slice(), [Block::Paragraph(p)] if inline_text(p) == "Quote"));
        assert_eq!(text, "a < b\n  **literal**");
    }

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
    fn markers_wrap_nested_styles_but_not_escapes_code_or_line_breaks() {
        let items = paragraph("前==**重要** `code`==後 ==simple==");
        assert_eq!(inline_text(&items), "前重要 code後 simple");
        assert!(matches!(&items[1], Inline::Text { style, .. } if style.highlight && style.bold));
        assert!(matches!(&items[3], Inline::Code { style, .. } if style.highlight));
        assert!(matches!(items.last(), Some(Inline::Text { style, .. }) if style.highlight));
        let link = paragraph("==[link](https://example.org)==:rocket:");
        assert_eq!(inline_text(&link), "link🚀");
        assert!(matches!(&link[0], Inline::Link { children, .. }
            if matches!(&children[0], Inline::Text { style, .. } if style.highlight)));
        for (source, expected) in [
            (r"\==literal==", "==literal=="),
            (r"==literal\==", "==literal=="),
            ("`==literal==`", "==literal=="),
            ("==one\ntwo==", "==one\ntwo=="),
            ("== ==", "== =="),
        ] {
            assert_eq!(inline_text(&paragraph(source)), expected);
        }
    }

    #[test]
    fn scripts_strike_and_math_preserve_their_distinct_meanings() {
        let items = paragraph(r"H~2~O x^2^ ~~old~~ $x^2 + :bug: == y$");
        assert_eq!(inline_text(&items), "H2O x2 old x^2 + :bug: == y");
        assert!(
            matches!(&items[1], Inline::Text { style, .. } if style.subscript && !style.strike)
        );
        assert!(matches!(&items[3], Inline::Text { style, .. } if style.superscript));
        assert!(
            matches!(&items[5], Inline::Text { style, .. } if style.strike && !style.subscript)
        );
        assert!(
            matches!(items.last(), Some(Inline::Code { style, .. }) if style.math == Some(Math::Inline))
        );
        assert_eq!(inline_text(&paragraph(r"\~2\~ \^2\^ \$x\$")), "~2~ ^2^ $x$");
        assert_eq!(
            inline_text(&paragraph("&#94;raw&#94; &#126;raw&#126;")),
            "^raw^ ~raw~"
        );
        let nested = paragraph("前==水H~**2**~O==後と値x^2^次");
        assert_eq!(inline_text(&nested), "前水H2O後と値x2次");
        assert!(
            nested
                .iter()
                .any(|item| matches!(item, Inline::Text { style, text }
            if text == "2" && style.subscript && style.bold && style.highlight))
        );
        assert!(
            nested
                .iter()
                .any(|item| matches!(item, Inline::Text { style, text }
            if text == "2" && style.superscript && !style.highlight))
        );
    }

    #[test]
    fn shortcode_expansion_preserves_urls_literals_and_unknown_names() {
        let items = paragraph(
            r":+1::smile: :white_check_mark: :unknown: `:bug:` \:rocket: https://example.com/:fire:/x [**:heart:**](https://e.org/:star:)",
        );
        assert_eq!(
            inline_text(&items),
            "👍😄 ✅ :unknown: :bug: :rocket: https://example.com/:fire:/x ❤️"
        );
        assert!(
            matches!(items.last(), Some(Inline::Link { href, children, .. })
            if href == "https://e.org/:star:" && matches!(&children[0], Inline::Text { style, .. } if style.bold))
        );
        let urls = "www.example.org/:rocket:/a ftp://example.org/:bug:/b";
        assert_eq!(inline_text(&paragraph(urls)), urls);
        assert_eq!(
            inline_text(&paragraph("https://e.org/a_b?x=1&amp;y=:bug: :ok_hand:")),
            "https://e.org/a_b?x=1&y=:bug: 👌"
        );
    }

    #[test]
    fn shortcodes_respect_file_locations_numeric_ranges_and_words() {
        let source =
            "src/main.rs:100:5 12:100:42 12::100::5 foo:smile: :star:bar :100: :smile::bug:";
        let blocks = parse(source, None, true);
        let [Block::Paragraph(items)] = blocks.as_slice() else {
            panic!("{blocks:?}")
        };
        assert_eq!(
            inline_text(items),
            "src/main.rs:100:5 12:100:42 12::100::5 foo:smile: :star:bar 💯 😄🐛"
        );
        assert!(matches!(&items[0], Inline::Link { href, .. } if href == "src/main.rs:100:5"));
    }

    #[test]
    fn home_paths_are_not_subscripts() {
        let text = "~/src/a.rs:5 and ~/src/b.rs:7 and ~ at home ~";
        assert_eq!(inline_text(&paragraph(text)), text);
    }

    #[test]
    fn gfm_strikes_and_intraword_scripts_have_distinct_delimiters() {
        let items = paragraph("~2~ leading H~2~O ~~x^2^~~");
        assert_eq!(inline_text(&items), "2 leading H2O x2");
        assert!(
            matches!(&items[0], Inline::Text { style, .. } if style.strike && !style.subscript)
        );
        assert!(
            matches!(&items[2], Inline::Text { style, .. } if style.subscript && !style.strike)
        );
        assert!(
            matches!(items.last(), Some(Inline::Text { style, .. }) if style.strike && style.superscript)
        );
        for literal in ["^a\nb^".to_owned(), format!("^{}^", "x".repeat(81))] {
            assert_eq!(inline_text(&paragraph(&literal)), literal);
        }
    }

    #[test]
    fn style_only_lines_keep_inline_content_and_breaks() {
        let items = paragraph("<mark>\nimportant\n**second**\n</mark>");
        assert_eq!(inline_text(&items).trim(), "important\nsecond");
        assert!(items.iter().any(|item| matches!(item, Inline::Text { text, style } if text == "second" && style.highlight && style.bold)));
    }

    #[test]
    fn html_closers_cannot_end_markdown_and_inner_scripts_override_outer() {
        let items = paragraph("~~first </del>second~~");
        assert!(
            matches!(&items[..], [Inline::Text { text, style }] if text == "first second" && style.strike)
        );
        let items = paragraph("<sup>a<sub>b</sub>c</sup>");
        for (item, raised) in items.iter().zip([true, false, true]) {
            assert!(
                matches!(item, Inline::Text { style, .. } if style.superscript == raised && style.subscript != raised)
            );
        }
        assert_eq!(inline_text(&items), "abc");
    }

    #[test]
    fn note_keys_fold_unicode_and_only_keep_the_first_definition() {
        let blocks = parse(
            "A[^STRASSE] B[^straße] C[^z]\n\n[^extra]: unused\n\n[^Straße]: first\n\n[^STRASSE]: duplicate\n\n[^Z]: last",
            None,
            false,
        );
        let mut text = Vec::new();
        text_blocks(&blocks, &mut text);
        assert_eq!(text, ["A1 B1 C2", "first", "last", "unused"]);
    }

    #[test]
    fn repeated_footnotes_are_numbered_by_first_use() {
        let blocks = parse("A[^z] B[^a] C[^z]\n\n[^a]: first\n[^z]: last", None, false);
        let Block::Paragraph(items) = &blocks[0] else {
            panic!("paragraph");
        };
        assert_eq!(inline_text(items), "A1 B2 C1");
        assert!(matches!(&items[1], Inline::FootnoteRef { label, number: 1 } if label == "z"));
        assert!(matches!(&items[3], Inline::FootnoteRef { label, number: 2 } if label == "a"));
    }

    #[test]
    fn html_styles_nest_without_leaking_to_later_text() {
        let items = paragraph("<U class='x'>前<ins>**中**</ins>後</U>end <kbd>Ctrl</kbd>");
        assert!(matches!(&items[1], Inline::Text { style, .. } if style.underline && style.bold));
        assert!(matches!(&items[2], Inline::Text { style, .. } if style.underline));
        assert!(matches!(&items[3], Inline::Text { style, .. } if !style.underline));
        assert!(matches!(&items[4], Inline::Text { style, .. } if style.kbd));
    }

    #[test]
    fn table_inline_html_breaks_keep_six_columns_and_two_body_rows() {
        let source = r#"| 순위 | 후보 | 근거 | 효과 | 위험 | 규모 |
|---|---|---|---|---|---|
| 1 | **Git 감시를 보고 있는 프로젝트로 한정**<br>· Git 화면·Git 버튼이 열린 프로젝트만 전체 감시. Git이 추적하는 폴더만 감시<br>· 나머지 프로젝트는 `.git/HEAD`만 감시해 브랜치 이름 유지<br>· 열지 않은 프로젝트는 3분마다 원격 가져오기(`git fetch`) 중단. 열 때 1회 실행 | 감시 59,881개 / 한도 65,536개<br>모든 프로젝트에 3분마다 `git fetch`<br>로그의 99.6%가 감시 경고 | 파일 감시 한도 위험 해소<br>대기 중 CPU·네트워크 감소<br>로그 정상화 | 원격 새 커밋은 Git 화면을 열 때 반영 | 중 |
| 2 | **쓰지 않는 파일 정리** | 90 MB + 31 MB | 디스크 | 낮음 | 소 |"#;
        for linkify_files in [false, true] {
            let blocks = parse(source, None, linkify_files);
            let [
                Block::Table {
                    columns,
                    head_rows,
                    rows,
                    ..
                },
            ] = blocks.as_slice()
            else {
                panic!("expected one table, got {blocks:?}");
            };
            assert_eq!((*columns, *head_rows), (6, 1));
            assert_eq!(rows.len(), 3);
            assert!(rows.iter().all(|row| row.len() == 6));
            assert_eq!(inline_text(&rows[0][0].inlines), "순위");
            assert_eq!(inline_text(&rows[0][5].inlines), "규모");
            let candidate = &rows[1][1].inlines;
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
            assert_eq!(inline_text(&rows[2][5].inlines), "소");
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
        let [Block::Table { columns, rows, .. }] = blocks.as_slice() else {
            panic!("expected table, got {blocks:?}");
        };
        assert_eq!(*columns, 3);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.len() == *columns));
        assert_eq!(inline_text(&rows[1][0].inlines), "short\nline");
        assert!(rows[1][1].inlines.is_empty() && rows[1][2].inlines.is_empty());
        assert_eq!(inline_text(&rows[2][2].inlines), "3");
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
            matches!(&inlines[1], Inline::Image { url, alt, link: Some((href, FileLinkSourceType::Markdown)), .. }
            if &**url == "image.png" && alt == "a code line" && href == "guide.md")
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
