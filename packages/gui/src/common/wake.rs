//! Background work shares the native event-loop wake, not its recipients.
//! A channel names a mailbox. A view-specific wake uses the same stable
//! window/root pair as its timers, even if that tab has since become hidden.
use makepad_widgets::{TimerOwner, UiSignal};
use std::cell::RefCell;

pub(crate) const CORE: UiSignal = UiSignal::application(0);
pub(crate) const TIMELINE_IMAGES: UiSignal = UiSignal::application(1);
pub(crate) const HIGHLIGHT: UiSignal = UiSignal::application(2);
pub(crate) const DIAGRAMS: UiSignal = UiSignal::application(3);
pub(crate) const DRAFT: UiSignal = UiSignal::application(4);
pub(crate) const FILES: UiSignal = UiSignal::application(5);
pub(crate) const COMPOSER: UiSignal = UiSignal::application(6);
pub(crate) const ROOTS: UiSignal = UiSignal::application(7);
pub(crate) const CHAT: UiSignal = UiSignal::application(8);
pub(crate) const EDITOR: UiSignal = UiSignal::application(9);
#[cfg(target_arch = "wasm32")]
pub(crate) const BROWSER_JOBS: UiSignal = UiSignal::application(10);

thread_local! {
    static PENDING: RefCell<Vec<TimerOwner>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn notify(owner: Option<TimerOwner>) {
    let Some(owner) = owner.filter(|owner| owner.target != 0) else {
        UiSignal::BROADCAST.raise();
        return;
    };
    PENDING.with_borrow_mut(|pending| {
        if !pending.contains(&owner) {
            pending.push(owner);
            if pending.len() == 1 {
                ROOTS.raise();
            }
        }
    });
}

/// Swap before dispatch. A callback may queue the very same owner again.
pub(crate) fn take_roots(roots: &mut Vec<TimerOwner>) {
    PENDING.with_borrow_mut(|pending| std::mem::swap(pending, roots));
}
