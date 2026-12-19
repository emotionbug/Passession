//! Keep source order (including ties) independent of visual order. Cells and
//! columns can go back up the page, and a tall run can overlap many later runs.
use super::{TextRun, laidout_size};
use makepad_widgets::{DVec2, Rect, dvec2};
use std::cell::{OnceCell, RefCell};
use std::ops::{Deref, Range};

const LEAF: usize = 12;

thread_local! {
    // A projected canvas immediately attaches its published runs again. Avoid
    // allocating a throwaway empty run buffer on every scroll frame.
    static EMPTY: std::rc::Rc<SelectionRuns> = std::rc::Rc::default();
}

pub(super) fn empty() -> std::rc::Rc<SelectionRuns> {
    EMPTY.with(Clone::clone)
}

#[derive(Clone, Default)]
pub(crate) struct SelectionRuns {
    runs: Vec<TextRun>,
    pub(crate) paths: crate::common::rich_copy::Paths,
    pub(crate) inserts: Vec<crate::common::rich_copy::Insert<super::super::images::ImageUri>>,
    last_char: Option<char>,
    geometry: OnceCell<Vec<Bounds>>,
    // Hash after each complete run, including its leading separator. Dragging
    // farther extends this frontier; dragging back never rehashes the prefix.
    hashes: RefCell<Vec<u64>>,
}

impl Deref for SelectionRuns {
    type Target = [TextRun];
    fn deref(&self) -> &Self::Target {
        &self.runs
    }
}

impl SelectionRuns {
    pub(super) fn source_len(&self) -> usize {
        self.last().map_or(0, |run| run.offset + run.len)
    }

    pub(super) fn push(&mut self, mut run: TextRun) -> usize {
        let len = self.source_len();
        // A separator represents a column even when the preceding cell is
        // empty. Never coalesce consecutive tabs or drop a leading empty cell.
        run.separator = self
            .last()
            .and_then(|prev| self.paths.block_separator(run.path, prev.path))
            .or_else(|| {
                run.separator
                    .filter(|&c| len > 0 && self.last_char != Some(c))
            });
        let offset = len + run.separator.map_or(0, char::len_utf8);
        run.offset = offset;
        self.last_char = run
            .laidout
            .text
            .chars()
            .next_back()
            .or(run.separator)
            .or(self.last_char);
        let index = self.len();
        self.runs.push(run);
        if let Some(tree) = self.geometry.get_mut() {
            let leaf = tree.len() / 2 + index / LEAF;
            if leaf < tree.len() {
                tree[leaf] = tree[leaf].union(Bounds::of(&self.runs[index..]));
                update_ancestors(tree, leaf);
            } else {
                // Grow only if another hit actually needs the larger index.
                self.geometry.take();
            }
        }
        offset
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        if self.len() == len {
            return;
        }
        let old_len = self.len();
        self.runs.truncate(len);
        self.last_char = self
            .iter()
            .rev()
            .find_map(|r| r.laidout.text.chars().next_back().or(r.separator));
        if len <= LEAF {
            self.geometry.take();
        } else if let Some(tree) = self.geometry.get_mut() {
            // Streaming normally replaces one partial leaf. Keep the spatial
            // tree over the immutable prefix, just as we keep its hashes.
            let leaves = tree.len() / 2;
            for i in len / LEAF..old_len.div_ceil(LEAF) {
                let start = (i * LEAF).min(len);
                tree[leaves + i] = Bounds::of(&self.runs[start..]);
                update_ancestors(tree, leaves + i);
            }
        }
        self.hashes.get_mut().truncate(len);
    }

    pub(super) fn place(&mut self, index: usize, x: f64) -> usize {
        let run = &mut self.runs[index];
        // The projection is row-relative; only inner horizontal scrolling
        // changes individual text origins. Pane clips stay fixed.
        if run.table_scroll.is_none() && run.origin.x != x {
            run.origin.x = x;
            if run.clip.is_none() {
                self.geometry.take();
            }
        }
        run.offset
    }

    pub(super) fn prefix_hash(&self, end: usize) -> u64 {
        if self.len() == 1 {
            return self[0].laidout.text_prefix_hash(end);
        }
        let complete = self.partition_point(|r| r.offset + r.len <= end);
        let mut hashes = self.hashes.borrow_mut();
        while hashes.len() < complete {
            let run = &self[hashes.len()];
            let before = hashes.last().copied().unwrap_or(0);
            hashes.push(append_hash(before, run, run.offset + run.len));
        }
        let hash = complete.checked_sub(1).map_or(0, |i| hashes[i]);
        self.get(complete)
            .map_or(hash, |run| append_hash(hash, run, end))
    }

    // A complete binary tree over contiguous source ranges. Small and
    // never-interacted-with rows don't need a spatial allocation.
    fn tree(&self) -> &[Bounds] {
        if self.len() <= LEAF {
            return &[];
        }
        self.geometry.get_or_init(|| {
            let leaves = self.len().div_ceil(LEAF).next_power_of_two();
            let mut tree = vec![Bounds::default(); 2 * leaves];
            for (index, chunk) in self.chunks(LEAF).enumerate() {
                tree[leaves + index] = Bounds::of(chunk);
            }
            for i in (1..leaves).rev() {
                tree[i] = tree[2 * i].union(tree[2 * i + 1]);
            }
            tree
        })
    }

    pub(super) fn nearest(&self, point: DVec2, handle: bool) -> Option<&TextRun> {
        let mut best = (f64::INFINITY, usize::MAX);
        let tree = self.tree();
        self.search(tree, 1, point, handle, &mut best);
        self.get(best.1)
    }

