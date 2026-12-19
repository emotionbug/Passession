//! A list, quote or table can itself fill many screens. Its immutable owner
//! outlives these pointer keys, which never leave the parent block's projection.
use super::*;
use std::ops::Range;

pub(super) const MIN_ROWS: usize = 8;

#[derive(Default)]
pub(super) struct Nested {
    pub(super) bodies: HashMap<usize, Rc<Series>>,
    pub(super) lists: HashMap<usize, Rc<(Series, Option<Ordered>)>>,
    pub(super) tables: HashMap<usize, Rc<(Series, TableLayout)>>,
}

#[derive(Clone, Copy)]
struct Start {
    top: f64,
    run: usize,
    counter: usize,
    seen: usize,
}

impl Start {
    fn at(top: f64, d: &Draw, opts: &MdOpts) -> Self {
        Self {
            top,
            run: d.canvas.runs.len(),
            counter: opts.counter,
            seen: opts.find.as_ref().map_or(0, |f| f.seen),
        }
    }

    fn restore(self, opts: &mut MdOpts) {
        opts.counter = self.counter;
        if let Some(find) = &mut opts.find {
            find.seen = self.seen;
        }
    }
}

/// One boundary per row plus a sentinel for the exact source and geometry
/// following the group. Gaps belong to the preceding row.
pub(super) struct Series {
    starts: Vec<Start>,
    above: f64,
    below: f64,
}

impl Series {
    pub(super) fn new(rows: usize) -> Self {
        Self {
            starts: Vec::with_capacity(rows + 1),
            above: 0.0,
            below: 0.0,
        }
    }

    pub(super) fn record(&mut self, top: f64, y: f64, d: &Draw, opts: &MdOpts) {
        if let Some(last) = self.starts.last() {
            let origin = y - d.canvas.origin.y;
            for run in &d.canvas.runs[last.run..] {
                if let Some((a, b)) = run.laidout.paint_y_bounds() {
                    let dy = run.origin.y - origin;
                    self.above = self.above.max(last.top - dy - a as f64);
                    self.below = self.below.max(dy + b as f64 - top);
                }
            }
        }
        self.starts.push(Start::at(top, d, opts));
    }

    /// Merged cells can paint borders and images below their start row,
    /// independently of the bounds of their text runs.
    pub(super) fn extend_below(&mut self, distance: f64) {
        self.below = self.below.max(distance);
    }

    pub(super) fn visible(&self, d: &mut Draw, opts: &mut MdOpts, y: f64) -> Range<usize> {
        let n = self.starts.len() - 1;
        if d.dry() {
            return n..n;
        }
        let range = if let Some(v) = d.kit.viewport {
            let first = self.starts[1..].partition_point(|p| y + p.top + self.below < v.pos.y);
            let end =
                self.starts[..n].partition_point(|p| y + p.top - self.above <= v.pos.y + v.size.y);
            first.min(end)..end
        } else {
            0..n
        };
        let start = self.starts[range.start];
        start.restore(opts);
        d.canvas.replay_runs(Some(start.run));
        range
    }

    pub(super) fn top(&self, index: usize) -> f64 {
        self.starts[index].top
    }

    pub(super) fn finish(&self, d: &mut Draw, opts: &mut MdOpts) -> f64 {
        let end = *self.starts.last().unwrap();
        end.restore(opts);
        if !d.dry() {
            d.canvas.replay_runs(Some(end.run));
        }
        end.top
    }
}
