use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd},
    sync::LazyLock,
};

use rustix::event::{eventfd, EventfdFlags};

pub(crate) struct UiWake(File);

// Both Linux event loops use the same process-global descriptor so
// a worker posting during shutdown can never write to a closed/reused descriptor.
static UI_WAKE: LazyLock<UiWake> = LazyLock::new(UiWake::new);

pub(crate) fn ui_wake() -> &'static UiWake {
    &UI_WAKE
}

pub(crate) fn wake_ui() {
    ui_wake().notify();
}

impl AsFd for UiWake {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl UiWake {
    fn new() -> Self {
        let fd = eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)
            .expect("creating Linux UI wake eventfd");
        Self(fd.into())
    }

    pub(crate) fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    fn notify(&self) {
        loop {
            match (&self.0).write(&1u64.to_ne_bytes()) {
                Ok(8) => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                // A saturated counter is already readable; no wake can be lost.
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                result => panic!("posting Linux UI wake: {result:?}"),
            }
        }
    }

    pub(crate) fn drain(&self) -> bool {
        let mut counter = [0; 8];
        loop {
            match (&self.0).read(&mut counter) {
                // One eventfd read consumes every coalesced post, not the flags or
                // channel contents. Posts after this read remain readable.
                Ok(8) => return true,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return false,
                result => panic!("draining Linux UI wake: {result:?}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{os::linux::select_timer::SelectTimers, thread::SignalToUI};
    use std::os::unix::net::UnixStream;

    #[test]
    fn ui_wake_coalesces_posts_and_rearms_after_drain() {
        let wake = UiWake::new();
        assert!(!wake.drain());
        for _ in 0..1000 {
            wake.notify();
        }
        assert!(wake.drain());
        assert!(!wake.drain());
        wake.notify();
        assert!(wake.drain());
        assert!(!wake.drain());
    }

    #[test]
    fn background_signals_and_actions_wake_select_without_x_events() {
        let wake = ui_wake();
        wake.drain();
        SignalToUI::check_and_clear_ui_signal();
        SignalToUI::check_and_clear_action_signal();
        let (x_connection, _peer) = UnixStream::pair().unwrap();
        let signal = SignalToUI::new();
        for action in [false, true] {
            let posted_signal = signal.clone();
            let poster = std::thread::spawn(move || {
                if action {
                    SignalToUI::set_action_signal();
                } else {
                    posted_signal.set();
                }
            });
            // A deadline prevents a broken wake from hanging the test suite.
            let mut timers = SelectTimers::new();
            timers.start_timer(1, 1.0, false);
            timers.select(&[x_connection.as_raw_fd(), wake.fd()]);
            assert!(wake.drain());
            poster.join().unwrap();
            if action {
                assert!(SignalToUI::check_and_clear_action_signal());
            } else {
                assert!(SignalToUI::check_and_clear_ui_signal());
                assert!(signal.check_and_clear());
            }
            assert!(!wake.drain());
        }
    }

    #[test]
    fn timer_deadline_wakes_select_without_a_signal() {
        let wake = UiWake::new();
        let mut timers = SelectTimers::new();
        timers.start_timer(7, 0.001, false);
        timers.select(&[wake.fd()]);
        let mut fired = Vec::new();
        timers.update_timers(&mut fired);
        assert_eq!(fired, vec![7]);
        assert!(!wake.drain());
    }
}
