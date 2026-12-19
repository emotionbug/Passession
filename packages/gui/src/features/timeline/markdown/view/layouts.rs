//! Native reply layouts. Text, including titles, goes through the same
//! semantic paragraph cache and canvas selection runs as ordinary Markdown.

use super::super::directives::{Diff, LineKind};
use super::super::model::{Group, Panel, Section, Step};
use super::*;
use crate::features::timeline::i18n::{t, ta};

pub(super) fn definitions(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    items: &[Definition],
    bounds: Rect,
    color: Vec4,
) -> f64 {
    let (x, y, w) = (bounds.pos.x, bounds.pos.y, bounds.size.x);
    let fs = opts.font_size;
    let mut cursor = y;
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            cursor += if matches!(item, Definition::Term(_)) {
                10.0
            } else {
                4.0
            };
        }
        match item {
            Definition::Term(text) => {
                d.canvas.enter(Element::Term);
                cursor += paragraph(
                    cx,
                    d,
                    opts,
                    text,
                    x,
                    cursor,
                    w,
                    &Para {
                        size: fs,
                        color,
                        bold: true,
                    },
                    (fs * 1.4).round() / fs,
                );
            }
            Definition::Detail(blocks) => {
                d.canvas.enter(Element::Detail);
                cursor += draw_blocks(
                    cx,
                    d,
                    opts,
                    blocks,
                    x + 20.0,
                    cursor,
                    (w - 20.0).max(1.0),
                    color,
                    true,
                );
            }
        }
        d.canvas.leave();
    }
    cursor - y
}

/// Hidden content must not renumber another panel's code-copy, Mermaid,
/// scroll, fold or tab keys. The scope consumes just one outer counter slot.
fn scoped<'a>(opts: &'a mut MdOpts<'_>, key: &'a str) -> MdOpts<'a> {
    MdOpts {
        font_size: opts.font_size,
        key,
        find: opts.find.as_deref_mut(),
        core: opts.core,
        host_id: opts.host_id,
        workspace_root: opts.workspace_root,
        syntax_theme: opts.syntax_theme,
        counter: 0,
    }
}

#[allow(clippy::too_many_arguments)]
fn heading(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    title: &[Inline],
    default: impl FnOnce() -> String,
    bounds: Rect,
    color: Vec4,
    bold: bool,
) -> f64 {
    let size = opts.font_size;
    let width = bounds.size.x.max(1.0);
    if title.is_empty() {
        return d
            .kit
            .label(
                cx,
                Font::Bold,
                size,
                1.4,
                color,
                bounds.pos,
                &default(),
                Some(width),
            )
            .y;
    }
    d.canvas.enter(Element::Title);
    let height = paragraph(
        cx,
        d,
        opts,
        title,
        bounds.pos.x,
        bounds.pos.y,
        width,
        &Para { size, color, bold },
        1.4,
    );
    d.canvas.leave();
    height
}

