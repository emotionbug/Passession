//! Smooth 60 ms stream batches without replaying an animation queue.

use unicode_segmentation::GraphemeCursor;

const HORIZON_S: f64 = 0.1;
const FIRST_FRAME_S: f64 = 1.0 / 60.0;

/// Pull a cut back to the start of the extended grapheme cluster containing `index`.
pub fn clamp_to_safe_reveal_boundary(text: &str, index: usize) -> usize {
    if index == 0 {
        return 0;
    }
    if index >= text.len() {
        return text.len();
    }
    // Start at the requested cut, not at byte zero. GraphemeCursor requests
    // only the context needed for this boundary (including RI/ZWJ sequences).
    let mut cut = index;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut cursor = GraphemeCursor::new(cut, text.len(), true);
    if cursor
        .is_boundary(text, 0)
        .expect("complete grapheme context")
    {
        cut
    } else {
        cursor
            .prev_boundary(text, 0)
            .expect("complete grapheme context")
            .unwrap_or(0)
    }
}

fn trailing_regional_indicators(text: &str) -> usize {
    text.chars()
        .rev()
        .take_while(|c| ('\u{1F1E6}'..='\u{1F1FF}').contains(c))
        .count()
}

/// Holds back a trailing fragment that is certainly waiting on more input.
pub fn trim_incomplete_trailing_cluster(text: &str) -> &str {
    if let Some(last) = text.chars().last() {
        if last == '\u{200D}' {
            return &text[..text.len() - last.len_utf8()];
        }
        if trailing_regional_indicators(text) % 2 == 1 {
            return &text[..text.len() - last.len_utf8()];
        }
    }
    text
}

/// The peak belongs to one uninterrupted burst. Never slow down to animate
/// its last few bytes or let a new batch postpone an older one.
#[derive(Clone, Debug, Default)]
pub struct Reveal {
    revealed: usize,
    peak: usize,
    last_step: Option<f64>,
}

impl Reveal {
    pub fn new(text: &str) -> Self {
        Self {
            revealed: text.len(),
            ..Self::default()
        }
    }

    pub fn advance(&mut self, target: usize, paced: bool, now: f64) -> usize {
        let backlog = target.saturating_sub(self.revealed);
        if paced && backlog > 0 {
            self.peak = self.peak.max(backlog);
            let elapsed = self.last_step.map_or(FIRST_FRAME_S, |last| now - last);
            let step = (self.peak as f64 * elapsed / HORIZON_S).ceil() as usize;
            if step < backlog {
                self.revealed += step;
                self.last_step = Some(now);
                return self.revealed;
            }
        }
        self.revealed = target;
        self.peak = 0;
        self.last_step = None;
        target
    }

    pub fn visible<'a>(&self, text: &'a str, streaming: bool) -> &'a str {
        if self.revealed >= text.len() {
            return if streaming {
                trim_incomplete_trailing_cluster(text)
            } else {
                text
            };
        }
        &text[..clamp_to_safe_reveal_boundary(text, self.revealed)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_segmentation::UnicodeSegmentation;

    #[test]
    fn reveal_cuts_preserve_extended_clusters_at_every_byte() {
        for text in [
            "a\u{301}b",
            "👩🏽‍💻 family 👨‍👩‍👧‍👦",
            "🇦🇧🇨🇩🇪",
            "한글",
            "क्\u{200d}ष",
            "a\r\nb",
        ] {
            let boundaries: Vec<_> = text
                .grapheme_indices(true)
                .map(|(offset, _)| offset)
                .collect();
            for cut in 0..text.len() {
                let expected = boundaries
                    .iter()
                    .copied()
                    .take_while(|offset| *offset <= cut)
                    .last()
                    .unwrap_or(0);
                assert_eq!(
                    clamp_to_safe_reveal_boundary(text, cut),
                    expected,
                    "{text:?} at {cut}"
                );
            }
            assert_eq!(clamp_to_safe_reveal_boundary(text, text.len()), text.len());
        }
    }

    #[test]
    fn reveal_boundary_uses_current_text_after_appended_cluster_extension() {
        let prefix = "ordinary text ".repeat(4096);
        let first = format!("{prefix}👩");
        let mut reveal = Reveal::new(&first);
        let extended = format!("{first}🏽‍💻");
        reveal.advance(extended.len(), true, 0.0);
        assert_eq!(reveal.visible(&extended, true), prefix);
        reveal.advance(extended.len(), false, 0.0);
        assert_eq!(reveal.visible(&extended, false), extended);
    }

    #[test]
    fn bursts_drain_smoothly_within_a_tenth_of_a_second_at_different_frame_rates() {
        for fps in [30, 60, 120] {
            let mut reveal = Reveal::new("a");
            let mut shown = 1;
            for frame in 0..=fps / 10 {
                let now = frame as f64 / fps as f64;
                let next = reveal.advance(10_001, true, now);
                assert!(next > shown || next == 10_001);
                if frame == 0 {
                    assert!(next < 10_001);
                }
                assert_eq!(reveal.advance(10_001, true, now), next);
                shown = next;
            }
            assert_eq!(shown, 10_001);
        }
    }

    #[test]
    fn more_input_does_not_postpone_existing_output_or_speed_up_the_next_burst() {
        let mut reveal = Reveal::default();
        reveal.advance(10_000, true, 1.0);
        for frame in 1..=6 {
            reveal.advance(10_000 + frame * 10, true, 1.0 + frame as f64 / 60.0);
        }
        assert!(reveal.revealed >= 10_000);
        assert_eq!(reveal.advance(10_060, true, 1.4), 10_060);
        assert!(reveal.advance(10_120, true, 2.0) < 10_120);
        assert_eq!(reveal.advance(10_120, false, 2.0), 10_120);
    }

    #[test]
    fn stalled_frame_shows_the_latest_text_even_when_more_arrives() {
        let mut reveal = Reveal::new("a");
        assert!(reveal.advance(50_000, true, 10.0) < 50_000);
        assert_eq!(reveal.advance(90_000, true, 10.5), 90_000);
    }
}
