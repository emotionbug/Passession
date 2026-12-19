//! Native terminal grid and the PSESS wire projection of it.
//!
//! Ghostty (`psess_terminal`) owns VT parsing, query replies, scrolling,
//! character sets, reflow and both screen buffers. A second, incremental VTE
//! parser observes only the PSESS shell protocol and input-mode extensions
//! Ghostty does not model; it never attempts to emulate the display.

use std::fmt::Write as _;

use bytes::Bytes;
use psess_terminal::{
    CellStyle, CellWidth, Color, Cursor, CursorShape, Emulator, Options, Row, RowCell, ThreadBound,
};
use serde::{Serialize, Serializer, ser::SerializeMap};

pub(super) const HISTORY_LINES: usize = 1000;

#[derive(Debug, Default)]
pub struct ScreenEffects {
    /// Return the screen thread's input allocation for the raw output broadcast.
    pub output: Bytes,
    pub replies: Vec<u8>,
    /// OSC 633;D without a status is a completion with an unknown exit code.
    pub command_finished: Vec<Option<i32>>,
    /// An empty title explicitly clears the previous title.
    pub title: Option<String>,
}

/// Ghostty objects are `!Send`; the emulator lives on its own thread and every
/// call is serialized there. The screen thread never locks anything of the
/// caller's, so calling it under the terminal's display lock cannot deadlock.
pub struct Screen {
    state: ThreadBound<State>,
}

impl Screen {
    pub fn new(rows: u16, cols: u16) -> Result<Self, psess_terminal::Error> {
        Ok(Self {
            state: ThreadBound::spawn("psess-screen", move || State::new(rows, cols))?,
        })
    }

    pub fn process(&mut self, bytes: &[u8]) -> ScreenEffects {
        let bytes = Bytes::copy_from_slice(bytes);
        self.state.call(move |state| state.process(bytes))
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<(), psess_terminal::Error> {
        let (rows, cols) = size(rows, cols);
        self.state
            .call(move |state| state.emulator.resize(rows, cols))
    }

    /// Read the cells and modes together. Serialization and VT rendering use
    /// only this immutable image, never the screen thread or the display lock.
    pub(super) fn image(&self, history: usize) -> Image {
        self.state.call(move |state| state.image(history))
    }

    /// Matches TerminalInputModeTracker.getPreamble, including its ordering and
    /// replacement (rather than bitwise) semantics for CSI = flags ; mode u.
    pub fn replay_preamble(&self) -> String {
        self.state.call(|state| state.replay_preamble())
    }

    /// Source capture is plain rendered cell text even with stripAnsi=false:
    /// SGR is not synthesized. Bounds address physical history+viewport rows,
    /// are inclusive, and are compared before JavaScript slice truncation.
    pub fn capture(
        &self,
        start: Option<f64>,
        end: Option<f64>,
        _strip: bool,
    ) -> (Vec<String>, usize) {
        self.state.call(move |state| state.capture(start, end))
    }

    pub(crate) fn exit_lines(&self, limit: usize) -> Vec<String> {
        self.state.call(move |state| state.exit_lines(limit))
    }
}

fn size(rows: u16, cols: u16) -> (u16, u16) {
    // Like xterm, keep space for a full-width character even for a 1-column
    // size request. Empty dimensions are never valid terminal geometry.
    (rows.max(1), cols.max(2))
}

/// Presented rows addressed physically: `0..history` is scrollback (at most
/// `HISTORY_LINES`), `history..history + rows` the screen.
#[derive(Clone, Copy)]
struct Extent {
    history: usize,
    rows: usize,
}

impl Extent {
    fn total(self) -> usize {
        self.history + self.rows
    }
}

struct State {
    emulator: Emulator,
    parser: vte::Parser,
    extensions: Extensions,
    title: Option<String>,
}

impl State {
    fn new(rows: u16, cols: u16) -> Result<Self, psess_terminal::Error> {
        let (rows, cols) = size(rows, cols);
        Ok(Self {
            emulator: Emulator::new(Options {
                rows,
                cols,
                scrollback: HISTORY_LINES,
                respond: true,
            })?,
            parser: vte::Parser::new(),
            extensions: Extensions::default(),
            title: None,
        })
    }

    fn process(&mut self, output: Bytes) -> ScreenEffects {
        self.parser.advance(&mut self.extensions, &output);
        self.emulator.write(&output);
        let current = self
            .emulator
            .title()
            .filter(|title| !title.trim().is_empty());
        // A reset clears Ghostty's title without a change notification.
        let title = self
            .emulator
            .take_title()
            .or_else(|| (current != self.title).then(|| current.clone().unwrap_or_default()));
        self.title = current;
        ScreenEffects {
            output,
            replies: self.emulator.take_replies(),
            command_finished: std::mem::take(&mut self.extensions.command_finished),
            title,
        }
    }

