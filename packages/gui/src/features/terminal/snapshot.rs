//! Port of `features/logs/terminal_snapshot.dart` (itself `protocol/src/terminal-snapshot.ts`).
//! Opcode 4 carries either the daemon's rendering or a cell grid to render locally.

use std::borrow::Cow;
use std::fmt::Write as _;

use serde_json::Value;

use crate::features::workspace::rpc::{array_of, flag, int_of, object_of, str_of};

pub fn render_terminal_snapshot(state: &Value) -> Cow<'_, str> {
    if let Some(ansi) = state.get("ansi").and_then(Value::as_str) {
        return Cow::Borrowed(ansi);
    }
    let grid = array_of(state, "grid");
    let history = array_of(state, "scrollback");
    let row_count = history.len() + grid.len();
    let history_wraps = array_of(state, "scrollbackWrapped");
    let grid_wraps = array_of(state, "gridWrapped");
    let has_wraps = history_wraps.len() + grid_wraps.len() == row_count;
    let mut wraps = history_wraps.iter().chain(grid_wraps);
    let cols = int_of(state, "cols").max(0) as usize;
    let mut out = String::new();
    if flag(state, "alternateScreen") {
        out.push_str("\x1b[?1049h");
    }
    if !has_wraps {
        out.push_str("\x1b[?7l");
    }
    let blank = Value::Object(serde_json::Map::from_iter([(
        "char".to_owned(),
        Value::String(" ".into()),
    )]));
    let mut previous = Vec::new();
    let mut codes = Vec::new();
    for (i, row) in history.iter().chain(grid).enumerate() {
        let cells = row.as_array().map(Vec::as_slice).unwrap_or(&[]);
        let continues = has_wraps && wraps.next() == Some(&Value::Bool(true));
        let mut length = cells.len();
        while length > 0 {
            let cell = &cells[length - 1];
            if cell.get("char").and_then(Value::as_str) != Some(" ") || styled(cell) {
                break;
            }
            length -= 1;
        }
        if continues && length < cols {
            length = cols;
        }
        previous.clear();
        for col in 0..length {
            let cell = cells.get(col).unwrap_or(&blank);
            let ch = cell.get("char").and_then(Value::as_str);
            if ch == Some("") {
                // Wide-glyph continuation, not a blank.
                continue;
            }
            style_codes(cell, &mut codes);
            if codes != previous {
                out.push_str("\x1b[0");
                for code in &codes {
                    let _ = write!(out, ";{code}");
                }
                out.push('m');
                std::mem::swap(&mut previous, &mut codes);
            }
            out.push_str(match ch {
                Some(text) if !text.is_empty() => text,
                _ => " ",
            });
        }
        if !previous.is_empty() {
            out.push_str("\x1b[0m");
        }
        if i + 1 < row_count && !continues {
            out.push_str("\r\n");
        }
    }
    let cursor = object_of(state, "cursor");
    out.push_str("\x1b[0m");
    let cursor_style = str_of(cursor, "style");
    if !cursor_style.is_empty() {
        let base = match cursor_style {
            "block" => 1,
            "underline" => 3,
            _ => 5,
        };
        let steady = cursor.get("blink") == Some(&Value::Bool(false));
        out.push_str(&format!("\x1b[{} q", base + usize::from(steady)));
    }
    out.push_str(&format!(
        "\x1b[{};{}H",
        int_of(cursor, "row") + 1,
        int_of(cursor, "col") + 1
    ));
    out.push_str(if flag(cursor, "hidden") {
        "\x1b[?25l"
    } else {
        "\x1b[?25h"
    });
    if !has_wraps {
        out.push_str("\x1b[?7h");
    }
    Cow::Owned(out)
}

fn styled(cell: &Value) -> bool {
    ["fg", "bg", "fgMode", "bgMode"]
        .iter()
        .any(|key| cell.get(*key).is_some_and(|v| !v.is_null()))
        || [
            "bold",
            "dim",
            "italic",
            "underline",
            "inverse",
            "strikethrough",
        ]
        .iter()
        .any(|key| cell.get(*key) == Some(&Value::Bool(true)))
}

