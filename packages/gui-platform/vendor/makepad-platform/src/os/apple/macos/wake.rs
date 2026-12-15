use std::sync::atomic::{AtomicU8, Ordering};

const ACTIVE: u8 = 1;
pub(super) const UI: u8 = 2;
pub(super) const RENDER: u8 = 4;
pub(super) const DISPLAY: u8 = 8;
pub(super) const RESUME: u8 = 16;

/// One main-queue callback for all outstanding producers. A post before launch
/// records work without starting AppKit (including in the stdin host).
pub(super) struct WakeGate(AtomicU8);

impl WakeGate {
    pub(super) const fn new() -> Self { Self(AtomicU8::new(0)) }

    /// Launch always schedules the first drain, including startup platform ops.
    pub(super) fn start(&self) {
        self.0.fetch_or(ACTIVE | UI, Ordering::AcqRel);
    }

    pub(super) fn stop(&self) {
        self.0.store(0, Ordering::Release);
    }

    pub(super) fn request(&self, work: u8) -> bool {
        self.0.fetch_or(work, Ordering::AcqRel) == ACTIVE
    }

    /// Re-arm before reading signal flags or channels, not after handling them.
    pub(super) fn take(&self) -> u8 {
        let pending = self.0.fetch_and(ACTIVE, Ordering::AcqRel);
        if pending & ACTIVE == 0 { 0 } else { pending & !ACTIVE }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_preserves_early_work_and_coalesces_across_producers() {
        let gate = WakeGate::new();
        assert!(!gate.request(RESUME));
        gate.start();
        assert!(!gate.request(RENDER));
        assert_eq!(gate.take(), UI | RESUME | RENDER);
        assert_eq!(gate.take(), 0);
    }

    #[test]
    fn worker_can_rearm_during_drain_but_not_after_teardown() {
        let gate = WakeGate::new();
        gate.start();
        assert_eq!(gate.take(), UI);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                assert!(gate.request(UI));
                assert!(!gate.request(DISPLAY));
            });
        });
        assert_eq!(gate.take(), UI | DISPLAY);
        assert!(gate.request(RENDER));
        gate.stop();
        assert!(!gate.request(UI));
        assert_eq!(gate.take(), 0);
    }
}
