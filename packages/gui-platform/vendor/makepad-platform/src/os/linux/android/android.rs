use std::cell::{Cell, RefCell};

#[allow(unused)]
use makepad_jni_sys as jni_sys;
use crate::event::LongPressEvent;

use {
    std::rc::Rc,
    std::ffi::CString,
    //std::os::raw::{c_void},
    std::time::{Duration, Instant},
    super::super::android_frame::{FrameClock, Wait},
    super::super::android_input::{Admission, Mirror},
    std::sync::{mpsc},
    std::collections::HashMap,
    jni_sys::jobject,
    self::super::{
        android_media::CxAndroidMedia,
        android_jni::{self, *},
        android_keycodes::android_to_makepad_key_code,
        super::egl_sys::{self, LibEgl},
        super::libc_sys,
        ndk_sys,
        
    },
    self::super::super::{
        openxr::{CxOpenXr, CxOpenXrOptions},
        egl_damage::{EglWindowDamage, Surface},
        gl_sys::LibGl,
        //libc_sys,
    },
    crate::{
        cx_api::{CxOsOp, CxOsApi, OpenUrlInPlace},
        cx_stdin::PollTimers,
        makepad_math::*,
        makepad_live_id::*,
        //makepad_live_compiler::LiveFileChange,
        thread::SignalToUI,
        studio::{AppToStudio,GPUSample},
        event::{
            VirtualKeyboardEvent,
            NetworkResponseItem,
            NetworkResponse,
            HttpResponse,
            HttpError,
            //TouchPoint,
            TouchUpdateEvent,
            WindowGeomChangeEvent,
            //TimerEvent,
            TextInputEvent,
            TextClipboardEvent,
            TextActionCapabilities,
            KeyEvent,
            KeyModifiers,
            KeyCode,
            Event,
            WindowGeom,
            VideoPlaybackPreparedEvent,
            VideoTextureUpdatedEvent,
            VideoDecodingErrorEvent,
            VideoPlaybackCompletedEvent,
            VideoPlaybackResourcesReleasedEvent,
            //HttpRequest,
            //HttpMethod,
        },
        //web_socket::WebSocket,
        window::CxWindowPool,
        pass::CxPassParent,
        cx::{Cx, OsType},
        gpu_info::GpuPerformance,
        os::cx_native::EventFlow,
        pass::PassId,
        web_socket::WebSocketMessage,
    },
    makepad_http::websocket::ServerWebSocket as WebSocketImpl,
    makepad_http::websocket::ServerWebSocketMessage as WebSocketMessageImpl
};

/*
fn android_debug_log(msg:&str){
    use std::ffi::c_int;
    extern "C" { 
        pub fn __android_log_write(prio: c_int, tag: *const u8, text: *const u8) -> c_int;
    }
    let msg = format!("{}\0", msg);
    unsafe{__android_log_write(3, "Makepad\0".as_ptr(), msg.as_ptr())};
}*/

impl Cx {

    /// Block on real messages and the next model timer between frames.
    pub fn main_loop(&mut self, from_java_rx: mpsc::Receiver<FromJavaMessage>) {
        self.gpu_info.performance = GpuPerformance::Tier1;

        self.call_event_handler(&Event::Startup);
        self.redraw_all();

        self.start_network_live_file_watcher();
        
        while !self.os.quit {
            if self.os.in_xr_mode{
                if self.openxr_render_loop(&from_java_rx){continue};
            }
            
            let now = Instant::now();
            let drawable = self.android_drawable();
            let interval = self.os.frame_source.as_ref().and_then(FrameSource::interval);
            // Video textures have no frame-ready wake; poll only in paint slots.
            let frame_pending = drawable && self.os.frame_clock.resumed
                && (!self.os.video_surfaces.is_empty() || self.android_needs_draw());
            let cap_delay = self.frame_pacer.interval().map(|_| self.frame_pacer.delay(now));
            let model_delay = self.android_model_delay(now, interval);
            let wait = self.os.frame_clock.wait(now, drawable, interval, frame_pending, cap_delay, model_delay);
            let message = match wait {
                Wait::Frame | Wait::Service => None,
                Wait::Timeout(delay) => match from_java_rx.recv_timeout(delay) {
                    Ok(msg) => Some(msg),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                },
                Wait::PostVsync => {
                    self.os.frame_source.as_ref().unwrap().request_vsync();
                    // Keep listening for model deadlines while this slot is reserved.
                    continue;
                }
                Wait::Message => {
                    let Ok(msg) = from_java_rx.recv() else { break };
                    Some(msg)
                }
            };
            // A lifecycle event queued behind the final vsync takes priority.
            // Conversely, a callback behind an input message must not be lost.
            let mut frame_ready = wait == Wait::Frame;
            for msg in message.into_iter().chain(from_java_rx.try_iter()) {
                frame_ready |= matches!(&msg, FromJavaMessage::RenderLoop);
                self.handle_message(msg);
            }
            if self.os.quit {
                break;
            }
            let active = self.os.frame_clock.resumed && self.android_drawable();
            if !active && wait != Wait::Service {
                continue;
            }
            let now = Instant::now();
            self.os.frame_clock.serviced(now);
            let paint = active && frame_ready && self.frame_pacer.delay(now).is_zero();
            self.handle_android_events(paint);
            if active {
                let dirty = self.android_needs_draw();
                if paint && (dirty || !self.os.video_surfaces.is_empty()) {
                    self.frame_pacer.record(now);
                    self.os.frame_clock.framed(now);
                    self.handle_drawing();
                } else if !dirty {
                    // IME and accessibility can change without dirtying a pass.
                    self.android_sync_after_events();
                }
            }
        }
        self.os.openxr.destroy_instance(
            &self.os.display.as_ref().unwrap().libgl
        ).ok();
        from_java_messages_clear()
    }
    
    fn android_model_delay(&self, now: Instant, interval: Option<Duration>) -> Option<Duration> {
        use crate::thread::{ACTION_SIGNAL, UI_SIGNAL};
        use std::sync::atomic::Ordering;

        if !self.platform_ops.is_empty() || UI_SIGNAL.load(Ordering::SeqCst)
            || ACTION_SIGNAL.load(Ordering::SeqCst) {
            return Some(Duration::ZERO);
        }
        self.os.timers.next_delay(now, self.os.frame_clock.zero_timer_delay(now, interval))
    }

    fn android_drawable(&self) -> bool {
        self.os.frame_source.is_some()
            && self.os.display.as_ref().is_some_and(|d| !d.surface.is_null())
    }

