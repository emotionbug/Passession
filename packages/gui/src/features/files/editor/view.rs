//! The native source editor (Flutter `FilePanel._source` TextField + `_SourceLineNumbers` +
//! `SourceController`): monospace rows with an optional wrap, a line-number gutter, syntax
//! colouring from the worker, selection, IME commits, clipboard, undo/redo and keyboard
//! navigation. Widths and wrapped row starts are cached per source line; text layout is
//! kept only near the viewport.
//!
//! The editor is not a widget: its owner forwards hits inside the editor rect and draws it into
//! a rect, so one widget area serves the whole file view.

use std::borrow::Cow;
use std::collections::HashMap;
use std::rc::Rc;

use makepad_widgets::makepad_draw::text::{layouter::LaidoutText, selection::Cursor};
use makepad_widgets::text_input::{
    EditKind, TextEditShortcut, TextInputKeyCommand, TextInputMotion, normalize_input_lines,
};
use makepad_widgets::*;

use crate::common::paint::Font;
use crate::theme::{Palette, with_alpha};

use super::buffer::{Selection, TextBuffer};
use super::geometry::{RowSlice, cluster_cols, line_cols};
use crate::features::files::highlight;
use crate::features::files::kit::{Kit, RichFont, RichSpan, rect, spec};
use makepad_widgets::makepad_draw::event::DigitId;

/// What drawing needs besides the text.
#[derive(Clone)]
pub struct EditorLook {
    pub font_size: f64,
    pub compact: bool,
    pub wrap: bool,
    pub highlighting: bool,
    pub syntax: [Vec4; 20],
    pub palette: Palette,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EditorResult {
    pub text_changed: bool,
    pub selection_changed: bool,
}

#[derive(Clone, Copy, Debug)]
enum Reveal {
    /// Keep the caret inside the viewport.
    Caret,
    /// Centre a line in the viewport (Flutter `_revealLine`).
    CenterLine(usize),
}

/// Source and display byte offsets immediately after each expanded tab.
type TabMap = Rc<[(usize, usize)]>;

/// Painting, hit testing and navigation use the same viewport slice. Keyboard
/// navigation may need a different slice before we scroll the caret into view.
enum RowTarget {
    Viewport,
    Offset(usize),
    X(f64),
}

#[derive(Clone)]
struct RowLayout {
    slice: RowSlice,
    origin: f64,
    laid: Rc<LaidoutText>,
    map: TabMap,
}

impl RowLayout {
    fn index_at_x(&self, x: f64) -> usize {
        let within = SourceEditor::index_at_x(&self.laid, &self.map, x - self.origin);
        (self.slice.start + within).min(self.slice.end)
    }

    fn x_at(&self, offset: usize, selection: Selection) -> f64 {
        if self.laid.rows.is_empty() {
            return self.origin;
        }
        let index = to_display(&self.map, offset - self.slice.start);
        let cursor = Cursor {
            index,
            prefer_next_row: offset != selection.end(),
        };
        self.origin + self.laid.cursor_to_position(cursor).x_in_lpxs as f64
    }
}

pub struct SourceEditor {
    pub buffer: TextBuffer,
    pub read_only: bool,
    /// File name for language selection.
    pub filename: String,
    /// Highlight worker key (unique per editor instance).
    pub highlight_key: String,
    pub focused: bool,
    blink: super::Blink,
    scroll: DVec2,
    viewport: Rect,
    char_width: f64,
    char_width_size: f64,
    /// Laid-out visual rows near the viewport, keyed by (line, row within line).
    layouts: HashMap<(usize, usize), RowLayout>,
    layouts_key: (u64, u64, u64, bool, usize, bool),
    /// The owner widget's keyboard focus area, distinct from IME caret geometry.
    ime_area: Area,
    ime_id: u64,
    ime_caret_area: Area,
    preferred_x: Option<f64>,
    drag: TextSelectionController<usize>,
    touch_caret: Option<(DigitId, u64)>,
    thumb_drag: Option<(f64, f64)>,
    touch_scroll: makepad_widgets::scroll_bars::TouchScroll,
    ime_last: Option<(usize, usize)>,
    show_actions: bool,
    selection_invalidated: bool,
    owns_selection: bool,
    handles: Option<TextSelectionHandles>,
    handles_revision: u64,
    touch_handles: bool,
    owner_draw_pos: DVec2,
    reveal: Option<Reveal>,
    /// The text revision the last highlight request was for.
    highlight_requested: u64,
    highlighted: Option<Rc<highlight::Highlighted>>,
    pub content_rect: Rect,
}

/// Between tab stops, UTF-8 source and display bytes advance one for one.
fn display(row: &str, mut column: usize) -> (Cow<'_, str>, Vec<(usize, usize)>) {
    if !row.contains('\t') {
        return (Cow::Borrowed(row), Vec::new());
    }
    let mut text = String::with_capacity(row.len() + 8);
    let mut map = Vec::new();
    let mut start = 0;
    for (index, _) in row.match_indices('\t') {
        let run = &row[start..index];
        column += line_cols(run);
        let cols = cluster_cols("\t", column);
        column += cols;
        text.push_str(run);
        text.extend(std::iter::repeat_n(' ', cols));
        start = index + 1;
        if cols > 1 {
            map.push((start, text.len()));
        }
    }
    text.push_str(&row[start..]);
    (Cow::Owned(text), map)
}

fn to_display(map: &[(usize, usize)], source: usize) -> usize {
    let n = map.partition_point(|&(s, _)| s <= source);
    let (s, d) = map[..n].last().copied().unwrap_or_default();
    d + (source - s)
}

fn to_source(map: &[(usize, usize)], display: usize) -> usize {
    let n = map.partition_point(|&(_, d)| d <= display);
    let (s, d) = map[..n].last().copied().unwrap_or_default();
    let source = s + (display - d);
    // A hit inside expanded spaces still refers to the tab's leading edge.
    map.get(n).map_or(source, |&(end, _)| source.min(end - 1))
}

impl SourceEditor {
    pub fn new(
        text: String,
        filename: &str,
        highlight_key: String,
        read_only: bool,
    ) -> SourceEditor {
        SourceEditor {
            buffer: TextBuffer::new(text),
            read_only,
            filename: filename.to_owned(),
            highlight_key,
            focused: false,
            blink: super::Blink::default(),
            scroll: DVec2::default(),
            viewport: Rect::default(),
            char_width: 0.0,
            char_width_size: 0.0,
            layouts: HashMap::new(),
            layouts_key: (u64::MAX, 0, 0, false, 0, false),
            ime_area: Area::Empty,
            ime_id: LiveId::unique().0,
            ime_caret_area: Area::Empty,
            preferred_x: None,
            drag: TextSelectionController::default(),
            touch_caret: None,
            thumb_drag: None,
            touch_scroll: crate::common::widgets::touch_scroll(),
            ime_last: None,
            show_actions: false,
            selection_invalidated: false,
            owns_selection: false,
            handles: None,
            handles_revision: 0,
            touch_handles: false,
            owner_draw_pos: DVec2::default(),
            reveal: None,
            highlight_requested: u64::MAX,
            highlighted: None,
            content_rect: Rect::default(),
        }
    }

    pub fn text(&self) -> &str {
        self.buffer.text()
    }

    /// Replaces the text from the model (reload, remote change), invalidating
    /// selection ownership; no-op when equal.
    pub fn sync_text(&mut self, text: &str) {
        if self.buffer.text() != text {
            self.buffer.set_text(text.to_owned());
            self.ime_last = None;
            self.buffer
                .set_selection(Selection::caret(self.buffer.selection.head));
            // Finish with the next Cx so a pending magnifier is dismissed too.
            self.touch_caret = None;
            self.show_actions = false;
            self.selection_invalidated = true;
            self.touch_handles = false;
        }
    }

    pub fn set_focused(&mut self, cx: &mut Cx, focused: bool) {
        self.focused = focused;
        if !focused {
            self.buffer.end_composition();
            self.ime_last = None;
            self.drag.finish(cx);
            self.blink.disarm(cx);
        }
    }

