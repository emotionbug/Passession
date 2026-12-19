//! Immutable editor pages. A page owns only its own UTF-8 and retains no parent
//! layout. A splice replaces the seam pages and moves page descriptors, not all
//! following row headers, glyphs, caret maps or line-break probes.
use {
    super::{
        async_layout::retire_rows,
        cache::{vec_bytes, RC_HEADER_BYTES},
        layouter::{LaidoutGlyph, LaidoutRow, RowBreak},
        substr::Substr,
    },
    std::{cell::OnceCell, mem, ops::{Deref, Index, Range}, rc::Rc},
};

const PAGE: usize = 64;

// Keep ordinary, non-editor layout and worker transfer allocation-free here.
// Only editor glyphs are shared, including when a reader holds the old draft.
#[derive(Clone, Debug)]
pub struct RowGlyphs(Storage);

#[derive(Clone, Debug)]
enum Storage {
    Owned(Vec<LaidoutGlyph>),
    Shared(Rc<Vec<LaidoutGlyph>>),
}

impl RowGlyphs {
    pub(super) fn new(glyphs: Vec<LaidoutGlyph>, editable: bool) -> Self {
        Self(if editable { Storage::Shared(Rc::new(glyphs)) } else { Storage::Owned(glyphs) })
    }

    pub(super) fn owned_mut(&mut self) -> &mut Vec<LaidoutGlyph> {
        let Storage::Owned(glyphs) = &mut self.0 else { unreachable!() };
        glyphs
    }

    pub(super) fn into_owned(self) -> Vec<LaidoutGlyph> {
        let Storage::Owned(glyphs) = self.0 else { unreachable!() };
        glyphs
    }

    pub(super) fn retire(&mut self, budget: &mut usize) -> bool {
        let glyphs = match &mut self.0 {
            Storage::Owned(glyphs) => glyphs,
            Storage::Shared(glyphs) => {
                let Some(glyphs) = Rc::get_mut(glyphs) else { return true };
                glyphs
            }
        };
        let count = glyphs.len().min(*budget);
        glyphs.truncate(glyphs.len() - count);
        *budget -= count;
        glyphs.is_empty()
    }
}

impl Deref for RowGlyphs {
    type Target = Vec<LaidoutGlyph>;
    fn deref(&self) -> &Self::Target {
        match &self.0 { Storage::Owned(glyphs) => glyphs, Storage::Shared(glyphs) => glyphs }
    }
}

impl<'a> IntoIterator for &'a RowGlyphs {
    type Item = &'a LaidoutGlyph;
    type IntoIter = std::slice::Iter<'a, LaidoutGlyph>;
    fn into_iter(self) -> Self::IntoIter { self.iter() }
}

#[derive(Debug)]
struct Page {
    rows: Vec<LaidoutRow>,
    breaks: Vec<RowBreak>,
    bytes: usize,
    allocations: usize,
    width: f32,
    top: f32,
    bottom: f32,
    max_spacing: f32,
    uniform_spacing: Option<f32>,
    has_newline: bool,
}

impl Drop for Page {
    fn drop(&mut self) { retire_rows(&mut self.rows, self.allocations); }
}

