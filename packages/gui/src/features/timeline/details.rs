//! ToolCallDetailsContent painter (tool_call_details.dart): full-bleed shell /
//! sub-agent / diff blocks, bordered scroll areas for read/write/search/fetch,
//! plain text sections, PSESS MCP Prompt/Details/Result sections, input/output
//! JSON groups, the error section and the loading skeleton. Inline details are
//! capped (400; 200 in overview groups and permission cards) and scroll inside
//! the cap; long lines never wrap and scroll sideways.

use super::canvas::*;
use super::highlight;
use super::i18n::t;
use super::images::{self, ImageState, ImageUri};
use super::markdown::view::code_spans;
use super::paint::Draw;
use super::rows::RowContext;
use super::scrollbar;
use super::tools::{DetailBlock, DiffKind, EvalImageError, ReadMedia, eval_image};
use makepad_widgets::*;
use serde_json::Value;
use std::rc::Rc;

fn code_height(d: &Draw) -> f64 {
    d.look.typo.system_size(18.0) / d.look.code()
}

/// A clipped, scrollable viewport over content of `content` size drawn by
/// `paint(cx, d, origin)`, with draggable bars and side fades to `bg`. Returns
/// the viewport height. Content that scrolls sideways keeps at least the bar's
/// height below its last line.
#[allow(clippy::too_many_arguments)]
fn scrolled(
    cx: &mut Cx2d,
    d: &mut Draw,
    key: &str,
    x: f64,
    y: f64,
    w: f64,
    content: DVec2,
    mut pad: Padding,
    max_h: Option<f64>,
    bg: Option<Vec4>,
    paint: impl FnOnce(&mut Cx2d, &mut Draw, DVec2),
) -> f64 {
    let inner_w = (w - pad.left - pad.right).max(1.0);
    let max_x = (content.x - inner_w).max(0.0);
    if max_x > 0.0 {
        pad.bottom = pad.bottom.max(scrollbar::BAR);
    }
    let full_h = content.y + pad.top + pad.bottom;
    let h = max_h.map(|m| full_h.min(m)).unwrap_or(full_h);
    let max_y = (full_h - h).max(0.0);
    let kx = format!("{key}:x");
    let ky = format!("{key}:y");
    d.state.extent_x.insert(kx.clone(), max_x);
    d.state.extent_y.insert(ky.clone(), max_y);
    let sx = d
        .state
        .scroll_x
        .get(&kx)
        .copied()
        .unwrap_or(0.0)
        .clamp(0.0, max_x);
    let sy = d
        .state
        .scroll_y
        .get(&ky)
        .copied()
        .unwrap_or(0.0)
        .clamp(0.0, max_y);
    let view = rect_xywh(x, y, w, h);
    // Enclosing regions register before their content: the deepest one wins.
    if max_x > 0.0 {
        d.canvas.add_hit(view, HitTarget::ScrollX(kx.clone()));
    }
    if max_y > 0.0 {
        d.canvas.add_hit(view, HitTarget::ScrollY(ky.clone()));
    }
    cx.begin_turtle(
        Walk {
            abs_pos: Some(view.pos),
            margin: Margin::default(),
            width: Size::Fixed(w),
            height: Size::Fixed(h.max(1.0)),
        },
        Layout::default(),
    );
    d.canvas.push_clip(view);
    paint(cx, d, dvec2(x + pad.left - sx, y + pad.top - sy));
    d.canvas.pop_clip();
    cx.end_turtle();
    scrollbar::draw(
        cx,
        d,
        view,
        bg,
        Some(scrollbar::Axis {
            key: &kx,
            offset: sx,
            max: max_x,
        }),
        Some(scrollbar::Axis {
            key: &ky,
            offset: sy,
            max: max_y,
        }),
    );
    h
}

fn mono(
    cx: &mut Cx2d,
    d: &mut Draw,
    text: &str,
    color: Vec4,
) -> Rc<makepad_widgets::makepad_draw::text::layouter::LaidoutText> {
    let size = d.look.code();
    let spans = [RichSpan {
        len: text.len(),
        font: Font::Mono,
        size_px: size,
        color,
    }];
    d.kit.layout_rich(cx, text, &spans, None, code_height(d))
}