    fn extent(&self) -> Extent {
        Extent {
            history: self.emulator.history(),
            rows: usize::from(self.emulator.rows()),
        }
    }

    fn image(&mut self, history: usize) -> Image {
        let extent = self.extent();
        let first = extent.history.saturating_sub(history);
        let cursor = self.emulator.cursor();
        let (row, col) = cursor_position(&cursor);
        Image {
            rows: extent.rows,
            cols: self.emulator.cols(),
            lines: (first..extent.total())
                .map(|index| WireRow(self.emulator.row(index)))
                .collect(),
            cursor: WireCursor {
                row,
                col,
                hidden: (!cursor.visible).then_some(true),
                style: self.cursor_style(&cursor),
                blink: self.cursor_blink(&cursor),
            },
            alternate_screen: self.emulator.modes().alternate_screen,
            title: self.title.clone(),
            preamble: self.replay_preamble(),
        }
    }

    /// Presentation is reported only once a program chose it (DECSCUSR, or
    /// DECSET 12 for blinking) since the last reset.
    fn cursor_style(&self, cursor: &Cursor) -> Option<&'static str> {
        self.extensions.cursor_style.then_some(match cursor.shape {
            CursorShape::Underline => "underline",
            CursorShape::Bar => "bar",
            CursorShape::Block | CursorShape::BlockHollow => "block",
        })
    }

    fn cursor_blink(&self, cursor: &Cursor) -> Option<bool> {
        self.extensions.cursor_blink.then_some(cursor.blinking)
    }

    fn replay_preamble(&self) -> String {
        let modes = self.emulator.modes();
        let mut result = String::new();
        if modes.kitty_flags > 0 {
            let _ = write!(result, "\x1b[={};1u", modes.kitty_flags);
        }
        if self.extensions.win32 {
            result.push_str("\x1b[?9001h");
        }
        if modes.application_cursor {
            result.push_str("\x1b[?1h");
        }
        if modes.bracketed_paste {
            result.push_str("\x1b[?2004h");
        }
        result.push_str(&self.emulator.mouse_mode_preamble());
        result
    }

    fn capture(&self, start: Option<f64>, end: Option<f64>) -> (Vec<String>, usize) {
        let extent = self.extent();
        let total = extent.total();
        let resolve = |number: Option<f64>, fallback: usize| {
            let number = number.unwrap_or(fallback as f64);
            let index = if number < 0.0 {
                total as f64 + number
            } else {
                number
            };
            if index < 0.0 {
                0.0
            } else if index >= total as f64 {
                (total - 1) as f64
            } else {
                index
            }
        };
        let start = resolve(start, 0);
        let end = resolve(end, total - 1);
        if start > end {
            return (Vec::new(), total);
        }
        let end_exclusive = ((end + 1.0) as usize).min(total);
        let lines = (start as usize..end_exclusive)
            .map(|physical| row_text(&self.emulator.row(physical)))
            .collect();
        (lines, total)
    }

    fn exit_lines(&self, limit: usize) -> Vec<String> {
        let extent = self.extent();
        let mut lines: Vec<String> = Vec::new();
        let mut continues = false;
        for physical in 0..extent.total() {
            let row = self.emulator.row(physical);
            let text = row_text(&row);
            match lines.last_mut() {
                Some(line) if continues => line.push_str(&text),
                _ => lines.push(text),
            }
            continues = row.wrapped;
        }
        while lines
            .last()
            .is_some_and(|line| line.trim_matches(js_whitespace).is_empty())
        {
            lines.pop();
        }
        let first = lines
            .iter()
            .position(|line| !line.trim_matches(js_whitespace).is_empty())
            .unwrap_or(lines.len());
        let start = first.max(lines.len().saturating_sub(limit));
        lines.drain(..start);
        lines
    }
}

/// Cursor cell including a pending wrap past the last column.
fn cursor_position(cursor: &Cursor) -> (usize, usize) {
    (
        usize::from(cursor.row),
        usize::from(cursor.col) + usize::from(cursor.pending_wrap),
    )
}

fn js_whitespace(c: char) -> bool {
    matches!(c, '\u{0009}'..='\u{000d}' | '\u{0020}' | '\u{00a0}' | '\u{1680}'
        | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}'
        | '\u{3000}' | '\u{feff}')
}

/// Wire text of one column: a wide character's trailing spacer is empty, an
/// erased cell or the padding before a wrapped wide character is a space.
fn cell_text(cells: &[RowCell], column: usize) -> &str {
    let cell = &cells[column];
    if cell.width == CellWidth::Spacer && column > 0 && cells[column - 1].width == CellWidth::Wide {
        ""
    } else if cell.text.is_empty() {
        " "
    } else {
        &cell.text
    }
}