    pub(crate) fn handle_message(&mut self, msg: FromJavaMessage) {
        match msg {
            FromJavaMessage::SwitchedActivity(activity_handle, activity_thread_id)=>{
                self.os.frame_clock.resumed = false;
                // Java no longer forwards the old activity's SurfaceDestroyed.
                // Do not present to its retained window on the new Resume.
                self.set_android_window(egl_sys::null_mut());
                self.os.activity_thread_id = Some(activity_thread_id);
                self.os.accessibility_sent = None;
                self.android_resync_input();
                if self.os.in_xr_mode{
                    if let Err(e) = self.os.openxr.create_instance(activity_handle){
                        crate::error!("OpenXR init failed: {}", e);
                    }
                }
            },
            FromJavaMessage::FrameSource(source) => self.os.frame_source = Some(source),
            FromJavaMessage::RenderLoop => self.os.frame_clock.vsync_arrived(),
            FromJavaMessage::Wake => {}
            FromJavaMessage::BackPressed => {
                self.call_event_handler(&Event::BackPressed { handled: Cell::new(false)});
            }
            FromJavaMessage::AccessibilityEnabled(enabled) => {
                self.set_accessibility_enabled(enabled);
            }
            FromJavaMessage::AccessibilityAction { id, revision, action } => {
                if revision == self.accessibility_tree().revision() {
                    self.perform_accessibility_action(id, action);
                }
            }
            FromJavaMessage::SurfaceCreated {window} => self.set_android_window(window),
            FromJavaMessage::SurfaceDestroyed => {
                self.os.accessibility_sent = None;
                let owner = self.keyboard.text_selection;
                self.clear_text_selection(owner);
                self.clear_key_focus_if(owner);
                self.set_android_window(egl_sys::null_mut());
            },
            FromJavaMessage::SurfaceChanged {
                window,
                width,
                height,
            } => {
                self.set_android_window(window);
                
                self.os.display_size = dvec2(width as f64, height as f64);
                let window_id = CxWindowPool::id_zero();
                let window = &mut self.windows[window_id];
                let old_geom = window.window_geom.clone();
                
                let dpi_factor = window.dpi_override.unwrap_or(self.os.dpi_factor);
                let size = self.os.display_size / dpi_factor;
                window.window_geom = WindowGeom {
                    dpi_factor,
                    can_fullscreen: false,
                    xr_is_presenting: false,
                    is_fullscreen: true,
                    is_topmost: true,
                    position: dvec2(0.0, 0.0),
                    inner_size: size,
                    outer_size: size,
                };
                let new_geom = window.window_geom.clone();
                self.call_event_handler(&Event::WindowGeomChange(WindowGeomChangeEvent {
                    window_id,
                    new_geom,
                    old_geom
                }));
                if let Some(main_pass_id) = self.windows[window_id].main_pass_id {
                    self.redraw_pass_and_child_passes(main_pass_id);
                }
                self.redraw_all();
                self.os.first_after_resize = true;
            }
            FromJavaMessage::LongClick { abs, pointer_id, time } => {
                let window = &mut self.windows[CxWindowPool::id_zero()];
                let dpi_factor = window.dpi_override.unwrap_or(self.os.dpi_factor);
                let e = Event::LongPress(LongPressEvent {
                    abs: abs / dpi_factor,
                    uid: pointer_id,
                    window_id: CxWindowPool::id_zero(),
                    time,
                });
                self.call_event_handler(&e);
            }
            FromJavaMessage::Touch { mut touches, cancelled } => {
                let time = touches[0].time;
                let window = &mut self.windows[CxWindowPool::id_zero()];
                let dpi_factor = window.dpi_override.unwrap_or(self.os.dpi_factor);
                for touch in &mut touches {
                    // When the software keyboard shifted the UI in the vertical axis,
                    //we need to make the math here to keep touch events positions synchronized.
                    //if self.os.keyboard_visible {touch.abs.y += self.os.keyboard_panning_offset as f64};
                    //crate::log!("{} {:?} {} {}", time, touch.state, touch.uid, touch.abs);
                    touch.abs /= dpi_factor;
                }
                if cancelled {
                    self.fingers.cancel_touch_update(&touches);
                }
                self.fingers.process_touch_update_start(time, &touches);
                let e = Event::TouchUpdate(
                    TouchUpdateEvent {
                        time,
                        cancelled,
                        window_id: CxWindowPool::id_zero(),
                        touches,
                        modifiers: Default::default()
                    }
                );
                self.call_event_handler(&e);
                let e = if let Event::TouchUpdate(e) = e {e}else {panic!()};
                self.fingers.process_touch_update_end(&e.touches);
            }
            FromJavaMessage::TextEdit(edit) => {
                if self.has_key_focus(self.os.text_input.area) {
                    match self.os.text_input.mirror.receive(edit) {
                        Admission::Stale => {}
                        Admission::Resync => self.android_resync_input(),
                        Admission::Dispatch(edit) => self.android_dispatch_ime(edit),
                    }
                }
            }
            FromJavaMessage::TextApplied { session, revision, ended_composition } => {
                if self.has_key_focus(self.os.text_input.area) {
                    if let Some(edit) = self.os.text_input.mirror.applied(session, revision, ended_composition) {
                        self.android_dispatch_ime(edit);
                    }
                }
            }
            FromJavaMessage::EditorAction { session, revision, action, text } => {
                let input = &self.os.text_input;
                if session == input.mirror.session() && revision == input.mirror.revision()
                    && self.has_key_focus(input.area)
                    && !(input.traits.password && matches!(action, 1 | 2))
                    && !(input.traits.terminal && action == 2)
                {
                    self.android_dispatch_text_action(input.area, action, text);
                }
            }
            FromJavaMessage::TextSubmit { session, revision } => {
                // The UI thread queues the final composition snapshot first. A delayed
                // action must not submit another editor or a later Java revision.
                if self.os.text_input.traits.single_line
                    && session == self.os.text_input.mirror.session()
                    && revision == self.os.text_input.mirror.revision()
                    && self.has_key_focus(self.os.text_input.area)
                {
                    let event = Event::KeyDown(KeyEvent {
                        key_code: KeyCode::ReturnKey,
                        time: self.os.timers.time_now(),
                        ..Default::default()
                    });
                    self.call_event_handler(&event);
                }
            }
            FromJavaMessage::TextAction { token, action, text } => {
                self.android_text_action(token, action, text);
            }
            FromJavaMessage::Character {character} => {
                if let Some(character) = char::from_u32(character) {
                    let e = Event::TextInput(
                        TextInputEvent {
                            input: character.to_string(),
                            replace_last: false,
                            was_paste: false,
                        }
                    );
                    self.call_event_handler(&e);
                }
            }
            FromJavaMessage::KeyDown {keycode, meta_state, session} => {
                if session != 0 && (session != self.os.text_input.mirror.session()
                    || !self.has_key_focus(self.os.text_input.area)) { return; }
                let e: Event;
                let makepad_keycode = android_to_makepad_key_code(keycode);
                if !makepad_keycode.is_unknown() {
                    let control = meta_state & ANDROID_META_CTRL_MASK != 0;
                    let alt = meta_state & ANDROID_META_ALT_MASK != 0;
                    let shift = meta_state & ANDROID_META_SHIFT_MASK != 0;
                    if makepad_keycode == KeyCode::Back {
                        self.call_event_handler(&Event::BackPressed { handled: Cell::new(false)});
                    }

                    e = Event::KeyDown(
                        KeyEvent {
                            key_code: makepad_keycode,
                            is_repeat: false,
                            modifiers: KeyModifiers {shift, control, alt, logo: meta_state & ANDROID_META_META_MASK != 0},
                            time: self.os.timers.time_now()
                        }
                    );
                    self.call_event_handler(&e);
                }
            }
            FromJavaMessage::KeyUp {keycode, meta_state} => {
                let makepad_keycode = android_to_makepad_key_code(keycode);
                let control = meta_state & ANDROID_META_CTRL_MASK != 0;
                let alt = meta_state & ANDROID_META_ALT_MASK != 0;
                let shift = meta_state & ANDROID_META_SHIFT_MASK != 0;

                let e = Event::KeyUp(
                    KeyEvent {
                        key_code: makepad_keycode,
                        is_repeat: false,
                        modifiers: KeyModifiers {shift, control, alt, logo: meta_state & ANDROID_META_META_MASK != 0},
                        time: self.os.timers.time_now()
                    }
                );
                self.call_event_handler(&e);
            }
            FromJavaMessage::ResizeTextIME {keyboard_height, is_open} => {
                let keyboard_height = (keyboard_height as f64) / self.os.dpi_factor;
                let was_open = self.os.keyboard_visible;
                self.os.keyboard_visible = is_open;
                if !is_open {
                    self.os.keyboard_closed = keyboard_height;
                }
                if is_open {
                    self.call_event_handler(&Event::VirtualKeyboard(VirtualKeyboardEvent::DidShow {
                        height: keyboard_height - self.os.keyboard_closed,
                        time: self.os.timers.time_now()
                    }))
                }
                else if was_open {
                    // This is an observed dismissal, not another hide request.
                    self.os.ime_show_pending = false;
                    self.os.ime_show_requested = false;
                    self.keyboard.set_text_ime_dismissed();
                    self.platform_ops.retain(|op| !matches!(op, CxOsOp::ShowTextIME(..)));
                    self.call_event_handler(&Event::VirtualKeyboard(VirtualKeyboardEvent::DidHide {
                        time: self.os.timers.time_now()
                    }))
                }
            }
            FromJavaMessage::HttpResponse {request_id, metadata_id, status_code, headers, body} => {
                let e = Event::NetworkResponses(vec![
                    NetworkResponseItem {
                        request_id: LiveId(request_id),
                        response: NetworkResponse::HttpResponse(HttpResponse::new(
                            LiveId(metadata_id),
                            status_code,
                            headers,
                            Some(body)
                        ))
                    }
                ]);
                self.call_event_handler(&e);
            }
            FromJavaMessage::HttpRequestError {request_id, metadata_id, error, ..} => {
                let e = Event::NetworkResponses(vec![
                    NetworkResponseItem {
                        request_id: LiveId(request_id),
                        response: NetworkResponse::HttpRequestError(HttpError{
                            message: error,
                            metadata_id: LiveId(metadata_id)
                        })
                    }
                ]);
                self.call_event_handler(&e);
            }
            FromJavaMessage::WebSocketMessage {message, sender} => {
                let ws_message_parser = self.os.websocket_parsers.entry(sender.0).or_insert_with(||  WebSocketImpl::new());
                ws_message_parser.parse(&message, | result | {
                    match result {
                        Ok(WebSocketMessageImpl::Text(text_msg)) => {
                            let message = WebSocketMessage::String(text_msg.to_string());
                            sender.1.send(message).unwrap();
                        },
                        Ok(WebSocketMessageImpl::Binary(data)) => {
                            let message = WebSocketMessage::Binary(data.to_vec());
                            sender.1.send(message).unwrap();
                        },
                        Err(e) => {
                            println!("Websocket message parse error {:?}", e);
                        },
                        _ => ()
                    }
                });
            }
            FromJavaMessage::WebSocketClosed {sender} => {
                self.os.websocket_parsers.remove(&sender.0);
                let message = WebSocketMessage::Closed;
                sender.1.send(message).ok();
            }
            FromJavaMessage::WebSocketError {error, sender} => {
                self.os.websocket_parsers.remove(&sender.0);
                let message = WebSocketMessage::Error(error);
                sender.1.send(message).ok();
            }
            FromJavaMessage::MidiDeviceOpened {name, midi_device} => {
                self.os.media.android_midi().lock().unwrap().midi_device_opened(name, midi_device);
            }
            FromJavaMessage::VideoPlaybackPrepared {video_id, video_width, video_height, duration, surface_texture} => {
                let e = Event::VideoPlaybackPrepared(
                    VideoPlaybackPreparedEvent {
                        video_id: LiveId(video_id),
                        video_width,
                        video_height,
                        duration,
                    }
                );

                self.os.video_surfaces.insert(LiveId(video_id), surface_texture);
                self.call_event_handler(&e);
            },
            FromJavaMessage::VideoPlaybackCompleted {video_id} => {
                let e = Event::VideoPlaybackCompleted(
                    VideoPlaybackCompletedEvent {
                        video_id: LiveId(video_id)
                    }
                );
                self.call_event_handler(&e);
            },
            FromJavaMessage::VideoPlayerReleased {video_id} => {
                if let Some(decoder_ref) = self.os.video_surfaces.remove(&LiveId(video_id)) {
                    unsafe {
                        let env = attach_jni_env();
                        android_jni::to_java_cleanup_video_decoder_ref(env, decoder_ref);
                    }
                }

                let e = Event::VideoPlaybackResourcesReleased(
                    VideoPlaybackResourcesReleasedEvent {
                        video_id: LiveId(video_id)
                    }
                );
                self.call_event_handler(&e);
            },
            FromJavaMessage::VideoDecodingError {video_id, error} => {
                let e = Event::VideoDecodingError(
                    VideoDecodingErrorEvent {
                        video_id: LiveId(video_id),
                        error,
                    }
                );
                self.call_event_handler(&e);
            },
            FromJavaMessage::Pause => {
                self.os.frame_clock.resumed = false;
                self.call_event_handler(&Event::Pause);
            }
            FromJavaMessage::Resume => {
                self.os.frame_clock.resumed = true;
                self.os.frame_clock.reset_frame();
                self.frame_pacer.reset();
                if self.os.fullscreen {
                    unsafe {
                        let env = attach_jni_env();
                        android_jni::to_java_set_full_screen(env, true);
                    }
                }
                self.redraw_all();
                self.reinitialise_media();
                self.call_event_handler(&Event::Resume);
            }

            FromJavaMessage::Start => {
                self.call_event_handler(&Event::Foreground);
                
            }
            FromJavaMessage::Stop => {
                self.os.frame_clock.resumed = false;
                self.call_event_handler(&Event::Background);
            }
            FromJavaMessage::Destroy => {
                if !self.os.ignore_destroy{
                    self.call_event_handler(&Event::Shutdown);
                    self.os.quit = true;
                }
                
                self.os.ignore_destroy = false;
            }
            FromJavaMessage::WindowFocusChanged { has_focus } => {
                if has_focus {
                    self.call_event_handler(&Event::AppGotFocus);
                } else {
                    self.call_event_handler(&Event::AppLostFocus);
                }
            }
            FromJavaMessage::Init(_) => {
            }
        }
    }

