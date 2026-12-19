//! Markdown preview of a file (Flutter `FilePanel._markdownPreview`: YAML front matter table
//! over `PsessMarkdown`, links through `_link`, images through `_markdownImage`). Native
//! rendering on pulldown-cmark: headings, paragraphs with bold/italic/strike/code/link spans,
//! lists with task markers, block quotes, fenced code, tables, rules, HTML as source text and
//! images. Text is selectable and copyable; layout is cached per text/width/theme and only
//! visible items draw.

use std::rc::Rc;

use makepad_widgets::makepad_draw::text::layouter::LaidoutText;
use makepad_widgets::makepad_draw::text::selection::Cursor as TextCursor;
use makepad_widgets::text_input::TextEditShortcut;
use makepad_widgets::*;
use pulldown_cmark::{Alignment, CodeBlockKind, Event as MdEvent, Options, Tag, TagEnd};
use serde_json::Value;

use crate::common::rich_copy::{Element, Insert, Marks, Path, Paths, Plain, caret_run};
use crate::features::timeline::canvas::{range_rects, range_rects_visible};
use crate::features::timeline::markdown::parser::{Markdown, StyleDepth};
use crate::theme::{Palette, Typography, with_alpha};

use super::images::metrics::{Changes, Metrics, Resource};
use super::images::{self, ImageSlot, ImageUri};
use super::kit::{Kit, RichFont, RichSpan, laidout_size, rect};

// ---------------------------------------------------------------------------------------------
// Front matter

