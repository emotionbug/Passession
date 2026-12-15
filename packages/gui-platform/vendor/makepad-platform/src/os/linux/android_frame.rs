//! Android waits on messages and independent model and paint deadlines.
//! Only uncapped Choreographer rendering needs a one-shot vsync.
use std::time::{Duration, Instant};

const BACKGROUND_BATCH: Duration = Duration::from_millis(250);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Wait {
    Message,
    PostVsync,
    Timeout(Duration),
    Service,
    Frame,
}

#[derive(Default)]
pub(super) struct FrameClock {
    pub resumed: bool,
    posted: bool,
    last_turn: Option<Instant>,
    last_frame: Option<Instant>,
}

impl FrameClock {
    pub fn wait(
        &mut self,
        now: Instant,
        drawable: bool,
        frame_interval: Option<Duration>,
        frame_pending: bool,
        cap_delay: Option<Duration>,
        model_delay: Option<Duration>,
    ) -> Wait {
        let model_wait = |delay| match delay {
            None => Wait::Message,
            Some(Duration::ZERO) => Wait::Service,
            Some(delay) => Wait::Timeout(delay),
        };
        if !self.resumed || !drawable {
            let batch = self.remaining_since_turn(now, BACKGROUND_BATCH);
            return model_wait(model_delay.map(|delay| delay.max(batch)));
        }
        // Pause/resume may both precede delivery. Keep the slot reserved until
        // the one-shot callback actually arrives, even across surface changes.
        if self.posted || !frame_pending {
            return model_wait(model_delay);
        }
        // EGL already presents at swap interval 1. Use the cap deadline directly:
        // posting a Choreographer callback *at* 33 ms can cost a third 60 Hz tick.
        // Devices without Choreographer also respect their own refresh period.
        let display_delay = frame_interval.map(|period| {
            self.last_frame.map_or(Duration::ZERO, |last| {
                period.saturating_sub(now.duration_since(last))
            })
        });
        let Some(delay) = cap_delay.max(display_delay) else {
            self.posted = true;
            return Wait::PostVsync;
        };
        if delay.is_zero() {
            Wait::Frame
        } else {
            model_wait(Some(model_delay.map_or(delay, |model| model.min(delay))))
        }
    }

    fn remaining_since_turn(&self, now: Instant, period: Duration) -> Duration {
        self.last_turn.map_or(Duration::ZERO, |last| {
            period.saturating_sub(now.duration_since(last))
        })
    }

    // A repeating zero timer was previously serviced at most once per display
    // tick. Keep it from spinning without rate limiting real timer deadlines.
    pub fn zero_timer_delay(&self, now: Instant, frame_interval: Option<Duration>) -> Duration {
        self.remaining_since_turn(now, frame_interval.unwrap_or(Duration::from_nanos(16_666_667)))
    }

    pub fn reset_frame(&mut self) {
        self.last_frame = None;
    }

    pub fn framed(&mut self, now: Instant) {
        self.last_frame = Some(now);
    }

    pub fn vsync_arrived(&mut self) {
        self.posted = false;
    }

