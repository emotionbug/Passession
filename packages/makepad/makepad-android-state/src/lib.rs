//! The process VM and the current Makepad Activity.

mod activity_slot;

use activity_slot::ActivitySlot;
use jni::{errors::Result, objects::JObject, refs::Global, sys, Env, JavaVM};
use std::sync::{Arc, Mutex};

pub type Activity = Global<JObject<'static>>;
static ACTIVITY: ActivitySlot<Arc<Activity>> = ActivitySlot::new();

/// # Safety
/// Android supplies the process VM, which outlives all native callers.
#[no_mangle]
#[doc(hidden)]
pub unsafe extern "system" fn JNI_OnLoad(
    vm: *mut sys::JavaVM,
    _: *mut std::ffi::c_void,
) -> sys::jint {
    // Register the process VM for JavaVM::singleton() before any worker starts.
    JavaVM::from_raw(vm);
    sys::JNI_VERSION_1_6
}

/// Hold this reference through the entire JNI operation, including any use of
/// its raw handle. Between activities there is no current reference.
pub fn get_activity() -> Option<Arc<Activity>> {
    ACTIVITY.snapshot()
}

#[doc(hidden)]
pub struct ActivityOwner(());

impl ActivityOwner {
    /// Only the framework handling the Activity callbacks owns publication.
    pub fn take() -> Option<Self> {
        static OWNER: Mutex<Option<ActivityOwner>> = Mutex::new(Some(ActivityOwner(())));
        OWNER.lock().unwrap().take()
    }

    /// Publish the Activity from activityOnCreate. A failed NewGlobalRef
    /// must also retire the old Activity.
    pub fn install(&self, env: &Env, activity: JObject) -> Result<Arc<Activity>> {
        let current = if activity.is_null() {
            Err(jni::errors::Error::NullPtr("Android activity"))
        } else {
            env.new_global_ref(activity).map(Arc::new)
        };
        ACTIVITY.replace(current.as_ref().ok().cloned());
        current
    }

    /// Only the current Activity's activityOnDestroy can retire it.
    pub fn clear(&self, env: &Env, activity: &JObject) -> bool {
        // IsSameObject fails only for a pending exception; leave it for Java.
        ACTIVITY.clear_if(|current| {
            env.is_same_object(current.as_obj(), activity).unwrap_or(false)
        })
    }
}
