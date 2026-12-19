//! Port of `markdown_html.dart` (components/markdown/html.ts
//! normalizeMarkdownHtml): comment HTML (GitHub review bodies, agent
//! `<details>` blocks) becomes Markdown before rendering, so no content is
//! dropped and code keeps its original spelling.

use super::directives::Boundary;
use crate::common::rich_copy::{ImageLength, ImageSize};
use pulldown_cmark::{Alignment, Event, Parser, Tag, TagEnd};
use regex::Regex;
use std::sync::LazyLock;

const ATTRIBUTE: &str = r#"\s+[A-Za-z_:][\w.:-]*(?:\s*=\s*(?:[^\s"'=<>`]+|'[^']*'|"[^"]*"))?"#;

static TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)^<(?:[A-Za-z][A-Za-z0-9-]*(?:{ATTRIBUTE})*\s*/?|/[A-Za-z][A-Za-z0-9-]*\s*)>"
    ))
    .unwrap()
});
static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^<!--(?:(.*?)-->)?").unwrap());
static SUMMARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)^<summary\b(?:[^>]*>(.*?)</summary\s*>)?").unwrap());
static PRE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)^<pre\b(?:[^>]*>(.*?)</pre\s*>)?").unwrap());
static CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)^<code\b(?:[^>]*>(.*?)</code\s*>)?").unwrap());
static TAG_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^</?([\w-]+)").unwrap());
static BLANK_SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n[ \t]*\n").unwrap());
static NEXT_CLOSING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*</([\w-]+)").unwrap());
static CELL_OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^<t[dh]\b").unwrap());
static TAG_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^<[A-Za-z][A-Za-z0-9-]*").unwrap());
static ATTRIBUTES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([^\s"'>/=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?"#).unwrap()
});

const BLOCK_TAGS: &[&str] = &[
    "div",
    "p",
    "table",
    "tr",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "section",
    "article",
    "ul",
    "ol",
    "li",
    "blockquote",
    "pre",
];

fn is_blank(s: &str) -> bool {
    s.chars().all(char::is_whitespace)
}

fn emphasis(name: &str) -> Option<&'static str> {
    match name {
        "b" | "strong" => Some("**"),
        "i" | "em" => Some("*"),
        _ => None,
    }
}

// Each pattern matches its opener even if the closing delimiter is missing.
// In that case no later opener of this kind can close either. Stop searching
// for the pair, but still let the ordinary tag grammar handle the opener.
fn paired_bodies<'a>(pattern: &'static Regex) -> impl FnMut(&'a str) -> Option<(usize, &'a str)> {
    let mut captures = Some(pattern.capture_locations());
    move |text| {
        let slots = captures.as_mut()?;
        let matched = pattern.captures_read(slots, text)?;
        let Some((start, end)) = slots.get(1) else {
            captures = None;
            return None;
        };
        Some((matched.end(), &text[start..end]))
    }
}

#[derive(Clone)]
pub(super) enum HtmlTag {
    Table,
    Caption,
    Head,
    Body,
    Row,
    Cell {
        header: bool,
        align: Alignment,
        colspan: usize,
        rowspan: usize,
    },
    List(Option<u64>),
    Item,
    Quote,
    Align(Alignment),
    Pre(String),
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.trim())
}

fn block_tag(name: &str, raw: &str) -> Option<HtmlTag> {
    let align = |attrs: &[(String, String)]| match attr(attrs, "align") {
        Some(s) if s.eq_ignore_ascii_case("center") => Alignment::Center,
        Some(s) if s.eq_ignore_ascii_case("right") => Alignment::Right,
        Some(s) if s.eq_ignore_ascii_case("left") => Alignment::Left,
        _ => Alignment::None,
    };
    Some(match name {
        "table" => HtmlTag::Table,
        "caption" => HtmlTag::Caption,
        "thead" => HtmlTag::Head,
        "tbody" | "tfoot" => HtmlTag::Body,
        "tr" => HtmlTag::Row,
        "th" | "td" => {
            let attrs = attributes(raw);
            let span = |key| {
                attr(&attrs, key)
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, 1000)
            };
            HtmlTag::Cell {
                header: name == "th",
                align: align(&attrs),
                colspan: span("colspan"),
                rowspan: span("rowspan"),
            }
        }
        "ul" => HtmlTag::List(None),
        "ol" => HtmlTag::List(Some(
            attr(&attributes(raw), "start")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(1) as u64,
        )),
        "li" => HtmlTag::Item,
        "blockquote" => HtmlTag::Quote,
        "p" | "div" => HtmlTag::Align(align(&attributes(raw))),
        _ => return None,
    })
}

