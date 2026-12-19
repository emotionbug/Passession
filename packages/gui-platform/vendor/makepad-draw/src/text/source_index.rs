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
#[derive(Debug)]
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
        let index = Self::editor(rows);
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

    pub(super) fn editor(rows: &[LaidoutRow]) -> Self {
        let mut row_allocations = 0;
        let mut row_bottoms = Vec::with_capacity(rows.len());
        let mut row_tops = Vec::with_capacity(rows.len());
        let mut cursor_boundaries = Vec::with_capacity(rows.len());
        let mut bottom = f32::NEG_INFINITY;
        let mut cursor_boundary = f32::NEG_INFINITY;
        for (index, row) in rows.iter().enumerate() {
            row_allocations += vec_bytes(&row.glyphs) + row.glyph_index.retained_bytes();
            let top = (row.origin_in_lpxs.y - row.ascender_in_lpxs)
                .min(row.origin_in_lpxs.y + row.glyph_index.top);
            let row_bottom = (row.origin_in_lpxs.y - row.descender_in_lpxs)
                .max(row.origin_in_lpxs.y + row.glyph_index.bottom);
            bottom = bottom.max(row_bottom);
            row_bottoms.push(bottom);
            row_tops.push(top);
            let spacing = rows.get(index + 1).map_or(0.0, |next| row.line_spacing_in_lpxs(next));
            // Prefix maxima preserve the original first-matching-row search.
            cursor_boundary = cursor_boundary.max(row.origin_in_lpxs.y + spacing * 0.5);
            cursor_boundaries.push(cursor_boundary);
        }
        let mut top = f32::INFINITY;
        for row_top in row_tops.iter_mut().rev() { top = top.min(*row_top); *row_top = top; }
        Self {
            hashes: OnceLock::new(), words: OnceLock::new(), row_allocations,
            row_bottoms, row_tops, cursor_boundaries,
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
