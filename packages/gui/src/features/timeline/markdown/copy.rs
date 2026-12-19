//! Render immutable Markdown sources on demand for whole-message copy. Range
//! copies instead use the actual displayed runs (including disclosure state).
use super::super::canvas::CHIP_PADDING;
use super::model::{self, Block, Definition, Inline, Math, Style, TableCell};
use super::worker::SemanticParagraph;
use crate::common::rich_copy::{Element, Fragment, Marks, Path, Paths, Plain};

pub(crate) fn document(source: &str, workspace_root: Option<&str>) -> String {
    documents([source], workspace_root)
}

pub(crate) fn documents<'a>(
    sources: impl IntoIterator<Item = &'a str>,
    workspace_root: Option<&str>,
) -> String {
    let mut html = Fragment::default();
    let mut sources = sources.into_iter().enumerate().peekable();
    while let Some((index, source)) = sources.next() {
        html.document = (index != 0 || sources.peek().is_some()).then_some(index + 1);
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
            highlight: self.highlight,
            underline: self.underline,
            subscript: self.subscript,
            superscript: self.superscript,
            kbd: self.kbd,
            small: self.small,
            code: code && self.math.is_none(),
            math: self.math.is_some(),
        }
    }
}

impl SemanticParagraph {
    pub(crate) fn write_plain(
        &self,
        out: &mut Plain,
        paths: &Paths,
        path: Path,
        mut separator: Option<char>,
        selection: std::ops::Range<usize>,
    ) {
        let mut cursor = selection.start;
        let first = self
            .decorations
            .partition_point(|range| range.start < cursor);
        for range in self.decorations[first..]
            .iter()
            .take_while(|range| range.end <= selection.end)
        {
            // Restore delimiters only when the complete expression was selected.
            if let Some(math) = range.style.math {
                let delimiter = match math {
                    Math::Inline => "$",
                    Math::Display => "$$",
                };
                out.push(
                    paths,
                    path,
                    separator.take(),
                    &self.text[cursor..range.start],
                );
                out.push(paths, path, None, delimiter);
                out.push(paths, path, None, &self.text[range.start..range.end]);
                out.push(paths, path, None, delimiter);
                cursor = range.end;
            }
        }
        out.push(paths, path, separator, &self.text[cursor..selection.end]);
    }

