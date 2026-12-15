//! A deadline, not a timer: each backend waits on it only while it has paint work.
//! Input, model events and application timers do not consume a frame slot.
use std::time::{Duration, Instant};

use crate::Cx;

// Display clocks and timer resolution need not line up exactly with Instant.
const JITTER: Duration = Duration::from_millis(1);

#[derive(Default)]
pub(crate) struct FramePacer {
    hz: u32,
    interval: Option<Duration>,
    next: Option<Instant>,
}

impl FramePacer {
    pub(crate) fn hz(&self) -> u32 {
        self.hz
    }

    pub(crate) fn interval(&self) -> Option<Duration> {
        self.interval
    }

    pub(crate) fn reset(&mut self) {
        self.next = None;
    }

    pub(crate) fn delay(&self, now: Instant) -> Duration {
        let Some(next) = self.next else { return Duration::ZERO };
        let remaining = next.saturating_duration_since(now);
        if remaining <= JITTER { Duration::ZERO } else { remaining }
    }

    pub(crate) fn record(&mut self, now: Instant) {
        if let Some(interval) = self.interval {
            // Keep phase for refresh jitter, but never replay missed frames after a stall.
            let start = self.next.filter(|&t| {
                t.saturating_duration_since(now) <= JITTER && now.saturating_duration_since(t) <= JITTER
            }).unwrap_or(now);
            self.next = Some(start + interval);
        }
    }
}

impl Cx {
    /// Zero leaves pacing entirely to the display. Changing the cap admits the next frame immediately.
    pub fn set_max_frame_rate(&mut self, hz: u32) {
        if self.frame_pacer.hz() == hz {
            return;
        }
        self.frame_pacer.hz = hz;
        self.frame_pacer.interval = (hz != 0).then(|| Duration::from_secs_f64(1.0 / f64::from(hz)));
        self.frame_pacer.reset();
        self.redraw_all();
    }

    /// The shortest period for repeating visual work, independent of the system refresh rate.
    pub fn min_frame_interval(&self) -> Option<Duration> {
        self.frame_pacer.interval()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_ticks_do_not_multiply_work_or_lose_phase() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let start = Instant::now();
        for hz in [10, 30, 0] {
            for screen in [60, 90, 120] {
                cx.set_max_frame_rate(hz);
                cx.frame_pacer.reset();
                let mut frames = 0;
                for i in 0..screen {
                    let tick = start + Duration::from_secs_f64(f64::from(i) / f64::from(screen))
                        + Duration::from_micros(if i % 2 == 0 { 300 } else { 0 });
                    if cx.frame_pacer.delay(tick).is_zero() {
                        cx.frame_pacer.record(tick);
                        frames += 1;
                    }
                }
                assert_eq!(frames, if hz == 0 { screen } else { hz }, "{screen} Hz display");
            }
        }
    }

    #[test]
    fn changing_cap_releases_a_deferred_frame_but_reapplying_does_not() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let start = Instant::now();
        cx.set_max_frame_rate(10);
        cx.frame_pacer.record(start);
        cx.set_max_frame_rate(10);
        assert_eq!(cx.frame_pacer.delay(start + Duration::from_millis(40)), Duration::from_millis(60));
        cx.set_max_frame_rate(30);
        assert!(cx.frame_pacer.delay(start).is_zero());
        let resumed = start + Duration::from_secs(600);
        cx.frame_pacer.record(resumed);
        assert_eq!(cx.frame_pacer.delay(resumed), Duration::from_nanos(33_333_333));
        cx.set_max_frame_rate(0);
        cx.frame_pacer.record(resumed);
        assert!(cx.frame_pacer.delay(resumed).is_zero());
    }
}
