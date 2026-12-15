//! Android's render thread owns the single outstanding vsync request. Hidden
//! windows have no display clock; only model work can give them a deadline.
use std::time::{Duration, Instant};

const BACKGROUND_BATCH: Duration = Duration::from_millis(250);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Wait {
    Message,
    PostVsync,
    Timeout(Duration),
}

#[derive(Default)]
pub(super) struct FrameClock {
    pub resumed: bool,
    posted: bool,
    last_turn: Option<Instant>,
}

impl FrameClock {
    pub fn wait(
        &mut self,
        now: Instant,
        drawable: bool,
        frame_interval: Option<Duration>,
        model_delay: impl FnOnce() -> Option<Duration>,
    ) -> Wait {
        let remaining = |period: Duration| match self.last_turn {
            Some(last) => period.saturating_sub(now.duration_since(last)),
            None => Duration::ZERO,
        };
        if !self.resumed || !drawable {
            return match model_delay() {
                Some(delay) => Wait::Timeout(delay.max(remaining(BACKGROUND_BATCH))),
                None => Wait::Message,
            };
        }
        if let Some(interval) = frame_interval {
            return Wait::Timeout(remaining(interval));
        }
        // Pause/resume may both precede delivery. Keep the slot reserved until
        // the one-shot callback actually arrives, even across surface changes.
        if std::mem::replace(&mut self.posted, true) {
            Wait::Message
        } else {
            Wait::PostVsync
        }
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
    fn home_retires_the_last_tick_and_resume_starts_one_chain() {
        let now = Instant::now();
        let mut clock = FrameClock {
            resumed: true,
            ..Default::default()
        };
        assert_eq!(clock.wait(now, true, None, || None), Wait::PostVsync);
        clock.resumed = false;
        clock.vsync_arrived();
        // Some devices keep the surface alive after Home.
        assert_eq!(clock.wait(now, true, None, || None), Wait::Message);
        let later = now + Duration::from_secs(3600);
        assert_eq!(clock.wait(later, false, None, || None), Wait::Message);
        clock.resumed = true;
        assert_eq!(clock.wait(later, false, None, || None), Wait::Message);
        assert_eq!(clock.wait(later, true, None, || None), Wait::PostVsync);
        clock.resumed = false;
        assert_eq!(clock.wait(later, false, None, || None), Wait::Message);
        clock.resumed = true;
        assert_eq!(clock.wait(later, true, None, || None), Wait::Message);
        clock.vsync_arrived();
        assert_eq!(clock.wait(later, true, None, || None), Wait::PostVsync);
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
        assert_eq!(
            clock.wait(now, true, period, || None),
            Wait::Timeout(period.unwrap())
        );
        assert_eq!(clock.wait(now, false, period, || None), Wait::Message);
        clock.resumed = false;
        assert_eq!(clock.wait(now, true, period, || None), Wait::Message);
        let timer = Duration::from_secs(30);
        assert_eq!(
            clock.wait(now, false, period, || Some(timer)),
            Wait::Timeout(timer)
        );
        assert_eq!(
            clock.wait(now, false, period, || Some(Duration::ZERO)),
            Wait::Timeout(BACKGROUND_BATCH)
        );
        let later = now + timer;
        assert_eq!(
            clock.wait(later, false, period, || Some(Duration::ZERO)),
            Wait::Timeout(Duration::ZERO)
        );
        clock.resumed = true;
        assert_eq!(
            clock.wait(later, true, period, || None),
            Wait::Timeout(Duration::ZERO)
        );
    }
}
