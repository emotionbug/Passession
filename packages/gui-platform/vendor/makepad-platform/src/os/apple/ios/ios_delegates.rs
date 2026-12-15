use {
    crate::{
        makepad_math::*,
        event::{TouchState, VirtualKeyboardEvent},
        animator::Ease,
        os::{
            apple::ios_app::IosApp,
            apple::apple_sys::*,
            apple::ios_app::with_ios_app,
        },
    }
};
use super::{ios_event::IosEvent, ios_text_input, ios_wake};


pub fn define_ios_app_delegate() -> *const Class {
    let superclass = class!(NSObject);
    let mut decl = ClassDecl::new("NSAppDelegate", superclass).unwrap();
    
    extern "C" fn did_finish_launching_with_options(
        this: &Object,
        _: Sel,
        _: ObjcId,
        _: ObjcId,
    ) -> BOOL {
        with_ios_app(|app| app.did_finish_launching_with_options(std::ptr::from_ref(this).cast_mut()));
        YES
    }

    extern "C" fn app_active(_: &Object, _: Sel, _: ObjcId) {
        IosApp::set_surface_active(true);
    }

    extern "C" fn app_inactive(_: &Object, _: Sel, _: ObjcId) {
        IosApp::set_surface_active(false);
    }

    extern "C" fn app_background(_: &Object, _: Sel, _: ObjcId) {
        IosApp::enter_background();
    }

    extern "C" fn memory_warning(_: &Object, _: Sel, _: ObjcId) {
        IosApp::do_callback(super::ios_event::IosEvent::SurfaceMemoryWarning);
    }

    extern "C" fn scene_active(_: &Object, _: Sel, notification: ObjcId) {
        if IosApp::owns_scene(notification) { IosApp::set_surface_active(true); }
    }

    extern "C" fn scene_inactive(_: &Object, _: Sel, notification: ObjcId) {
        if IosApp::owns_scene(notification) { IosApp::set_surface_active(false); }
    }

    extern "C" fn scene_background(_: &Object, _: Sel, notification: ObjcId) {
        if IosApp::owns_scene(notification) { IosApp::enter_background(); }
    }

    extern "C" fn voice_over_status_changed(_: &Object, _: Sel, _: ObjcId) {
        extern "C" fn update(_: *mut c_void) {
            IosApp::do_callback(IosEvent::AccessibilityStatus);
        }
        ios_wake::dispatch_main(update);
    }
    
    unsafe {
        decl.add_method(
            sel!(application: didFinishLaunchingWithOptions:),
            did_finish_launching_with_options
            as extern "C" fn(&Object, Sel, ObjcId, ObjcId) -> BOOL,
        );
        decl.add_method(sel!(applicationDidBecomeActive:), app_active as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(applicationWillResignActive:), app_inactive as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(applicationDidEnterBackground:), app_background as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(applicationDidReceiveMemoryWarning:), memory_warning as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(surfaceSceneActivated:), scene_active as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(surfaceSceneSuspended:), scene_inactive as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(surfaceSceneBackground:), scene_background as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(voiceOverStatusChanged:), voice_over_status_changed as extern "C" fn(&Object, Sel, ObjcId));
    }
    
    return decl.register();
}

