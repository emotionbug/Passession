use {
    super::{
        cache::{vec_bytes, RC_HEADER_BYTES},
        layouter::{LaidoutGlyph, LaidoutRow},
        substr::Substr,
    },
    std::{mem::size_of, ops::Range, sync::OnceLock},
    unicode_segmentation::UnicodeSegmentation,
};

const HASH_STRIDE: usize = 4096;

/// Read-only layouts build all indexes on their layout thread. Editable
/// snapshots use caret and visibility indexes, but seldom need word lookup.
#[derive(Debug, Default)]
pub(super) struct SourceIndex {
    hashes: OnceLock<Vec<u64>>,
    words: OnceLock<Vec<usize>>,
    // Row backing allocations, counted while building the visibility index.
    // Retiring a snapshot must not walk all its rows on the UI thread.
    pub(super) row_allocations: usize,
    row_bottoms: Vec<f32>,
    row_tops: Vec<f32>,
    cursor_boundaries: Vec<f32>,
}

impl SourceIndex {
    pub fn new(text: &Substr, rows: &[LaidoutRow]) -> Self {
        let mut index = Self::default();
        index.extend_rows(rows);
        index.hashes.get_or_init(|| Self::hashes(text));
        index.words.get_or_init(|| Self::words(text));
        index
    }

    fn words(text: &str) -> Vec<usize> {
        text.split_word_bound_indices().map(|(start, word)| start + word.len()).collect()
    }

    fn hashes(text: &str) -> Vec<u64> {
        let mut hashes = Vec::with_capacity(text.len() / HASH_STRIDE + 1);
        let mut hash = 0u64;
        hashes.push(hash);
        for (index, byte) in text.bytes().enumerate() {
            hash = hash.wrapping_mul(257).wrapping_add(byte as u64 + 1);
            if (index + 1) % HASH_STRIDE == 0 { hashes.push(hash); }
        }
        hashes
    }

    pub(super) fn take_prefix(&mut self, rows: &[LaidoutRow], first: usize) -> Self {
        let mut prefix = std::mem::take(self);
        prefix.hashes.take();
        prefix.words.take();
        // The old layout still owns the discarded tail until deferred disposal.
        self.row_allocations = rows[first..].iter()
            .map(|row| vec_bytes(&row.glyphs) + row.glyph_index.retained_bytes()).sum();
        prefix.row_allocations -= self.row_allocations;
        prefix.row_bottoms.truncate(first);
        prefix.row_tops.truncate(first);
        // The midpoint before the changed row also depends on the new row.
        prefix.cursor_boundaries.truncate(first.saturating_sub(1));
        prefix
    }