impl Page {
    fn new(source: &Substr, mut rows: Vec<LaidoutRow>, breaks: Vec<RowBreak>) -> Self {
        let start = rows[0].text.start_in_parent();
        let last = rows.last().unwrap();
        let end = last.text.end_in_parent() + usize::from(last.newline);
        let block = if start == 0 && end == source.len() {
            source.clone()
        } else {
            Substr::from(&source[start..end])
        };
        // The last seam can contain rows from both sides of a vertical shift.
        for i in 1..rows.len() {
            rows[i].origin_in_lpxs.y = rows[i - 1].origin_in_lpxs.y
                + rows[i - 1].line_spacing_in_lpxs(&rows[i]);
        }
        let mut allocations = block.len();
        let mut width = rows[0].width_in_lpxs;
        let mut top = f32::INFINITY;
        let mut bottom = f32::NEG_INFINITY;
        for row in &mut rows {
            let offset = row.text.start_in_parent() - start;
            row.text.slice = block.substr(offset..offset + row.text.len());
            width = width.max(row.width_in_lpxs);
            top = top.min(-row.ascender_in_lpxs).min(row.glyph_index.top);
            bottom = bottom.max(-row.descender_in_lpxs).max(row.glyph_index.bottom);
            allocations += vec_bytes(&row.glyphs) + RC_HEADER_BYTES + mem::size_of::<Vec<LaidoutGlyph>>()
                + row.glyph_index.retained_bytes();
        }
        let mut spacings = rows.windows(2).map(|pair| pair[0].line_spacing_in_lpxs(&pair[1]));
        let mut max_spacing = spacings.next().unwrap_or(0.0);
        let mut uniform_spacing = (max_spacing >= 0.0).then_some(max_spacing);
        for spacing in spacings {
            if spacing != max_spacing { uniform_spacing = None; }
            max_spacing = max_spacing.max(spacing);
        }
        let has_newline = rows.iter().any(|row| row.newline);
        Self { rows, breaks, bytes: block.len(), allocations, width, top, bottom, max_spacing, uniform_spacing, has_newline }
    }

    // Preserve the exact sequence of f32 additions used by fresh layout. In one
    // exponent bin a repeated positive step has constant ULP stride after the
    // first addition (including round-to-even ties). Replay mixed metrics and
    // pages crossing exponent boundaries, never approximate by a y translation.
    fn extent(&self, y: f32) -> (f32, f32, f32) {
        if let Some(step) = self.uniform_spacing {
            let n = self.rows.len() - 1;
            if n == 0 { return (y, y, y); }
            let first = y + step;
            let end = first + ((first + step) - first) * (n - 1) as f32;
            if y >= 0.0 && y.to_bits() >> 23 == end.to_bits() >> 23 {
                return (y, end, end);
            }
        }
        let (mut low, mut high, mut last) = (y, y, y);
        for pair in self.rows.windows(2) {
            last += pair[0].line_spacing_in_lpxs(&pair[1]);
            low = low.min(last);
            high = high.max(last);
        }
        (low, high, last)
    }
}

#[derive(Debug)]
struct Placement {
    page: Rc<Page>,
    first: usize,
    start: usize,
    y: f32,
    last_y: f32,
    inspected: usize,
    width: f32,
    top: f32,
    suffix_top: f32,
    prefix_bottom: f32,
    prefix_cursor: f32,
    newline_pages: usize,
    translated: OnceCell<Vec<LaidoutRow>>,
}

impl Clone for Placement {
    fn clone(&self) -> Self {
        Self { page: self.page.clone(), translated: OnceCell::new(), ..*self }
    }
}

impl Placement {
    fn new(page: Page) -> Self {
        Self {
            page: Rc::new(page), first: 0, start: 0, y: 0.0, last_y: 0.0, inspected: 0, width: 0.0,
            top: f32::INFINITY, suffix_top: f32::INFINITY, prefix_bottom: f32::NEG_INFINITY,
            prefix_cursor: f32::NEG_INFINITY, newline_pages: 0, translated: OnceCell::new(),
        }
    }

    fn end(&self) -> usize { self.first + self.page.rows.len() }
    fn base(&self) -> usize { self.page.rows[0].text.start_in_parent() }
    fn probe(&self, index: usize) -> usize {
        self.start + (self.page.breaks[index].inspected - self.base())
    }

    fn place(&mut self, prev: Option<&Self>, next: Option<&Self>) -> bool {
        let old = (self.first, self.start, self.y, self.inspected, self.width, self.prefix_bottom, self.prefix_cursor, self.newline_pages);
        let row = &self.page.rows[0];
        let y = prev.map_or(row.ascender_in_lpxs, |p| {
            p.last_y + p.page.rows.last().unwrap().line_spacing_in_lpxs(row)
        });
        let start = prev.map_or(0, |p| p.start + p.page.bytes);
        if self.y != y || self.start != start { self.translated.take(); }
        self.first = prev.map_or(0, Placement::end);
        self.newline_pages = prev.map_or(0, |p| p.newline_pages) + usize::from(self.page.has_newline);
        self.start = start;
        self.y = y;
        self.width = prev.map_or(self.page.width, |p| p.width.max(self.page.width));
        self.inspected = self.probe(self.page.rows.len() - 1).max(prev.map_or(0, |p| p.inspected));
        let (low, high, last) = self.page.extent(y);
        self.last_y = last;
        self.top = low + self.page.top;
        self.prefix_bottom = (high + self.page.bottom).max(prev.map_or(f32::NEG_INFINITY, |p| p.prefix_bottom));
        let last_spacing = next.map_or(0.0, |n| self.page.rows.last().unwrap().line_spacing_in_lpxs(&n.page.rows[0]));
        self.prefix_cursor = (high + self.page.max_spacing.max(last_spacing) * 0.5)
            .max(prev.map_or(f32::NEG_INFINITY, |p| p.prefix_cursor));
        old != (self.first, self.start, self.y, self.inspected, self.width, self.prefix_bottom, self.prefix_cursor, self.newline_pages)
    }

