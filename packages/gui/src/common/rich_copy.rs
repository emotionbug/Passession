//! Body fragments only. Clipboard backends supply the platform-specific envelope.
use pulldown_cmark::Alignment;
use std::fmt::Write;
use std::ops::Range;

const CODE: &str = "font-family:monospace;background-color:#f6f8fa";
const CELL: &str = "border:1px solid #d0d7de;padding:4px 8px";

fn escape(out: &mut String, value: &str, breaks: bool) {
    let mut start = 0;
    for (i, b) in value.bytes().enumerate() {
        let entity = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'\"' => "&quot;",
            b'\'' => "&#39;",
            b'\n' if breaks => "<br>",
            _ => continue,
        };
        out.push_str(&value[start..i]);
        out.push_str(entity);
        start = i + 1;
    }
    out.push_str(&value[start..]);
}

fn safe_href(value: &str) -> bool {
    // Browsers strip ASCII tabs/newlines when resolving schemes. Reject them
    // before distinguishing a relative path from an absolute URL.
    if value.is_empty() || value.chars().any(char::is_control) {
        return false;
    }
    let prefix = value.split(['/', '?', '#']).next().unwrap();
    prefix.split_once(':').is_none_or(|(scheme, _)| {
        ["https", "http", "mailto", "file"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
    })
}

// A drive letter and a file's line suffix can look like URL schemes. Only
// rewrite recognized local targets, never an arbitrary untrusted scheme.
fn file_href(value: &str) -> Option<String> {
    use crate::features::timeline::links;
    if value.chars().any(char::is_control) {
        return None;
    }
    let target = if links::is_absolute_file_path(value) {
        links::parse_assistant_file_link(value, None, false, true)?
    } else {
        let target = links::parse_inline_path_token(value)?;
        if target.path.contains(':') || !links::is_file_looking_assistant_token(&target.path) {
            return None;
        }
        target
    };
    let mut href = if links::is_absolute_file_path(&target.path) {
        format!("file:///{}", target.path.trim_start_matches('/'))
    } else {
        format!("./{}", target.path)
    };
    if let Some(line) = target.line_start {
        write!(href, "#L{line}").unwrap();
        if let Some(end) = target.line_end {
            write!(href, "-L{end}").unwrap();
        }
    }
    Some(href)
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Marks {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
}

#[derive(Clone)]
pub(crate) enum Element {
    Paragraph,
    Heading(u8),
    List(Option<u64>),
    Item(Option<bool>, Option<u64>),
    Quote,
    Div,
    Title,
    Pre(Range<usize>),
    Table,
    Head,
    Body,
    Row,
    Cell(bool, Alignment),
}

impl Element {
    fn open(&self, out: &mut String, data: &str) {
        match self {
            Self::Paragraph => out.push_str("<p>"),
            Self::Heading(level) => write!(out, "<h{level}>").unwrap(),
            Self::List(None) => out.push_str("<ul>"),
            Self::List(Some(start)) => write!(out, "<ol start=\"{start}\">").unwrap(),
            Self::Item(task, ordinal) => {
                if let Some(value) = ordinal {
                    write!(out, "<li value=\"{value}\">").unwrap();
                } else {
                    out.push_str("<li>");
                }
                if let Some(checked) = task {
                    out.push_str("<input type=\"checkbox\" disabled");
                    if *checked {
                        out.push_str(" checked");
                    }
                    out.push_str("> ");
                }
            }
            Self::Quote => out.push_str("<blockquote>"),
            Self::Div => out.push_str("<div>"),
            Self::Title => out.push_str("<div><strong>"),
            Self::Pre(lang) => {
                write!(
                    out,
                    "<pre style=\"{CODE};white-space:pre;padding:12px\"><code"
                )
                .unwrap();
                if let Some(lang) = data[lang.clone()].split_whitespace().next() {
                    out.push_str(" class=\"language-");
                    escape(out, lang, false);
                    out.push('"');
                }
                out.push('>');
            }
            Self::Table => out.push_str("<table style=\"border-collapse:collapse\">"),
            Self::Head => out.push_str("<thead>"),
            Self::Body => out.push_str("<tbody>"),
            Self::Row => out.push_str("<tr>"),
            Self::Cell(header, align) => {
                out.push_str(if *header {
                    "<th style=\""
                } else {
                    "<td style=\""
                });
                out.push_str(CELL);
                out.push_str(match align {
                    Alignment::Left => ";text-align:left",
                    Alignment::Center => ";text-align:center",
                    Alignment::Right => ";text-align:right",
                    Alignment::None => "",
                });
                out.push_str("\">");
            }
        }
    }

    fn close(&self, out: &mut String) {
        out.push_str(match self {
            Self::Paragraph => "</p>",
            Self::Heading(level) => return write!(out, "</h{level}>").unwrap(),
            Self::List(None) => "</ul>",
            Self::List(Some(_)) => "</ol>",
            Self::Item(..) => "</li>",
            Self::Quote => "</blockquote>",
            Self::Div => "</div>",
            Self::Title => "</strong></div>",
            Self::Pre(_) => "</code></pre>",
            Self::Table => "</table>",
            Self::Head => "</thead>",
            Self::Body => "</tbody>",
            Self::Row => "</tr>",
            Self::Cell(true, _) => "</th>",
            Self::Cell(false, _) => "</td>",
        });
    }
}

/// Index zero is the root. Only the arena grows during layout; subsequent
/// paints reuse its storage. Distinct sibling nodes retain distinct indices.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Path(usize);

#[derive(Clone)]
struct Node {
    parent: Path,
    element: Element,
    depth: usize,
}

#[derive(Clone, Default)]
pub(crate) struct Paths {
    nodes: Vec<Node>,
    data: String,
    current: Path,
}

impl Paths {
    pub fn position(&self) -> (usize, usize) {
        (self.nodes.len(), self.data.len())
    }

    pub fn truncate(&mut self, (nodes, data): (usize, usize)) {
        self.nodes.truncate(nodes);
        self.data.truncate(data);
        self.current = Path::default();
    }

    pub fn current(&self) -> Path {
        self.current
    }

    pub fn push(&mut self, element: Element) {
        let depth = self.current.depth(&self.nodes) + 1;
        self.nodes.push(Node {
            element,
            depth,
            parent: self.current,
        });
        self.current = Path(self.nodes.len());
    }

    pub fn pop(&mut self) {
        self.current = self.nodes[self.current.0 - 1].parent;
    }

    pub fn leaf(&self, path: Path) -> Option<&Element> {
        path.0
            .checked_sub(1)
            .map(|index| &self.nodes[index].element)
    }

    fn store(&mut self, value: &str) -> Range<usize> {
        let start = self.data.len();
        self.data.push_str(value);
        start..self.data.len()
    }

    pub fn pre(&mut self, lang: &str) -> Element {
        Element::Pre(self.store(lang))
    }

    pub fn cell_separator(&self, path: Path, previous: Path) -> Option<char> {
        if path == previous
            || !matches!(self.leaf(path), Some(Element::Cell(..)))
            || !matches!(self.leaf(previous), Some(Element::Cell(..)))
        {
            return None;
        }
        Some(
            if self.nodes[path.0 - 1].parent == self.nodes[previous.0 - 1].parent {
                '\t'
            } else {
                '\n'
            },
        )
    }

    pub fn fragment(&self) -> Fragment<'_> {
        Fragment {
            nodes: &self.nodes,
            data: &self.data,
            ..Default::default()
        }
    }
}

impl Path {
    fn depth(self, nodes: &[Node]) -> usize {
        self.0.checked_sub(1).map_or(0, |i| nodes[i].depth)
    }

    fn transition(self, from: Self, nodes: &[Node], data: &str, out: &mut String) {
        if self == from {
            return;
        }
        if from.depth(nodes) >= self.depth(nodes) {
            let node = &nodes[from.0 - 1];
            node.element.close(out);
            self.transition(node.parent, nodes, data, out);
        } else {
            let node = &nodes[self.0 - 1];
            node.parent.transition(from, nodes, data, out);
            node.element.open(out, data);
        }
    }
}

/// Assemble each selected field before closing it, so separators between
/// image-split runs stay inside the same quoted TSV field. Only copy-time
/// output is quoted; selection coordinates still refer to the original bytes.
#[derive(Default)]
pub(crate) struct Plain {
    out: String,
    cell: Option<(Path, usize)>,
    quoted: bool,
}

impl Plain {
    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            out: String::with_capacity(bytes),
            ..Default::default()
        }
    }

    fn close_cell(&mut self) {
        if let Some((_, start)) = self.cell.take()
            && self.quoted
        {
            self.out.insert(start, '"');
            self.out.push('"');
            self.quoted = false;
        }
    }

    pub fn push(&mut self, paths: &Paths, path: Path, separator: Option<char>, text: &str) {
        let continuation = self.cell.is_some_and(|(previous, _)| previous == path);
        if !continuation {
            self.close_cell();
        }
        if let Some(c) = separator {
            self.out.push(c);
            self.quoted |= continuation && matches!(c, '\t' | '\n' | '\r' | '"');
        }
        if !matches!(paths.leaf(path), Some(Element::Cell(..))) {
            self.out.push_str(text);
            return;
        }
        self.cell.get_or_insert((path, self.out.len()));
        let mut start = 0;
        for (index, byte) in text.bytes().enumerate() {
            match byte {
                b'\t' | b'\n' | b'\r' => self.quoted = true,
                b'"' => {
                    self.quoted = true;
                    self.out.push_str(&text[start..index]);
                    self.out.push('"');
                    start = index;
                }
                _ => {}
            }
        }
        self.out.push_str(&text[start..]);
    }

    pub fn finish(mut self) -> String {
        self.close_cell();
        self.out
    }
}

