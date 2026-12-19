//! Common parsing policy for chat and file previews.
//!
//! CommonMark cannot close `**word’**suffix`: punctuation before a delimiter
//! requires punctuation/space after it. For unspaced prose, permit unresolved
//! asterisk runs next to Unicode punctuation and a letter. The baseline parser
//! supplies the eligible raw-text ranges; code, HTML, escapes, destinations and
//! already recognized emphasis never participate.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

use pulldown_cmark::{BrokenLink, CowStr, Event, Options, Parser, Tag, TagEnd};
use regex::Regex;

static PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{P}$").unwrap());

struct Boundary {
    punctuation: usize,
    width: usize,
    raw: Range<usize>,
}

pub struct Markdown<'a> {
    original: &'a str,
    classified: Cow<'a, str>,
    options: Options,
    links: Vec<(Range<usize>, Tag<'a>)>,
}

impl<'a> Markdown<'a> {
    pub fn new(source: &'a str, options: Options) -> Self {
        let mut boundaries = Vec::new();
        let bytes = source.as_bytes();
        let mut offset = 0;
        while offset < bytes.len() {
            if bytes[offset] != b'*' {
                offset += 1;
                continue;
            }
            let start = offset;
            while offset < bytes.len() && bytes[offset] == b'*' {
                offset += 1;
            }
            // Leave long literal runs and escaped runs to CommonMark.
            let escapes = bytes[..start]
                .iter()
                .rev()
                .take_while(|&&b| b == b'\\')
                .count();
            if offset - start > 3 || escapes % 2 != 0 {
                continue;
            }
            let before = source[..start].chars().next_back();
            let after = source[offset..].chars().next();
            if let (Some(before), Some(after)) = (before, after) {
                if unicode_punctuation(before) && after.is_alphabetic() {
                    boundaries.push(Boundary {
                        punctuation: start - before.len_utf8(),
                        width: before.len_utf8(),
                        raw: start - before.len_utf8()..offset,
                    });
                }
                if before.is_alphabetic() && unicode_punctuation(after) {
                    boundaries.push(Boundary {
                        punctuation: offset,
                        width: after.len_utf8(),
                        raw: start..offset + after.len_utf8(),
                    });
                }
            }
        }
        let mut classified = Cow::Borrowed(source);
        let mut links = Vec::new();
        let ambiguous_colons = options.contains(Options::ENABLE_DEFINITION_LIST)
            && source.contains(':')
            && source.lines().any(|line| {
                let line = line.trim_start_matches([' ', '\t', '>']);
                line.strip_prefix(':')
                    .is_some_and(|rest| rest.contains(':'))
            });
        if !boundaries.is_empty() || ambiguous_colons {
            let mut prose: Vec<Range<usize>> = Vec::new();
            let mut code = false;
            let mut unresolved = Vec::new();
            let mut preserve_unresolved = |link: BrokenLink<'a>| {
                unresolved.push(link.span);
                None::<(CowStr<'a>, CowStr<'a>)>
            };
            for (event, range) in Parser::new_with_broken_link_callback(
                source,
                options,
                Some(&mut preserve_unresolved),
            )
            .into_offset_iter()
            {
                match event {
                    Event::Start(Tag::CodeBlock(_)) => code = true,
                    Event::End(TagEnd::CodeBlock) => code = false,
                    // pulldown accepts ':' without following whitespace. Protect
                    // literal directive fences and line-leading shortcodes only
                    // at actual definition markers, never in code or destinations.
                    Event::Start(Tag::DefinitionListDefinition) => {
                        let token = source[range.clone()].trim_start_matches([' ', '\t']);
                        if protected_colon(token) {
                            let at = range.end - token.len();
                            classified.to_mut().replace_range(at..at + 1, "z");
                        }
                    }
                    Event::Start(tag @ (Tag::Link { .. } | Tag::Image { .. })) => {
                        links.push((range, tag));
                    }
                    Event::Text(text) if !code && text.as_ref() == &source[range.clone()] => {
                        if let Some(last) = prose.last_mut()
                            && last.end == range.start
                        {
                            last.end = range.end;
                        } else {
                            prose.push(range);
                        }
                    }
                    _ => {}
                }
            }
            // Broken-link callbacks can report nested references in closing
            // order. Sweep their starts alongside the source-ordered boundaries.
            unresolved.sort_unstable_by_key(|range| range.start);
            let mut unresolved = unresolved.into_iter().peekable();
            let mut unresolved_end = 0;
            for boundary in boundaries {
                while let Some(range) = unresolved.next_if(|r| r.start <= boundary.raw.start) {
                    unresolved_end = unresolved_end.max(range.end);
                }
                // Keep unresolved reference syntax unresolved: a classification
                // letter must never accidentally match another authored label.
                if unresolved_end >= boundary.raw.end {
                    continue;
                }
                let index = prose.partition_point(|range| range.end <= boundary.raw.start);
                if prose.get(index).is_some_and(|range| {
                    range.start <= boundary.raw.start && range.end >= boundary.raw.end
                }) {
                    // Equal UTF-8 widths keep every parser offset in the original
                    // coordinate space. This is classification only, never display
                    // text: events() restores the original bytes before delivery.
                    let letter = match boundary.width {
                        2 => "é",
                        3 => "한",
                        4 => "𐐀",
                        _ => unreachable!("non-ASCII punctuation"),
                    };
                    classified.to_mut().replace_range(
                        boundary.punctuation..boundary.punctuation + boundary.width,
                        letter,
                    );
                }
            }
        }
        Self {
            original: source,
            classified,
            options,
            links,
        }
    }

    /// Match on a single rendered line, across emphasis, links and code.
    /// Only literal prose can provide delimiters; use source offsets to
    /// distinguish backslash escapes after CommonMark has removed them.
    /// Let GFM own flanking single and double tilde strikes. Only intraword
    /// tildes are eligible for subscripts. Pair carets here too, since native
    /// superscripts can steal punctuation from an enclosing strike.
    pub(super) fn delimiters(&self) -> Vec<usize> {
        let mut delimiters = Vec::new();
        if !self.original.contains("==") && !self.original.contains(['~', '^']) {
            return delimiters;
        }
        let mut open = [None; 3];
        let mut code = false;
        let mut in_url = false;
        for (offset, event) in self.offset_events() {
            if !matches!(event, Event::Text(_)) {
                in_url = false;
            }
            match event {
                Event::Start(Tag::CodeBlock(_)) => code = true,
                Event::End(TagEnd::CodeBlock) => code = false,
                Event::Text(text) if !code => {
                    for (at, token) in tokens(self.original, offset, &text, &mut in_url) {
                        let position = offset + at;
                        let slot = match token {
                            "==" => &mut open[0],
                            "~" if !self.original[..position].ends_with('~')
                                && !self.original[position + 1..].starts_with(['~', '/', '\\']) =>
                            {
                                &mut open[1]
                            }
                            "^" if !self.original[..position].ends_with('[') => &mut open[2],
                            _ => continue,
                        };
                        if let Some(start) = *slot {
                            let inner = &self.original[start + token.len()..position];
                            if !inner.trim().is_empty()
                                && !inner.contains(['\n', '\r'])
                                && (token == "==" || inner.chars().nth(80).is_none())
                                && (token != "~" || !inner.ends_with(char::is_whitespace))
                            {
                                delimiters.extend([start, position]);
                                *slot = None;
                                continue;
                            }
                        }
                        let opener = token != "~"
                            || (self.original[..position].ends_with(char::is_alphanumeric)
                                && self.original[position + 1..]
                                    .starts_with(|ch: char| !ch.is_whitespace()));
                        *slot = opener.then_some(position);
                    }
                }
                Event::Start(
                    Tag::Emphasis
                    | Tag::Strong
                    | Tag::Strikethrough
                    | Tag::Link { .. }
                    | Tag::Image { .. },
                ) => {}
                Event::Start(_) | Event::SoftBreak | Event::HardBreak | Event::Rule => {
                    open = [None; 3]
                }
                _ => {}
            }
        }
        // Nested pairs finish inside-out, but text is consumed in source order.
        delimiters.sort_unstable();
        delimiters
    }

    #[cfg(test)]
    pub fn events(&self) -> impl Iterator<Item = Event<'_>> {
        self.offset_events().map(|(_, event)| event)
    }

    pub(super) fn offset_events(&self) -> impl Iterator<Item = (usize, Event<'_>)> {
        let resolve = |link: BrokenLink<'_>| {
            self.link_at(&link.span).map(|tag| match tag {
                Tag::Link {
                    dest_url, title, ..
                }
                | Tag::Image {
                    dest_url, title, ..
                } => (
                    CowStr::from(dest_url.as_ref()),
                    CowStr::from(title.as_ref()),
                ),
                _ => unreachable!("stored link tag"),
            })
        };
        Parser::new_with_broken_link_callback(&self.classified, self.options, Some(resolve))
            .into_offset_iter()
            .map(|(event, range)| {
                (
                    range.start,
                    match event {
                        Event::InlineHtml(html) if super::html::is_inline_break(&html) => {
                            Event::HardBreak
                        }
                        Event::Text(text)
                            if matches!(&self.classified, Cow::Owned(_))
                                && text.as_ref() == &self.classified[range.clone()] =>
                        {
                            Event::Text(self.original[range].into())
                        }
                        Event::Start(tag @ (Tag::Link { .. } | Tag::Image { .. })) => {
                            // A changed shortcut/collapsed label may either stop matching
                            // or collide with a different definition. The baseline span,
                            // not the classification spelling, owns its target and id.
                            Event::Start(match self.link_at(&range) {
                                Some(Tag::Link {
                                    link_type,
                                    dest_url,
                                    title,
                                    id,
                                }) => Tag::Link {
                                    link_type: *link_type,
                                    dest_url: dest_url.as_ref().into(),
                                    title: title.as_ref().into(),
                                    id: id.as_ref().into(),
                                },
                                Some(Tag::Image {
                                    link_type,
                                    dest_url,
                                    title,
                                    id,
                                }) => Tag::Image {
                                    link_type: *link_type,
                                    dest_url: dest_url.as_ref().into(),
                                    title: title.as_ref().into(),
                                    id: id.as_ref().into(),
                                },
                                _ => tag,
                            })
                        }
                        other => other,
                    },
                )
            })
    }

    fn link_at(&self, range: &Range<usize>) -> Option<&Tag<'a>> {
        let index = self
            .links
            .partition_point(|(span, _)| span.start < range.start);
        self.links
            .get(index)
            .filter(|(span, _)| span == range)
            .map(|(_, tag)| tag)
    }
}

