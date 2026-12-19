//! Full-window attachment preview. Only Apply replaces a draft image; closing the
//! overlay also drops its worker reply, so cancelled edits cannot arrive later.

use super::look::Look;
use super::panel::{ComposerPanel, OItem, Overlay};
use crate::common::paint::{Font, Painter, TextSpec, rect};
use crate::common::{UiContext, accessibility};
use crate::features::composer::blobs::{BlobJob, ImageContent, ImageIdentity};
use crate::features::composer::i18n::t;
use crate::features::composer::markup::{self, Mark};
use crate::features::composer::service;
use crate::features::git::paint::DrawSegment;
use crate::theme::fade;
use makepad_widgets::makepad_draw::event::DigitId;
use makepad_widgets::*;
use serde_json::Value;
use std::rc::Rc;
use std::sync::Arc;

const MAX_MARKS: usize = 128;
const MAX_POINTS: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MarkupAction {
    Cancel,
    Apply,
    Pen,
    Highlight,
    Undo,
    Clear,
    Original,
}

use MarkupAction::{Apply, Cancel, Clear, Highlight, Original, Pen, Undo};

impl MarkupAction {
    fn label(self) -> &'static str {
        match self {
            Cancel => "imageMarkup.cancel",
            Apply => "imageMarkup.apply",
            Pen => "imageMarkup.pen",
            Highlight => "imageMarkup.highlight",
            Undo => "imageMarkup.undo",
            Clear => "imageMarkup.clear",
            Original => "imageMarkup.original",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Cancel => "x",
            Apply => "check",
            Pen => "pencil",
            Highlight => "square",
            Undo => "undo-2",
            Clear => "trash-2",
            Original => "rotate-ccw",
        }
    }

    fn id(self, owner: WidgetUid) -> u64 {
        accessibility::id(("composer-markup", owner.0, self))
    }
}

pub struct Preview {
    draft: Rc<Value>,
    index: usize,
    identity: Option<Rc<ImageIdentity>>,
    original: Option<ImageIdentity>,
    restoring: bool,
    frame: Rect,
    tool: MarkupAction,
    focus: Option<MarkupAction>,
    marks: Arc<Vec<Mark>>,
    cleared: Option<Arc<Vec<Mark>>>,
    drag: Option<Drag>,
    pending: Option<ToUIReceiver<Result<Value, &'static str>>>,
    error: Option<&'static str>,
}

struct Drag {
    owner: DigitId,
    mark: Mark,
    available_points: usize,
}

impl std::fmt::Debug for Preview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Preview")
            .field("index", &self.index)
            .field("marks", &self.marks.len())
            .finish_non_exhaustive()
    }
}

impl Preview {
    pub(super) fn new(draft: Rc<Value>, index: usize, identity: Option<Rc<ImageIdentity>>) -> Self {
        let original = ImageContent::from_value(&draft["images"][index]["markupOriginal"])
            .map(ImageContent::identity);
        Self {
            draft,
            index,
            identity,
            original,
            restoring: false,
            frame: Rect::default(),
            tool: Pen,
            focus: None,
            marks: Arc::default(),
            cleared: None,
            drag: None,
            pending: None,
            error: None,
        }
    }

    fn image(&self) -> &Value {
        &self.draft["images"][self.index]
    }

    fn enabled(&self, action: MarkupAction) -> bool {
        if action == Cancel {
            return true;
        }
        if self.pending.is_some() {
            return false;
        }
        if action == Original {
            return self.original.is_some() && self.marks.is_empty();
        }
        if self.frame.size.x <= 0.0 || self.frame.size.y <= 0.0 {
            return false;
        }
        if self.restoring {
            return action == Apply;
        }
        match action {
            Pen | Highlight => true,
            Undo => !self.marks.is_empty() || self.cleared.is_some(),
            Clear | Apply => !self.marks.is_empty(),
            _ => false,
        }
    }

    fn undo(&mut self) {
        if self.marks.is_empty() {
            if let Some(cleared) = self.cleared.take() {
                self.marks = cleared;
            }
        } else {
            Arc::make_mut(&mut self.marks).pop();
        }
    }

    fn point(&self, pos: DVec2) -> DVec2 {
        let point = (pos - self.frame.pos) / self.frame.size;
        dvec2(point.x.clamp(0.0, 1.0), point.y.clamp(0.0, 1.0))
    }

