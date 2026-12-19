use crate::area::Area;
use crate::event::{TextInputEvent, TouchPoint, TouchState};
use crate::makepad_math::*;
use napi_derive_ohos::napi;
use napi_ohos::{
    bindgen_prelude::{CallbackInfo, FromNapiValue, Function, JsObjectValue, Object},
    sys,
    threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode},
    Env, JsValue, Status,
};
use ohos_sys::vsync::{
    OH_NativeVSync, OH_NativeVSync_Create, OH_NativeVSync_Destroy, OH_NativeVSync_RequestFrame,
};
use ohos_sys::xcomponent::{
    OH_NativeXComponent, OH_NativeXComponent_Callback, OH_NativeXComponent_GetTouchEvent,
    OH_NativeXComponent_GetXComponentSize, OH_NativeXComponent_RegisterCallback,
    OH_NativeXComponent_TouchEvent, OH_NativeXComponent_TouchEventType,
};
use std::cell::{Cell, RefCell};
use std::mem::MaybeUninit;
use std::os::raw::c_void;
use std::sync::mpsc;

use super::raw_file::RawFileMgr;

unsafe impl Send for FromOhosMessage {}

// Bind the ArkTS receiver on its own thread. One queue keeps show/hide requests
// ordered without passing an Env or a JS value to the render thread.
pub struct KeyboardCallback(ThreadsafeFunction<bool, (), bool, Status, false, true>);

impl KeyboardCallback {
    pub fn new(env: &Env, receiver: Object<'_>) -> napi_ohos::Result<Self> {
        let callback = env.create_function::<bool, ()>("setKeyboardVisible", Self::dispatch)?;
        let keyboard = callback
            .bind(receiver)?
            .build_threadsafe_function::<bool>()
            .weak::<true>()
            .build()?;
        Ok(Self(keyboard))
    }

    extern "C" fn dispatch(env: sys::napi_env, info: sys::napi_callback_info) -> sys::napi_value {
        let result = CallbackInfo::<1>::new(env, info, Some(1), false).and_then(|call| {
            let receiver = Object::from_raw(env, call.this());
            let visible = unsafe { bool::from_napi_value(env, call.get_arg(0)) }?;
            let name = if visible { c"showKeyBoard" } else { c"hideKeyBoard" };
            let method: Function<'_, (), ()> = receiver.get_c_named_property(name)?;
            method.apply(receiver, ())
        });
        if let Err(err) = result {
            crate::error!("Failed to update ArkTS keyboard: {err}");
        }
        std::ptr::null_mut()
    }

    pub fn set_visible(&self, visible: bool) {
        let status = self.0.call(visible, ThreadsafeFunctionCallMode::NonBlocking);
        if status != Status::Ok {
            crate::error!("Failed to queue ArkTS keyboard request: {status:?}");
        }
    }
}

struct VSyncParams {
    pub vsync: *mut OH_NativeVSync,
    pub tx: mpsc::Sender<FromOhosMessage>,
}

thread_local! {
    static OHOS_MSG_TX: RefCell<Option<mpsc::Sender<FromOhosMessage>>> = RefCell::new(None);
}

pub fn send_from_ohos_message(message: FromOhosMessage) {
    OHOS_MSG_TX.with(|tx| {
        let mut tx = tx.borrow_mut();
        tx.as_mut().unwrap().send(message).unwrap();
    });
}

#[napi]
pub fn handle_insert_text_event(text: String) -> napi_ohos::Result<()> {
    let e = TextInputEvent {
        input: text,
        replace_last: false,
        was_paste: false,
    };
    send_from_ohos_message(FromOhosMessage::TextInput(e));
    Ok(())
}

#[napi]
pub fn handle_delete_left_event(length: i32) -> napi_ohos::Result<()> {
    send_from_ohos_message(FromOhosMessage::DeleteLeft(length));
    Ok(())
}

