//! Render immutable Markdown sources on demand for whole-message copy. Range
//! copies instead use the actual displayed runs (including disclosure state).
use super::super::canvas::CHIP_PADDING;
use super::model::{self, Block, Inline, Style};
use super::worker::SemanticParagraph;
use crate::common::rich_copy::{Element, Fragment, Marks};
use pulldown_cmark::Alignment;

pub(crate) fn document(source: &str, workspace_root: Option<&str>) -> String {
    documents([source], workspace_root)
}

pub(crate) fn documents<'a>(
    sources: impl IntoIterator<Item = &'a str>,
    workspace_root: Option<&str>,
) -> String {
    let mut html = Fragment::default();
    for source in sources {
        blocks(&mut html, &model::parse(source, workspace_root, true));
    }
    html.finish()
}

impl Style {
    pub(crate) fn marks(self, code: bool) -> Marks {
        Marks {
            bold: self.bold,
            italic: self.italic,
            strike: self.strike,
            code,
        }
    }
}

impl SemanticParagraph {
    pub(crate) fn write_html(&self, html: &mut Fragment, selection: std::ops::Range<usize>) {
        let mut offset = 0;
        let mut links = self.links.iter().peekable();
        for span in self.spans.iter() {
            let start = offset.max(selection.start);
            offset += span.len;
            let end = offset.min(selection.end);
            if start < end {
                let text = &self.text[start..end];
                let href = if span.link {
                    while links.peek().is_some_and(|link| link.1 <= start) {
                        links.next();
                    }
                    links.peek().map(|link| (link.0, link.2.as_ref()))
                } else {
                    None
                };
                for part in text.split(CHIP_PADDING) {
                    html.inline(part, span.style.marks(span.code), href);
                }
            }
            if offset >= selection.end {
                break;
            }
        }
    }
}

fn inlines(html: &mut Fragment, items: &[Inline]) {
    for item in items {
        match item {
            Inline::Text { text, style } => html.inline(text, style.marks(false), None),
            Inline::Code { text, style } => html.inline(text, style.marks(true), None),
            Inline::Break => html.inline("\n", Marks::default(), None),
            Inline::Link { href, children, .. } => html.link(href, |html| inlines(html, children)),
            Inline::Image { url, alt, link } => match link {
                Some((href, _)) => html.link(href, |html| html.image(url, alt)),
                None => html.image(url, alt),
            },
        }
    }
}

fn row(html: &mut Fragment, cells: &[Vec<Inline>], aligns: &[Alignment], header: bool) {
    html.element(Element::Row, |html| {
        for (column, cell) in cells.iter().enumerate() {
            let align = aligns.get(column).copied().unwrap_or(Alignment::None);
            html.element(Element::Cell(header, align), |html| inlines(html, cell));
        }
    });
}

fn section(html: &mut Fragment, title: &[Inline], delta: Option<&str>, body: &[Block]) {
    html.element(Element::Div, |html| {
        if !title.is_empty() {
            html.element(Element::Title, |html| inlines(html, title));
        }
        if let Some(delta) = delta {
            html.inline(delta, Marks::default(), None);
        }
        blocks(html, body);
    });
}

fn blocks(html: &mut Fragment, items: &[Block]) {
    for block in items {
        match block {
            Block::Paragraph(text) => html.element(Element::Paragraph, |html| inlines(html, text)),
            Block::Heading {
                level,
                inlines: text,
            } => html.element(Element::Heading(*level), |html| inlines(html, text)),
            Block::List { start, items } => html.element(Element::List(*start), |html| {
                for item in items {
                    html.element(Element::Item(item.task, None), |html| {
                        blocks(html, &item.blocks)
                    });
                }
            }),
            Block::Quote(body) => html.element(Element::Quote, |html| blocks(html, body)),
            Block::Section { title, blocks, .. } => section(html, title, None, blocks),
            Block::Panels { panels, .. } => {
                for panel in panels {
                    section(html, &panel.title, panel.delta.as_deref(), &panel.blocks);
                }
            }
            Block::Code { lang, text, .. } => html.pre(lang, text),
            Block::Table { aligns, head, rows } => html.element(Element::Table, |html| {
                html.element(Element::Head, |html| row(html, head, aligns, true));
                html.element(Element::Body, |html| {
                    for cells in rows {
                        row(html, cells, aligns, false);
                    }
                });
            }),
            Block::Rule => html.rule(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_preserves_semantics_without_pasting_active_markup() {
        let html = document(
            "## ***제목***\n\n> ~~old~~ [bad](javascript:alert) [ok](guide.md)  \n> `a & b`\n\n3. first\n4. second\n\n- [x] done\n- [ ] later\n\n---\n\n```rust\na < b\n&c\n```\n\n![a](https://example.org/img) ![local](./file)",
            None,
        );
        assert!(
            html.starts_with("<h2><strong><em>제목</em></strong></h2><blockquote>"),
            "{html}"
        );
        assert!(
            html.contains("<del>old</del> bad <a href=\"guide.md\">ok</a><br>"),
            "{html}"
        );
        assert!(html.contains("a &amp; b</code>") && !html.contains("javascript"));
        assert!(html.contains("<ol start=\"3\"><li>"));
        assert!(html.contains("<ul><li><input type=\"checkbox\" disabled checked>"));
        assert!(html.contains("<input type=\"checkbox\" disabled>"));
        assert!(html.contains("<hr><pre style="));
        assert!(html.contains("<code class=\"language-rust\">a &lt; b\n&amp;c</code></pre>"));
        assert!(
            html.ends_with("<img src=\"https://example.org/img\" alt=\"a\"> local</p>"),
            "{html}"
        );
    }

    #[test]
    fn workspace_file_links_match_the_renderer() {
        let source = "`src/main.rs` `main.rs:42`";
        let html = document(source, Some("/workspace"));
        assert!(html.contains("<a href=\"src/main.rs\"><code "), "{html}");
        assert!(html.contains("<a href=\"./main.rs#L42\"><code "), "{html}");
        assert!(!document(source, None).contains("<a href=\"src/main.rs\">"));
    }

    #[test]
    fn a_link_spans_styled_runs_but_not_its_same_destination_neighbor() {
        let source = "[one **two** *three* `four`](guide.md)[five](guide.md)";
        let blocks = model::parse(source, None, true);
        let [Block::Paragraph(items)] = blocks.as_slice() else {
            panic!("paragraph")
        };
        let rich = super::super::worker::flatten(items);
        let mut html = Fragment::default();
        rich.write_html(&mut html, 1..rich.text.len() - 1);
        let html = html.finish();
        assert_eq!(html.matches("href=\"guide.md\"").count(), 2, "{html}");
        assert!(html.starts_with("<a href=\"guide.md\">ne <strong>two</strong> <em>three</em> "));
        assert!(html.ends_with("four</code></a><a href=\"guide.md\">fiv</a>"));
    }

    #[test]
    fn table_keeps_header_alignment_and_inline_formatting() {
        let html = document("| Name | Count |\n| :--- | ---: |\n| **alpha** | 1 |", None);
        assert!(html.starts_with("<table style=\"border-collapse:collapse\"><thead><tr><th "));
        assert!(html.contains("text-align:right\">Count</th></tr></thead><tbody><tr><td "));
        assert!(html.contains("text-align:left\"><strong>alpha</strong></td>"));
        assert!(html.ends_with("text-align:right\">1</td></tr></tbody></table>"));
    }
}