    fn start(&mut self, digit: DigitId, pos: DVec2) {
        self.error = None;
        let used = self
            .marks
            .iter()
            .map(|mark| match mark {
                Mark::Stroke(points) => points.len(),
                Mark::Region { .. } => 2,
            })
            .sum::<usize>();
        let available_points = MAX_POINTS - used;
        if self.marks.len() >= MAX_MARKS || available_points < 2 {
            self.error = Some("imageMarkup.limit");
            return;
        }
        let start = self.point(pos);
        let mark = if self.tool == Highlight {
            Mark::Region { start, end: start }
        } else {
            Mark::Stroke(vec![start])
        };
        self.drag = Some(Drag {
            owner: digit,
            mark,
            available_points,
        });
    }

    fn extend(&mut self, digit: DigitId, pos: DVec2, finish: bool) {
        let point = self.point(pos);
        let Some(drag) = &mut self.drag else { return };
        if drag.owner != digit {
            return;
        }
        match &mut drag.mark {
            Mark::Stroke(points) => {
                let delta = (point - *points.last().unwrap()) * self.frame.size;
                if delta.x.abs().max(delta.y.abs()) >= 0.75 {
                    if points.len() == drag.available_points {
                        self.error = Some("imageMarkup.limit");
                    } else {
                        points.push(point);
                    }
                }
            }
            Mark::Region { start, end } => {
                *end = point;
                let size = markup::region(*start, *end, self.frame).size;
                if finish && size.x.min(size.y) < 2.0 {
                    self.cancel_drag();
                    return;
                }
            }
        }
        if finish && let Some(drag) = self.drag.take() {
            Arc::make_mut(&mut self.marks).push(drag.mark);
        }
    }

    pub(super) fn cancel_drag(&mut self) {
        self.drag = None;
    }

    fn save(&mut self) {
        let receiver = ToUIReceiver::with_signal(crate::common::wake::COMPOSER);
        let job = BlobJob::Markup {
            image: self.image().clone(),
            marks: Arc::clone(&self.marks),
            reply: receiver.sender(),
        };
        if service::with(|svc| svc.blobs.submit(job)) {
            self.pending = Some(receiver);
        } else {
            self.error = Some("imageMarkup.failed");
        }
    }
}

impl ComposerPanel {
    pub(super) fn poll_markup(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        if let Some(Overlay::Preview(preview)) = self.st.overlay.as_mut()
            && let Some(pending) = &preview.pending
            && let Ok(result) = pending.try_recv()
        {
            preview.pending = None;
            self.finish_markup(cx, ui, result);
        }
    }

    fn finish_markup(
        &mut self,
        cx: &mut Cx,
        ui: &mut UiContext,
        result: Result<Value, &'static str>,
    ) {
        let Some(Overlay::Preview(preview)) = self.st.overlay.as_mut() else {
            return;
        };
        let key = &self.st.ctl.as_ref().unwrap().key;
        let result = result.and_then(|image| {
            service::with(|svc| {
                if svc.is_sending(key)
                    || !svc
                        .drafts
                        .replace_preview_image(key, preview.index, preview.image(), image)
                {
                    return Err("imageMarkup.changed");
                }
                svc.after_mutation();
                Ok(())
            })
        });
        if let Err(error) = result {
            preview.error = Some(error);
            self.draw_bg.redraw(cx);
        } else {
            self.close_overlay(cx, ui);
        }
    }

    pub(super) fn markup_action(&mut self, cx: &mut Cx, ui: &mut UiContext, action: MarkupAction) {
        let Some(Overlay::Preview(preview)) = self.st.overlay.as_mut() else {
            return;
        };
        if !preview.enabled(action) || (preview.drag.is_some() && action != Cancel) {
            return;
        }
        preview.error = None;
        match action {
            Pen | Highlight => preview.tool = action,
            Undo => preview.undo(),
            Clear => preview.cleared = Some(std::mem::take(&mut preview.marks)),
            Original => {
                preview.restoring = !preview.restoring;
                preview.frame = Rect::default();
            }
            Apply if preview.restoring => {
                let original = preview.image()["markupOriginal"].clone();
                self.finish_markup(cx, ui, Ok(original));
            }
            Apply => preview.save(),
            Cancel => self.close_overlay(cx, ui),
        }
        self.draw_bg.redraw(cx);
    }