#[napi]
pub fn handle_keyboard_status(is_open: bool, keyboard_height: i32) -> napi_ohos::Result<()> {
    send_from_ohos_message(FromOhosMessage::ResizeTextIME(is_open, keyboard_height));
    Ok(())
}

#[no_mangle]
extern "C" fn on_surface_created_cb(xcomponent: *mut OH_NativeXComponent, window: *mut c_void) {
    let mut width: u64 = 0;
    let mut height: u64 = 0;

    let ret = unsafe {
        OH_NativeXComponent_GetXComponentSize(xcomponent, window, &mut width, &mut height)
    };

    crate::log!(
        "OnSurfaceCreateCallBack,OH_NativeXComponent_GetXComponentSize={},width={},hight={}",
        ret,
        width,
        height
    );
    send_from_ohos_message(FromOhosMessage::SurfaceCreated {
        window,
        width: width as i32,
        height: height as i32,
    });
}

#[no_mangle]
extern "C" fn on_surface_changed_cb(xcomponent: *mut OH_NativeXComponent, window: *mut c_void) {
    let mut width: u64 = 0;
    let mut height: u64 = 0;

    let ret = unsafe {
        OH_NativeXComponent_GetXComponentSize(xcomponent, window, &mut width, &mut height)
    };

    crate::log!(
        "OnSurfaceChangeCallBack,OH_NativeXComponent_GetXComponentSize={},width={},hight={}",
        ret,
        width,
        height
    );
    send_from_ohos_message(FromOhosMessage::SurfaceChanged {
        window,
        width: width as i32,
        height: height as i32,
    });
}

#[no_mangle]
extern "C" fn on_surface_destroyed_cb(_component: *mut OH_NativeXComponent, _window: *mut c_void) {
    crate::log!("OnSurcefaceDestroyCallBack");
    send_from_ohos_message(FromOhosMessage::SurfaceDestroyed);
}

#[no_mangle]
extern "C" fn on_dispatch_touch_event_cb(component: *mut OH_NativeXComponent, window: *mut c_void) {
    // The native side need only fill the active points in the fixed-size array.
    let mut touch_event: MaybeUninit<OH_NativeXComponent_TouchEvent> = MaybeUninit::zeroed();
    let res =
        unsafe { OH_NativeXComponent_GetTouchEvent(component, window, touch_event.as_mut_ptr()) };
    if res != 0 {
        crate::error!("OH_NativeXComponent_GetTouchEvent failed with {res}");
        return;
    }
    let touch_event = unsafe { touch_event.assume_init() };

    if touch_event.numPoints == 0 {
        return;
    }
    let mut touches = Vec::with_capacity(touch_event.numPoints as usize);
    for point in touch_event.touchPoints.iter().take(touch_event.numPoints as usize) {
        let touch_state = match point.type_ {
            OH_NativeXComponent_TouchEventType::OH_NATIVEXCOMPONENT_DOWN => TouchState::Start,
            OH_NativeXComponent_TouchEventType::OH_NATIVEXCOMPONENT_UP => TouchState::Stop,
            OH_NativeXComponent_TouchEventType::OH_NATIVEXCOMPONENT_MOVE => TouchState::Move,
            OH_NativeXComponent_TouchEventType::OH_NATIVEXCOMPONENT_CANCEL => TouchState::Move,
            _ => {
                crate::error!(
                    "Failed to dispatch call for touch Event {:?}",
                    touch_event.type_
                );
                TouchState::Move
            }
        };
        touches.push(TouchPoint{
            state: touch_state,
            abs: dvec2(point.x as f64, point.y as f64),
            time: point.timeStamp as f64 / 1000000000.0,
            uid: point.id as u64,
            rotation_angle: 0.0,
            force: point.force as f64,
            radius: dvec2(1.0, 1.0),
            handled: Cell::new(Area::Empty),
            sweep_lock: Cell::new(Area::Empty),
        })

    }
    send_from_ohos_message(FromOhosMessage::Touch(touches));
    //crate::log!("OnDispatchTouchEventCallBack");
}