    fn set_android_window(&mut self, window: *mut ndk_sys::ANativeWindow) {
        let error = unsafe { self.os.display.as_mut().unwrap().set_window(window) };
        if error == Some(egl_sys::EGL_CONTEXT_LOST) {
            self.invalidate_android_context();
        }
        self.restore_android_surface();
    }

    fn invalidate_android_context(&mut self) {
        let display = self.os.display.as_mut().unwrap();
        unsafe { let _ = display.destroy_surface(); }
        if self.os.openxr.session.is_some() {
            // Drop the XR session bound to the lost EGL context before creating
            // another one. No context is current when releasing its old names.
            let _ = self.os.openxr.destroy_instance(&display.libgl);
        }
        unsafe { display.destroy_context(); }
        // Producer-owned video surfaces cannot be read with the new context.
        // Stop those decoders; normal TextureHandleReady supplies new GL names.
        if !self.os.video_surfaces.is_empty() {
            let env = unsafe { attach_jni_env() };
            for (id, decoder) in self.os.video_surfaces.drain() {
                unsafe {
                    android_jni::to_java_cleanup_video_playback_resources(env, id);
                    android_jni::to_java_cleanup_video_decoder_ref(env, decoder);
                }
            }
        }
        self.invalidate_gl_resources();
        // Icon render targets have no CPU pixel copy. Invalidate their UVs
        // on every context loss, including swap failures without a resize.
        self.call_event_handler(&Event::ClearAtlasses);
    }