pub fn normalize_markdown_html(source: &str) -> String {
    let mut result = String::with_capacity(source.len());
    normalize_into(source, &mut result, None);
    result
}

/// Keep structures that Markdown cannot express at known rule offsets.
/// The fallback without boundaries flattens incomplete streaming markup.
pub(super) fn normalize_into(
    source: &str,
    result: &mut String,
    mut boundaries: Option<&mut Vec<(usize, Boundary)>>,
) {
    if !source.contains('<') {
        result.push_str(source);
        return;
    }
    let protected = protected_ranges(source);
    let mut ranges = protected.iter().copied().peekable();
    let mut links: Vec<Option<String>> = Vec::new();
    let mut previous_tag: Option<(String, usize)> = None;
    let mut comment = paired_bodies(&COMMENT);
    let mut pre = paired_bodies(&PRE);
    let mut code = paired_bodies(&CODE);
    let mut summary = paired_bodies(&SUMMARY);
    let mut cursor = 0;
    let mut scan = 0;
    let mut in_cell = false;
    while let Some(next) = source[scan..].find('<') {
        let start = scan + next;
        // Skip protected and escaped openers before looking for a close:
        // a literal `<code>` in a backtick span must not swallow later HTML.
        while ranges.peek().is_some_and(|&(_, end)| end <= start) {
            ranges.next();
        }
        if let Some(&(from, end)) = ranges.peek()
            && from <= start
        {
            scan = end;
            continue;
        }
        scan = start + 1;
        if source[..start].ends_with('\\') {
            continue;
        }
        let rest = &source[start..];
        append_text(result, &source[cursor..start], in_cell);
        cursor = start;
        let at = result.len();
        let (len, converted) = if let Some((len, _)) = comment(rest) {
            (len, String::new())
        } else if let Some((len, body)) = pre(rest) {
            let body = CODE
                .captures(body)
                .filter(|c| c[0].len() == body.len())
                .and_then(|c| c.get(1))
                .map_or(body, |m| m.as_str());
            let text = decode_entities(body);
            if let Some(marks) = boundaries.as_mut() {
                marks.push((at + 2, Boundary::Html(HtmlTag::Pre(text), false)));
                (len, "\n\n---\n\n".into())
            } else {
                (len, inline_code(&text))
            }
        } else if let Some((len, body)) = code(rest) {
            (len, inline_code(&decode_entities(body)))
        } else if let Some((len, body)) = summary(rest) {
            let title = normalize_markdown_html(body);
            let inline = BLANK_SPLIT
                .split(title.trim())
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            (len, format!("**{inline}**\n\n"))
        } else if let Some(tag) = TAG.find(rest) {
            let converted = convert(
                source,
                tag.as_str(),
                start,
                &mut links,
                &mut previous_tag,
                boundaries.as_deref_mut().map(|marks| (marks, at)),
            );
            if boundaries.is_some()
                && previous_tag
                    .as_ref()
                    .is_some_and(|(name, _)| matches!(name.as_str(), "th" | "td" | "caption"))
            {
                in_cell = !rest.starts_with("</");
            }
            (tag.end(), converted)
        } else {
            continue;
        };
        result.push_str(&converted);
        cursor = start + len;
        scan = cursor;
    }
    append_text(result, &source[cursor..], in_cell);
}

fn append_text(result: &mut String, text: &str, in_cell: bool) {
    if !in_cell {
        result.push_str(text);
        return;
    }
    // An empty inline link has no rendered children. Start a paragraph with
    // it so block punctuation in a cell (rules, lists, headings, etc.) stays
    // literal without escaping or disabling inline markup inside the cell.
    for line in text.split_inclusive('\n') {
        let line = if result.ends_with('\n') {
            let line = line.trim_start_matches([' ', '\t']);
            if !line.trim().is_empty() {
                result.push_str("[]()");
            }
            line
        } else {
            line
        };
        result.push_str(line);
    }
}