#[no_mangle]
extern "C" fn on_vsync_cb(_timestamp: ::core::ffi::c_longlong, data: *mut c_void) {
    // Each successful request transfers ownership to exactly one frame callback.
    let params = unsafe { Box::from_raw(data.cast::<VSyncParams>()) };
    if params.tx.send(FromOhosMessage::VSync).is_ok() {
        params.request_frame();
    }
}

impl VSyncParams {
    fn request_frame(self: Box<Self>) {
        let vsync = self.vsync;
        let data = Box::into_raw(self);
        let res = unsafe { OH_NativeVSync_RequestFrame(vsync, Some(on_vsync_cb), data.cast()) };
        if res != 0 {
            unsafe { drop(Box::from_raw(data)) };
            crate::error!("Failed to register vsync callbacks: {res}");
        }
    }
}

impl Drop for VSyncParams {
    fn drop(&mut self) {
        unsafe { OH_NativeVSync_Destroy(self.vsync) };
    }
}

pub fn init_globals(from_ohos_tx: mpsc::Sender<FromOhosMessage>) {
    OHOS_MSG_TX.with(move |messages_tx| *messages_tx.borrow_mut() = Some(from_ohos_tx));
}

#[napi(module_exports)]
fn init(exports: Object<'_>) -> napi_ohos::Result<()> {
    extern "C" {
        fn ohos_init_app_main();
    }
    unsafe { ohos_init_app_main() };

    // ArkTS can import the module before an XComponent loads it.
    let Some(xcomponent) = exports
        .get_c_named_property::<Option<Object<'_>>>(c"__NATIVE_XCOMPONENT_OBJ__")?
    else {
        return Ok(());
    };
    let mut native_xcomponent = std::ptr::null_mut();
    napi_ohos::check_status!(unsafe {
        sys::napi_unwrap(xcomponent.value().env, xcomponent.raw(), &mut native_xcomponent)
    })?;
    // XComponent retains the callback table after registration.
    static CALLBACKS: OH_NativeXComponent_Callback = OH_NativeXComponent_Callback {
        OnSurfaceCreated: Some(on_surface_created_cb),
        OnSurfaceChanged: Some(on_surface_changed_cb),
        OnSurfaceDestroyed: Some(on_surface_destroyed_cb),
        DispatchTouchEvent: Some(on_dispatch_touch_event_cb),
    };
    let res = unsafe {
        OH_NativeXComponent_RegisterCallback(native_xcomponent.cast(), (&raw const CALLBACKS).cast_mut())
    };
    if res != 0 {
        return Err(napi_ohos::Error::from_reason(format!(
            "Failed to register XComponent callbacks: {res}"
        )));
    }
    Ok(())
}

pub fn register_vsync_callback(from_ohos_tx: mpsc::Sender<FromOhosMessage>) {
    let vsync = unsafe { OH_NativeVSync_Create(c"makepad".as_ptr(), 7) };
    if vsync.is_null() {
        crate::error!("Failed to create native vsync");
        return;
    }
    Box::new(VSyncParams { vsync, tx: from_ohos_tx }).request_frame();
}

pub enum FromOhosMessage {
    Init {
        device_type: String,
        os_full_name: String,
        display_density: f64,
        files_dir: String,
        cache_dir: String,
        temp_dir: String,
        keyboard: KeyboardCallback,
        raw_file: RawFileMgr,
    },
    SurfaceChanged {
        window: *mut c_void,
        width: i32,
        height: i32,
    },
    SurfaceCreated {
        window: *mut c_void,
        width: i32,
        height: i32,
    },
    SurfaceDestroyed,
    VSync,
    Touch(Vec<TouchPoint>),
    TextInput(TextInputEvent),
    DeleteLeft(i32),
    ResizeTextIME(bool, i32),
}
//TODO DIP