    fn rows(&self) -> &[LaidoutRow] {
        let rows = &self.page.rows;
        if self.start == self.base() && self.y == rows[0].origin_in_lpxs.y { return rows; }
        self.translated.get_or_init(|| {
            let mut placed = rows.clone();
            let mut y = self.y;
            for (i, row) in placed.iter_mut().enumerate() {
                if i != 0 { y += rows[i - 1].line_spacing_in_lpxs(row); }
                row.origin_in_lpxs.y = y;
                row.text.start = self.start + (row.text.start_in_parent() - self.base());
            }
            placed
        })
    }
}

#[derive(Debug, Default, Clone)]
pub(super) struct Pages(Vec<Placement>);

impl Pages {
    fn at(&self, i: usize) -> usize { self.0.partition_point(|p| p.end() <= i) }
    pub(super) fn len(&self) -> usize { self.0.last().map_or(0, Placement::end) }
    pub(super) fn width(&self) -> f32 { self.0.last().unwrap().width }
    pub(super) fn height(&self) -> f32 {
        let p = self.0.last().unwrap();
        p.last_y - p.page.rows.last().unwrap().descender_in_lpxs
    }
    fn get(&self, i: usize) -> Option<&LaidoutRow> {
        let page = self.0.get(self.at(i))?;
        Some(&page.rows()[i - page.first])
    }
    pub(super) fn first_dirty(&self, prefix: usize) -> usize {
        let page = self.0.partition_point(|p| p.inspected < prefix);
        let Some(p) = self.0.get(page) else { return self.len() };
        p.first + p.page.breaks.partition_point(|br| p.start + (br.inspected - p.base()) < prefix)
    }
    pub(super) fn row_break(&self, index: usize) -> RowBreak {
        let page = self.at(index);
        let p = &self.0[page];
        let i = index - p.first;
        let prior = if page == 0 { 0 } else { self.0[page - 1].inspected };
        RowBreak { inspected: p.probe(i).max(prior), ..p.page.breaks[i] }
    }
    pub(super) fn next_newline(&self, offset: usize) -> Option<usize> {
        let page = self.0.partition_point(|p| p.start + p.page.bytes <= offset);
        let current = self.0.get(page)?;
        let find = |p: &Placement| {
            p.page.rows.iter().filter(|row| row.newline)
                .map(|row| p.start + (row.text.end_in_parent() - p.base()))
                .find(|&byte| byte >= offset)
        };
        if current.page.has_newline {
            if let Some(byte) = find(current) { return Some(byte); }
        }
        let next = self.0.partition_point(|p| p.newline_pages <= current.newline_pages);
        self.0.get(next).and_then(find)
    }

    pub(super) fn row_starting_at(&self, offset: usize) -> Option<usize> {
        let page = self.0.partition_point(|p| p.start <= offset).checked_sub(1)?;
        let p = &self.0[page];
        let byte = p.base() + (offset - p.start);
        p.page.rows.binary_search_by_key(&byte, |row| row.text.start_in_parent()).ok().map(|i| p.first + i)
    }

