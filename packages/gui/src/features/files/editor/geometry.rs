//! Reusable column widths and visual row offsets for the source editor.

use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Tab stops follow the shared text layout (`TAB_STOP_IN_SPACES`).
const TAB_WIDTH: usize = 4;

#[derive(Default)]
pub(super) struct Geometry {
    pub cols: usize,
    font_size: f64,
    lines: Vec<Option<LineGeometry>>,
    /// Cumulative visual rows before each line (len = lines + 1 after update).
    pub prefix: Vec<usize>,
    /// The old prefix remains usable for scroll bounds until it is updated.
    lines_shifted: bool,
    pub max_cols: usize,
    max_dirty: bool,
    dirty: Option<Range<usize>>,
    #[cfg(test)]
    pub measured_lines: usize,
}

struct LineGeometry {
    width: usize,
    index: LineIndex,
}

// A line needs either visual rows or horizontal seeks, never both. Most lines
// allocate neither. For plain ASCII the byte offset is already the column.
enum LineIndex {
    Plain,
    Wrapped(Vec<usize>),
    Wide(Vec<(usize, usize)>),
}

const PAGE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct RowSlice {
    pub start: usize,
    pub end: usize,
    pub column: usize,
}

impl LineGeometry {
    fn measure(line: &str, cols: usize) -> Self {
        if cols == 0 && line.len() > PAGE * 4 {
            if line.is_ascii() && !line.contains('\t') {
                return Self {
                    width: line.len(),
                    index: LineIndex::Wide(Vec::new()),
                };
            }
            let mut offsets = vec![(0, 0)];
            let mut width = 0;
            for (byte, cluster) in line.grapheme_indices(true) {
                if width >= offsets.last().unwrap().1 + PAGE {
                    offsets.push((byte, width));
                }
                width += cluster_cols(cluster, width);
            }
            return Self {
                width,
                index: LineIndex::Wide(offsets),
            };
        }
        let width = line_cols(line);
        let index = if cols != 0 && width > cols {
            LineIndex::Wrapped(wrap_line(line, cols))
        } else {
            LineIndex::Plain
        };
        Self { width, index }
    }

    fn starts(&self) -> &[usize] {
        match &self.index {
            LineIndex::Wrapped(starts) => starts,
            _ => &[0],
        }
    }

    fn slice(
        &self,
        bytes: Range<usize>,
        mut columns: Range<usize>,
        caret: Option<usize>,
    ) -> RowSlice {
        let LineIndex::Wide(index) = &self.index else {
            return RowSlice {
                start: bytes.start,
                end: bytes.end,
                column: 0,
            };
        };
        // Snap to sparse grapheme boundaries, with one page of overscan so
        // small pans reuse the exact same glyph layout and source map.
        let at = |column: usize| {
            if index.is_empty() {
                let byte = column.min(self.width) / PAGE * PAGE;
                (byte, byte)
            } else {
                index[index.partition_point(|&(_, col)| col <= column) - 1]
            }
        };
        if let Some(byte) = caret {
            let offset = byte - bytes.start;
            let col = if index.is_empty() {
                offset
            } else {
                index[index.partition_point(|&(b, _)| b <= offset) - 1].1
            };
            if col < columns.start.saturating_sub(PAGE) || col > columns.end {
                columns = col..col;
            }
        }
        let (start, column) = at(columns.start.saturating_sub(PAGE));
        let right = columns.end.saturating_add(2 * PAGE);
        let end = if right >= self.width {
            bytes.end
        } else {
            bytes.start + at(right).0
        };
        RowSlice {
            start: bytes.start + start,
            end,
            column,
        }
    }
}

impl Geometry {
    /// Keep the cache aligned to line indices, including when an edit splits or joins lines.
    pub fn invalidate(&mut self, old: Range<usize>, added: usize) {
        if self.lines.is_empty() {
            return;
        }
        if !self.max_dirty {
            self.max_dirty = self.lines[old.clone()]
                .iter()
                .flatten()
                .any(|line| line.width == self.max_cols);
        }
        if old.len() != added {
            self.lines
                .splice(old.clone(), std::iter::repeat_with(|| None).take(added));
            self.lines_shifted = true;
        } else {
            self.lines[old.clone()].fill_with(|| None);
        }
        self.dirty = Some(match self.dirty.take() {
            Some(dirty) => dirty.start.min(old.start)..(dirty.end.max(old.end) - old.len() + added),
            None => old.start..old.start + added,
        });
    }

