//! The image transform and pointer captures live only as long as the open viewer.

use super::canvas::{Canvas, HitTarget};
use makepad_widgets::event::TAP_COUNT_DISTANCE;
use makepad_widgets::*;

pub(super) struct View {
    viewport: Rect,
    fitted: DVec2,
    pub(super) scale: f64,
    pub(super) offset: DVec2,
    second: Area,
    fingers: [Option<DVec2>; 2],
    dragging: bool,
    last_tap: Option<(f64, DVec2)>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            viewport: Rect::default(),
            fitted: DVec2::default(),
            scale: 1.0,
            offset: DVec2::default(),
            second: Area::Empty,
            fingers: [None; 2],
            dragging: false,
            last_tap: None,
        }
    }
}

#[derive(Default)]
pub(super) struct Motion {
    pub(super) consumed: bool,
    pub(super) changed: bool,
}

impl View {
    pub(super) fn layout(&mut self, cx: &mut Cx2d, viewport: Rect, w: f64, h: f64) -> Rect {
        let fit_w = (viewport.size.x - 32.0).clamp(0.0, 960.0);
        let fit_h = (viewport.size.y - 32.0).clamp(0.0, 640.0);
        let ratio = (fit_w / w.max(1.0)).min(fit_h / h.max(1.0));
        self.viewport = viewport;
        self.fitted = dvec2(w, h) * ratio;
        self.clamp_offset();
        // Makepad captures one digit per area. Keep the second capture across
        // repaints so either finger can continue to pan after the other lifts.
        cx.add_aligned_rect_area(&mut self.second, viewport);
        let size = self.fitted * self.scale;
        Rect {
            pos: viewport.center() + self.offset - size * 0.5,
            size,
        }
    }

    fn clamp_offset(&mut self) {
        let edge = (self.fitted * self.scale - self.viewport.size) * 0.5;
        let x = edge.x.max(0.0);
        let y = edge.y.max(0.0);
        self.offset.x = self.offset.x.clamp(-x, x);
        self.offset.y = self.offset.y.clamp(-y, y);
    }

    /// Keep the pixel under the previous midpoint under the new one, including
    /// when the scale limit stops further magnification but the fingers pan.
    fn transform(&mut self, from: DVec2, to: DVec2, factor: f64) {
        let scale = (self.scale * factor).clamp(1.0, 8.0);
        let center = self.viewport.center();
        self.offset = to - center - (from - center - self.offset) * (scale / self.scale);
        self.scale = scale;
        self.clamp_offset();
    }

    pub(super) fn zoom(&mut self, factor: f64, at: Option<DVec2>) {
        let point = at.unwrap_or_else(|| self.viewport.center());
        self.transform(point, point, factor);
        self.last_tap = None;
    }

    pub(super) fn reset(&mut self) {
        self.scale = 1.0;
        self.offset = DVec2::default();
        self.cancel_input();
    }

    pub(super) fn cancel_input(&mut self) {
        self.fingers = [None; 2];
        self.dragging = false;
        self.last_tap = None;
    }

    pub(super) fn tap(&mut self, abs: DVec2, time: f64) {
        // Count completed taps on this image only, never the thumbnail press
        // that opened it or a finger that just finished a pinch.
        if self.last_tap.is_some_and(|(then, point)| {
            (0.0..=0.35).contains(&(time - then)) && (abs - point).length() <= 24.0
        }) {
            if self.scale > 1.0 {
                self.reset();
            } else {
                self.zoom(2.0, Some(abs));
            }
        } else {
            self.last_tap = Some((time, abs));
        }
    }

    pub(super) fn gesture(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        primary: &Hit,
        canvas: &Canvas,
    ) -> Motion {
        let surface = |abs| {
            self.viewport.contains(abs)
                && canvas.hit_at(abs - canvas.origin).is_none_or(
                    |hit| matches!(hit, HitTarget::Chrome(id) if id == "lightbox:image"),
                )
        };
        let before = self.fingers;
        let second = if matches!(event, Event::TouchUpdate(_))
            && (before[0].is_some()
                || before[1].is_some()
                || matches!(primary, Hit::FingerDown(e) if surface(e.abs)))
        {
            event.hits_with_test(cx, self.second, |abs, _, _| surface(abs))
        } else {
            Hit::Nothing
        };
        for (point, hit) in self.fingers.iter_mut().zip([primary, &second]) {
            match hit {
                Hit::FingerDown(e) if e.device.is_primary_hit() && surface(e.abs) => {
                    *point = Some(e.abs);
                }
                Hit::FingerMove(e) if point.is_some() => {
                    self.dragging |= e.move_distance() >= TAP_COUNT_DISTANCE;
                    *point = Some(e.abs);
                }
                Hit::FingerUp(e) => {
                    *point = None;
                    if !e.was_tap() {
                        self.last_tap = None;
                    }
                }
                Hit::FingerDown(_) | Hit::FingerLongPress(_) => self.last_tap = None,
                _ => {}
            }
        }
        self.dragging |= matches!(self.fingers, [Some(_), Some(_)]);
        if !self.dragging {
            return Motion::default();
        }
        self.last_tap = None;
        let previous = (self.scale, self.offset);
        // Apply both updates together. Adding or removing a finger changes the
        // reference points, not the image transform.
        match (before, self.fingers) {
            ([Some(a), Some(b)], [Some(c), Some(d)]) => {
                let factor = (d - c).length().max(1.0) / (b - a).length().max(1.0);
                self.transform((a + b) * 0.5, (c + d) * 0.5, factor);
            }
            ([Some(a), None], [Some(b), None]) | ([None, Some(a)], [None, Some(b)]) => {
                self.offset += b - a;
                self.clamp_offset();
            }
            _ => {}
        }
        self.dragging = self.fingers != [None; 2];
        Motion {
            consumed: true,
            changed: previous != (self.scale, self.offset),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_keeps_the_tapped_pixel_in_place_and_clamps_at_the_image_edges() {
        let mut view = View {
            viewport: Rect {
                pos: dvec2(10.0, 80.0),
                size: dvec2(360.0, 580.0),
            },
            fitted: dvec2(328.0, 400.0),
            ..Default::default()
        };
        let focus = view.viewport.center() + dvec2(40.0, 60.0);
        view.tap(focus, 1.0);
        view.tap(focus, 2.0);
        assert_eq!(view.scale, 1.0);
        view.tap(focus, 2.2);
        assert_eq!(view.offset, dvec2(-40.0, -60.0));
        view.zoom(10.0, None);
        assert_eq!(view.scale, 8.0);
        view.transform(focus, dvec2(-4000.0, 4000.0), 2.0);
        assert_eq!(view.offset, dvec2(-1132.0, 1310.0));
        view.zoom(0.01, None);
        assert_eq!((view.scale, view.offset), (1.0, DVec2::default()));
    }
}