fn convert(
    source: &str,
    raw: &str,
    offset: usize,
    links: &mut Vec<Option<String>>,
    previous_tag: &mut Option<(String, usize)>,
    boundary: Option<(&mut Vec<(usize, Boundary)>, usize)>,
) -> String {
    let closing = raw.starts_with("</");
    let name = TAG_NAME
        .captures(raw)
        .map(|c| c[1].to_lowercase())
        .unwrap_or_default();
    let starts_after_boundary = match previous_tag {
        Some((prev_name, end)) => {
            BLOCK_TAGS.contains(&prev_name.as_str()) && is_blank(&source[*end..offset])
        }
        None => is_blank(&source[..offset]),
    };
    *previous_tag = Some((name.clone(), offset + raw.len()));
    if name == "hr" {
        return "\n\n---\n\n".into();
    }
    if matches!(name.as_str(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
        return if closing {
            "\n\n".into()
        } else {
            format!("\n\n{} ", "#".repeat((name.as_bytes()[1] - b'0') as usize))
        };
    }
    if boundary.is_some()
        && !raw.ends_with("/>")
        && let Some(tag) = block_tag(&name, raw)
        && let Some((marks, at)) = boundary
    {
        marks.push((at + 2, Boundary::Html(tag, closing)));
        return "\n\n---\n\n".into();
    }
    if let Some(marker) = emphasis(&name) {
        return marker.to_owned();
    }
    // Preserve only the style, never authored attributes. These tags have
    // no equivalent Markdown delimiter with the same nesting semantics.
    let style = match name.as_str() {
        "u" | "ins" => "u",
        "s" | "del" | "strike" => "s",
        "kbd" | "sub" | "sup" | "mark" | "small" => &name,
        _ => "",
    };
    if !style.is_empty() && !raw.ends_with("/>") {
        let slash = if closing { "/" } else { "" };
        // A tag alone at the start of a line opens a CommonMark type-7
        // HTML block. An empty comment keeps this line in the inline parser.
        let tail = source[offset + raw.len()..].trim_start_matches([' ', '\t']);
        let guard = if tail.is_empty() || tail.starts_with(['\r', '\n']) {
            "<!---->"
        } else {
            ""
        };
        return format!("<{slash}{style}>{guard}");
    }
    if let Some(boundary) =
        layout_boundary(&name, source, raw, offset, closing, starts_after_boundary)
    {
        return boundary;
    }
    if name == "a" {
        return markdown_anchor(raw, closing, links);
    }
    if name == "img" && !closing {
        let attributes = attributes(raw);
        let alt = attributes
            .iter()
            .find(|(k, _)| k == "alt")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        return match attributes.iter().find(|(k, _)| k == "src") {
            Some((_, src)) => {
                if let Some((marks, at)) = boundary {
                    let length = |name| {
                        let value = attr(&attributes, name)?;
                        if let Some(percent) = value.strip_suffix('%') {
                            return percent
                                .trim()
                                .parse()
                                .ok()
                                .filter(|&n| n > 0)
                                .map(ImageLength::Percent);
                        }
                        value
                            .strip_suffix("px")
                            .or_else(|| value.strip_suffix("PX"))
                            .unwrap_or(value)
                            .trim()
                            .parse()
                            .ok()
                            .filter(|&n| n > 0)
                            .map(ImageLength::Pixels)
                    };
                    let size = ImageSize {
                        width: length("width"),
                        height: length("height"),
                    };
                    if size != ImageSize::default() {
                        marks.push((at, Boundary::Image(size)));
                    }
                }
                let mut image = String::with_capacity(alt.len() + src.len() + 7);
                image.push_str("![");
                for c in alt.chars() {
                    if matches!(c, '[' | ']' | '\\') {
                        image.push('\\');
                    }
                    image.push(c);
                }
                image.push_str("](<");
                image.push_str(&markdown_url(src));
                image.push_str(">)");
                image
            }
            None => alt,
        };
    }
    String::new()
}

/// Inline HTML must not introduce source lines: a newline can end a heading,
/// leave a quote/list, or split one GFM table row into several rows.
pub(super) fn is_inline_break(raw: &str) -> bool {
    let Some(tag) = raw.strip_prefix('<') else {
        return false;
    };
    tag.get(..2)
        .is_some_and(|name| name.eq_ignore_ascii_case("br"))
        && tag
            .as_bytes()
            .get(2)
            .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(byte, b'/' | b'>'))
}

