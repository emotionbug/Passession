//! The presented screen of one daemon terminal: a Ghostty emulator fed with the stream's
//! output, its title, and the rows the views read.
//!
//! The client never answers terminal queries (`respond: false`): the daemon's own screen
//! replies to the PTY, so a second answer from any observer would corrupt the program's
//! input. Row reads cross the Ghostty FFI once per cell, so immutable history is cached
//! separately from the active rows programs can rewrite.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use psess_terminal::{Cursor, Emulator, Error, HistoryStart, Key, Line, Modes, Modifiers, Options};

const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;

/// Cached rows beyond this are dropped instead of growing with every scrolled-past row.
const CACHE_LIMIT: usize = 4096;

fn next_search_epoch() -> u64 {
    static EPOCH: AtomicU64 = AtomicU64::new(0);
    EPOCH.fetch_add(1, Ordering::Relaxed)
}

#[derive(Default)]
struct LineCache {
    active: HashMap<usize, Line>,
    history: HashMap<usize, Line>,
    start: Option<HistoryStart>,
    first: usize,
}

impl LineCache {
    fn after_write(&mut self, emulator: &Emulator) {
        self.active.clear();
        if self.history.is_empty() {
            return;
        }
        let shift = self
            .start
            .as_mut()
            .and_then(|s| emulator.advance_history(s));
        let Some(shift) = shift else {
            self.clear();
            return;
        };
        let first = self.first + shift;
        // Keys are absolute. Removing a small trim must not visit the rest
        // of the cache, nor should a burst cost more than the cache itself.
        if shift <= self.history.len() {
            for row in self.first..first {
                self.history.remove(&row);
            }
        } else {
            self.history.retain(|&row, _| row >= first);
        }
        self.first = first;
    }

    fn clear(&mut self) {
        self.active.clear();
        self.history.clear();
        self.start = None;
        self.first = 0;
    }

    fn prepare(&mut self) {
        if self.history.len() + self.active.len() > CACHE_LIMIT {
            self.clear();
        }
    }

    fn line(&mut self, emulator: &Emulator, row: usize, history: usize) -> &Line {
        let entry = if row < history {
            if self.history.is_empty() {
                self.start = emulator.history_start();
            }
            self.history.entry(self.first + row)
        } else {
            self.active.entry(row)
        };
        entry.or_insert_with(|| emulator.line(row))
    }

    fn count_lines(&mut self, emulator: &mut Emulator) -> usize {
        let history = emulator.history();
        let mut count = history + usize::from(emulator.rows());
        let minimum = history + usize::from(emulator.cursor().row) + 1;
        while count > minimum {
            self.prepare();
            if !self.line(emulator, count - 1, history).is_blank() {
                break;
            }
            count -= 1;
        }
        count
    }

    fn get(&self, row: usize, history: usize) -> Option<&Line> {
        if row < history {
            self.history.get(&(self.first + row))
        } else {
            self.active.get(&row)
        }
    }
}

pub struct Screen {
    emulator: Option<Emulator>,
    /// Presented scrollback rows (`Options::scrollback`).
    scrollback: usize,
    lines: LineCache,
    title: String,
    revision: u64,
    /// Raw row changes, including writes and reflow not yet published.
    row_revision: u64,
    /// Unchanged only while indexed history belongs to this screen and layout.
    search_epoch: u64,
    line_count: usize,
    has_dimensions: bool,
    /// Keep scroll geometry while a snapshot is in flight, so a paused viewport does not
    /// clamp to an empty screen and lose its position before reattachment completes.
    dormant_size: (u16, u16),
    dormant_history: usize,
}

fn emulator(rows: u16, cols: u16, scrollback: usize) -> Result<Emulator, Error> {
    Emulator::new(Options {
        rows,
        cols,
        scrollback,
        respond: false,
    })
}

impl Screen {
    pub fn new(scrollback: usize) -> Result<Self, Error> {
        Ok(Self {
            emulator: Some(emulator(DEFAULT_ROWS, DEFAULT_COLS, scrollback)?),
            scrollback,
            lines: LineCache::default(),
            title: String::new(),
            revision: 0,
            row_revision: 0,
            search_epoch: next_search_epoch(),
            line_count: 0,
            has_dimensions: false,
            dormant_size: (DEFAULT_ROWS, DEFAULT_COLS),
            dormant_history: 0,
        })
    }

    /// Feeds process output through the VT parser.
    pub fn write(&mut self, bytes: &[u8]) {
        let Some(emulator) = self.emulator.as_mut() else {
            return;
        };
        emulator.write(bytes);
        self.lines.after_write(emulator);
        self.row_revision = self.row_revision.wrapping_add(1);
    }