    pub(crate) fn write_html(&self, html: &mut Fragment, selection: std::ops::Range<usize>) {
        let mut offset = 0;
        let mut links = self.links.iter().peekable();
        for span in self.spans.iter() {
            let start = offset.max(selection.start);
            offset += span.len;
            let end = offset.min(selection.end);
            if start < end {
                let text = &self.text[start..end];
                if span.style.footnote {
                    html.footnote(&self.text[offset - span.len..offset], text);
                    continue;
                }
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
            Inline::FootnoteRef { number, .. } => {
                let number = number.to_string();
                html.footnote(&number, &number);
            }
            Inline::Break => html.inline("\n", Marks::default(), None),
            Inline::Link { href, children, .. } => html.link(href, |html| inlines(html, children)),
            Inline::Image {
                url,
                alt,
                link,
                size,
            } => match link {
                Some((href, _)) => html.link(href, |html| html.image(url, alt, *size)),
                None => html.image(url, alt, *size),
            },
        }
    }
}

impl model::DisplayMath {
    pub(super) fn element(&self) -> Element {
        Element::DisplayMath {
            source: self.source.clone(),
            len: self.body().len(),
        }
    }
}

impl TableCell {
    pub(super) fn element(&self) -> Element {
        Element::Cell {
            header: self.header,
            align: self.align,
            column: self.column,
            rowspan: self.rowspan,
            colspan: self.colspan,
        }
    }
}

fn table_rows(html: &mut Fragment, group: Element, rows: &[Vec<TableCell>]) {
    if !rows.is_empty() {
        html.element(group, |html| {
            for row in rows {
                html.element(Element::Row, |html| {
                    for cell in row {
                        html.element(cell.element(), |html| inlines(html, &cell.inlines));
                    }
                });
            }
        });
    }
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
            Block::Aligned(align, text) => {
                html.element(Element::Aligned(*align), |html| inlines(html, text))
            }
            Block::DisplayMath(math) => {
                html.element(math.element(), |html| html.verbatim(math.raw_body()))
            }
            Block::Footnotes(notes) => html.element(Element::Footnotes, |html| {
                for (index, item) in notes.iter().enumerate() {
                    html.element(Element::Footnote(index + 1), |html| {
                        blocks(html, &item.blocks)
                    });
                }
            }),
            Block::Definitions(items) => html.element(Element::Definitions, |html| {
                for item in items {
                    match item {
                        Definition::Term(text) => {
                            html.element(Element::Term, |html| inlines(html, text))
                        }
                        Definition::Detail(body) => {
                            html.element(Element::Detail, |html| blocks(html, body))
                        }
                    }
                }
            }),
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
            Block::Table {
                caption,
                head_rows,
                rows,
                ..
            } => html.element(Element::Table, |html| {
                if !caption.is_empty() {
                    html.element(Element::Caption, |html| inlines(html, caption));
                }
                table_rows(html, Element::Head, &rows[..*head_rows]);
                table_rows(html, Element::Body, &rows[*head_rows..]);
            }),
            Block::Rule => html.rule(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_document_footnote_links_are_local_to_each_document() {
        let html = documents(["a[^a]\n\n[^a]: A", "b[^b]\n\n[^b]: B"], None);
        for n in [1, 2] {
            assert!(
                html.contains(&format!("<a href=\"#fn-{n}-1\">1</a>")),
                "{html}"
            );
            assert_eq!(html.matches(&format!("id=\"fn-{n}-1\"")).count(), 1);
        }
    }

    #[test]
    fn inline_containers_preserve_display_math_delimiters_on_copy() {
        let blocks = model::parse(
            "# $$x$$\n\n| t |\n|---|\n| $$x$$ |\n\n<table><tr><td>$$x$$</td></tr></table>",
            None,
            false,
        );
        let [
            Block::Heading { inlines, .. },
            Block::Table { rows, .. },
            Block::Table { rows: html, .. },
        ] = blocks.as_slice()
        else {
            panic!("{blocks:?}");
        };
        for items in [inlines, &rows[1][0].inlines, &html[0][0].inlines] {
            let rich = super::super::worker::flatten(items);
            let mut plain = Plain::default();
            rich.write_plain(
                &mut plain,
                &Paths::default(),
                Path::default(),
                None,
                0..rich.text.len(),
            );
            assert_eq!(plain.finish().replace(CHIP_PADDING, ""), "$$x$$");
        }
    }

    #[test]
    fn inline_styles_survive_document_and_range_copy() {
        let source = "==**前**== <u>a</u><ins>b</ins> <s>c</s><strike>d</strike><del>e</del> <mark>f</mark> <kbd>Esc</kbd> <small>g</small> H~2~O x^3^ <sub>i</sub><sup>j</sup> :rocket: $x < y$";
        let html = document(source, None);
        assert!(html.contains("<mark><strong>前</strong></mark> <u>ab</u> <del>cde</del> <mark>f</mark> <kbd>Esc</kbd> <small>g</small> H<sub>2</sub>O x<sup>3</sup> <sub>i</sub><sup>j</sup> 🚀 <code"), "{html}");
        assert!(html.ends_with("<code>x &lt; y</code></p>"));
        let blocks = model::parse(source, None, true);
        let [Block::Paragraph(items)] = blocks.as_slice() else {
            panic!("paragraph")
        };
        let rich = super::super::worker::flatten(items);
        let mut selection = Fragment::default();
        rich.write_html(&mut selection, 0..rich.text.len());
        assert_eq!(format!("<p>{}</p>", selection.finish()), html);
        let mut plain = Plain::default();
        rich.write_plain(
            &mut plain,
            &Paths::default(),
            Path::default(),
            None,
            0..rich.text.len(),
        );
        assert!(
            plain
                .finish()
                .replace(CHIP_PADDING, "")
                .ends_with("🚀 $x < y$")
        );
    }

    #[test]
    fn adjacent_references_keep_separate_targets_when_copied() {
        let source = "A[^last][^first][^last]\n\n[^first]: one\n\n[^last]: two";
        let references = "A<sup><a href=\"#fn-1\">1</a></sup><sup><a href=\"#fn-2\">2</a></sup><sup><a href=\"#fn-1\">1</a></sup>";
        assert!(document(source, None).contains(references));
        let blocks = model::parse(source, None, true);
        let Block::Paragraph(items) = &blocks[0] else {
            panic!("paragraph")
        };
        let rich = super::super::worker::flatten(items);
        let mut html = Fragment::default();
        rich.write_html(&mut html, 0..rich.text.len());
        assert_eq!(html.finish(), references);
    }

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
    fn rich_copy_orders_notes_and_preserves_definition_lists_and_math() {
        let html = document(
            "## Title {#anchor .css}\n\nTerm\n: first\n: second\n\nA[^later]\n\n$$x < y$$\n\n[^earlier]: unused\n\n[^later]: cited",
            None,
        );
        assert!(
            html.starts_with(
                "<h2>Title</h2><dl><dt>Term</dt><dd><p>first</p></dd><dd><p>second</p></dd></dl>"
            ),
            "{html}"
        );
        assert!(
            html.contains("<pre><code class=\"language-math\">x &lt; y</code></pre>"),
            "{html}"
        );
        assert!(html.ends_with("<section class=\"footnotes\"><ol><li id=\"fn-1\"><p>cited</p></li><li id=\"fn-2\"><p>unused</p></li></ol></section>"), "{html}");
    }

    #[test]
    fn html_copy_retains_cell_spans_image_limits_and_alignment_without_active_attributes() {
        let source = r#"<table><tr><th colspan="2">Header</th></tr><tr><td rowspan="2">A</td><td>B</td></tr><tr><td>C</td></tr></table>
<ul><li>item</li></ul><p align="right"><img src="https://images.test/x" alt="safe" width="32%" height="48" onload="bad()"></p>"#;
        let html = document(source, None);
        assert!(html.contains("<thead><tr><th colspan=\"2\""), "{html}");
        assert!(html.contains("<tbody><tr><td rowspan=\"2\""), "{html}");
        assert_eq!(html.matches("<td ").count(), 3);
        assert!(html.ends_with(r#"<ul><li><p>item</p></li></ul><p style="text-align:right"><img src="https://images.test/x" alt="safe" width="32%" height="48"></p>"#), "{html}");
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