    pub fn clear_selection(&mut self, cx: &mut Cx) {
        self.cancel_selection_handles(cx);
        if self.owns_selection {
            cx.clear_text_selection(self.ime_area);
        }
        self.owns_selection = false;
        self.buffer
            .set_selection(Selection::caret(self.buffer.selection.head));
        self.touch_caret = None;
        self.thumb_drag = None;
        self.touch_scroll.reset();
        self.show_actions = false;
        self.selection_invalidated = false;
    }

    fn text_action_capabilities(&self) -> TextActionCapabilities {
        self.buffer.text_actions(!self.read_only)
    }

    pub fn location(&self) -> (usize, usize) {
        self.buffer.location(self.buffer.selection.head)
    }

    pub fn line_count(&self) -> usize {
        self.buffer.line_count()
    }

    /// Original `_goToLocation`: selects the line start (or the `line..line_end` range) and
    /// centres the line.
    pub fn go_to(&mut self, line: usize, column: usize, line_end: Option<usize>) {
        self.touch_caret = None;
        let line = line.max(1);
        if !self.read_only {
            match line_end {
                Some(end) if end > line => {
                    let start = self.buffer.offset_at(line, 1);
                    let end = self.buffer.offset_at(end, usize::MAX);
                    self.buffer.set_selection(Selection {
                        anchor: start,
                        head: end,
                    });
                }
                _ => {
                    let offset = self.buffer.offset_at(line, column.max(1));
                    self.buffer.set_selection(Selection::caret(offset));
                }
            }
        }
        self.reveal = Some(Reveal::CenterLine(line - 1));
    }

    pub fn reveal_caret(&mut self) {
        self.reveal = Some(Reveal::Caret);
    }

    /// Selects `start..end` and reveals it (find).
    pub fn select(&mut self, start: usize, end: usize) {
        self.touch_caret = None;
        self.buffer.set_selection(Selection {
            anchor: start,
            head: end,
        });
        self.reveal = Some(Reveal::Caret);
    }

    fn line_height(&self, look: &EditorLook) -> f64 {
        (look.font_size * 1.45).round()
    }

    fn padding(look: &EditorLook) -> (f64, f64, f64, f64) {
        if look.compact {
            (0.0, 0.0, 0.0, 0.0)
        } else {
            (6.0, 16.0, 2.0, 16.0)
        }
    }

    fn gutter(&self, look: &EditorLook) -> f64 {
        if look.compact {
            return 56.0;
        }
        let digits = self.buffer.line_count().to_string().len() as f64;
        (digits * self.char_width).max(20.0).ceil() + 8.0 + 1.0
    }

    fn ensure_char_width(&mut self, cx: &mut Cx, kit: &mut Kit, size: f64) {
        if self.char_width_size != size || self.char_width <= 0.0 {
            let width = kit
                .measure(cx, spec(Font::Mono, size, Vec4::default()), "0000000000")
                .x
                / 10.0;
            self.char_width = width.max(1.0);
            self.char_width_size = size;
        }
    }

    fn ensure_geometry(&mut self, look: &EditorLook, text_width: f64) {
        let cols = if look.wrap {
            ((text_width / self.char_width).floor() as usize).max(1)
        } else {
            0
        };
        if self.buffer.ensure_geometry(cols, look.font_size) {
            self.layouts.clear();
        }
    }

    fn total_rows(&self) -> usize {
        *self.buffer.geometry.prefix.last().unwrap_or(&1)
    }

    /// (line, row within line) of a visual row.
    fn row_to_line(&self, row: usize) -> (usize, usize) {
        let prefix = &self.buffer.geometry.prefix;
        let line = match prefix.binary_search(&row) {
            Ok(mut line) => {
                // Skip lines with zero rows never happen (each line has ≥ 1 row).
                while line + 1 < prefix.len() - 1 && prefix[line + 1] == row {
                    line += 1;
                }
                line
            }
            Err(next) => next - 1,
        };
        let line = line.min(self.buffer.line_count() - 1);
        (line, row - prefix[line])
    }

    /// Byte range (absolute) of a visual row.
    fn row_range(&self, line: usize, row: usize) -> (usize, usize) {
        let starts = self.buffer.geometry.row_starts(line);
        let base = self.buffer.line_start(line);
        let start = base + starts[row.min(starts.len() - 1)];
        let end = match starts.get(row + 1) {
            Some(next) => base + next,
            None => self.buffer.line_end(line),
        };
        (start, end)
    }

    /// The visual row of an absolute offset.
    fn row_of(&self, offset: usize) -> usize {
        let line = self.buffer.line_of(offset);
        let starts = self.buffer.geometry.row_starts(line);
        let within = offset - self.buffer.line_start(line);
        let row = starts.partition_point(|start| *start <= within) - 1;
        self.buffer.geometry.prefix[line] + row
    }

    fn layout_row(
        &mut self,
        cx: &mut Cx,
        kit: &mut Kit,
        look: &EditorLook,
        line: usize,
        row: usize,
        target: RowTarget,
    ) -> RowLayout {
        let (start, end) = self.row_range(line, row);
        let width = self.char_width.max(1.0);
        let mut left = self.scroll.x;
        let mut right = left + self.content_rect.size.x.max(0.0);
        let mut caret = None;
        match target {
            RowTarget::X(x) if x < left || x > right => {
                left = x;
                right = x;
            }
            RowTarget::Offset(at) => caret = Some(at),
            _ => {}
        }
        let cols = (left / width) as usize..(right / width).ceil() as usize;
        let slice = self.buffer.geometry.slice(line, start..end, cols, caret);
        if let Some(cached) = self.layouts.get(&(line, row))
            && cached.slice == slice
        {
            return cached.clone();
        }
        let RowSlice { start, end, column } = slice;
        let (display_text, map) = display(&self.buffer.text()[start..end], column);
        let fg = look.palette.foreground;
        let mut spans = Vec::new();
        let line_start = self.buffer.line_start(line);
        let mut covered = 0;
        if let Some(h) = &self.highlighted {
            let tokens = h.runs(
                line,
                self.buffer.line(line),
                self.buffer.revision,
                start - line_start,
            );
            for &(until, style) in tokens {
                if covered == display_text.len() {
                    break;
                }
                let next = to_display(&map, (line_start + until).min(end) - start);
                if next == covered {
                    continue;
                }
                spans.push(RichSpan {
                    len: next - covered,
                    font: RichFont::Mono,
                    size: look.font_size,
                    color: style.map(|s| look.syntax[s as usize]).unwrap_or(fg),
                });
                covered = next;
            }
        }
        if spans.is_empty() || covered < display_text.len() {
            spans.push(RichSpan {
                len: display_text.len() - covered,
                font: RichFont::Mono,
                size: look.font_size,
                color: fg,
            });
        }
        let laid = kit.layout_rich(cx, &display_text, &spans, None, 1.0);
        let layout = RowLayout {
            slice,
            origin: column as f64 * width,
            laid,
            map: map.into(),
        };
        self.layouts.insert((line, row), layout.clone());
        layout
    }

    fn index_at_x(laid: &LaidoutText, map: &[(usize, usize)], x: f64) -> usize {
        let display = laid
            .rows
            .first()
            .map(|row| row.x_in_lpxs_to_index(x.max(0.0) as f32))
            .unwrap_or(0);
        to_source(map, display)
    }

    /// Offset under a window position (clamped into the text).
    fn offset_at_point(
        &mut self,
        cx: &mut Cx,
        kit: &mut Kit,
        look: &EditorLook,
        abs: DVec2,
    ) -> usize {
        self.ensure_geometry(look, self.content_rect.size.x);
        let line_height = self.line_height(look);
        let (_, top, _, _) = Self::padding(look);
        let rel_y = abs.y - self.content_rect.pos.y + self.scroll.y - top;
        let total = self.total_rows();
        let row = if rel_y < 0.0 {
            0
        } else {
            ((rel_y / line_height) as usize).min(total.saturating_sub(1))
        };
        let (line, within_row) = self.row_to_line(row);
        let x = abs.x - self.content_rect.pos.x + self.scroll.x;
        self.layout_row(cx, kit, look, line, within_row, RowTarget::X(x))
            .index_at_x(x)
    }

