//! The extension cannot launch the containing app. Cold launches and every
//! activation check the group inbox. Darwin notifications also cover two apps
//! already visible side by side; the signal carries no content or file paths.

use crate::{
    apple::{Id, ns_string, rust_string},
    mobile::{MobileSignal, deliver},
    platform::Shared,
};
use objc2::{class, msg_send, rc::autoreleasepool, runtime::Bool};
use std::{ffi::c_void, path::PathBuf, sync::Mutex};

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFNotificationCenterGetDarwinNotifyCenter() -> *mut c_void;
    fn CFNotificationCenterAddObserver(
        center: *mut c_void,
        observer: *const u8,
        callback: extern "C" fn(*mut c_void, *mut c_void, Id, Id, Id),
        name: Id,
        object: Id,
        behavior: isize,
    );
    fn CFNotificationCenterRemoveEveryObserver(center: *mut c_void, observer: *const u8);
}

static OBSERVER: u8 = 0;
static FIRST_LAUNCH: Mutex<bool> = Mutex::new(true);

extern "C" fn available(_: *mut c_void, _: *mut c_void, _: Id, _: Id, _: Id) {
    deliver(MobileSignal::ShareAvailable);
}

pub(super) fn start(shared: &Shared) {
    unsafe {
        CFNotificationCenterAddObserver(
            CFNotificationCenterGetDarwinNotifyCenter(),
            &OBSERVER,
            available,
            ns_string("sh.paseo.sessions.share.ready"),
            std::ptr::null_mut(),
            4, // CFNotificationSuspensionBehaviorDeliverImmediately
        );
    }
    receive_share(shared);
}

pub(crate) fn stop_share_observer() {
    unsafe {
        CFNotificationCenterRemoveEveryObserver(
            CFNotificationCenterGetDarwinNotifyCenter(),
            &OBSERVER,
        );
    }
}

fn inbox() -> Option<PathBuf> {
    autoreleasepool(|_| unsafe {
        let bundle: Id = msg_send![class!(NSBundle), mainBundle];
        let enabled: Id =
            msg_send![bundle, objectForInfoDictionaryKey: ns_string("PaseoShareEnabled")];
        if enabled.is_null() {
            return None;
        }
        let active: Bool = msg_send![enabled, boolValue];
        if !active.as_bool() {
            return None;
        }
        let manager: Id = msg_send![class!(NSFileManager), defaultManager];
        let url: Id = msg_send![manager, containerURLForSecurityApplicationGroupIdentifier: ns_string("group.sh.paseo.sessions")];
        if url.is_null() {
            return None;
        }
        let path = rust_string(msg_send![url, path])?;
        Some(PathBuf::from(path).join("Library/Caches/paseo-inbound-share/batch-share"))
    })
}

pub(crate) fn receive_share(shared: &Shared) {
    // Do not consume a share while suspended. If the system evicts the app
    // before it becomes visible, the next launch must still offer the draft.
    let state: isize = unsafe {
        let app: Id = msg_send![class!(UIApplication), sharedApplication];
        msg_send![app, applicationState]
    };
    if state != 0 {
        return;
    }
    shared.spawn_blocking(|| {
        let Some(directory) = inbox() else { return };
        let mut first = FIRST_LAUNCH.lock().unwrap();
        if let Some(result) = crate::share::claim_ios(directory, std::mem::take(&mut *first)) {
            deliver(MobileSignal::SharedImages(result));
        }
    });
}