    pub fn update(&mut self, text: &str, starts: &[usize], cols: usize, font_size: f64) -> bool {
        if self.lines.is_empty() || self.cols != cols || self.font_size != font_size {
            self.cols = cols;
            self.font_size = font_size;
            self.lines.clear();
            self.lines.resize_with(starts.len(), || None);
            self.prefix.clear();
            self.prefix.push(0);
            self.lines_shifted = false;
            self.max_cols = 0;
            self.max_dirty = false;
            self.dirty = Some(0..starts.len());
        }
        let Some(dirty) = self.dirty.take() else {
            return false;
        };
        let previous_end = if std::mem::take(&mut self.lines_shifted) {
            None
        } else {
            self.prefix.get(dirty.end).copied()
        };
        self.prefix.resize(starts.len() + 1, 0);
        let mut rows = self.prefix[dirty.start];
        let mut updated_max = 0;
        for line in dirty.clone() {
            let metrics = self.lines[line].get_or_insert_with(|| {
                #[cfg(test)]
                {
                    self.measured_lines += 1;
                }
                let end = starts.get(line + 1).map_or(text.len(), |next| next - 1);
                let line = &text[starts[line]..end];
                LineGeometry::measure(line, cols)
            });
            updated_max = updated_max.max(metrics.width);
            rows += metrics.starts().len();
            self.prefix[line + 1] = rows;
        }
        if let Some(previous_end) = previous_end {
            if rows != previous_end {
                for prefix in &mut self.prefix[dirty.end + 1..] {
                    *prefix = *prefix - previous_end + rows;
                }
            }
        } else {
            // A split or join changed line indices. Rebuild the suffix sums from
            // cached row counts without touching the surviving lines' text.
            for line in dirty.end..starts.len() {
                rows += self.row_starts(line).len();
                self.prefix[line + 1] = rows;
            }
        }
        self.max_cols = if std::mem::take(&mut self.max_dirty) && updated_max < self.max_cols {
            self.lines
                .iter()
                .flatten()
                .map(|line| line.width)
                .max()
                .unwrap_or(0)
        } else {
            self.max_cols.max(updated_max)
        };
        true
    }

    pub fn row_starts(&self, line: usize) -> &[usize] {
        self.lines[line].as_ref().unwrap().starts()
    }

    pub(super) fn slice(
        &self,
        line: usize,
        bytes: Range<usize>,
        columns: Range<usize>,
        caret: Option<usize>,
    ) -> RowSlice {
        self.lines[line]
            .as_ref()
            .unwrap()
            .slice(bytes, columns, caret)
    }
}

pub(super) fn cluster_cols(cluster: &str, column: usize) -> usize {
    if cluster == "\t" {
        TAB_WIDTH - column % TAB_WIDTH
    } else if cluster.len() == 1 {
        1
    } else {
        cluster.width()
    }
}

pub(super) fn line_cols(line: &str) -> usize {
    if !line.contains('\t') {
        return if line.is_ascii() {
            line.len()
        } else {
            line.width()
        };
    }
    line.split('\t').enumerate().fold(0, |col, (i, run)| {
        let start = if i == 0 {
            0
        } else {
            col + cluster_cols("\t", col)
        };
        start
            + if run.is_ascii() {
                run.len()
            } else {
                run.width()
            }
    })
}

/// Row starts of `line` wrapped at `cols` columns, breaking after whitespace when possible.
pub(super) fn wrap_line(line: &str, cols: usize) -> Vec<usize> {
    let mut starts = vec![0];
    if cols == 0 {
        return starts;
    }
    let mut row_cols = 0;
    let mut last_break: Option<usize> = None;
    let mut row_start = 0;
    let mut visit = |index: usize, cluster: &str| {
        let mut width = cluster_cols(cluster, row_cols);
        if row_cols + width > cols && index > row_start {
            let start = match last_break {
                Some(brk) if brk > row_start => brk,
                _ => index,
            };
            starts.push(start);
            row_start = start;
            row_cols = line_cols(&line[start..index]);
            last_break = None;
            width = cluster_cols(cluster, row_cols);
        }
        row_cols += width;
        if matches!(cluster, " " | "\t") {
            last_break = Some(index + 1);
        }
    };
    if line.is_ascii() {
        for index in 0..line.len() {
            visit(index, &line[index..index + 1]);
        }
    } else {
        for (index, cluster) in line.grapheme_indices(true) {
            visit(index, cluster);
        }
    }
    starts
}
