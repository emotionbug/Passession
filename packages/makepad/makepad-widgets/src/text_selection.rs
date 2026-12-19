//! Selection gestures in source order. Owners retain text, hit testing, scrolling
//! and the resulting range; no layout or document is retained across frames.
use crate::makepad_draw::{event::TextDragMotion, Cx, DVec2, Event, Rect, TextHandleEndpoint, TextInteraction};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextSelectionUnit {
    Character,
    Word,
    Paragraph,
}

impl TextSelectionUnit {
    pub fn from_taps(count: u32) -> Self {
        match count {
            0 | 1 => Self::Character,
            2 => Self::Word,
            _ => Self::Paragraph,
        }
    }

    /// UTF-8 caret offset. A paragraph includes its terminator; an empty
    /// final line has no word and must retain its insertion point.
    pub fn span(self, text: &str, offset: usize) -> (usize, usize) {
        if self == Self::Character {
            return (offset, offset);
        }
        let start = text[..offset].rfind('\n').map_or(0, |n| n + 1);
        let end = text[offset..]
            .find('\n')
            .map_or(text.len(), |n| offset + n + 1);
        if self == Self::Paragraph {
            return (start, end);
        }
        let line = text[start..end].trim_end_matches(['\r', '\n']);
        let pos = (offset - start).min(line.len().saturating_sub(1));
        line.split_word_bound_indices()
            .find(|(index, word)| index + word.len() > pos)
            .map_or((offset, offset), |(index, word)| {
                (start + index, start + index + word.len())
            })
    }
}

#[derive(Debug)]
struct Drag<P> {
    seed: (P, P),
    unit: TextSelectionUnit,
    motion: TextDragMotion,
    transfer: Option<P>,
}

/// P can be a byte index, a (block, byte) pair, or any ordered source position.
#[derive(Debug)]
pub struct TextSelectionController<P = usize> {
    drag: Option<Drag<P>>,
}

impl<P> Default for TextSelectionController<P> {
    fn default() -> Self {
        Self { drag: None }
    }
}

impl<P: Copy + Ord> TextSelectionController<P> {
    /// Start only after the owner accepts the gesture. In particular, a touch
    /// down is still a possible pan and must not move the caret or steal focus.
    pub fn begin(&mut self, abs: DVec2, touch: bool, unit: TextSelectionUnit, initial: (P, P)) {
        self.drag = Some(Drag {
            seed: initial,
            unit,
            motion: TextDragMotion::new(abs, touch),
            transfer: None,
        });
    }

    pub fn is_active(&self) -> bool {
        self.drag.is_some()
    }

    pub fn is_touch(&self) -> bool {
        self.drag
            .as_ref()
            .is_some_and(|drag| drag.motion.is_touch())
    }

    pub fn unit(&self) -> TextSelectionUnit {
        self.drag
            .as_ref()
            .map_or(TextSelectionUnit::Character, |drag| drag.unit)
    }

    /// Return (anchor, head), not a sorted range. A reversal changes which
    /// edge of the *initial* word/paragraph is fixed, never the seed itself.
    pub fn extend(
        &self,
        hit: P,
        bounds: impl FnOnce(TextSelectionUnit) -> (P, P),
    ) -> Option<(P, P)> {
        let drag = self.drag.as_ref()?;
        let (a, b) = drag.seed;
        Some(if drag.unit == TextSelectionUnit::Character {
            (a, hit)
        } else if hit < a {
            (b, bounds(drag.unit).0.min(a))
        } else if hit < b {
            (a, b)
        } else {
            (a, bounds(drag.unit).1.max(b))
        })
    }

    pub fn pointer(&mut self, cx: &mut Cx, abs: DVec2, viewport: Rect) -> Option<DVec2> {
        let drag = self.drag.as_mut()?;
        let motion = &mut drag.motion;
        if drag.transfer.is_some() && motion.within_drag_threshold(abs) {
            return None;
        }
        if !motion.update(abs) {
            return None;
        }
        motion.schedule(cx, viewport);
        Some(Self::point(cx, motion, viewport))
    }

    fn point(cx: &mut Cx, motion: &TextDragMotion, viewport: Rect) -> DVec2 {
        let point = motion.clipped_point(viewport);
        if motion.is_touch() {
            cx.text_selection_magnifier(Some((point, viewport)));
        }
        point
    }