    fn caret_point(
        &mut self,
        cx: &mut Cx,
        kit: &mut Kit,
        look: &EditorLook,
        offset: usize,
    ) -> DVec2 {
        let line_height = self.line_height(look);
        let row = self.row_of(offset);
        let (line, within_row) = self.row_to_line(row);
        let layout = self.layout_row(cx, kit, look, line, within_row, RowTarget::Offset(offset));
        dvec2(layout.x_at(offset, self.buffer.selection), row as f64 * line_height)
    }

    fn scroll_bounds(&self, look: &EditorLook) -> DVec2 {
        let (_, top, _, bottom) = Self::padding(look);
        let content_h = top + self.total_rows() as f64 * self.line_height(look) + bottom;
        let content_w = self.buffer.geometry.max_cols as f64 * self.char_width + 2.0;
        dvec2(
            if look.wrap {
                0.0
            } else {
                (content_w - self.content_rect.size.x).max(0.0)
            },
            (content_h - self.content_rect.size.y).max(0.0),
        )
    }

    fn clamp_scroll(&mut self, look: &EditorLook) {
        let max = self.scroll_bounds(look);
        self.scroll.x = self.scroll.x.clamp(0.0, max.x);
        self.scroll.y = self.scroll.y.clamp(0.0, max.y);
    }

    /// Draws the editor into `area`; caret blink only updates retained paint.
    /// `ime_area` owns keyboard focus; the caret has separate IME avoidance geometry.
    pub fn draw(
        &mut self,
        cx: &mut Cx2d,
        kit: &mut Kit,
        area: Rect,
        look: &EditorLook,
        ime_area: Area,
    ) {
        self.ime_area = ime_area;
        if self.selection_invalidated {
            self.cancel_selection_handles(cx);
            if self.owns_selection {
                cx.clear_text_selection(self.ime_area);
            }
            self.owns_selection = false;
            self.selection_invalidated = false;
        }
        self.owner_draw_pos = ime_area.rect(cx).pos;
        if self.handles_revision != self.buffer.revision || !self.focused {
            self.drag.finish(cx);
            if let Some(handles) = self.handles.as_mut() {
                handles.cancel(cx);
            }
        }
        self.handles_revision = self.buffer.revision;
        let p = look.palette;
        self.ensure_char_width(cx, kit, look.font_size);
        let gutter = self.gutter(look);
        let (left, top, right, bottom) = Self::padding(look);
        let content = rect(
            area.pos.x + gutter + left,
            area.pos.y,
            area.size.x - gutter - left - right,
            area.size.y,
        );
        if self.content_rect != content || self.viewport != area {
            self.touch_caret = None;
        }
        self.content_rect = content;
        self.viewport = area;
        self.ensure_geometry(look, content.size.x);
        // Highlight the newest text (worker; debounced by one in-flight job per editor).
        if look.highlighting
            && self.highlight_requested != self.buffer.revision
            && highlight::request(
                &self.highlight_key,
                self.buffer.revision,
                self.buffer.snapshot(),
                &self.filename,
            )
        {
            self.highlight_requested = self.buffer.revision;
        }
        self.highlighted = if look.highlighting {
            highlight::result(&self.highlight_key)
        } else {
            None
        };
        let style_key = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            look.font_size.to_bits().hash(&mut hasher);
            for color in look.syntax.iter().chain(std::iter::once(&p.foreground)) {
                for channel in [color.x, color.y, color.z, color.w] {
                    channel.to_bits().hash(&mut hasher);
                }
            }
            hasher.finish()
        };
        let key = (
            self.buffer.revision,
            self.highlighted
                .as_ref()
                .map(|h| h.revision)
                .unwrap_or(u64::MAX),
            style_key,
            look.highlighting,
            self.buffer.geometry.cols,
            look.wrap,
        );
        if key != self.layouts_key {
            self.layouts.clear();
            self.layouts_key = key;
        }
        let line_height = self.line_height(look);
        // Pending reveal.
        if let Some(reveal) = self.reveal.take() {
            match reveal {
                Reveal::Caret => {
                    let point = self.caret_point(cx, kit, look, self.buffer.selection.head);
                    let y = point.y + top;
                    if y < self.scroll.y {
                        self.scroll.y = y;
                    } else if y + line_height > self.scroll.y + content.size.y {
                        self.scroll.y = y + line_height - content.size.y;
                    }
                    if !look.wrap {
                        if point.x < self.scroll.x {
                            self.scroll.x = (point.x - 20.0).max(0.0);
                        } else if point.x > self.scroll.x + content.size.x - 4.0 {
                            self.scroll.x = point.x - content.size.x + 24.0;
                        }
                    }
                }
                Reveal::CenterLine(line) => {
                    let line = line.min(self.buffer.line_count() - 1);
                    let y = top + self.buffer.geometry.prefix[line] as f64 * line_height;
                    self.scroll.y = y + line_height / 2.0 - content.size.y / 2.0;
                }
            }
        }
        self.clamp_scroll(look);