    fn restore_android_surface(&mut self) {
        let display = self.os.display.as_mut().unwrap();
        if display.window.is_null() || !display.surface.is_null() {
            return;
        }
        let mut result = unsafe { display.create_surface() };
        if result == Err(egl_sys::EGL_CONTEXT_LOST) {
            self.invalidate_android_context();
            result = unsafe { self.os.display.as_mut().unwrap().create_surface() };
            if result == Err(egl_sys::EGL_CONTEXT_LOST) {
                self.invalidate_android_context();
            }
        }
        if let Err(error) = result {
            // An Android callback may have been queued while the drawable was
            // being destroyed. Wait for the next native window notification.
            crate::warning!("Cannot bind Android EGL surface (EGL error {error:#x}); waiting for a new native window");
            return;
        }
        self.os.frame_clock.reset_frame();
        self.frame_pacer.reset();
        self.redraw_all();
        let display = self.os.display.as_ref().unwrap();
        super::super::opengl::record_gl_renderer(&mut self.gpu_info, &display.libgl, &display.libegl, display.egl_display);
        if self.os.in_xr_mode && self.os.openxr.session.is_none() {
            if self.os.openxr.instance.is_none() {
                let activity = makepad_android_state::get_activity();
                if let Err(error) = self.os.openxr.create_instance(activity) {
                    crate::error!("OpenXR init failed: {error}");
                    return;
                }
            }
            if let Err(error) = self.os.openxr.create_session(display, CxOpenXrOptions {
                buffer_scale: 1.5, multisamples: 4, remove_hands_from_depth: false,
            }, &self.os_type) {
                crate::error!("OpenXR create_xr_session failed: {error}");
            }
        }
    }

    fn handle_egl_swap_failure(&mut self, pass_id: PassId) {
        let display = self.os.display.as_mut().unwrap();
        let error = unsafe { (display.libegl.eglGetError.unwrap())() };
        crate::warning!("Android EGL present failed: {error:#x}");
        match error {
            egl_sys::EGL_CONTEXT_LOST => self.invalidate_android_context(),
            egl_sys::EGL_BAD_SURFACE => {
                if unsafe { display.destroy_surface() } == Some(egl_sys::EGL_CONTEXT_LOST) {
                    self.invalidate_android_context();
                }
            }
            _ => {
                // Don't repeatedly rasterize against an unusable surface.
                if unsafe { display.destroy_surface() } == Some(egl_sys::EGL_CONTEXT_LOST) {
                    self.invalidate_android_context();
                }
                self.repaint_pass(pass_id);
                return;
            }
        }
        self.repaint_pass(pass_id);
        self.restore_android_surface();
    }

    fn android_needs_draw(&self) -> bool {
        !self.new_next_frames.is_empty() || self.need_redrawing()
            || self.demo_time_repaint || self.any_passes_dirty()
    }

    pub(crate) fn handle_drawing(&mut self) {
        // SurfaceDestroyed unbinds the EGL context, but a queued RenderLoop can
        // still arrive. Do not consume redraws/next frames or cache GPU objects
        // from no-context GL calls; SurfaceCreated/Changed makes it current again.
        if !self.os.display.as_ref().is_some_and(|display| !display.surface.is_null()) {
            return;
        }
        if self.android_needs_draw() {
            if !self.new_next_frames.is_empty() {
                self.call_next_frame_event(self.os.timers.time_now());
            }
            if self.need_redrawing() {
                self.call_draw_event();
                self.opengl_compile_shaders();
            }

            if self.os.first_after_resize {
                self.os.first_after_resize = false;
                self.redraw_all();
            }

            self.handle_repaint();
        }
        self.android_sync_after_events();
    }

    fn android_sync_after_events(&mut self) {
        // A blur may be followed by another editor during this draw. Only hide
        // after that editor has had a chance to publish its native input state.
        let editor_area = self.os.text_input.area;
        if editor_area != crate::area::Area::Empty
            && (!editor_area.is_valid(self) || !self.has_key_focus(editor_area)) {
            self.android_clear_text_input(editor_area);
        }
        if self.os.ime_blur_pending {
            self.hide_text_ime();
        }
        self.android_sync_text_actions();
        // Publish logical geometry at the surface's actual (possibly overridden) density.
        if self.accessibility_enabled() {
            let dpi = self.windows[CxWindowPool::id_zero()].window_geom.dpi_factor;
            let stamp = (self.accessibility_tree().revision(), dpi);
            if self.os.accessibility_sent != Some(stamp) {
                unsafe { to_java_accessibility_tree(self.accessibility_tree(), dpi) };
                self.os.accessibility_sent = Some(stamp);
            }
        } else {
            // Java drops the provider immediately when its service detaches.
            self.os.accessibility_sent = None;
        }
    }

    /// Processes events that need to be checked regularly, regardless of incoming messages.
    /// This includes timers, signals, video updates, live edits, and platform operations.
    pub(crate) fn handle_other_events(&mut self) {
        // OpenXR supplies its own frame clock.
        self.handle_android_events(true);
    }

    fn handle_android_events(&mut self, update_video: bool) {
        // Honor cancellations queued by input/lifecycle events before dispatch.
        self.os.timers.apply_android_ops(&mut self.platform_ops);
        for event in self.os.timers.get_dispatch() {
            self.call_event_handler(&event);
        }
    
        // Signals
        if SignalToUI::check_and_clear_ui_signal() {
            self.handle_media_signals();
            self.call_event_handler(&Event::Signal);
        }
        if SignalToUI::check_and_clear_action_signal() {
            self.handle_action_receiver();
        }

        // Video updates
        if update_video {
            for video_id in self.get_video_updates() {
                self.call_event_handler(&Event::VideoTextureUpdated(VideoTextureUpdatedEvent { video_id }));
            }
        }

        // Live edits
        if self.handle_live_edit() {
            self.call_event_handler(&Event::LiveEdit);
            self.redraw_all();
        }

        // Platform operations
        self.handle_platform_ops();
    }

    fn get_video_updates(&mut self) -> Vec<LiveId> {
        // A paused activity can retain its surface. Do not touch video textures.
        if !self.os.frame_clock.resumed || !self.android_drawable() {
            return Vec::new();
        }
        let mut videos_to_update = Vec::new();
        for (live_id, surface_texture) in self.os.video_surfaces.iter_mut() {
                unsafe {
                    let env = attach_jni_env();
                    let updated = android_jni::to_java_update_tex_image(env, *surface_texture);
                    if updated {
                        videos_to_update.push(*live_id);
                    }
                }
        }
        videos_to_update
    }

    pub fn android_entry<F>(activity: *const std::ffi::c_void, startup: F) where F: FnOnce() -> Box<Cx> + Send + 'static {
        let activity_thread_id = unsafe { libc_sys::gettid() as u64 };
        let activity_handle = unsafe {android_jni::fetch_activity_handle(activity)};
        
        let already_running = android_jni::from_java_messages_already_set();
        
        if already_running{
            android_jni::jni_update_activity(activity_handle);
            // maybe send activity update?
            android_jni::send_from_java_message(FromJavaMessage::SwitchedActivity(
                activity_handle, activity_thread_id
            ));
            
            return
        }
        
        let (from_java_tx, from_java_rx) = mpsc::channel();
        
        std::panic::set_hook(Box::new(|info| {
            crate::log!("Custom panic hook: {}", info);
        }));
        
        android_jni::jni_set_activity(activity_handle);
        android_jni::jni_set_from_java_tx(from_java_tx);
                        