    /// Apply the signed scroll delta to the owner's viewport, then hit-test
    /// the point again against the new content. Stop when the owner hits a bound.
    pub fn frame(&mut self, cx: &mut Cx, event: &Event, viewport: Rect) -> Option<(DVec2, DVec2)> {
        let motion = &mut self.drag.as_mut()?.motion;
        if matches!(
            event,
            Event::Pause | Event::Background | Event::Shutdown | Event::AppLostFocus
        ) || matches!(event, Event::TouchUpdate(update) if motion.is_touch() && update.cancelled)
        {
            self.finish(cx);
            return None;
        }
        let delta = motion.frame(cx, event, viewport)?;
        Some((Self::point(cx, motion, viewport), delta))
    }

    pub fn stop_scroll(&mut self) {
        if let Some(drag) = &mut self.drag {
            drag.motion.stop_scroll();
        }
    }

    pub fn finish(&mut self, cx: &mut Cx) {
        if let Some(drag) = self.drag.take() {
            if drag.motion.is_touch() && drag.motion.moved() {
                cx.text_selection_magnifier(None);
            }
        }
    }

    /// Discard source positions when replacing a detached model without a Cx.
    pub fn reset(&mut self) {
        self.drag = None;
    }

    pub fn handle_range(current: (P, P), endpoint: TextHandleEndpoint, hit: P) -> (P, P) {
        Self::move_handle(current, endpoint, hit, TextInteraction::is_mobile())
    }

    fn move_handle(current: (P, P), endpoint: TextHandleEndpoint, hit: P, mobile: bool) -> (P, P) {
        let (a, b) = current;
        let next = match endpoint {
            TextHandleEndpoint::Caret => return (hit, hit),
            TextHandleEndpoint::Anchor => (hit, b),
            TextHandleEndpoint::Cursor => (a, hit),
        };
        // Mobile range knobs stop at their last valid position. On desktop
        // the grabbed endpoint keeps its identity even through crossing.
        if mobile && a != b && a.cmp(&b) != next.0.cmp(&next.1) {
            current
        } else {
            next
        }
    }
}

/// One contiguous source edit lets each editor use its own undo stack.
#[derive(Debug, PartialEq, Eq)]
pub enum TextDrop {
    Caret(usize),
    Keep,
    Edit { start: usize, end: usize, text: String, selected: (usize, usize) },
}

impl TextSelectionController<usize> {
    /// Defer collapsing a selection until the press becomes a click or a drag.
    pub fn begin_move(&mut self, abs: DVec2, selected: (usize, usize), hit: usize) -> bool {
        let (a, b) = selected;
        let seed = (a.min(b), a.max(b));
        if TextInteraction::is_mobile() || !(seed.0..seed.1).contains(&hit) {
            return false;
        }
        self.drag = Some(Drag {
            seed,
            unit: TextSelectionUnit::Character,
            motion: TextDragMotion::new(abs, false),
            transfer: Some(hit),
        });
        true
    }

    pub fn is_moving_text(&self) -> bool {
        self.drag.as_ref().is_some_and(|drag| drag.transfer.is_some())
    }

    pub fn update_drop(&mut self, hit: usize) {
        if let Some(drag) = self.drag.as_mut().filter(|d| d.transfer.is_some() && d.motion.moved()) {
            drag.transfer = Some(hit);
        }
    }

    pub fn drop_at(&self) -> Option<usize> {
        let drag = self.drag.as_ref()?;
        let target = drag.transfer?;
        (drag.motion.moved() && !(drag.seed.0..=drag.seed.1).contains(&target)).then_some(target)
    }