fn pad(l: f64, t: f64, r: f64, b: f64) -> Padding {
    Padding {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}

/// The occurrence must stay the same from the thumbnail to the lightbox.
/// A sheet is its own paint owner, not the chat area behind it.
#[derive(Clone, Copy)]
pub struct ImageContext<'a> {
    pub ctx: &'a RowContext,
    pub row: &'a str,
    pub entry: &'a Rc<Value>,
}

impl ImageContext<'_> {
    pub(super) fn read(
        self,
        cx: &mut Cx2d,
        d: &mut Draw,
        media: ReadMedia<'_>,
        bounds: Rect,
        expanded: bool,
    ) -> f64 {
        if let Some(path) = media.path {
            let call = self.entry["item"]["callId"].as_str().unwrap_or(self.row);
            let source = ImageUri::read(
                path,
                format!("read:{}\0{:?}\0{call}", self.ctx.agent_id, self.ctx.epoch),
            );
            let height = self.preview(cx, d, Ok(source), bounds, true);
            if height > 0.0 {
                return height;
            }
        }
        // A missing file can still have captured pixels. Never materialize
        // them (or their inline data URI) when the original is available.
        if media.images.is_empty() {
            return if expanded {
                unavailable(cx, d, bounds)
            } else {
                0.0
            };
        }
        let mut height = 0.0;
        for part in media.images {
            if height > 0.0 {
                height += 8.0;
            }
            let mut rect = bounds;
            rect.pos.y += height;
            height += self.preview(cx, d, eval_image(self.entry, part), rect, false);
        }
        height
    }

    pub(super) fn preview(
        self,
        cx: &mut Cx2d,
        d: &mut Draw,
        source: Result<ImageUri, EvalImageError>,
        bounds: Rect,
        read_file: bool,
    ) -> f64 {
        let source = match source {
            Ok(source) => source,
            Err(EvalImageError::Unavailable) => return unavailable(cx, d, bounds),
            Err(EvalImageError::TooLarge) => {
                return image_error(cx, d, bounds, &crate::features::files::images::too_large());
            }
        };
        let clipped = || {
            let outside = |clip: Rect| {
                let visible = bounds.clip((clip.pos, clip.pos + clip.size));
                visible.size.x <= 0.0 || visible.size.y <= 0.0
            };
            d.canvas.viewport.is_some_and(outside)
                || d.canvas
                    .clip_stack
                    .last()
                    .is_some_and(|clip| outside(clip.translate(d.canvas.origin)))
        };
        let state = if read_file && (d.dry() || clipped()) {
            images::cached_read(&self.ctx.host_id, self.ctx.cwd.as_deref(), &source)
        } else {
            images::fitted_image(
                cx,
                Some(&self.ctx.core),
                &self.ctx.host_id,
                self.ctx.cwd.as_deref(),
                &source,
                self.row,
                d.owner,
                bounds.size.x,
            )
        };
        let p = d.look.palette;
        match state {
            ImageState::Ready {
                texture,
                width,
                height,
                ..
            } => {
                let ratio = width as f64 / height.max(1) as f64;
                let h = bounds.size.y.min(bounds.size.x / ratio);
                let r = rect_xywh(bounds.pos.x, bounds.pos.y, h * ratio, h);
                d.kit.texture(cx, r, &texture, 6.0);
                if !d.dry() {
                    d.canvas.add_hit(r, HitTarget::Image { key: source });
                }
                h
            }
            ImageState::Loading => {
                d.kit.rect(cx, bounds, p.surface2, 6.0);
                bounds.size.y
            }
            _ if read_file => 0.0, // The row still opens the file.
            ImageState::Error(error) => image_error(cx, d, bounds, &error),
            ImageState::Failed => unavailable(cx, d, bounds),
        }
    }
}

/// Paint over the current stream or sheet, without enlarging the tile's
/// hit area or moving the row under a still pointer.
pub(super) struct ReadPeek {
    source: ImageUri,
    anchor: Rect,
}