        // lets start a thread
        std::thread::spawn(move || {
                        
            // SAFETY: This attaches the current thread to the JVM. It's safe as long as we're in the correct thread.
            unsafe {attach_jni_env()};
            let mut cx = startup();
            cx.android_load_dependencies();
            let libegl = LibEgl::try_load().expect("Cant load LibEGL");
            
            cx.os.activity_thread_id = Some(activity_thread_id);
            cx.os.render_thread_id = Some(unsafe { libc_sys::gettid() as u64 });
            
            let window = loop {
                // Here use blocking method `recv` to reduce CPU usage during cold start.
                match from_java_rx.recv() {
                    Ok(FromJavaMessage::Init(params)) => {
                        cx.os.dpi_factor = params.density;
                        cx.os_type = OsType::Android(params);
                    }
                    Ok(FromJavaMessage::AccessibilityEnabled(enabled)) => {
                        cx.set_accessibility_enabled(enabled);
                    }
                    // onResume and clock initialization normally precede the
                    // very first SurfaceChanged, before the app has started.
                    Ok(FromJavaMessage::FrameSource(source)) => cx.os.frame_source = Some(source),
                    Ok(FromJavaMessage::Resume) => cx.os.frame_clock.resumed = true,
                    Ok(FromJavaMessage::Pause | FromJavaMessage::Stop) => cx.os.frame_clock.resumed = false,
                    Ok(FromJavaMessage::SurfaceCreated { window }) if !window.is_null() => unsafe {
                        // Startup waits for SurfaceChanged (the first dimensions).
                        ndk_sys::ANativeWindow_release(window);
                    },
                    Ok(FromJavaMessage::SurfaceChanged {
                        window,
                        width,
                        height,
                    }) => {
                        cx.os.display_size = dvec2(width as f64, height as f64);
                        break window;
                    }
                    _=>()
                }
            };
            
            let (egl_context, egl_config, egl_display) = unsafe {
                egl_sys::create_egl_context(&libegl, egl_sys::null_mut())
                    .expect("Cannot create Android EGL context")
            };
            
            // SAFETY: This is loading OpenGL function pointers. It's safe as long as we have a valid EGL context.
            let libgl = LibGl::try_load(| s | {
                for s in s{
                    let s = CString::new(*s).unwrap();
                    let p = unsafe{libegl.eglGetProcAddress.unwrap()(s.as_ptr())};
                    if !p.is_null(){
                        return p
                    }
                }
                0 as _
            }).expect("Cant load openGL functions");
            

            cx.os.display = Some(CxAndroidDisplay {
                libegl,
                libgl,
                egl_display,
                egl_config,
                egl_context,
                surface: egl_sys::EGL_NO_SURFACE,
                window: egl_sys::null_mut(),
                damage: EglWindowDamage::default(),
            });
            cx.set_android_window(window);
            
            cx.main_loop(from_java_rx);
            cx.stop_studio_websocket();
            
            let mut display = cx.os.display.take().unwrap();
            unsafe {
                display.set_window(egl_sys::null_mut());
                display.destroy_context();
                (display.libegl.eglTerminate.unwrap())(display.egl_display);
            }
            // PSESS: the loop only quits on the live activity's final destroy.
            // Process-wide state (the platform handle, JNI registrations, the
            // render loop) is single-start, so instead of restarting a Cx in
            // this process, release the app and end the process; the next
            // launch gets a fresh one.
            drop(cx);
            std::process::exit(0);
        });
    }


    pub fn start_network_live_file_watcher(&mut self) {

        /*
        log!("WATCHING NETWORK FOR FILE WATCHER");
        let studio_uid: Option<&'static str> = std::option_env!("MAKEPAD_STUDIO_UID");
        if studio_uid.is_none(){
            return
        }
        let studio_uid:u64 = studio_uid.unwrap().parse().unwrap_or(0);
        std::thread::spawn(move || {
            let discovery = UdpSocket::bind("0.0.0.0:41533").unwrap();
            discovery.set_read_timeout(Some(Duration::new(0, 1))).unwrap();
            discovery.set_broadcast(true).unwrap();

            let mut other_uid = [0u8; 8];
            let mut host_addr = None;
            // nonblockingly (timeout=1ns) check our discovery socket for peers
            'outer: loop{
                while let Ok((_, mut addr)) = discovery.recv_from(&mut other_uid) {
                    let recv_uid = u64::from_be_bytes(other_uid);
                    log!("GOT ADDR {} {}",studio_uid, recv_uid);
                    if studio_uid == recv_uid {
                        // we found our host. lets connect to it
                        host_addr = Some(addr);
                        break 'outer;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let host_addr = host_addr.unwrap();
            // ok we can connect
            log!("WE CAN CONNECT {:?}", host_addr);
        });*/
    }

    pub fn android_load_dependencies(&mut self) {
        for (path, dep) in &mut self.dependencies {
            if let Some(data) = unsafe {to_java_load_asset(path)} {
                dep.data = Some(Ok(Rc::new(data)))
            }
            else {
                let message = format!("cannot load dependency {}", path);
                crate::error!("Android asset failed: {}", message);
                dep.data = Some(Err(message));
            }
        }
    }

    pub fn draw_pass_to_fullscreen(
        &mut self,
        pass_id: PassId,
    ) {
        if self.setup_render_pass(pass_id).is_none() {
            return;
        }
        let size = [self.os.display_size.x as i32, self.os.display_size.y as i32];
        let clear = self.gl_window_clear(pass_id);
        let display = self.os.display.as_mut().unwrap();
        let mut damage = std::mem::take(&mut display.damage);
        let mut frame = damage.prepare(&self.os.display.as_ref().unwrap().egl_surface(), self, pass_id, size, clear);
        damage.render(self, pass_id, clear, &mut frame);
        let display = self.os.display.as_mut().unwrap();
        let presented = damage.present(&display.egl_surface(), frame);
        display.damage = damage;
        if !presented {
            self.handle_egl_swap_failure(pass_id);
        }
    }

    pub (crate) fn handle_repaint(&mut self) {
        let trace_start = self.frame_trace.as_ref().map(|_| std::time::Instant::now());
        let mut passes_todo = Vec::new();
        self.compute_pass_repaint_order(&mut passes_todo);
        self.repaint_id += 1;
        for pass_id in &passes_todo {
            self.passes[*pass_id].set_time(self.os.timers.time_now() as f32);
            match self.passes[*pass_id].parent.clone() {
                CxPassParent::Xr=>{
                    // cant happen
                }
                CxPassParent::Window(_) => {
                    //let window = &self.windows[window_id];
                    let start = self.seconds_since_app_start();
                    self.draw_pass_to_fullscreen(*pass_id);
                    let end = self.seconds_since_app_start(); 
                    Cx::send_studio_message(AppToStudio::GPUSample(GPUSample{
                        start, end 
                    }));
                    if self.os.display.as_ref().unwrap().surface.is_null() {
                        break;
                    }
                }
                CxPassParent::Pass(_) => {
                    //let dpi_factor = self.get_delegated_dpi_factor(parent_pass_id);
                    self.draw_pass_to_texture(*pass_id, None);
                },
                CxPassParent::None => {
                    self.draw_pass_to_texture(*pass_id, None);
                }
            }
        }
        if let (Some(trace), Some(start)) = (&self.frame_trace, trace_start) {
            trace.render(passes_todo.len(), start.elapsed());
        }
    }

    fn handle_platform_ops(&mut self) -> EventFlow {
        self.os.timers.apply_android_ops(&mut self.platform_ops);
        while let Some(op) = self.platform_ops.pop() {
            match op {
                CxOsOp::CreateWindow(window_id) => {
                    let window = &mut self.windows[window_id];
                    let dpi_factor = window.dpi_override.unwrap_or(self.os.dpi_factor);
                    let size = self.os.display_size / dpi_factor;
                    window.window_geom = WindowGeom {
                        dpi_factor,
                        can_fullscreen: false,
                        xr_is_presenting: false,
                        is_fullscreen: true,
                        is_topmost: true,
                        position: dvec2(0.0, 0.0),
                        inner_size: size,
                        outer_size: size,
                    };
                    window.is_created = true;
                    //let ret = unsafe{ndk_sys::ANativeWindow_setFrameRate(self.os.display.as_ref().unwrap().window, 120.0, 0)};
                    //crate::log!("{}",ret);
                    let new_geom = window.window_geom.clone();
                    let old_geom = window.window_geom.clone();
                    self.call_event_handler(&Event::WindowGeomChange(WindowGeomChangeEvent {
                        window_id,
                        new_geom,
                        old_geom
                    }));
                    // Window creation can enqueue a new batch while we're draining.
                    self.os.timers.apply_android_ops(&mut self.platform_ops);
                },
                CxOsOp::ShowTextIME(_area, _pos) => {
                    // ShowTextIME is queued only for a new focus or explicit reopening.
                    unsafe {android_jni::to_java_show_keyboard(true);}
                },
                CxOsOp::HideTextIME => {
                    unsafe {android_jni::to_java_show_keyboard(false);}
                },
                CxOsOp::CopyToClipboard(content) => {
                    unsafe {android_jni::to_java_copy_to_clipboard(content);}
                },
                CxOsOp::HttpRequest {request_id, request} => {
                    unsafe {android_jni::to_java_http_request(request_id, request);}
                },
                CxOsOp::PrepareVideoPlayback(video_id, source, external_texture_id, autoplay, should_loop) => {
                    unsafe {
                        let env = attach_jni_env();
                        android_jni::to_java_prepare_video_playback(env, video_id, source, external_texture_id, autoplay, should_loop);
                    }
                },
                CxOsOp::BeginVideoPlayback(video_id) => {
                    unsafe {
                        let env = attach_jni_env();
                        android_jni::to_java_begin_video_playback(env, video_id);
                    }
                }
                CxOsOp::PauseVideoPlayback(video_id) => {
                    unsafe {
                        let env = attach_jni_env();
                        android_jni::to_java_pause_video_playback(env, video_id);
                    }
                },
                CxOsOp::ResumeVideoPlayback(video_id) => {
                    unsafe {
                        let env = attach_jni_env();
                        android_jni::to_java_resume_video_playback(env, video_id);
                    }
                },
                CxOsOp::MuteVideoPlayback(video_id) => {
                    unsafe {
                        let env = attach_jni_env();
                        android_jni::to_java_mute_video_playback(env, video_id);
                    }
                },
                CxOsOp::UnmuteVideoPlayback(video_id) => {
                    unsafe {
                        let env = attach_jni_env();
                        android_jni::to_java_unmute_video_playback(env, video_id);
                    }
                },
                CxOsOp::CleanupVideoPlaybackResources(video_id) => {
                    unsafe {
                        let env = attach_jni_env();
                        android_jni::to_java_cleanup_video_playback_resources(env, video_id);
                    }
                },
                CxOsOp::XrStartPresenting=>{
                    self.os.ignore_destroy = true;
                    if !self.os.in_xr_mode{
                        self.os.in_xr_mode = true;
                        unsafe {
                            let env = attach_jni_env();
                            android_jni::to_java_switch_activity(env);
                        }
                    }                        
                }
                CxOsOp::XrStopPresenting=>{
                    self.os.ignore_destroy = true;
                    if self.os.in_xr_mode{
                        self.os.in_xr_mode = false;
                        unsafe {
                            let env = attach_jni_env();
                            android_jni::to_java_switch_activity(env);
                        }
                    }       
                }
                CxOsOp::XrAdvertiseAnchor(anchor)=>{
                    self.os.openxr.advertise_anchor(anchor);
                }
                CxOsOp::XrSetLocalAnchor(anchor)=>{
                    self.os.openxr.set_local_anchor(anchor);
                }
                CxOsOp::XrDiscoverAnchor(id)=>{
                    self.os.openxr.discover_anchor(id);
                }
                CxOsOp::SetCursor(_)=>{
                    // no need
                },
                e=>{
                    crate::error!("Not implemented on this platform: CxOsOp::{:?}", e);
                }
            }
        }
        EventFlow::Poll
    }
}