fn unicode_punctuation(ch: char) -> bool {
    !ch.is_ascii() && PUNCTUATION.is_match(ch.encode_utf8(&mut [0; 4]))
}

fn escaped(source: &str, offset: usize) -> bool {
    source.as_bytes()[..offset]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count()
        % 2
        != 0
}

pub(super) fn shortcode_boundary(before: &str, after: &str) -> bool {
    if before.ends_with(char::is_alphanumeric) || after.starts_with(char::is_alphanumeric) {
        return false;
    }
    // Adjacent shortcodes can share a boundary, but a colon-separated
    // numeric field is not an emoji (for instance `12::100::5`).
    if let Some(left) = before.strip_suffix(':')
        && left.ends_with(|c: char| c.is_ascii_digit())
        && !left
            .rsplit_once(':')
            .is_some_and(|(_, name)| emoji(name).is_some())
    {
        return false;
    }
    if let Some(right) = after.strip_prefix(':')
        && right.starts_with(|c: char| c.is_ascii_digit())
        && !right
            .split_once(':')
            .is_some_and(|(name, _)| emoji(name).is_some())
    {
        return false;
    }
    true
}

pub(super) fn protected_colon(text: &str) -> bool {
    text.starts_with(":::")
        || text
            .strip_prefix(':')
            .and_then(|s| s.split_once(':'))
            .is_some_and(|(name, _)| emoji(name).is_some())
}