/// Splits `^\uFEFF?---[ \t]*\r?\n(…)\r?\n---[ \t]*(\r?\n|$)` front matter into display rows
/// and the remaining body. Invalid or non-mapping metadata stays visible as source.
pub fn front_matter(text: &str) -> (Vec<(String, String)>, &str) {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = body.strip_prefix("---") else {
        return (Vec::new(), text);
    };
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = match rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
    {
        Some(rest) => rest,
        None => return (Vec::new(), text),
    };
    // The first `---` line after at least one metadata line closes the block (the regex's lazy
    // group must be followed by a line break and the marker).
    let mut offset = 0;
    let mut closing = None;
    for line in rest.split_inclusive('\n') {
        let stripped = line
            .trim_end_matches(['\n', '\r'])
            .trim_end_matches([' ', '\t']);
        if stripped == "---" && offset > 0 {
            closing = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let Some((yaml_end, body_start)) = closing else {
        return (Vec::new(), text);
    };
    let yaml = rest[..yaml_end].trim_end_matches(['\n', '\r']);
    let Ok(metadata) = serde_yaml::from_str::<serde_yaml::Value>(yaml) else {
        return (Vec::new(), text);
    };
    let serde_yaml::Value::Mapping(map) = metadata else {
        return (Vec::new(), text);
    };
    let rows = map
        .iter()
        .map(|(key, value)| {
            (
                yaml_scalar(key).unwrap_or_else(|| format_yaml(key)),
                format_yaml(value),
            )
        })
        .collect();
    let consumed = text.len() - rest.len() + body_start;
    (rows, &text[consumed.min(text.len())..])
}

fn yaml_scalar(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::Null => Some("null".to_owned()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Tagged(tagged) => yaml_scalar(&tagged.value),
        _ => None,
    }
}

fn format_yaml(value: &serde_yaml::Value) -> String {
    if let Some(scalar) = yaml_scalar(value) {
        return scalar;
    }
    if let serde_yaml::Value::Sequence(items) = value
        && let Some(parts) = items.iter().map(yaml_scalar).collect::<Option<Vec<_>>>()
    {
        return parts.join(", ");
    }
    let json: Value = serde_yaml::from_value(value.clone()).unwrap_or(Value::Null);
    serde_json::to_string_pretty(&json).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Document model

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct InlineStyle {
    bold: bool,
    italic: bool,
    code: bool,
    strike: bool,
    link: Option<usize>,
}

#[derive(Clone, Debug, Default)]
struct Inline {
    text: String,
    spans: Vec<(usize, InlineStyle)>,
    images: Vec<(usize, InlineImage)>,
}

#[derive(Clone, Debug)]
struct InlineImage {
    src: ImageUri,
    alt: String,
    link: Option<usize>,
    /// Resolve relative paths and bind cache keys once per source/route.
    resource: std::cell::OnceCell<Result<Rc<Resource>, Rc<str>>>,
}

impl Inline {
    fn push(&mut self, text: &str, style: InlineStyle) {
        if text.is_empty() {
            return;
        }
        match self.spans.last_mut() {
            Some((len, last)) if *last == style => *len += text.len(),
            _ => self.spans.push((text.len(), style)),
        }
        self.text.push_str(text);
    }

    fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.images.is_empty()
    }
}

#[derive(Clone, Debug)]
struct ListItem {
    task: Option<bool>,
    blocks: Vec<Block>,
}

#[derive(Clone, Debug)]
enum Block {
    Paragraph(Inline),
    Heading(u8, Inline),
    Code {
        lang: String,
        text: String,
    },
    Quote(Vec<Block>),
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    Rule,
    Table {
        aligns: Vec<Alignment>,
        head: Vec<Inline>,
        rows: Vec<Vec<Inline>>,
    },
    Html(String),
}

enum Frame {
    Blocks(Vec<Block>),
    Quote(Vec<Block>),
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    Item {
        task: Option<bool>,
        blocks: Vec<Block>,
    },
    Table {
        aligns: Vec<Alignment>,
        head: Vec<Inline>,
        rows: Vec<Vec<Inline>>,
        row: Vec<Inline>,
        in_head: bool,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum InlineKind {
    Paragraph,
    Heading(u8),
    Cell,
}

struct Builder {
    frames: Vec<Frame>,
    inline: Option<(InlineKind, Inline)>,
    style: InlineStyle,
    links: Vec<String>,
    code: Option<(String, String)>,
    image: Option<(String, String)>,
    html: Option<String>,
}

impl Builder {
    fn push_block(&mut self, block: Block) {
        match self.frames.last_mut() {
            Some(Frame::Blocks(blocks) | Frame::Quote(blocks) | Frame::Item { blocks, .. }) => {
                blocks.push(block)
            }
            _ => {
                if let Some(Frame::Blocks(blocks)) = self.frames.first_mut() {
                    blocks.push(block);
                }
            }
        }
    }

    fn inline(&mut self) -> &mut Inline {
        if self.inline.is_none() {
            self.inline = Some((InlineKind::Paragraph, Inline::default()));
        }
        &mut self.inline.as_mut().unwrap().1
    }

    fn flush_inline(&mut self) {
        if let Some((kind, inline)) = self.inline.take() {
            match kind {
                InlineKind::Paragraph if !inline.is_empty() => {
                    self.push_block(Block::Paragraph(inline))
                }
                InlineKind::Heading(level) => self.push_block(Block::Heading(level, inline)),
                InlineKind::Cell => {
                    if let Some(Frame::Table { row, .. }) = self.frames.last_mut() {
                        row.push(inline);
                    }
                }
                _ => {}
            }
        }
    }

    fn text(&mut self, text: &str) {
        if let Some((_, code)) = self.code.as_mut() {
            code.push_str(text);
            return;
        }
        if let Some((_, alt)) = self.image.as_mut() {
            alt.push_str(text);
            return;
        }
        if let Some(html) = self.html.as_mut() {
            html.push_str(text);
            return;
        }
        let style = self.style;
        self.inline().push(text, style);
    }
}

fn parse(body: &str) -> (Vec<Block>, Vec<String>) {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    let mut b = Builder {
        frames: vec![Frame::Blocks(Vec::new())],
        inline: None,
        style: InlineStyle::default(),
        links: Vec::new(),
        code: None,
        image: None,
        html: None,
    };
    let markdown = Markdown::new(body, options);
    let mut depth = StyleDepth::default();
    for event in markdown.events() {
        match &event {
            MdEvent::Start(tag) => depth.start(tag),
            MdEvent::End(tag) => depth.end(*tag),
            _ => {}
        }
        (b.style.bold, b.style.italic, b.style.strike) = depth.flags();
        match event {
            MdEvent::Start(tag) => match tag {
                Tag::Paragraph => {
                    b.flush_inline();
                    b.inline = Some((InlineKind::Paragraph, Inline::default()));
                }
                Tag::Heading { level, .. } => {
                    b.flush_inline();
                    b.inline = Some((InlineKind::Heading(level as u8), Inline::default()));
                }
                Tag::BlockQuote(_) => {
                    b.flush_inline();
                    b.frames.push(Frame::Quote(Vec::new()));
                }
                Tag::CodeBlock(kind) => {
                    b.flush_inline();
                    let lang = match kind {
                        CodeBlockKind::Fenced(info) => info.into_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    b.code = Some((lang, String::new()));
                }
                Tag::HtmlBlock => {
                    b.flush_inline();
                    b.html = Some(String::new());
                }
                Tag::List(start) => {
                    b.flush_inline();
                    b.frames.push(Frame::List {
                        ordered: start.is_some(),
                        start: start.unwrap_or(1),
                        items: Vec::new(),
                    });
                }
                Tag::Item => {
                    b.flush_inline();
                    b.frames.push(Frame::Item {
                        task: None,
                        blocks: Vec::new(),
                    });
                }
                Tag::Table(aligns) => {
                    b.flush_inline();
                    b.frames.push(Frame::Table {
                        aligns,
                        head: Vec::new(),
                        rows: Vec::new(),
                        row: Vec::new(),
                        in_head: false,
                    });
                }
                Tag::TableHead => {
                    if let Some(Frame::Table { in_head, row, .. }) = b.frames.last_mut() {
                        *in_head = true;
                        row.clear();
                    }
                }
                Tag::TableRow => {
                    if let Some(Frame::Table { row, .. }) = b.frames.last_mut() {
                        row.clear();
                    }
                }
                Tag::TableCell => b.inline = Some((InlineKind::Cell, Inline::default())),
                Tag::Link { dest_url, .. } => {
                    b.links.push(dest_url.to_string());
                    b.style.link = Some(b.links.len() - 1);
                }
                Tag::Image { dest_url, .. } => {
                    b.image = Some((dest_url.to_string(), String::new()));
                }
                _ => {}
            },
            MdEvent::End(tag) => match tag {
                TagEnd::Paragraph => b.flush_inline(),
                TagEnd::Heading(_) => b.flush_inline(),
                TagEnd::BlockQuote(_) => {
                    b.flush_inline();
                    if let Some(Frame::Quote(blocks)) = b.frames.pop() {
                        b.push_block(Block::Quote(blocks));
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some((lang, mut code)) = b.code.take() {
                        // Only the fence's final newline is structural; blank
                        // lines inside the code remain selectable and copyable.
                        if code.ends_with('\n') {
                            code.pop();
                        }
                        b.push_block(Block::Code { lang, text: code });
                    }
                }
                TagEnd::HtmlBlock => {
                    if let Some(html) = b.html.take() {
                        b.push_block(Block::Html(html.trim_end_matches('\n').to_owned()));
                    }
                }
                TagEnd::Item => {
                    b.flush_inline();
                    if let Some(Frame::Item { task, blocks }) = b.frames.pop()
                        && let Some(Frame::List { items, .. }) = b.frames.last_mut()
                    {
                        items.push(ListItem { task, blocks });
                    }
                }
                TagEnd::List(_) => {
                    b.flush_inline();
                    if let Some(Frame::List {
                        ordered,
                        start,
                        items,
                    }) = b.frames.pop()
                    {
                        b.push_block(Block::List {
                            ordered,
                            start,
                            items,
                        });
                    }
                }
                TagEnd::TableCell => b.flush_inline(),
                TagEnd::TableHead => {
                    if let Some(Frame::Table {
                        head, row, in_head, ..
                    }) = b.frames.last_mut()
                    {
                        *head = std::mem::take(row);
                        *in_head = false;
                    }
                }
                TagEnd::TableRow => {
                    if let Some(Frame::Table { rows, row, .. }) = b.frames.last_mut() {
                        rows.push(std::mem::take(row));
                    }
                }
                TagEnd::Table => {
                    if let Some(Frame::Table {
                        aligns, head, rows, ..
                    }) = b.frames.pop()
                    {
                        b.push_block(Block::Table { aligns, head, rows });
                    }
                }
                TagEnd::Link => b.style.link = None,
                TagEnd::Image => {
                    if let Some((src, alt)) = b.image.take() {
                        let link = b.style.link;
                        let inline = b.inline();
                        inline.images.push((
                            inline.text.len(),
                            InlineImage {
                                src: src.into(),
                                alt,
                                link,
                                resource: Default::default(),
                            },
                        ));
                    }
                }
                _ => {}
            },
            MdEvent::Text(text) => b.text(&text),
            MdEvent::Code(text) => {
                if b.image.is_some() {
                    b.text(&text);
                } else {
                    let mut style = b.style;
                    style.code = true;
                    b.inline().push(&text, style);
                }
            }
            MdEvent::InlineHtml(html) | MdEvent::Html(html) => {
                if b.html.is_some() || b.image.is_some() {
                    b.text(&html);
                } else {
                    let mut style = b.style;
                    style.code = true;
                    b.inline().push(&html, style);
                }
            }
            MdEvent::SoftBreak => b.text(" "),
            MdEvent::HardBreak => b.text("\n"),
            MdEvent::Rule => {
                b.flush_inline();
                b.push_block(Block::Rule);
            }
            MdEvent::TaskListMarker(checked) => {
                if let Some(Frame::Item { task, .. }) = b.frames.last_mut() {
                    *task = Some(checked);
                }
            }
            MdEvent::FootnoteReference(name) => b.text(&format!("[{name}]")),
            _ => {}
        }
    }
    b.flush_inline();
    while b.frames.len() > 1 {
        match b.frames.pop() {
            Some(Frame::Quote(blocks)) => b.push_block(Block::Quote(blocks)),
            Some(Frame::List {
                ordered,
                start,
                items,
            }) => b.push_block(Block::List {
                ordered,
                start,
                items,
            }),
            Some(Frame::Item { task, blocks }) => {
                if let Some(Frame::List { items, .. }) = b.frames.last_mut() {
                    items.push(ListItem { task, blocks });
                }
            }
            _ => {}
        }
    }
    let blocks = match b.frames.pop() {
        Some(Frame::Blocks(blocks)) => blocks,
        _ => Vec::new(),
    };
    (blocks, b.links)
}

// ---------------------------------------------------------------------------------------------
// Layout

/// A laid-out selectable text run.
struct Run {
    laid: Rc<LaidoutText>,
    pos: DVec2,
    path: Path,
    /// Non-default styles, clipped to this run when images split a paragraph.
    styles: Vec<(usize, usize, InlineStyle)>,
}

enum Item {
    Fill {
        rect: Rect,
        color: Vec4,
        radius: f64,
    },
    Border {
        rect: Rect,
        color: Vec4,
        radius: f64,
    },
    Text(usize),
    Image {
        rect: Rect,
        key: ImageUri,
        slot: Rc<str>,
        link: Option<String>,
    },
}

/// Starts are sorted for binary search, but paint order is independent of position:
/// e.g. a table outline is emitted after its last row and starts above its first row.
#[derive(Default)]
struct PaintIndex {
    starts: Vec<(f64, usize)>,
    max_ends: Vec<f64>,
    visible: Vec<usize>,
    #[cfg(test)]
    probes: usize,
}

impl PaintIndex {
    fn rebuild(&mut self, items: &[(f64, f64, Item)]) {
        self.starts.clear();
        self.starts
            .extend(items.iter().enumerate().map(|(i, &(y, _, _))| (y, i)));
        self.starts.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let leaves = items.len().next_power_of_two();
        self.max_ends.clear();
        self.max_ends.resize(leaves * 2, f64::NEG_INFINITY);
        for (offset, &(_, index)) in self.starts.iter().enumerate() {
            let (y, height, _) = items[index];
            self.max_ends[leaves + offset] = y + height;
        }
        for i in (1..leaves).rev() {
            self.max_ends[i] = self.max_ends[i * 2].max(self.max_ends[i * 2 + 1]);
        }
    }

    fn visible(&mut self, top: f64, bottom: f64) -> &[usize] {
        self.visible.clear();
        #[cfg(test)]
        {
            self.probes = 0;
        }
        let limit = self.starts.partition_point(|&(y, _)| {
            #[cfg(test)]
            {
                self.probes += 1;
            }
            y <= bottom
        });
        if limit != 0 {
            self.collect(1, 0, self.max_ends.len() / 2, limit, top);
            self.visible.sort_unstable();
        }
        &self.visible
    }

    fn collect(&mut self, node: usize, lo: usize, hi: usize, limit: usize, top: f64) {
        #[cfg(test)]
        {
            self.probes += 1;
        }
        if lo >= limit || self.max_ends[node] < top {
            return;
        }
        if hi - lo == 1 {
            self.visible.push(self.starts[lo].1);
            return;
        }
        let mid = lo + (hi - lo) / 2;
        self.collect(node * 2, lo, mid, limit, top);
        self.collect(node * 2 + 1, mid, hi, limit, top);
    }
}

type Resolve<'a> = dyn Fn(&ImageUri, &Changes) -> Result<Rc<Resource>, Rc<str>> + 'a;

pub(super) struct ImageResolver<'a> {
    pub resolve: &'a Resolve<'a>,
    pub retry_web: &'a dyn Fn(&str) -> bool,
}

pub struct MarkdownLook {
    pub palette: Palette,
    pub typography: Typography,
    pub compact_width: bool,
}

#[derive(Clone, Debug)]
pub enum PreviewEvent {
    None,
    Link(String),
}

/// Document-order run and UTF-8 byte within its unwrapped source.
type RunPoint = (usize, usize);

pub struct MarkdownPreview {
    source_revision: Option<(u64, u64)>,
    front: Vec<(String, String)>,
    blocks: Vec<Block>,
    links: Vec<String>,
    layout_key: Option<(u64, u64)>,
    runs: Vec<Run>,
    paths: Paths,
    inserts: Vec<Insert<ImageUri>>,
    items: Vec<(f64, f64, Item)>,
    paint_index: PaintIndex,
    #[cfg(test)]
    parses: usize,
    #[cfg(test)]
    layouts: usize,
    height: f64,
    pub scroll_y: f64,
    area: Rect,
    origin: DVec2,
    selection: Option<(RunPoint, RunPoint)>,
    owner: Area,
    selection_invalidated: bool,
    show_actions: bool,
    owns_selection: bool,
    drag: TextSelectionController<RunPoint>,
    thumb_drag: Option<(f64, f64)>,
    touch_scroll: makepad_widgets::scroll_bars::TouchScroll,
    selection_handles: Option<TextSelectionHandles>,
    touch_selection: bool,
    owner_draw_pos: DVec2,
    changes: Changes,
    visible_images: Vec<ImageUri>,
}

impl Default for MarkdownPreview {
    fn default() -> Self {
        MarkdownPreview {
            source_revision: None,
            front: Vec::new(),
            blocks: Vec::new(),
            links: Vec::new(),
            layout_key: None,
            runs: Vec::new(),
            paths: Paths::default(),
            inserts: Vec::new(),
            items: Vec::new(),
            paint_index: PaintIndex::default(),
            #[cfg(test)]
            parses: 0,
            #[cfg(test)]
            layouts: 0,
            height: 0.0,
            scroll_y: 0.0,
            area: Rect::default(),
            origin: DVec2::default(),
            selection: None,
            owner: Area::Empty,
            selection_invalidated: false,
            show_actions: false,
            owns_selection: false,
            drag: TextSelectionController::default(),
            thumb_drag: None,
            touch_scroll: crate::common::widgets::touch_scroll(),
            selection_handles: None,
            touch_selection: false,
            owner_draw_pos: DVec2::default(),
            changes: Changes::default(),
            visible_images: Vec::new(),
        }
    }
}

fn visit_images(blocks: &mut [Block], visit: &mut impl FnMut(&mut InlineImage)) {
    for block in blocks {
        match block {
            Block::Paragraph(inline) | Block::Heading(_, inline) => {
                for (_, image) in &mut inline.images {
                    visit(image);
                }
            }
            Block::Table { head, rows, .. } => {
                for cell in head.iter_mut().chain(rows.iter_mut().flatten()) {
                    for (_, image) in &mut cell.images {
                        visit(image);
                    }
                }
            }
            Block::Quote(children) => visit_images(children, visit),
            Block::List { items, .. } => {
                for item in items {
                    visit_images(&mut item.blocks, visit);
                }
            }
            _ => {}
        }
    }
}

struct Ctx<'a> {
    kit: &'a mut Kit,
    look: &'a MarkdownLook,
    images: &'a ImageResolver<'a>,
    changes: &'a Changes,
    runs: Vec<Run>,
    inserts: Vec<Insert<ImageUri>>,
    path: Paths,
    items: Vec<(f64, f64, Item)>,
    links: &'a [String],
}

impl Ctx<'_> {
    fn base_size(&self) -> f64 {
        self.look.typography.content_font_size
    }

    #[allow(clippy::too_many_arguments)]
    fn rich(
        &mut self,
        cx: &mut Cx,
        inline: &Inline,
        size: f64,
        bold: bool,
        color: Vec4,
        width: f64,
        pos: DVec2,
    ) -> f64 {
        let mut start = 0;
        let mut span_cursor = (0, 0);
        let mut y = pos.y;
        for (offset, image) in &inline.images {
            y += self.rich_text(
                cx,
                inline,
                start..*offset,
                &mut span_cursor,
                size,
                bold,
                color,
                width,
                dvec2(pos.x, y),
            );
            y += self.image(cx, image, width, dvec2(pos.x, y));
            start = *offset;
        }
        y += self.rich_text(
            cx,
            inline,
            start..inline.text.len(),
            &mut span_cursor,
            size,
            bold,
            color,
            width,
            dvec2(pos.x, y),
        );
        y - pos.y
    }

    #[allow(clippy::too_many_arguments)] // independent text layout inputs
    fn rich_text(
        &mut self,
        cx: &mut Cx,
        inline: &Inline,
        range: std::ops::Range<usize>,
        span_cursor: &mut (usize, usize),
        size: f64,
        bold: bool,
        color: Vec4,
        width: f64,
        pos: DVec2,
    ) -> f64 {
        let p = &self.look.palette;
        let code_size = (size - 1.0).max(9.0);
        let mut spans = Vec::new();
        let mut styles = Vec::new();
        let mut code_ranges = Vec::new();
        while let Some((len, style)) = inline.spans.get(span_cursor.0) {
            let span_end = span_cursor.1 + len;
            let start = span_cursor.1.max(range.start);
            let end = span_end.min(range.end);
            if start >= end {
                break;
            }
            let font = if style.code {
                RichFont::Mono
            } else {
                match (bold || style.bold, style.italic) {
                    (true, true) => RichFont::BoldItalic,
                    (true, false) => RichFont::Bold,
                    (false, true) => RichFont::Italic,
                    (false, false) => RichFont::Regular,
                }
            };
            let span_color = if style.link.is_some() {
                p.accent_bright
            } else if style.strike {
                p.muted
            } else {
                color
            };
            spans.push(RichSpan {
                len: end - start,
                font,
                size: if style.code { code_size } else { size },
                color: span_color,
            });
            if *style != InlineStyle::default() {
                styles.push((start - range.start, end - range.start, *style));
            }
            if style.code {
                code_ranges.push((start - range.start, end - range.start));
            }
            if end < span_end {
                break;
            }
            *span_cursor = (span_cursor.0 + 1, span_end);
        }
        if spans.is_empty() {
            return 0.0;
        }
        let laid =
            self.kit
                .layout_rich(cx, &inline.text[range], &spans, Some(width.max(1.0)), 1.15);
        for (a, b) in code_ranges {
            for r in range_rects(&laid, a, b) {
                let fill = rect(
                    pos.x + r.pos.x - 2.0,
                    pos.y + r.pos.y,
                    r.size.x + 4.0,
                    r.size.y,
                );
                self.items.push((
                    fill.pos.y,
                    fill.size.y,
                    Item::Fill {
                        rect: fill,
                        color: p.surface2,
                        radius: 4.0,
                    },
                ));
            }
        }
        self.add_run(laid, pos, styles).y
    }

    fn add_run(
        &mut self,
        laid: Rc<LaidoutText>,
        pos: DVec2,
        styles: Vec<(usize, usize, InlineStyle)>,
    ) -> DVec2 {
        let size = laidout_size(&laid);
        let index = self.runs.len();
        self.runs.push(Run {
            laid,
            pos,
            path: self.path.current(),
            styles,
        });
        self.items.push((pos.y, size.y, Item::Text(index)));
        size
    }

    #[allow(clippy::too_many_arguments)] // independent text layout inputs
    fn plain(
        &mut self,
        cx: &mut Cx,
        text: &str,
        font: RichFont,
        size: f64,
        color: Vec4,
        width: Option<f64>,
        pos: DVec2,
    ) -> DVec2 {
        let spans = [RichSpan {
            len: text.len(),
            font,
            size,
            color,
        }];
        let laid = self
            .kit
            .layout_rich(cx, text, &spans, width.map(|w| w.max(1.0)), 1.15);
        self.add_run(laid, pos, Vec::new())
    }

    fn fill(&mut self, r: Rect, color: Vec4, radius: f64) {
        self.items.push((
            r.pos.y,
            r.size.y,
            Item::Fill {
                rect: r,
                color,
                radius,
            },
        ));
    }

    fn border(&mut self, r: Rect, color: Vec4, radius: f64) {
        self.items.push((
            r.pos.y,
            r.size.y,
            Item::Border {
                rect: r,
                color,
                radius,
            },
        ));
    }

    fn image(&mut self, cx: &mut Cx, image: &InlineImage, width: f64, pos: DVec2) -> f64 {
        let binding = image
            .resource
            .get_or_init(|| (self.images.resolve)(&image.src, self.changes));
        let measured = binding.as_ref().map_err(Rc::clone).and_then(|resource| {
            let (w, h) = match resource.metrics() {
                Metrics::Ready(w, h) => (w, h),
                Metrics::Loading => (16, 16),
                Metrics::Error(_) if (self.images.retry_web)(&image.src) => (16, 16),
                Metrics::Error(error) => return Err(error),
                Metrics::Alt => return Err(image.alt.as_str().into()),
            };
            let scale = (width.max(1.0) / (w as f64).max(1.0)).min(1.0);
            let bounds = rect(pos.x, pos.y, w as f64 * scale, h as f64 * scale);
            Ok((resource.key.clone(), bounds))
        });
        let error = match measured {
            Ok((slot, bounds)) => {
                self.inserts.push(Insert::image(
                    self.runs.len(),
                    &mut self.path,
                    image.src.clone(),
                    &image.alt,
                    image.link.map(|index| self.links[index].as_str()),
                ));
                self.items.push((
                    bounds.pos.y,
                    bounds.size.y,
                    Item::Image {
                        rect: bounds,
                        key: image.src.clone(),
                        slot,
                        link: image.link.and_then(|index| self.links.get(index)).cloned(),
                    },
                ));
                return bounds.size.y;
            }
            Err(error) => error,
        };
        let explicit = images::display_error(&error);
        let fallback = if image.alt.is_empty() {
            &*error
        } else {
            &image.alt
        };
        let label = explicit.as_deref().unwrap_or(fallback);
        let measured = self.plain(
            cx,
            label,
            RichFont::Regular,
            self.base_size(),
            self.look.palette.muted,
            Some(width),
            pos,
        );
        if image.link.is_some()
            && let Some(run) = self.runs.last_mut()
        {
            run.styles.push((
                0,
                label.len(),
                InlineStyle {
                    link: image.link,
                    ..Default::default()
                },
            ));
        }
        measured.y
    }

    /// Lays out `blocks` from `y` at `x` within `width`; returns the new y.
    fn blocks(&mut self, cx: &mut Cx, blocks: &[Block], x: f64, mut y: f64, width: f64) -> f64 {
        let p = self.look.palette;
        let size = self.base_size();
        for (index, block) in blocks.iter().enumerate() {
            if index > 0 {
                y += size * 0.75;
            }
            let element = match block {
                Block::Paragraph(_) => Element::Paragraph,
                Block::Heading(level, _) => Element::Heading(*level),
                Block::Code { lang, .. } => self.path.pre(lang),
                Block::Html(_) => self.path.pre("html"),
                Block::Quote(_) => Element::Quote,
                Block::List { ordered, start, .. } => Element::List(ordered.then_some(*start)),
                Block::Table { .. } => Element::Table,
                Block::Rule => Element::Div,
            };
            self.path.push(element);
            match block {
                Block::Paragraph(inline) => {
                    y += self.rich(cx, inline, size, false, p.foreground, width, dvec2(x, y))
                }
                Block::Heading(level, inline) => {
                    let scale = match level {
                        1 => 1.6,
                        2 => 1.35,
                        3 => 1.17,
                        _ => 1.0,
                    };
                    if index > 0 {
                        y += size * 0.5;
                    }
                    y += self.rich(
                        cx,
                        inline,
                        (size * scale).round(),
                        true,
                        p.foreground,
                        width,
                        dvec2(x, y),
                    );
                    if *level <= 2 {
                        y += 6.0;
                        self.fill(rect(x, y, width, 1.0), p.border, 0.0);
                        y += 1.0;
                    }
                }
                Block::Code { text: code, .. } => {
                    let code_size = self.look.typography.code_font_size;
                    let measured = self.kit.layout_rich(
                        cx,
                        code,
                        &[RichSpan {
                            len: code.len(),
                            font: RichFont::Mono,
                            size: code_size,
                            color: p.foreground,
                        }],
                        Some((width - 24.0).max(1.0)),
                        1.2,
                    );
                    let h = laidout_size(&measured).y + 24.0;
                    self.fill(rect(x, y, width, h), p.surface2, 6.0);
                    self.add_run(measured, dvec2(x + 12.0, y + 12.0), Vec::new());
                    y += h;
                }
                Block::Html(html) => {
                    let code_size = self.look.typography.code_font_size;
                    y += self
                        .plain(
                            cx,
                            html,
                            RichFont::Mono,
                            code_size,
                            p.muted,
                            Some(width),
                            dvec2(x, y),
                        )
                        .y;
                }
                Block::Quote(children) => {
                    let start = y;
                    let end = self.blocks(cx, children, x + 14.0, y, width - 14.0);
                    self.fill(rect(x, start, 3.0, (end - start).max(size)), p.border, 1.5);
                    y = end;
                }
                Block::List {
                    ordered,
                    start,
                    items,
                } => {
                    for (number, item) in items.iter().enumerate() {
                        if number > 0 {
                            y += size * 0.25;
                        }
                        let marker = match item.task {
                            Some(true) => "☑".to_owned(),
                            Some(false) => "☐".to_owned(),
                            None if *ordered => format!("{}.", *start as usize + number),
                            None => "•".to_owned(),
                        };
                        let marker_w = if *ordered { 24.0 } else { 18.0 };
                        self.path.push(Element::Item(
                            item.task,
                            ordered.then_some(*start + number as u64),
                        ));
                        self.plain(
                            cx,
                            &marker,
                            RichFont::Regular,
                            size,
                            p.muted,
                            None,
                            dvec2(x, y),
                        );
                        let end = self.blocks(cx, &item.blocks, x + marker_w, y, width - marker_w);
                        self.path.pop();
                        y = end.max(y + size * 1.15);
                    }
                }
                Block::Rule => {
                    y += size * 0.5;
                    self.inserts.push(Insert::rule(self.runs.len(), &self.path));
                    self.fill(rect(x, y, width, 1.0), p.border, 0.0);
                    y += 1.0 + size * 0.5;
                }
                Block::Table { aligns, head, rows } => {
                    let columns = head
                        .len()
                        .max(rows.iter().map(Vec::len).max().unwrap_or(0))
                        .max(1);
                    let col_w = width / columns as f64;
                    let top = y;
                    self.path.push(Element::Head);
                    for (index, row) in std::iter::once(head).chain(rows).enumerate() {
                        let is_head = index == 0;
                        if index == 1 {
                            self.path.pop();
                            self.path.push(Element::Body);
                        }
                        self.path.push(Element::Row);
                        let mut row_h: f64 = size * 1.15;
                        for (column, cell) in row.iter().enumerate() {
                            self.path.push(Element::Cell(
                                is_head,
                                aligns.get(column).copied().unwrap_or(Alignment::None),
                            ));
                            let first = self.runs.len();
                            let h = self.rich(
                                cx,
                                cell,
                                size,
                                is_head,
                                p.foreground,
                                col_w - 16.0,
                                dvec2(x + column as f64 * col_w + 8.0, y + 6.0),
                            );
                            if first == self.runs.len() {
                                self.runs.push(Run {
                                    laid: Rc::new(LaidoutText::from_rows("".into(), Vec::new())),
                                    pos: dvec2(x + column as f64 * col_w, y),
                                    path: self.path.current(),
                                    styles: Vec::new(),
                                });
                            }
                            self.path.pop();
                            row_h = row_h.max(h);
                        }
                        self.path.pop();
                        if is_head {
                            self.fill(rect(x, y, width, row_h + 12.0), p.surface2, 0.0);
                        }
                        y += row_h + 12.0;
                        self.fill(rect(x, y - 1.0, width, 1.0), p.border, 0.0);
                    }
                    self.path.pop();
                    self.border(rect(x, top, width, y - top), p.border, 0.0);
                }
            }
            self.path.pop();
        }
        y
    }
}

impl MarkdownPreview {
    /// Prepares only the visible document, once per (editor session, buffer revision).
    pub fn prepare(&mut self, visible: bool, source: Option<((u64, u64), &str)>) -> bool {
        let Some((revision, text)) =
            source.filter(|(revision, _)| visible && self.source_revision != Some(*revision))
        else {
            return false;
        };
        #[cfg(test)]
        {
            self.parses += 1;
        }
        let (front, body) = front_matter(text);
        let (blocks, links) = parse(body);
        self.front = front;
        self.blocks = blocks;
        self.links = links;
        self.changes = Changes::default();
        self.visible_images.clear();
        self.source_revision = Some(revision);
        self.layout_key = None;
        self.selection = None;
        // The next set_owner has the Cx needed to finish the gesture and dismiss its magnifier.
        self.thumb_drag = None;
        self.touch_scroll.reset();
        self.show_actions = false;
        self.selection_invalidated = true;
        true
    }

    fn layout(
        &mut self,
        cx: &mut Cx,
        kit: &mut Kit,
        look: &MarkdownLook,
        width: f64,
        images: &ImageResolver,
    ) {
        // Source/route changes invalidate the key directly. Image completions
        // notify only previews whose measured dimensions or error text changed.
        let key = (width.to_bits(), crate::theme::epoch());
        if !self.changes.take() && self.layout_key == Some(key) {
            return;
        }
        self.layout_key = Some(key);
        #[cfg(test)]
        {
            self.layouts += 1;
        }
        let p = look.palette;
        let t = look.typography;
        let outer = if look.compact_width { 12.0 } else { 16.0 };
        let frame = (width - outer * 2.0).clamp(0.0, t.content_max_width);
        let x = ((width - frame) / 2.0).max(0.0) + 8.0;
        let inner = (frame - 16.0).max(1.0);
        self.paths.truncate((0, 0));
        let mut ctx = Ctx {
            kit,
            look,
            images,
            changes: &self.changes,
            runs: Vec::new(),
            inserts: Vec::new(),
            path: std::mem::take(&mut self.paths),
            items: Vec::new(),
            links: &self.links,
        };
        let mut y = 16.0;
        if !self.front.is_empty() {
            let key_w = (inner * 0.3).clamp(0.0, 180.0);
            let base = t.ui_base_font_size;
            let top = y;
            ctx.path.push(Element::Table);
            ctx.path.push(Element::Body);
            for (index, (key, value)) in self.front.iter().enumerate() {
                let key = ctx.kit.layout_rich(
                    cx,
                    key,
                    &[RichSpan {
                        len: key.len(),
                        font: RichFont::Mono,
                        size: base,
                        color: p.muted,
                    }],
                    Some(key_w - 24.0),
                    1.15,
                );
                let value = ctx.kit.layout_rich(
                    cx,
                    value,
                    &[RichSpan {
                        len: value.len(),
                        font: RichFont::Regular,
                        size: base,
                        color: p.foreground,
                    }],
                    Some(inner - key_w - 24.0),
                    1.15,
                );
                let row_h = laidout_size(&key).y.max(laidout_size(&value).y) + 16.0;
                if index > 0 {
                    ctx.fill(rect(x, y, inner, 1.0), p.border, 0.0);
                }
                ctx.fill(rect(x, y, key_w, row_h), p.surface2, 0.0);
                ctx.path.push(Element::Row);
                ctx.path.push(Element::Cell(true, Alignment::Left));
                ctx.add_run(key, dvec2(x + 12.0, y + 8.0), Vec::new());
                ctx.path.pop();
                ctx.path.push(Element::Cell(false, Alignment::Left));
                ctx.add_run(value, dvec2(x + key_w + 12.0, y + 8.0), Vec::new());
                ctx.path.pop();
                ctx.path.pop();
                y += row_h;
            }
            ctx.path.pop();
            ctx.path.pop();
            ctx.border(rect(x, top, inner, y - top), p.border, 8.0);
            y += 24.0;
        }
        y = ctx.blocks(cx, &self.blocks, x, y, inner);
        self.runs = ctx.runs;
        self.paths = ctx.path;
        self.inserts = ctx.inserts;
        self.items = ctx.items;
        self.paint_index.rebuild(&self.items);
        self.height = y + 16.0;
    }

    pub(super) fn draw(
        &mut self,
        cx: &mut Cx2d,
        kit: &mut Kit,
        area: Rect,
        look: &MarkdownLook,
        images: &ImageResolver,
        owner: Area,
    ) {
        self.set_owner(cx, owner);
        self.layout(cx, kit, look, area.size.x, images);
        self.owner_draw_pos = owner.rect(cx).pos;
        self.area = area;
        let max = (self.height - area.size.y).max(0.0);
        self.scroll_y = self.scroll_y.clamp(0.0, max);
        self.origin = dvec2(area.pos.x, area.pos.y - self.scroll_y);
        let p = look.palette;
        cx.begin_turtle(Walk::abs_rect(area), Layout::default());
        let (top, bottom) = (self.scroll_y, self.scroll_y + area.size.y);
        // Selection highlights under their text.
        let selection = self.ordered_selection();
        let mut action_anchor = None;
        let mut visible_count = 0;
        let mut changed = false;
        for &index in self.paint_index.visible(top, bottom) {
            match &self.items[index].2 {
                Item::Fill {
                    rect: r,
                    color,
                    radius,
                } => kit.fill(cx, r.translate(self.origin), *color, *radius),
                Item::Border {
                    rect: r,
                    color,
                    radius,
                } => kit.outline(
                    cx,
                    r.translate(self.origin),
                    Vec4::default(),
                    *color,
                    1.0,
                    *radius,
                ),
                Item::Text(index) => {
                    let run = &self.runs[*index];
                    let pos = run.pos + self.origin;
                    if let Some(((sa, sb), (ea, eb))) = selection
                        && *index >= sa
                        && *index <= ea
                    {
                        let a = if *index == sa { sb } else { 0 };
                        let b = if *index == ea {
                            eb
                        } else {
                            run.laid.text.len()
                        };
                        for r in range_rects_visible(&run.laid, a, b, pos, Some(area)) {
                            let visible = r.translate(pos).clip((area.pos, area.pos + area.size));
                            if visible.size.x > 0.0 && visible.size.y > 0.0 {
                                kit.fill(cx, visible, with_alpha(p.accent, 0.35), 0.0);
                                action_anchor.get_or_insert(visible);
                            }
                        }
                    }
                    kit.draw_rich(cx, pos, &run.laid);
                }
                Item::Image {
                    rect: r, key, slot, ..
                } => {
                    let bounds = r.translate(self.origin);
                    let visible = bounds.clip((area.pos, area.pos + area.size));
                    if visible.size.x <= 0.0 || visible.size.y <= 0.0 {
                        continue;
                    }
                    if let Some(ImageSlot::Ready { texture, .. }) = images::slot(slot) {
                        kit.texture(cx, bounds, &texture, 0.0, 1.0);
                        continue;
                    }
                    kit.spinner(cx, bounds, p.muted);
                    if self.visible_images.get(visible_count) != Some(key) {
                        self.visible_images.truncate(visible_count);
                        self.visible_images.push(key.clone());
                        changed = true;
                    }
                    visible_count += 1;
                }
            }
        }
        self.visible_images.truncate(visible_count);
        if changed {
            // Dispatch owns the host connection. Only visible images may
            // trigger a read, including when scrolling back after eviction.
            crate::common::wake::FILES.raise();
        }
        if self.height > area.size.y + 1.0 {
            let thumb_h = (area.size.y * area.size.y / self.height).max(24.0);
            let thumb_y =
                area.pos.y + (area.size.y - thumb_h) * (self.scroll_y / max).clamp(0.0, 1.0);
            kit.fill(
                cx,
                rect(area.pos.x + area.size.x - 6.0, thumb_y, 4.0, thumb_h),
                with_alpha(p.muted, 0.35),
                2.0,
            );
        }
        cx.end_turtle();
        if self.touch_selection
            && let Some((anchor, cursor)) = self.selection
        {
            let a = self
                .caret_rect(anchor, anchor <= cursor)
                .unwrap_or_default();
            let b = self.caret_rect(cursor, cursor < anchor).unwrap_or_default();
            self.selection_handles
                .get_or_insert_with(|| TextSelectionHandles::new(cx))
                .draw(cx, owner, area, a, b, anchor == cursor, false);
        }
        if TextInteraction::is_mobile()
            && !self
                .selection_handles
                .as_ref()
                .is_some_and(TextSelectionHandles::is_dragging)
            && (self.show_actions || (self.owns_selection && cx.text_actions_active(self.owner)))
        {
            self.show_actions = false;
            if let Some(anchor) = action_anchor {
                cx.show_text_actions(self.owner, anchor, self.text_actions());
            } else {
                cx.clear_text_selection(self.owner);
                cx.claim_text_selection(self.owner);
            }
        }
    }

    /// Adopts the host widget's area. Makepad reissues it on every repaint
    /// (`Cx2d::add_aligned_rect_area` stamps the pass's redraw id) and moves its own references
    /// along, so a different value is the same panel painted again: gestures and the selection
    /// carry over. Only a replaced document (`prepare`) ends them.
    fn set_owner(&mut self, cx: &mut Cx, owner: Area) {
        self.owner = owner;
        if self.selection_invalidated {
            self.clear_selection(cx);
        }
    }

    pub fn clear_selection(&mut self, cx: &mut Cx) {
        if let Some(handles) = &mut self.selection_handles {
            handles.cancel(cx);
        }
        self.touch_selection = false;
        if self.owns_selection {
            cx.clear_text_selection(self.owner);
        }
        self.owns_selection = false;
        self.selection = None;
        self.drag.finish(cx);
        self.thumb_drag = None;
        self.touch_scroll.reset();
        self.show_actions = false;
        self.selection_invalidated = false;
    }

    fn ordered_selection(&self) -> Option<(RunPoint, RunPoint)> {
        let (a, b) = self.selection?;
        if a == b {
            return None;
        }
        Some(if a <= b { (a, b) } else { (b, a) })
    }

    fn has_selectable_text(&self) -> bool {
        self.runs.iter().any(|run| !run.laid.rows.is_empty())
    }

    fn text_actions(&self) -> TextActionCapabilities {
        TextActionCapabilities {
            copy: self.ordered_selection().is_some(),
            select_all: self.has_selectable_text(),
            ..Default::default()
        }
    }

    /// (run, byte) under a window point, nearest run by vertical distance.
    fn point_at(&self, abs: DVec2) -> Option<RunPoint> {
        let rel = abs - self.origin;
        let mut best: Option<(f64, usize)> = None;
        for (index, run) in self.runs.iter().enumerate() {
            if run.laid.rows.is_empty() {
                continue;
            }
            let size = laidout_size(&run.laid);
            let dy = if rel.y < run.pos.y {
                run.pos.y - rel.y
            } else if rel.y > run.pos.y + size.y {
                rel.y - run.pos.y - size.y
            } else {
                0.0
            };
            let dx = if rel.x < run.pos.x {
                run.pos.x - rel.x
            } else if rel.x > run.pos.x + size.x {
                rel.x - run.pos.x - size.x
            } else {
                0.0
            };
            let distance = dy * 1000.0 + dx;
            if best.is_none_or(|(d, _)| distance < d) {
                best = Some((distance, index));
            }
        }
        let (_, index) = best?;
        let run = &self.runs[index];
        let local = rel - run.pos;
        let cursor = run.laid.point_in_lpxs_to_cursor(
            makepad_widgets::makepad_draw::text::geom::Point::new(local.x as f32, local.y as f32),
        );
        Some((index, cursor.index))
    }

    fn caret_rect(&self, point: RunPoint, prefer_next: bool) -> Option<Rect> {
        let index = caret_run(&self.runs, point.0, prefer_next, |run| {
            !run.laid.rows.is_empty()
        })?;
        let run = &self.runs[index];
        let pos = run.laid.cursor_to_position(TextCursor {
            index: match index.cmp(&point.0) {
                std::cmp::Ordering::Less => run.laid.text.len(),
                std::cmp::Ordering::Greater => 0,
                std::cmp::Ordering::Equal => point.1.min(run.laid.text.len()),
            },
            prefer_next_row: prefer_next,
        });
        let row = &run.laid.rows[pos.row_index];
        Some(Rect {
            pos: self.origin
                + run.pos
                + dvec2(
                    pos.x_in_lpxs as f64,
                    (row.origin_in_lpxs.y - row.ascender_in_lpxs) as f64,
                ),
            size: dvec2(1.0, (row.ascender_in_lpxs - row.descender_in_lpxs) as f64),
        })
    }

    fn selection_span(
        &self,
        (run, offset): RunPoint,
        unit: TextSelectionUnit,
    ) -> (RunPoint, RunPoint) {
        let (start, end) = unit.span(self.runs[run].laid.text.as_str(), offset);
        ((run, start), (run, end))
    }

    // FileView unshifts hits into drawn coordinates. Pointer tracking and the magnifier
    // need window coordinates, including any parent alignment applied after drawing.
    fn selection_viewport(&self, cx: &Cx) -> (DVec2, Rect) {
        cx.text_selection_viewport(self.owner, self.owner_draw_pos, self.area)
    }

    fn begin_selection(
        &mut self,
        cx: &mut Cx,
        abs: DVec2,
        touch: bool,
        unit: TextSelectionUnit,
        shift: bool,
    ) {
        let Some(point) = self.point_at(abs) else {
            return;
        };
        let range = if shift
            && unit == TextSelectionUnit::Character
            && let Some((anchor, _)) = self.selection
        {
            (anchor, point)
        } else {
            self.selection_span(point, unit)
        };
        let (translation, _) = self.selection_viewport(cx);
        self.drag.begin(abs + translation, touch, unit, range);
        self.selection = Some(range);
        self.touch_selection = TextInteraction::is_mobile() && touch;
        self.show_actions = self.touch_selection && range.0 != range.1;
        cx.claim_text_selection(self.owner);
        self.owns_selection = true;
        if touch && !TextInteraction::is_mobile() {
            cx.show_text_context_menu(self.owner, abs + translation, self.text_actions());
        }
    }

    fn extend_selection(&mut self, abs: DVec2) {
        if let Some(point) = self.point_at(abs) {
            self.selection = self
                .drag
                .extend(point, |unit| self.selection_span(point, unit));
        }
    }

    fn scroll_selection(&mut self, dy: f64) -> bool {
        let old = self.scroll_y;
        self.scroll_y = (old + dy).clamp(0.0, (self.height - self.area.size.y).max(0.0));
        self.origin.y = self.area.pos.y - self.scroll_y;
        self.scroll_y != old
    }

    /// Routed before the file panel's ordinary hit/scroll dispatch.
    pub fn handle_selection_handles(&mut self, cx: &mut Cx, event: &Event) -> bool {
        if self.selection_invalidated || !self.owner.is_valid(cx) {
            self.clear_selection(cx);
            return false;
        }
        if matches!(event, Event::TouchUpdate(update) if update.cancelled) {
            self.thumb_drag = None;
            self.touch_scroll.reset();
            self.show_actions = false;
        }
        if self.drag.is_active() {
            let (shift, viewport) = self.selection_viewport(cx);
            if let Some((abs, delta)) = self.drag.frame(cx, event, viewport) {
                if !self.scroll_selection(delta.y) {
                    self.drag.stop_scroll();
                    return false;
                }
                self.extend_selection(abs - shift);
                return true;
            }
            if !self.drag.is_active() {
                self.show_actions = false;
            }
        }
        let Some(action) = self
            .selection_handles
            .as_mut()
            .and_then(|handles| handles.handle_event(cx, event, self.owner))
        else {
            return false;
        };
        self.touch_scroll.reset();
        self.show_actions = false;
        self.drag.finish(cx);
        self.thumb_drag = None;
        if action.phase != TextHandlePhase::Cancel {
            self.scroll_selection(action.scroll.y);
            let (shift, _) = self.selection_viewport(cx);
            let abs = action.abs - shift;
            if let (Some(point), Some(range)) = (self.point_at(abs), self.selection) {
                self.selection = Some(TextSelectionController::handle_range(
                    range,
                    action.endpoint,
                    point,
                ));
            }
        }
        if action.phase == TextHandlePhase::End {
            self.show_actions = TextInteraction::is_mobile() && self.ordered_selection().is_some();
        }
        self.owner.redraw(cx);
        true
    }

    fn link_at(&self, abs: DVec2) -> Option<String> {
        let rel = abs - self.origin;
        for (_, _, item) in &self.items {
            if let Item::Image {
                rect,
                link: Some(link),
                ..
            } = item
                && rect.contains(rel)
            {
                return Some(link.clone());
            }
        }
        let pointer = rect(rel.x, rel.y, 0.0, 0.0);
        for run in &self.runs {
            if run.styles.is_empty() {
                continue;
            }
            let y = (rel.y - run.pos.y) as f32;
            let rows = &run.laid.rows[run.laid.visible_row_range(y, y)];
            let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
                continue;
            };
            let start = run
                .styles
                .partition_point(|(_, b, _)| *b <= first.text.start_in_parent());
            for (a, b, style) in &run.styles[start..] {
                if *a >= last.text.end_in_parent() {
                    break;
                }
                let Some(href) = style.link.and_then(|index| self.links.get(index)) else {
                    continue;
                };
                for r in range_rects_visible(&run.laid, *a, *b, run.pos, Some(pointer)) {
                    if r.translate(run.pos).contains(rel) {
                        return Some(href.clone());
                    }
                }
            }
        }
        None
    }

    pub fn is_link(&self, abs: DVec2) -> bool {
        self.link_at(abs).is_some()
    }

    pub fn selected_text(&self) -> Option<String> {
        let ((sa, sb), (ea, eb)) = self.ordered_selection()?;
        let mut out = Plain::default();
        for index in sa..=ea {
            let run = self.runs.get(index)?;
            let text = run.laid.text.as_str();
            let a = if index == sa { sb } else { 0 };
            let b = if index == ea { eb } else { text.len() };
            let separator = (index > sa).then(|| {
                self.paths
                    .cell_separator(run.path, self.runs[index - 1].path)
                    .unwrap_or('\n')
            });
            out.push(
                &self.paths,
                run.path,
                separator,
                &text[text.floor_char_boundary(a)..text.floor_char_boundary(b)],
            );
        }
        Some(out.finish())
    }

    fn selected_html(&self) -> Option<String> {
        let ((sa, sb), (ea, eb)) = self.ordered_selection()?;
        let whole =
            (sa, sb) == (0, 0) && ea + 1 == self.runs.len() && eb == self.runs[ea].laid.text.len();
        let mut html = self.paths.fragment();
        let mut inserts = Insert::since(&self.inserts, sa + usize::from(!whole));
        for index in sa..=ea {
            let run = self.runs.get(index)?;
            let text = run.laid.text.as_str();
            let mut at = if index == sa {
                text.floor_char_boundary(sb)
            } else {
                0
            };
            let end = if index == ea {
                text.floor_char_boundary(eb)
            } else {
                text.len()
            };
            if at == end && !text.is_empty() {
                continue;
            }
            Insert::emit(&mut inserts, index, &mut html);
            html.enter(run.path);
            match self.paths.leaf(run.path) {
                // The painted marker is a plain-text run; HTML lists already
                // supply their own marker or checkbox.
                Some(Element::Item(..)) => continue,
                Some(Element::Pre(_)) => {
                    html.verbatim(&text[at..end]);
                    continue;
                }
                _ => {}
            }
            for &(a, b, style) in &run.styles {
                if b <= at {
                    continue;
                }
                if a >= end {
                    break;
                }
                if at < a {
                    html.inline(&text[at..a], Marks::default(), None);
                }
                let marks = Marks {
                    bold: style.bold,
                    italic: style.italic,
                    code: style.code,
                    strike: style.strike,
                };
                let href = style.link.map(|link| (link, self.links[link].as_str()));
                html.inline(&text[a.max(at)..b.min(end)], marks, href);
                at = b.min(end);
            }
            html.inline(&text[at..end], Marks::default(), None);
        }
        if whole {
            Insert::emit(&mut inserts, self.runs.len(), &mut html);
        }
        Some(html.finish())
    }

    pub fn animate_scroll(&mut self, cx: &mut Cx, event: &Event, enabled: bool) -> bool {
        if !enabled {
            self.drag.finish(cx);
            self.thumb_drag = None;
            self.touch_scroll.reset();
            return false;
        }
        let Some(delta) = self.touch_scroll.frame(cx, event) else {
            return false;
        };
        self.touch_scroll
            .apply_delta(&mut self.scroll_y, delta, self.height - self.area.size.y)
    }

    pub fn handle_hit(&mut self, cx: &mut Cx, owner: Area, hit: &Hit) -> PreviewEvent {
        self.set_owner(cx, owner);
        match hit {
            Hit::FingerDown(fe) if fe.device.mouse_button().is_some_and(|b| b.is_secondary()) => {
                self.drag.finish(cx);
                self.touch_scroll.reset();
                self.thumb_drag = None;
                if let Some(point) = self.point_at(fe.abs) {
                    if !self
                        .ordered_selection()
                        .is_some_and(|(a, b)| (a..=b).contains(&point))
                    {
                        self.selection = Some((point, point));
                    }
                    cx.claim_text_selection(self.owner);
                    self.owns_selection = true;
                    let (shift, _) = self.selection_viewport(cx);
                    cx.show_text_context_menu(self.owner, fe.abs + shift, self.text_actions());
                }
            }
            Hit::FingerDown(fe) if fe.device.is_primary_hit() => {
                self.drag.finish(cx);
                self.touch_scroll.reset();
                let max = (self.height - self.area.size.y).max(0.0);
                if max > 0.0 && fe.abs.x > self.area.pos.x + self.area.size.x - 10.0 {
                    self.thumb_drag = Some((fe.abs.y, self.scroll_y));
                    return PreviewEvent::None;
                }
                if fe.device.is_touch() {
                    // A second swipe from the same spot arrives as a double tap.
                    self.touch_scroll.handle_hit(hit);
                    return PreviewEvent::None;
                }
                self.begin_selection(
                    cx,
                    fe.abs,
                    false,
                    TextSelectionUnit::from_taps(fe.tap_count),
                    fe.modifiers.shift,
                );
            }
            Hit::FingerLongPress(fe)
                if self.touch_scroll.is_dragging() && !self.touch_scroll.is_panning() =>
            {
                self.touch_scroll.reset();
                self.begin_selection(cx, fe.abs, true, TextSelectionUnit::Word, false);
            }
            Hit::FingerMove(fe) => {
                if let Some((start_y, start_scroll)) = self.thumb_drag {
                    let ratio = self.height / self.area.size.y.max(1.0);
                    self.scroll_y = start_scroll + (fe.abs.y - start_y) * ratio;
                    return PreviewEvent::None;
                }
                if let Some(dy) = self.touch_scroll.handle_hit(hit) {
                    self.touch_scroll.apply_delta(
                        &mut self.scroll_y,
                        dy,
                        self.height - self.area.size.y,
                    );
                    return PreviewEvent::None;
                }
                if self.drag.is_active() {
                    let (shift, viewport) = self.selection_viewport(cx);
                    if let Some(abs) = self.drag.pointer(cx, fe.abs + shift, viewport) {
                        self.show_actions = false;
                        self.extend_selection(abs - shift);
                    }
                }
            }
            Hit::FingerUp(fe) => {
                self.touch_scroll.release(fe.time);
                let thumb = self.thumb_drag.take().is_some();
                let was_drag = self.drag.is_active();
                let held = was_drag && self.drag.is_touch();
                self.drag.finish(cx);
                if held {
                    self.show_actions =
                        TextInteraction::is_mobile() && self.ordered_selection().is_some();
                    return PreviewEvent::None;
                }
                if thumb || !fe.was_tap() || !fe.device.is_primary_hit() {
                    return PreviewEvent::None;
                }
                if fe.device.is_touch() {
                    self.clear_selection(cx);
                }
                // A linked image can be the entire document, with no selectable run.
                if (was_drag || fe.device.is_touch() || !self.has_selectable_text())
                    && fe.is_over
                    && self.ordered_selection().is_none()
                    && let Some(href) = self.link_at(fe.abs)
                {
                    return PreviewEvent::Link(href);
                }
            }
            Hit::FingerScroll(fe) => {
                self.touch_scroll.reset();
                self.scroll_y += fe.scroll.y;
            }
            Hit::TextCopy(ce) | Hit::TextCut(ce) => {
                if let Some(text) = self.selected_text() {
                    *ce.response.borrow_mut() = Some(text);
                    *ce.html_response.borrow_mut() = self.selected_html();
                }
            }
            Hit::KeyDown(ke)
                if matches!(
                    TextEditShortcut::resolve(ke.key_code, ke.modifiers),
                    Some(TextEditShortcut::SelectAll)
                ) =>
            {
                if self.has_selectable_text() {
                    let last = self.runs.len() - 1;
                    self.drag.finish(cx);
                    self.selection = Some(((0, 0), (last, self.runs[last].laid.text.len())));
                    self.touch_selection = TextInteraction::is_mobile();
                    self.show_actions = self.touch_selection && self.ordered_selection().is_some();
                    cx.claim_text_selection(self.owner);
                    self.owns_selection = true;
                }
            }
            Hit::KeyDown(ke) if ke.key_code == KeyCode::Escape => self.clear_selection(cx),
            Hit::KeyFocusLost(_) => self.clear_selection(cx),
            _ => {}
        }
        PreviewEvent::None
    }

    pub(super) fn reset_web_images(&mut self) {
        // A shared URL can still be live in another window on the old route.
        if self.changes.take() {
            self.layout_key = None;
        }
        self.changes = Changes::default();
        visit_images(&mut self.blocks, &mut |image| {
            if image.src.starts_with("http://") || image.src.starts_with("https://") {
                image.resource.take();
                self.layout_key = None;
            } else if let Some(Ok(resource)) = image.resource.get() {
                resource.observe(&self.changes);
            }
        });
        self.hide_images();
    }

    #[cfg(test)]
    fn image_keys(&mut self) -> Vec<ImageUri> {
        let mut keys = Vec::new();
        visit_images(&mut self.blocks, &mut |image| keys.push(image.src.clone()));
        keys
    }

    pub(super) fn visible_images(&self) -> &[ImageUri] {
        &self.visible_images
    }

    pub(super) fn hide_images(&mut self) {
        self.visible_images.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::makepad_draw::event::FingerLongPressEvent;

    #[cfg(target_os = "linux")]
    #[test]
    fn source_scroll_paints_only_local_glyphs_and_keeps_the_selected_prefix() {
        use crate::features::files::editor::view::{EditorLook, SourceEditor};
        use makepad_widgets::makepad_draw::CxDraw;

        let mut cx = Cx::new(Box::new(|_, _| {}));
        crate::app::App::register_main_module(&mut cx);
        crate::app::live_design(&mut cx);
        cx.live_expand();
        cx.live_scan_dependencies();
        cx.native_load_dependencies();
        let module = Kit::live_type_info(&mut cx).module_id;
        let mut kit = Kit::new_from_module(&mut cx, module, live_id!(FilesKit)).unwrap();
        let pass = Pass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(400.0, 160.0));
        let mut list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&pass, Some(1.5));
        list.begin_always(&mut draw);
        let mut draw = Cx2d::new(&mut draw);
        draw.begin_pass_sized_turtle(Layout::default());
        let area = rect(40.0, 20.0, 180.0, 90.0);
        let text = "한A\tB".repeat(1024);
        let mut editor = SourceEditor::new(text.clone(), "file.txt", "scroll".into(), false);
        let look = EditorLook {
            font_size: 14.0,
            compact: false,
            wrap: false,
            highlighting: false,
            syntax: [Vec4::default(); 20],
            palette: crate::theme::current_palette(),
        };
        editor.select(0, text.len() / 2);
        editor.draw(&mut draw, &mut kit, area, &look, Area::Empty);
        draw.end_pass_sized_turtle();
        list.end(&mut draw);
        draw.end_pass(&pass);

        let drawer = &kit.painter.text_regular;
        let glyphs: usize = drawer
            .draw_areas()
            .map(|a| match a {
                Area::Instance(i) => i.instance_count,
                _ => 0,
            })
            .sum();
        assert!((1..64).contains(&glyphs), "{glyphs}");
        let full = drawer.area().rect(&draw);
        assert!(full.pos.x < -area.size.x);
        assert!(full.pos.x + full.size.x > area.pos.x + area.size.x);
        assert_eq!(editor.buffer.selected_text(), &text[..text.len() / 2]);
    }

    #[test]
    fn hidden_markdown_changes_prepare_only_the_revealed_revision() {
        let mut preview = MarkdownPreview::default();
        assert!(!preview.prepare(false, Some(((1, 0), "# Old"))));
        assert!(!preview.prepare(false, Some(((1, 1), "# Intermediate"))));
        assert_eq!(preview.parses, 0);
        assert!(preview.prepare(true, Some(((1, 2), "![a](latest.png)"))));
        assert_eq!(preview.image_keys(), ["latest.png"]);
        assert!(!preview.prepare(true, Some(((1, 2), "![a](latest.png)"))));
        assert_eq!(preview.parses, 1);

        assert!(!preview.prepare(false, Some(((2, 2), "![b](other.png)"))));
        assert!(preview.prepare(true, Some(((2, 2), "![b](other.png)"))));
        assert_eq!(preview.image_keys(), ["other.png"]);
        assert_eq!(preview.parses, 2);
    }

    #[test]
    fn paint_index_keeps_overlapping_decorations_in_paint_order_without_scanning() {
        let mut items = Vec::new();
        items.push((0.0, 20_000.0, Item::Text(0)));
        items.extend((1..=10_000).map(|i| (i as f64 * 2.0, 1.0, Item::Text(i))));
        // Outlines may come after thousands of later-starting items in paint order.
        items.push((0.0, 20_000.0, Item::Text(10_001)));
        items.push((9_998.0, 2.0, Item::Text(10_002)));
        let mut index = PaintIndex::default();
        index.rebuild(&items);
        assert_eq!(
            index.visible(10_000.0, 10_004.0),
            [0, 5000, 5001, 5002, 10_001, 10_002]
        );
        assert!(
            index.probes < 100,
            "visited {} nodes for a short viewport",
            index.probes
        );
    }

    #[test]
    fn front_matter_table_and_body() {
        let (rows, body) =
            front_matter("---\ntitle: Hello\ntags: [a, b]\nnested: {x: 1}\n---\n# Body\n");
        assert_eq!(rows[0], ("title".to_owned(), "Hello".to_owned()));
        assert_eq!(rows[1], ("tags".to_owned(), "a, b".to_owned()));
        assert!(rows[2].1.contains("\"x\": 1"));
        assert_eq!(body, "# Body\n");
        let (rows, body) = front_matter("---\n: [\n---\nx");
        assert!(rows.is_empty());
        assert_eq!(body, "---\n: [\n---\nx");
        let (rows, _) = front_matter("no front matter");
        assert!(rows.is_empty());
    }

    #[test]
    fn parses_blocks_and_images() {
        let (blocks, links) = parse(
            "# T\n\ntext [l](a.md) ![alt](img.png) after\n\n- [x] done\n- b\n\n```\ncode\n```\n",
        );
        assert!(matches!(blocks[0], Block::Heading(1, _)));
        assert!(matches!(&blocks[1], Block::Paragraph(inline)
            if inline.text == "text l  after"
                && inline.images.len() == 1
                && inline.images[0].0 == "text l ".len()
                && inline.images[0].1.src == "img.png"
                && inline.images[0].1.alt == "alt"));
        assert!(matches!(&blocks[2], Block::List { items, .. } if items[0].task == Some(true)));
        assert!(matches!(&blocks[3], Block::Code { text, .. } if text == "code"));
        assert_eq!(links, vec!["a.md".to_owned()]);
    }

    #[test]
    fn fenced_code_retains_authored_trailing_blank_lines() {
        let (blocks, _) = parse("```\nline\n\n\n```\n");
        assert!(matches!(&blocks[0], Block::Code { text, .. } if text == "line\n\n"));
    }

    #[test]
    fn multilingual_emphasis_and_nested_styles_preserve_copy_text() {
        let (blocks, _) =
            parse("첨부한 위치대로 **호스트 메뉴 맨 아래에 ‘버전’**을 추가하겠습니다.");
        let Block::Paragraph(inline) = &blocks[0] else {
            panic!("paragraph")
        };
        assert_eq!(
            inline.text,
            "첨부한 위치대로 호스트 메뉴 맨 아래에 ‘버전’을 추가하겠습니다."
        );
        let mut offset = 0;
        let mut bold = String::new();
        for (len, style) in &inline.spans {
            if style.bold {
                bold.push_str(&inline.text[offset..offset + len]);
            }
            offset += len;
        }
        assert_eq!(bold, "호스트 메뉴 맨 아래에 ‘버전’");
        for (source, bold, italic) in [
            ("**outer __inner__ tail**", true, false),
            ("*outer _inner_ tail*", false, true),
            ("***‘both’***을", true, true),
        ] {
            let (blocks, _) = parse(source);
            let Block::Paragraph(inline) = &blocks[0] else {
                panic!("paragraph")
            };
            let mut offset = 0;
            for (len, style) in &inline.spans {
                if &inline.text[offset..offset + len] != "을" {
                    assert_eq!((style.bold, style.italic), (bold, italic), "{source}");
                }
                offset += len;
            }
        }
        let (blocks, _) = parse(r"\*\*‘literal’\*\*을 and `**‘code’**을`");
        let Block::Paragraph(inline) = &blocks[0] else {
            panic!("paragraph")
        };
        assert_eq!(inline.text, "**‘literal’**을 and **‘code’**을");
        assert!(inline.spans.iter().all(|(_, style)| !style.bold));
    }

    #[test]
    fn reference_labels_keep_target_style_and_copy_text() {
        for label in ["[**‘버전’**을][]", "[**‘버전’**을]", "[**‘버전’**을][ref]"]
        {
            let source = format!(
                "{label}\n\n[**‘버전’**을]: https://example.test/correct\n[ref]: https://example.test/correct\n[**‘버전한**을]: https://example.test/wrong\n",
            );
            let (blocks, links) = parse(&source);
            let Block::Paragraph(inline) = &blocks[0] else {
                panic!("paragraph")
            };
            assert_eq!(inline.text, "‘버전’을");
            assert_eq!(links, ["https://example.test/correct"]);
            assert!(inline.spans.iter().all(|(_, style)| style.link == Some(0)));
            let mut offset = 0;
            let mut bold = String::new();
            for (len, style) in &inline.spans {
                if style.bold {
                    bold.push_str(&inline.text[offset..offset + len]);
                }
                offset += len;
            }
            assert_eq!(bold, "‘버전’");
            assert!(source.starts_with(label));
        }
    }

    #[test]
    fn images_remain_in_heading_cells_and_linked_labels() {
        let (mut blocks, links) = parse(
            "# before ![a `code`](heading.png) after\n\n| image |\n| --- |\n| [![cell](cell.png)](guide.md) |\n\n![only](only.png)",
        );
        assert_eq!(blocks.len(), 3);
        let Block::Heading(_, heading) = &blocks[0] else {
            panic!("heading")
        };
        assert_eq!(heading.text, "before  after");
        assert_eq!(heading.images[0].0, "before ".len());
        assert_eq!(heading.images[0].1.alt, "a code");
        let Block::Table { rows, .. } = &blocks[1] else {
            panic!("table")
        };
        assert_eq!(rows[0][0].images[0].1.src, "cell.png");
        assert_eq!(rows[0][0].images[0].1.link, Some(0));
        assert_eq!(links, ["guide.md"]);
        assert!(matches!(&blocks[2], Block::Paragraph(inline) if inline.images.len() == 1));
        let mut images = Vec::new();
        visit_images(&mut blocks, &mut |image| images.push(image.src.clone()));
        assert_eq!(images, ["heading.png", "cell.png", "only.png"]);
    }

    /// The files panel as Makepad runs it: `Cx2d::add_aligned_rect_area` issues the widget a
    /// new `Area` (stamped with the pass's redraw id) on every repaint, and every finger event
    /// repaints it (`FileView::hit` reports them all as changes).
    struct Panel {
        cx: Cx,
        list: DrawList,
        area: Area,
        preview: MarkdownPreview,
        resources: images::metrics::Resources,
    }

    impl Panel {
        fn new(document_height: f64) -> Self {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let list = DrawList::new(&mut cx);
            // Parent alignment moved the panel after drawing at (0, 0).
            let owner = rect(40.0, 220.0, 357.0, 760.0);
            cx.draw_lists[list.id()].rect_areas.push(CxRectArea {
                rect: owner,
                draw_clip: (owner.pos, owner.pos + owner.size),
            });
            let preview = MarkdownPreview {
                area: rect(0.0, 96.0, 357.0, 600.0),
                height: document_height,
                ..Default::default()
            };
            let mut panel = Panel {
                cx,
                list,
                area: Area::Empty,
                preview,
                resources: Default::default(),
            };
            panel.repaint();
            panel
        }

        fn document(source: &str) -> Self {
            let mut panel = Self::new(0.0);
            let mut kit = Kit::new(&mut panel.cx);
            let look = MarkdownLook {
                palette: crate::theme::current_palette(),
                typography: crate::theme::current_typography(),
                compact_width: true,
            };
            panel.preview.prepare(true, Some(((1, 0), source)));
            panel.preview.layout(
                &mut panel.cx,
                &mut kit,
                &look,
                panel.preview.area.size.x,
                &ImageResolver {
                    resolve: &|uri, changes| {
                        Ok(panel.resources.observe(uri, changes, || Metrics::Loading))
                    },
                    retry_web: &|_| false,
                },
            );
            panel.preview.origin = panel.preview.area.pos;
            panel.repaint();
            panel
        }

        fn repaint(&mut self) {
            self.cx.redraw_id += 1;
            let draw_list_id = self.list.id();
            self.cx.draw_lists[draw_list_id].redraw_id = self.cx.redraw_id;
            let area = Area::Rect(RectArea {
                draw_list_id,
                rect_id: 0,
                redraw_id: self.cx.redraw_id,
            });
            self.cx.update_area_refs(self.area, area);
            self.area = area;
            self.preview.set_owner(&mut self.cx, area);
        }

        fn hit(&mut self, hit: Hit) {
            self.preview.handle_hit(&mut self.cx, self.area, &hit);
            self.repaint();
        }
    }

    const PRESS: DVec2 = DVec2 { x: 180.0, y: 560.0 };

    fn touch_down(abs: DVec2, time: f64, tap_count: u32) -> Hit {
        Hit::FingerDown(FingerDownEvent {
            window_id: WindowId(0, 0),
            abs,
            digit_id: live_id_num!(touch, 1).into(),
            device: DigitDevice::Touch { uid: 1 },
            tap_count,
            modifiers: KeyModifiers::default(),
            time,
            rect: rect(0.0, 0.0, 357.0, 760.0),
        })
    }

    fn touch_move(start: DVec2, abs: DVec2, time: f64) -> Hit {
        Hit::FingerMove(FingerMoveEvent {
            window_id: WindowId(0, 0),
            abs,
            abs_start: start,
            digit_id: live_id_num!(touch, 1).into(),
            device: DigitDevice::Touch { uid: 1 },
            tap_count: 1,
            modifiers: KeyModifiers::default(),
            time,
            rect: rect(0.0, 0.0, 357.0, 760.0),
            is_over: true,
        })
    }

    fn touch_up(start: DVec2, abs: DVec2, time: f64) -> Hit {
        Hit::FingerUp(FingerUpEvent {
            window_id: WindowId(0, 0),
            abs,
            abs_start: start,
            capture_time: 0.0,
            time,
            digit_id: live_id_num!(touch, 1).into(),
            device: DigitDevice::Touch { uid: 1 },
            has_long_press_occurred: false,
            tap_cancelled: true,
            tap_count: 1,
            modifiers: KeyModifiers::default(),
            rect: rect(0.0, 0.0, 357.0, 760.0),
            is_over: true,
            is_sweep: false,
        })
    }

    /// Ten 30px upward steps of a finger, one per frame.
    fn swipe_up(panel: &mut Panel, start: DVec2) -> DVec2 {
        let mut abs = start;
        for step in 1..=10 {
            abs = dvec2(start.x, start.y - 30.0 * step as f64);
            panel.hit(touch_move(start, abs, 0.016 * step as f64));
        }
        abs
    }

    #[test]
    fn preview_select_all_copies_rendered_link_text_and_ignores_altgr() {
        let mut panel = Panel::document("한글 [guide](guide.md)\n\n`code`");
        let select_all = |alt| {
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::KeyA,
                modifiers: KeyModifiers {
                    control: true,
                    alt,
                    ..Default::default()
                },
                ..Default::default()
            })
        };
        panel.hit(select_all(true));
        assert!(!panel.preview.text_actions().copy);
        panel.hit(select_all(false));
        let caps = panel.preview.text_actions();
        assert!(caps.copy && caps.select_all && !caps.cut && !caps.paste);
        let clip = TextClipboardEvent::default();
        panel.hit(Hit::TextCopy(clip.clone()));
        assert_eq!(clip.response.borrow().as_deref(), Some("한글 guide\ncode"));
        let html = clip.html_response.take().unwrap();
        assert!(html.starts_with("<p>한글 <a href=\"guide.md\">guide</a></p><p><code style="));
        assert!(html.ends_with(">code</code></p>"));
        panel.hit(Hit::KeyDown(KeyEvent {
            key_code: KeyCode::Escape,
            ..Default::default()
        }));
        assert!(panel.preview.selected_text().is_none());
    }

    #[test]
    fn copy_keeps_link_boundaries_and_original_list_number() {
        let mut panel =
            Panel::document("3. first\n4. [**bold** and *italic*](guide.md)[more](guide.md)");
        panel.preview.selection = Some(((3, 1), (3, 18)));
        let html = panel.preview.selected_html().unwrap();
        assert!(html.contains("<li value=\"4\"><p><a href=\"guide.md\"><strong>old</strong> and <em>italic</em></a><a href=\"guide.md\">mor</a>"), "{html}");
    }

    #[test]
    fn copy_does_not_capture_images_at_untouched_document_edges() {
        let mut panel =
            Panel::document("![front](https://example.org/a)text![back](https://example.org/b)");
        for (start, end) in [(0, 2), (2, 4)] {
            panel.preview.selection = Some(((0, start), (0, end)));
            let html = panel.preview.selected_html().unwrap();
            assert!(!html.contains("<img "), "{html}");
        }
        panel.preview.selection = Some(((0, 0), (0, 4)));
        assert_eq!(
            panel
                .preview
                .selected_html()
                .unwrap()
                .matches("<img ")
                .count(),
            2
        );
    }

    #[test]
    fn image_only_table_does_not_capture_a_link_click_as_text() {
        let mut panel = Panel::document("| [![one](a.png)](guide.md) |\n| --- |");
        assert!(!panel.preview.text_actions().select_all);
        let at = panel.preview.origin
            + panel
                .preview
                .items
                .iter()
                .find_map(|(_, _, item)| match item {
                    Item::Image { rect, .. } => Some(rect.center()),
                    _ => None,
                })
                .unwrap();
        let Hit::FingerDown(mut down) = touch_down(at, 0.0, 1) else {
            unreachable!()
        };
        let Hit::FingerUp(mut up) = touch_up(at, at, 0.1) else {
            unreachable!()
        };
        down.device = DigitDevice::Mouse {
            button: MouseButton::PRIMARY,
        };
        up.device = down.device.clone();
        up.tap_cancelled = false;
        panel.hit(Hit::FingerDown(down));
        let action = panel
            .preview
            .handle_hit(&mut panel.cx, panel.area, &Hit::FingerUp(up));
        assert!(matches!(action, PreviewEvent::Link(href) if href == "guide.md"));
    }

    #[test]
    fn selection_handles_use_real_text_while_tsv_keeps_empty_cells() {
        let mut panel = Panel::document("| | Name |\n| --- | --- |\n| a![alt](x.png)b | |");
        let preview = &mut panel.preview;
        preview.selection = Some(((0, 0), (4, 0)));
        assert_eq!(preview.selected_text().unwrap(), "\tName\n\"a\nb\"\t");
        assert!(preview.caret_rect((0, 0), true).is_some());
        assert_eq!(
            preview.caret_rect((0, 0), true),
            preview.caret_rect((1, 0), true)
        );
        assert!(preview.caret_rect((4, 0), false).is_some());
        assert_eq!(
            preview.caret_rect((4, 0), false),
            preview.caret_rect((3, 1), false)
        );
    }

    #[test]
    fn read_only_copy_and_cut_offer_tabular_text_and_clipped_html() {
        let mut panel = Panel::document(
            "| Name | Description | Count |\n| :--- | --- | ---: |\n| **alpha** | | 12 |\n| beta | *more* | 34 |",
        );
        panel.preview.selection = Some(((0, 0), (8, 2)));
        let clip = TextClipboardEvent::default();
        panel.hit(Hit::TextCopy(clip.clone()));
        assert_eq!(
            clip.response.take().unwrap(),
            "Name\tDescription\tCount\nalpha\t\t12\nbeta\tmore\t34"
        );
        let html = clip.html_response.take().unwrap();
        assert!(html.contains("<thead><tr><th ") && html.contains("<em>more</em>"));
        panel.preview.selection = Some(((5, 1), (3, 1)));
        panel.hit(Hit::TextCut(clip.clone()));
        assert_eq!(clip.response.take().unwrap(), "lpha\t\t1");
        let html = clip.html_response.take().unwrap();
        assert!(html.starts_with("<table style=\"border-collapse:collapse\"><tbody><tr>"));
        assert_eq!(html.matches("<td ").count(), 3);
        assert!(html.contains("text-align:left\"><strong>lpha</strong>"));
        assert!(html.ends_with("text-align:right\">1</td></tr></tbody></table>"));
    }

    #[test]
    fn spanning_copy_includes_non_text_content_without_changing_text_offsets() {
        let mut panel = Panel::document(
            "before [![a & b](https://example.org/x)](guide.md) after\n\n---\n\nend",
        );
        panel.preview.selection = Some(((0, 0), (2, 3)));
        assert_eq!(
            panel.preview.selected_text().unwrap(),
            "before \n after\nend"
        );
        let html = panel.preview.selected_html().unwrap();
        assert!(html.contains("before <a href=\"guide.md\"><img src=\"https://example.org/x\" alt=\"a &amp; b\"></a> after"));
        assert!(html.contains("<hr>"));
        panel.preview.selection = Some(((1, 1), (1, 5)));
        assert_eq!(panel.preview.selected_html().unwrap(), "<p>afte</p>");
    }

    #[test]
    fn copy_keeps_front_matter_lists_and_verbatim_code() {
        let mut panel = Panel::document(
            "---\ntitle: Sample\n---\n## Title\n\n- [x] **done**\n\n```rust\nlet x = 1 < 2;\nnext\n```",
        );
        let last = panel.preview.runs.len() - 1;
        panel.preview.selection = Some(((0, 0), (last, panel.preview.runs[last].laid.text.len())));
        assert_eq!(
            panel.preview.selected_text().unwrap(),
            "title\tSample\nTitle\n☑\ndone\nlet x = 1 < 2;\nnext"
        );
        let html = panel.preview.selected_html().unwrap();
        assert!(
            html.contains(
                "</table><h2>Title</h2><ul><li><input type=\"checkbox\" disabled checked>"
            )
        );
        assert!(!html.contains('☑'));
        assert!(
            html.ends_with("<code class=\"language-rust\">let x = 1 &lt; 2;\nnext</code></pre>")
        );
    }

    #[test]
    fn triple_click_drag_reverses_across_runs_without_losing_the_starting_paragraph() {
        let mut panel = Panel::document("before text\n\n한글 **middle**\n\nafter text");
        let at = |i: usize| panel.preview.origin + panel.preview.runs[i].pos;
        let (first, middle, last) = (at(0), at(1), at(2));
        let mouse = DigitDevice::Mouse {
            button: MouseButton::PRIMARY,
        };
        let Hit::FingerDown(mut down) = touch_down(middle, 0.0, 3) else {
            unreachable!()
        };
        down.device = mouse.clone();
        panel.hit(Hit::FingerDown(down));
        assert_eq!(
            panel.preview.selected_text().as_deref(),
            Some("한글 middle")
        );
        for (target, expected) in [
            (first, "before text\n한글 middle"),
            (last, "한글 middle\nafter text"),
        ] {
            let Hit::FingerMove(mut moved) = touch_move(middle, target, 0.1) else {
                unreachable!()
            };
            moved.device = mouse.clone();
            panel.hit(Hit::FingerMove(moved));
            assert_eq!(panel.preview.selected_text().as_deref(), Some(expected));
        }
    }

    #[test]
    fn held_word_survives_stationary_moves_and_extends_instead_of_panning() {
        let mut panel = Panel::document("first\n\nmiddle\n\nlast");
        let start = panel.preview.origin + panel.preview.runs[1].pos;
        panel.hit(touch_down(start, 0.0, 1));
        panel.hit(Hit::FingerLongPress(FingerLongPressEvent {
            window_id: WindowId(0, 0),
            abs: start,
            capture_time: 0.0,
            time: 0.5,
            digit_id: live_id_num!(touch, 1).into(),
            device: DigitDevice::Touch { uid: 1 },
            rect: panel.preview.area,
        }));
        panel.hit(touch_move(start, start, 0.51));
        assert_eq!(panel.preview.selected_text().as_deref(), Some("middle"));
        let end = dvec2(start.x, panel.preview.area.pos.y);
        panel.hit(touch_move(start, end, 0.6));
        panel.hit(touch_up(start, end, 0.7));
        assert_eq!(
            panel.preview.selected_text().as_deref(),
            Some("first\nmiddle")
        );
        assert!(!panel.preview.touch_scroll.is_flinging());
    }

    #[test]
    fn touch_pan_and_fling_survive_the_repaints_they_cause() {
        let mut panel = Panel::new(4000.0);
        panel.hit(touch_down(PRESS, 0.0, 1));
        let end = swipe_up(&mut panel, PRESS);
        assert_eq!(panel.preview.scroll_y, 300.0);
        panel.hit(touch_up(PRESS, end, 0.17));
        assert!(panel.preview.touch_scroll.is_flinging());

        // A replaced document does end the gesture made on the previous one.
        panel.hit(touch_down(PRESS, 1.0, 1));
        panel.preview.prepare(true, Some(((1, 0), "# Other")));
        swipe_up(&mut panel, PRESS);
        assert_eq!(panel.preview.scroll_y, 300.0);
    }

    #[test]
    fn scrollbar_thumb_drag_survives_the_repaints_it_causes() {
        let mut panel = Panel::new(4000.0);
        let thumb = dvec2(353.0, 110.0);
        panel.hit(touch_down(thumb, 0.0, 1));
        panel.hit(touch_move(thumb, dvec2(353.0, 140.0), 0.016));
        panel.hit(touch_move(thumb, dvec2(353.0, 170.0), 0.032));
        assert_eq!(panel.preview.scroll_y, 60.0 * 4000.0 / 600.0);
    }

    #[test]
    fn image_eviction_keeps_scroll_geometry_without_retaining_the_texture() {
        let mut panel = Panel::document("![first](one.png)\n\n![next](two.png)");
        let mut kit = Kit::new(&mut panel.cx);
        let look = MarkdownLook {
            palette: crate::theme::current_palette(),
            typography: crate::theme::current_typography(),
            compact_width: true,
        };
        let before = panel.preview.height;
        let resolver = ImageResolver {
            resolve: &|_, _| panic!("a bound image must not be resolved again"),
            retry_web: &|_| false,
        };
        panel
            .resources
            .settle("one.png", || Metrics::Ready(300, 900));
        panel
            .preview
            .layout(&mut panel.cx, &mut kit, &look, 357.0, &resolver);
        let measured = panel.preview.height;
        assert!(measured > before + 600.0);
        panel.resources.remove("one.png");
        panel
            .resources
            .settle("unrelated.png", || Metrics::Ready(20, 40));
        panel
            .preview
            .layout(&mut panel.cx, &mut kit, &look, 357.0, &resolver);
        assert_eq!(panel.preview.layouts, 2);
        assert_eq!(panel.preview.height, measured);
        // Even an unrelated reflow must use the retained dimensions.
        panel
            .preview
            .layout(&mut panel.cx, &mut kit, &look, 360.0, &resolver);
        assert_eq!(panel.preview.height, measured);
    }

    #[test]
    fn image_replacement_updates_link_bounds_and_same_height_error_text() {
        let mut panel = Panel::document("[![](one.png)](guide.md)");
        let mut kit = Kit::new(&mut panel.cx);
        let look = MarkdownLook {
            palette: crate::theme::current_palette(),
            typography: crate::theme::current_typography(),
            compact_width: true,
        };
        let mut replace = |state| {
            panel.resources.settle("one.png", || state);
            panel.preview.layout(
                &mut panel.cx,
                &mut kit,
                &look,
                357.0,
                &ImageResolver {
                    resolve: &|_, _| panic!("resource already bound"),
                    retry_web: &|_| false,
                },
            );
            let link = panel
                .preview
                .link_at(panel.preview.origin + dvec2(25.0, 33.0));
            let label = panel
                .preview
                .runs
                .first()
                .map(|run| run.laid.text.as_str().to_owned());
            (link, label)
        };
        // Both sizes formerly had the same width * 7 + height fingerprint.
        assert_eq!(
            replace(Metrics::Ready(10, 20)).0.as_deref(),
            Some("guide.md")
        );
        assert!(replace(Metrics::Ready(11, 13)).0.is_none());
        assert_eq!(
            replace(Metrics::Error("one".into())).1.as_deref(),
            Some("one")
        );
        assert_eq!(
            replace(Metrics::Error("two".into())).1.as_deref(),
            Some("two")
        );
    }

    #[test]
    fn document_with_tables_scrolls_from_a_second_touch_on_the_same_cell() {
        let mut source = String::from(
            "# 수집기 부하 TC\n\n`collector.load` 설정은 [문서](guide.md)를 따른다.\n\n## 시나리오\n\n| 항목 | 값 | 근거 |\n|---|---|---|\n",
        );
        for row in 0..60 {
            source.push_str(&format!(
                "| `collector.queue.capacity.{row}` | `{}` | `QueueProperties#capacity` 기본값 |\n",
                row * 1000
            ));
        }
        let mut panel = Panel::new(0.0);
        let mut kit = Kit::new(&mut panel.cx);
        let look = MarkdownLook {
            palette: crate::theme::current_palette(),
            typography: crate::theme::current_typography(),
            compact_width: true,
        };
        panel.preview.prepare(true, Some(((1, 0), &source)));
        let resolver = ImageResolver {
            resolve: &|_, _| panic!("a text-only table needs no images"),
            retry_web: &|_| false,
        };
        panel
            .preview
            .layout(&mut panel.cx, &mut kit, &look, 357.0, &resolver);
        panel
            .preview
            .layout(&mut panel.cx, &mut kit, &look, 357.0, &resolver);
        assert_eq!(panel.preview.layouts, 1);
        panel.preview.origin = panel.preview.area.pos;
        panel.repaint();
        // The extent the thumb and the scroll limit share reaches the last table row.
        let last_row = panel.preview.runs.last().unwrap().pos.y;
        assert!(last_row > panel.preview.area.size.y + 300.0 && panel.preview.height > last_row);

        // A second swipe starting where the previous one did arrives as a double tap; on a
        // touch screen it pans (a long press selects), it does not select the word under it.
        panel.hit(touch_down(PRESS, 0.2, 2));
        swipe_up(&mut panel, PRESS);
        assert_eq!(panel.preview.scroll_y, 300.0);
        assert!(panel.preview.selection.is_none());
    }
}