        cx.begin_turtle(Walk::abs_rect(area), Layout::default());
        let total = self.total_rows();
        let first = (((self.scroll.y - top) / line_height).floor().max(0.0)) as usize;
        let visible = (content.size.y / line_height).ceil() as usize + 2;
        let last = (first + visible).min(total);
        // Layouts stay for the visible rows, a screen above and below, and the caret row.
        let head_row = self.row_of(self.buffer.selection.head);
        let keep = first.saturating_sub(visible)..last + visible;
        let prefix = &self.buffer.geometry.prefix;
        self.layouts.retain(|&(line, row), _| {
            prefix
                .get(line)
                .is_some_and(|before| keep.contains(&(before + row)) || before + row == head_row)
        });
        let sel = self.buffer.selection;
        if self.focused && !self.owns_selection && !sel.is_empty() && cx.has_key_focus(ime_area) {
            cx.claim_text_selection(ime_area);
            self.owns_selection = true;
        }
        let selection_color = with_alpha(p.accent, 0.35);
        let mut caret_rect = None;
        let mut action_anchor = None;
        let active_line = self.buffer.line_of(sel.head);
        let mut numbers: Vec<(usize, f64)> = Vec::new();
        // Scrolled text and selection must not paint into the gutter, even
        // when its background is batched below a later glyph atlas page.
        let body = rect(
            area.pos.x + gutter,
            area.pos.y,
            area.size.x - gutter,
            area.size.y,
        );
        cx.begin_turtle(Walk::abs_rect(body), Layout::default());
        for row in first..last {
            let (line, within_row) = self.row_to_line(row);
            let y = content.pos.y + top + row as f64 * line_height - self.scroll.y;
            let layout = self.layout_row(cx, kit, look, line, within_row, RowTarget::Viewport);
            let RowSlice { start, end, .. } = layout.slice;
            let x0 = content.pos.x - self.scroll.x;
            // Selection under the text.
            let (a, b) = (sel.start(), sel.end());
            if !(sel.is_empty() || b < start || a > end || b == start) {
                let (ra, rb) = (a.max(start), b.min(end));
                let xa = layout.x_at(ra, sel);
                let mut xb = layout.x_at(rb, sel);
                // A selected line break shows as a char-wide tail.
                if b > end && end == self.buffer.line_end(line) {
                    xb += self.char_width * 0.5;
                }
                if xb > xa {
                    kit.fill(
                        cx,
                        rect(x0 + xa, y, xb - xa, line_height),
                        selection_color,
                        0.0,
                    );
                    let visible = rect(x0 + xa, y, xb - xa, line_height)
                        .clip((content.pos, content.pos + content.size));
                    if action_anchor.is_none() && visible.size.x > 0.0 && visible.size.y > 0.0 {
                        action_anchor = Some(visible);
                    }
                }
            }
            let text_h = layout.laid.size_in_lpxs.height as f64;
            kit.draw_rich(
                cx,
                dvec2(x0 + layout.origin, y + (line_height - text_h) / 2.0),
                &layout.laid,
            );
            if within_row == 0 {
                numbers.push((line, y));
            }
            if self.focused && !self.read_only {
                let head = sel.head;
                let at_row_end = head == end && (end == self.buffer.line_end(line));
                if head >= start && (head < end || at_row_end) {
                    let x = layout.x_at(head, sel);
                    caret_rect = Some(rect(x0 + x, y, 2.0, line_height));
                }
            }
        }
        if let Some(offset) = self.drag.drop_at() {
            let point = self.caret_point(cx, kit, look, offset);
            let pos = content.pos + point + dvec2(0.0, top) - self.scroll;
            kit.fill(cx, rect(pos.x, pos.y, 2.0, line_height), p.accent, 0.0);
        }
        if let Some(caret) = caret_rect.filter(|_| !self.drag.is_moving_text()) {
            self.blink.draw(cx, &mut kit.painter, caret, p.foreground);
            // Keep KeyboardView avoidance local to the caret, not the entire pane.
            cx.add_aligned_rect_area(&mut self.ime_caret_area, caret);
            self.update_text_input(cx);
            cx.show_text_ime_caret(
                self.ime_caret_area,
                Rect {
                    pos: dvec2(0.0, 0.0),
                    size: caret.size,
                },
            );
        } else {
            self.blink.disarm(cx);
        }
        if self.focused
            && TextInteraction::is_mobile()
            && !self
                .handles
                .as_ref()
                .is_some_and(TextSelectionHandles::is_dragging)
            && (self.show_actions || (self.owns_selection && cx.text_actions_active(self.ime_area)))
        {
            self.show_actions = false;
            let anchor = action_anchor
                .or(caret_rect)
                .or_else(|| {
                    // Read-only lines have no painted caret. A hold on an empty
                    // line can still offer Select All for the rest of the file.
                    if !self.read_only || !sel.is_empty() || self.buffer.is_empty() {
                        return None;
                    }
                    let point = self.caret_point(cx, kit, look, sel.head);
                    let pos = content.pos + point + dvec2(0.0, top) - self.scroll;
                    Some(rect(pos.x, pos.y, 2.0, line_height))
                })
                .map(|r| r.clip((content.pos, content.pos + content.size)));
            if let Some(anchor) = anchor.filter(|r| r.size.x > 0.0 && r.size.y > 0.0) {
                cx.show_text_actions(self.ime_area, anchor, self.text_action_capabilities());
            } else {
                cx.clear_text_selection(self.ime_area);
                cx.claim_text_selection(self.ime_area);
            }
        }
        cx.end_turtle();
        kit.fill(
            cx,
            rect(area.pos.x, area.pos.y, gutter, area.size.y),
            p.surface0,
            0.0,
        );
        if !look.compact {
            kit.vline(
                cx,
                area.pos.x + gutter - 1.0,
                area.pos.y,
                area.size.y,
                p.border,
            );
        }
        let number_padding = if look.compact { 12.0 } else { 3.0 };
        let right_edge =
            area.pos.x + gutter - if look.compact { 0.0 } else { 1.0 } - number_padding;
        for (line, y) in numbers {
            let color = if !look.compact && line == active_line {
                p.foreground
            } else {
                p.muted
            };
            let label = (line + 1).to_string();
            let s = spec(Font::Mono, look.font_size, color);
            let width = kit.measure(cx, s, &label).x;
            kit.text_in(
                cx,
                rect(right_edge - width, y, width + 1.0, line_height),
                s,
                &label,
                0.0,
            );
        }
        // Scroll thumb.
        let content_h = top + total as f64 * line_height + bottom;
        if content_h > area.size.y + 1.0 {
            let ratio = area.size.y / content_h;
            let thumb_h = (area.size.y * ratio).max(24.0);
            let max_scroll = content_h - area.size.y;
            let thumb_y =
                area.pos.y + (area.size.y - thumb_h) * (self.scroll.y / max_scroll).clamp(0.0, 1.0);
            kit.fill(
                cx,
                rect(area.pos.x + area.size.x - 6.0, thumb_y, 4.0, thumb_h),
                with_alpha(p.muted, 0.35),
                2.0,
            );
        }
        cx.end_turtle();
        if self.focused && self.touch_handles {
            let anchor = self.caret_point(cx, kit, look, sel.anchor);
            let cursor = self.caret_point(cx, kit, look, sel.head);
            let origin = content.pos + dvec2(0.0, top) - self.scroll;
            self.handles
                .get_or_insert_with(|| TextSelectionHandles::new(cx))
                .draw(
                    cx,
                    self.ime_area,
                    content,
                    rect(origin.x + anchor.x, origin.y + anchor.y, 2.0, line_height),
                    rect(origin.x + cursor.x, origin.y + cursor.y, 2.0, line_height),
                    sel.is_empty(),
                    !self.read_only,
                );
        }
    }

    pub fn scroll_by(&mut self, look: &EditorLook, delta: DVec2) {
        let max = self.scroll_bounds(look);
        self.scroll.x = (self.scroll.x + delta.x).clamp(0.0, max.x);
        self.touch_scroll
            .apply_delta(&mut self.scroll.y, delta.y, max.y);
    }

    pub fn animate_scroll(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        look: &EditorLook,
        enabled: bool,
    ) -> bool {
        if !enabled {
            self.touch_scroll.reset();
            return false;
        }
        let Some(delta) = self.touch_scroll.frame(cx, event) else {
            return false;
        };
        let before = self.scroll;
        self.scroll_by(look, dvec2(0.0, delta));
        self.scroll != before
    }

    /// The vertical thumb rect (for drags).
    fn thumb(&self, look: &EditorLook) -> Option<(Rect, f64)> {
        let (_, top, _, bottom) = Self::padding(look);
        let area = self.viewport;
        let content_h = top + self.total_rows() as f64 * self.line_height(look) + bottom;
        if content_h <= area.size.y + 1.0 {
            return None;
        }
        let thumb_h = (area.size.y * area.size.y / content_h).max(24.0);
        let max_scroll = content_h - area.size.y;
        let thumb_y =
            area.pos.y + (area.size.y - thumb_h) * (self.scroll.y / max_scroll).clamp(0.0, 1.0);
        Some((
            rect(area.pos.x + area.size.x - 10.0, thumb_y, 10.0, thumb_h),
            max_scroll / (area.size.y - thumb_h).max(1.0),
        ))
    }

    fn update_text_input(&self, cx: &mut Cx) {
        if !self.read_only {
            cx.update_text_input(
                self.ime_area,
                self.ime_id,
                self.buffer.text(),
                self.buffer.selection.anchor,
                self.buffer.selection.head,
                false,
                false,
                false,
            );
        }
    }

    fn selection_viewport(&self, cx: &Cx) -> (DVec2, Rect) {
        cx.text_selection_viewport(self.ime_area, self.owner_draw_pos, self.content_rect)
    }

    pub fn cancel_selection_handles(&mut self, cx: &mut Cx) {
        self.drag.finish(cx);
        self.show_actions = false;
        if let Some(handles) = self.handles.as_mut() {
            handles.cancel(cx);
        }
        self.touch_handles = false;
    }