    pub fn serviced(&mut self, now: Instant) {
        self.last_turn = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_wait_is_interruptible_by_input_signals_and_timer_deadlines() {
        let now = Instant::now();
        let mut clock = FrameClock {
            resumed: true,
            ..Default::default()
        };
        let timer = Duration::from_millis(500);
        let due = now + timer;
        assert_eq!(clock.wait(now, true, None, false, None, None), Wait::Message);
        assert_eq!(clock.wait(now, true, None, false, None, Some(timer)), Wait::Timeout(timer));
        // A signal or timer must not wait for an outstanding callback, nor
        // release its slot (even if the cap changes while it is in flight).
        assert_eq!(clock.wait(now, true, None, true, None, Some(timer)), Wait::PostVsync);
        assert_eq!(clock.wait(now, true, None, true, None, Some(timer)), Wait::Timeout(timer));
        assert_eq!(clock.wait(now, true, None, false, None, Some(Duration::ZERO)), Wait::Service);
        assert_eq!(clock.wait(now, true, None, true, Some(Duration::ZERO), None), Wait::Message);
        clock.vsync_arrived();
        assert_eq!(clock.wait(due, true, None, false, None, Some(Duration::ZERO)), Wait::Service);
        assert_eq!(clock.wait(due, true, None, false, None, None), Wait::Message);
    }

    #[test]
    fn home_retires_the_last_tick_and_resume_starts_one_chain() {
        let now = Instant::now();
        let mut clock = FrameClock {
            resumed: true,
            ..Default::default()
        };
        assert_eq!(clock.wait(now, true, None, true, None, None), Wait::PostVsync);
        clock.resumed = false;
        clock.vsync_arrived();
        // Some devices keep the surface alive after Home.
        assert_eq!(clock.wait(now, true, None, true, None, None), Wait::Message);
        let later = now + Duration::from_secs(3600);
        assert_eq!(clock.wait(later, false, None, true, None, None), Wait::Message);
        clock.resumed = true;
        assert_eq!(clock.wait(later, false, None, true, None, None), Wait::Message);
        assert_eq!(clock.wait(later, true, None, true, None, None), Wait::PostVsync);
        clock.resumed = false;
        assert_eq!(clock.wait(later, false, None, true, None, None), Wait::Message);
        clock.resumed = true;
        clock.reset_frame();
        assert_eq!(clock.wait(later, true, None, true, None, None), Wait::Message);
        clock.vsync_arrived();
        assert_eq!(clock.wait(later, true, None, true, None, None), Wait::PostVsync);
    }

    #[test]
    fn paced_devices_sleep_at_home_but_keep_background_deadlines() {
        let now = Instant::now();
        let mut clock = FrameClock {
            resumed: true,
            ..Default::default()
        };
        let period = Some(Duration::from_millis(16));
        clock.serviced(now);
        let timer = Duration::from_secs(30);
        clock.framed(now);
        assert_eq!(clock.wait(now, true, period, false, None, None), Wait::Message);
        assert_eq!(clock.wait(now, true, period, false, None, Some(timer)), Wait::Timeout(timer));
        assert_eq!(clock.wait(now, true, period, true, None, None), Wait::Timeout(period.unwrap()));
        assert_eq!(clock.zero_timer_delay(now, period), period.unwrap());
        assert_eq!(clock.wait(now, false, period, true, None, None), Wait::Message);
        clock.resumed = false;
        assert_eq!(clock.wait(now, true, period, true, None, None), Wait::Message);
        assert_eq!(clock.wait(now, false, period, true, None, Some(timer)), Wait::Timeout(timer));
        assert_eq!(
            clock.wait(now, false, period, true, None, Some(Duration::ZERO)),
            Wait::Timeout(BACKGROUND_BATCH)
        );
        let later = now + timer;
        assert_eq!(clock.wait(later, false, period, true, None, Some(Duration::ZERO)), Wait::Service);
        clock.resumed = true;
        assert_eq!(clock.wait(later, true, period, true, None, None), Wait::Frame);
    }

    #[test]
    fn caps_use_direct_deadlines_without_a_followup_display_tick() {
        let start = Instant::now();
        let panel = Duration::from_secs_f64(1.0 / 60.0);
        for hz in [30, 10] {
            let period = Duration::from_secs_f64(1.0 / f64::from(hz));
            for display in [None, Some(panel)] {
                let mut clock = FrameClock { resumed: true, ..Default::default() };
                let mut now = start;
                for _ in 0..hz {
                    assert_eq!(clock.wait(now, true, display, true, Some(Duration::ZERO), None), Wait::Frame);
                    clock.framed(now);
                    assert_eq!(clock.wait(now, true, display, false, Some(period), None), Wait::Message);
                    let timer = Duration::from_millis(7);
                    assert_eq!(clock.wait(now, true, display, true, Some(period), Some(timer)), Wait::Timeout(timer));
                    let due = now + timer;
                    let remaining = Some(period - timer);
                    assert_eq!(clock.wait(due, true, display, true, remaining, Some(Duration::ZERO)), Wait::Service);
                    clock.serviced(due);
                    assert_eq!(clock.wait(due, true, display, true, remaining, None), Wait::Timeout(period - timer));
                    now += period;
                }
            }
        }
    }

    #[test]
    fn surface_recovery_releases_paced_draw_without_losing_timer_or_pending_callback() {
        let now = Instant::now();
        let mut clock = FrameClock { resumed: true, ..Default::default() };
        let panel = Some(Duration::from_millis(16));
        let due = Some(Duration::ZERO);
        clock.framed(now);
        assert_eq!(clock.wait(now, false, panel, true, due, None), Wait::Message);
        clock.reset_frame();
        assert_eq!(clock.wait(now, true, panel, true, due, None), Wait::Frame);
        assert_eq!(clock.wait(now, true, None, true, None, None), Wait::PostVsync);
        clock.reset_frame();
        assert_eq!(clock.wait(now, true, None, true, due, due), Wait::Service);
        assert_eq!(clock.wait(now, true, None, true, due, None), Wait::Message);
        clock.vsync_arrived();
        assert_eq!(clock.wait(now, true, None, true, due, None), Wait::Frame);
    }
}
