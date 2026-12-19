use {
    super::{
        async_layout::{immediate, Budget},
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
        immediate(Self::build(text, rows, &Budget::unlimited()))
    }

    pub(super) async fn build(text: &Substr, rows: &[LaidoutRow], budget: &Budget) -> Self {
        let mut index = Self {
            row_bottoms: Vec::with_capacity(rows.len()),
            row_tops: Vec::with_capacity(rows.len()),
            cursor_boundaries: Vec::with_capacity(rows.len()),
            ..Self::default()
        };
        let mut bottom = f32::NEG_INFINITY;
        let mut boundary = f32::NEG_INFINITY;
        for (i, row) in rows.iter().enumerate() {
            if i % 128 == 0 { budget.spend((rows.len() - i).min(128)).await; }
            index.row_allocations += vec_bytes(&row.glyphs) + row.glyph_index.retained_bytes();
            bottom = bottom.max(row.paint_bottom());
            index.row_bottoms.push(bottom);
            boundary = boundary.max(row.cursor_boundary(rows.get(i + 1)));
            index.cursor_boundaries.push(boundary);
            index.row_tops.push(row.paint_top());
        }
        let mut top = f32::INFINITY;
        for chunk in index.row_tops.rchunks_mut(512) {
            budget.spend(chunk.len() / 4).await;
            for value in chunk.iter_mut().rev() {
                top = top.min(*value);
                *value = top;
            }
        }
        index.hashes = OnceLock::from(Self::hashes(text, budget).await);
        index.words = OnceLock::from(Self::words(text, budget).await);
        index
    }

    async fn words(text: &str, budget: &Budget) -> Vec<usize> {
        let mut words = Vec::new();
        for (start, word) in text.split_word_bound_indices() {
            budget.spend(word.len()).await;
            words.push(start + word.len());
        }
        words
    }

    async fn hashes(text: &str, budget: &Budget) -> Vec<u64> {
        let mut hashes = Vec::with_capacity(text.len() / HASH_STRIDE + 1);
        let mut hash = 0u64;
        hashes.push(hash);
        for chunk in text.as_bytes().chunks_exact(HASH_STRIDE) {
            budget.spend(HASH_STRIDE / 8).await;
            for &byte in chunk { hash = hash.wrapping_mul(257).wrapping_add(byte as u64 + 1); }
            hashes.push(hash);
        }
        hashes
    }

    pub(super) fn retained_bytes(&self) -> usize {
        RC_HEADER_BYTES + size_of::<Self>() + self.hashes.get().map_or(0, vec_bytes)
            + self.words.get().map_or(0, vec_bytes)
            + vec_bytes(&self.row_bottoms) + vec_bytes(&self.row_tops) + vec_bytes(&self.cursor_boundaries)
    }

    pub fn prefix_hash(&self, text: &str, end: usize) -> u64 {
        let end = end.min(text.len());
        let sample = end / HASH_STRIDE;
        let hashes = self.hashes.get_or_init(|| immediate(Self::hashes(text, &Budget::unlimited())));
        text.as_bytes()[sample * HASH_STRIDE..end].iter().fold(hashes[sample], |hash, byte| {
            hash.wrapping_mul(257).wrapping_add(*byte as u64 + 1)
        })
    }

    pub fn word_at(&self, byte: usize, text: &str) -> (usize, usize) {
        let words = self.words.get_or_init(|| immediate(Self::words(text, &Budget::unlimited())));
        if words.is_empty() { return (0, 0); }
        let index = words.partition_point(|&end| end <= byte.min(text.len() - 1));
        (if index == 0 { 0 } else { words[index - 1] }, words[index])
    }

    pub fn paint_y_bounds(&self) -> Option<(f32, f32)> {
        Some((*self.row_tops.first()?, *self.row_bottoms.last()?))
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
    pub(super) top: f32,
    pub(super) bottom: f32,
}

impl GlyphIndex {
    pub async fn new(text: &str, glyphs: &[LaidoutGlyph], width: f32, budget: &Budget) -> Self {
        let mut rights = Vec::with_capacity(glyphs.len());
        let mut lefts = Vec::with_capacity(glyphs.len());
        let mut right = f32::NEG_INFINITY;
        let mut top = f32::INFINITY;
        let mut bottom = f32::NEG_INFINITY;
        for (i, glyph) in glyphs.iter().enumerate() {
            if i % 256 == 0 { budget.spend((glyphs.len() - i).min(256)).await; }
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
        for chunk in lefts.rchunks_mut(512) {
            budget.spend(chunk.len() / 4).await;
            for value in chunk.iter_mut().rev() { left = left.min(*value); *value = left; }
        }
        let mut stops = Vec::new();
        let mut group = 0;
        let mut threshold = f32::NEG_INFINITY;
        let mut checkpoint = 0;
        while group < glyphs.len() {
            if group >= checkpoint {
                budget.spend((glyphs.len() - group).min(256)).await;
                checkpoint = group + 256;
            }
            let start = glyphs[group].cluster;
            let mut next = group + 1;
            while next < glyphs.len() && glyphs[next].cluster == start {
                if next % 512 == 0 { budget.spend(128).await; }
                next += 1;
            }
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

    pub fn index_to_x(&self, index: usize, len: usize, width: f32, prefer_start: bool) -> f32 {
        // The row end is an implicit stop, including after a multi-byte final grapheme.
        if index >= len { return width; }
        let at = match self.stops.binary_search_by_key(&index, |entry| entry.0) {
            Ok(at) => at,
            Err(at) if prefer_start => at.saturating_sub(1),
            Err(at) => at,
        };
        self.stops.get(at).map_or(width, |stop| stop.1)
    }

    pub fn x_to_index(&self, x: f32, len: usize) -> usize {
        let index = self.stops.partition_point(|&(_, _, threshold)| threshold <= x);
        self.stops.get(index).map_or(len, |stop| stop.0)
    }
}