    /// Replaces the screen with a snapshot or restore rendering, at the snapshot's size or
    /// the current one.
    pub fn replace(
        &mut self,
        text: &str,
        size: Option<(u16, u16)>,
        title: Option<&str>,
    ) -> Result<(), Error> {
        let (rows, cols) = size.unwrap_or((self.rows(), self.cols()));
        self.emulator = Some(emulator(rows, cols, self.scrollback)?);
        self.lines.clear();
        self.search_epoch = next_search_epoch();
        self.has_dimensions = true;
        self.write(text.as_bytes());
        if let Some(title) = title.filter(|title| !title.is_empty()) {
            self.title = title.to_owned();
        }
        self.publish();
        Ok(())
    }

    /// Resizes the grid (the primary screen reflows); returns whether the size changed.
    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<bool, Error> {
        let Some(emulator) = self.emulator.as_mut() else {
            return Ok(false);
        };
        if rows == emulator.rows() && cols == emulator.cols() {
            return Ok(false);
        }
        emulator.resize(rows, cols)?;
        self.lines.clear();
        self.row_revision = self.row_revision.wrapping_add(1);
        self.search_epoch = next_search_epoch();
        Ok(true)
    }

    /// Applies the effects of written output: the OSC title, the line count and a new
    /// revision for the views.
    pub fn publish(&mut self) {
        let Some(emulator) = self.emulator.as_mut() else {
            return;
        };
        if let Some(title) = emulator.take_title() {
            self.title = title;
        }
        self.line_count = self.lines.count_lines(emulator);
        self.revision += 1;
    }

    pub fn rows(&self) -> u16 {
        self.emulator
            .as_ref()
            .map_or(self.dormant_size.0, Emulator::rows)
    }

    pub fn cols(&self) -> u16 {
        self.emulator
            .as_ref()
            .map_or(self.dormant_size.1, Emulator::cols)
    }

    /// A snapshot or restore set the size; output alone never does.
    pub fn has_dimensions(&self) -> bool {
        self.has_dimensions
    }

    pub fn is_retained(&self) -> bool {
        self.emulator.is_some()
    }

