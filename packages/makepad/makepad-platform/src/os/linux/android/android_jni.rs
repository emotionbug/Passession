use jni::sys as jni_sys;
#[cfg(not(no_android_choreographer))]
use crate::module_loader::ModuleLoader;
use std::time::Duration;
use super::super::android_frame::{Delivery, FrameInbox};
use super::super::android_input::{Edit, Inserted, Update};

use {
    std::sync::{LazyLock, Mutex, OnceLock},
    jni::{
        errors::ThrowRuntimeExAndDefault, jni_str, objects::{JClass, JObject}, refs::Global,
        AttachConfig, AttachmentExceptionPolicy, Env, EnvUnowned, JavaVM,
    },
    std::{cell::Cell, ffi::CString, sync::mpsc::{self, Sender}},
    self::super::{
        ndk_sys,
        ndk_utils,
    },
    crate::{
        area::Area,
        cx::AndroidParams,
        event::{HttpRequest, TouchPoint, TouchState, VideoSource},
        makepad_live_id::*,
        makepad_math::*,
        WebSocketMessage,
    },
    makepad_android_state::{get_activity, Activity, ActivityOwner},
};


#[derive(Debug)]
pub enum TouchPhase{
    Moved,
    Ended,
    Started,
    Cancelled,
}

#[derive(Debug)]
pub enum FromJavaMessage {
    Init(AndroidParams),
    SwitchedActivity(u64),
    BackPressed,
    AccessibilityEnabled(bool),
    AccessibilityAction { id: u64, revision: u64, action: crate::AccessibilityAction },
    SurfaceChanged {
        window: *mut ndk_sys::ANativeWindow,
        width: i32,
        height: i32,
    },
    SurfaceCreated {
        window: *mut ndk_sys::ANativeWindow,
    },
    SurfaceDestroyed,
    FrameSource(FrameSource),
    RenderLoop,
    Wake,
    LongClick {
        abs: DVec2,
        pointer_id: u64,
        // The SystemClock time (in seconds) when the LongClick occurred.
        time: f64,
    },
    Touch { touches: Vec<TouchPoint>, cancelled: bool },
    TextEdit(Edit),
    TextApplied { session: u64, revision: u64, ended_composition: bool },
    EditorAction { session: u64, revision: u64, action: u32, text: Option<String> },
    TextSubmit { session: u64, revision: u64 },
    TextAction { token: u64, action: u32, text: Option<String> },
    Character {
        character: u32,
    },
    KeyDown {
        keycode: u32,
        meta_state: u32,
        session: u64,
    },
    KeyUp {
        keycode: u32,
        meta_state: u32,
    },
    ResizeTextIME {
        keyboard_height: u32,
        is_open: bool
    },
    HttpResponse {
        request_id: u64,
        metadata_id: u64,
        status_code: u16,
        headers: String,
        body: Vec<u8>
    },
    HttpRequestError {
        request_id: u64,
        metadata_id: u64,
        error: String,
    },
    WebSocketMessage {
        message: Vec<u8>,
        sender: Box<(u64,Sender<WebSocketMessage>)>,
    },
    WebSocketClosed {
        sender: Box<(u64,Sender<WebSocketMessage>)>,
    },
    WebSocketError {
        error: String,
        sender: Box<(u64,Sender<WebSocketMessage>)>,
    },
    MidiDeviceOpened{
        name: String,
        midi_device: jni_sys::jobject
    },
    VideoPlaybackPrepared {
        video_id: u64,
        video_width: u32,
        video_height: u32,
        duration: u128,
        surface_texture: jni_sys::jobject,
    },
    VideoPlaybackCompleted {
        video_id: u64,
    },
    VideoPlayerReleased {
        video_id: u64,
    },
    VideoDecodingError {
        video_id: u64,
        error: String,
    },
    Pause,
    Resume,
    Start,
    Stop,
    Destroy,
    WindowFocusChanged {
        has_focus: bool,
    },
}
unsafe impl Send for FromJavaMessage {}

impl FromJavaMessage {
    pub(super) fn delivery(&self) -> Delivery {
        match self {
            Self::SwitchedActivity(..) | Self::SurfaceDestroyed => Delivery::RetireSurface,
            // Don't paint with the previous window's dimensions when the
            // slice ends between SurfaceCreated and the new SurfaceChanged.
            Self::SurfaceCreated { .. } | Self::SurfaceChanged { .. }
            | Self::Pause | Self::Stop | Self::Destroy => Delivery::Suspend,
            Self::Wake => Delivery::Wake,
            Self::RenderLoop => Delivery::Vsync,
            // Even adjacent moves can cross a gesture threshold and return.
            // Keep all pointer samples and IME revisions in arrival order.
            _ => Delivery::Ordered,
        }
    }
}

pub(super) static FRAME_INBOX: FrameInbox = FrameInbox::new();
static MESSAGES_TX: Mutex<Option<mpsc::Sender<FromJavaMessage>>> = Mutex::new(None);

pub fn send_from_java_message(message: FromJavaMessage) {
    let delivery = message.delivery();
    if let Ok(tx) = MESSAGES_TX.lock() {
        if let Some(tx) = tx.as_ref() {
            if FRAME_INBOX.enqueue(delivery) {
                tx.send(message).ok();
            }
        } else {
            crate::log!("Receiving message from java whilst already shutdown {:?}", message);
        }
    }
    if delivery == Delivery::RetireSurface {
        FRAME_INBOX.finish_surface_use();
    }
}

