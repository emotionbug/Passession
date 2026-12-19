//! Clickable links in terminal and execution output: `http(s)://` URLs found in the
//! presented text (soft-wrapped rows joined into their logical line), opened with
//! Ctrl/Cmd+click on desktop and a tap on touch screens.

use psess_terminal::Line;

use super::stream::Stream;

use crate::common::web_links;

/// Rows a wrapped logical line is followed across, either way, when resolving a link.
pub const MAX_WRAPPED_ROWS: usize = 32;

/// Terminal cell mapping yields a character index; layout links use byte offsets.
fn url_at(text: &str, offset: usize) -> Option<String> {
    let (byte, _) = text.char_indices().nth(offset)?;
    url_at_byte(text, byte)
}

fn url_at_byte(text: &str, byte: usize) -> Option<String> {
    let (start, end) = web_links::ranges(text).find(|(s, e)| (*s..*e).contains(&byte))?;
    Some(text[start..end].to_owned())
}

/// The link under cell `col` of `rows[target]`, where `rows` are consecutive presented rows of
/// one logical line (each but the last wrapping into the next).
fn link_in_rows<'a>(
    rows: impl ExactSizeIterator<Item = &'a Line> + Clone,
    target: usize,
    col: usize,
) -> Option<String> {
    let line = rows.clone().nth(target)?;
    let (index, _) = line.cell_at_column(col)?;
    if rows.len() == 1 {
        return url_at(&line.text, index);
    }
    let (byte, _) = line.text.char_indices().nth(index)?;
    let mut sizes = rows.clone().map(|row| row.text.len());
    let before: usize = sizes.by_ref().take(target).sum();
    let mut text = String::with_capacity(before + sizes.sum::<usize>());
    for row in rows {
        text.push_str(&row.text);
    }
    url_at_byte(&text, before + byte)
}

/// The link at presented `row`, cell `col` of a stream, following the row's soft wraps.
pub fn link_at(stream: &mut Stream, row: usize, col: usize) -> Option<String> {
    let bounds = row.saturating_sub(MAX_WRAPPED_ROWS)..row.saturating_add(MAX_WRAPPED_ROWS + 1);
    let (first, rows) = stream.screen.wrapped_line(row, bounds)?;
    link_in_rows(rows, row - first, col)
}

#[cfg(test)]
mod tests {
    use super::*;
    use psess_terminal::{CellStyle, Run};

    fn line(text: &str, wraps_next: bool) -> Line {
        Line {
            text: text.into(),
            columns: (0..text.chars().count()).collect(),
            runs: vec![Run {
                text: text.into(),
                cells: text.chars().count(),
                style: CellStyle::default(),
            }],
            wraps_next,
        }
    }

    #[test]
    fn urls_end_at_spaces_and_sentence_punctuation() {
        let text =
            "Local:   http://localhost:5173/ (or https://example.com/a_(b)), see https://x.dev.";
        let urls: Vec<_> = web_links::ranges(text).map(|(s, e)| &text[s..e]).collect();
        assert_eq!(
            urls,
            [
                "http://localhost:5173/",
                "https://example.com/a_(b)",
                "https://x.dev"
            ]
        );
        assert_eq!(url_at(text, 12).as_deref(), Some("http://localhost:5173/"));
        assert_eq!(url_at(text, 2), None);
        assert!(web_links::ranges("xhttp://nope https://").next().is_none());
        assert_eq!(
            url_at("한글 (https://x.dev).", 4).as_deref(),
            Some("https://x.dev")
        );
        assert_eq!(url_at("한글 (https://x.dev).", 17), None);
        assert_eq!(
            url_at("<HTTPS://A.B/c>", 3).as_deref(),
            Some("HTTPS://A.B/c")
        );
    }

    #[test]
    fn links_span_soft_wrapped_rows_and_wide_cells() {
        let rows = [
            &line("open https://exa", true),
            &line("mple.com/x now", false),
        ];
        assert_eq!(
            link_in_rows(rows.into_iter(), 1, 2).as_deref(),
            Some("https://example.com/x")
        );
        assert_eq!(
            link_in_rows(rows.into_iter(), 0, 7).as_deref(),
            Some("https://example.com/x")
        );
        assert_eq!(link_in_rows(rows.into_iter(), 1, 12), None);
        let wide = Line {
            text: "한 http://a.b".into(),
            columns: vec![0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            runs: Vec::new(),
            wraps_next: false,
        };
        assert_eq!(wide.cell_at_column(1), Some((0, 2)));
        assert_eq!(wide.cell_at_column(3), Some((2, 4)));
        assert_eq!(
            link_in_rows([&wide].into_iter(), 0, 5).as_deref(),
            Some("http://a.b")
        );
        assert_eq!(
            link_in_rows([&wide, &line("/ok tail", false)].into_iter(), 1, 2).as_deref(),
            Some("http://a.b/ok")
        );

        let mut joined = line("https://x.y/한\u{301}", false);
        *joined.columns.last_mut().unwrap() = 12;
        assert_eq!(
            link_in_rows([&joined].into_iter(), 0, 13).as_deref(),
            Some(joined.text.as_str())
        );
        assert_eq!(link_in_rows([&joined].into_iter(), 0, 14), None);
    }
}