fn row_text(row: &Row) -> String {
    let mut text: String = (0..row.cells.len())
        .map(|column| cell_text(&row.cells, column))
        .collect();
    text.truncate(text.trim_end_matches(js_whitespace).len());
    text
}

pub(super) struct Image {
    rows: usize,
    cols: u16,
    lines: Vec<WireRow>,
    cursor: WireCursor,
    alternate_screen: bool,
    title: Option<String>,
    pub(super) preamble: String,
}

impl Image {
    pub(super) fn snapshot(&self, wrapped: bool, ansi: Option<String>) -> Snapshot<'_> {
        let (scrollback, grid) = if ansi.is_some() {
            (&[][..], &[][..])
        } else {
            self.lines.split_at(self.lines.len() - self.rows)
        };
        let wraps = |rows: &[WireRow]| wrapped.then(|| rows.iter().map(|r| r.0.wrapped).collect());
        Snapshot {
            rows: self.rows,
            cols: self.cols,
            grid,
            scrollback,
            cursor: &self.cursor,
            alternate_screen: self.alternate_screen.then_some(true),
            title: self.title.as_deref(),
            grid_wrapped: wraps(grid),
            scrollback_wrapped: wraps(scrollback),
            ansi,
        }
    }

    pub(super) fn restore(&self) -> String {
        let mut output = String::new();
        self.write_restore(&mut output);
        output
    }

    /// Both the sized snapshot and bare opcode 5 restore a fresh emulator.
    pub(super) fn write_restore(&self, output: &mut String) {
        if self.alternate_screen {
            output.push_str("\x1b[?1049h");
        }
        let mut continuation = false;
        for (index, WireRow(row)) in self.lines.iter().enumerate() {
            if index > 0 && !continuation {
                output.push_str("\r\n");
            }
            render_row(row, continuation, output);
            continuation = row.wrapped;
        }
        output.push_str("\x1b[0m");
        let cursor = &self.cursor;
        if let Some(style) = cursor.style {
            let base = match style {
                "underline" => 3,
                "bar" => 5,
                _ => 1,
            };
            let code = base + usize::from(cursor.blink == Some(false));
            let _ = write!(output, "\x1b[{code} q");
        } else if let Some(blink) = cursor.blink {
            output.push_str(if blink { "\x1b[?12h" } else { "\x1b[?12l" });
        }
        let row = cursor.row + 1;
        if cursor.col == usize::from(self.cols) {
            // CUP clamps at the right margin and clears pending wrap. Reprint
            // the last glyph so the next live byte wraps instead of overwriting it.
            let cells = &self.lines[self.lines.len() - self.rows + cursor.row]
                .0
                .cells;
            let mut col = cursor.col - 1;
            if cell_text(cells, col).is_empty() {
                col -= 1;
            }
            let _ = write!(output, "\x1b[{row};{}H", col + 1);
            let style = wire_style(cells[col].style);
            if !style.is_default() {
                write_ansi(style, output);
            }
            output.push_str(cell_text(cells, col));
            if !style.is_default() {
                output.push_str("\x1b[0m");
            }
        } else {
            let _ = write!(output, "\x1b[{row};{}H", cursor.col + 1);
        }
        output.push_str(if cursor.hidden.is_some() {
            "\x1b[?25l"
        } else {
            "\x1b[?25h"
        });
        output.push_str(&self.preamble);
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Snapshot<'a> {
    rows: usize,
    cols: u16,
    grid: &'a [WireRow],
    scrollback: &'a [WireRow],
    cursor: &'a WireCursor,
    #[serde(skip_serializing_if = "Option::is_none")]
    alternate_screen: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    grid_wrapped: Option<Vec<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scrollback_wrapped: Option<Vec<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ansi: Option<String>,
}

#[derive(Serialize)]
struct WireCursor {
    row: usize,
    col: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    hidden: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    style: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    blink: Option<bool>,
}

struct WireRow(Row);

impl Serialize for WireRow {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let cells = &self.0.cells;
        serializer.collect_seq(cells.iter().enumerate().map(|(col, cell)| WireCell {
            text: cell_text(cells, col),
            style: cell.style,
        }))
    }
}

struct WireCell<'a> {
    text: &'a str,
    style: CellStyle,
}

impl Serialize for WireCell<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let style = self.style;
        let mut cell = serializer.serialize_map(None)?;
        cell.serialize_entry("char", self.text)?;
        cell.serialize_entry("bold", &style.bold)?;
        cell.serialize_entry("italic", &style.italic)?;
        cell.serialize_entry("underline", &style.underline)?;
        cell.serialize_entry("dim", &style.dim)?;
        cell.serialize_entry("inverse", &style.inverse)?;
        cell.serialize_entry("strikethrough", &style.strike)?;
        for (field, mode_field, color) in [("fg", "fgMode", style.fg), ("bg", "bgMode", style.bg)] {
            if let Some((mode, color)) = wire_color(color) {
                cell.serialize_entry(field, &color)?;
                cell.serialize_entry(mode_field, &mode)?;
            }
        }
        cell.end()
    }
}