// Defined in https://developer.android.com/reference/android/view/KeyEvent#META_CTRL_MASK
pub const ANDROID_META_CTRL_MASK: u32 = 28672;
// Defined in  https://developer.android.com/reference/android/view/KeyEvent#META_SHIFT_MASK
pub const ANDROID_META_SHIFT_MASK: u32 = 193;
// Defined in  https://developer.android.com/reference/android/view/KeyEvent#META_ALT_MASK
pub const ANDROID_META_ALT_MASK: u32 = 50;
pub const ANDROID_META_META_MASK: u32 = 0x70000;

pub(super) static ACTIVITY_OWNER: LazyLock<ActivityOwner> =
    LazyLock::new(|| ActivityOwner::take().expect("Android activity owner already claimed"));

// Networking outlives any Activity, including the gap between destroy and
// recreation. Resolve the class on the Java thread with the app class loader.
static NETWORK_CLASS: OnceLock<Global<JClass<'static>>> = OnceLock::new();

pub(super) fn start_message_loop(
    env: &mut Env,
) -> jni::errors::Result<Option<mpsc::Receiver<FromJavaMessage>>> {
    let mut tx = MESSAGES_TX.lock().unwrap();
    if tx.is_some() {
        return Ok(None);
    }
    let class = env.find_class(jni_str!("dev/makepad/android/MakepadActivity"))?;
    NETWORK_CLASS.set(env.new_global_ref(class)?).unwrap();
    let (sender, receiver) = mpsc::channel();
    *tx = Some(sender);
    Ok(Some(receiver))
}

/// # Safety
/// Use only on the calling thread while attached. Makepad's raw JNI calls
/// manage their own local references and pending exceptions.
pub unsafe fn attach_jni_env() -> *mut jni_sys::JNIEnv {
    JavaVM::singleton()
        .unwrap()
        .attach_current_thread_with_config(
            || AttachConfig::new().exceptions_policy(AttachmentExceptionPolicy::Ignore),
            None,
            |env| -> jni::errors::Result<_> { Ok(env.get_raw()) },
        )
        .unwrap()
}


unsafe fn create_native_window(surface: jni_sys::jobject) -> *mut ndk_sys::ANativeWindow {
    let env = attach_jni_env();

    ndk_sys::ANativeWindow_fromSurface(env, surface)
}

#[derive(Debug)]
pub enum FrameSource {
    #[cfg(not(no_android_choreographer))]
    Vsync(*mut ndk_sys::AChoreographer, ndk_sys::AChoreographerPostCallbackFn<*mut ndk_sys::AChoreographerFrameCallbackData>),
    #[cfg(not(no_android_choreographer))]
    Frame64(*mut ndk_sys::AChoreographer, ndk_sys::AChoreographerPostCallbackFn<i64>),
    Paced(Duration),
}

impl FrameSource {
    pub fn interval(&self) -> Option<Duration> {
        match self {
            Self::Paced(period) => Some(*period),
            #[cfg(not(no_android_choreographer))]
            _ => None,
        }
    }

    pub fn request_vsync(&self) {
        #[cfg(not(no_android_choreographer))]
        unsafe extern "C" fn tick<T>(_: T, _: *mut std::ffi::c_void) {
            // Only the render thread can request the next frame. A callback
            // already in flight when the app goes Home cannot rearm itself.
            send_from_java_message(FromJavaMessage::RenderLoop);
        }
        // The Android main looper owns this Choreographer for the life of
        // the process. Posting is thread-safe; the callback runs on its looper.
        match *self {
            #[cfg(not(no_android_choreographer))]
            Self::Vsync(clock, post) => unsafe { post(clock, tick, std::ptr::null_mut()) },
            #[cfg(not(no_android_choreographer))]
            Self::Frame64(clock, post) => unsafe { post(clock, tick, std::ptr::null_mut()) },
            Self::Paced(_) => unreachable!("paced frames use the receiver deadline"),
        }
    }
}