    pub fn handle_selection_handles(
        &mut self,
        cx: &mut Cx,
        kit: &mut Kit,
        look: &EditorLook,
        event: &Event,
    ) -> bool {
        if self.selection_invalidated
            || !self.focused
            || self.handles_revision != self.buffer.revision
        {
            self.cancel_selection_handles(cx);
            return false;
        }
        if self.drag.is_active() {
            let (shift, viewport) = self.selection_viewport(cx);
            if let Some((point, delta)) = self.drag.frame(cx, event, viewport) {
                let old_scroll = self.scroll;
                self.scroll += delta;
                self.clamp_scroll(look);
                if self.scroll == old_scroll {
                    self.drag.stop_scroll();
                    return false;
                }
                let selection = self.buffer.selection;
                let offset = self.offset_at_point(cx, kit, look, point - shift);
                self.buffer.extend_pointer(&mut self.drag, offset);
                if self.buffer.selection != selection {
                    self.blink.restart(cx);
                    self.update_text_input(cx);
                }
                return true;
            }
        }
        let Some(action) = self
            .handles
            .as_mut()
            .and_then(|handles| handles.handle_event(cx, event, self.ime_area))
        else {
            return false;
        };
        self.touch_scroll.reset();
        self.touch_caret = None;
        self.thumb_drag = None;
        self.drag.finish(cx);
        self.preferred_x = None;
        self.ime_last = None;
        self.reveal = None;
        self.show_actions = false;
        if action.phase != TextHandlePhase::Cancel {
            self.scroll += action.scroll;
            self.clamp_scroll(look);
            let (shift, _) = self.selection_viewport(cx);
            let offset = self.offset_at_point(cx, kit, look, action.abs - shift);
            self.buffer.move_selection_handle(action.endpoint, offset);
            self.blink.restart(cx);
            self.update_text_input(cx);
            self.show_actions =
                action.phase == TextHandlePhase::End && TextInteraction::is_mobile();
        }
        true
    }

    pub fn cancel_touch_focus(&mut self) {
        self.touch_caret = None;
    }

    pub fn wants_touch_focus(&self, hit: &Hit) -> bool {
        match hit {
            Hit::FingerUp(fe) => {
                self.touch_caret == Some((fe.digit_id, self.buffer.revision))
                    && fe.is_over
                    && fe.was_tap()
                    && self.viewport.contains(fe.abs)
            }
            Hit::FingerLongPress(fe) => {
                self.touch_caret == Some((fe.digit_id, self.buffer.revision))
                    && self.viewport.contains(fe.abs)
            }
            _ => false,
        }
    }

    pub fn observe_event(&mut self, event: &Event) {
        if matches!(event, Event::KeyFocus(_)) {
            self.touch_caret = None;
        }
        if matches!(event, Event::TouchUpdate(update) if update.cancelled)
            || matches!(
                event,
                Event::Pause | Event::Background | Event::Shutdown | Event::AppLostFocus
            )
        {
            self.touch_caret = None;
            self.thumb_drag = None;
            self.touch_scroll.reset();
            self.show_actions = false;
        }
    }

    fn claim_pointer(&mut self, cx: &mut Cx) {
        cx.claim_text_selection(self.ime_area);
        self.owns_selection = true;
        self.show_actions = false;
        self.preferred_x = None;
        self.ime_last = None;
        self.reveal = None;
    }

    /// Pointer and keyboard input already routed to the editor.
    pub fn handle_hit(
        &mut self,
        cx: &mut Cx,
        kit: &mut Kit,
        look: &EditorLook,
        hit: &Hit,
    ) -> EditorResult {
        if self.selection_invalidated {
            self.cancel_selection_handles(cx);
            if self.owns_selection {
                cx.clear_text_selection(self.ime_area);
            }
            self.owns_selection = false;
            self.selection_invalidated = false;
        }
        let mut result = EditorResult::default();
        let before = (self.buffer.revision, self.buffer.selection);
        match hit {
            Hit::FingerDown(fe) if fe.device.mouse_button().is_some_and(|b| b.is_secondary()) => {
                self.cancel_selection_handles(cx);
                self.touch_scroll.reset();
                self.touch_caret = None;
                self.thumb_drag = None;
                let offset = self.offset_at_point(cx, kit, look, fe.abs);
                self.claim_pointer(cx);
                self.buffer.context_click(offset);
                let (shift, _) = self.selection_viewport(cx);
                cx.show_text_context_menu(
                    self.ime_area,
                    fe.abs + shift,
                    self.text_action_capabilities(),
                );
            }
            Hit::FingerDown(fe) if fe.device.is_primary_hit() => {
                if fe.device.is_touch() {
                    self.drag.finish(cx);
                } else {
                    self.cancel_selection_handles(cx);
                }
                self.touch_scroll.reset();
                self.touch_caret = None;
                if let Some((thumb, _)) = self.thumb(look)
                    && thumb.contains(fe.abs)
                {
                    self.thumb_drag = Some((fe.abs.y, self.scroll.y));
                    return result;
                }
                self.touch_scroll.handle_hit(hit);
                if fe.device.is_touch() {
                    self.touch_caret = Some((fe.digit_id, self.buffer.revision));
                    return result;
                }
                let offset = self.offset_at_point(cx, kit, look, fe.abs);
                let (shift, _) = self.selection_viewport(cx);
                self.claim_pointer(cx);
                self.handles_revision = self.buffer.revision;
                self.buffer.begin_mouse_pointer(
                    &mut self.drag,
                    fe,
                    shift,
                    offset,
                    !self.read_only && self.content_rect.contains(fe.abs),
                );
            }
            Hit::FingerMove(fe) => {
                if fe.device.is_touch() && (!fe.is_over || !self.viewport.contains(fe.abs)) {
                    self.touch_caret = None;
                }
                if let Some((start_y, start_scroll)) = self.thumb_drag {
                    if let Some((_, ratio)) = self.thumb(look) {
                        self.scroll.y = start_scroll + (fe.abs.y - start_y) * ratio;
                        self.clamp_scroll(look);
                    }
                    return result;
                }
                if let Some(dy) = self.touch_scroll.handle_hit(hit) {
                    self.touch_caret = None;
                    self.scroll_by(look, dvec2(0.0, dy));
                    return result;
                }
                if self.drag.is_active() {
                    let (shift, viewport) = self.selection_viewport(cx);
                    if let Some(point) = self.drag.pointer(cx, fe.abs + shift, viewport) {
                        self.show_actions = false;
                        let offset = self.offset_at_point(cx, kit, look, point - shift);
                        self.buffer.extend_pointer(&mut self.drag, offset);
                    }
                }
            }
            Hit::FingerUp(fe) => {
                self.touch_scroll.release(fe.time);
                if self.drag.is_moving_text()
                    && self.focused
                    && self.ime_area.is_valid(cx)
                    && self.viewport.contains(fe.abs)
                    && !self.read_only
                    && self
                        .buffer
                        .release_move(cx, &mut self.drag, fe, self.handles_revision)
                {
                    self.reveal = Some(Reveal::Caret);
                } else if self.wants_touch_focus(hit) {
                    self.touch_handles = TextInteraction::is_mobile();
                    let offset = self.offset_at_point(cx, kit, look, fe.abs);
                    cx.clear_text_selection(self.ime_area);
                    self.claim_pointer(cx);
                    self.buffer.place_pointer(
                        offset,
                        TextSelectionUnit::from_taps(fe.tap_count),
                        false,
                    );
                    if TextInteraction::is_mobile() && !self.buffer.selection.is_empty() {
                        self.show_actions = true;
                    }
                }
                self.touch_caret = None;
                if TextInteraction::is_mobile() && self.drag.is_touch() {
                    self.show_actions = true;
                }
                self.drag.finish(cx);
                self.thumb_drag = None;
            }
            Hit::FingerLongPress(fe) if self.wants_touch_focus(hit) => {
                self.touch_handles = TextInteraction::is_mobile();
                self.touch_scroll.reset();
                self.touch_caret = None;
                let offset = self.offset_at_point(cx, kit, look, fe.abs);
                let unit = TextSelectionUnit::Word;
                self.claim_pointer(cx);
                let initial = self.buffer.place_pointer(offset, unit, false);
                let (shift, _) = self.selection_viewport(cx);
                self.drag.begin(fe.abs + shift, true, unit, initial);
                self.show_actions = TextInteraction::is_mobile();
                if !self.show_actions {
                    cx.show_text_context_menu(
                        self.ime_area,
                        fe.abs + shift,
                        self.text_action_capabilities(),
                    );
                }
            }
            Hit::FingerScroll(fe) => {
                self.touch_scroll.reset();
                // Shift+wheel already arrives as `delta.x` from the platform layer.
                self.scroll_by(look, fe.scroll);
            }
            Hit::KeyDown(ke) => self.handle_key(cx, kit, look, ke),
            Hit::TextIme(edit) if !self.read_only => {
                self.buffer.apply_ime(edit, false);
                if self.drag.is_moving_text()
                    && (self.buffer.is_composing() || self.buffer.selection != before.1)
                {
                    self.drag.finish(cx);
                }
                self.ime_last = None;
                self.preferred_x = None;
                self.reveal = Some(Reveal::Caret);
            }
            Hit::TextInput(te) => {
                if !self.read_only && !te.input.is_empty() {
                    let text = normalize_input_lines(&te.input, false);
                    let replaced = if te.replace_last { self.ime_last } else { None };
                    let start = match replaced {
                        Some((a, b)) => {
                            self.buffer.replace(a, b, &text, EditKind::Other);
                            a
                        }
                        None => {
                            let start = self.buffer.selection.start();
                            let kind = if te.was_paste || text.chars().nth(1).is_some() {
                                EditKind::Other
                            } else {
                                EditKind::Insert
                            };
                            self.buffer.insert(&text, kind);
                            start
                        }
                    };
                    self.ime_last = Some((start, start + text.len()));
                    self.preferred_x = None;
                    self.reveal = Some(Reveal::Caret);
                }
            }
            Hit::TextCopy(ce) if !self.buffer.selection.is_empty() => {
                *ce.response.borrow_mut() = Some(self.buffer.selected_text().to_owned());
            }
            Hit::TextCut(ce) if !self.read_only && !self.buffer.selection.is_empty() => {
                *ce.response.borrow_mut() = Some(self.buffer.selected_text().to_owned());
                self.buffer.insert("", EditKind::Other);
                self.ime_last = None;
                self.preferred_x = None;
                self.reveal = Some(Reveal::Caret);
            }
            Hit::KeyFocusLost(_) => {
                self.set_focused(cx, false);
                self.clear_selection(cx);
            }
            _ => {}
        }
        result.text_changed = self.buffer.revision != before.0;
        if result.text_changed {
            self.drag.finish(cx);
        }
        result.selection_changed = self.buffer.selection != before.1;
        if result.selection_changed && !self.buffer.selection.is_empty() {
            cx.claim_text_selection(self.ime_area);
            self.owns_selection = true;
        }
        if self.focused && (result.text_changed || result.selection_changed) {
            self.blink.restart(cx);
        }
        if self.focused {
            self.update_text_input(cx);
        }
        result
    }