impl ReadPeek {
    pub(super) fn hovered(canvas: &Canvas, hover: Option<&str>) -> Option<Self> {
        let id = hover.filter(|id| id.starts_with("read:"))?;
        canvas.hits.iter().find_map(|(rect, target)| {
            let HitTarget::Image { key } = target else {
                return None;
            };
            (key.read_id() == Some(id)).then(|| Self {
                source: key.clone(),
                anchor: rect.translate(canvas.origin),
            })
        })
    }

    pub(super) fn draw(self, cx: &mut Cx2d, kit: &mut ChatKit, ctx: &RowContext, view: Rect) {
        let anchor = self.anchor.clip((view.pos, view.pos + view.size));
        if anchor.size.x <= 0.0 || anchor.size.y <= 0.0 {
            return;
        }
        let above = anchor.pos.y - view.pos.y;
        let below = view.pos.y + view.size.y - anchor.pos.y - anchor.size.y;
        let width = (view.size.x - 32.0).min(480.0);
        let height = (above.max(below) - 52.0).min(320.0);
        if width < 64.0 || height < 64.0 {
            return;
        }
        let ImageState::Ready {
            texture,
            width: w,
            height: h,
            ..
        } = images::fitted_image(
            cx,
            Some(&ctx.core),
            &ctx.host_id,
            ctx.cwd.as_deref(),
            &self.source,
            "",
            None,
            width,
        )
        else {
            return;
        };
        let ratio = (width / w as f64).min(height / h as f64);
        let size = dvec2(w as f64 * ratio, h as f64 * ratio);
        let card = dvec2((size.x + 16.0).max(160.0).min(width + 16.0), size.y + 40.0);
        let x =
            (anchor.center().x - card.x * 0.5).clamp(view.pos.x, view.pos.x + view.size.x - card.x);
        let y = if above >= below {
            anchor.pos.y - card.y - 8.0
        } else {
            anchor.pos.y + anchor.size.y + 8.0
        };
        let p = ctx.look.palette;
        kit.begin_layer(cx);
        kit.rect_full(
            cx,
            Rect {
                pos: dvec2(x, y),
                size: card,
            },
            p.surface2,
            vec4(8.0, 8.0, 8.0, 8.0),
            p.border,
            1.0,
        );
        let image = Rect {
            pos: dvec2(x + (card.x - size.x) * 0.5, y + 8.0),
            size,
        };
        kit.texture(cx, image, &texture, 4.0);
        let label = kit.layout_clamped(
            cx,
            Font::Regular,
            ctx.look.ui(12.0),
            1.3,
            &self.source,
            card.x - 16.0,
            1,
        );
        kit.draw_laidout(
            cx,
            Font::Regular,
            p.foreground,
            dvec2(x + 8.0, y + size.y + 12.0),
            &label,
        );
    }
}

fn unavailable(cx: &mut Cx2d, d: &mut Draw, bounds: Rect) -> f64 {
    image_error(cx, d, bounds, &t("message.attachments.imageUnavailable"))
}

fn image_error(cx: &mut Cx2d, d: &mut Draw, bounds: Rect, text: &str) -> f64 {
    let size = d.kit.label(
        cx,
        Font::Italic,
        d.look.ui(13.0),
        1.4,
        d.look.palette.muted,
        bounds.pos,
        text,
        Some(bounds.size.x),
    );
    size.y
}