/// Empty edge cells participate in selection but cannot position a caret.
/// Use the nearest real run, without changing the range being copied.
pub(crate) fn caret_run<T>(
    runs: &[T],
    index: usize,
    forward: bool,
    visible: impl Fn(&T) -> bool,
) -> Option<usize> {
    if visible(runs.get(index)?) {
        return Some(index);
    }
    for step in 1..runs.len() {
        let left = index.checked_sub(step);
        let right = (index + step < runs.len()).then_some(index + step);
        for candidate in if forward {
            [right, left]
        } else {
            [left, right]
        } {
            if let Some(i) = candidate
                && visible(&runs[i])
            {
                return Some(i);
            }
        }
    }
    None
}

/// Images and rules occupy no selectable bytes. Record them between runs so
/// they survive a spanning selection without introducing bogus caret stops.
#[derive(Clone)]
pub(crate) struct Insert<S> {
    before: usize,
    path: Path,
    image: Option<(S, Range<usize>, Option<Range<usize>>)>,
}

impl<S: std::ops::Deref<Target = str>> Insert<S> {
    pub fn rule(before: usize, paths: &Paths) -> Self {
        Self {
            before,
            path: paths.current(),
            image: None,
        }
    }

    pub fn image(before: usize, paths: &mut Paths, src: S, alt: &str, link: Option<&str>) -> Self {
        Self {
            before,
            path: paths.current(),
            image: Some((src, paths.store(alt), link.map(|s| paths.store(s)))),
        }
    }