pub fn define_ios_view() -> *const Class {
    let mut decl = ClassDecl::new("MakepadView", class!(UIView)).unwrap();
    extern "C" fn yes(_: &Object, _: Sel) -> BOOL {
        YES
    }

    extern "C" fn layout_subviews(this: &Object, _: Sel) {
        unsafe { let () = msg_send![super (this, class!(UIView)), layoutSubviews]; }
        IosApp::surface_frame(false);
    }

    extern "C" fn safe_area_changed(this: &Object, _: Sel) {
        unsafe { let () = msg_send![super (this, class!(UIView)), safeAreaInsetsDidChange]; }
        IosApp::surface_frame(false);
    }

    extern "C" fn traits_changed(this: &Object, _: Sel, prior: ObjcId) {
        unsafe { let () = msg_send![super (this, class!(UIView)), traitCollectionDidChange: prior]; }
        IosApp::surface_frame(false);
    }

    extern "C" fn moved_to_window(this: &Object, _: Sel) {
        unsafe { let () = msg_send![super (this, class!(UIView)), didMoveToWindow]; }
        IosApp::surface_frame(false);
    }
    
    fn on_touch(this: &Object, event: ObjcId, state: TouchState) {
        unsafe {
            let enumerator: ObjcId = msg_send![event, allTouches];
            let size: u64 = msg_send![enumerator, count];
            let enumerator: ObjcId = msg_send![enumerator, objectEnumerator];
            
            for touch_id in 0..size {
                let ios_touch: ObjcId = msg_send![enumerator, nextObject];
                let uid_obj: ObjcId = msg_send![ios_touch, estimationUpdateIndex];
                let uid: u64 = if uid_obj != nil {
                    msg_send![uid_obj, intValue]
                }
                else {
                    touch_id as u64
                };
                let p: NSPoint = msg_send![ios_touch, locationInView: this];
                with_ios_app(|app| app.update_touch(uid, dvec2(p.x, p.y), state));
            }
        }
    }
    
    extern "C" fn touches_began(this: &Object, _: Sel, _: ObjcId, event: ObjcId) {
        on_touch(this, event, TouchState::Start);
        IosApp::send_touch_update();
    }
    
    extern "C" fn touches_moved(this: &Object, _: Sel, _: ObjcId, event: ObjcId) {
        on_touch(this, event, TouchState::Move);
        IosApp::send_touch_update();
    }
    
    extern "C" fn touches_ended(this: &Object, _: Sel, _: ObjcId, event: ObjcId) {
        on_touch(this, event, TouchState::Stop);
        IosApp::send_touch_update();
    }
    
    extern "C" fn touches_canceled(this: &Object, _: Sel, _: ObjcId, event: ObjcId) {
        on_touch(this, event, TouchState::Stop);
        IosApp::send_touch_update();
    }
    
    unsafe {
        decl.add_method(sel!(isOpaque), yes as extern "C" fn(&Object, Sel) -> BOOL);
        decl.add_method(sel!(layoutSubviews), layout_subviews as extern "C" fn(&Object, Sel));
        decl.add_method(sel!(safeAreaInsetsDidChange), safe_area_changed as extern "C" fn(&Object, Sel));
        decl.add_method(sel!(traitCollectionDidChange:), traits_changed as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(didMoveToWindow), moved_to_window as extern "C" fn(&Object, Sel));
        decl.add_method(
            sel!(touchesBegan: withEvent:),
            touches_began as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(touchesMoved: withEvent:),
            touches_moved as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(touchesEnded: withEvent:),
            touches_ended as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(touchesCanceled: withEvent:),
            touches_canceled as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
    }
    
    return decl.register();
}
/// Defines a class that acts as the target "receiver" for the long press gesture recognizer's
/// "gesture recognized" action.
pub fn define_gesture_recognizer_handler() -> *const Class {
    let mut decl = ClassDecl::new("LongPressGestureRecognizerHandler", class!(NSObject)).unwrap();

    extern "C" fn handle_long_press_gesture(_this: &Object, _: Sel, gesture_recognizer: ObjcId, _: ObjcId) {
        unsafe {
            let state: i64 = msg_send![gesture_recognizer, state];
            // One might expect that we want to trigger on the "Recognized" or "Ended" state,
            // but that state is not triggered until the user lifts their finger.
            // We want to trigger on the "Began" state, which occurs only once the user has long-pressed
            // for a long-enough time interval to trigger the gesture (without having to lift their finger).
            if state == 1 { // UIGestureRecognizerStateBegan
                let view: ObjcId = msg_send![gesture_recognizer, view];
                let location_in_view: NSPoint = msg_send![gesture_recognizer, locationInView: view];
                // There's no way to get the touch event's UID from within a default gesture recognizer
                // (we'd have to fully implement our own). Since UID isn't used for long presses,
                // this isn't worth the effort.
                let uid = 0;
                IosApp::send_long_press(location_in_view, uid);
            }
            // Note: in `did_finish_launching_with_options()`, we set gesture recognizer's `cancelTouchesInView` property
            // to `NO`, so the content view continues receiving touch events.
            // Thus, we don't need to handle the UIGestureRecognizerStateChanged or UIGestureRecognizerStateEnded
            // states here, as they'll be handled by the `on_touch` function above, as normal.
        }
    }

    unsafe {
        decl.add_method(
            sel!(handleLongPressGesture: gestureRecognizer:),
            handle_long_press_gesture as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
    }

    return decl.register();
}

pub fn define_ios_timer_delegate() -> *const Class {
    
    extern "C" fn received_timer(_this: &Object, _: Sel, nstimer: ObjcId) {
        IosApp::send_timer_received(nstimer);
    }

    extern "C" fn executor_tick(_: &Object, _: Sel, _: ObjcId) {
        IosApp::do_callback(IosEvent::ExecutorTick);
    }
    
    extern "C" fn display_frame(_: &Object, _: Sel, _: ObjcId) {
        IosApp::surface_frame(true);
    }
    
    let superclass = class!(NSObject);
    let mut decl = ClassDecl::new("TimerDelegate", superclass).unwrap();
    
    // Add callback methods
    unsafe {
        decl.add_method(sel!(receivedTimer:), received_timer as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(executorTick:), executor_tick as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(displayFrame:), display_frame as extern "C" fn(&Object, Sel, ObjcId));
    }
    
    return decl.register();
}

pub fn define_input_delegate() -> *const Class {
    let mut decl = ClassDecl::new("MakepadInputDelegate", class!(NSObject)).unwrap();
    decl.add_protocol(Protocol::get("UITextViewDelegate").unwrap());

    fn get_height_delta(notif: ObjcId) -> f64 {
        unsafe {
            let info: ObjcId = msg_send![notif, userInfo];
            let obj: ObjcId = msg_send![info, objectForKey: UIKeyboardFrameBeginUserInfoKey];
            let begin: NSRect = msg_send![obj, CGRectValue];
            let obj: ObjcId = msg_send![info, objectForKey: UIKeyboardFrameEndUserInfoKey];
            let end: NSRect = msg_send![obj, CGRectValue];
            begin.origin.y - end.origin.y
        }
    }
    fn get_curve_duration(notif: ObjcId) -> (f64, Ease) {
        unsafe {
            let info: ObjcId = msg_send![notif, userInfo];
            let obj: ObjcId = msg_send![info, objectForKey: UIKeyboardAnimationDurationUserInfoKey];
            let duration: f64 = msg_send![obj, doubleValue];
            let obj: ObjcId = msg_send![info, objectForKey: UIKeyboardAnimationCurveUserInfoKey];
            let curve: i64 = msg_send![obj, intValue];
            
            let ease = match curve >> 16 {
                0 => Ease::Bezier { // this is not the right curve.
                    cp0: 0.25,
                    cp1: 0.1,
                    cp2: 0.25,
                    cp3: 0.1
                }, //::UIViewAnimationOptionCurveEaseInOut = 0 << 16,
                1 => Ease::InExp, //UIViewAnimationOptionCurveEaseIn = 1 << 16,
                2 => Ease::OutExp, //UIViewAnimationOptionCurveEaseOut = 2 << 16,
                _ => Ease::Linear //UIViewAnimationOptionCurveLinear = 3 << 16,
            };
            (duration, ease)
        }
    }
    
    extern "C" fn keyboard_did_change_frame(_: &Object, _: Sel, _notif: ObjcId) {
        IosApp::surface_frame(false);
    }
    
    extern "C" fn keyboard_will_change_frame(_: &Object, _: Sel, _notif: ObjcId) {
        IosApp::surface_frame(false);
    }
    
    extern "C" fn keyboard_will_hide(_: &Object, _: Sel, notif: ObjcId) {
        let height = get_height_delta(notif);
        let (duration, ease) = get_curve_duration(notif);
        let time = with_ios_app(|app| app.time_now());
        IosApp::defer_callback(IosEvent::VirtualKeyboard(VirtualKeyboardEvent::WillHide {
            time,
            ease,
            height: -height,
            duration
        }));
    }
    
    extern "C" fn keyboard_did_hide(_: &Object, _: Sel, _notif: ObjcId) {
        let time = with_ios_app(|app| app.time_now());
        IosApp::defer_callback(IosEvent::VirtualKeyboard(VirtualKeyboardEvent::DidHide { time }));
    }
    extern "C" fn keyboard_will_show(_: &Object, _: Sel, notif: ObjcId) {
        let height = get_height_delta(notif);
        let (duration, ease) = get_curve_duration(notif);
        let time = with_ios_app(|app| app.time_now());
        IosApp::defer_callback(IosEvent::VirtualKeyboard(VirtualKeyboardEvent::WillShow {
            time,
            height,
            ease,
            duration
        }));
    }
    extern "C" fn keyboard_did_show(_: &Object, _: Sel, notif: ObjcId) {
        let height = get_height_delta(notif);
        let time = with_ios_app(|app| app.time_now());
        IosApp::defer_callback(IosEvent::VirtualKeyboard(VirtualKeyboardEvent::DidShow { time, height }));
    }
    
    unsafe {
        decl.add_method(sel!(keyboardDidChangeFrame:), keyboard_did_change_frame as extern "C" fn(&Object, Sel, ObjcId),);
        decl.add_method(sel!(keyboardWillChangeFrame:), keyboard_will_change_frame as extern "C" fn(&Object, Sel, ObjcId),);
        decl.add_method(sel!(keyboardWillShow:), keyboard_will_show as extern "C" fn(&Object, Sel, ObjcId),);
        decl.add_method(sel!(keyboardDidShow:), keyboard_did_show as extern "C" fn(&Object, Sel, ObjcId),);
        decl.add_method(sel!(keyboardWillHide:), keyboard_will_hide as extern "C" fn(&Object, Sel, ObjcId),);
        decl.add_method(sel!(keyboardDidHide:), keyboard_did_hide as extern "C" fn(&Object, Sel, ObjcId),);
        decl.add_method(sel!(textViewDidChange:), ios_text_input::text_changed as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(textViewDidChangeSelection:), ios_text_input::text_changed as extern "C" fn(&Object, Sel, ObjcId));
        decl.add_method(sel!(textViewDidEndEditing:), ios_text_input::text_ended as extern "C" fn(&Object, Sel, ObjcId));
    }
    return decl.register();
}