    fn search(
        &self,
        tree: &[Bounds],
        i: usize,
        point: DVec2,
        handle: bool,
        best: &mut (f64, usize),
    ) {
        let leaves = tree.len() / 2;
        if i < leaves {
            let mut left = 2 * i;
            let mut right = left + 1;
            let mut a = tree[left].lower_bound(point, handle);
            let mut b = tree[right].lower_bound(point, handle);
            if a > b {
                std::mem::swap(&mut left, &mut right);
                std::mem::swap(&mut a, &mut b);
            }
            if a.is_finite() && a <= best.0 {
                self.search(tree, left, point, handle, best);
            }
            if b.is_finite() && b <= best.0 {
                self.search(tree, right, point, handle, best);
            }
            return;
        }
        let first = if leaves == 0 { 0 } else { (i - leaves) * LEAF };
        for index in first..(first + LEAF).min(self.len()) {
            let run = &self[index];
            if run.laidout.rows.is_empty()
                || (!handle && run.clip.is_some_and(|clip| !clip.contains(point)))
            {
                continue;
            }
            let origin = run.position() + dvec2(run.inset, 0.0);
            let distance = distance(point, origin, origin + laidout_size(&run.laidout));
            if (distance, index) < *best {
                *best = (distance, index);
                if distance == 0.0 {
                    break;
                }
            }
        }
    }

    pub(super) fn for_visible(
        &self,
        range: Range<usize>,
        viewport: Option<Rect>,
        mut f: impl FnMut(&TextRun),
    ) {
        if range.is_empty() {
            return;
        }
        let Some(viewport) = viewport.filter(|_| range.len() > LEAF) else {
            self[range].iter().for_each(f);
            return;
        };
        let tree = self.tree();
        let leaves = tree.len() / 2;
        let mut index = range.start;
        while index < range.end {
            let leaf = index / LEAF;
            // Skip the largest aligned invisible subtree, then descend only
            // until we find an invisible subtree or reach a visible leaf.
            let mut count = 1usize << (leaves + leaf).trailing_zeros();
            while count > 1 && tree[(leaves + leaf) / count].intersects(viewport) {
                count /= 2;
            }
            let end = ((leaf + count) * LEAF).min(range.end);
            if count == 1 && tree[leaves + leaf].intersects(viewport) {
                self[index..end].iter().for_each(&mut f);
            }
            index = end;
        }
    }
}

fn update_ancestors(tree: &mut [Bounds], mut leaf: usize) {
    while leaf > 1 {
        leaf /= 2;
        tree[leaf] = tree[2 * leaf].union(tree[2 * leaf + 1]);
    }
}

fn append_hash(mut hash: u64, run: &TextRun, end: usize) -> u64 {
    if let Some(sep) = run.separator
        && end >= run.offset
    {
        for byte in sep.encode_utf8(&mut [0; 4]).bytes() {
            hash = hash.wrapping_mul(257).wrapping_add(byte as u64 + 1);
        }
    }
    let len = end.saturating_sub(run.offset);
    let mut exponent = len;
    let mut base = 257u64;
    while exponent != 0 {
        if exponent & 1 != 0 {
            hash = hash.wrapping_mul(base);
        }
        base = base.wrapping_mul(base);
        exponent >>= 1;
    }
    hash.wrapping_add(run.laidout.text_prefix_hash(len))
}

fn distance(point: DVec2, min: DVec2, max: DVec2) -> f64 {
    let dy = (min.y - point.y).max(point.y - max.y).max(0.0);
    let dx = (min.x - point.x).max(point.x - max.x).max(0.0);
    dy * 1000.0 + dx
}

#[derive(Clone, Copy)]
struct Bounds {
    min: DVec2,
    max: DVec2,
    clip: Option<Rect>,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            min: dvec2(f64::INFINITY, f64::INFINITY),
            max: dvec2(f64::NEG_INFINITY, f64::NEG_INFINITY),
            clip: None,
        }
    }
}

impl Bounds {
    fn of(chunk: &[TextRun]) -> Self {
        let mut bounds = Self::default();
        for run in chunk {
            let mut min = run.origin + dvec2(run.inset, 0.0);
            let mut max = min + laidout_size(&run.laidout);
            if run.clip.is_some() {
                // The pane is fixed but its content can move horizontally
                // between frames. Test individual columns only at the leaves.
                min.x = f64::NEG_INFINITY;
                max.x = f64::INFINITY;
            }
            if let Some((top, bottom)) = run.laidout.paint_y_bounds() {
                min.y = min.y.min(run.origin.y + top as f64);
                max.y = max.y.max(run.origin.y + bottom as f64);
            }
            bounds = bounds.union(Self {
                min,
                max,
                clip: run.clip,
            });
        }
        bounds
    }

    fn union(self, other: Self) -> Self {
        if self.min.x > self.max.x {
            return other;
        }
        if other.min.x > other.max.x {
            return self;
        }
        let clip = self.clip.zip(other.clip).map(|(a, b)| {
            let pos = dvec2(a.pos.x.min(b.pos.x), a.pos.y.min(b.pos.y));
            let a = a.pos + a.size;
            let b = b.pos + b.size;
            Rect {
                pos,
                size: dvec2(a.x.max(b.x), a.y.max(b.y)) - pos,
            }
        });
        Self {
            min: dvec2(self.min.x.min(other.min.x), self.min.y.min(other.min.y)),
            max: dvec2(self.max.x.max(other.max.x), self.max.y.max(other.max.y)),
            clip,
        }
    }

    fn lower_bound(self, point: DVec2, handle: bool) -> f64 {
        if !handle && self.clip.is_some_and(|clip| !clip.contains(point)) {
            return f64::INFINITY;
        }
        distance(point, self.min, self.max)
    }

    fn intersects(self, viewport: Rect) -> bool {
        self.max.y >= viewport.pos.y && self.min.y <= viewport.pos.y + viewport.size.y
    }
}
