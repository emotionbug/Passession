pub use super::editor_rows::{LaidoutRows, RowGlyphs};
use {
    super::{
        cache::{vec_bytes, TextCache, RC_HEADER_BYTES},
        async_layout::{immediate, Budget},
        editor_rows::Pages,
        color::Color,
        font::{Font, FontId, GlyphId},
        font_family::{FontFamily, FontFamilyId},
        geom::{Point, Rect, Size},
        loader::{self, FontDefinition, FontFamilyDefinition, Loader},
        rasterizer::{self, RasterizedGlyph, Rasterizer},
        sdfer,
        selection::{Cursor, CursorPosition, Selection},
        shaper::{self, ShapedText},
        source_index::{GlyphIndex, SourceIndex},
        substr::Substr,
    },
    std::{
        borrow::Borrow,
        cell::RefCell,
        collections::VecDeque,
        hash::{Hash, Hasher},
        mem::size_of_val,
        rc::{Rc, Weak},
        sync::Arc,
    },
    unicode_segmentation::{GraphemeCursor, UnicodeSegmentation},
};

const LPXS_PER_INCH: f32 = 96.0;
const PTS_PER_INCH: f32 = 72.0;
const LAYOUT_CACHE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
pub struct Layouter {
    loader: Loader,
    cache: TextCache<OwnedLayoutParams, LaidoutText>,
    pub(super) editor_shaped: usize,
    pub(super) editor_reused: usize,
}

impl Layouter {
    pub fn new(settings: Settings) -> Self {
        Self {
            loader: Loader::new(settings.loader),
            cache: TextCache::new(settings.cache_size, LAYOUT_CACHE_BYTES),
            editor_shaped: 0,
            editor_reused: 0,
        }
    }

    pub(crate) fn cached_bytes(&self) -> usize {
        self.cache.bytes() + self.loader.cached_shape_bytes()
    }

    pub fn rasterizer(&self) -> &Rc<RefCell<Rasterizer>> {
        self.loader.rasterizer()
    }

    pub fn set_fallback_requests(&mut self, requests: Option<Arc<super::fallback::FallbackRequests>>) {
        // A cached layout bypasses the shaper entirely. A fresh discovery
        // queue must get a chance to see even a previously negative result.
        self.cache.clear();
        self.loader.set_fallback_requests(requests);
    }

    pub fn is_font_family_known(&self, id: FontFamilyId) -> bool {
        self.loader.is_font_family_known(id)
    }

    pub fn is_font_known(&self, id: FontId) -> bool {
        self.loader.is_font_known(id)
    }

    pub fn define_font_family(&mut self, id: FontFamilyId, definition: FontFamilyDefinition) {
        self.loader.define_font_family(id, definition);
    }

    pub fn define_font(&mut self, id: FontId, definition: FontDefinition) {
        self.loader.define_font(id, definition);
    }

    /// Replaces a family's font list and forgets every cached layout, since any
    /// of them may have shaped text with the previous list.
    pub fn redefine_font_family(&mut self, id: FontFamilyId, definition: FontFamilyDefinition) {
        self.loader.redefine_font_family(id, definition);
        self.cache.clear();
    }

    /// Loads a font that a layout worker already placed glyphs from. The worker
    /// parsed the same immutable definition bytes, so loading cannot fail here.
    pub(super) fn load_font(&mut self, id: FontId) -> Rc<Font> {
        self.loader
            .get_or_load_font(id)
            .expect("font placed by the layout worker must load")
            .clone()
    }

    /// Loads a defined font; `None` when its face does not parse.
    pub fn try_load_font(&mut self, id: FontId) -> Option<Rc<Font>> {
        self.loader.get_or_load_font(id).cloned()
    }

    /// Uncached authoritative layout for the worker; never hashes or copies the source.
    pub(super) fn layout_shared(
        &mut self,
        text: Substr,
        spans: &[Span],
        options: LayoutOptions,
    ) -> LaidoutText {
        let layout = immediate(LayoutContext::new(text, options).layout(
            spans, |id| self.loader.get_or_load_font_family(id).clone(), &Budget::unlimited(),
        ));
        self.rasterizer().borrow_mut().prepare_rows(layout.rows.iter());
        layout
    }

    pub(super) async fn layout_cooperative(
        layouter: &RefCell<Self>, text: Substr, spans: &[Span], options: LayoutOptions, budget: &Budget,
    ) -> LaidoutText {
        LayoutContext::new(text, options).layout(
            spans, |id| layouter.borrow_mut().loader.get_or_load_font_family(id).clone(), budget,
        ).await
    }

    // The editor owns its snapshot. Do not put each intermediate draft in the
    // shared cache: that would pin the old rows and force a deep copy on edit.
    pub(super) fn layout_editor(
        &mut self, text: impl Into<Substr>, style: Style, options: LayoutOptions,
        previous: Option<(Rc<LaidoutText>, EditorChange)>,
    ) -> Rc<LaidoutText> {
        let family = self.loader.get_or_load_font_family(style.font_family_id);
        let previous = previous.filter(|(old, _)| old.editor.as_ref().is_some_and(|editor| {
            editor.style == style && editor.options == options && editor.family.as_ptr() == Rc::as_ptr(family)
        }));
        let editor = Editor { family: Rc::downgrade(family), style, options };
        let mut context = LayoutContext::new(text.into(), options);
        context.editor = Some(Box::new(editor));
        let (mut pages, replaced) = if let Some((mut old, change)) = previous {
            let replaced = context.reflow(family, style, &old, change);
            let pages = match Rc::get_mut(&mut old) {
                Some(old) => old.rows.take_pages(),
                None => old.rows.pages().clone(),
            };
            (pages, replaced)
        } else {
            immediate(context.layout_span_multiline(
                family, &Span { style, len: context.text.len() }, true, &Budget::unlimited(),
            ));
            (Pages::default(), 0..0)
        };
        self.rasterizer().borrow_mut().prepare_rows(context.rows.iter());
        self.editor_shaped = self.editor_shaped.saturating_add(context.rows.len());
        self.editor_reused = self.editor_reused.saturating_add(pages.len() - replaced.len());
        pages.splice(&context.text, replaced, context.rows, context.breaks);
        Rc::new(LaidoutText {
            size_in_lpxs: Size::new(pages.width(), pages.height()),
            rows: LaidoutRows::paged(pages),
            text: context.text,
            editor: context.editor,
            source_index: Arc::new(SourceIndex::default()),
        })
    }

    pub fn get_or_layout(&mut self, params: impl LayoutParams) -> Rc<LaidoutText> {
        let key_bytes = 2 * RC_HEADER_BYTES + size_of_val(params.spans());
        // Keys compare by content, but row and cursor offsets belong to the
        // actual parent. Never substitute a layout from another source slice.
        let source = params.shared_text();
        if source.is_some_and(|text| text.len() != text.parent().len())
            || !self.cache.accepts(key_bytes + params.text().len())
        {
            let text = source.cloned().unwrap_or_else(|| params.text().into());
            return Rc::new(self.layout_shared(text, params.spans(), params.options()));
        }
        if let Some(result) = self.cache.get(&params as &dyn LayoutParams) {
            return result;
        }
        let params = params.to_owned();
        let result = Rc::new(self.layout_shared(params.text.clone(), &params.spans, params.options));
        // The keys, result and all rows share one source allocation.
        let bytes = key_bytes + params.text.parent().len() + vec_bytes(&result.rows)
            + result.source_index.retained_bytes() + result.source_index.row_allocations;
        self.cache.insert(params, &result, bytes);
        result
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub loader: loader::Settings,
    pub cache_size: usize,
}

impl Default for Settings {
    fn default() -> Self {
        let r = Self {
            loader: loader::Settings {
                shaper: shaper::Settings { cache_size: 4096 },
                rasterizer: rasterizer::Settings {
                    sdfer: sdfer::Settings {
                        padding: 4,
                        radius: 8.0,
                        cutoff: 0.25,
                    },
                    grayscale_atlas_size: Size::new(4096, 4096),
                    color_atlas_size: Size::new(2048, 2048),
                },
            },
            cache_size: 4096,
        };
        r
    }
}

#[derive(Clone, Debug)]
pub(super) struct Editor {
    family: Weak<FontFamily>,
    style: Style,
    options: LayoutOptions,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RowBreak {
    // Furthest probe affecting this or any earlier break. The following
    // character must also agree (Unicode break before it).
    pub(super) inspected: usize,
    pub(super) continues_word: bool,
}

/// Unchanged UTF-8 edges around one replacement or a batch since last layout.
#[derive(Clone, Copy, Debug)]
pub struct EditorChange {
    prefix: usize,
    suffix: usize,
}

impl EditorChange {
    pub fn new(range: std::ops::Range<usize>, old_len: usize) -> Self {
        Self { prefix: range.start, suffix: old_len - range.end }
    }

    pub fn include(&mut self, next: Self) {
        self.prefix = self.prefix.min(next.prefix);
        self.suffix = self.suffix.min(next.suffix);
    }

    /// The replaced bytes in either revision, given that revision's byte length.
    pub fn range(self, len: usize) -> std::ops::Range<usize> {
        self.prefix..len - self.suffix
    }
}

#[derive(Debug)]
struct LayoutContext {
    previous_below: Option<f32>,
    breaks: Vec<RowBreak>,
    width: f32,
    text: Substr,
    options: LayoutOptions,
    current_point_in_lpxs: Point<f32>,
    current_row_start: usize,
    current_row_end: usize,
    rows: Vec<LaidoutRow>,
    glyphs: Vec<LaidoutGlyph>,
    editor: Option<Box<Editor>>,
    inspected: usize,
}

impl LayoutContext {
    fn new(text: Substr, options: LayoutOptions) -> Self {
        Self {
            previous_below: None,
            breaks: Vec::new(),
            width: 0.0,
            text,
            options,
            current_point_in_lpxs: Point::new(options.first_row_indent_in_lpxs, 0.0),
            current_row_start: 0,
            current_row_end: 0,
            rows: Vec::new(),
            glyphs: Vec::new(),
            editor: None,
            inspected: 0,
        }
    }