    pub fn drop_text(&mut self, cx: &mut Cx, text: &str, copy: bool) -> Option<TextDrop> {
        let drag = self.drag.as_ref()?;
        let hit = drag.transfer?;
        let (a, b) = drag.seed;
        let moved = drag.motion.moved();
        self.finish(cx);
        if !moved { return Some(TextDrop::Caret(hit)); }
        if (a..=b).contains(&hit) { return Some(TextDrop::Keep); }
        let (start, end, selected, replacement) = if copy {
            (hit, hit, hit, text[a..b].to_owned())
        } else if hit < a {
            let mut replacement = String::with_capacity(b - hit);
            replacement.push_str(&text[a..b]);
            replacement.push_str(&text[hit..a]);
            (hit, b, hit, replacement)
        } else {
            let mut replacement = String::with_capacity(hit - a);
            replacement.push_str(&text[b..hit]);
            replacement.push_str(&text[a..b]);
            (a, hit, hit - (b - a), replacement)
        };
        Some(TextDrop::Edit { start, end, text: replacement, selected: (selected, selected + (b - a)) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::makepad_draw::dvec2;
    use TextSelectionUnit::*;

    #[test]
    fn text_drag_deferred_click_reversal_and_copy_use_source_byte_offsets() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let view = Rect { pos: DVec2::default(), size: dvec2(300.0, 80.0) };
        let mut drop = |x: f64, hit, copy| {
            let mut drag = TextSelectionController::default();
            assert!(drag.begin_move(dvec2(100.0, 40.0), (7, 1), 4));
            if drag.pointer(&mut cx, dvec2(x, 40.0), view).is_some() {
                drag.update_drop(hit);
            }
            drag.drop_text(&mut cx, "x한글yz", copy).unwrap()
        };
        assert_eq!(drop(102.0, 9, false), TextDrop::Caret(4));
        assert_eq!(drop(117.0, 7, false), TextDrop::Keep);
        assert_eq!(drop(65.0, 0, false), TextDrop::Edit { start: 0, end: 7, text: "한글x".into(), selected: (0, 6) });
        assert_eq!(drop(140.0, 9, false), TextDrop::Edit { start: 1, end: 9, text: "yz한글".into(), selected: (3, 9) });
        assert_eq!(drop(140.0, 9, true), TextDrop::Edit { start: 9, end: 9, text: "한글".into(), selected: (9, 15) });
    }

    #[test]
    fn reversing_a_word_drag_keeps_both_edges_of_the_seed() {
        let text = "one 두글자 three";
        let mut drag = TextSelectionController::default();
        drag.begin(DVec2::default(), false, Word, Word.span(text, 4));
        for (hit, expected) in [(1, (13, 0)), (7, (4, 13)), (15, (4, 19)), (0, (13, 0))] {
            assert_eq!(
                drag.extend(hit, |unit| unit.span(text, hit)),
                Some(expected)
            );
        }
    }

    #[test]
    fn logical_lines_and_words_respect_breaks_and_graphemes() {
        let text = "e\u{301}\r\nsecond\n";
        assert_eq!(Word.span(text, 0), (0, 3));
        assert_eq!(Word.span(text, 3), (0, 3));
        assert_eq!(Word.span(text, 12), (12, 12));
        assert_eq!(Paragraph.span(text, 3), (0, 5));
        assert_eq!(Paragraph.span(text, 5), (5, 12));
        assert_eq!(Paragraph.span(text, 12), (12, 12));
        let mut drag = TextSelectionController::default();
        drag.begin(DVec2::default(), false, Paragraph, ((2, 0), (3, 0)));
        assert_eq!(
            drag.extend((1, 4), |_| ((1, 0), (2, 0))),
            Some(((3, 0), (1, 0)))
        );
        assert_eq!(
            drag.extend((4, 1), |_| ((4, 0), (5, 0))),
            Some(((2, 0), (5, 0)))
        );
    }

    #[test]
    fn mouse_shift_anchor_and_touch_slop_survive_reflow_until_cancel() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut drag = TextSelectionController::default();
        let view = Rect {
            pos: DVec2::default(),
            size: dvec2(150.0, 100.0),
        };
        let p = dvec2(60.0, 40.0);
        drag.begin(p, false, Character, (15, 6));
        assert_eq!(
            drag.pointer(&mut cx, dvec2(61.0, 41.0), view),
            Some(dvec2(61.0, 41.0))
        );
        assert_eq!(drag.extend(20, |_| unreachable!()), Some((15, 20)));
        drag.begin(p, true, Word, (5, 8));
        assert_eq!(drag.pointer(&mut cx, dvec2(61.0, 41.0), view), None);
        assert_eq!(
            drag.pointer(&mut cx, dvec2(74.0, 42.0), view),
            Some(dvec2(74.0, 40.0))
        );
        assert_eq!(
            drag.pointer(&mut cx, dvec2(90.0, 58.0), view),
            Some(dvec2(90.0, 55.0))
        );
        drag.frame(&mut cx, &Event::AppLostFocus, view);
        assert_eq!(drag.extend(12, |_| unreachable!()), None);
    }

    #[test]
    fn handles_keep_identity_and_android_ranges_cannot_collapse() {
        use TextHandleEndpoint::*;
        let moved = TextSelectionController::move_handle;
        assert_eq!(moved((3, 7), Anchor, 9, false), (9, 7));
        assert_eq!(moved((3, 7), Anchor, 9, true), (3, 7));
        assert_eq!(moved((7, 3), Cursor, 7, true), (7, 3));
        assert_eq!(moved((7, 3), Cursor, 5, true), (7, 5));
        assert_eq!(moved((7, 7), Caret, 2, true), (2, 2));
    }
}