    pub(super) fn preview_event(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        ui: &mut UiContext,
        hit: &Hit,
    ) -> bool {
        let uid = self.widget_uid();
        let Some(Overlay::Preview(preview)) = self.st.overlay.as_mut() else {
            return false;
        };
        if matches!(event, Event::TouchUpdate(update) if update.cancelled)
            || matches!(event, Event::Scroll(_))
        {
            self.draw_bg.redraw(cx);
            return true;
        }
        let controls = [Cancel, Apply, Pen, Highlight, Undo, Clear, Original];
        let action = match event {
            Event::AccessibilityAction(e) if e.action == AccessibilityAction::Activate => {
                controls.into_iter().find(|action| action.id(uid) == e.id)
            }
            Event::KeyDown(key) if !key.is_repeat && preview.drag.is_none() => match key.key_code {
                KeyCode::KeyZ if key.modifiers.is_primary() => Some(Undo),
                KeyCode::KeyP if !key.modifiers.is_primary() => Some(Pen),
                KeyCode::KeyH if !key.modifiers.is_primary() => Some(Highlight),
                KeyCode::Space => preview.focus,
                KeyCode::ReturnKey | KeyCode::NumpadEnter => Some(preview.focus.unwrap_or(Apply)),
                KeyCode::Tab => {
                    let n = controls.len();
                    let backward = key.modifiers.shift;
                    let current = controls
                        .iter()
                        .position(|a| Some(*a) == preview.focus)
                        .unwrap_or(if backward { 0 } else { n - 1 });
                    preview.focus = (1..=n)
                        .map(|i| controls[(current + if backward { n - i } else { i }) % n])
                        .find(|&a| preview.enabled(a));
                    self.draw_bg.redraw(cx);
                    return true;
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(action) = action {
            self.markup_action(cx, ui, action);
            return true;
        }
        let drawing = preview.enabled(Pen);
        match hit {
            Hit::FingerDown(e) => {
                if preview.drag.is_some() || !e.is_primary_hit() {
                    return true;
                }
                preview.focus = None;
                if !drawing || !preview.frame.contains(e.abs) {
                    return false;
                }
                self.st.overlay_tap.cancel();
                preview.start(e.digit_id, e.abs);
            }
            Hit::FingerMove(e) if preview.drag.is_some() => {
                preview.extend(e.digit_id, e.abs, false)
            }
            Hit::FingerUp(e) if preview.drag.is_some() => preview.extend(e.digit_id, e.abs, true),
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                if drawing && preview.frame.contains(e.abs) {
                    cx.set_cursor(MouseCursor::Crosshair);
                } else if matches!(self.st.ohits.at(e.abs), Some(OItem::Markup(_))) {
                    cx.set_cursor(MouseCursor::Hand);
                }
                return false;
            }
            _ => return false,
        }
        self.draw_bg.redraw(cx);
        true
    }

    pub(super) fn draw_preview(&mut self, cx: &mut Cx2d, look: &Look, viewport: Rect) {
        let uid = self.widget_uid();
        let Some(Overlay::Preview(preview)) = self.st.overlay.as_mut() else {
            return;
        };
        let p = look.p;
        let full = Rect {
            pos: DVec2::default(),
            size: look.window,
        };
        self.painter.fill(cx, full, p.background, 0.0);
        self.overlay_bg.draw_abs(cx, full);
        self.st.ohits.push(full, OItem::Panel);
        let label = TextSpec::new(Font::Medium, look.small(), p.foreground);
        let line = self.painter.line_height(cx, label);
        let pad = if look.compact { 6.0 } else { 12.0 };
        let left = viewport.pos.x + pad;
        let top = viewport.pos.y + pad;
        let width = (viewport.size.x - 2.0 * pad).max(0.0);
        let height = (viewport.size.y - 2.0 * pad).max(0.0);
        let row_h = (line + 16.0).max(44.0).min(height * 0.4);
        let bottom = top + height - row_h;
        let edge = (width / 3.0).min(112.0);
        let mut message = if preview.pending.is_some() {
            "imageMarkup.saving"
        } else if preview.restoring {
            "imageMarkup.restore"
        } else {
            "imageMarkup.title"
        };
        let (image, identity) = if preview.restoring {
            (
                &preview.image()["markupOriginal"],
                preview.original.as_ref(),
            )
        } else {
            (preview.image(), preview.identity.as_deref())
        };
        let texture = service::with(|svc| svc.blobs.texture(image, identity, false));
        let error = preview
            .error
            .or_else(|| texture.is_err().then_some("imageMarkup.unavailable"));
        let error = error.map(t);
        let error_spec = TextSpec::new(Font::Medium, look.small(), p.danger);
        let status_h = error.as_ref().map_or(0.0, |text| {
            let h = self
                .painter
                .paragraph_height(cx, width.max(1.0), error_spec, text);
            (h + 8.0).min((height - 2.0 * row_h).max(0.0))
        });
        let body = rect(
            left,
            top + row_h + pad,
            width,
            (height - 2.0 * (row_h + pad) - status_h).max(0.0),
        );
        let frame = match texture {
            Ok(Some((texture, size))) if body.size.y > 0.0 && width > 0.0 => {
                self.draw_image.paint(cx, body, &texture, size, 0.0, true)
            }
            Ok(None) => {
                let center = body.pos + body.size * 0.5;
                self.painter.spinner(
                    cx,
                    rect(center.x - 12.0, center.y - 12.0, 24.0, 24.0),
                    p.muted,
                    [2.0, 0.7],
                );
                Rect::default()
            }
            _ => Rect::default(),
        };
        if frame != preview.frame {
            preview.cancel_drag();
            preview.frame = frame;
        }
        let has_marks = !preview.marks.is_empty() || preview.drag.is_some();
        if frame.size.x > 0.0 && !preview.restoring && has_marks {
            draw_marks(cx, &mut self.painter, &mut self.draw_mark, preview);
        }
        self.painter.new_layer(cx);
        let hover = match &self.st.ohover {
            Some(OItem::Markup(action)) => Some(*action),
            _ => None,
        };
        if preview.pending.is_none()
            && !preview.restoring
            && let Some(active) = hover.or(preview.focus)
        {
            message = active.label();
        }
        let title = rect(left + edge, top, width - 2.0 * edge, row_h);
        self.painter.text_in(cx, title, label, &t(message), 0.5);
        if let Some(text) = error
            && status_h > 0.0
            && width > 0.0
        {
            let bounds = rect(left, bottom - status_h, width, status_h);
            cx.begin_turtle(
                Walk::abs_rect(bounds),
                Layout::flow_down().with_clip(true, true),
            );
            self.painter
                .paragraph(cx, bounds.pos, width, error_spec, &text);
            cx.end_turtle();
            if cx.accessibility_enabled() {
                accessibility::record_rect(
                    cx,
                    AccessibilityNode {
                        id: accessibility::id(("composer-markup-error", uid.0)),
                        parent: None,
                        role: AccessibilityRole::Text,
                        label: &text,
                        bounds,
                        state: AccessibilityState::default(),
                        actions: AccessibilityActions::NONE,
                    },
                );
            }
        }
        let tools = [Pen, Highlight, Undo, Clear, Original];
        let count = if preview.original.is_some() { 5 } else { 4 };
        let slot = (width / count as f64).min(126.0);
        let start = left + (width - slot * count as f64) * 0.5;
        let toolbar = tools[..count]
            .iter()
            .enumerate()
            .map(|(i, &action)| (action, rect(start + slot * i as f64, bottom, slot, row_h)));
        let header = [
            (Cancel, rect(left, top, edge, row_h)),
            (Apply, rect(left + width - edge, top, edge, row_h)),
        ];
        for (action, bounds) in header.into_iter().chain(toolbar) {
            let enabled = preview.enabled(action);
            let selected = (action == preview.tool && !preview.restoring)
                || (action == Original && preview.restoring);
            let focused = preview.focus == Some(action) && enabled;
            let primary = action == Apply && enabled;
            let fill = if primary {
                p.primary
            } else if selected {
                fade(p.accent, 0.18)
            } else if enabled && hover == Some(action) {
                p.surface2
            } else {
                p.surface1
            };
            let fg = if primary {
                p.on_primary
            } else if enabled {
                p.foreground
            } else {
                fade(p.muted, 0.55)
            };
            let border = if focused {
                p.foreground
            } else if selected {
                p.accent
            } else {
                p.border
            };
            let r = rect(
                bounds.pos.x + 2.0,
                bounds.pos.y,
                (bounds.size.x - 4.0).max(0.0),
                row_h,
            );
            self.painter
                .outline(cx, r, fill, border, if focused { 2.0 } else { 1.0 }, 10.0);
            let text = t(action.label());
            let spec = TextSpec::new(Font::Medium, look.small(), fg);
            let text_width = self.painter.measure(cx, spec, &text).x;
            let icon = look.glyph();
            if text_width + icon + 20.0 <= r.size.x && line <= row_h {
                let x = r.pos.x + (r.size.x - text_width - icon - 6.0) * 0.5;
                self.painter
                    .icon(cx, rect(x, r.pos.y, icon, row_h), action.icon(), icon, fg);
                self.painter.text_in(
                    cx,
                    rect(x + icon + 6.0, r.pos.y, text_width + 1.0, row_h),
                    spec,
                    &text,
                    0.0,
                );
            } else if text_width + 8.0 <= r.size.x && line <= row_h {
                self.painter.text_in(cx, r, spec, &text, 0.5);
            } else {
                self.painter
                    .icon(cx, r, action.icon(), icon.min(row_h).min(r.size.x), fg);
            }
            if enabled {
                self.st.ohits.push(bounds, OItem::Markup(action));
            }
            if cx.accessibility_enabled() {
                accessibility::record_rect(
                    cx,
                    AccessibilityNode {
                        id: action.id(uid),
                        parent: None,
                        role: AccessibilityRole::Button,
                        label: &text,
                        bounds,
                        state: AccessibilityState {
                            enabled,
                            selected,
                            focused,
                            ..AccessibilityState::default()
                        },
                        actions: accessibility::activate_if(enabled),
                    },
                );
            }
        }
    }
}

fn color([r, g, b, a]: [u8; 4]) -> Vec4 {
    vec4(
        r as f32 / 255.0,
        g as f32 / 255.0,
        b as f32 / 255.0,
        a as f32 / 255.0,
    )
}

fn draw_marks(cx: &mut Cx2d, painter: &mut Painter, segment: &mut DrawSegment, preview: &Preview) {
    let frame = preview.frame;
    let width = markup::width(frame.size);
    let active = preview.drag.as_ref().map(|drag| &drag.mark);
    let mut previous = None;
    cx.begin_turtle(
        Walk::abs_rect(frame),
        Layout::flow_down().with_clip(true, true),
    );
    for mark in preview.marks.iter().chain(active) {
        // Makepad batches a primitive across intervening draws unless the group changes.
        let pen = matches!(mark, Mark::Stroke(_));
        if previous != Some(pen) {
            segment.draw_vars.set_draw_call_group(painter.new_layer(cx));
            previous = Some(pen);
        }
        match mark {
            Mark::Stroke(points) => {
                segment.color = color(markup::INK);
                segment.width = width as f32;
                Mark::segments(points, frame, |a, b| {
                    let margin = width * 0.5 + 1.0;
                    let bounds = rect(
                        a.x.min(b.x) - margin,
                        a.y.min(b.y) - margin,
                        (a.x - b.x).abs() + 2.0 * margin,
                        (a.y - b.y).abs() + 2.0 * margin,
                    );
                    segment.a = (a - bounds.pos).into_vec2();
                    segment.b = (b - bounds.pos).into_vec2();
                    segment.draw_abs(cx, bounds);
                });
            }
            Mark::Region { start, end } => {
                let r = markup::region(*start, *end, frame);
                if r.size.x > 0.0 && r.size.y > 0.0 {
                    painter.outline(
                        cx,
                        r,
                        color(markup::HIGHLIGHT),
                        color(markup::BORDER),
                        width,
                        0.0,
                    );
                }
            }
        }
    }
    cx.end_turtle();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_gesture_is_clamped_to_the_fitted_image_and_undo_restores_clear() {
        let mut preview = Preview::new(Rc::new(serde_json::json!({"images":[{}]})), 0, None);
        preview.frame = rect(20.0, 100.0, 200.0, 100.0);
        let digit = DigitId::default();
        preview.start(digit, dvec2(120.0, 150.0));
        preview.extend(digit, dvec2(222.0, 90.0), true);
        let Mark::Stroke(points) = &preview.marks[0] else {
            panic!()
        };
        assert_eq!(points, &[dvec2(0.5, 0.5), dvec2(1.0, 0.0)]);
        preview.tool = Highlight;
        preview.start(digit, dvec2(130.0, 120.0));
        preview.cancel_drag();
        preview.extend(digit, dvec2(210.0, 180.0), true);
        preview.cleared = Some(std::mem::take(&mut preview.marks));
        assert!(!preview.enabled(Apply));
        preview.undo();
        assert!(preview.enabled(Apply));
        preview.undo();
        assert!(!preview.enabled(Apply));
    }
}