fn render_row(row: &Row, continuation: bool, output: &mut String) {
    let default = CellStyle::default();
    let length = if row.wrapped {
        row.cells.len()
    } else {
        row.cells
            .iter()
            .rposition(|cell| {
                cell.width == CellWidth::Spacer
                    || (!cell.text.is_empty() && cell.text != " ")
                    || wire_style(cell.style) != default
            })
            .map_or(0, |column| column + 1)
    };
    // A pending soft wrap needs a printable cell even when the continuation
    // was erased. Ghostty inserts its own padding before a wrapped wide glyph.
    let mut previous = default;
    for column in 0..length.max(usize::from(continuation)) {
        if row.cells[column].width == CellWidth::Spacer {
            continue;
        }
        let text = cell_text(&row.cells, column);
        let style = wire_style(row.cells[column].style);
        if style != previous {
            write_ansi(style, output);
            previous = style;
        }
        output.push_str(text);
    }
    if previous != default {
        output.push_str("\x1b[0m");
    }
}

/// The attributes carried on the wire; concealment is not one of them.
fn wire_style(style: CellStyle) -> CellStyle {
    CellStyle {
        hidden: false,
        ..style
    }
}

/// Wire colour modes: 1 = palette 0..16, 2 = palette 16..256, 3 = RGB packed
/// as 0xRRGGBB.
fn wire_color(color: Color) -> Option<(u8, u32)> {
    match color {
        Color::Default => None,
        Color::Indexed(index) if index < 16 => Some((1, u32::from(index))),
        Color::Indexed(index) => Some((2, u32::from(index))),
        Color::Rgb(r, g, b) => Some((3, (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b))),
    }
}

fn write_ansi(style: CellStyle, output: &mut String) {
    output.push_str("\x1b[0");
    for (enabled, code) in [
        (style.bold, 1),
        (style.dim, 2),
        (style.italic, 3),
        (style.underline, 4),
        (style.inverse, 7),
        (style.strike, 9),
    ] {
        if enabled {
            let _ = write!(output, ";{code}");
        }
    }
    for (background, color) in [(false, style.fg), (true, style.bg)] {
        match wire_color(color) {
            Some((1, value)) => {
                let base = match (background, value >= 8) {
                    (false, false) => 30,
                    (true, false) => 40,
                    (false, true) => 90,
                    (true, true) => 100,
                };
                let _ = write!(output, ";{}", base + value % 8);
            }
            Some((2, value)) => {
                let _ = write!(output, ";{};5;{value}", if background { 48 } else { 38 });
            }
            Some((_, value)) => {
                let _ = write!(
                    output,
                    ";{};2;{};{};{}",
                    if background { 48 } else { 38 },
                    (value >> 16) & 255,
                    (value >> 8) & 255,
                    value & 255
                );
            }
            None => {}
        }
    }
    output.push('m');
}

/// PSESS protocol state Ghostty does not model: shell command completion,
/// the win32 input mode, and whether a program has chosen the cursor
/// presentation (Ghostty holds the values themselves).
#[derive(Default)]
struct Extensions {
    command_finished: Vec<Option<i32>>,
    win32: bool,
    cursor_style: bool,
    cursor_blink: bool,
}

impl vte::Perform for Extensions {
    fn osc_dispatch(&mut self, params: &[&[u8]], _: bool) {
        match params {
            [b"633", b"D"] => self.command_finished.push(None),
            [b"633", b"D", status] => {
                let digits = status.strip_prefix(b"-").unwrap_or(status);
                if !digits.is_empty()
                    && digits.iter().all(u8::is_ascii_digit)
                    && let Ok(status) = std::str::from_utf8(status).unwrap_or("").parse::<i32>()
                {
                    self.command_finished.push(Some(status));
                }
            }
            _ => {}
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        if ignore || params.iter().any(|p| p.len() != 1) {
            return;
        }
        match (action, intermediates) {
            ('h' | 'l', [b'?']) => {
                for mode in params.iter().filter_map(|p| p.first()) {
                    match mode {
                        12 => self.cursor_blink = true,
                        9001 => self.win32 = action == 'h',
                        _ => {}
                    }
                }
            }
            ('q', [b' ']) => {
                let style = params.iter().next().and_then(|p| p.first()).copied();
                if style.unwrap_or(0) <= 6 {
                    self.cursor_style = true;
                    self.cursor_blink = true;
                }
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if !ignore && intermediates.is_empty() && byte == b'c' {
            *self = Self {
                command_finished: std::mem::take(&mut self.command_finished),
                ..Self::default()
            };
        }
    }
}

#[cfg(test)]
#[path = "screen_tests.rs"]
mod tests;
