use super::{Alignment, Block, Builder, Frame, HtmlTag, Inline, ListItem, TableCell, code_block};

#[derive(Default)]
pub(super) struct Table {
    caption: Vec<Inline>,
    head: Option<usize>,
    group_start: usize,
    rows: Vec<Vec<TableCell>>,
}

impl Table {
    fn finish_group(&mut self) {
        let end = self.rows.len();
        for (r, cells) in self.rows.iter_mut().enumerate().skip(self.group_start) {
            for cell in cells {
                cell.rowspan = cell.rowspan.min(end - r);
            }
        }
        self.group_start = end;
    }
}

impl Builder {
    /// A streamed reply can stop anywhere in an HTML subtree. Finish just
    /// those containers, leaving the surrounding directive and root intact.
    pub(super) fn finish_html(&mut self) -> Option<()> {
        loop {
            let tag = match self.stack.last()? {
                Frame::Html(tag, _) => tag.clone(),
                Frame::HtmlTable(_) => HtmlTag::Table,
                Frame::Row(_) => HtmlTag::Row,
                Frame::List(start, _) => HtmlTag::List(*start),
                _ => return Some(()),
            };
            self.html(tag, true)?;
        }
    }

    /// Share the Markdown stack, including the ordinary inline parser inside
    /// each container. A mismatched close falls back to flattened source.
    pub(super) fn html(&mut self, tag: HtmlTag, closing: bool) -> Option<()> {
        if matches!(tag, HtmlTag::Head | HtmlTag::Body) {
            let Frame::HtmlTable(table) = self.stack.last_mut()? else {
                return None;
            };
            table.finish_group();
            if matches!(tag, HtmlTag::Head) && closing {
                table.head = Some(table.rows.len());
            } else if matches!(tag, HtmlTag::Body) && !closing {
                table.head.get_or_insert(table.rows.len());
            }
            return Some(());
        }
        if !closing {
            // Match the directive nesting bound: drawing nested containers is recursive.
            if self.stack.len() > 32 {
                return None;
            }
            let frame = match tag {
                HtmlTag::Table => Frame::HtmlTable(Table::default()),
                HtmlTag::Row => Frame::Row(Vec::new()),
                HtmlTag::List(start) => Frame::List(start, Vec::new()),
                HtmlTag::Pre(text) => {
                    self.push_block(code_block(String::new(), text));
                    return Some(());
                }
                _ => Frame::Html(tag, Vec::new()),
            };
            self.stack.push(frame);
            return Some(());
        }
        match (tag, self.stack.pop()?) {
            (HtmlTag::List(_), Frame::List(start, items)) => {
                self.push_block(Block::List { start, items });
            }
            (HtmlTag::Item, Frame::Html(HtmlTag::Item, blocks)) => {
                let Frame::List(_, items) = self.stack.last_mut()? else {
                    return None;
                };
                items.push(ListItem { task: None, blocks });
            }
            (HtmlTag::Quote, Frame::Html(HtmlTag::Quote, blocks)) => {
                self.push_block(Block::Quote(blocks));
            }
            (HtmlTag::Align(_), Frame::Html(HtmlTag::Align(align), blocks)) => {
                for block in blocks {
                    self.push_block(match block {
                        Block::Paragraph(text) if align != Alignment::None => {
                            Block::Aligned(align, text)
                        }
                        block => block,
                    });
                }
            }
            (HtmlTag::Table, Frame::HtmlTable(mut table)) => {
                if !table.rows.is_empty() {
                    table.finish_group();
                    self.push_block(grid(table)?);
                } else if !table.caption.is_empty() {
                    self.push_block(Block::Aligned(Alignment::Center, table.caption));
                }
            }
            (HtmlTag::Caption, Frame::Html(HtmlTag::Caption, blocks)) => {
                let Frame::HtmlTable(table) = self.stack.last_mut()? else {
                    return None;
                };
                table.caption = cell_inlines(blocks)?;
            }
            (HtmlTag::Row, Frame::Row(cells)) => {
                let Frame::HtmlTable(table) = self.stack.last_mut()? else {
                    return None;
                };
                table.rows.push(cells);
            }
            (
                HtmlTag::Cell { .. },
                Frame::Html(
                    HtmlTag::Cell {
                        header,
                        align,
                        colspan,
                        rowspan,
                    },
                    blocks,
                ),
            ) => {
                let Frame::Row(cells) = self.stack.last_mut()? else {
                    return None;
                };
                let inlines = cell_inlines(blocks)?;
                cells.push(TableCell {
                    column: 0,
                    header,
                    align,
                    colspan,
                    rowspan,
                    inlines,
                });
            }
            _ => return None,
        }
        Some(())
    }
}

fn cell_inlines(blocks: Vec<Block>) -> Option<Vec<Inline>> {
    let mut inlines = Vec::new();
    for block in blocks {
        let mut text = match block {
            Block::Paragraph(text)
            | Block::Aligned(_, text)
            | Block::Heading { inlines: text, .. } => text,
            Block::DisplayMath(math) => vec![Inline::Code {
                text: math.body().to_owned(),
                style: super::Style {
                    math: Some(super::Math::Display),
                    ..Default::default()
                },
            }],
            Block::Code { text, .. } => vec![Inline::Code {
                text,
                style: Default::default(),
            }],
            _ => return None,
        };
        if inlines.is_empty() {
            inlines = text;
        } else {
            inlines.push(Inline::Break);
            inlines.append(&mut text);
        }
    }
    Some(inlines)
}

/// Each column records the first row on which it becomes available again.
/// No placeholders are allocated for a rowspan or the tail of a ragged row.
fn grid(table: Table) -> Option<Block> {
    let Table {
        caption,
        head,
        mut rows,
        ..
    } = table;
    let mut free = Vec::new();
    for (r, cells) in rows.iter_mut().enumerate() {
        let mut column = 0;
        for cell in cells {
            let mut run = 0;
            while run < cell.colspan {
                if column >= 1000 {
                    return None;
                }
                if column == free.len() {
                    free.push(0);
                }
                run = if free[column] <= r { run + 1 } else { 0 };
                column += 1;
            }
            cell.column = column - cell.colspan;
            free[cell.column..column].fill(r + cell.rowspan);
        }
    }
    let head_rows = head.unwrap_or_else(|| inferred_header(&rows));
    Some(Block::Table {
        caption,
        columns: free.len(),
        head_rows,
        rows,
    })
}

fn inferred_header(rows: &[Vec<TableCell>]) -> usize {
    // HTML row groups cannot split a merged cell. Keep mixed header/body
    // spans together in tbody while preserving the individual th elements.
    let mut head_rows = 0;
    let mut end = 0;
    for (r, cells) in rows.iter().enumerate() {
        if cells.is_empty() || !cells.iter().all(|cell| cell.header) {
            break;
        }
        for cell in cells {
            end = end.max(r + cell.rowspan);
        }
        if end == r + 1 {
            head_rows = end;
        }
    }
    head_rows
}