    pub(super) fn extend_rows(&mut self, rows: &[LaidoutRow]) {
        let first = self.row_bottoms.len();
        let added = rows.len() - first;
        self.row_bottoms.reserve(added);
        self.row_tops.resize(rows.len(), f32::INFINITY);
        self.cursor_boundaries.reserve(rows.len() - self.cursor_boundaries.len());
        let mut bottom = self.row_bottoms.last().copied().unwrap_or(f32::NEG_INFINITY);
        for row in &rows[first..] {
            self.row_allocations += vec_bytes(&row.glyphs) + row.glyph_index.retained_bytes();
            let row_bottom = (row.origin_in_lpxs.y - row.descender_in_lpxs)
                .max(row.origin_in_lpxs.y + row.glyph_index.bottom);
            bottom = bottom.max(row_bottom);
            self.row_bottoms.push(bottom);
        }
        let mut boundary = self.cursor_boundaries.last().copied().unwrap_or(f32::NEG_INFINITY);
        for index in self.cursor_boundaries.len()..rows.len() {
            let row = &rows[index];
            let spacing = rows.get(index + 1).map_or(0.0, |next| row.line_spacing_in_lpxs(next));
            boundary = boundary.max(row.origin_in_lpxs.y + spacing * 0.5);
            self.cursor_boundaries.push(boundary);
        }
        // An overhanging mark can change earlier suffix minima. Stop only
        // when an unchanged row has the same minimum as before the edit.
        let mut top = f32::INFINITY;
        for index in (0..rows.len()).rev() {
            let row = &rows[index];
            top = top.min(row.origin_in_lpxs.y - row.ascender_in_lpxs)
                .min(row.origin_in_lpxs.y + row.glyph_index.top);
            if index < first && self.row_tops[index] == top { break; }
            self.row_tops[index] = top;
        }
        if self.row_bottoms.capacity() > 1024 && self.row_bottoms.capacity() / 4 > rows.len() {
            self.row_bottoms.shrink_to_fit();
            self.row_tops.shrink_to_fit();
            self.cursor_boundaries.shrink_to_fit();
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        RC_HEADER_BYTES + size_of::<Self>() + self.hashes.get().map_or(0, vec_bytes)
            + self.words.get().map_or(0, vec_bytes)
            + vec_bytes(&self.row_bottoms) + vec_bytes(&self.row_tops) + vec_bytes(&self.cursor_boundaries)
    }

    pub fn prefix_hash(&self, text: &str, end: usize) -> u64 {
        let end = end.min(text.len());
        let sample = end / HASH_STRIDE;
        let hashes = self.hashes.get_or_init(|| Self::hashes(text));
        text.as_bytes()[sample * HASH_STRIDE..end].iter().fold(hashes[sample], |hash, byte| {
            hash.wrapping_mul(257).wrapping_add(*byte as u64 + 1)
        })
    }

    pub fn word_at(&self, byte: usize, text: &str) -> (usize, usize) {
        let words = self.words.get_or_init(|| Self::words(text));
        if words.is_empty() { return (0, 0); }
        let index = words.partition_point(|&end| end <= byte.min(text.len() - 1));
        (if index == 0 { 0 } else { words[index - 1] }, words[index])
    }

    pub fn visible_rows(&self, top: f32, bottom: f32) -> Range<usize> {
        let start = self.row_bottoms.partition_point(|end| *end < top);
        let end = self.row_tops.partition_point(|start| *start <= bottom);
        start.min(end)..end
    }

    pub fn row_at_y(&self, y: f32) -> usize {
        if y < 0.0 { return 0; }
        self.cursor_boundaries.partition_point(|boundary| *boundary <= y).min(self.cursor_boundaries.len().saturating_sub(1))
    }
}

#[derive(Debug)]
pub(super) struct GlyphIndex {
    rights: Vec<f32>,
    lefts: Vec<f32>,
    // Source byte, caret x, monotone hit threshold.
    stops: Vec<(usize, f32, f32)>,
    top: f32,
    bottom: f32,
}

impl GlyphIndex {
    pub fn new(text: &str, glyphs: &[LaidoutGlyph], width: f32) -> Self {
        let mut rights = Vec::with_capacity(glyphs.len());
        let mut lefts = Vec::with_capacity(glyphs.len());
        let mut right = f32::NEG_INFINITY;
        let mut top = f32::INFINITY;
        let mut bottom = f32::NEG_INFINITY;
        for glyph in glyphs {
            let bounds = glyph.paint_bounds_in_lpxs();
            if bounds.size.height.is_finite() {
                top = top.min(bounds.origin.y);
                bottom = bottom.max(bounds.origin.y + bounds.size.height);
            } else {
                top = f32::NEG_INFINITY;
                bottom = f32::INFINITY;
            }
            if !bounds.size.width.is_finite() {
                right = f32::INFINITY;
                rights.push(right);
                lefts.push(f32::NEG_INFINITY);
                continue;
            }
            right = right.max(bounds.origin.x + bounds.size.width);
            rights.push(right);
            lefts.push(bounds.origin.x);
        }
        let mut left = f32::INFINITY;
        for value in lefts.iter_mut().rev() { left = left.min(*value); *value = left; }
        let mut stops = Vec::new();
        let mut group = 0;
        let mut threshold = f32::NEG_INFINITY;
        while group < glyphs.len() {
            let start = glyphs[group].cluster;
            let mut next = group + 1;
            while next < glyphs.len() && glyphs[next].cluster == start { next += 1; }
            let end = glyphs.get(next).map_or(text.len(), |glyph| glyph.cluster);
            let mut x = glyphs[group].origin_in_lpxs.x;
            let end_x = glyphs.get(next).map_or(width, |glyph| glyph.origin_in_lpxs.x);
            let cluster = &text[start..end];
            let mut record = |byte, x: f32, advance: f32| {
                threshold = threshold.max(x + 0.5 * advance);
                stops.push((byte, x, threshold));
            };
            if cluster.chars().nth(1).is_none() {
                record(start, x, end_x - x);
            } else {
                let advance = (end_x - x) / cluster.graphemes(true).count() as f32;
                for (offset, _) in cluster.grapheme_indices(true) {
                    record(start + offset, x, advance);
                    x += advance;
                }
            }
            group = next;
        }
        Self { rights, lefts, stops, top, bottom }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        RC_HEADER_BYTES + size_of::<Self>() + vec_bytes(&self.rights) + vec_bytes(&self.lefts)
            + vec_bytes(&self.stops)
    }

    pub fn visible(&self, left: f32, right: f32) -> Range<usize> {
        let start = self.rights.partition_point(|end| *end < left);
        let end = self.lefts.partition_point(|start| *start <= right);
        start.min(end)..end
    }

    pub fn index_to_x(&self, index: usize, width: f32) -> f32 {
        self.stops.binary_search_by_key(&index, |entry| entry.0).ok()
            .map_or(width, |at| self.stops[at].1)
    }

    pub fn x_to_index(&self, x: f32, len: usize) -> usize {
        let index = self.stops.partition_point(|&(_, _, threshold)| threshold <= x);
        self.stops.get(index).map_or(len, |stop| stop.0)
    }
}