    /// Drop native and row-cache allocations, retaining only a compact plain replay.
    /// The wrapper exposes no VT formatter; styled state returns from the daemon snapshot.
    pub fn release(&mut self) -> Box<str> {
        let mut replay = String::from("\x1b[?7h");
        self.append_text(&mut replay, self.line_count, "\r\n");
        replay.push_str("\x1b[?25l");
        self.dormant_size = (self.rows(), self.cols());
        self.dormant_history = self.history();
        self.emulator = None;
        self.lines = LineCache::default();
        self.has_dimensions = false;
        self.search_epoch = next_search_epoch();
        self.revision += 1;
        replay.into_boxed_str()
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Rows can change before their searchable extent is counted at publication.
    pub(super) fn row_revision(&self) -> u64 {
        self.row_revision
    }

    pub(super) fn search_epoch(&self) -> u64 {
        self.search_epoch
    }

    pub(super) fn history_start(&self) -> Option<HistoryStart> {
        self.emulator.as_ref()?.history_start()
    }

    pub(super) fn advance_history(&self, start: &mut HistoryStart) -> Option<usize> {
        self.emulator.as_ref()?.advance_history(start)
    }

    pub(super) fn has_history_start(&self, start: &HistoryStart) -> bool {
        self.emulator
            .as_ref()
            .is_some_and(|emulator| emulator.has_history_start(start))
    }

    /// Presented rows through the cursor and the last non-blank row (`_countLines`), as of
    /// the last publish.
    pub fn line_count(&self) -> usize {
        self.line_count
    }

    /// Presented scrollback rows above the screen.
    pub fn history(&self) -> usize {
        self.emulator
            .as_ref()
            .map_or(self.dormant_history, Emulator::history)
    }

    /// Presented scrollback plus screen rows.
    pub fn total_rows(&self) -> usize {
        self.history() + usize::from(self.rows())
    }

    pub fn cursor(&mut self) -> Cursor {
        self.emulator.as_mut().map_or(
            Cursor {
                row: 0,
                col: 0,
                pending_wrap: false,
                visible: false,
                shape: Default::default(),
                blinking: false,
            },
            Emulator::cursor,
        )
    }

    pub fn modes(&self) -> Modes {
        self.emulator
            .as_ref()
            .map_or_else(Modes::default, Emulator::modes)
    }

    pub fn encode_key(&mut self, key: Key, modifiers: Modifiers) -> Vec<u8> {
        self.emulator
            .as_mut()
            .map_or_else(Vec::new, |emulator| emulator.encode_key(key, modifiers))
    }

    pub fn encode_mouse_wheel(
        &mut self,
        up: bool,
        col: u16,
        row: u16,
        modifiers: Modifiers,
        count: usize,
    ) -> Vec<u8> {
        self.emulator.as_mut().map_or_else(Vec::new, |emulator| {
            emulator.encode_mouse_wheel(up, col, row, modifiers, count)
        })
    }

    pub fn encode_paste(&self, text: &str) -> Vec<u8> {
        self.emulator
            .as_ref()
            .map_or_else(Vec::new, |emulator| emulator.encode_paste(text))
    }

    pub fn line(&mut self, row: usize) -> Option<&Line> {
        let emulator = self.emulator.as_ref()?;
        let history = emulator.history();
        if row >= history + usize::from(emulator.rows()) {
            return None;
        }
        self.lines.prepare();
        Some(self.lines.line(emulator, row, history))
    }

    /// The cursor is painted after all viewport rows, from the same active row.
    pub(super) fn cursor_line(&self, row: usize) -> Option<&Line> {
        self.lines.active.get(&row)
    }

    /// Visit viewport rows by presented index across both history and active rows.
    pub fn read(&mut self, start: usize, count: usize, mut visit: impl FnMut(usize, &Line)) {
        let Some(emulator) = self.emulator.as_ref() else {
            return;
        };
        let history = emulator.history();
        let end = start
            .saturating_add(count)
            .min(history + usize::from(emulator.rows()));
        self.lines.prepare();
        for row in start..end {
            visit(row, self.lines.line(emulator, row, history));
        }
    }

    /// Word selection and links need several passes over the same logical line.
    /// Cache the rows while following wraps, without evicting them mid-scan.
    pub(super) fn wrapped_line(
        &mut self,
        row: usize,
        bounds: Range<usize>,
    ) -> Option<(usize, impl ExactSizeIterator<Item = &Line> + Clone)> {
        let emulator = self.emulator.as_ref()?;
        let history = emulator.history();
        let end = bounds.end.min(history + usize::from(emulator.rows()));
        if !(bounds.start..end).contains(&row) {
            return None;
        }
        self.lines.prepare();
        let mut first = row;
        while first > bounds.start && self.lines.line(emulator, first - 1, history).wraps_next {
            first -= 1;
        }
        let mut last = row;
        while self.lines.line(emulator, last, history).wraps_next && last + 1 < end {
            last += 1;
        }
        let cache = &self.lines;
        let lines = (first..last + 1).map(move |row| cache.get(row, history).unwrap());
        Some((first, lines))
    }

    /// Bulk reads borrow any cached rows without populating the viewport cache.
    pub(super) fn visit_lines(&self, start: usize, end: usize, mut visit: impl FnMut(&Line)) {
        let Some(emulator) = self.emulator.as_ref() else {
            return;
        };
        let history = emulator.history();
        for row in start..end.min(history + usize::from(emulator.rows())) {
            if let Some(line) = self.lines.get(row, history) {
                visit(line);
            } else {
                visit(&emulator.line(row));
            }
        }
    }

    fn append_text(&self, text: &mut String, count: usize, separator: &str) {
        let mut previous_wraps = true;
        self.visit_lines(0, count, |line| {
            if !previous_wraps {
                text.push_str(separator);
            }
            text.push_str(&line.text);
            previous_wraps = line.wraps_next;
        });
    }

    /// `renderedText`: the first `count` presented rows as logical lines, soft wraps
    /// rejoined.
    pub fn rendered_text(&self, count: usize) -> String {
        let mut text = String::new();
        self.append_text(&mut text, count, "\n");
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen_with(text: &str) -> Screen {
        let mut screen = Screen::new(100).unwrap();
        screen.write(text.as_bytes());
        screen.publish();
        screen
    }

    #[test]
    fn carriage_returns_and_erasure_are_interpreted() {
        let mut screen = screen_with("progress 10%\rprogress 99%\r\nnext\x1b[2K\rdone\r\n");
        assert_eq!(screen.line_count(), 3);
        assert_eq!(screen.line(0).unwrap().text, "progress 99%");
        assert_eq!(screen.line(1).unwrap().text, "done");
    }

    #[test]
    fn history_rows_precede_screen_rows() {
        let mut text = String::new();
        for i in 0..40 {
            text.push_str(&format!("line {i}\r\n"));
        }
        let mut screen = screen_with(&text);
        assert_eq!(screen.line_count(), 41);
        let mut next = 16;
        screen.read(next, usize::MAX, |row, line| {
            assert_eq!(row, next);
            if row < 40 {
                assert_eq!(line.text, format!("line {row}"));
            } else {
                assert!(line.is_blank());
            }
            next += 1;
        });
        assert_eq!(next, 41);
        assert_eq!(screen.cursor_line(39).unwrap().text, "line 39");
        assert!(screen.line(41).is_none());
        assert!(screen.rendered_text(41).starts_with("line 0\nline 1\n"));
    }

    #[test]
    fn cached_rows_follow_new_output() {
        let mut screen = screen_with("old");
        assert_eq!(screen.line(0).unwrap().text, "old");
        screen.write(b"\rnew");
        assert_eq!(screen.line(0).unwrap().text, "new");
    }

    #[test]
    fn cached_history_survives_active_edits_and_moves_with_the_window() {
        let mut screen = Screen::new(3).unwrap();
        screen
            .replace(
                "0\r\n1\r\n\x1b[31m한글\x1b[0m\r\nold\r\nlast",
                Some((2, 12)),
                None,
            )
            .unwrap();
        let mut text = None;
        screen.read(0, 5, |row, line| {
            if row == 2 {
                text = Some(line.text.as_ptr());
            }
        });
        let text = text.unwrap();

        screen.write(b"\x1b[Hnew");
        assert_eq!(screen.lines.history.len(), 3);
        assert_eq!(screen.line(2).unwrap().text.as_ptr(), text);
        assert_eq!(screen.line(3).unwrap().text, "new");
        assert_eq!(screen.cursor().row, 0);

        for (row, suffix) in [(1, "A"), (0, "B")] {
            screen.write(format!("\x1b[2;1H\r\n{suffix}").as_bytes());
            screen.publish();
            let line = screen.line(row).unwrap();
            assert_eq!(line.text.as_ptr(), text);
            assert_eq!(line.columns, [0, 2]);
            assert_eq!(line.runs[0].style.fg, psess_terminal::Color::Indexed(1));
        }
        assert_eq!(screen.rendered_text(5), "한글\nnew\nlast\nA\nB");

        screen.write(b"\x1b[3J\r\nC\r\nD\r\nE");
        assert_eq!(screen.line(0).unwrap().text, "A");
    }

    #[test]
    fn styled_runs_split_on_sgr() {
        let mut screen = screen_with("a\x1b[31mb\x1b[0mc");
        let line = screen.line(0).unwrap();
        assert_eq!(line.runs.len(), 3);
        assert_eq!(line.runs[1].style.fg, psess_terminal::Color::Indexed(1));
        assert_eq!(line.text, "abc");
    }

    #[test]
    fn strikethrough_hidden_and_wide_cells_are_kept() {
        let mut screen = screen_with("a\x1b[9mb\x1b[29;8mc\x1b[0m好d");
        let line = screen.line(0).unwrap();
        let runs = &line.runs;
        assert!(runs[1].style.strike && !runs[1].style.hidden);
        assert!(runs[2].style.hidden && !runs[2].style.strike);
        assert_eq!(runs[3].text, "好d");
        assert_eq!(runs[3].cells, 3);
        assert_eq!(line.columns, vec![0, 1, 2, 3, 5]);
    }

    #[test]
    fn all_sgr_attributes_survive_restore_and_reset() {
        let mut screen = screen_with("");
        screen
            .replace(
                "\x1b[1;2;3;4;7;8;9mstyled\x1b[0mnormal",
                Some((3, 40)),
                None,
            )
            .unwrap();
        let line = screen.line(0).unwrap();
        let styled = &line.runs[0].style;
        assert!(styled.bold && styled.dim && styled.italic && styled.underline);
        assert!(styled.inverse && styled.hidden && styled.strike);
        let normal = &line.runs[1].style;
        assert!(normal.is_default());
        assert_eq!(screen.rendered_text(screen.line_count()), "stylednormal");
        assert_eq!((screen.rows(), screen.cols()), (3, 40));
        screen.replace("new", None, None).unwrap();
        assert_eq!((screen.rows(), screen.cols()), (3, 40));
        assert_eq!(screen.rendered_text(screen.line_count()), "new");
    }

    #[test]
    fn presented_history_is_bounded_and_alternate_screen_restores_primary() {
        let mut screen = screen_with("");
        screen.replace("", Some((2, 16)), None).unwrap();
        for i in 0..400 {
            screen.write(format!("{i}\r\n").as_bytes());
        }
        screen.publish();
        assert!(screen.history() <= 100);
        assert_eq!(screen.line(screen.total_rows() - 2).unwrap().text, "399");
        let primary = screen.rendered_text(screen.line_count());
        screen.write(b"\x1b[?1049h\x1b[Halt");
        screen.publish();
        assert_eq!(screen.line(0).unwrap().text, "alt");
        screen.write(b"\x1b[?1049l");
        screen.publish();
        assert_eq!(screen.rendered_text(screen.line_count()), primary);
    }

    #[test]
    fn titles_come_from_osc() {
        let screen = screen_with("\x1b]2;build\x07ok");
        assert_eq!(screen.title(), "build");
    }

    #[test]
    fn queries_are_never_answered() {
        let mut screen = screen_with("\x1b[c\x1b[6n");
        assert_eq!(screen.line(0).unwrap().text, "");
        let emulator = screen
            .emulator
            .as_ref()
            .expect("attached screen has an emulator");
        assert!(emulator.take_replies().is_empty());
    }
}