    fn row_move(
        &mut self,
        cx: &mut Cx,
        kit: &mut Kit,
        look: &EditorLook,
        rows: isize,
        extend: bool,
    ) {
        self.ensure_geometry(look, self.content_rect.size.x);
        let head = self.buffer.selection.head;
        let point = self.caret_point(cx, kit, look, head);
        let x = *self.preferred_x.get_or_insert(point.x);
        let row = self.row_of(head) as isize + rows;
        let total = self.total_rows() as isize;
        let target = if row < 0 {
            0
        } else if row >= total {
            self.buffer.len()
        } else {
            let (line, within) = self.row_to_line(row as usize);
            self.layout_row(cx, kit, look, line, within, RowTarget::X(x))
                .index_at_x(x)
        };
        let preferred = self.preferred_x;
        self.buffer.move_head(target, extend);
        self.preferred_x = preferred;
    }

    fn handle_key(&mut self, cx: &mut Cx, kit: &mut Kit, look: &EditorLook, ke: &KeyEvent) {
        let m = ke.modifiers;
        // The copy modifier can change while the mouse is held.
        if matches!(
            ke.key_code,
            KeyCode::Control | KeyCode::Logo | KeyCode::Shift | KeyCode::Alt
        ) || self.buffer.is_composing()
        {
            return;
        }
        let extend = m.shift;
        let editable = !self.read_only;
        let plain = !m.alt && !m.control && !m.logo;
        let mut keep_preferred = false;
        self.cancel_selection_handles(cx);
        if let Some(shortcut) = TextEditShortcut::resolve(ke.key_code, m) {
            self.touch_caret = None;
            self.buffer.handle_shortcut(shortcut, editable);
            if matches!(shortcut, TextEditShortcut::SelectAll) {
                self.touch_handles = TextInteraction::is_mobile();
                self.show_actions = self.touch_handles && !self.buffer.selection.is_empty();
                self.preferred_x = None;
                self.ime_last = None;
                return;
            }
        } else if let Some(command) =
            TextInputKeyCommand::resolve(ke.key_code, m, cfg!(target_vendor = "apple"))
        {
            match command {
                TextInputKeyCommand::Move(TextInputMotion::Up | TextInputMotion::Down) => {
                    self.row_move(
                        cx,
                        kit,
                        look,
                        if ke.key_code == KeyCode::ArrowUp {
                            -1
                        } else {
                            1
                        },
                        extend,
                    );
                    keep_preferred = true;
                }
                _ => self.buffer.handle_edit_key(command, extend, editable),
            }
        } else {
            match ke.key_code {
                KeyCode::PageUp | KeyCode::PageDown if plain => {
                    let rows = (self.content_rect.size.y / self.line_height(look))
                        .floor()
                        .max(1.0) as isize;
                    let rows = if ke.key_code == KeyCode::PageUp {
                        -rows
                    } else {
                        rows
                    };
                    self.scroll_by(look, dvec2(0.0, rows as f64 * self.line_height(look)));
                    self.row_move(cx, kit, look, rows, extend);
                    keep_preferred = true;
                }
                KeyCode::ReturnKey | KeyCode::NumpadEnter if editable && plain => {
                    self.buffer.insert("\n", EditKind::Other);
                }
                KeyCode::Tab if editable && plain && !m.shift => {
                    self.buffer.insert("\t", EditKind::Insert);
                }
                _ => return,
            }
        }
        if !keep_preferred {
            self.preferred_x = None;
        }
        self.ime_last = None;
        self.reveal = Some(Reveal::Caret);
    }

    pub fn forget(&self) {
        highlight::forget(&self.highlight_key);
    }
}

#[cfg(test)]
mod tests {
    use super::super::geometry::wrap_line;
    use super::*;
    use makepad_widgets::makepad_draw::event::TextImeEvent;

    fn source_look() -> EditorLook {
        EditorLook {
            font_size: 14.0,
            compact: true,
            wrap: false,
            highlighting: false,
            syntax: [Vec4::default(); 20],
            palette: crate::theme::current_palette(),
        }
    }

    fn paste(text: &str) -> Hit {
        Hit::TextInput(TextInputEvent {
            input: text.into(),
            replace_last: false,
            was_paste: true,
        })
    }

    #[test]
    fn source_touch_does_not_focus_or_move_selection_before_release() {
        use super::super::field::touch_tests::{cancel, down, moved_out, up};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut kit = Kit::new(&mut cx);
        let look = source_look();
        for transition in 0..8 {
            let mut editor =
                SourceEditor::new("한글 text".into(), "test.txt", "touch".into(), false);
            editor.viewport = rect(0.0, 0.0, 100.0, 100.0);
            editor.select(0, "한글".len());
            let selected = editor.buffer.selection;
            editor.handle_hit(&mut cx, &mut kit, &look, &down());
            assert!(!editor.focused);
            assert_eq!(editor.buffer.selection, selected);
            assert!(editor.wants_touch_focus(&Hit::FingerUp(up())));
            let mut release = up();
            match transition {
                0 => release.abs.x = -1.0,
                1 => {
                    editor.handle_hit(&mut cx, &mut kit, &look, &moved_out());
                }
                2 => editor.observe_event(&cancel()),
                3 => editor.sync_text("new model"),
                4 => editor.observe_event(&Event::KeyFocus(KeyFocusEvent {
                    prev: Area::Empty,
                    focus: Area::Empty,
                })),
                5 => editor.viewport.pos.x = 20.0,
                6 => release.tap_cancelled = true,
                _ => editor.buffer.insert("model edit", EditKind::Other),
            }
            let selection = editor.buffer.selection;
            assert!(!editor.wants_touch_focus(&Hit::FingerUp(release.clone())));
            editor.handle_hit(&mut cx, &mut kit, &look, &Hit::FingerUp(release));
            assert!(!editor.focused);
            assert_eq!(editor.buffer.selection, selection);
        }
    }

