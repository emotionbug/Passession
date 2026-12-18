//! Bare web links in chat and terminal text. Authored Markdown destinations are never trimmed.
use regex::Regex;
use std::sync::LazyLock;

pub(crate) const PATTERN: &str = r#"(?i:https?)://[^\s\p{Cc}<>"'`{}|\\^]+"#;

/// UTF-8 byte offsets, like text layout and selection. Keep parentheses in URLs such as
/// `https://example.org/a_(b)`, but leave the surrounding sentence's delimiters behind.
pub(crate) fn bare_range(text: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    if text[..start].ends_with(char::is_alphanumeric) {
        return None;
    }
    let url = &text[start..end];
    const PUNCTUATION: &[char] = &['.', ',', ';', ':', '!', '?', '*'];
    let mut trimmed = url.trim_end_matches(PUNCTUATION);
    if trimmed.ends_with([')', ']']) {
        let mut parens = 0isize;
        let mut brackets = 0isize;
        for byte in trimmed.bytes() {
            match byte {
                b'(' => parens += 1,
                b')' => parens -= 1,
                b'[' => brackets += 1,
                b']' => brackets -= 1,
                _ => {}
            }
        }
        loop {
            match trimmed.as_bytes().last() {
                Some(b')') if parens < 0 => parens += 1,
                Some(b']') if brackets < 0 => brackets += 1,
                _ => break,
            }
            trimmed = trimmed[..trimmed.len() - 1].trim_end_matches(PUNCTUATION);
        }
    }
    let (_, body) = trimmed.split_once("://")?;
    (!body.is_empty()).then_some((start, start + trimmed.len()))
}

pub(crate) fn ranges(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(PATTERN).unwrap());
    URL.find_iter(text)
        .filter_map(|m| bare_range(text, m.start(), m.end()))
}