    fn reflow(
        &mut self, family: &FontFamily, style: Style, old: &LaidoutText, change: EditorChange,
    ) -> std::ops::Range<usize> {
        let pages = old.rows.pages();
        let first = pages.first_dirty(change.prefix);
        let mut in_word = false;
        if first > 0 {
            let last = &old.rows[first - 1];
            self.previous_below = Some(last.line_spacing_below_in_lpxs);
            self.current_point_in_lpxs = Point::new(0.0, last.origin_in_lpxs.y);
            self.current_row_start = last.text.end_in_parent() + usize::from(last.newline);
            self.current_row_end = self.current_row_start;
            let br = pages.row_break(first - 1);
            self.inspected = br.inspected;
            in_word = br.continues_word;
        }
        let suffix = change.suffix;
        let text = self.text.clone();
        let mut tail = old.rows.len();
        let mut converged = |start: usize, continues_word: bool| {
            if start <= text.len() - suffix { return false; }
            // A matching byte offset alone is insufficient: line breaking may
            // depend on earlier context (e.g. RI pairs or punctuation + spaces).
            // A common LF or a safe pair in the common suffix resets that state.
            let context = &text[text.ceil_char_boundary(start.saturating_sub(64).max(text.len() - suffix))..start];
            if !context.ends_with('\n') && unicode_linebreak::split_at_safe(context).0.is_empty() {
                return false;
            }
            let offset = old.text.len() - (text.len() - start);
            let Some(index) = pages.row_starting_at(offset) else { return false };
            if index == 0 || index < first || pages.row_break(index - 1).continues_word != continues_word
            {
                return false;
            }
            tail = index;
            true
        };
        loop {
            let start = self.current_row_start;
            let suffix_start = (text.len() - suffix).max(start);
            // Do not search a whole unchanged paragraph just to discover its LF.
            let end = text[start..suffix_start].find('\n').map(|len| start + len).unwrap_or_else(|| {
                pages.next_newline(old.text.len() - (text.len() - suffix_start))
                    .map_or(text.len(), |lf| text.len() - (old.text.len() - lf))
            });
            if self.remaining_width_in_lpxs().is_some() {
                if immediate(self.layout_span_by_word(
                    family, style, end - start, in_word, &mut converged, &Budget::unlimited(),
                )) { break; }
            } else {
                immediate(self.layout_span_directly(family, style, end - start, &Budget::unlimited()));
            }
            let newline = self.current_row_end < text.len();
            immediate(self.finish_current_row(family, style, newline, false, &Budget::unlimited()));
            if !newline || converged(self.current_row_start, false) { break; }
            in_word = false;
        }
        first..tail
    }

    fn current_row_is_first(&self) -> bool {
        self.previous_below.is_none() && self.rows.is_empty()
    }

    fn current_row_is_continuation(&self) -> bool {
        self.current_row_is_first() && self.options.first_row_indent_in_lpxs > 0.0
    }

    fn current_row_is_empty(&self) -> bool {
        self.current_row_start == self.current_row_end
    }

    fn current_row_len(&self) -> usize {
        self.current_row_end - self.current_row_start
    }

    fn span_text(&self, len: usize) -> Substr {
        self.text
            .substr(self.current_row_end..self.current_row_end + len)
    }

    fn remaining_width_in_lpxs(&self) -> Option<f32> {
        if self.options.wrap {
            self.options
                .max_width_in_lpxs
                .map(|max_width_in_lpxs| max_width_in_lpxs - self.current_point_in_lpxs.x)
        } else {
            None
        }
    }

    async fn layout(
        mut self, spans: &[Span], mut load_family: impl FnMut(FontFamilyId) -> Rc<FontFamily>,
        budget: &Budget,
    ) -> LaidoutText {
        for (span_index, span) in spans.iter().enumerate() {
            budget.spend(16).await;
            let family = load_family(span.style.font_family_id);
            self.layout_span_multiline(&family, span, span_index == spans.len() - 1, budget).await;
        }
        let source_index = Arc::new(SourceIndex::build(&self.text, &self.rows, budget).await);
        LaidoutText {
            source_index,
            editor: None,
            text: self.text,
            size_in_lpxs: Size::new(
                self.width,
                self.current_point_in_lpxs.y - self.rows.last().map_or(0.0, |row| row.descender_in_lpxs),
            ),
            rows: self.rows.into(),
        }
    }

    async fn layout_span_multiline(
        &mut self, family: &FontFamily, span: &Span, is_last: bool, budget: &Budget,
    ) {
        let text = self.span_text(span.len);
        let mut start = 0;
        loop {
            // Chunk only the LF scan. A chunk boundary is never a Unicode
            // break opportunity, style boundary or independent shaping run.
            let mut end = start;
            while end < text.len() {
                let limit = (end + 16384).min(text.len());
                budget.spend((limit - end).min(128)).await;
                if let Some(len) = text.as_bytes()[end..limit].iter().position(|&b| b == b'\n') {
                    end += len;
                    break;
                }
                end = limit;
            }
            if self.remaining_width_in_lpxs().is_none() {
                self.layout_span_directly(family, span.style, end - start, budget).await;
            } else {
                self.layout_span_by_word(family, span.style, end - start, false, &mut |_, _| false, budget).await;
            }
            if end == text.len() { break; }
            self.finish_current_row(family, span.style, true, false, budget).await;
            start = end + 1;
        }
        if is_last { self.finish_current_row(family, span.style, false, false, budget).await; }
    }

    async fn layout_span_by_word(
        &mut self, font_family: &FontFamily, style: Style, len: usize,
        in_word: bool, converged: &mut impl FnMut(usize, bool) -> bool, budget: &Budget,
    ) -> bool {
        if len == 0 { return false; }
        let start = self.current_row_end;
        let span = self.span_text(len);
        // A soft restart keeps the original paragraph's UAX #14 context.
        // Normal layout starts an independent break stream for each style span.
        let source = self.text.clone();
        let context = if self.editor.is_some() && start > 0 && source.as_bytes()[start - 1] != b'\n' {
            unicode_linebreak::split_at_safe(&source[..start]).1.len()
        } else {
            0
        };
        let ends = word_ends(&source[start - context..start + len], context);
        let mut fitter = Fitter::new(&span, font_family, style.font_size_in_lpxs(), ends, true);
        if in_word && self.layout_span_by_grapheme(font_family, style, fitter.pop(), converged, budget).await {
            return true;
        }
        while !fitter.is_empty() {
            let fit = fitter.fit(self.current_point_in_lpxs.x, self.remaining_width_in_lpxs().unwrap(), budget).await;
            self.inspected = self.inspected.max(start + fitter.inspected);
            if let Some(text) = fit {
                self.append_text(style, &text, budget).await;
            } else if self.current_row_is_empty() && !self.current_row_is_continuation() {
                if self.layout_span_by_grapheme(font_family, style, fitter.pop(), converged, budget).await {
                    return true;
                }
            } else {
                self.finish_current_row(font_family, style, false, false, budget).await;
                if converged(self.current_row_start, false) { return true; }
            }
        }
        false
    }

    async fn layout_span_by_grapheme(
        &mut self, font_family: &FontFamily, style: Style, len: usize,
        converged: &mut impl FnMut(usize, bool) -> bool, budget: &Budget,
    ) -> bool {
        let start = self.current_row_end;
        let span = self.span_text(len);
        let ends = span.grapheme_indices(true).map(|(i, grapheme)| i + grapheme.len());
        let mut fitter = Fitter::new(&span, font_family, style.font_size_in_lpxs(), ends, false);
        while !fitter.is_empty() {
            let fit = fitter.fit(self.current_point_in_lpxs.x, self.remaining_width_in_lpxs().unwrap(), budget).await;
            self.inspected = self.inspected.max(start + fitter.inspected);
            if let Some(text) = fit {
                self.append_text(style, &text, budget).await;
            } else if self.current_row_is_empty() {
                self.layout_span_directly(font_family, style, fitter.pop(), budget).await;
            } else {
                self.finish_current_row(font_family, style, false, true, budget).await;
                if converged(self.current_row_start, true) { return true; }
            }
        }
        false
    }

    async fn layout_span_directly(
        &mut self, font_family: &FontFamily, style: Style, len: usize, budget: &Budget,
    ) {
        budget.spend(len.max(1)).await;
        let shaped = font_family.shape_for_layout(self.span_text(len), budget).await;
        self.append_text(style, &shaped, budget).await;
    }

    async fn append_text(&mut self, style: Style, text: &ShapedText, budget: &Budget) {
        let font_size_in_lpxs = style.font_size_in_lpxs();
        let baseline = -style.baseline_shift_in_ems * font_size_in_lpxs;
        self.glyphs.reserve(text.glyphs.len());
        for (i, glyph) in text.glyphs.iter().enumerate() {
            if i % 256 == 0 { budget.spend((text.glyphs.len() - i).min(256)).await; }
            let glyph = LaidoutGlyph {
                origin_in_lpxs: Point::new(self.current_point_in_lpxs.x, baseline),
                font: glyph.font.clone(),
                font_size_in_lpxs,
                color: style.color,
                id: glyph.id,
                cluster: self.current_row_len() + glyph.cluster,
                advance_in_ems: glyph.advance_in_ems_at(self.current_point_in_lpxs.x, font_size_in_lpxs),
                offset_in_ems: glyph.offset_in_ems,
                paint_bounds_in_ems: glyph.font.paint_bounds_in_ems(glyph.id),
            };
            self.current_point_in_lpxs.x += glyph.advance_in_lpxs();
            self.glyphs.push(glyph);
        }
        self.current_row_end += text.text.len();
    }