fn style_codes(cell: &Value, codes: &mut Vec<i64>) {
    codes.clear();
    for (key, code) in [
        ("bold", 1),
        ("dim", 2),
        ("italic", 3),
        ("underline", 4),
        ("inverse", 7),
        ("strikethrough", 9),
    ] {
        if flag(cell, key) {
            codes.push(code);
        }
    }
    for background in [false, true] {
        let key = if background { "bg" } else { "fg" };
        let mode_key = if background { "bgMode" } else { "fgMode" };
        if cell.get(key).is_none_or(Value::is_null) || cell.get(mode_key).is_none_or(Value::is_null)
        {
            continue;
        }
        let value = int_of(cell, key);
        match int_of(cell, mode_key) {
            1 => codes.push(if value >= 8 {
                (if background { 100 } else { 90 }) + value - 8
            } else {
                (if background { 40 } else { 30 }) + value
            }),
            2 => codes.extend([if background { 48 } else { 38 }, 5, value]),
            3 => codes.extend([
                if background { 48 } else { 38 },
                2,
                (value >> 16) & 255,
                (value >> 8) & 255,
                value & 255,
            ]),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_rows_with_wraps_and_cursor() {
        let state = json!({
            "cols": 4,
            "grid": [[{"char": "a"}, {"char": " "}], [{"char": "b", "bold": true}]],
            "gridWrapped": [false, false],
            "scrollback": [],
            "scrollbackWrapped": [],
            "cursor": {"row": 1, "col": 1, "style": "block", "blink": false}
        });
        let text = render_terminal_snapshot(&state);
        assert_eq!(
            text,
            "a\r\n\x1b[0;1mb\x1b[0m\x1b[0m\x1b[2 q\x1b[2;2H\x1b[?25h"
        );
    }

    #[test]
    fn styled_runs_reset_across_soft_wraps_and_skip_wide_spacers() {
        let state = json!({
            "cols": 3,
            "scrollback": [[{"char": "한", "bold": true}, {"char": ""}, {"char": "a", "bold": true}]],
            "scrollbackWrapped": [true],
            "grid": [[{"char": "e\u{301}", "bold": true}, {"char": "b"}, {"char": "c", "bold": true}]],
            "gridWrapped": [false],
            "cursor": {"row": 0, "col": 2}
        });
        assert_eq!(
            render_terminal_snapshot(&state),
            "\x1b[0;1m한a\x1b[0m\x1b[0;1me\u{301}\x1b[0mb\x1b[0;1mc\x1b[0m\x1b[0m\x1b[1;3H\x1b[?25h"
        );
    }

    #[test]
    fn missing_wraps_disable_autowrap_and_colors_encode() {
        let state = json!({
            "cols": 2,
            "grid": [[{"char": "x", "fg": 9, "fgMode": 1}, {"char": "", }, {"char": "y", "bg": 0x102030, "bgMode": 3}]],
            "cursor": {"row": 0, "col": 0, "hidden": true}
        });
        let text = render_terminal_snapshot(&state);
        assert!(text.starts_with("\x1b[?7l"));
        assert!(text.contains("\x1b[0;91mx"));
        assert!(text.contains("\x1b[0;48;2;16;32;48my"));
        assert!(text.ends_with("\x1b[?25l\x1b[?7h"));
    }

    #[test]
    fn alternate_snapshot_enters_buffer_before_drawing_its_cells() {
        let state = json!({
            "rows": 2, "cols": 10, "alternateScreen": true,
            "grid": [[{"char":"x"}], []], "scrollback": [],
            "cursor": {"row":0, "col":1}
        });
        let mut screen = crate::features::terminal::screen::Screen::new(100).unwrap();
        screen
            .replace(&render_terminal_snapshot(&state), Some((2, 10)), None)
            .unwrap();
        assert!(screen.modes().alternate_screen);
        assert_eq!(screen.line(0).unwrap().text, "x");
    }
}