/// Draws the detail blocks; returns the height. `fill` stretches the first
/// shell/edit/write/read/sub_agent block to the sheet height.
#[allow(clippy::too_many_arguments)]
pub fn draw_details(
    cx: &mut Cx2d,
    d: &mut Draw,
    images: Option<ImageContext<'_>>,
    blocks: &[DetailBlock<'_>],
    full_bleed: bool,
    skeleton: bool,
    key: &str,
    x: f64,
    y: f64,
    w: f64,
    max_h: Option<f64>,
    fill: Option<f64>,
) -> f64 {
    let p = d.look.palette;
    if blocks.is_empty() {
        if skeleton {
            // _LoadingSkeleton: three 12px surface3 pills (100/72/48%), 8 apart.
            let mut cy = y + 12.0;
            for factor in [1.0, 0.72, 0.48] {
                d.kit.rect(
                    cx,
                    rect_xywh(x + 12.0, cy, (w - 24.0) * factor, 12.0),
                    p.surface3,
                    6.0,
                );
                cy += 20.0;
            }
            return cy - 8.0 + 12.0 - y;
        }
        let size = d.look.ui(14.0);
        let empty = t("toolCallDetails.empty");
        let laid = d
            .kit
            .layout(cx, Font::Italic, size, 1.4, &empty, Some(w), 0.0);
        d.kit
            .draw_laidout(cx, Font::Italic, p.muted, dvec2(x, y), &laid);
        return laidout_size(&laid).y;
    }
    let gap = if full_bleed { 8.0 } else { 16.0 };
    let mut cy = y;
    for (index, block) in blocks.iter().enumerate() {
        if index > 0 {
            cy += gap;
        }
        let block_key = format!("{key}:{index}");
        let min_h = if index == 0 { fill } else { None };
        cy += draw_block(cx, d, images, block, &block_key, x, cy, w, max_h, min_h);
    }
    cy - y
}

#[allow(clippy::too_many_arguments)]
fn draw_block(
    cx: &mut Cx2d,
    d: &mut Draw,
    images: Option<ImageContext<'_>>,
    block: &DetailBlock<'_>,
    key: &str,
    x: f64,
    y: f64,
    w: f64,
    max_h: Option<f64>,
    min_h: Option<f64>,
) -> f64 {
    let p = d.look.palette;
    let base = d.look.ui(14.0);
    match block {
        DetailBlock::ReadMedia(media) => {
            let rect = rect_xywh(x + 12.0, y, (w - 24.0).max(1.0), 320.0);
            match images {
                Some(images) => images.read(cx, d, *media, rect, true),
                None => unavailable(cx, d, rect),
            }
        }
        DetailBlock::Image(part) => {
            let rect = rect_xywh(x + 12.0, y, (w - 24.0).max(1.0), 320.0);
            match images {
                Some(images) => images.preview(cx, d, eval_image(images.entry, part), rect, false),
                None => unavailable(cx, d, rect),
            }
        }
        DetailBlock::Shell { command, output } => {
            let text = if output.is_empty() {
                format!("$ {command}")
            } else {
                format!("$ {command}\n\n{output}")
            };
            let size = d.look.code();
            let spans = [
                RichSpan {
                    len: 2,
                    font: Font::Mono,
                    size_px: size,
                    color: p.muted,
                },
                RichSpan {
                    len: text.len() - 2,
                    font: Font::Mono,
                    size_px: size,
                    color: p.foreground,
                },
            ];
            let laid = d.kit.layout_rich(cx, &text, &spans, None, code_height(d));
            let content = laidout_size(&laid);
            let h_full = content.y + 36.0;
            let h = max_h
                .map(|m| h_full.min(m))
                .unwrap_or(h_full)
                .max(min_h.unwrap_or(0.0));
            d.kit.rect(cx, rect_xywh(x, y, w, h), p.surface1, 0.0);
            scrolled(
                cx,
                d,
                key,
                x,
                y,
                w,
                content,
                pad(12.0, 12.0, 28.0, 24.0),
                Some(h),
                Some(p.surface1),
                |cx, d, origin| {
                    d.kit.draw_rich(cx, origin, &laid);
                    d.canvas.add_run(laid.clone(), origin, Some('\n'));
                },
            )
            .max(h)
        }
        DetailBlock::SubAgentLog {
            session,
            actions,
            log,
            fallback,
        } => {
            let size = d.look.code();
            let lh = d.look.typo.system_size(18.0);
            let body = if log.is_empty() && actions.is_empty() {
                fallback
            } else {
                log
            };
            let mut text = String::new();
            let mut spans = Vec::new();
            let mut push = |len, color| {
                spans.push(RichSpan {
                    len,
                    font: Font::Mono,
                    size_px: size,
                    color,
                });
            };
            if let Some(session) = session {
                text.push_str("session ");
                text.push_str(session);
                push(text.len(), p.muted);
            }
            for (tool, summary) in actions {
                if !text.is_empty() {
                    text.push('\n');
                    push(1, p.foreground);
                }
                text.push_str(tool);
                push(tool.len(), p.muted);
                if let Some(summary) = summary {
                    text.push_str("  ");
                    text.push_str(summary);
                    push(2 + summary.len(), p.foreground);
                }
            }
            let text = if body.is_empty() {
                text.as_str()
            } else if text.is_empty() {
                push(body.len(), p.foreground);
                body.as_str()
            } else {
                text.push_str("\n\n");
                text.push_str(body);
                push(2 + body.len(), p.foreground);
                text.as_str()
            };
            let laid = d.kit.layout_rich(cx, text, &spans, None, lh / size);
            let content = laidout_size(&laid);
            let h_full = content.y + 36.0;
            let h = max_h
                .map(|m| h_full.min(m))
                .unwrap_or(h_full)
                .max(min_h.unwrap_or(0.0));
            d.kit.rect(cx, rect_xywh(x, y, w, h), p.surface1, 0.0);
            scrolled(
                cx,
                d,
                key,
                x,
                y,
                w,
                content,
                pad(12.0, 12.0, 28.0, 24.0),
                Some(h),
                Some(p.surface1),
                |cx, d, origin| {
                    d.kit.draw_rich(cx, origin, &laid);
                    d.canvas.add_run(laid.clone(), origin, Some('\n'));
                },
            )
            .max(h)
        }
        DetailBlock::Diff(lines) => {
            if lines.is_empty() {
                let empty = t("diffViewer.empty");
                let size = d.kit.measure(cx, Font::Regular, base, 1.4, &empty, None);
                d.kit.label(
                    cx,
                    Font::Regular,
                    base,
                    1.4,
                    p.muted,
                    dvec2(x + (w - size.x) * 0.5, y + 16.0),
                    &empty,
                    None,
                );
                return size.y + 32.0;
            }
            let laid: Vec<_> = lines
                .iter()
                .map(|(kind, content)| {
                    let color = if matches!(kind, DiffKind::Header | DiffKind::Context) {
                        p.muted
                    } else {
                        p.foreground
                    };
                    (
                        *kind,
                        mono(cx, d, if content.is_empty() { " " } else { content }, color),
                    )
                })
                .collect();
            let row_h = d.look.code() * 1.35 + 8.0;
            let width = laid
                .iter()
                .map(|(_, l)| laidout_size(l).x)
                .fold(0.0, f64::max);
            let content = dvec2(width, row_h * laid.len() as f64);
            let h_full = content.y + 36.0;
            let h = max_h
                .map(|m| h_full.min(m))
                .unwrap_or(h_full)
                .max(min_h.unwrap_or(0.0));
            d.kit.rect(cx, rect_xywh(x, y, w, h), p.surface1, 0.0);
            scrolled(
                cx,
                d,
                key,
                x,
                y,
                w,
                content,
                pad(12.0, 12.0, 28.0, 24.0),
                Some(h),
                Some(p.surface1),
                |cx, d, origin| {
                    let row_w = (w - 40.0).max(width);
                    for (i, (kind, line)) in laid.iter().enumerate() {
                        let ry = origin.y + row_h * i as f64;
                        let bg = match kind {
                            DiffKind::Add => Some(rgba(0x262ea043)),
                            DiffKind::Remove => Some(rgba(0x1af85149)),
                            _ => None,
                        };
                        if let Some(bg) = bg {
                            d.kit
                                .rect(cx, rect_xywh(origin.x, ry, row_w, row_h), bg, 0.0);
                        }
                        let pos = dvec2(origin.x, ry + 4.0);
                        d.kit.draw_rich(cx, pos, line);
                        d.canvas.add_run(line.clone(), pos, Some('\n'));
                    }
                },
            )
            .max(h)
        }
        DetailBlock::Source {
            content,
            path,
            start_line,
        } => {
            if !d.state.fence_highlights.contains_key(key) {
                d.state
                    .fence_highlights
                    .insert(key.to_owned(), Default::default());
            }
            let owner = d.result_owner(cx);
            let colors = highlight::file(
                d.state.fence_highlights.get_mut(key).unwrap(),
                owner,
                content,
                path,
                d.look.syntax.as_str(),
                d.look.dark(),
            );
            let spans = code_spans(content, colors.as_ref(), p.foreground, d.look.code());
            let laid = d.kit.layout_rich(cx, content, &spans, None, code_height(d));
            let mut gutter: Option<(Rc<_>, f64)> = None;
            if let Some(start) = start_line {
                let count = content.matches('\n').count() as i64 + 1;
                let last = start + count - 1;
                let digits = last.to_string().len().max(2);
                let numbers = (0..count)
                    .map(|i| format!("{:>digits$} ", start + i))
                    .collect::<Vec<_>>()
                    .join("\n");
                let g = mono(cx, d, &numbers, with_alpha(p.muted, 0.6));
                let gw = laidout_size(&g).x;
                gutter = Some((g, gw));
            }
            let gw = gutter.as_ref().map(|g| g.1).unwrap_or(0.0);
            let size = laidout_size(&laid);
            let content_size = dvec2(size.x + gw, size.y);
            let h_full = content_size.y + 24.0;
            let h = max_h
                .map(|m| h_full.min(m))
                .unwrap_or(h_full)
                .max(min_h.unwrap_or(0.0));
            d.kit
                .bordered(cx, rect_xywh(x, y, w, h), p.surface2, 4.0, p.border, 1.0);
            scrolled(
                cx,
                d,
                key,
                x,
                y,
                w,
                content_size,
                pad(12.0, 12.0, 12.0, 12.0),
                Some(h),
                Some(p.surface2),
                |cx, d, origin| {
                    if let Some((g, _)) = &gutter {
                        d.kit.draw_rich(cx, origin, g);
                    }
                    let pos = origin + dvec2(gw, 0.0);
                    d.kit.draw_rich(cx, pos, &laid);
                    d.canvas.add_run(laid.clone(), pos, Some('\n'));
                },
            )
            .max(h)
        }
        DetailBlock::Code(text) | DetailBlock::JsonBox(text) => {
            let laid = mono(cx, d, text, p.foreground);
            let size = laidout_size(&laid);
            let cap = if matches!(block, DetailBlock::JsonBox(_)) {
                None
            } else {
                max_h
            };
            let h_full = size.y + 24.0;
            let h = cap.map(|m| h_full.min(m)).unwrap_or(h_full);
            d.kit
                .bordered(cx, rect_xywh(x, y, w, h), p.surface2, 4.0, p.border, 1.0);
            scrolled(
                cx,
                d,
                key,
                x,
                y,
                w,
                size,
                pad(12.0, 12.0, 12.0, 12.0),
                Some(h),
                Some(p.surface2),
                |cx, d, origin| {
                    d.kit.draw_rich(cx, origin, &laid);
                    d.canvas.add_run(laid.clone(), origin, Some('\n'));
                },
            )
        }
        DetailBlock::BareCode(text) => {
            let laid = mono(cx, d, text, p.foreground);
            let size = laidout_size(&laid);
            scrolled(
                cx,
                d,
                key,
                x,
                y,
                w,
                size,
                pad(0.0, 0.0, 0.0, 0.0),
                None,
                None,
                |cx, d, origin| {
                    d.kit.draw_rich(cx, origin, &laid);
                    d.canvas.add_run(laid.clone(), origin, Some('\n'));
                },
            )
        }
        DetailBlock::PlainText(text) => {
            let laid = d.kit.layout(
                cx,
                Font::Regular,
                base,
                d.look.typo.system_size(22.0) / base,
                text,
                Some((w - 24.0).max(1.0)),
                0.0,
            );
            let size = laidout_size(&laid);
            let h_full = size.y + 24.0;
            let h = max_h.map(|m| h_full.min(m)).unwrap_or(h_full);
            d.kit
                .bordered(cx, rect_xywh(x, y, w, h), p.surface2, 4.0, p.border, 1.0);
            scrolled(
                cx,
                d,
                key,
                x,
                y,
                w,
                dvec2(0.0, size.y),
                pad(12.0, 12.0, 12.0, 12.0),
                Some(h),
                Some(p.surface2),
                |cx, d, origin| {
                    d.kit
                        .draw_laidout(cx, Font::Regular, p.foreground, origin, &laid);
                    d.canvas.add_run(laid.clone(), origin, Some('\n'));
                },
            )
        }
        DetailBlock::GroupHeader(title) => {
            let size = d.kit.label(
                cx,
                Font::Regular,
                base,
                1.4,
                p.muted,
                dvec2(x + 12.0, y + 8.0),
                title,
                Some((w - 24.0).max(1.0)),
            );
            let h = size.y + 16.0;
            d.kit
                .rect(cx, rect_xywh(x, y + h - 1.0, w, 1.0), p.border, 0.0);
            h
        }
        DetailBlock::Psess(section) => {
            // PsessDetailSection: 16 inset, 12 gap, bottom border; medium title,
            // content-size prose (1.5) or 120px muted labels beside values.
            let small = d.look.ui(12.0);
            let content = d.look.content();
            let line = (base * 1.5).round();
            let mut cy = y + 16.0;
            let title = d.kit.layout(
                cx,
                Font::Medium,
                base,
                1.4,
                &section.title,
                Some(w - 32.0),
                0.0,
            );
            d.kit
                .draw_laidout(cx, Font::Medium, p.foreground, dvec2(x + 16.0, cy), &title);
            cy += laidout_size(&title).y + 12.0;
            if let Some(text) = &section.text {
                let laid = d.kit.layout(
                    cx,
                    Font::Regular,
                    content,
                    (content * 1.5).round() / content,
                    text,
                    Some(w - 32.0),
                    0.0,
                );
                d.kit
                    .draw_laidout(cx, Font::Regular, p.foreground, dvec2(x + 16.0, cy), &laid);
                d.canvas
                    .add_run(laid.clone(), dvec2(x + 16.0, cy), Some('\n'));
                cy += laidout_size(&laid).y;
            } else {
                for (i, (label, value)) in section.fields.iter().enumerate() {
                    if i > 0 {
                        cy += 12.0;
                    }
                    let l = d.kit.layout(
                        cx,
                        Font::Regular,
                        small,
                        line / small,
                        label,
                        Some(120.0),
                        0.0,
                    );
                    d.kit
                        .draw_laidout(cx, Font::Regular, p.muted, dvec2(x + 16.0, cy), &l);
                    let v = d.kit.layout(
                        cx,
                        Font::Regular,
                        base,
                        line / base,
                        value,
                        Some((w - 32.0 - 136.0).max(1.0)),
                        0.0,
                    );
                    d.kit
                        .draw_laidout(cx, Font::Regular, p.foreground, dvec2(x + 152.0, cy), &v);
                    d.canvas
                        .add_run(v.clone(), dvec2(x + 152.0, cy), Some('\n'));
                    cy += laidout_size(&l).y.max(laidout_size(&v).y);
                }
            }
            cy += 16.0;
            d.kit
                .rect(cx, rect_xywh(x, cy - 1.0, w, 1.0), p.border, 0.0);
            cy - y
        }
        DetailBlock::Error(text) => {
            let label = t("toolCallDetails.error").to_uppercase();
            let size = d.kit.label(
                cx,
                Font::Semibold,
                d.look.ui(12.0),
                1.3,
                p.danger,
                dvec2(x, y),
                &label,
                None,
            );
            let by = y + size.y + 8.0;
            let laid = mono(cx, d, text, p.danger);
            let content = laidout_size(&laid);
            let h = content.y + 24.0;
            d.kit
                .bordered(cx, rect_xywh(x, by, w, h), p.surface2, 4.0, p.danger, 1.0);
            scrolled(
                cx,
                d,
                key,
                x,
                by,
                w,
                content,
                pad(12.0, 12.0, 12.0, 12.0),
                None,
                Some(p.surface2),
                |cx, d, origin| {
                    d.kit.draw_rich(cx, origin, &laid);
                    d.canvas.add_run(laid.clone(), origin, Some('\n'));
                },
            );
            size.y + 8.0 + h
        }
    }
}
