//! Android waits on messages and independent model and paint deadlines.
//! Only uncapped Choreographer rendering needs a one-shot vsync.
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

const BACKGROUND_BATCH: Duration = Duration::from_millis(250);
const MAX_MESSAGES: usize = 32;
const INPUT_BUDGET: Duration = Duration::from_millis(2);

// Never look ahead to decide whether to yield: the next item might be an
// editor acknowledgement, a pointer transition or an acquired native window.
pub(super) fn dispatch_batch<T>(messages: impl Iterator<Item = T>, mut handle: impl FnMut(T)) {
    let start = Instant::now();
    for message in messages.take(MAX_MESSAGES) {
        handle(message);
        if start.elapsed() >= INPUT_BUDGET {
            break;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Delivery {
    Ordered,
    Wake,
    Vsync,
    Suspend,
    RetireSurface,
}

// One native loop per process. Input stays FIFO; the render thread must also
// see a display tick or a pending teardown *behind* the current input slice.
pub(super) struct FrameInbox {
    wake_queued: AtomicBool,
    vsync: AtomicBool,
    suspending: AtomicUsize,
    retiring: AtomicUsize,
    surface: Mutex<()>,
}

impl FrameInbox {
    pub const fn new() -> Self {
        Self {
            wake_queued: AtomicBool::new(false),
            vsync: AtomicBool::new(false),
            suspending: AtomicUsize::new(0),
            retiring: AtomicUsize::new(0),
            surface: Mutex::new(()),
        }
    }

    // Publish before sending. Wake and Vsync share a single channel marker;
    // the tick itself is latched independently of that marker's FIFO position.
    pub fn enqueue(&self, delivery: Delivery) -> bool {
        match delivery {
            Delivery::Ordered => {}
            Delivery::Wake | Delivery::Vsync => {
                if delivery == Delivery::Vsync {
                    self.vsync.store(true, Ordering::Release);
                }
                return !self.wake_queued.swap(true, Ordering::AcqRel);
            }
            Delivery::Suspend => { self.suspending.fetch_add(1, Ordering::Release); }
            Delivery::RetireSurface => { self.retiring.fetch_add(1, Ordering::Release); }
        }
        true
    }

    pub fn received(&self, delivery: Delivery) {
        match delivery {
            Delivery::Ordered => {}
            Delivery::Wake | Delivery::Vsync => {
                // Acquire any tick coalesced into the marker after it was sent.
                self.wake_queued.swap(false, Ordering::AcqRel);
            }
            Delivery::Suspend => { self.suspending.fetch_sub(1, Ordering::AcqRel); }
            Delivery::RetireSurface => { self.retiring.fetch_sub(1, Ordering::AcqRel); }
        }
    }

    pub fn take_vsync(&self) -> bool {
        self.vsync.swap(false, Ordering::AcqRel)
    }

    pub fn can_paint(&self) -> bool {
        self.suspending.load(Ordering::Acquire) == 0 && self.retiring.load(Ordering::Acquire) == 0
    }

    // SurfaceHolder requires rendering to stop before surfaceDestroyed
    // returns. Join only in-flight window GL work, never wait on input or an
    // application callback while holding the UI thread.
    pub fn use_surface(&self) -> Option<MutexGuard<'_, ()>> {
        let guard = self.surface.lock().unwrap();
        (self.retiring.load(Ordering::Acquire) == 0).then_some(guard)
    }

    pub fn finish_surface_use(&self) {
        drop(self.surface.lock().unwrap());
    }
}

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
    fn a_tick_behind_input_is_serviced_once_without_skipping_ordered_events() {
        let inbox = FrameInbox::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let count = MAX_MESSAGES * 3;
        for id in 0..count {
            assert!(inbox.enqueue(Delivery::Ordered));
            tx.send(id).unwrap();
        }
        assert!(inbox.enqueue(Delivery::Wake));
        assert!(!inbox.enqueue(Delivery::Vsync));
        let mut delivered = Vec::new();
        dispatch_batch(rx.try_iter(), |id| delivered.push(id));
        assert!((1..=MAX_MESSAGES).contains(&delivered.len()));
        assert!(inbox.take_vsync());
        // The original wake is still in the queue when the next tick lands.
        assert!(!inbox.enqueue(Delivery::Vsync));
        delivered.extend(rx.try_iter());
        assert!(delivered.iter().copied().eq(0..count));
        inbox.received(Delivery::Wake);
        assert!(inbox.take_vsync());
        assert!(!inbox.take_vsync());
        assert!(inbox.enqueue(Delivery::Wake));
    }

    #[test]
    fn pending_surface_loss_fences_the_old_window_across_batch_boundaries() {
        let inbox = FrameInbox::new();
        assert!(inbox.enqueue(Delivery::Vsync));
        assert!(inbox.enqueue(Delivery::RetireSurface));
        assert!(inbox.enqueue(Delivery::RetireSurface));
        assert!(inbox.enqueue(Delivery::Suspend));
        inbox.received(Delivery::Vsync);
        assert!(inbox.take_vsync());
        assert!(!inbox.can_paint());
        inbox.received(Delivery::RetireSurface);
        assert!(inbox.use_surface().is_none());
        inbox.finish_surface_use();
        inbox.received(Delivery::RetireSurface);
        assert!(inbox.use_surface().is_some());
        assert!(!inbox.can_paint());
        inbox.received(Delivery::Suspend);
        assert!(inbox.can_paint());
    }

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