impl CxOsApi for Cx {
    fn init_cx_os(&mut self) {
        self.live_registry.borrow_mut().package_root = Some("makepad".to_string());
        self.live_expand();
        self.live_scan_dependencies();
    }

    fn spawn_thread<F>(&mut self, f: F) where F: FnOnce() + Send + 'static {
        std::thread::spawn(f);
    }
    
    fn seconds_since_app_start(&self)->f64{
        Instant::now().duration_since(self.os.start_time).as_secs_f64()
    }
    
    fn open_url(&mut self, _url:&str, _in_place:OpenUrlInPlace){
        crate::error!("open_url not implemented on this platform");
    }
    
    fn in_xr_mode(&self)->bool{
        self.os.in_xr_mode
    }
    
    fn micro_zbias_step(&self)->f32{
        if self.os.in_xr_mode{
            -0.0001
        }
        else{
            0.00001
        }
    }
}

#[derive(Default)]
pub(crate) struct AndroidTextInput {
    pub area: crate::area::Area,
    editor: u64,
    mirror: Mirror,
    traits: EditorTraits,
}

#[cfg(test)]
mod android_ime_submit_tests {
    use super::*;
    use crate::area::{Area, RectArea};
    use super::super::super::android_input::{Edit, Inserted};

    fn android_os() -> OsType {
        OsType::Android(crate::cx::AndroidParams {
            cache_path: String::new(),
            density: 1.0,
            is_emulator: true,
            has_xr_mode: false,
            android_version: String::new(),
            build_number: String::new(),
            kernel_version: String::new(),
        })
    }

    #[test]
    fn submit_requires_current_single_line_editor_and_flushed_revision() {
        let received = Rc::new(RefCell::new(Vec::new()));
        let events = received.clone();
        let mut cx = Cx::new(Box::new(move |_, event| {
            match event {
                Event::TextIme(edit) => events.borrow_mut().push(edit.text.clone()),
                Event::KeyDown(key) if key.key_code == KeyCode::ReturnKey => {
                    events.borrow_mut().push("submit".into());
                }
                _ => {}
            }
        }));
        cx.os_type = android_os();
        let list = cx.draw_lists.alloc();
        let area = Area::Rect(RectArea { draw_list_id: list.id(), rect_id: 0, redraw_id: 1 });
        cx.keyboard.set_key_focus(area);
        cx.keyboard.cycle_key_focus_changed();
        cx.os.text_input.area = area;
        cx.os.text_input.traits.single_line = true;
        cx.os.text_input.mirror.publish("", (0, 0), true);
        let submit = |session, revision| FromJavaMessage::TextSubmit { session, revision };
        // Future/unflushed text cannot be submitted.
        cx.handle_message(submit(1, 1));
        assert!(received.borrow().is_empty());
        cx.handle_message(FromJavaMessage::TextEdit(Edit {
            session: 1, revision: 1, range: (0, 0),
            replacement: Some(Inserted { text: "/home/한".into(), units: 7 }),
            selection: (7, 7), composing: None,
        }));
        cx.handle_message(submit(0, 1));
        cx.handle_message(submit(1, 0));
        cx.os.text_input.traits.single_line = false;
        cx.handle_message(submit(1, 1));
        cx.os.text_input.traits.single_line = true;
        cx.keyboard.set_key_focus(Area::Empty);
        cx.keyboard.cycle_key_focus_changed();
        cx.handle_message(submit(1, 1));
        assert_eq!(&*received.borrow(), &["/home/한"]);
        cx.keyboard.set_key_focus(area);
        cx.keyboard.cycle_key_focus_changed();
        cx.handle_message(submit(1, 1));
        assert_eq!(&*received.borrow(), &["/home/한", "submit"]);
    }