    pub(super) fn splice(
        &mut self, source: &Substr, replaced: Range<usize>, rows: Vec<LaidoutRow>, breaks: Vec<RowBreak>,
    ) {
        let mut first = self.at(replaced.start);
        let mut last = self.at(replaced.end);
        if last < self.0.len() && self.0[last].first < replaced.end { last += 1; }
        // Keep neighbouring fragments from degenerating to one page per edit.
        if first > 0 && self.0[first - 1].page.rows.len() < PAGE / 2 { first -= 1; }
        if last < self.0.len() && self.0[last].page.rows.len() < PAGE / 2 { last += 1; }
        let start = if first == 0 { 0 } else { self.0[first - 1].end() };
        let end = if last == 0 { 0 } else { self.0[last - 1].end() };
        let total = end - start - replaced.len() + rows.len();
        let mut pages = Vec::with_capacity(total.div_ceil(PAGE));
        let mut items = Vec::new();
        let mut probes = Vec::new();
        let mut push = |row: LaidoutRow, br| {
            if items.is_empty() {
                let count = (total - pages.len() * PAGE).min(PAGE);
                items.reserve_exact(count);
                probes.reserve_exact(count);
            }
            items.push(row);
            probes.push(br);
            if items.len() == PAGE {
                pages.push(Placement::new(Page::new(source, mem::take(&mut items), mem::take(&mut probes))));
            }
        };
        for i in start..replaced.start { push(self.get(i).unwrap().clone(), self.row_break(i)); }
        let mut byte = rows.last().map_or_else(|| {
            if replaced.start == 0 { 0 } else {
                let prev = self.get(replaced.start - 1).unwrap();
                prev.text.end_in_parent() + usize::from(prev.newline)
            }
        }, |row| row.text.end_in_parent() + usize::from(row.newline));
        let mut inspected = breaks.last().map_or(0, |br| br.inspected);
        for (row, br) in rows.into_iter().zip(breaks) { push(row, br); }
        for i in replaced.end..end {
            let mut row = self.get(i).unwrap().clone();
            let mut br = self.row_break(i);
            inspected = inspected.max(byte + (br.inspected - row.text.start_in_parent()));
            br.inspected = inspected;
            row.text.start = byte;
            byte += row.text.len() + usize::from(row.newline);
            push(row, br);
        }
        if !items.is_empty() { pages.push(Placement::new(Page::new(source, items, probes))); }
        let changed_end = first + pages.len();
        self.0.splice(first..last, pages);
        let mut stop = self.0.len();
        for i in first.saturating_sub(1)..self.0.len() {
            let (prev, rest) = self.0.split_at_mut(i);
            let (p, next) = rest.split_first_mut().unwrap();
            if !p.place(prev.last(), next.first()) && i >= changed_end {
                stop = i;
                break;
            }
        }
        let mut top = self.0.get(stop).map_or(f32::INFINITY, |p| p.suffix_top);
        for (i, p) in self.0[..stop].iter_mut().enumerate().rev() {
            top = top.min(p.top);
            if i < first && p.suffix_top == top { break; }
            p.suffix_top = top;
        }
        if self.0.capacity() > 64 && self.0.capacity() / 4 > self.0.len() { self.0.shrink_to_fit(); }
    }

    fn visible(&self, top: f32, bottom: f32) -> Range<usize> {
        // Block overhang extrema are conservative; refine the two edges using
        // the same per-row paint bounds as a non-editable SourceIndex.
        let first = self.0.partition_point(|p| p.prefix_bottom < top);
        let last = self.0.partition_point(|p| p.suffix_top <= bottom);
        let start = self.0[first..].iter().find_map(|p| {
            p.rows().iter().position(|r| r.paint_bottom() >= top).map(|i| p.first + i)
        }).unwrap_or(self.len());
        let end = self.0[..last].iter().rev().find_map(|p| {
            p.rows().iter().rposition(|r| r.paint_top() <= bottom).map(|i| p.first + i + 1)
        }).unwrap_or(0);
        start.min(end)..end
    }

    fn row_at_y(&self, y: f32) -> usize {
        if y < 0.0 { return 0; }
        let first = self.0.partition_point(|p| p.prefix_cursor <= y);
        for p in &self.0[first..] {
            for (i, row) in p.rows().iter().enumerate() {
                let next = p.rows().get(i + 1).or_else(|| self.get(p.end()));
                if row.cursor_boundary(next) > y { return p.first + i; }
            }
        }
        self.len().saturating_sub(1)
    }
}