    #[test]
    fn source_paste_normalizes_bare_cr_and_crlf_as_one_undoable_edit() {
        let mut editor = SourceEditor::new("old".into(), "test.txt", "paste".into(), false);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut kit = Kit::new(&mut cx);
        let look = source_look();
        editor.handle_hit(
            &mut cx,
            &mut kit,
            &look,
            &Hit::KeyDown(KeyEvent {
                key_code: KeyCode::KeyA,
                modifiers: KeyModifiers {
                    control: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        let result = editor.handle_hit(&mut cx, &mut kit, &look, &paste("가\r나\r\n다\n"));
        assert!(result.text_changed);
        assert_eq!(editor.text(), "가\n나\n다\n");
        assert_eq!(editor.line_count(), 4);
        assert!(editor.buffer.undo());
        assert_eq!(editor.buffer.selected_text(), "old");
    }

    #[test]
    fn losing_focus_releases_source_composition_for_keyboard_navigation() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut editor = SourceEditor::new(String::new(), "test.txt", "ime".into(), false);
        editor.set_focused(&mut cx, true);
        editor.buffer.apply_ime(
            &TextImeEvent::new(1, 1, "한".into(), (1, 1), Some((0, 1))),
            false,
        );
        assert!(editor.buffer.is_composing());
        editor.set_focused(&mut cx, false);
        editor.set_focused(&mut cx, true);
        editor
            .buffer
            .handle_edit_key(TextInputKeyCommand::Move(TextInputMotion::Left), true, true);
        assert_eq!(editor.buffer.selected_text(), "한");
    }

    #[test]
    fn native_text_actions_respect_read_only_and_empty_selection() {
        let mut editor =
            SourceEditor::new("한글 text".into(), "test.txt", "text-actions".into(), true);
        editor.select(0, "한글".len());
        let actions = editor.text_action_capabilities();
        assert!(actions.copy && actions.select_all);
        assert!(!actions.cut && !actions.paste);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut kit = Kit::new(&mut cx);
        let look = source_look();
        let clip = TextClipboardEvent {
            response: Rc::default(),
        };
        let cut = Hit::TextCut(clip.clone());
        for hit in [&cut, &paste("replacement")] {
            let result = editor.handle_hit(&mut cx, &mut kit, &look, hit);
            assert!(!result.text_changed);
        }
        assert!(clip.response.borrow().is_none());
        editor.handle_hit(&mut cx, &mut kit, &look, &Hit::TextCopy(clip.clone()));
        assert_eq!(clip.response.take().as_deref(), Some("한글"));
        assert_eq!(editor.buffer.selected_text(), "한글");

        editor.read_only = false;
        let actions = editor.text_action_capabilities();
        assert!(actions.copy && actions.cut && actions.paste);
        assert!(
            editor
                .handle_hit(&mut cx, &mut kit, &look, &cut)
                .text_changed
        );
        assert_eq!(clip.response.take().as_deref(), Some("한글"));
        assert_eq!(editor.text(), " text");
        let actions = editor.text_action_capabilities();
        assert!(!actions.copy && !actions.cut);
        assert!(actions.paste && actions.select_all);
        editor.buffer.undo();
        assert_eq!(editor.text(), "한글 text");
    }

    #[test]
    fn model_replacement_invalidates_selection_without_breaking_unicode() {
        let mut editor =
            SourceEditor::new("한글 text".into(), "test.txt", "replacement".into(), false);
        editor.select(0, "한글".len());
        editor.drag.begin(
            DVec2::default(),
            true,
            TextSelectionUnit::Word,
            (0, "한글".len()),
        );
        editor.show_actions = true;
        editor.sync_text("한글 text");
        assert_eq!(editor.buffer.selected_text(), "한글");
        assert!(editor.show_actions);

        editor.sync_text("새 문서");
        assert!(editor.buffer.selection.is_empty());
        assert!(editor.text().is_char_boundary(editor.buffer.selection.head));
        assert!(!editor.show_actions);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut kit = Kit::new(&mut cx);
        editor.handle_selection_handles(&mut cx, &mut kit, &source_look(), &Event::Signal);
        assert!(!editor.drag.is_active());
    }

    #[test]
    fn source_mouse_drop_preserves_unicode_selection_and_is_one_undoable_edit() {
        use super::super::field::touch_tests::{down, moved_out, up};
        if TextInteraction::is_mobile() {
            return;
        }
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut kit = Kit::new(&mut cx);
        let look = source_look();
        let list = DrawList::new(&mut cx);
        let frame = rect(0.0, 0.0, 200.0, 180.0);
        cx.draw_lists[list.id()].rect_areas.push(CxRectArea {
            rect: frame,
            draw_clip: (frame.pos, frame.pos + frame.size),
        });
        let area = Area::Rect(RectArea {
            draw_list_id: list.id(),
            rect_id: 0,
            redraw_id: cx.draw_lists[list.id()].redraw_id,
        });
        let original = "가\n\nmiddle\n\nend";
        let selected = "가\n\n";
        let start = dvec2(5.0, 25.0);
        let target = dvec2(5.0, 65.0);
        let mouse = DigitDevice::Mouse {
            button: MouseButton::PRIMARY,
        };
        let Hit::FingerDown(mut press) = down() else {
            unreachable!()
        };
        press.abs = start;
        press.tap_count = 1;
        press.device = mouse.clone();
        let Hit::FingerMove(mut motion) = moved_out() else {
            unreachable!()
        };
        motion.abs_start = start;
        motion.abs = target;
        motion.device = mouse.clone();
        let mut release = up();
        release.abs_start = start;
        release.abs = target;
        release.device = mouse;
        let editor = || {
            let mut editor = SourceEditor::new(original.into(), "test.txt", "drop".into(), false);
            editor.content_rect = frame;
            editor.viewport = frame;
            editor.ime_area = area;
            editor.focused = true;
            editor.select(selected.len(), 0);
            editor
        };
        let mut click = editor();
        click.handle_hit(&mut cx, &mut kit, &look, &Hit::FingerDown(press.clone()));
        assert_eq!(click.buffer.selected_text(), selected);
        let mut up = release.clone();
        up.abs = start;
        click.handle_hit(&mut cx, &mut kit, &look, &Hit::FingerUp(up));
        assert_eq!(click.buffer.selection, Selection::caret("가\n".len()));
        assert!(!click.buffer.undo());

        let mut shift = editor();
        let mut extend = press.clone();
        extend.modifiers.shift = true;
        shift.handle_hit(&mut cx, &mut kit, &look, &Hit::FingerDown(extend));
        shift.handle_hit(&mut cx, &mut kit, &look, &Hit::FingerMove(motion.clone()));
        assert_eq!(shift.buffer.selected_text(), "middle\n");

        for copy in [false, true] {
            let mut editor = editor();
            let before = editor.buffer.selection;
            editor.handle_hit(&mut cx, &mut kit, &look, &Hit::FingerDown(press.clone()));
            editor.handle_hit(&mut cx, &mut kit, &look, &Hit::FingerMove(motion.clone()));
            assert_eq!(editor.buffer.selection, before);
            assert_eq!(editor.drag.drop_at(), Some("가\n\nmiddle\n".len()));
            if copy {
                editor.handle_hit(
                    &mut cx,
                    &mut kit,
                    &look,
                    &Hit::KeyDown(KeyEvent {
                        key_code: KeyCode::Control,
                        ..Default::default()
                    }),
                );
            }
            release.modifiers.control = copy;
            let result =
                editor.handle_hit(&mut cx, &mut kit, &look, &Hit::FingerUp(release.clone()));
            assert!(result.text_changed);
            let expected = if copy {
                "가\n\nmiddle\n가\n\n\nend"
            } else {
                "middle\n가\n\n\nend"
            };
            assert_eq!(editor.text(), expected);
            assert_eq!(editor.buffer.selected_text(), selected);
            let after = editor.buffer.selection;
            assert!(editor.buffer.undo());
            assert_eq!(editor.text(), original);
            assert_eq!(editor.buffer.selection, before);
            assert!(!editor.buffer.undo());
            assert!(editor.buffer.redo());
            assert_eq!(editor.text(), expected);
            assert_eq!(editor.buffer.selection, after);
        }
        for interruption in 0..7 {
            let mut editor = editor();
            editor.handle_hit(&mut cx, &mut kit, &look, &Hit::FingerDown(press.clone()));
            editor.handle_hit(&mut cx, &mut kit, &look, &Hit::FingerMove(motion.clone()));
            match interruption {
                0 => {
                    editor.handle_hit(
                        &mut cx,
                        &mut kit,
                        &look,
                        &Hit::KeyDown(KeyEvent {
                            key_code: KeyCode::Escape,
                            ..Default::default()
                        }),
                    );
                }
                1 => editor.set_focused(&mut cx, false),
                2 => editor.read_only = true,
                3 => editor.sync_text("replacement"),
                4 => editor.buffer.set_text("new".into()),
                5 => editor.ime_area = Area::Empty,
                _ => release.is_over = false,
            }
            let result =
                editor.handle_hit(&mut cx, &mut kit, &look, &Hit::FingerUp(release.clone()));
            assert!(!result.text_changed);
            let expected = match interruption {
                3 => "replacement",
                4 => "new",
                _ => original,
            };
            assert_eq!(editor.text(), expected);
            assert!(!editor.buffer.undo());
        }
    }

    #[test]
    fn wraps_after_whitespace() {
        assert_eq!(wrap_line("hello world foo", 8), vec![0, 6, 12]);
        assert_eq!(wrap_line("abcdefghij", 4), vec![0, 4, 8]);
        assert_eq!(wrap_line("short", 10), vec![0]);
        assert_eq!(line_cols("한글"), 4);
        assert_eq!(line_cols("e\u{301}\t한"), 6);
        assert_eq!(wrap_line("e\u{301}x", 1), vec![0, 3]);
        let joined = "\u{1f469}\u{200d}\u{1f4bb}";
        assert_eq!(wrap_line(&format!("{joined}x"), 2), vec![0, joined.len()]);
    }

    fn assert_full_geometry(buffer: &TextBuffer, cols: usize) {
        let geometry = &buffer.geometry;
        let mut cumulative_rows = 0;
        let mut max_width = 0;
        for (line_number, line) in buffer.text().split('\n').enumerate() {
            let width = line_cols(line);
            max_width = max_width.max(width);
            let expected = wrap_line(line, cols);
            assert_eq!(geometry.row_starts(line_number), expected);
            assert_eq!(geometry.prefix[line_number], cumulative_rows);
            cumulative_rows += expected.len();
        }
        assert_eq!(geometry.prefix.len(), buffer.line_count() + 1);
        assert_eq!(geometry.prefix.last(), Some(&cumulative_rows));
        assert_eq!(geometry.max_cols, max_width);
    }

    #[test]
    fn line_geometry_reuses_untouched_lines_and_matches_full_reflow() {
        let mut buffer =
            TextBuffer::new("hello world foo\n한글\ta\nlonger unchanged line\n\n".into());
        assert!(buffer.ensure_geometry(8, 12.0));
        assert_full_geometry(&buffer, 8);
        let measured = buffer.line_count();
        assert_eq!(buffer.geometry.measured_lines, measured);
        assert!(!buffer.ensure_geometry(8, 12.0));

        let middle = buffer.line_start(1);
        buffer.replace(middle, middle + "한글".len(), "바", EditKind::Other);
        assert!(buffer.ensure_geometry(8, 12.0));
        assert_full_geometry(&buffer, 8);
        assert_eq!(buffer.geometry.measured_lines, measured + 1);

        // Change the longest line and split it, then remove a blank below it
        // before the next draw. Unedited lines retain geometry through both shifts.
        let start = buffer.line_start(2);
        let end = buffer.line_end(2);
        buffer.replace(start, end, "a\n b", EditKind::Other);
        let blank = buffer.line_start(4);
        buffer.replace(blank, blank + 1, "", EditKind::Other);
        assert!(buffer.ensure_geometry(8, 12.0));
        assert_full_geometry(&buffer, 8);
        assert_eq!(buffer.geometry.measured_lines, measured + 4);

        assert!(buffer.undo());
        assert!(buffer.undo());
        assert!(buffer.ensure_geometry(8, 12.0));
        assert_full_geometry(&buffer, 8);
        let measured = buffer.geometry.measured_lines;
        for (i, (cols, size)) in [(3, 12.0), (3, 14.0), (0, 14.0)].into_iter().enumerate() {
            assert!(buffer.ensure_geometry(cols, size));
            assert_full_geometry(&buffer, cols);
            assert_eq!(
                buffer.geometry.measured_lines,
                measured + buffer.line_count() * (i + 1),
            );
        }
    }

    #[test]
    fn tab_offsets_round_trip_across_a_long_unicode_row() {
        let prefix = "한글".repeat(4096);
        let row = format!("{prefix}\t가\tabc\t\tend");
        let (expanded, map) = display(&row, 0);
        assert_eq!(expanded, format!("{prefix}    가  abc     end"));
        let mut column = 0;
        let mut offset = 0;
        for (source, ch) in row.char_indices() {
            assert_eq!(to_display(&map, source), offset);
            let cols = cluster_cols(&row[source..source + ch.len_utf8()], column);
            let bytes = if ch == '\t' { cols } else { ch.len_utf8() };
            for hit in offset..offset + if ch == '\t' { bytes } else { 1 } {
                assert_eq!(to_source(&map, hit), source);
            }
            column += cols;
            offset += bytes;
        }
        assert_eq!(to_display(&map, row.len()), expanded.len());
        assert_eq!(to_source(&map, expanded.len()), row.len());
    }

    #[test]
    fn wide_line_windows_seek_graphemes_and_reveal_offscreen_carets() {
        let row = "한e\u{301}\t".repeat(8192);
        let text = format!("first\n{row}\n{}", "x".repeat(65536));
        let mut buffer = TextBuffer::new(text);
        buffer.ensure_geometry(0, 14.0);
        let bytes = buffer.line_start(1)..buffer.line_end(1);
        let view = buffer.geometry.slice(1, bytes.clone(), 16001..16101, None);
        assert!(view.start > bytes.start && view.end < bytes.end);
        assert_eq!(
            view.column,
            line_cols(&buffer.text()[bytes.start..view.start])
        );
        assert!(buffer.text()[view.start..view.end].starts_with('한'));
        let tail = buffer
            .geometry
            .slice(1, bytes.clone(), 0..100, Some(bytes.end));
        assert_eq!(tail.end, bytes.end);
        assert!(tail.start > view.end);
        let bytes = buffer.line_start(2)..buffer.line_end(2);
        let view = buffer.geometry.slice(2, bytes.clone(), 40000..40100, None);
        assert_eq!(view.start, bytes.start + view.column);
        assert!(view.start < bytes.start + 40000 && view.end > bytes.start + 40100);
        assert!(view.end - view.start < 1024);
        assert_eq!(view, buffer.geometry.slice(2, bytes, 40001..40101, None));
    }

    #[test]
    fn tab_display_mapping() {
        let (text, map) = display("a\tb", 0);
        assert_eq!(text, "a   b");
        assert_eq!(to_display(&map, 2), 4);
        assert_eq!(to_source(&map, 3), 1);
        assert_eq!(to_source(&map, 4), 2);
        // Tabs reach the next multiple of four columns; Hangul takes two.
        assert_eq!(display("\t\tx", 0).0, "        x");
        assert_eq!(display("한\tx", 0).0, "한  x");
        assert_eq!(display("\tx", 3).0, " x");
        assert_eq!(line_cols("ab\tc\t"), 8);
        assert_eq!(wrap_line("abc\tdef", 4), vec![0, 4]);
    }
}