    #[test]
    fn editor_clipboard_actions_respect_owner_password_and_native_paste() {
        let received = Rc::new(RefCell::new(Vec::new()));
        let events = received.clone();
        let mut cx = Cx::new(Box::new(move |_, event| {
            let mut events = events.borrow_mut();
            match event {
                Event::TextInput(text) => {
                    assert!(text.was_paste && !text.replace_last);
                    events.push(text.input.clone());
                }
                Event::TextCopy(_) => events.push("copy".into()),
                Event::TextCut(_) => events.push("cut".into()),
                Event::KeyDown(key) if key.modifiers.control => events.push(format!("{:?}", key.key_code)),
                _ => {}
            }
        }));
        cx.os_type = android_os();
        let list = cx.draw_lists.alloc();
        let area = Area::Rect(RectArea { draw_list_id: list.id(), rect_id: 0, redraw_id: 1 });
        cx.keyboard.set_key_focus(area);
        cx.keyboard.cycle_key_focus_changed();
        cx.os.text_input.area = area;
        cx.os.text_input.mirror.publish("", (0, 0), true);
        let action = |session, revision, action| FromJavaMessage::EditorAction {
            session, revision, action, text: (action == 3).then(|| "한😀\n".into()),
        };
        cx.os.text_input.traits.password = true;
        cx.handle_message(action(1, 0, 1));
        cx.handle_message(action(1, 0, 2));
        cx.handle_message(action(1, 1, 3));
        cx.os.text_input.traits.password = false;
        cx.os.text_input.traits.terminal = true;
        cx.os.text_input.mirror.publish("", (0, 0), true);
        cx.handle_message(action(1, 0, 3));
        cx.handle_message(action(2, 0, 2));
        let control = |session, keycode| FromJavaMessage::KeyDown { session, keycode, meta_state: 0x1000 };
        cx.handle_message(control(1, 31));
        assert!(received.borrow().is_empty());
        cx.handle_message(control(2, 31));
        cx.handle_message(control(2, 50));
        cx.handle_message(action(2, 0, 3));
        assert_eq!(&*received.borrow(), &["KeyC", "KeyV", "한😀\n"]);
    }
}

impl Cx {
    pub(crate) fn android_sync_text_actions(&mut self) {
        if let Some(request) = self.keyboard.text_actions {
            if !request.area.is_valid(self) || !self.has_key_focus(request.area)
                || self.keyboard.text_selection != request.area {
                self.keyboard.hide_text_actions(request.area);
            }
        }
        let dpi = self.windows[CxWindowPool::id_zero()].dpi_override.unwrap_or(self.os.dpi_factor);
        let request = self.keyboard.text_actions.and_then(|request| {
            let clip = request.area.clipped_rect(self);
            let rect = match request.anchor {
                crate::event::TextActionsAnchor::Rect(relative) => {
                    let mut origin = request.area.rect(self).pos;
                    if let Some(id) = request.area.draw_list_id() {
                        let list = &self.draw_lists[id];
                        if list.draw_list_has_clip {
                            origin += dvec2(list.draw_list_uniforms.view_shift.x as f64, list.draw_list_uniforms.view_shift.y as f64);
                        }
                    }
                    Some(relative.translate(origin))
                }
                crate::event::TextActionsAnchor::Area(area) => self.android_visible_text_action_rect(area),
            }?.clip((clip.pos, clip.pos + clip.size));
            (rect.size.x > 0.0 && rect.size.y > 0.0)
                .then_some((request.token, rect, request.capabilities, dpi))
        });
        if request.is_none() {
            if let Some(stale) = self.keyboard.text_actions {
                self.keyboard.hide_text_actions(stale.area);
            }
        }
        if self.os.text_actions_sent == request { return; }
        self.os.text_actions_sent = request;
        if let Some((token, rect, caps, dpi)) = request {
            let flags = caps.copy as i32 | ((caps.cut as i32) << 1)
                | ((caps.paste as i32) << 2) | ((caps.select_all as i32) << 3);
            unsafe { android_jni::to_java_text_actions(token, flags, rect, dpi); }
        } else {
            unsafe { android_jni::to_java_hide_text_actions(); }
        }
    }

    fn android_visible_text_action_rect(&self, area: crate::area::Area) -> Option<crate::makepad_math::Rect> {
        if !area.is_valid(self) { return None; }
        if let crate::area::Area::Instance(instance) = area {
            let item = &self.draw_lists[instance.draw_list_id].draw_items[instance.draw_item_id];
            let shader = item.draw_call()?.draw_shader;
            let stride = self.draw_shaders[shader.draw_shader_id].mapping.instances.total_slots;
            for index in 0..instance.instance_count {
                let part = crate::area::Area::Instance(crate::area::InstanceArea {
                    instance_offset: instance.instance_offset + index * stride,
                    instance_count: 1,
                    ..instance
                });
                let rect = part.clipped_rect(self);
                if rect.size.x > 0.0 && rect.size.y > 0.0 { return Some(rect); }
            }
            None
        } else {
            let rect = area.clipped_rect(self);
            (rect.size.x > 0.0 && rect.size.y > 0.0).then_some(rect)
        }
    }

    fn android_text_action(&mut self, token: u64, action: u32, text: Option<String>) {
        let Some(request) = self.keyboard.text_actions.filter(|request| {
            request.token == token && self.keyboard.text_selection == request.area
                && request.area.is_valid(self) && self.has_key_focus(request.area)
        }) else { return; };
        let caps = request.capabilities;
        let allowed = match action {
            0 => true,
            1 => caps.copy,
            2 => caps.cut,
            3 => caps.paste,
            4 => caps.select_all,
            _ => false,
        };
        if allowed { self.android_dispatch_text_action(request.area, action, text); }
    }

    fn android_resync_input(&mut self) {
        // A replaced connection cannot send finishComposingText for us.
        if self.has_key_focus(self.os.text_input.area) {
            if let Some(edit) = self.os.text_input.mirror.unmark() {
                self.android_dispatch_ime(edit);
            }
        }
        let input = &mut self.os.text_input;
        if input.area != crate::area::Area::Empty {
            unsafe { to_java_text_input(input.mirror.resync(), input.traits); }
        }
    }

    fn android_dispatch_ime(&mut self, edit: crate::event::TextImeEvent) {
        self.call_event_handler(&Event::TextIme(edit));
        let input = &mut self.os.text_input;
        if let Some(update) = input.mirror.finish() {
            unsafe { to_java_text_input(update, input.traits); }
        }
    }