    async fn finish_current_row(
        &mut self,
        fallback_font_family: &FontFamily,
        fallback_style: Style,
        newline: bool,
        continues_word: bool,
        budget: &Budget,
    ) {
        use {super::num::Zero, std::mem};

        budget.spend(32).await;
        let glyphs = mem::take(&mut self.glyphs);
        let fallback_font = fallback_font_family.fonts().get(0);
        let fallback_font_size_in_lpxs = fallback_style.font_size_in_lpxs();
        let fallback_ascender_in_lpxs =
            fallback_font.map_or(0.0, |font| font.ascender_in_ems()) * fallback_font_size_in_lpxs;
        let fallback_descender_in_lpxs =
            fallback_font.map_or(0.0, |font| font.descender_in_ems()) * fallback_font_size_in_lpxs;
        let fallback_line_gap_in_lpxs =
            fallback_font.map_or(0.0, |font| font.line_gap_in_ems()) * fallback_font_size_in_lpxs;

        let text = self
            .text
            .substr(self.current_row_start..self.current_row_end);
        let width_in_lpxs = self.current_point_in_lpxs.x;
        let (mut ascender_in_lpxs, mut descender_in_lpxs, mut line_gap_in_lpxs) =
            (fallback_ascender_in_lpxs, fallback_descender_in_lpxs, fallback_line_gap_in_lpxs);
        if let Some((first, rest)) = glyphs.split_first() {
            ascender_in_lpxs = first.ascender_in_lpxs();
            descender_in_lpxs = first.descender_in_lpxs();
            line_gap_in_lpxs = first.line_gap_in_lpxs();
            for chunk in rest.chunks(512) {
                budget.spend(chunk.len() / 4).await;
                for glyph in chunk {
                    ascender_in_lpxs = ascender_in_lpxs.max(glyph.ascender_in_lpxs());
                    descender_in_lpxs = descender_in_lpxs.min(glyph.descender_in_lpxs());
                    line_gap_in_lpxs = line_gap_in_lpxs.max(glyph.line_gap_in_lpxs());
                }
            }
        }
        let line_spacing_scale = self.options.line_spacing_scale;
        let line_spacing_above_in_lpxs = ascender_in_lpxs * line_spacing_scale;
        let line_spacing_below_in_lpxs =
            (-descender_in_lpxs + line_gap_in_lpxs) * line_spacing_scale;
        let line_spacing_below_in_lpxs =
            line_spacing_below_in_lpxs.max(if self.current_row_is_first() {
                self.options.first_row_min_line_spacing_below_in_lpxs - line_spacing_above_in_lpxs
            } else {
                0.0
            });
        let glyph_index = Arc::new(GlyphIndex::new(&text, &glyphs, width_in_lpxs, budget).await);
        let row = LaidoutRow {
            origin_in_lpxs: Point::ZERO,
            text: text.into(),
            newline,
            width_in_lpxs,
            ascender_in_lpxs,
            descender_in_lpxs,
            line_gap_in_lpxs,
            line_spacing_above_in_lpxs,
            line_spacing_below_in_lpxs,
            glyph_index,
            glyphs: RowGlyphs::new(glyphs, self.editor.is_some()),
        };

        self.push_row(row, continues_word);
    }

    fn push_row(&mut self, mut row: LaidoutRow, continues_word: bool) {
        if self.editor.is_some() {
            self.inspected = self.inspected.max(self.current_row_end);
            self.breaks.push(RowBreak { inspected: self.inspected, continues_word });
        }
        self.width = if self.current_row_is_first() { row.width_in_lpxs } else { self.width.max(row.width_in_lpxs) };
        self.current_point_in_lpxs.x = 0.0;
        self.current_point_in_lpxs.y += self.rows.last().map_or_else(
            || self.previous_below.map_or(row.ascender_in_lpxs, |below| below + row.line_spacing_above_in_lpxs),
            |prev| prev.line_spacing_in_lpxs(&row),
        );
        let max_width_in_lpxs = self.options.max_width_in_lpxs.unwrap_or(row.width_in_lpxs);
        let remaining_width_in_lpxs = max_width_in_lpxs - row.width_in_lpxs;
        row.origin_in_lpxs.x = self.options.align * remaining_width_in_lpxs;
        row.origin_in_lpxs.y = self.current_point_in_lpxs.y;
        self.current_row_end += usize::from(row.newline);
        self.current_row_start = self.current_row_end;
        self.rows.push(row);
    }

}

// UAX #14's iterator may consume a multi-megabyte identifier before returning
// even once. Restart only at proven-safe context and suppress the synthetic
// end-of-input break of every intermediate window. Zero means a scheduling
// checkpoint, never a break. A run without safe pairs stays intact.
fn word_ends(source: &str, context: usize) -> impl Iterator<Item = usize> + '_ {
    const WINDOW: usize = 4096;
    let mut scanned = 0;
    let mut resume = 0;
    let mut covered = 0;
    std::iter::from_fn(move || {
        if scanned == source.len() { return None; }
        let start = resume;
        let end = source.ceil_char_boundary((scanned + WINDOW).min(source.len()));
        let final_window = end == source.len();
        let cutoff = covered;
        let safe = if final_window {
            end
        } else {
            // Include enough overlap to find a safe pair crossing a window.
            let from = source.floor_char_boundary(scanned.saturating_sub(16)).max(start);
            let prefix = unicode_linebreak::split_at_safe(&source[from..end]).0.len();
            if prefix == 0 { start } else { from + prefix }
        };
        scanned = end;
        let emit = final_window || safe > start;
        if emit { resume = safe; covered = end; }
        let window = if emit { &source[start..end] } else { "" };
        Some(unicode_linebreak::linebreaks(window).filter_map(move |(index, _)| {
            let byte = start + index;
            (emit && byte > context && byte >= cutoff && (byte < end || final_window))
                .then(|| byte - context)
        }).chain((!final_window).then_some(0)))
    }).flatten()
}

// Stream opportunities into a sliding probe window. Materializing every
// grapheme/break in the paragraph would defeat early suffix convergence.
struct Fitter<'a, I> {
    text: &'a Substr,
    font_family: &'a FontFamily,
    font_size_in_lpxs: f32,
    breaks: I,
    ends: VecDeque<usize>,
    start: usize,
    inspected: usize,
    hang_spaces: bool,
}

impl<'a, I: Iterator<Item = usize>> Fitter<'a, I> {
    fn new(
        text: &'a Substr, font_family: &'a FontFamily, font_size_in_lpxs: f32,
        breaks: I, hang_spaces: bool,
    ) -> Self {
        Self {
            text, font_family, font_size_in_lpxs, breaks, ends: VecDeque::new(),
            start: 0, inspected: 0, hang_spaces,
        }
    }

    fn is_empty(&self) -> bool {
        self.start == self.text.len()
    }

    /// `x_in_lpxs` is where the fitted text starts in its row: TAB stops depend on it.
    async fn fit(&mut self, x_in_lpxs: f32, wrap_width_in_lpxs: f32, budget: &Budget) -> Option<Rc<ShapedText>> {
        let mut best = None;
        let mut window = ((2.0 * wrap_width_in_lpxs / self.font_size_in_lpxs) as usize).clamp(1, 1024);
        let mut low = 0;
        let mut probe;
        loop {
            let limit = self.start.saturating_add(window).min(self.text.len());
            self.inspected = self.inspected.max(limit);
            while self.ends.len() == low || self.ends.back().is_some_and(|&end| end < limit) {
                if self.ends.len() % 256 == 0 { budget.spend(16).await; }
                let end = self.breaks.next().unwrap();
                if end == 0 {
                    budget.spend(1024).await;
                    continue;
                }
                self.ends.push_back(end);
            }
            probe = self.ends.partition_point(|&end| end <= limit).max(low + 1);
            let end = self.ends[probe - 1];
            if !self.can_fit(end, x_in_lpxs, wrap_width_in_lpxs, budget, &mut best).await { break; }
            low = probe;
            if end == self.text.len() { break; }
            window = window.max(end - self.start).saturating_mul(2);
        }
        while low + 1 < probe {
            let mid = low + (probe - low) / 2;
            if self.can_fit(self.ends[mid - 1], x_in_lpxs, wrap_width_in_lpxs, budget, &mut best).await {
                low = mid;
            } else {
                probe = mid;
            }
        }
        if low == 0 { return None; }
        let start = self.start;
        self.start = self.ends[low - 1];
        self.ends.drain(..low);
        // A successful untrimmed probe already has the exact shape, even if
        // the candidate was too large for cache admission.
        if let Some(text) = best.filter(|text| text.text.len() == self.start - start) {
            return Some(text);
        }
        budget.spend(self.start - start).await;
        Some(self.font_family.shape_for_layout(self.text.substr(start..self.start), budget).await)
    }

    async fn can_fit(
        &mut self, end: usize, x_in_lpxs: f32, width: f32, budget: &Budget,
        best: &mut Option<Rc<ShapedText>>,
    ) -> bool {
        let candidate = &self.text[self.start..end];
        // A single break opportunity can be megabytes away. Probe growing
        // prefixes before shaping a whole oversized word. Trim each prefix so
        // even arbitrarily long hanging whitespace cannot force a false wrap.
        let mut probe = if self.hang_spaces { 128 } else { candidate.len() };
        loop {
            let mut len = candidate.ceil_char_boundary(probe);
            if len < candidate.len() {
                let mut cursor = GraphemeCursor::new(len, candidate.len(), true);
                len = cursor.next_boundary(candidate, 0).unwrap().unwrap();
            }
            self.inspected = self.inspected.max(self.start + len);
            budget.spend(len).await;
            let measured = if self.hang_spaces {
                candidate[..len].trim_end_matches(|c: char| {
                    c.is_whitespace() && c != '\u{00a0}' && c != '\u{202f}'
                })
            } else {
                candidate
            };
            if !measured.is_empty() {
                let shaped = self.font_family.shape_for_layout(
                    self.text.substr(self.start..self.start + measured.len()), budget,
                ).await;
                let advance = shaped.width_in_lpxs_at(x_in_lpxs, self.font_size_in_lpxs);
                // A near fit needs the complete candidate (kerning, ligatures
                // and contextual shaping can reduce its final advance).
                if len == candidate.len() {
                    if advance <= width { *best = Some(shaped); }
                    return advance <= width;
                }
                if advance > 2.0 * width.max(0.0) + 4.0 * self.font_size_in_lpxs { return false; }
            }
            if len == candidate.len() { return true; }
            probe = len.saturating_mul(2);
        }
    }