/// Flat storage for ordinary layouts; immutable shared pages for editable ones.
#[derive(Clone, Debug, Default)]
pub struct LaidoutRows {
    flat: Vec<LaidoutRow>,
    pages: Option<Box<Pages>>,
    contiguous: OnceCell<Vec<LaidoutRow>>,
}

impl From<Vec<LaidoutRow>> for LaidoutRows {
    fn from(flat: Vec<LaidoutRow>) -> Self { Self { flat, ..Self::default() } }
}

impl LaidoutRows {
    pub(super) fn paged(pages: Pages) -> Self { Self { pages: Some(Box::new(pages)), ..Self::default() } }
    pub(super) fn pages(&self) -> &Pages { self.pages.as_ref().unwrap() }
    pub(super) fn take_pages(&mut self) -> Pages { *self.pages.take().unwrap() }
    pub(super) fn flat_mut(&mut self) -> &mut Vec<LaidoutRow> { &mut self.flat }
    pub(super) fn visible(&self, top: f32, bottom: f32) -> Option<Range<usize>> {
        self.pages.as_ref().map(|pages| pages.visible(top, bottom))
    }
    pub(super) fn row_at_y(&self, y: f32) -> Option<usize> { self.pages.as_ref().map(|p| p.row_at_y(y)) }
    pub fn len(&self) -> usize { self.pages.as_ref().map_or(self.flat.len(), |p| p.len()) }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn first(&self) -> Option<&LaidoutRow> { self.get(0) }
    pub fn last(&self) -> Option<&LaidoutRow> { self.get(self.len().checked_sub(1)?) }
    pub fn get(&self, i: usize) -> Option<&LaidoutRow> {
        match &self.pages { Some(pages) => pages.get(i), None => self.flat.get(i) }
    }
    pub fn iter(&self) -> RowsIter<'_> { RowsIter { rows: self, range: 0..self.len() } }
    pub(super) fn cursor_row(&self, byte: usize, prefer_next: bool) -> usize {
        let before = |row: &LaidoutRow, end: usize| end < byte || (end == byte && !row.newline && prefer_next);
        let Some(pages) = &self.pages else {
            return self.flat.partition_point(|row| before(row, row.text.end_in_parent()));
        };
        let p = pages.0.partition_point(|p| {
            let last = p.page.rows.last().unwrap();
            before(last, p.start + (last.text.end_in_parent() - p.base()))
        });
        pages.0.get(p).map_or_else(|| self.len(), |p| {
            p.first + p.page.rows.partition_point(|row| before(row, p.start + (row.text.end_in_parent() - p.base())))
        })
    }
}

impl Deref for LaidoutRows {
    type Target = Vec<LaidoutRow>;
    fn deref(&self) -> &Self::Target {
        if self.pages.is_none() { return &self.flat; }
        // Only an explicit contiguous-slice consumer needs this view. Indexed
        // editor painting, hit testing and iteration never request it.
        self.contiguous.get_or_init(|| self.iter().cloned().collect())
    }
}

impl Index<usize> for LaidoutRows {
    type Output = LaidoutRow;
    fn index(&self, i: usize) -> &Self::Output { self.get(i).unwrap() }
}

impl Index<Range<usize>> for LaidoutRows {
    type Output = [LaidoutRow];
    fn index(&self, range: Range<usize>) -> &Self::Output { &self.deref()[range] }
}

pub struct RowsIter<'a> {
    rows: &'a LaidoutRows,
    range: Range<usize>,
}

impl<'a> Iterator for RowsIter<'a> {
    type Item = &'a LaidoutRow;
    fn next(&mut self) -> Option<Self::Item> { self.rows.get(self.range.next()?) }
    fn size_hint(&self) -> (usize, Option<usize>) { self.range.size_hint() }
}
impl DoubleEndedIterator for RowsIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> { self.rows.get(self.range.next_back()?) }
}
impl ExactSizeIterator for RowsIter<'_> {}
impl<'a> IntoIterator for &'a LaidoutRows {
    type Item = &'a LaidoutRow;
    type IntoIter = RowsIter<'a>;
    fn into_iter(self) -> Self::IntoIter { self.iter() }
}