#[cfg(not(no_android_choreographer))]
unsafe fn choreographer(sdk_version: i32) -> Option<FrameSource> {
    if sdk_version < 29 {
        return None;
    }
    let clock = ndk_sys::AChoreographer_getInstance();
    if clock.is_null() {
        return None;
    }
    // libandroid is also a linked dependency. Resolve newer symbols without
    // requiring them in the API 24 sysroot.
    let lib = ModuleLoader::load("libandroid.so").ok()?;
    if sdk_version >= 33 {
        Some(FrameSource::Vsync(clock, lib.get_symbol("AChoreographer_postVsyncCallback").ok()?))
    } else {
        Some(FrameSource::Frame64(clock, lib.get_symbol("AChoreographer_postFrameCallback64").ok()?))
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_initChoreographer(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jclass,
    device_refresh_rate: jni_sys::jfloat,
    sdk_version: jni_sys::jint,
) {
    #[cfg(not(no_android_choreographer))]
    let source = choreographer(sdk_version);
    #[cfg(no_android_choreographer)]
    let source = None;
    let source = source.unwrap_or_else(|| {
        FrameSource::Paced(Duration::from_secs_f32(1.0 / device_refresh_rate))
    });
    send_from_java_message(FromJavaMessage::FrameSource(source));
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_onAndroidParams(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jclass,
    cache_path: jni_sys::jstring,
    density: jni_sys::jfloat,
    is_emulator: jni_sys::jboolean,
    android_version: jni_sys::jstring,
    build_number: jni_sys::jstring,
    kernel_version: jni_sys::jstring,
) {
    send_from_java_message(FromJavaMessage::Init(AndroidParams {
        cache_path: jstring_to_string(env, cache_path),
        density: density as f64,
        is_emulator,
        android_version: jstring_to_string(env, android_version),
        build_number: jstring_to_string(env, build_number),
        kernel_version: jstring_to_string(env, kernel_version),
        #[cfg(quest)]
        has_xr_mode: true,
        #[cfg(not(quest))]
        has_xr_mode: false,
    }));
}


#[no_mangle]
unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_onBackPressed(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
) {
    // crate::log!("Java_dev_makepad_android_MakepadNative_onBackPressed");
    send_from_java_message(FromJavaMessage::BackPressed);
}

#[no_mangle]
unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_activityOnStart(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
) {
    send_from_java_message(FromJavaMessage::Start);
}

#[no_mangle]
unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_activityOnResume(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
) {
    send_from_java_message(FromJavaMessage::Resume);
}

#[no_mangle]
unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_activityOnPause(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
) {
    send_from_java_message(FromJavaMessage::Pause);
}

#[no_mangle]
unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_activityOnStop(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
) {
    send_from_java_message(FromJavaMessage::Stop);
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_activityOnDestroy(
    mut env: EnvUnowned,
    _: JClass,
    activity: JObject,
    finishing: jni_sys::jboolean,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        if ACTIVITY_OWNER.clear(env, &activity) && finishing {
            send_from_java_message(FromJavaMessage::Destroy);
        }
        Ok(())
    }).resolve::<ThrowRuntimeExAndDefault>();
}

#[no_mangle]
unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_activityOnWindowFocusChanged(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    has_focus: jni_sys::jboolean,
) {
    send_from_java_message(FromJavaMessage::WindowFocusChanged {
        has_focus,
    });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnSurfaceCreated(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    surface: jni_sys::jobject,
) {
    let window = unsafe { create_native_window(surface) };
    send_from_java_message(FromJavaMessage::SurfaceCreated { window });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnSurfaceDestroyed(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
) {
    send_from_java_message(FromJavaMessage::SurfaceDestroyed);
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnSurfaceChanged(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    surface: jni_sys::jobject,
    width: jni_sys::jint,
    height: jni_sys::jint,
) {
    let window = unsafe { create_native_window(surface) };

    send_from_java_message(FromJavaMessage::SurfaceChanged {
        window,
        width: width as _,
        height: height as _,
    });
}

#[no_mangle]
pub extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnLongClick(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jclass,
    x: jni_sys::jfloat,
    y: jni_sys::jfloat,
    pointer_id: jni_sys::jint,
    time_millis: jni_sys::jlong,
) {
    send_from_java_message(FromJavaMessage::LongClick {
        abs: DVec2 { x: x as f64, y: y as f64 },
        pointer_id: pointer_id as u64,
        time: time_millis as f64 / 1000.0,
    });
}

struct MotionMethods {
    action: jni_sys::jmethodID,
    index: jni_sys::jmethodID,
    count: jni_sys::jmethodID,
    time: jni_sys::jmethodID,
    id: jni_sys::jmethodID,
    x: jni_sys::jmethodID,
    y: jni_sys::jmethodID,
    orientation: jni_sys::jmethodID,
    pressure: jni_sys::jmethodID,
}

impl MotionMethods {
    unsafe fn load(env: *mut jni_sys::JNIEnv, event: jni_sys::jobject) -> Self {
        let class = ((**env).v1_6.GetObjectClass)(env, event);
        let lookup = (**env).v1_6.GetMethodID;
        let method = |name: &std::ffi::CStr, signature: &std::ffi::CStr| {
            let id = lookup(env, class, name.as_ptr() as _, signature.as_ptr() as _);
            assert!(!id.is_null());
            id
        };
        let methods = Self {
            action: method(c"getActionMasked", c"()I"),
            index: method(c"getActionIndex", c"()I"),
            count: method(c"getPointerCount", c"()I"),
            time: method(c"getEventTime", c"()J"),
            id: method(c"getPointerId", c"(I)I"),
            x: method(c"getX", c"(I)F"),
            y: method(c"getY", c"(I)F"),
            orientation: method(c"getOrientation", c"(I)F"),
            pressure: method(c"getPressure", c"(I)F"),
        };
        ((**env).v1_6.DeleteLocalRef)(env, class);
        methods
    }

    unsafe fn dispatch(&self, env: *mut jni_sys::JNIEnv, event: jni_sys::jobject) {
        let int = (**env).v1_6.CallIntMethod;
        let float = (**env).v1_6.CallFloatMethod;
        let action = int(env, event, self.action);
        let state = match action {
            0 | 5 => TouchState::Start,
            1 | 3 | 6 => TouchState::Stop,
            2 => TouchState::Move,
            _ => return,
        };
        let cancelled = action == 3;
        let index = int(env, event, self.index);
        let count = int(env, event, self.count);
        let time = ((**env).v1_6.CallLongMethod)(env, event, self.time) as f64 / 1000.0;
        let mut touches = Vec::with_capacity(count as usize);
        for i in 0..count {
            touches.push(TouchPoint {
                state: if cancelled || i == index { state } else { TouchState::Move },
                uid: int(env, event, self.id, i) as u64,
                rotation_angle: float(env, event, self.orientation, i) as f64,
                force: float(env, event, self.pressure, i) as f64,
                radius: dvec2(1.0, 1.0),
                handled: Cell::new(Area::Empty),
                sweep_lock: Cell::new(Area::Empty),
                abs: dvec2(float(env, event, self.x, i) as f64, float(env, event, self.y, i) as f64),
                time,
            });
        }
        send_from_java_message(FromJavaMessage::Touch { touches, cancelled });
    }
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnTouch(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jclass,
    event: jni_sys::jobject,
) {
    // MotionEvent is a final boot class: its method IDs survive activity
    // replacement. Cache only IDs on the UI thread, never a JNIEnv or event.
    thread_local! {
        static METHODS: std::cell::OnceCell<MotionMethods> = const { std::cell::OnceCell::new() };
    }
    METHODS.with(|methods| {
        methods.get_or_init(|| MotionMethods::load(env, event)).dispatch(env, event)
    });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnKeyDown(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    keycode: jni_sys::jint,
    meta_state: jni_sys::jint,
    session: jni_sys::jlong,
) {
    send_from_java_message(FromJavaMessage::KeyDown {
        session: session as u64,
        keycode: keycode as u32,
        meta_state: meta_state as u32,
    });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnKeyUp(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    keycode: jni_sys::jint,
    meta_state: jni_sys::jint,
) {
    send_from_java_message(FromJavaMessage::KeyUp {
        keycode: keycode as u32,
        meta_state: meta_state as u32,
    });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnCharacter(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    character: jni_sys::jint,
) {
    send_from_java_message(FromJavaMessage::Character {
        character: character as u32,
    });
}

#[no_mangle]
unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnTextEdit(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    session: jni_sys::jlong,
    revision: jni_sys::jlong,
    from: jni_sys::jint,
    to: jni_sys::jint,
    text: jni_sys::jstring,
    start: jni_sys::jint,
    end: jni_sys::jint,
    composing_start: jni_sys::jint,
    composing_end: jni_sys::jint,
) {
    let replacement = editor_text_from_java(env, text);
    if !text.is_null() && replacement.is_none() { return; }
    send_from_java_message(FromJavaMessage::TextEdit(Edit {
        session: session as u64,
        revision: revision as u64,
        range: (from as usize, to as usize),
        replacement,
        selection: (start.max(0) as usize, end.max(0) as usize),
        composing: (composing_start >= 0 && composing_end >= composing_start)
            .then_some((composing_start as usize, composing_end as usize)),
    }));
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnTextApplied(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    session: jni_sys::jlong,
    revision: jni_sys::jlong,
    ended_composition: jni_sys::jboolean,
) {
    send_from_java_message(FromJavaMessage::TextApplied {
        session: session as u64, revision: revision as u64, ended_composition,
    });
}

#[no_mangle]
unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnEditorAction(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    session: jni_sys::jlong,
    revision: jni_sys::jlong,
    action: jni_sys::jint,
    text: jni_sys::jstring,
) {
    let text = if action == 3 { editor_text_from_java(env, text).map(|inserted| inserted.text) } else { None };
    send_from_java_message(FromJavaMessage::EditorAction {
        session: session as u64, revision: revision as u64, action: action as u32, text,
    });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnTextSubmit(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    session: jni_sys::jlong,
    revision: jni_sys::jlong,
) {
    send_from_java_message(FromJavaMessage::TextSubmit {
        session: session as u64,
        revision: revision as u64,
    });
}

unsafe fn editor_text_from_java(env: *mut jni_sys::JNIEnv, text: jni_sys::jstring) -> Option<Inserted> {
    if text.is_null() { return None; }
    // JNI modified UTF-8 cannot preserve emoji or embedded NUL.
    let len = ((**env).v1_6.GetStringLength)(env, text) as usize;
    let chars = ((**env).v1_6.GetStringChars)(env, text, std::ptr::null_mut());
    if chars.is_null() { return None; }
    let value = String::from_utf16_lossy(std::slice::from_raw_parts(chars, len));
    ((**env).v1_6.ReleaseStringChars)(env, text, chars);
    Some(Inserted { text: value, units: len })
}

#[no_mangle]
unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnTextAction(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    token: jni_sys::jlong,
    action: jni_sys::jint,
    text: jni_sys::jstring,
) {
    let text = if action == 3 { editor_text_from_java(env, text).map(|inserted| inserted.text) } else { None };
    send_from_java_message(FromJavaMessage::TextAction { token: token as u64, action: action as u32, text });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_setAccessibilityEnabled(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jclass,
    enabled: jni_sys::jboolean,
) {
    send_from_java_message(FromJavaMessage::AccessibilityEnabled(enabled));
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_performAccessibilityAction(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jclass,
    id: jni_sys::jlong,
    revision: jni_sys::jlong,
    action: jni_sys::jint,
) {
    use crate::AccessibilityAction::*;
    let action = match action {
        16 => Activate,
        1 => Focus,
        4096 => ScrollForward,
        8192 => ScrollBackward,
        _ => return,
    };
    send_from_java_message(FromJavaMessage::AccessibilityAction {
        id: id as u64, revision: revision as u64, action,
    });
}

pub unsafe fn to_java_accessibility_tree(tree: &crate::AccessibilityTree, dpi: f64) {
    use crate::AccessibilityAction::*;
    let Some(activity) = get_activity() else { return };
    // One JNI transfer per change. Use UTF-8 rather than JNI's modified UTF-8.
    // Revision header followed by id, parent, pixel edges, role, state, actions and UTF-8 label.
    let nodes = tree.nodes();
    let mut bytes = Vec::with_capacity(8 + nodes.iter().map(|node| 39 + node.label.len()).sum::<usize>());
    bytes.extend(tree.revision().to_le_bytes());
    for node in nodes {
        bytes.extend(node.id.to_le_bytes());
        bytes.extend(node.parent.unwrap_or(0).to_le_bytes());
        let end = node.bounds.pos + node.bounds.size;
        for edge in [
            (node.bounds.pos.x * dpi).floor(),
            (node.bounds.pos.y * dpi).floor(),
            (end.x * dpi).ceil(),
            (end.y * dpi).ceil(),
        ] {
            bytes.extend((edge as i32).to_le_bytes());
        }
        bytes.push(node.role as u8);
        let state = node.state;
        bytes.push(state.enabled as u8 | (state.selected as u8) << 1 |
            (state.checked as u8) << 2 | (state.focused as u8) << 3);
        bytes.push(node.actions.contains(Activate) as u8 | (node.actions.contains(Focus) as u8) << 1 |
            (node.actions.contains(ScrollForward) as u8) << 2 | (node.actions.contains(ScrollBackward) as u8) << 3);
        bytes.extend((node.label.len() as u32).to_le_bytes());
        bytes.extend(node.label.as_bytes());
    }
    let Ok(len) = i32::try_from(bytes.len()) else { return; };
    let env = attach_jni_env();
    let class = ((**env).v1_6.GetObjectClass)(env, activity.as_raw());
    if class.is_null() { return; }
    let method = ((**env).v1_6.GetMethodID)(env, class, c"updateAccessibilityTree".as_ptr() as _, c"([B)V".as_ptr() as _);
    ((**env).v1_6.DeleteLocalRef)(env, class);
    if method.is_null() { return; }
    let array = ((**env).v1_6.NewByteArray)(env, len);
    if array.is_null() { return; }
    if len != 0 {
        ((**env).v1_6.SetByteArrayRegion)(env, array, 0, len, bytes.as_ptr().cast());
    }
    ((**env).v1_6.CallVoidMethod)(env, activity.as_raw(), method, array);
    ((**env).v1_6.DeleteLocalRef)(env, array);
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct EditorTraits {
    pub password: bool,
    pub numeric: bool,
    pub terminal: bool,
    pub single_line: bool,
}

pub(super) unsafe fn to_java_text_input(update: Update, traits: EditorTraits) {
    let Some(activity) = get_activity() else { return };
    let env = attach_jni_env();
    let string = if let Some(utf16) = update.replacement {
        ((**env).v1_6.NewString)(env, utf16.as_ptr(), utf16.len() as i32)
    } else {
        std::ptr::null_mut()
    };
    let (compose_start, compose_end) = update.composing.map_or((-1, -1), |(a, b)| (a as i32, b as i32));
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "updateTextInput",
        "(JJIILjava/lang/String;IIIIZZZZZ)V", update.session as i64, update.revision as i64,
        update.range.0 as i32, update.range.1 as i32, string,
        update.selection.0 as i32, update.selection.1 as i32, compose_start, compose_end,
        traits.password as i32, traits.numeric as i32, traits.terminal as i32,
        traits.single_line as i32, update.restart as i32);
    if !string.is_null() { ((**env).v1_6.DeleteLocalRef)(env, string); }
}

pub unsafe fn to_java_text_actions(token: u64, flags: i32, rect: Rect, dpi: f64) {
    let Some(activity) = get_activity() else { return };
    let env = attach_jni_env();
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "showTextActions", "(JIIIII)V",
        token as i64, flags,
        (rect.pos.x * dpi).floor() as i32, (rect.pos.y * dpi).floor() as i32,
        ((rect.pos.x + rect.size.x) * dpi).ceil() as i32,
        ((rect.pos.y + rect.size.y) * dpi).ceil() as i32);
}

pub unsafe fn to_java_hide_text_actions() {
    let Some(activity) = get_activity() else { return };
    let env = attach_jni_env();
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "hideTextActions", "()V");
}

pub unsafe fn to_java_text_magnifier(source: Option<(DVec2, Rect)>, dpi: f64) {
    let Some(activity) = get_activity() else { return };
    let env = attach_jni_env();
    let (pos, viewport) = source.unwrap_or_default();
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "updateTextMagnifier", "(ZFFFFFF)V",
        source.is_some() as i32, pos.x * dpi, pos.y * dpi,
        viewport.pos.x * dpi, viewport.pos.y * dpi,
        (viewport.pos.x + viewport.size.x) * dpi, (viewport.pos.y + viewport.size.y) * dpi);
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_surfaceOnResizeTextIME(
    _: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    keyboard_height: jni_sys::jint,
    is_open: jni_sys::jboolean,
) {
    send_from_java_message(FromJavaMessage::ResizeTextIME {
        keyboard_height: keyboard_height as u32,
        is_open
    });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_onHttpResponse(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    request_id: jni_sys::jlong,
    metadata_id: jni_sys::jlong,
    status_code: jni_sys::jint,
    headers: jni_sys::jstring,
    body: jni_sys::jobject,
) {
    let headers = unsafe { jstring_to_string(env, headers) };
    let body = unsafe { java_byte_array_to_vec(env, body) };

    send_from_java_message(FromJavaMessage::HttpResponse {
        request_id: request_id as u64,
        metadata_id: metadata_id as u64,
        status_code: status_code as u16,
        headers,
        body
    });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_onHttpRequestError(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    request_id: jni_sys::jlong,
    metadata_id: jni_sys::jlong,
    error: jni_sys::jstring,
) {
    let error = unsafe { jstring_to_string(env, error) };

    send_from_java_message(FromJavaMessage::HttpRequestError {
        request_id: request_id as u64,
        metadata_id: metadata_id as u64,
        error,
    });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_onWebSocketMessage(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    message: jni_sys::jobject,
    callback: jni_sys::jlong,
) {
    if callback == 0{
        return
    }
    let message = unsafe { java_byte_array_to_vec(env, message) };
    let sender = unsafe { &*(callback as *const Box<(u64,Sender<WebSocketMessage>)>) };

    send_from_java_message(FromJavaMessage::WebSocketMessage {
        message,
        sender: sender.clone(),
    });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_onWebSocketClosed(
    _env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    callback: jni_sys::jlong,
) {
    if callback == 0{
        return
    }
    let sender = unsafe { &*(callback as *const Box<(u64,Sender<WebSocketMessage>)>) };

    send_from_java_message(FromJavaMessage::WebSocketClosed {
        sender: sender.clone(),
    });
}

#[no_mangle]
extern "C" fn Java_dev_makepad_android_MakepadNative_onWebSocketError(
    _env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    _error: jni_sys::jstring,
    callback: jni_sys::jlong,
) {
    if callback == 0{
        return
    }
    //let error = unsafe { jstring_to_string(env, error) };
    let sender = unsafe { &*(callback as *const Box<(u64,Sender<WebSocketMessage>)>) };

    send_from_java_message(FromJavaMessage::WebSocketError {
        error:"".to_string(),
        sender: sender.clone(),
    });
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_onVideoPlaybackPrepared(
    _env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    video_id: jni_sys::jlong,
    video_width: jni_sys::jint,
    video_height: jni_sys::jint,
    duration: jni_sys::jlong,
    surface_texture: jni_sys::jobject
) {
    let env = attach_jni_env();

    let global_ref = ((**env).v1_6.NewGlobalRef)(env, surface_texture);

    send_from_java_message(FromJavaMessage::VideoPlaybackPrepared {
        video_id: video_id as u64,
        video_width: video_width as u32,
        video_height: video_height as u32,
        duration: duration as u128,
        surface_texture: global_ref
    });
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_onVideoPlaybackCompleted(
    _env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    video_id: jni_sys::jlong,
) {
    send_from_java_message(FromJavaMessage::VideoPlaybackCompleted {
        video_id: video_id as u64,
    });
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_onVideoPlayerReleased(
    _env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    video_id: jni_sys::jlong,
) {
    send_from_java_message(FromJavaMessage::VideoPlayerReleased {
        video_id: video_id as u64,
    });
}


#[no_mangle]
pub unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_onVideoDecodingError(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jobject,
    video_id: jni_sys::jlong,
    error: jni_sys::jstring
) {
    let error_string =  unsafe { jstring_to_string(env, error) };
    send_from_java_message(FromJavaMessage::VideoDecodingError {
        video_id: video_id as u64,
        error: error_string,
    });
}

#[no_mangle]
pub unsafe extern "C" fn Java_dev_makepad_android_MakepadNative_onMidiDeviceOpened(
    env: *mut jni_sys::JNIEnv,
    _: jni_sys::jclass,
    name: jni_sys::jstring,
    midi_device: jni_sys::jobject,
) {
    send_from_java_message(FromJavaMessage::MidiDeviceOpened {
        name: jstring_to_string(env, name),
        midi_device
    });
}

unsafe fn jstring_to_string(env: *mut jni_sys::JNIEnv, java_string: jni_sys::jstring) -> String {
    let chars = ((**env).v1_6.GetStringUTFChars)(env, java_string, std::ptr::null_mut());
    let rust_string = std::ffi::CStr::from_ptr(chars).to_str().unwrap().to_string();
    ((**env).v1_6.ReleaseStringUTFChars)(env, java_string, chars);
    rust_string
}

unsafe fn java_string_array_to_vec(env: *mut jni_sys::JNIEnv, object_array: jni_sys::jobject) -> Vec<String> {
    if object_array == std::ptr::null_mut() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let length = ((**env).v1_6.GetArrayLength)(env, object_array);
    for i in 0..length {
        let string = ((**env).v1_6.GetObjectArrayElement)(env, object_array, i as jni_sys::jsize);
        out.push(jstring_to_string(env, string));
        ((**env).v1_6.DeleteLocalRef)(env, string);
    }
    out
}

unsafe fn java_byte_array_to_vec(env: *mut jni_sys::JNIEnv, byte_array: jni_sys::jobject) -> Vec<u8> {
    let bytes = ((**env).v1_6.GetByteArrayElements)(env, byte_array, std::ptr::null_mut());
    let length = ((**env).v1_6.GetArrayLength)(env, byte_array);
    let mut out_bytes = Vec::new();
    let slice = std::slice::from_raw_parts(bytes as *const u8, length as usize);
    out_bytes.extend_from_slice(slice);
    ((**env).v1_6.ReleaseByteArrayElements)(env, byte_array, bytes, jni_sys::JNI_ABORT);
    out_bytes
}

pub unsafe fn to_java_set_full_screen(env: *mut jni_sys::JNIEnv, fullscreen: bool) {
    let Some(activity) = get_activity() else { return };
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "setFullScreen", "(Z)V", fullscreen as i32);
}

pub unsafe fn to_java_switch_activity(env: *mut jni_sys::JNIEnv) {
    let Some(activity) = get_activity() else { return };
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "switchActivity", "()V");
}


pub(super) unsafe fn to_java_load_asset(activity: &Activity, filepath: &str)->Option<Vec<u8>> {
    let env = attach_jni_env();

    let asset_manager = ndk_utils::call_method!(CallObjectMethod,
        env, activity.as_raw(), "getAssets", "()Landroid/content/res/AssetManager;"
    );
    let mgr = ndk_sys::AAssetManager_fromJava(env, asset_manager);
    let file_path = CString::new(filepath).unwrap();
    let asset = ndk_sys::AAssetManager_open(mgr, file_path.as_ptr(), ndk_sys::AASSET_MODE_BUFFER as _);
    ((**env).v1_6.DeleteLocalRef)(env, asset_manager);
    if asset.is_null() {
        return None;
    }
    let length = ndk_sys::AAsset_getLength64(asset);

    let mut buffer = vec![0u8; length as usize];
    let read = ndk_sys::AAsset_read(asset, buffer.as_mut_ptr().cast(), length as _);
    ndk_sys::AAsset_close(asset);
    (read > 0).then_some(buffer)
}

pub unsafe fn to_java_show_keyboard(visible: bool) {
    let Some(activity) = get_activity() else { return };
    let env = attach_jni_env();
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "showKeyboard", "(Z)V", visible as i32);
}

pub unsafe fn to_java_copy_to_clipboard(content: crate::ClipboardContent) {
    let Some(activity) = get_activity() else { return };
    let env = attach_jni_env();
    let java_string = |value: &str| {
        let utf16: Vec<u16> = value.encode_utf16().collect();
        ((**env).v1_6.NewString)(env, utf16.as_ptr(), utf16.len() as i32)
    };
    // The render thread stays attached, so a pending exception would poison
    // unrelated subsequent JNI calls rather than unwind to a Java caller.
    let clear_exception = || {
        let pending = ((**env).v1_6.ExceptionCheck)(env);
        if pending {
            ((**env).v1_6.ExceptionDescribe)(env);
            ((**env).v1_6.ExceptionClear)(env);
        }
        pending
    };
    let text = java_string(&content.text);
    if clear_exception() || text.is_null() {
        crate::error!("Cannot allocate Android clipboard text");
        return;
    }
    let mut html = content.android_html().map_or(std::ptr::null_mut(), java_string);
    if clear_exception() {
        html = std::ptr::null_mut();
    }
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "copyToClipboard",
        "(Ljava/lang/String;Ljava/lang/String;)V", text, html);
    if clear_exception() {
        crate::error!("Cannot write to the Android clipboard");
    }
    ((**env).v1_6.DeleteLocalRef)(env, text);
    if !html.is_null() { ((**env).v1_6.DeleteLocalRef)(env, html); }
}

macro_rules! call_network {
    ($env:ident, $method:literal, $sig:literal $(, $arg:expr)*) => {{
        let class = NETWORK_CLASS.get().unwrap().as_raw();
        let method = ((**$env).v1_6.GetStaticMethodID)(
            $env, class, concat!($method, "\0").as_ptr().cast(), concat!($sig, "\0").as_ptr().cast(),
        );
        assert!(!method.is_null());
        ((**$env).v1_6.CallStaticVoidMethod)($env, class, method, $($arg,)*)
    }};
}

pub unsafe fn to_java_http_request(request_id: LiveId, request: HttpRequest) {
    let env = attach_jni_env();
    let headers = CString::new(request.get_headers_string()).unwrap();
    let url = CString::new(request.url).unwrap();
    let url = ((**env).v1_6.NewStringUTF)(env, url.as_ptr());

    let method = CString::new(request.method.to_string()).unwrap();
    let method = ((**env).v1_6.NewStringUTF)(env, method.as_ptr());

    let headers = ((**env).v1_6.NewStringUTF)(env, headers.as_ptr());

    let java_body = match &request.body {
        Some(body) => {
            let java_body = ((**env).v1_6.NewByteArray)(env, body.len() as i32);
            ((**env).v1_6.SetByteArrayRegion)(
                env,
                java_body,
                0,
                body.len() as i32,
                body.as_ptr() as *const jni_sys::jbyte,
            );
            java_body
        }
        None => std::ptr::null_mut(),
    };

    call_network!(
        env,
        "requestHttp",
        "(JJLjava/lang/String;Ljava/lang/String;Ljava/lang/String;[B)V",
        request_id.get_value() as jni_sys::jlong,
        request.metadata_id.get_value() as jni_sys::jlong,
        url,
        method,
        headers,
        java_body as jni_sys::jobject
    );
    for local in [url, method, headers, java_body] {
        ((**env).v1_6.DeleteLocalRef)(env, local);
    }
}

pub unsafe fn to_java_websocket_open(
    request_id: LiveId,
    request: HttpRequest,
    recv: *const Box<(u64,std::sync::mpsc::Sender<WebSocketMessage>)>
) {
    let env = attach_jni_env();
    let url = CString::new(request.url.clone()).unwrap();
    let url = ((**env).v1_6.NewStringUTF)(env, url.as_ptr());

    call_network!(
        env,
        "openWebSocket",
        "(JLjava/lang/String;J)V",
        request_id.get_value() as jni_sys::jlong,
        url,
        recv as jni_sys::jlong
    );
    ((**env).v1_6.DeleteLocalRef)(env, url);
}

pub unsafe fn to_java_websocket_send_message(request_id: LiveId, message: Vec<u8>) {
    let env = attach_jni_env();
    let message_bytes = ((**env).v1_6.NewByteArray)(env, message.len() as i32);
    ((**env).v1_6.SetByteArrayRegion)(
        env,
        message_bytes,
        0,
        message.len() as i32,
        message.as_ptr() as *const jni_sys::jbyte,
    );

    call_network!(
        env,
        "sendWebSocketMessage",
        "(J[B)V",
        request_id.get_value() as jni_sys::jlong,
        message_bytes as jni_sys::jobject
    );
    ((**env).v1_6.DeleteLocalRef)(env, message_bytes);
}

pub unsafe fn to_java_websocket_close(request_id: LiveId) {
    let env = attach_jni_env();

    call_network!(
        env,
        "closeWebSocket",
        "(J)V",
        request_id.get_value() as jni_sys::jlong
    );
}

pub fn to_java_get_audio_devices(flag: jni_sys::jlong) -> Vec<String> {
    let Some(activity) = get_activity() else { return Vec::new() };
    unsafe {
        let env = attach_jni_env();
        let string_array = ndk_utils::call_method!(CallObjectMethod, env, activity.as_raw(), "getAudioDevices", "(J)[Ljava/lang/String;", flag);
        let devices = java_string_array_to_vec(env, string_array);
        ((**env).v1_6.DeleteLocalRef)(env, string_array);
        devices
    }
}

pub fn to_java_open_all_midi_devices(delay: jni_sys::jlong) {
    let Some(activity) = get_activity() else { return };
    unsafe {
        let env = attach_jni_env();
        ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "openAllMidiDevices", "(J)V", delay);
    }
}

pub unsafe fn to_java_prepare_video_playback(env: *mut jni_sys::JNIEnv, video_id: LiveId, source: VideoSource, external_texture_handle: u32, autoplay: bool, should_loop: bool) {
    let Some(activity) = get_activity() else {
        send_from_java_message(FromJavaMessage::VideoDecodingError {
            video_id: video_id.get_value(),
            error: "The Android activity is not available.".into(),
        });
        return;
    };
    let video_source = match source {
        VideoSource::InMemory(data) => {
            let source = &*data;

            let java_body = ((**env).v1_6.NewByteArray)(env, source.len() as i32);
            ((**env).v1_6.SetByteArrayRegion)(
                env,
                java_body,
                0,
                source.len() as i32,
                source.as_ptr() as *const jni_sys::jbyte,
            );

            java_body as jni_sys::jobject
        },
        VideoSource::Network(url) | VideoSource::Filesystem(url) => {
            let url = CString::new(url.clone()).unwrap();
            let url = ((**env).v1_6.NewStringUTF)(env, url.as_ptr());
            url
        }
    };

    ndk_utils::call_method!(CallVoidMethod,
        env,
        activity.as_raw(),
        "prepareVideoPlayback",
        "(JLjava/lang/Object;IZZ)V",
        video_id.get_value() as jni_sys::jlong,
        video_source,
        external_texture_handle as jni_sys::jint,
        autoplay as std::ffi::c_int,
        should_loop as std::ffi::c_int
    );

    ((**env).v1_6.DeleteLocalRef)(env, video_source);
}

pub unsafe fn to_java_update_tex_image(env: *mut jni_sys::JNIEnv, video_decoder_ref: jni_sys::jobject) -> bool {
    let class = ((**env).v1_6.GetObjectClass)(env, video_decoder_ref);
    let mid_update_tex_image = ((**env).v1_6.GetMethodID)(
        env,
        class,
        c"maybeUpdateTexImage".as_ptr(),
        c"()Z".as_ptr()
    );

    let updated = ((**env).v1_6.CallBooleanMethod)(env, video_decoder_ref, mid_update_tex_image);
    ((**env).v1_6.DeleteLocalRef)(env, class);

    updated
}

pub unsafe fn to_java_begin_video_playback(env: *mut jni_sys::JNIEnv, video_id: LiveId) {
    let Some(activity) = get_activity() else { return };
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "beginVideoPlayback", "(J)V", video_id);
}

pub unsafe fn to_java_pause_video_playback(env: *mut jni_sys::JNIEnv, video_id: LiveId) {
    let Some(activity) = get_activity() else { return };
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "pauseVideoPlayback", "(J)V", video_id);
}

pub unsafe fn to_java_resume_video_playback(env: *mut jni_sys::JNIEnv, video_id: LiveId) {
    let Some(activity) = get_activity() else { return };
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "resumeVideoPlayback", "(J)V", video_id);
}

pub unsafe fn to_java_mute_video_playback(env: *mut jni_sys::JNIEnv, video_id: LiveId) {
    let Some(activity) = get_activity() else { return };
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "muteVideoPlayback", "(J)V", video_id);
}

pub unsafe fn to_java_unmute_video_playback(env: *mut jni_sys::JNIEnv, video_id: LiveId) {
    let Some(activity) = get_activity() else { return };
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "unmuteVideoPlayback", "(J)V", video_id);
}

pub unsafe fn to_java_cleanup_video_playback_resources(env: *mut jni_sys::JNIEnv, video_id: LiveId) {
    let Some(activity) = get_activity() else { return };
    ndk_utils::call_method!(CallVoidMethod, env, activity.as_raw(), "cleanupVideoPlaybackResources", "(J)V", video_id);
}

pub unsafe fn to_java_cleanup_video_decoder_ref(env: *mut jni_sys::JNIEnv, video_decoder_ref: jni_sys::jobject) {
    ((**env).v1_6.DeleteGlobalRef)(env, video_decoder_ref);
}