/// URL protection belongs to rendered prose, not the original line: a URL
/// inside a link destination must not swallow a following closing marker.
pub(super) fn tokens<'a>(
    source: &'a str,
    offset: usize,
    text: &'a str,
    in_url: &'a mut bool,
) -> impl Iterator<Item = (usize, &'a str)> {
    // Consume whole URLs before looking for a shortcode in a path or query.
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i:(?:https?|ftp)://|www\.)[^\s<>"'`{}|\\]+|==|[~^]|:[a-z0-9_+-]+:"#)
            .unwrap()
    });
    // An entity may split a URL across text events. Consume only the current
    // event, so adjacent Markdown links don't repeatedly rescan the suffix.
    let skip = if *in_url {
        text.find(|c: char| c.is_whitespace() || "<>\"'`{}|\\".contains(c))
            .unwrap_or(text.len())
    } else {
        0
    };
    *in_url = skip == text.len();
    TOKEN.find_iter(&text[skip..]).filter_map(move |m| {
        let start = skip + m.start();
        let position = offset + start;
        let token = m.as_str();
        if !token.starts_with([':', '~', '^', '=']) {
            *in_url = skip + m.end() == text.len();
            return None;
        }
        // Decoded character references such as &#94; are literal prose.
        if source.get(position..position + token.len()) != Some(token) || escaped(source, position)
        {
            return None;
        }
        Some((start, token))
    })
}