/// Use CommonMark's source ranges rather than a second fence/backtick grammar.
/// This also covers indented code, list-contained fences, escaped backticks,
/// reference definitions and balanced parentheses in link destinations.
pub(super) fn protected_ranges(source: &str) -> Vec<(usize, usize)> {
    let parser = Parser::new_ext(source, super::model::markdown_options());
    let mut ranges: Vec<_> = parser
        .reference_definitions()
        .iter()
        .map(|(_, definition)| (definition.span.start, definition.span.end))
        .collect();
    let mut links: Vec<usize> = Vec::new();
    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_))
            | Event::Code(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_) => {
                ranges.push((range.start, range.end));
            }
            Event::InlineHtml(html) if is_inline_break(&html) => {
                ranges.push((range.start, range.end));
            }
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
                links.push(range.start);
                continue;
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if let Some(label_end) = links.pop() {
                    ranges.push((label_end, range.end));
                }
            }
            _ => {}
        }
        if let Some(label_end) = links.last_mut() {
            *label_end = (*label_end).max(range.end);
        }
    }
    ranges.sort_unstable();
    ranges
}

fn layout_boundary(
    name: &str,
    source: &str,
    raw: &str,
    offset: usize,
    closing: bool,
    starts_after_boundary: bool,
) -> Option<String> {
    if name == "br" {
        return Some(if closing {
            String::new()
        } else {
            "  \n".into()
        });
    }
    if name == "summary" {
        return Some(if closing {
            "**\n\n".into()
        } else {
            "**".into()
        });
    }
    if name == "details" {
        let at_edge = if closing {
            offset + raw.len() == source.len()
        } else {
            offset == 0
        };
        return Some(if at_edge {
            String::new()
        } else {
            "\n\n".into()
        });
    }
    if BLOCK_TAGS.contains(&name) {
        return Some(block_boundary(
            source,
            raw,
            offset,
            closing,
            starts_after_boundary,
        ));
    }
    if (name == "td" || name == "th") && closing {
        return Some(if CELL_OPEN.is_match(&source[offset + raw.len()..]) {
            " ".into()
        } else {
            String::new()
        });
    }
    None
}

fn block_boundary(
    source: &str,
    raw: &str,
    offset: usize,
    closing: bool,
    starts_after_boundary: bool,
) -> String {
    if closing {
        let following = &source[offset + raw.len()..];
        if is_blank(following) || following.starts_with("\n\n") {
            return String::new();
        }
        if let Some(next) = NEXT_CLOSING.captures(following)
            && BLOCK_TAGS.contains(&next[1].to_lowercase().as_str())
        {
            return String::new();
        }
    } else if starts_after_boundary {
        return String::new();
    }
    "\n\n".into()
}

fn markdown_anchor(raw: &str, closing: bool, links: &mut Vec<Option<String>>) -> String {
    if closing {
        return match links.pop() {
            Some(Some(href)) => format!("](<{}>)", markdown_url(&href)),
            _ => String::new(),
        };
    }
    let href = attributes(raw)
        .into_iter()
        .find(|(k, _)| k == "href")
        .map(|(_, v)| v);
    let opening = if href.is_some() { "[" } else { "" };
    links.push(href);
    opening.to_owned()
}

fn markdown_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for c in url.chars() {
        match c {
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            c => out.push(c),
        }
    }
    out
}

fn inline_code(content: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in content.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let marker = "`".repeat(longest + 1);
    let padding = if content.starts_with('`') || content.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{marker}{padding}{content}{padding}{marker}")
}