    pub fn since(items: &[Self], first: usize) -> &[Self] {
        &items[items.partition_point(|i| i.before < first)..]
    }

    pub fn emit(items: &mut &[Self], before: usize, html: &mut Fragment) {
        while let Some((item, rest)) = items.split_first() {
            if item.before > before {
                break;
            }
            html.enter(item.path);
            let data = html.data;
            match &item.image {
                None => html.rule(),
                Some((src, alt, None)) => html.image(src, &data[alt.clone()]),
                Some((src, alt, Some(href))) => html.link(&data[href.clone()], |html| {
                    html.image(src, &data[alt.clone()])
                }),
            }
            *items = rest;
        }
    }
}

#[derive(Default)]
pub(crate) struct Fragment<'a> {
    out: String,
    path: Path,
    nodes: &'a [Node],
    data: &'a str,
    // The ID is local to the current text run. Record rejected links too, so
    // their destination is validated only once, regardless of span count.
    link: Option<(usize, bool)>,
}

impl Fragment<'_> {
    pub fn enter(&mut self, path: Path) {
        self.close_link();
        path.transition(self.path, self.nodes, self.data, &mut self.out);
        self.path = path;
    }

    pub fn pre(&mut self, lang: &str, text: &str) {
        let pre = Element::Pre(0..lang.len());
        pre.open(&mut self.out, lang);
        self.verbatim(text);
        pre.close(&mut self.out);
    }

    pub fn element(&mut self, element: Element, body: impl FnOnce(&mut Self)) {
        element.open(&mut self.out, self.data);
        body(self);
        element.close(&mut self.out);
    }

    pub fn rule(&mut self) {
        self.out.push_str("<hr>");
    }

    pub fn image(&mut self, url: &str, alt: &str) {
        let url = url.trim();
        if ["http://", "https://", "data:image/"].iter().any(|prefix| {
            url.get(..prefix.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
        }) {
            self.out.push_str("<img src=\"");
            escape(&mut self.out, url, false);
            self.out.push_str("\" alt=\"");
            escape(&mut self.out, alt, false);
            self.out.push_str("\">");
        } else {
            escape(&mut self.out, alt, true);
        }
    }

    fn open_link(&mut self, href: &str) -> bool {
        let href = href.trim();
        let normalized;
        let href = if safe_href(href) {
            href
        } else if let Some(file) = file_href(href) {
            normalized = file;
            &normalized
        } else {
            return false;
        };
        self.out.push_str("<a href=\"");
        escape(&mut self.out, href, false);
        self.out.push_str("\">");
        true
    }

    fn close_link(&mut self) {
        if matches!(self.link.take(), Some((_, true))) {
            self.out.push_str("</a>");
        }
    }

    pub fn link(&mut self, href: &str, body: impl FnOnce(&mut Self)) {
        let opened = self.open_link(href);
        body(self);
        if opened {
            self.out.push_str("</a>");
        }
    }

    pub fn verbatim(&mut self, text: &str) {
        escape(&mut self.out, text, false);
    }

    pub fn inline(&mut self, text: &str, marks: Marks, href: Option<(usize, &str)>) {
        if text.is_empty() {
            return;
        }
        if self.link.map(|(id, _)| id) != href.map(|(id, _)| id) {
            self.close_link();
            if let Some((id, href)) = href {
                self.link = Some((id, self.open_link(href)));
            }
        }
        let out = &mut self.out;
        if marks.bold {
            out.push_str("<strong>");
        }
        if marks.italic {
            out.push_str("<em>");
        }
        if marks.strike {
            out.push_str("<del>");
        }
        if marks.code {
            write!(out, "<code style=\"{CODE}\">").unwrap();
        }
        escape(out, text, true);
        if marks.code {
            out.push_str("</code>");
        }
        if marks.strike {
            out.push_str("</del>");
        }
        if marks.italic {
            out.push_str("</em>");
        }
        if marks.bold {
            out.push_str("</strong>");
        }
    }

    pub fn finish(mut self) -> String {
        self.enter(Path::default());
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_locations_are_urls_not_schemes() {
        let mut html = Fragment::default();
        for target in [
            "main.rs:42",
            r"C:\src\main.rs",
            "javascript:42",
            "javascript:run.rs:42",
        ] {
            html.link(target, |html| html.verbatim("x"));
        }
        assert_eq!(
            html.finish(),
            "<a href=\"./main.rs#L42\">x</a><a href=\"file:///C:/src/main.rs\">x</a>xx"
        );
    }

    #[test]
    fn tsv_quotes_only_fields_that_need_escaping_including_split_cells() {
        let mut paths = Paths::default();
        let mut output = Plain::default();
        paths.push(Element::Cell(false, Alignment::None));
        output.push(&paths, paths.current(), None, "a\t\"b\"");
        output.push(&paths, paths.current(), Some('\n'), "c");
        paths.pop();
        for value in ["plain", "line\nbreak", "\"\""] {
            paths.push(Element::Cell(false, Alignment::None));
            output.push(&paths, paths.current(), Some('\t'), value);
            paths.pop();
        }
        assert_eq!(
            output.finish(),
            "\"a\t\"\"b\"\"\nc\"\tplain\t\"line\nbreak\"\t\"\"\"\"\"\""
        );
    }

    #[test]
    fn escapes_values_and_rejects_active_schemes() {
        let mut html = Fragment::default();
        for href in [
            "javascript:alert(1)",
            " JAVASCRIPT:run",
            "java\nscript:run",
            "data:text/html,x",
            "vbscript:x",
        ] {
            html.link(href, |html| html.inline("x", Marks::default(), None));
        }
        html.link("docs?a=1&b=\"2\"", |html| {
            html.inline("<&>\n'", Marks::default(), None)
        });
        html.image("file:///etc/passwd", "<alt>");
        assert_eq!(
            html.finish(),
            "xxxxx<a href=\"docs?a=1&amp;b=&quot;2&quot;\">&lt;&amp;&gt;<br>&#39;</a>&lt;alt&gt;"
        );
        for href in [
            "https://example.org",
            "http://example.org",
            "mailto:a@b",
            "file:///dir",
            "../src/a.rs:42",
            "#section",
        ] {
            assert!(safe_href(href));
        }
    }
}