    fn pop(&mut self) -> usize {
        let end = self.ends.pop_front().unwrap_or_else(|| self.breaks.find(|&end| end != 0).unwrap());
        let len = end - self.start;
        self.start = end;
        len
    }
}

pub trait LayoutParams {
    fn to_owned(self) -> OwnedLayoutParams;
    fn text(&self) -> &str;
    /// The original source when `to_owned` retains a parent-backed slice.
    fn shared_text(&self) -> Option<&Substr> { None }
    fn spans(&self) -> &[Span];
    fn options(&self) -> LayoutOptions;
}

impl Eq for dyn LayoutParams + '_ {}

impl Hash for dyn LayoutParams + '_ {
    fn hash<H>(&self, hasher: &mut H)
    where
        H: Hasher,
    {
        self.text().hash(hasher);
        self.spans().hash(hasher);
        self.options().hash(hasher);
    }
}

impl PartialEq for dyn LayoutParams + '_ {
    fn eq(&self, other: &Self) -> bool {
        if self.text() != other.text() {
            return false;
        }
        if self.spans() != other.spans() {
            return false;
        }
        if self.options() != other.options() {
            return false;
        }
        true
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct OwnedLayoutParams {
    pub text: Substr,
    pub spans: Rc<[Span]>,
    pub options: LayoutOptions,
}

impl<'a> Borrow<dyn LayoutParams + 'a> for OwnedLayoutParams {
    fn borrow(&self) -> &(dyn LayoutParams + 'a) {
        self
    }
}

impl LayoutParams for OwnedLayoutParams {
    fn to_owned(self) -> Self {
        self
    }

    fn text(&self) -> &str {
        &self.text
    }

    fn shared_text(&self) -> Option<&Substr> {
        Some(&self.text)
    }

    fn spans(&self) -> &[Span] {
        &self.spans
    }

    fn options(&self) -> LayoutOptions {
        self.options
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BorrowedLayoutParams<'a> {
    pub text: &'a str,
    pub spans: &'a [Span],
    pub options: LayoutOptions,
}

impl<'a> Borrow<dyn LayoutParams + 'a> for BorrowedLayoutParams<'a> {
    fn borrow(&self) -> &(dyn LayoutParams + 'a) {
        self
    }
}

impl<'a> LayoutParams for BorrowedLayoutParams<'a> {
    fn to_owned(self) -> OwnedLayoutParams {
        OwnedLayoutParams {
            text: self.text.into(),
            spans: self.spans.into(),
            options: self.options,
        }
    }

    fn text(&self) -> &str {
        self.text
    }

    fn spans(&self) -> &[Span] {
        self.spans
    }

    fn options(&self) -> LayoutOptions {
        self.options
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Span {
    pub style: Style,
    pub len: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct Style {
    pub font_family_id: FontFamilyId,
    pub font_size_in_pts: f32,
    /// Positive values raise this span above the row's common baseline.
    pub baseline_shift_in_ems: f32,
    pub color: Option<Color>,
}

impl Style {
    fn font_size_in_lpxs(&self) -> f32 {
        self.font_size_in_pts * LPXS_PER_INCH / PTS_PER_INCH
    }
}

impl Eq for Style {}

impl Hash for Style {
    fn hash<H>(&self, hasher: &mut H)
    where
        H: Hasher,
    {
        self.font_family_id.hash(hasher);
        self.font_size_in_pts.to_bits().hash(hasher);
        self.baseline_shift_in_ems.to_bits().hash(hasher);
        self.color.hash(hasher);
    }
}

impl PartialEq for Style {
    fn eq(&self, other: &Self) -> bool {
        if self.font_family_id != other.font_family_id {
            return false;
        }
        if self.font_size_in_pts.to_bits() != other.font_size_in_pts.to_bits() {
            return false;
        }
        if self.baseline_shift_in_ems.to_bits() != other.baseline_shift_in_ems.to_bits() {
            return false;
        }
        if self.color != other.color {
            return false;
        }
        true
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LayoutOptions {
    pub first_row_indent_in_lpxs: f32,
    pub first_row_min_line_spacing_below_in_lpxs: f32,
    pub max_width_in_lpxs: Option<f32>,
    pub wrap: bool,
    pub align: f32,
    pub line_spacing_scale: f32,
}

impl Default for LayoutOptions {
    fn default() -> Self {
        Self {
            first_row_indent_in_lpxs: 0.0,
            first_row_min_line_spacing_below_in_lpxs: 0.0,
            max_width_in_lpxs: None,
            wrap: false,
            align: 0.0,
            line_spacing_scale: 1.0,
        }
    }
}

impl Eq for LayoutOptions {}

impl Hash for LayoutOptions {
    fn hash<H>(&self, hasher: &mut H)
    where
        H: Hasher,
    {
        self.first_row_indent_in_lpxs.to_bits().hash(hasher);
        self.first_row_min_line_spacing_below_in_lpxs
            .to_bits()
            .hash(hasher);
        self.max_width_in_lpxs.map(f32::to_bits).hash(hasher);
        self.align.to_bits().hash(hasher);
        self.wrap.hash(hasher);
        self.line_spacing_scale.to_bits().hash(hasher);
    }
}

impl PartialEq for LayoutOptions {
    fn eq(&self, other: &Self) -> bool {
        if self.first_row_indent_in_lpxs.to_bits() != other.first_row_indent_in_lpxs.to_bits() {
            return false;
        }
        if self.first_row_min_line_spacing_below_in_lpxs.to_bits()
            != other.first_row_min_line_spacing_below_in_lpxs.to_bits()
        {
            return false;
        }
        if self.max_width_in_lpxs.map(f32::to_bits) != other.max_width_in_lpxs.map(f32::to_bits) {
            return false;
        }
        if self.align.to_bits() != other.align.to_bits()
            || self.wrap != other.wrap
            || self.line_spacing_scale.to_bits() != other.line_spacing_scale.to_bits()
        {
            return false;
        }
        true
    }
}

#[derive(Clone, Debug)]
pub struct LaidoutText {
    pub text: Substr,
    pub size_in_lpxs: Size<f32>,
    pub rows: LaidoutRows,
    pub(super) source_index: Arc<SourceIndex>,
    pub(super) editor: Option<Box<Editor>>,
}

impl Drop for LaidoutText {
    fn drop(&mut self) {
        super::async_layout::retire_rows(
            self.rows.flat_mut(), self.source_index.row_allocations + self.text.parent().len(),
        );
    }
}

impl LaidoutText {
    /// Construct from authoritative rows, or no rows for source-only consumers.
    /// Builds the complete source index synchronously: giant UI documents must
    /// use AsyncLayout instead. Existing row indexes and disposal ownership stay
    /// attached to the rows; empty rows have zero layout size.
    pub fn from_rows(text: Substr, rows: Vec<LaidoutRow>) -> Self {
        let source_index = Arc::new(SourceIndex::new(&text, &rows));
        let size_in_lpxs = Size::new(
            rows.iter().map(|row| row.width_in_lpxs).reduce(f32::max).unwrap_or(0.0),
            rows.last().map_or(0.0, |row| row.origin_in_lpxs.y - row.descender_in_lpxs),
        );
        Self { text, size_in_lpxs, rows: rows.into(), source_index, editor: None }
    }

    /// Hash of exactly the first `end` source bytes. Editor snapshots build
    /// samples on first use; indexed queries scan at most 4095 bytes.
    pub fn text_prefix_hash(&self, end: usize) -> u64 {
        self.source_index.prefix_hash(&self.text, end)
    }

    pub fn word_at(&self, byte: usize) -> (usize, usize) {
        self.source_index.word_at(byte, &self.text)
    }

    /// Vertical ink and line extents for immutable layouts, including glyph
    /// overhangs. Empty and paged editor layouts have no flat row index.
    pub fn paint_y_bounds(&self) -> Option<(f32, f32)> {
        self.source_index.paint_y_bounds()
    }

    pub fn visible_row_range(&self, top: f32, bottom: f32) -> std::ops::Range<usize> {
        self.rows.visible(top, bottom).unwrap_or_else(|| self.source_index.visible_rows(top, bottom))
    }

    pub fn cursor_to_position(&self, cursor: Cursor) -> CursorPosition {
        let row_index = self.cursor_to_row_index(cursor);
        let row = &self.rows[row_index];
        let x_in_lpxs = row.origin_in_lpxs.x
            + row.caret_x(cursor.index - row.text.start_in_parent(), cursor.prefer_next_row);
        CursorPosition {
            row_index,
            x_in_lpxs,
        }
    }

    fn cursor_to_row_index(&self, cursor: Cursor) -> usize {
        self.rows.cursor_row(cursor.index, cursor.prefer_next_row).min(self.rows.len().saturating_sub(1))
    }

    pub fn point_in_lpxs_to_cursor(&self, point_in_lpxs: Point<f32>) -> Cursor {
        let row_index = self.y_in_lpxs_to_row_index(point_in_lpxs.y);
        self.position_to_cursor(CursorPosition {
            row_index,
            x_in_lpxs: point_in_lpxs.x,
        })
    }

    fn y_in_lpxs_to_row_index(&self, y_in_lpxs: f32) -> usize {
        self.rows.row_at_y(y_in_lpxs).unwrap_or_else(|| self.source_index.row_at_y(y_in_lpxs))
    }

    pub fn position_to_cursor(&self, position: CursorPosition) -> Cursor {
        let row = &self.rows[position.row_index];
        let index = row.x_in_lpxs_to_index(position.x_in_lpxs - row.origin_in_lpxs.x);
        Cursor {
            index: row.text.start_in_parent() + index,
            prefer_next_row: if index == 0 { true } else { false },
        }
    }

    pub fn selection_rects_in_lpxs(&self, selection: Selection) -> Vec<Rect<f32>> {
        self.selection_rects_in_lpxs_clipped(selection, f32::NEG_INFINITY, f32::INFINITY)
    }

    pub fn selection_rects_in_lpxs_clipped(&self, selection: Selection, top: f32, bottom: f32) -> Vec<Rect<f32>> {
        if self.rows.is_empty() { return Vec::new(); }
        let first = selection.start();
        let last = selection.end();
        let collapsed = first.index == last.index;
        let start_row = self.cursor_to_row_index(first);
        let end_row = self.cursor_to_row_index(last);
        let visible = self.visible_row_range(top, bottom);
        let start = visible.start.max(start_row);
        let end = visible.end.min(end_row + 1);
        let mut rects = Vec::with_capacity(end.saturating_sub(start));
        for row_index in start..end {
            let row = &self.rows[row_index];
            let left = if row_index == start_row {
                let prefer_start = !collapsed || selection.cursor.prefer_next_row;
                row.caret_x(first.index - row.text.start_in_parent(), prefer_start)
            } else { 0.0 };
            let right = if row_index != end_row {
                row.width_in_lpxs
            } else if collapsed {
                left
            } else {
                row.caret_x(last.index - row.text.start_in_parent(), false)
            };
            rects.push(Rect::new(
                Point::new(row.origin_in_lpxs.x + left, row.origin_in_lpxs.y - row.ascender_in_lpxs),
                Size::new(right - left, row.ascender_in_lpxs - row.descender_in_lpxs),
            ));
        }
        rects
    }
}

/// Row offsets always refer to the document, even when the bytes live in
/// an immutable prefix block shared across successive editor layouts.
#[derive(Clone, Debug)]
pub struct RowText {
    pub(super) slice: Substr,
    pub(super) start: usize,
}

impl From<Substr> for RowText {
    fn from(slice: Substr) -> Self {
        Self { start: slice.start_in_parent(), slice }
    }
}

impl RowText {
    pub fn start_in_parent(&self) -> usize { self.start }
    pub fn end_in_parent(&self) -> usize { self.start + self.slice.len() }
    pub fn as_str(&self) -> &str { self.slice.as_str() }
    pub fn shallow_eq(&self, other: &Self) -> bool {
        self.start == other.start && self.slice.shallow_eq(&other.slice)
    }
}

impl std::ops::Deref for RowText {
    type Target = str;
    fn deref(&self) -> &str { self.as_str() }
}

#[derive(Clone, Debug)]
pub struct LaidoutRow {
    pub origin_in_lpxs: Point<f32>,
    pub text: RowText,
    pub newline: bool,
    pub width_in_lpxs: f32,
    pub ascender_in_lpxs: f32,
    pub descender_in_lpxs: f32,
    pub line_gap_in_lpxs: f32,
    pub line_spacing_above_in_lpxs: f32,
    pub line_spacing_below_in_lpxs: f32,
    pub glyphs: RowGlyphs,
    pub(super) glyph_index: Arc<GlyphIndex>,
}

impl LaidoutRow {
    pub(super) fn paint_top(&self) -> f32 {
        (self.origin_in_lpxs.y - self.ascender_in_lpxs).min(self.origin_in_lpxs.y + self.glyph_index.top)
    }

    pub(super) fn paint_bottom(&self) -> f32 {
        (self.origin_in_lpxs.y - self.descender_in_lpxs).max(self.origin_in_lpxs.y + self.glyph_index.bottom)
    }

    pub(super) fn cursor_boundary(&self, next: Option<&Self>) -> f32 {
        self.origin_in_lpxs.y + next.map_or(0.0, |next| self.line_spacing_in_lpxs(next)) * 0.5
    }

    /// Conservative glyph candidates, including marks, bitmap strikes and atlas
    /// fringe. Coordinates exclude the row origin, and include glyph offsets.
    pub fn visible_glyph_range(&self, left: f32, right: f32) -> std::ops::Range<usize> {
        self.glyph_index.visible(left, right)
    }

    pub fn line_spacing_in_lpxs(&self, next_row: &LaidoutRow) -> f32 {
        self.line_spacing_below_in_lpxs + next_row.line_spacing_above_in_lpxs
    }

    pub fn x_in_lpxs_to_index(&self, x_in_lpxs: f32) -> usize {
        self.glyph_index.x_to_index(x_in_lpxs, self.text.len())
    }

    /// Row-relative byte offsets inside a grapheme resolve to its leading edge.
    pub fn index_to_x_in_lpxs(&self, index: usize) -> f32 {
        self.caret_x(index, true)
    }

    fn caret_x(&self, index: usize, prefer_start: bool) -> f32 {
        self.glyph_index.index_to_x(index, self.text.len(), self.width_in_lpxs, prefer_start)
    }
}

#[derive(Clone, Debug)]
pub struct LaidoutGlyph {
    pub origin_in_lpxs: Point<f32>,
    pub font: Rc<Font>,
    pub font_size_in_lpxs: f32,
    pub color: Option<Color>,
    pub id: GlyphId,
    pub cluster: usize,
    pub advance_in_ems: f32,
    pub offset_in_ems: Size<f32>,
    pub(super) paint_bounds_in_ems: Rect<f32>,
}

impl LaidoutGlyph {
    pub(crate) fn paint_origin_in_lpxs(&self) -> Point<f32> {
        self.origin_in_lpxs + self.offset_in_ems * self.font_size_in_lpxs
    }

    pub fn paint_bounds_in_lpxs(&self) -> Rect<f32> {
        let bounds = self.paint_bounds_in_ems;
        Rect::new(
            self.paint_origin_in_lpxs() + Size::from(bounds.origin) * self.font_size_in_lpxs,
            bounds.size * self.font_size_in_lpxs,
        )
    }

    pub fn advance_in_lpxs(&self) -> f32 {
        self.advance_in_ems * self.font_size_in_lpxs
    }

    pub fn ascender_in_lpxs(&self) -> f32 {
        self.font.ascender_in_ems() * self.font_size_in_lpxs - self.origin_in_lpxs.y.min(0.0)
    }

    pub fn descender_in_lpxs(&self) -> f32 {
        self.font.descender_in_ems() * self.font_size_in_lpxs - self.origin_in_lpxs.y.max(0.0)
    }

    pub fn line_gap_in_lpxs(&self) -> f32 {
        self.font.line_gap_in_ems() * self.font_size_in_lpxs
    }

    pub fn rasterize(&self, dpx_per_em: f32) -> Option<RasterizedGlyph> {
        self.font.rasterize_glyph(self.id, dpx_per_em)
    }
}

#[cfg(test)]
mod psess_linebreak_tests {
    use super::*;

    fn layouter() -> (Layouter, Style) {
        let mut settings = Settings::default();
        settings.loader.rasterizer.grayscale_atlas_size = Size::new(1, 1);
        settings.loader.rasterizer.color_atlas_size = Size::new(1, 1);
        let mut layouter = Layouter::new(settings);
        let font_id = FontId::from("psess-wrap-test");
        let family_id = FontFamilyId::from("psess-wrap-test");
        // Existing upstream fixture in the adjacent vendored widgets crate.
        let data = include_bytes!("../../../makepad-widgets/resources/LiberationMono-Regular.ttf");
        layouter.define_font(font_id, FontDefinition {
            data: std::sync::Arc::new(data.to_vec()),
            index: 0,
            variations: Vec::new(),
            ascender_fudge_in_ems: 0.0,
            descender_fudge_in_ems: 0.0,
        });
        layouter.define_font_family(family_id, FontFamilyDefinition { font_ids: vec![font_id] });
        (layouter, Style { font_family_id: family_id, font_size_in_pts: 12.0, baseline_shift_in_ems: 0.0, color: None })
    }

    fn layout(layouter: &mut Layouter, style: Style, text: &str, width: Option<f32>) -> Rc<LaidoutText> {
        layouter.get_or_layout(BorrowedLayoutParams {
            text,
            spans: &[Span { style, len: text.len() }],
            options: LayoutOptions { wrap: width.is_some(), max_width_in_lpxs: width, ..LayoutOptions::default() },
        })
    }

    // Whole-document fixtures don't come with the original replacement range.
    fn changed(old: Rc<LaidoutText>, text: &str) -> (Rc<LaidoutText>, EditorChange) {
        let prefix = old.text.chars().zip(text.chars()).take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8()).sum::<usize>();
        let suffix = old.text[prefix..].chars().rev().zip(text[prefix..].chars().rev())
            .take_while(|(a, b)| a == b).map(|(c, _)| c.len_utf8()).sum::<usize>();
        (old, EditorChange { prefix, suffix })
    }

    #[test]
    fn edited_paragraphs_match_fresh_layout_after_split_merge_and_replacement() {
        let (mut layouter, style) = layouter();
        let contents = [
            "first\tline\n한글 e\u{301} and אבג\n\nlast\n",
            "first\tline\n가나다 wrapped into several rows\n\nlast\n",
            "first\tline\n\nnew\nlast\n",
            "first\tline\nlast\n",
            "\nfirst\tline\nlast\n",
            "first\tline\nlast\n",
            "first\tline\nlast",
            "first\tline\nlast\r\n",
            "first\tline\nlast\r\n\n",
            "\n",
            "\n\n",
            "new\n",
        ];
        for width in [None, Some(45.0)] {
            let options = LayoutOptions {
                wrap: width.is_some(), max_width_in_lpxs: width, align: 0.5, ..Default::default()
            };
            let mut previous = None;
            for text in contents {
                let result = layouter.layout_editor(text, style, options, previous.take().map(|old| changed(old, text)));
                let fresh = layouter.layout_shared(text.into(), &[Span { style, len: text.len() }], options);
                assert_eq!(result.rows.len(), fresh.rows.len(), "{text:?}");
                assert_eq!(result.size_in_lpxs, fresh.size_in_lpxs);
                for (a, b) in result.rows.iter().zip(&fresh.rows) {
                    assert_eq!((a.text.as_str(), a.text.start_in_parent(), a.newline),
                        (b.text.as_str(), b.text.start_in_parent(), b.newline));
                    assert_eq!(&result.text[a.text.start_in_parent()..a.text.end_in_parent()], a.text.as_str());
                    assert_eq!(a.origin_in_lpxs, b.origin_in_lpxs);
                    assert_eq!(a.width_in_lpxs, b.width_in_lpxs);
                }
                for i in 0..=text.len() {
                    assert_eq!(result.word_at(i), fresh.word_at(i));
                    if text.is_char_boundary(i) {
                        let cursor = Cursor { index: i, prefer_next_row: true };
                        let position = result.cursor_to_position(cursor);
                        let expected = fresh.cursor_to_position(cursor);
                        assert_eq!(position.row_index, expected.row_index);
                        assert_eq!(position.x_in_lpxs, expected.x_in_lpxs);
                    }
                }
                previous = Some(result);
            }
        }
    }

    fn assert_fresh(layouter: &mut Layouter, style: Style, options: LayoutOptions, edited: &LaidoutText) -> LaidoutText {
        let fresh = layouter.layout_shared(edited.text.clone(), &[Span { style, len: edited.text.len() }], options);
        assert_eq!(edited.size_in_lpxs, fresh.size_in_lpxs);
        assert_eq!(edited.rows.len(), fresh.rows.len());
        for (a, b) in edited.rows.iter().zip(&fresh.rows) {
            assert_eq!((a.text.start_in_parent(), a.text.as_str()), (b.text.start_in_parent(), b.text.as_str()));
            assert_eq!(a.newline, b.newline);
            assert_eq!(a.origin_in_lpxs, b.origin_in_lpxs);
            assert_eq!(a.width_in_lpxs, b.width_in_lpxs);
            assert_eq!(a.line_spacing_above_in_lpxs, b.line_spacing_above_in_lpxs);
            assert_eq!(a.line_spacing_below_in_lpxs, b.line_spacing_below_in_lpxs);
            assert_eq!(a.glyphs.len(), b.glyphs.len());
            for (a, b) in a.glyphs.iter().zip(&b.glyphs) {
                assert_eq!((a.id, a.cluster, a.font.id()), (b.id, b.cluster, b.font.id()));
                assert_eq!(a.origin_in_lpxs, b.origin_in_lpxs);
                assert_eq!(a.advance_in_ems, b.advance_in_ems);
                assert_eq!(a.offset_in_ems, b.offset_in_ems);
                assert_eq!(a.paint_bounds_in_lpxs(), b.paint_bounds_in_lpxs());
            }
            for x in [0.0, a.width_in_lpxs * 0.51, a.width_in_lpxs] {
                let point = Point::new(a.origin_in_lpxs.x + x, a.origin_in_lpxs.y);
                assert_eq!(edited.point_in_lpxs_to_cursor(point).index, fresh.point_in_lpxs_to_cursor(point).index);
            }
        }
        assert_eq!(edited.text_prefix_hash(edited.text.len()), fresh.text_prefix_hash(fresh.text.len()));
        fresh
    }

    #[test]
    fn soft_edits_move_real_glyphs_and_resume_inside_oversized_words() {
        let (mut layouter, style) = layouter();
        let options = LayoutOptions { wrap: true, max_width_in_lpxs: Some(91.0), ..Default::default() };
        for mut text in ["abc def ".repeat(150), "m".repeat(2048)] {
            let initial = layouter.layout_editor(&text, style, options, None);
            let prefix = &initial.rows[initial.rows.len() / 3];
            assert!(!prefix.glyphs.is_empty());
            let glyphs = prefix.glyphs.as_ptr();
            let index = prefix.glyph_index.clone();
            let start = prefix.text.start_in_parent();
            let append = EditorChange::new(text.len()..text.len(), text.len());
            text.push('x');
            let next = layouter.layout_editor(&text, style, options, Some((initial, append)));
            let reused = next.rows.iter().find(|row| row.text.start_in_parent() == start).unwrap();
            assert_eq!(reused.glyphs.as_ptr(), glyphs);
            assert!(Arc::ptr_eq(&reused.glyph_index, &index));
            assert_fresh(&mut layouter, style, options, &next);
            let tail = next.rows.last().unwrap().glyph_index.clone();
            let middle = text.len() / 2;
            text.replace_range(middle..middle + 1, "z");
            let change = EditorChange::new(middle..middle + 1, text.len());
            let edited = layouter.layout_editor(&text, style, options, Some((next, change)));
            assert!(Arc::ptr_eq(&edited.rows.last().unwrap().glyph_index, &tail));
            assert_fresh(&mut layouter, style, options, &edited);
        }
        assert_eq!(layouter.cache.bytes(), 0, "intermediate drafts must not be cached");
    }

    #[test]
    fn soft_edits_match_fresh_after_unicode_whitespace_and_metric_changes() {
        let (mut layouter, style) = layouter();
        let sans = FontId::from("soft-edit-sans");
        layouter.define_font(sans, FontDefinition {
            data: Arc::new(include_bytes!("../../../makepad-widgets/resources/NotoSans-Regular.ttf").to_vec()),
            index: 0, variations: Vec::new(), ascender_fudge_in_ems: 0.0, descender_fudge_in_ems: 0.0,
        });
        let mut text = "office affix 가나 e\u{301}\tword   ".repeat(12);
        let mut previous = None;
        for width in [91.0, 0.0, 132.0] {
            let options = LayoutOptions {
                wrap: true, max_width_in_lpxs: Some(width), align: 0.5,
                first_row_indent_in_lpxs: 7.0, first_row_min_line_spacing_below_in_lpxs: 32.0,
                line_spacing_scale: 1.25,
            };
            for replacement in ["a", "  ", "\t", "\n\n", "", "🇰🇷🇺🇸", "👩\u{200d}💻", "ffice", "\u{301}", "\u{a0}"] {
                let start = text.floor_char_boundary(text.len() / 2);
                let end = text.ceil_char_boundary(start + 1);
                let change = EditorChange::new(start..end, text.len());
                text.replace_range(start..end, replacement);
                let result = layouter.layout_editor(&text, style, options, previous.take().map(|old| (old, change)));
                assert_fresh(&mut layouter, style, options, &result);
                previous = Some(result);
            }
            layouter.redefine_font_family(style.font_family_id, FontFamilyDefinition { font_ids: vec![sans] });
            let result = layouter.layout_editor(&text, style, options, previous.take().map(|old| changed(old, &text)));
            assert_fresh(&mut layouter, style, options, &result);
            previous = Some(result);
        }
    }

    #[test]
    fn editor_tail_edits_keep_indexed_hits_visibility_and_selection_in_sync() {
        let (mut layouter, style) = layouter();
        let mut options = LayoutOptions {
            wrap: true, max_width_in_lpxs: Some(94.0), align: 0.5, line_spacing_scale: 0.8,
            ..Default::default()
        };
        let mut text = "head\tline\nwrapped paragraph e\u{301}\n".repeat(12);
        let mut editor = layouter.layout_editor(&text, style, options, None);
        let mut retained = None;
        for replacement in ["A", "\u{301}", "\n", "one two three\t", "🇬", "🇧", "\n\n", "가", "👩", "\u{200d}💻", "\n", "last"] {
            let at = text.len();
            let change = EditorChange::new(at..at, at);
            text.push_str(replacement);
            if replacement == "가" { retained = Some(editor.clone()); }
            editor = layouter.layout_editor(&text, style, options, Some((editor, change)));
            let fresh = assert_fresh(&mut layouter, style, options, &editor);
            assert_eq!(editor.text.as_str(), text);
            let selection = Selection {
                anchor: Cursor { index: text.len(), prefer_next_row: false },
                cursor: Cursor { index: 2, prefer_next_row: true },
            };
            for row in &editor.rows {
                let y = row.origin_in_lpxs.y;
                let clip = (y - 2.0, y + 3.0);
                assert_eq!(editor.visible_row_range(clip.0, clip.1), fresh.visible_row_range(clip.0, clip.1));
                assert_eq!(editor.selection_rects_in_lpxs_clipped(selection, clip.0, clip.1),
                    fresh.selection_rects_in_lpxs_clipped(selection, clip.0, clip.1));
                for delta in [-7.0, 0.0, 7.0] {
                    let point = Point::new(17.0, y + delta);
                    assert_eq!(editor.point_in_lpxs_to_cursor(point), fresh.point_in_lpxs_to_cursor(point));
                }
            }
            assert_eq!(editor.word_at(at), fresh.word_at(at));
        }
        let retained = retained.unwrap();
        assert!(retained.text.ends_with("\n\n"));
        assert_fresh(&mut layouter, style, options, &retained);
        let cut = "head\tline\nwrapped paragraph e\u{301}\n".len();
        let change = EditorChange::new(cut..text.len(), text.len());
        text.truncate(cut);
        editor = layouter.layout_editor(&text, style, options, Some((editor, change)));
        assert_fresh(&mut layouter, style, options, &editor);
        options.max_width_in_lpxs = Some(45.0);
        let change = EditorChange::new(cut..cut, cut);
        text.push_str("new line");
        editor = layouter.layout_editor(&text, style, options, Some((editor, change)));
        assert_fresh(&mut layouter, style, options, &editor);
    }

    #[test]
    fn aligned_editor_hits_follow_painted_glyphs_at_scaled_viewport_width() {
        let (mut layouter, style) = layouter();
        let scale = 1.5;
        let width = 180.0;
        let options = LayoutOptions {
            wrap: true, max_width_in_lpxs: Some(width / scale), align: 0.5, ..Default::default()
        };
        let result = layouter.layout_editor("ab\nc", style, options, None);
        let row = &result.rows[0];
        let start = Cursor { index: 0, prefer_next_row: true };
        let end = Cursor { index: 1, prefer_next_row: true };
        let left = (width - row.width_in_lpxs * scale) * 0.5;
        assert!(near(result.cursor_to_position(start).x_in_lpxs * scale, left));
        let x = left + row.glyphs[0].advance_in_lpxs() * scale * 0.75;
        assert_eq!(result.point_in_lpxs_to_cursor(Point::new(x / scale, row.origin_in_lpxs.y)).index, 1);
        let rect = result.selection_rects_in_lpxs(Selection { anchor: start, cursor: end })[0];
        assert!(near(rect.origin.x * scale, left));
        assert!(near(rect.size.width, row.glyphs[0].advance_in_lpxs()));
    }

    #[test]
    fn nested_split_offsets_are_relative_and_keep_the_original_parent() {
        let text = Substr::from("before café한글 after");
        let slice = text.substr("before ".len().."before café한글".len());
        let (a, b) = slice.split_at("café".len());
        assert_eq!(a.as_str(), "café");
        assert_eq!(b.as_str(), "한글");
        assert_eq!(b.start_in_parent(), "before café".len());
        assert!(Arc::ptr_eq(text.parent(), b.parent()));
    }

    #[test]
    fn shifted_pages_share_immutable_glyphs_and_match_fresh_carets_across_seams() {
        let (mut layouter, style) = layouter();
        let options = LayoutOptions {
            max_width_in_lpxs: Some(108.0), wrap: true, line_spacing_scale: 0.83,
            first_row_indent_in_lpxs: 8.0, first_row_min_line_spacing_below_in_lpxs: 41.0,
            align: 0.25,
        };
        let mut text = "head\n".repeat(80) + "old\n" + &"a가 e\u{301}\tend\n".repeat(160);
        let original = layouter.layout_editor(&text, style, options, None);
        let old_index = original.rows.len() - 2;
        let tail = &original.rows[old_index];
        let tail_byte = tail.text.start_in_parent();
        let mut edited = original.clone();
        let start = "head\n".len() * 80;
        let mut replaced = "old".len();
        for insertion in ["한글\nvery long line\nadded", "x", "🇰🇷👩\u{200d}💻\n", ""] {
            let change = EditorChange::new(start..start + replaced, text.len());
            text.replace_range(start..start + replaced, insertion);
            replaced = insertion.len();
            edited = layouter.layout_editor(&text, style, options, Some((edited, change)));
            let shifted = &edited.rows[edited.rows.len() - 2];
            assert_eq!(shifted.glyphs.as_ptr(), tail.glyphs.as_ptr());
            assert_eq!(tail.text.start_in_parent(), tail_byte);
            assert_eq!(shifted.text.start_in_parent(), tail_byte + insertion.len() - 3);
            let fresh = assert_fresh(&mut layouter, style, options, &edited);
            let selection = Selection {
                anchor: Cursor { index: 1, prefer_next_row: false },
                cursor: Cursor { index: text.len() - 1, prefer_next_row: true },
            };
            for (index, row) in fresh.rows.iter().enumerate() {
                let top = row.paint_top();
                let bottom = row.paint_bottom();
                assert_eq!(edited.visible_row_range(top, bottom), fresh.visible_row_range(top, bottom));
                assert_eq!(edited.selection_rects_in_lpxs_clipped(selection, top, bottom),
                    fresh.selection_rects_in_lpxs_clipped(selection, top, bottom));
                let y = row.cursor_boundary(fresh.rows.get(index + 1));
                assert_eq!(edited.y_in_lpxs_to_row_index(y), fresh.y_in_lpxs_to_row_index(y));
            }
        }
        assert_fresh(&mut layouter, style, options, &original);
    }

    #[test]
    fn editing_the_middle_moves_unchanged_glyph_buffers_without_mutating_readers() {
        let (mut layouter, style) = layouter();
        let edit = |l: &mut Layouter, source: &str, old: Option<Rc<LaidoutText>>| {
            l.layout_editor(source, style, LayoutOptions::default(), old.map(|old| changed(old, source)))
        };
        let initial = edit(&mut layouter, "one\ntwo\nthree", None);
        let first = initial.rows[0].glyphs.as_ptr();
        let last = initial.rows[2].glyphs.as_ptr();
        let next = edit(&mut layouter, "one\n한글\nanother\nthree", Some(initial));
        assert_eq!(next.rows[0].glyphs.as_ptr(), first);
        assert_eq!(next.rows[3].glyphs.as_ptr(), last);
        let end = edit(&mut layouter, "one\nx\nthree", Some(next.clone()));
        assert_eq!(end.rows[2].text.start_in_parent(), "one\nx\n".len());
        assert_eq!(next.rows[3].text.start_in_parent(), "one\n한글\nanother\n".len());
    }

    #[test]
    fn text_cache_evicts_by_bytes_and_bypasses_large_results_before_eviction() {
        let (mut layouter, style) = layouter();
        let a = "a".repeat(128);
        let b = "b".repeat(128);
        let sample = layout(&mut layouter, style, &a, None);
        let bytes = layouter.cache.bytes();
        let row = &sample.rows[0];
        assert!(bytes >= vec_bytes(&sample.rows) + vec_bytes(&row.glyphs)
            + row.glyph_index.retained_bytes() + sample.source_index.retained_bytes() + a.len());
        assert!(layouter.cached_bytes() > bytes);
        layouter.cache = TextCache::new(32, bytes * 4);
        let first = layout(&mut layouter, style, &a, None);
        let second = layout(&mut layouter, style, &b, None);
        for letter in ["c", "d", "e"] {
            layout(&mut layouter, style, &letter.repeat(128), None);
        }
        assert_eq!(layouter.cache.bytes(), bytes * 4);
        let big = "z".repeat(512);
        let uncached = layout(&mut layouter, style, &big, None);
        assert!(!Rc::ptr_eq(&uncached, &layout(&mut layouter, style, &big, None)));
        assert!(Rc::ptr_eq(&second, &layout(&mut layouter, style, &b, None)));
        assert!(!Rc::ptr_eq(&first, &layout(&mut layouter, style, &a, None)));
        layouter.redefine_font_family(style.font_family_id, FontFamilyDefinition {
            font_ids: vec![FontId::from("psess-wrap-test")],
        });
        assert_eq!(layouter.cache.bytes(), 0);
        assert_eq!(layouter.cached_bytes(), layouter.loader.cached_shape_bytes());
    }

    #[test]
    fn text_cache_preserves_slice_offsets_without_pinning_the_document() {
        let (mut layouter, style) = layouter();
        let text = "café\nline";
        let start = 8192;
        let parent: Arc<str> = format!("{}{text}", "x".repeat(start)).into();
        let weak = Arc::downgrade(&parent);
        let result = layouter.get_or_layout(OwnedLayoutParams {
            text: Substr::from(parent.clone()).substr(start..),
            spans: Rc::from([Span { style, len: text.len() }]),
            options: LayoutOptions::default(),
        });
        assert!(Arc::ptr_eq(result.text.parent(), &parent));
        let second = start + "café\n".len();
        assert_eq!(result.rows[1].text.start_in_parent(), second);
        let cursor = Cursor { index: second, prefer_next_row: true };
        assert_eq!(result.position_to_cursor(result.cursor_to_position(cursor)).index, second);
        let whole = layout(&mut layouter, style, text, None);
        assert_eq!(whole.rows[1].text.start_in_parent(), second - start);
        let slice = layouter.get_or_layout(OwnedLayoutParams {
            text: Substr::from(parent).substr(start..),
            spans: Rc::from([Span { style, len: text.len() }]),
            options: LayoutOptions::default(),
        });
        assert_eq!(slice.rows[1].text.start_in_parent(), second);
        drop((slice, result));
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn text_cache_charges_shared_shape_storage_and_respects_count_limits() {
        let (mut layouter, _) = layouter();
        let font = layouter.try_load_font(FontId::from("psess-wrap-test")).unwrap();
        let fonts: Rc<[_]> = Rc::from([font]);
        let shape = |shaper: &mut shaper::Shaper, text| {
            shaper.get_or_shape(shaper::ShapeParams { text, fonts: fonts.clone() })
        };
        let mut shaper = shaper::Shaper::new(shaper::Settings { cache_size: 1 });
        let parent = Substr::from(format!("{}café", "x".repeat(512)));
        let first = shape(&mut shaper, parent.substr(512..));
        assert!(shaper.cached_bytes() >= parent.len() + vec_bytes(&first.glyphs));
        assert!(Rc::ptr_eq(&first, &shape(&mut shaper, "café".into())));
        shape(&mut shaper, "new".into());
        assert!(!Rc::ptr_eq(&first, &shape(&mut shaper, "café".into())));
        let mut disabled = shaper::Shaper::new(shaper::Settings { cache_size: 0 });
        let before = shape(&mut disabled, "café".into());
        assert!(!Rc::ptr_eq(&before, &shape(&mut disabled, "café".into())));
        assert_eq!(disabled.cached_bytes(), 0);
    }

    #[test]
    fn text_cache_worker_only_retains_the_shaped_slice() {
        let (mut layouter, style) = layouter();
        let parent: Arc<str> = "café\n".repeat(512).into();
        let weak = Arc::downgrade(&parent);
        let spans = [Span { style, len: parent.len() }];
        let result = layouter.layout_shared(parent.clone().into(), &spans, LayoutOptions::default());
        assert!(Arc::ptr_eq(result.text.parent(), &parent));
        assert_eq!(result.rows[511].text.end_in_parent(), parent.len() - 1);
        assert_eq!(layouter.cache.bytes(), 0);
        assert!(layouter.cached_bytes() > 0 && layouter.cached_bytes() < parent.len());
        drop((result, parent));
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn resumable_break_stream_matches_whole_unicode_context() {
        for text in [
            "x".repeat(16384) + " word.",
            "a🇰🇷🇬🇧  \u{301}(x) \u{a0}👩\u{200d}💻한글 ".repeat(400),
            "a".repeat(4095) + " " + &"🇬🇧".repeat(1500) + "  b",
            "a".to_owned() + &"\u{301}".repeat(9000) + "\nend",
        ] {
            for context in [0, text.ceil_char_boundary(4093), text.ceil_char_boundary(8192)] {
                let expected = unicode_linebreak::linebreaks(&text)
                    .filter_map(|(end, _)| end.checked_sub(context).filter(|&i| i > 0));
                assert!(word_ends(&text, context).filter(|&i| i != 0).eq(expected));
            }
        }
    }

    #[test]
    fn wrapping_long_words_does_not_split_graphemes_or_drop_bytes_at_zero_width() {
        let (mut layouter, style) = layouter();
        let cluster = "a\u{301}";
        let source = cluster.repeat(45);
        let advance = layout(&mut layouter, style, cluster, None).size_in_lpxs.width;
        for n in [0, 1, 7, 16, 45] {
            let result = layout(&mut layouter, style, &source, Some(advance * n as f32 + 0.001));
            let per_row = n.max(1);
            assert_eq!(result.rows.len(), 45usize.div_ceil(per_row));
            for (i, row) in result.rows.iter().enumerate() {
                let start = i * per_row * cluster.len();
                assert_eq!(row.text.start_in_parent(), start);
                assert_eq!(row.text.as_str(), &source[start..(start + per_row * cluster.len()).min(source.len())]);
            }
        }
    }

    #[test]
    fn punctuation_moves_with_its_word() {
        let (mut layouter, style) = layouter();
        let width = layout(&mut layouter, style, "a word", None).size_in_lpxs.width + 0.01;
        let result = layout(&mut layouter, style, "a word.", Some(width));
        let rows: Vec<_> = result.rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(rows, ["a ", "word."]);
    }

    #[test]
    fn hanging_spaces_preserve_text_and_cursor_byte_ranges() {
        let (mut layouter, style) = layouter();
        let width = layout(&mut layouter, style, "word", None).size_in_lpxs.width + 0.01;
        let text = "word   café";
        let result = layout(&mut layouter, style, text, Some(width));
        assert_eq!(result.rows[0].text.as_str(), "word   ");
        assert_eq!(result.rows[1].text.as_str(), "café");
        assert_eq!(result.rows[1].text.start_in_parent(), 7);
        assert_eq!(result.rows[1].text.end_in_parent(), text.len());
        for index in [0, 4, 7, text.len()] {
            let cursor = Cursor { index, prefer_next_row: true };
            let position = result.cursor_to_position(cursor);
            assert_eq!(result.position_to_cursor(position).index, index);
        }
    }

    #[test]
    fn nonbreaking_space_stays_inside_the_word() {
        let (mut layouter, style) = layouter();
        let width = layout(&mut layouter, style, "a b", None).size_in_lpxs.width + 0.01;
        let result = layout(&mut layouter, style, "a b\u{a0}c", Some(width));
        let rows: Vec<_> = result.rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(rows, ["a ", "b\u{a0}c"]);
    }

    fn cell(layouter: &mut Layouter, style: Style) -> f32 {
        layout(layouter, style, "0", None).size_in_lpxs.width
    }

    fn near(actual: f32, expected: f32) -> bool {
        (actual - expected).abs() < 0.01
    }

    #[test]
    fn partial_grapheme_ranges_and_carets_snap_to_their_own_edges() {
        let (mut layouter, style) = layouter();
        for cluster in ["e\u{301}", "\u{1f469}\u{200d}\u{1f4bb}"] {
            let text = format!("title\np{cluster}tail{cluster}");
            let result = layout(&mut layouter, style, &text, None);
            let row = &result.rows[1];
            let cursor = |index, prefer_next_row| Cursor { index, prefer_next_row };
            for start in [1, row.text.len() - cluster.len()] {
                let end = start + cluster.len();
                let left = row.index_to_x_in_lpxs(start);
                let right = row.index_to_x_in_lpxs(end);
                assert!(left < right);
                assert_eq!(right == row.width_in_lpxs, end == row.text.len());
                let base = row.text.start_in_parent();
                for (offset, _) in cluster.char_indices().skip(1) {
                    let inside = base + start + offset;
                    assert_eq!(row.index_to_x_in_lpxs(start + offset), left);
                    for (prefer_next, x) in [(true, left), (false, right)] {
                        let caret = cursor(inside, prefer_next);
                        let pos = result.cursor_to_position(caret);
                        assert_eq!((pos.row_index, pos.x_in_lpxs), (1, row.origin_in_lpxs.x + x));
                        let rect = result.selection_rects_in_lpxs(Selection { anchor: caret, cursor: caret })[0];
                        assert_eq!((rect.origin.x, rect.size.width), (pos.x_in_lpxs, 0.0));
                    }
                    // Match just the base, or select the suffix in reverse. The
                    // range, not the cursor's wrap preference, owns the edges.
                    for anchor in [base + start, base + end] {
                        let rects = result.selection_rects_in_lpxs(Selection {
                            anchor: cursor(anchor, false), cursor: cursor(inside, anchor < inside),
                        });
                        assert_eq!(rects.len(), 1);
                        assert_eq!(rects[0].origin.x, row.origin_in_lpxs.x + left);
                        assert_eq!(rects[0].size.width, right - left);
                    }
                }
            }
        }
    }

    #[test]
    fn tabs_are_blank_glyphs_advancing_to_column_stops() {
        let (mut layouter, style) = layouter();
        let cell = cell(&mut layouter, style);
        let space = layout(&mut layouter, style, " ", None).rows[0].glyphs[0].id;
        let text = "\t\tab\tc\n1\t2";
        let result = layout(&mut layouter, style, text, None);
        let rows: Vec<_> = result.rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(rows, ["\t\tab\tc", "1\t2"]);
        assert_eq!(result.text.as_str(), text);
        for row in &result.rows {
            for glyph in &row.glyphs {
                assert_ne!(glyph.id, 0, "missing glyph at byte {} of {:?}", glyph.cluster, row.text.as_str());
                if row.text.as_bytes()[glyph.cluster] == b'\t' {
                    assert_eq!(glyph.id, space);
                }
            }
        }
        // Leading tabs indent by whole stops; a tab after text reaches the next stop.
        let columns = [0.0, 4.0, 8.0, 9.0, 10.0, 12.0, 13.0];
        for (index, column) in columns.into_iter().enumerate() {
            let x = result.rows[0].index_to_x_in_lpxs(index);
            assert!(near(x / cell, column), "byte {index} at {} cells", x / cell);
            let cursor = Cursor { index, prefer_next_row: true };
            assert_eq!(result.position_to_cursor(result.cursor_to_position(cursor)).index, index);
        }
        assert!(near(result.rows[1].index_to_x_in_lpxs(2) / cell, 4.0));
        let first_tab = result.selection_rects_in_lpxs(Selection {
            anchor: Cursor { index: 0, prefer_next_row: true },
            cursor: Cursor { index: 1, prefer_next_row: false },
        });
        assert!(near(first_tab[0].size.width / cell, 4.0));
    }

    #[test]
    fn other_controls_are_blank_and_zero_width() {
        let (mut layouter, style) = layouter();
        let cell = cell(&mut layouter, style);
        let text = "a\r\nb\u{1b}[0m\u{c}\u{7f}\u{85}";
        let result = layout(&mut layouter, style, text, None);
        let rows: Vec<_> = result.rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(rows, ["a\r", "b\u{1b}[0m\u{c}\u{7f}\u{85}"]);
        assert!(result.rows.iter().all(|row| row.glyphs.iter().all(|glyph| glyph.id != 0)));
        assert!(near(result.rows[0].width_in_lpxs / cell, 1.0));
        assert!(near(result.rows[1].width_in_lpxs / cell, 4.0));
    }

    #[test]
    fn wrapping_measures_tabs_at_their_stops_and_hangs_them() {
        let (mut layouter, style) = layouter();
        let cell = cell(&mut layouter, style);
        let text = "ab\tcd";
        assert!(near(layout(&mut layouter, style, text, None).size_in_lpxs.width / cell, 6.0));
        let mut rows = |width: f32| -> Vec<String> {
            layout(&mut layouter, style, text, Some(width)).rows.iter().map(|row| row.text.as_str().to_owned()).collect()
        };
        assert_eq!(rows(6.0 * cell + 0.01), ["ab\tcd"]);
        // Counting the TAB as one space would claim five cells and overflow this row.
        assert_eq!(rows(5.0 * cell + 0.01), ["ab\t", "cd"]);
    }

    #[test]
    fn a_first_row_indent_continues_the_tab_stops_of_its_line() {
        let (mut layouter, style) = layouter();
        let cell = cell(&mut layouter, style);
        // A run painted two cells into a line: its TAB ends at the line's first stop.
        let text = "\tc";
        let result = layouter.get_or_layout(BorrowedLayoutParams {
            text,
            spans: &[Span { style, len: text.len() }],
            options: LayoutOptions { first_row_indent_in_lpxs: 2.0 * cell, ..LayoutOptions::default() },
        });
        assert!(near(result.rows[0].index_to_x_in_lpxs(1) / cell, 4.0));
        assert!(near(result.size_in_lpxs.width / cell, 5.0));
    }
}