#[allow(clippy::too_many_arguments)]
pub(super) fn section(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    kind: Section,
    title: &[Inline],
    blocks: &[Block],
    x: f64,
    y: f64,
    w: f64,
    color: Vec4,
) -> f64 {
    let p = d.look.palette;
    let fs = opts.font_size;
    let line = (fs * 1.4).ceil();
    match kind {
        Section::Alert(kind) => {
            let (tint, icon, label) = match kind {
                AlertKind::Note => (p.accent_bright, "info", "agentStream.markdown.note"),
                AlertKind::Tip => (p.success, "lightbulb", "agentStream.markdown.tip"),
                AlertKind::Important => (
                    p.merged,
                    "message-square-warning",
                    "agentStream.markdown.important",
                ),
                AlertKind::Warning => (p.warning, "triangle-alert", "agentStream.markdown.warning"),
                AlertKind::Caution => (p.danger, "octagon-alert", "agentStream.markdown.caution"),
                AlertKind::Insight => (p.running, "sparkles", "agentStream.markdown.insight"),
            };
            let pad = (w * 0.04).min(12.0);
            let inner = (w - pad * 2.0 - 3.0).max(1.0);
            let left = x + pad + 3.0;
            let body = |cx: &mut Cx2d, d: &mut Draw, opts: &mut MdOpts| {
                let indent = line.min(inner * 0.25);
                d.kit.icon(
                    cx,
                    icon,
                    rect_xywh(left, y + pad, indent, line),
                    fs.min(indent),
                    tint,
                );
                let band = heading(
                    cx,
                    d,
                    opts,
                    title,
                    || t(label),
                    rect_xywh(left + indent, y + pad, inner - indent, line),
                    tint,
                    true,
                );
                let top = pad + band.max(line) + if blocks.is_empty() { 0.0 } else { 6.0 };
                top + draw_blocks(cx, d, opts, blocks, left, y + top, inner, color, false) + pad
            };
            if d.dry() {
                return body(cx, d, opts);
            }
            let h = measured(cx, d, opts, body);
            d.kit
                .rect(cx, rect_xywh(x, y, w, h), with_alpha(tint, 0.08), 5.0);
            d.kit.rect(cx, rect_xywh(x, y, 3.0, h), tint, 1.5);
            body(cx, d, opts)
        }
        Section::Details => {
            let key = opts.next_key("details");
            // Search temporarily presents all hidden source in document order.
            let searching = opts.find.is_some();
            let open = searching || d.state.expanded.get(&key) == Some(&true);
            let indent = (line + 8.0).min(w * 0.25);
            let inner = (w - indent - 6.0).max(1.0);
            let mut child = scoped(opts, &key);
            let summary = |cx: &mut Cx2d, d: &mut Draw, opts: &mut MdOpts| {
                heading(
                    cx,
                    d,
                    opts,
                    title,
                    || t("agentStream.turnSummary.details"),
                    rect_xywh(x + indent, y + 8.0, inner, line),
                    color,
                    true,
                )
                .max(line)
                    + 16.0
            };
            let h = if d.dry() {
                summary(cx, d, &mut child)
            } else {
                let h = measured(cx, d, &mut child, summary);
                let r = rect_xywh(x, y, w, h);
                d.kit.rect(cx, r, p.surface1, 6.0);
                if !searching {
                    d.canvas.add_hit(r, HitTarget::Toggle(key.clone()));
                }
                d.kit.icon(
                    cx,
                    if open {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    rect_xywh(x, y + 8.0, indent, line),
                    fs.min(indent),
                    p.muted,
                );
                summary(cx, d, &mut child)
            };
            if !open || blocks.is_empty() {
                return h;
            }
            let body = draw_blocks(
                cx,
                d,
                &mut child,
                blocks,
                x + indent,
                y + h + 8.0,
                inner,
                color,
                false,
            );
            d.kit.rect(
                cx,
                rect_xywh(x + indent * 0.5, y + h, 1.0, body + 8.0),
                p.border,
                0.0,
            );
            h + 8.0 + body
        }
        Section::Step { number, status } => {
            let (icon, tint) = match status {
                Step::Done => ("circle-check", p.success),
                Step::Failed => ("circle-x", p.danger),
                Step::Pending => ("circle", p.muted),
            };
            let label = format!("{number}.");
            let digits = d.kit.measure(cx, Font::Medium, fs, 1.4, &label, None).x;
            let indent = (line + digits + 6.0).min(w * 0.45);
            d.kit.icon(cx, icon, rect_xywh(x, y, line, line), fs, tint);
            if indent >= line + digits {
                d.kit.label(
                    cx,
                    Font::Medium,
                    fs,
                    1.4,
                    tint,
                    dvec2(x + line, y),
                    &label,
                    None,
                );
            }
            let h = draw_blocks(
                cx,
                d,
                opts,
                blocks,
                x + indent,
                y,
                (w - indent).max(1.0),
                color,
                true,
            )
            .max(line);
            d.kit.rect(
                cx,
                rect_xywh(x + line * 0.5, y + line, 1.0, h - line + 4.0),
                p.border,
                0.0,
            );
            h
        }
        Section::Branch { directory, last } => {
            let indent = line.min(w * 0.15);
            let width = (w - indent).max(1.0);
            let band = heading(
                cx,
                d,
                opts,
                title,
                String::new,
                rect_xywh(x + indent, y, width, line),
                if directory { p.accent_bright } else { color },
                directory,
            )
            .max(line);
            let h = band
                + draw_blocks(
                    cx,
                    d,
                    opts,
                    blocks,
                    x + indent,
                    y + band,
                    width,
                    color,
                    true,
                );
            let rail = x + indent * 0.25;
            let end = if last { line * 0.5 } else { h + 4.0 };
            d.kit.rect(cx, rect_xywh(rail, y, 1.0, end), p.muted, 0.0);
            d.kit.rect(
                cx,
                rect_xywh(rail, y + line * 0.5, indent * 0.55, 1.0),
                p.muted,
                0.0,
            );
            h
        }
    }
}

const GAP: f64 = 8.0;

fn columns(kind: Group, count: usize, width: f64, size: f64) -> usize {
    let min = size
        * match kind {
            Group::Tabs => 6.0,
            Group::Stats => 9.0,
            Group::Cards => 13.0,
            Group::Columns => 12.0,
        };
    let fit = ((width + GAP) / (min + GAP)).floor() as usize;
    if kind == Group::Columns && fit < count {
        1
    } else {
        fit.min(count).max(1)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn panels(
    cx: &mut Cx2d,
    d: &mut Draw,
    opts: &mut MdOpts,
    kind: Group,
    panels: &[Panel],
    x: f64,
    y: f64,
    w: f64,
    color: Vec4,
) -> f64 {
    let p = d.look.palette;
    let tabs = kind == Group::Tabs && opts.find.is_none();
    let key = opts.next_key("panels");
    let active = d
        .state
        .markdown_tabs
        .get(&key)
        .copied()
        .filter(|i| *i < panels.len())
        .unwrap_or(0);
    let cols = if kind == Group::Tabs && !tabs {
        1
    } else {
        columns(kind, panels.len(), w, opts.font_size)
    };
    let cell = ((w + GAP) / cols as f64 - GAP).max(1.0);
    let pad = (cell * 0.08).min(if tabs { 8.0 } else { 12.0 });
    let inner = (cell - pad * 2.0).max(1.0);
    let mut cursor = y;
    for (row_index, row) in panels.chunks(cols).enumerate() {
        if row_index > 0 {
            cursor += GAP;
        }
        let mut row_h: f64 = 0.0;
        for (i, panel) in row.iter().enumerate() {
            let index = row_index * cols + i;
            let left = x + (cell + GAP) * i as f64;
            let body = |cx: &mut Cx2d, d: &mut Draw, opts: &mut MdOpts| {
                let mut h = pad;
                if !panel.title.is_empty() || kind == Group::Tabs {
                    let bounds = rect_xywh(left + pad, cursor + pad, inner, 0.0);
                    h += heading(
                        cx,
                        d,
                        opts,
                        &panel.title,
                        || {
                            ta(
                                "agentStream.markdown.tab",
                                &[("number", &(index + 1).to_string())],
                            )
                        },
                        bounds,
                        color,
                        true,
                    );
                }
                if let Some(delta) = &panel.delta {
                    h += d
                        .kit
                        .label(
                            cx,
                            Font::Medium,
                            opts.font_size,
                            1.4,
                            p.accent_bright,
                            dvec2(left + pad, cursor + h),
                            delta,
                            Some(inner),
                        )
                        .y;
                }
                if !tabs && !panel.blocks.is_empty() {
                    if h > pad {
                        h += 4.0;
                    }
                    h += draw_blocks(
                        cx,
                        d,
                        opts,
                        &panel.blocks,
                        left + pad,
                        cursor + h,
                        inner,
                        if kind == Group::Stats { p.muted } else { color },
                        true,
                    );
                }
                let min = if tabs {
                    40.0
                } else {
                    opts.font_size * 1.4 + pad * 2.0
                };
                (h + pad).max(min)
            };
            if !d.dry() {
                let height = measured(cx, d, opts, body);
                let bounds = rect_xywh(left, cursor, cell, height);
                if tabs {
                    let selected = index == active;
                    let bg = if selected { p.selected } else { p.surface1 };
                    let border = if selected { p.accent } else { p.border };
                    d.kit.bordered(cx, bounds, bg, 6.0, border, 1.0);
                    d.canvas.add_hit(
                        bounds,
                        HitTarget::MarkdownTab {
                            key: key.clone(),
                            index,
                        },
                    );
                } else if kind == Group::Columns {
                    d.kit
                        .rect(cx, rect_xywh(left, cursor, 2.0, height), p.border, 0.0);
                } else {
                    d.kit.bordered(cx, bounds, p.surface1, 6.0, p.border, 1.0);
                }
            }
            d.canvas.enter(Element::Div);
            row_h = row_h.max(body(cx, d, opts));
            d.canvas.leave();
        }
        cursor += row_h;
    }
    if tabs
        && let Some(panel) = panels.get(active)
        && !panel.blocks.is_empty()
    {
        let panel_key = format!("{key}:{active}");
        let mut child = scoped(opts, &panel_key);
        cursor += GAP;
        cursor += draw_blocks(cx, d, &mut child, &panel.blocks, x, cursor, w, color, false);
    }
    cursor - y
}

pub(super) fn file_hit(d: &mut Draw, bounds: Rect, path: &str) {
    if path.contains("://") || path.contains(char::is_whitespace) || path == "/dev/null" {
        return;
    }
    let href = Arc::<str>::from(path);
    d.canvas.add_hit(
        bounds,
        HitTarget::Link {
            text: href.clone(),
            href,
            kind: FileLinkSourceType::Markdown,
        },
    );
}

/// Project source byte classes onto the final visible wrapped rows, before
/// painting the find mark and glyphs. Do not split a multi-file code run.
pub(super) fn diff_rows(
    cx: &mut Cx2d,
    d: &mut Draw,
    diff: &Diff,
    laid: &LaidoutText,
    origin: DVec2,
    pane: Rect,
) {
    let p = d.look.palette;
    let visible = d.kit.viewport.map_or(0..laid.rows.len(), |v| {
        laid.visible_row_range(
            (v.pos.y - origin.y) as f32,
            (v.pos.y + v.size.y - origin.y) as f32,
        )
    });
    let Some(first) = laid.rows.get(visible.start) else {
        return;
    };
    let mut index = diff
        .lines
        .partition_point(|line| line.bytes.end <= first.text.start_in_parent());
    for row in &laid.rows[visible] {
        let start = row.text.start_in_parent();
        while diff
            .lines
            .get(index)
            .is_some_and(|line| line.bytes.end <= start)
        {
            index += 1;
        }
        let Some(line) = diff.lines.get(index) else {
            break;
        };
        if start < line.bytes.start {
            continue;
        }
        let tint = match line.kind {
            LineKind::Added => p.added,
            LineKind::Removed => p.removed,
            LineKind::Header => p.muted,
            LineKind::Hunk => p.accent_bright,
            LineKind::Note => p.extra_muted,
        };
        let top = origin.y + (row.origin_in_lpxs.y - row.ascender_in_lpxs) as f64;
        let height = (row.ascender_in_lpxs + row.descender_in_lpxs.abs()) as f64;
        let bounds = rect_xywh(pane.pos.x, top, pane.size.x, height);
        d.kit.rect(cx, bounds, with_alpha(tint, 0.13), 0.0);
        d.kit
            .rect(cx, rect_xywh(pane.pos.x, top, 3.0, height), tint, 0.0);
        if line.kind == LineKind::Header
            && let Some(path) = &diff.files[line.file]
        {
            file_hit(d, bounds, path);
        }
    }
}