#[path = "emoji.rs"]
mod shortcodes;
pub(super) use shortcodes::emoji;

/// Same-style nesting must survive the inner closing tag.
#[derive(Default)]
pub struct StyleDepth {
    bold: usize,
    italic: usize,
    strike: usize,
    html_style: super::model::Style,
    html_stack: Vec<(&'static str, super::model::Style)>,
    marker: bool,
    raised: bool,
    lowered: bool,
}

impl StyleDepth {
    pub fn start(&mut self, tag: &Tag<'_>) {
        match tag {
            Tag::Strong => self.bold += 1,
            Tag::Emphasis => self.italic += 1,
            Tag::Strikethrough => self.strike += 1,
            _ => {}
        }
    }

    pub fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Paragraph
            | TagEnd::Heading(_)
            | TagEnd::TableCell
            | TagEnd::Item
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition => {
                *self = Self::default();
            }
            _ => {}
        }
    }

    pub(super) fn html(&mut self, html: &str) -> bool {
        let (name, close) = match html.strip_prefix("</") {
            Some(name) => (name, true),
            None => (&html[1..], false),
        };
        let mut style = self.html_style;
        let tag = match name {
            "s>" => {
                style.strike = true;
                "s>"
            }
            "u>" => {
                style.underline = true;
                "u>"
            }
            "mark>" => {
                style.highlight = true;
                "mark>"
            }
            "sub>" => {
                style.subscript = true;
                style.superscript = false;
                "sub>"
            }
            "sup>" => {
                style.superscript = true;
                style.subscript = false;
                "sup>"
            }
            "kbd>" => {
                style.kbd = true;
                "kbd>"
            }
            "small>" => {
                style.small = true;
                "small>"
            }
            "!---->" => return true,
            _ => return false,
        };
        if !close {
            self.html_stack.push((tag, self.html_style));
            self.html_style = style;
        } else if self.html_stack.last().is_some_and(|&(open, _)| open == tag) {
            self.html_style = self.html_stack.pop().unwrap().1;
        }
        true
    }

    pub(super) fn toggle(&mut self, delimiter: &str) {
        let flag = match delimiter {
            "==" => &mut self.marker,
            "~" => &mut self.lowered,
            "^" => &mut self.raised,
            _ => unreachable!("paired inline delimiter"),
        };
        *flag = !*flag;
    }

    pub(super) fn style(&self) -> super::model::Style {
        super::model::Style {
            bold: self.bold > 0,
            italic: self.italic > 0,
            strike: self.strike > 0 || self.html_style.strike,
            subscript: self.html_style.subscript || (self.lowered && !self.html_style.superscript),
            superscript: self.html_style.superscript || (self.raised && !self.html_style.subscript),
            highlight: self.marker || self.html_style.highlight,
            ..self.html_style
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_continuation_stops_at_the_current_text_event() {
        let source = "https://e.org/x&amp;:bug: :rocket:";
        let mut in_url = false;
        let start = source.find('&').unwrap();
        let tail = source.find(":bug:").unwrap();
        for (offset, text) in [(0, &source[..start]), (start, "&")] {
            assert_eq!(tokens(source, offset, text, &mut in_url).next(), None);
            assert!(in_url);
        }
        assert_eq!(
            tokens(source, tail, &source[tail..], &mut in_url).collect::<Vec<_>>(),
            [(6, ":rocket:")]
        );
        assert!(!in_url);
    }

    fn text(events: &[Event<'_>]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Text(text) | Event::Code(text) => Some(text.as_ref()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn commonmark_punctuation_diagnostic_and_multilingual_emphasis() {
        let source = "첨부한 위치대로 **호스트 메뉴 맨 아래에 ‘버전’**을 추가하겠습니다.";
        let standard: Vec<_> = Parser::new(source).collect();
        assert!(
            !standard
                .iter()
                .any(|event| matches!(event, Event::Start(Tag::Strong)))
        );
        for (source, visible) in [
            (
                source,
                "첨부한 위치대로 호스트 메뉴 맨 아래에 ‘버전’을 추가하겠습니다.",
            ),
            ("**「設定」**を開く", "「設定」を開く"),
            ("**«نسخة»**العربية", "«نسخة»العربية"),
            ("**«версия»**доступна", "«версия»доступна"),
            ("**“version”**suffix", "“version”suffix"),
            ("前**「設定」**後", "前「設定」後"),
        ] {
            let markdown = Markdown::new(source, Options::empty());
            let events: Vec<_> = markdown.events().collect();
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, Event::Start(Tag::Strong))),
                "{source}"
            );
            assert_eq!(text(&events), visible, "{source}");
        }
    }

    #[test]
    fn preserves_commonmark_literals_and_nonprose() {
        for source in [
            "ordinary **bold** and *italic* and ***both***",
            r"\**‘문자’\**을",
            r"\*‘문자’\*을",
            "`**‘코드’**을`",
            "```md\n**‘코드’**을\n```",
            "    **‘코드’**을\n",
            "[label](https://example.test/**‘경로’**을 \"**‘제목’**을\")",
            "[label][id]\n\n[id]: https://example.test/**‘경로’**을",
            "<span title=\"**‘속성’**을\">text</span>",
            "<div>\n**‘HTML’**을\n</div>",
            "**unclosed’**",
            "****‘literal’****suffix",
            "a_b_c and a**!**b",
            "‘**suffix and prefix**’",
            "&#8217;**suffix",
        ] {
            let markdown = Markdown::new(source, Options::empty());
            assert_eq!(
                markdown.events().collect::<Vec<_>>(),
                Parser::new(source).collect::<Vec<_>>(),
                "{source}"
            );
        }
    }

    #[test]
    fn restores_punctuation_entities_and_nested_styles() {
        let source = "***‘a &amp; b’***을";
        let markdown = Markdown::new(source, Options::empty());
        let events: Vec<_> = markdown.events().collect();
        assert_eq!(text(&events), "‘a & b’을");
        assert!(events.contains(&Event::Start(Tag::Strong)));
        assert!(events.contains(&Event::Start(Tag::Emphasis)));
    }

    #[test]
    fn unresolved_labels_do_not_suppress_later_prose_classification() {
        let source = "[**‘버전’**을] **‘버전’**을\n\n".repeat(128);
        let markdown = Markdown::new(&source, Options::empty());
        let events: Vec<_> = markdown.events().collect();
        assert_eq!(text(&events), "[**‘버전’**을] ‘버전’을".repeat(128));
    }

    #[test]
    fn classification_does_not_create_reference_links_or_change_nested_emphasis() {
        for source in [
            "[**‘버전’**을]\n\n[**‘버전한**을]: https://example.test/wrong\n",
            "[**‘버전’**을][]\n\n[**‘버전한**을]: https://example.test/wrong\n",
            "**outer _inner_ tail** and *outer **inner** tail*",
        ] {
            let markdown = Markdown::new(source, Options::empty());
            assert_eq!(
                markdown.events().collect::<Vec<_>>(),
                Parser::new(source).collect::<Vec<_>>(),
                "{source}",
            );
        }
    }
}