/// htmlparser2 `onopentag` attributes: lower-cased names, first value wins,
/// entity-decoded values (order kept).
fn attributes(tag: &str) -> Vec<(String, String)> {
    let Some(name) = TAG_START.find(tag) else {
        return Vec::new();
    };
    let mut result: Vec<(String, String)> = Vec::new();
    for c in ATTRIBUTES.captures_iter(&tag[name.end()..]) {
        let key = c[1].to_lowercase();
        if result.iter().any(|(k, _)| *k == key) {
            continue;
        }
        let value = c
            .get(2)
            .or(c.get(3))
            .or(c.get(4))
            .map(|m| m.as_str())
            .unwrap_or("");
        result.push((key, decode_entities(value)));
    }
    result
}

/// micromark decodeString: named, decimal and hex character references.
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let Some(semi) = tail.bytes().take(34).position(|byte| byte == b';') else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..semi];
        let decoded = if let Some(num) = entity.strip_prefix('#') {
            let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()
            } else {
                num.parse::<u32>().ok()
            };
            code.map(|c| {
                char::from_u32(c)
                    .filter(|&c| c != '\0')
                    .unwrap_or('\u{FFFD}')
            })
        } else {
            named_entity(entity)
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &tail[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn named_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "hellip" => '…',
        "mdash" => '—',
        "ndash" => '–',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "bull" => '•',
        "middot" => '·',
        "times" => '×',
        "divide" => '÷',
        "larr" => '←',
        "rarr" => '→',
        "uarr" => '↑',
        "darr" => '↓',
        "check" => '✓',
        "deg" => '°',
        "plusmn" => '±',
        "laquo" => '«',
        "raquo" => '»',
        "sect" => '§',
        "para" => '¶',
        "euro" => '€',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_and_protected_openers_do_not_claim_later_tags() {
        assert_eq!(
            normalize_markdown_html(r"\<b>한글\</b> `<code>` <i>ok</i> <CODE>a &lt; b</CODE>"),
            r"\<b>한글\</b> `<code>` *ok* `a < b`"
        );
        assert_eq!(
            normalize_markdown_html(r"\<!-- <b>not hidden</b> --> <!-- <i>hidden</i> -->done"),
            r"\<!-- **not hidden** --> done"
        );
    }

    #[test]
    fn paired_tags_precede_ordinary_tags_and_stop_at_the_first_close() {
        assert_eq!(
            normalize_markdown_html(
                "<SuMmArY open><i>one</i>\n\ntwo</summary >after <code>`</code><code>x</code>"
            ),
            "***one* two**\n\nafter `` ` ```x`"
        );
        assert_eq!(
            normalize_markdown_html(r#"<a href="a>b" title='한글'>go</a>"#),
            "[go](<a%3Eb>)"
        );
    }

    #[test]
    fn unterminated_pairs_leave_later_markup_visible() {
        let source = format!("{}<b>end</b>", "<code>".repeat(8192));
        assert_eq!(normalize_markdown_html(&source), "**end**");
        let comments = "<!--".repeat(8192);
        assert_eq!(
            normalize_markdown_html(&format!("{comments}<i>end</i>")),
            format!("{comments}*end*")
        );
    }

    #[test]
    fn mixed_html_skips_only_commonmark_protected_ranges() {
        let source = "`<b>literal</b>` <i>한글</i> [see](<path>) <b>after</b>\n\n";
        let expected = "`<b>literal</b>` *한글* [see](<path>) **after**\n\n";
        assert_eq!(
            normalize_markdown_html(&source.repeat(128)),
            expected.repeat(128)
        );
        let broken = "&한".repeat(256);
        assert_eq!(
            decode_entities(&format!("{broken}&amp;")),
            format!("{broken}&")
        );
    }

    #[test]
    fn preserves_parser_owned_code_and_destinations() {
        for source in [
            "    <b>indented</b>\n",
            "- ```html\n  <b>list fence</b>\n  ```\n",
            "`` <b>inline</b> ` ``",
            "[label](<path> \"<i>title</i>\")",
            "[label](path(with-parentheses) \"<b>title</b>\")",
            "[label][ref]\n\n[ref]: <https://example.test/b> \"<b>title</b>\"\n",
        ] {
            assert_eq!(normalize_markdown_html(source), source, "{source}");
        }
    }

    #[test]
    fn converts_html_in_labels_without_touching_destinations() {
        assert_eq!(
            normalize_markdown_html("[<b>label</b>](target \"<i>title</i>\")"),
            "[**label**](target \"<i>title</i>\")",
        );
    }
}