    fn android_dispatch_text_action(&mut self, area: crate::area::Area, action: u32, text: Option<String>) {
        match action {
            0 => {}
            1 | 2 => {
                let response = Rc::new(RefCell::new(None));
                let clipboard = TextClipboardEvent { response: response.clone() };
                self.call_event_handler(&if action == 1 {
                    Event::TextCopy(clipboard)
                } else {
                    Event::TextCut(clipboard)
                });
                let selected = response.borrow_mut().take();
                if let Some(text) = selected.filter(|text| !text.is_empty()) {
                    unsafe { android_jni::to_java_copy_to_clipboard(text); }
                }
            }
            3 => {
                if let Some(input) = text.filter(|text| !text.is_empty()) {
                    self.call_event_handler(&Event::TextInput(TextInputEvent {
                        input, replace_last: false, was_paste: true,
                    }));
                }
            }
            4 => return self.call_event_handler(&Event::TextSelectAll),
            _ => return,
        }
        if self.text_actions_active(area) { self.hide_text_actions(area); }
    }

    pub(crate) fn android_update_text_input(&mut self, area: crate::area::Area,
        editor: u64, text: &str, start: usize, end: usize, password: bool, numeric: bool,
        terminal: bool, single_line: bool) {
        if !area.is_valid(self) || !self.has_key_focus(area) { return; }
        self.os.ime_blur_pending = false;
        let editor_changed = self.os.text_input.area != area || self.os.text_input.editor != editor;
        if editor_changed {
            self.os.ime_show_pending = true;
            self.keyboard.reset_text_ime_dismissed();
        }
        let state = &mut self.os.text_input;
        let traits = EditorTraits { password, numeric, terminal, single_line };
        let restart = editor_changed || state.traits != traits;
        state.area = area;
        state.editor = editor;
        state.traits = traits;
        if let Some(update) = state.mirror.publish(text, (start, end), restart) {
            unsafe { to_java_text_input(update, traits); }
        }
    }

    pub(crate) fn android_clear_text_input(&mut self, area: crate::area::Area) {
        let state = &mut self.os.text_input;
        if area == crate::area::Area::Empty || state.area != area { return; }
        self.os.ime_blur_pending = true;
        state.area = crate::area::Area::Empty;
        unsafe { to_java_text_input(state.mirror.clear(), EditorTraits::default()); }
    }
}

impl Default for CxOs {
    fn default() -> Self {
        Self {
            text_input: Default::default(),
            text_actions_sent: None,
            accessibility_sent: None,
            start_time: Instant::now(),
            first_after_resize: true,
            frame_time: 0,
            display_size: dvec2(100., 100.),
            dpi_factor: 1.5,
            keyboard_closed: 0.0,
            keyboard_visible: false,
            ime_show_pending: false,
            ime_show_requested: false,
            ime_blur_pending: false,
            media: CxAndroidMedia::default(),
            display: None,
            quit: false,
            fullscreen: false,
            timers: Default::default(),
            frame_clock: FrameClock::default(),
            frame_source: None,
            video_surfaces: HashMap::new(),
            websocket_parsers: HashMap::new(),
            openxr: CxOpenXr::default(),
            activity_thread_id: None,
            render_thread_id: None,
            ignore_destroy: false,
            in_xr_mode: false
        }
    }
}

pub struct CxAndroidDisplay {
    pub libegl: LibEgl,
    pub libgl: LibGl,
    pub egl_display: egl_sys::EGLDisplay,
    pub egl_config: egl_sys::EGLConfig,
    pub egl_context: egl_sys::EGLContext,
    surface: egl_sys::EGLSurface,
    window: *mut ndk_sys::ANativeWindow,
    damage: EglWindowDamage,
    //event_handler: Box<dyn EventHandler>,
}


pub struct CxOs {
    pub(crate) text_input: AndroidTextInput,
    text_actions_sent: Option<(u64, Rect, TextActionCapabilities, f64)>,
    accessibility_sent: Option<(u64, f64)>,
    pub first_after_resize: bool,
    pub display_size: DVec2,
    pub dpi_factor: f64,
    pub keyboard_closed: f64,
    pub(crate) keyboard_visible: bool,
    pub(crate) ime_show_pending: bool,
    pub(crate) ime_show_requested: bool,
    pub(crate) ime_blur_pending: bool,
    pub frame_time: i64,
    pub quit: bool,
    pub fullscreen: bool,
    pub (crate) start_time: Instant,
    pub (crate) timers: PollTimers,
    frame_clock: FrameClock,
    frame_source: Option<FrameSource>,
    pub (crate) display: Option<CxAndroidDisplay>,
    pub (crate) media: CxAndroidMedia,
    pub (crate) video_surfaces: HashMap<LiveId, jobject>,
    websocket_parsers: HashMap<u64, WebSocketImpl>,
    pub (crate) openxr: CxOpenXr,
    pub (crate) activity_thread_id: Option<u64>,
    pub (crate) render_thread_id: Option<u64>,
    pub (crate) ignore_destroy: bool,
    pub (crate) in_xr_mode: bool
}

impl CxOs{
    pub (crate) fn gl(&self)->&LibGl{
        &self.display.as_ref().unwrap().libgl
    }
}

impl CxAndroidDisplay {
    fn egl_surface(&self) -> Surface<'_> {
        Surface { egl: &self.libegl, display: self.egl_display, surface: self.surface }
    }

    unsafe fn destroy_surface(&mut self) -> Option<egl_sys::EGLint> {
        self.damage.invalidate();
        if self.surface.is_null() {
            return None;
        }
        self.damage.release_oracle(&self.libgl);
        let result = (self.libegl.eglMakeCurrent.unwrap())(
            self.egl_display, egl_sys::EGL_NO_SURFACE, egl_sys::EGL_NO_SURFACE, egl_sys::EGL_NO_CONTEXT,
        );
        let error = (result == 0).then(|| (self.libegl.eglGetError.unwrap())());
        (self.libegl.eglDestroySurface.unwrap())(self.egl_display, self.surface);
        self.surface = egl_sys::EGL_NO_SURFACE;
        error
    }

    unsafe fn set_window(&mut self, window: *mut ndk_sys::ANativeWindow) -> Option<egl_sys::EGLint> {
        // SurfaceCreated and SurfaceChanged each deliver an acquired reference.
        // Keep the bound surface when Android repeats the same native window.
        if !window.is_null() && window == self.window {
            ndk_sys::ANativeWindow_release(window);
            return None;
        }
        let error = self.destroy_surface();
        if !self.window.is_null() {
            ndk_sys::ANativeWindow_release(self.window);
        }
        self.window = window;
        error
    }

    unsafe fn destroy_context(&mut self) {
        if !self.egl_context.is_null() {
            (self.libegl.eglDestroyContext.unwrap())(self.egl_display, self.egl_context);
            self.egl_context = egl_sys::EGL_NO_CONTEXT;
        }
    }

    unsafe fn create_surface(&mut self) -> Result<(), egl_sys::EGLint> {
        if self.egl_context.is_null() {
            self.egl_context = egl_sys::create_android_gl_context(&self.libegl, self.egl_display, self.egl_config)
                .map_err(|_| (self.libegl.eglGetError.unwrap())())?;
        }
        let surface = (self.libegl.eglCreateWindowSurface.unwrap())(
            self.egl_display, self.egl_config, self.window as _, std::ptr::null_mut(),
        );
        if surface.is_null() {
            return Err((self.libegl.eglGetError.unwrap())());
        }
        if (self.libegl.eglMakeCurrent.unwrap())(self.egl_display, surface, surface, self.egl_context) == 0 {
            let error = (self.libegl.eglGetError.unwrap())();
            (self.libegl.eglDestroySurface.unwrap())(self.egl_display, surface);
            return Err(error);
        }
        self.surface = surface;
        egl_sys::set_window_swap_interval(&self.libegl, self.egl_display);
        Ok(())
    }
}
