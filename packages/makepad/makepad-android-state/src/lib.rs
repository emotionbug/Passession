//! The process VM and the current Makepad Activity.

mod activity_slot;

use activity_slot::ActivitySlot;
use jni::{
    objects::{GlobalRef, JObject},
    JNIEnv, JavaVM,
};
use makepad_jni_sys as jni_sys;
use std::sync::{Mutex, OnceLock};

static VM: OnceLock<JavaVM> = OnceLock::new();
static ACTIVITY: ActivitySlot<GlobalRef> = ActivitySlot::new();

/// # Safety
/// Android supplies the process VM, which outlives all native callers.
#[no_mangle]
#[doc(hidden)]
pub unsafe extern "system" fn JNI_OnLoad(
    vm: *mut jni_sys::JavaVM,
    _: *mut std::ffi::c_void,
) -> jni_sys::jint {
    jni_on_load(vm.cast());
    jni_sys::JNI_VERSION_1_6
}

#[no_mangle]
unsafe extern "C" fn jni_on_load(vm: *mut std::ffi::c_void) {
    let _ = VM.set(JavaVM::from_raw(vm.cast()).expect("invalid Android VM"));
}

pub fn get_java_vm() -> Option<&'static JavaVM> {
    VM.get()
}

/// Hold this reference through the entire JNI operation, including any use of
/// its raw handle. Between activities there is no current reference.
pub fn get_activity() -> Option<GlobalRef> {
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

    /// # Safety
    /// Pass the environment and local `this` reference from activityOnCreate.
    pub unsafe fn install(
        &self,
        env: *mut jni_sys::JNIEnv,
        activity: jni_sys::jobject,
    ) -> Option<GlobalRef> {
        let env = JNIEnv::from_raw(env.cast()).unwrap();
        let local = JObject::from_raw(activity.cast());
        let global = env.new_global_ref(local).unwrap();
        // NewGlobalRef can return null with a pending OutOfMemoryError.
        let current = (!global.is_null()).then_some(global);
        ACTIVITY.replace(current.clone());
        current
    }

    /// # Safety
    /// Pass the environment and local `this` reference from activityOnDestroy.
    pub unsafe fn clear(
        &self,
        env: *mut jni_sys::JNIEnv,
        activity: jni_sys::jobject,
    ) -> bool {
        let env = JNIEnv::from_raw(env.cast()).unwrap();
        let local = JObject::from_raw(activity.cast());
        ACTIVITY.clear_if(|current| env.is_same_object(current, &local).unwrap())
    }
}
