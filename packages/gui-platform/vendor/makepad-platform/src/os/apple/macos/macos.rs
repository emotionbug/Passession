use crate::os::apple::surface_present::{self, SurfaceKey, SurfacePresenter};
use super::wake;

#[link(name = "QuartzCore", kind = "framework")]
extern "C" {
    static kCAGravityTopLeft: ObjcId;
}

use {
    std::{
        rc::Rc,
        cell::{Cell, RefCell},
        time::Instant
    },
    makepad_objc_sys::{
        msg_send,
        sel,
        sel_impl,
    },
    crate::{
        makepad_live_id::*,
        makepad_math::*,
        os::{
            cx_native::EventFlow,
            apple::{
                apple_sys::*,
                macos::{
                    macos_event::MacosEvent,
                    macos_app::{
                        MacosApp,
                        with_macos_app,
                        init_macos_app_global,
                        post_ui_wake,
                    },
                    macos_window::MacosWindow
                },
                apple_classes::init_apple_classes_global,
                url_session::AppleHttpRequests,
            },
            metal_xpc::start_xpc_service,
            apple_media::CxAppleMedia,
            metal::{MetalCx, DrawPassMode},
        },
        pass::{CxPassParent, PassId},
        thread::SignalToUI,
        cx_stdin::PollTimers,
        window::WindowId,
        area::Area,
        event::{
            WindowGeom,
            MouseButton,
            MouseUpEvent,
            Event,
            TextImeEvent,
            NetworkResponseChannel
        },
        cx_api::{CxOsApi, CxOsOp, OpenUrlInPlace},
        cx::{Cx, OsType},
    }
};


pub struct MetalWindow {
    pub window_id: WindowId,
    pub window_geom: WindowGeom,
    surface: SurfacePresenter,
    retry_frame: bool,
    backing_generation: u64,
    pub cocoa_window: Box<MacosWindow>,
}

impl MetalWindow {
    pub (crate) fn new(
        window_id: WindowId,
        inner_size: DVec2,
        position: Option<DVec2>,
        title: &str
    ) -> MetalWindow {
        
        let mut cocoa_window = Box::new(MacosWindow::new(window_id));
        
        cocoa_window.init(title, inner_size, position);
        let layer = surface_present::new_layer();
        let view = cocoa_window.view;
        unsafe {
            let () = msg_send![layer.as_id(), setDelegate: view];
            let () = msg_send![layer.as_id(), setContentsGravity: kCAGravityTopLeft];
            let () = msg_send![layer.as_id(), setNeedsDisplayOnBoundsChange: YES];
            let () = msg_send![layer.as_id(), setAutoresizingMask: (1usize << 4) | (1 << 1)];
            let () = msg_send![view, setLayer: layer.as_id()];
            let () = msg_send![view, setWantsLayer: YES];
            let () = msg_send![view, setLayerContentsPlacement: 11usize]; // TopLeft
        }
        let surface = SurfacePresenter::new(layer);
        
        MetalWindow {
            window_id,
            surface,
            retry_frame: false,
            backing_generation: cocoa_window.backing_generation,
            window_geom: cocoa_window.get_window_geom(),
            cocoa_window
        }
    }

    fn visible(&self) -> bool {
        let state: usize = unsafe { msg_send![self.cocoa_window.window, occlusionState] };
        state & (1 << 1) != 0 // NSWindowOcclusionStateVisible
    }

    fn surface_key(&self, device: ObjcId) -> SurfaceKey {
        let physical = self.window_geom.inner_size * self.window_geom.dpi_factor;
        SurfaceKey {
            device,
            size: [physical.x.round() as i32, physical.y.round() as i32],
            scale: self.cocoa_window.get_dpi_factor(),
            screen: unsafe { msg_send![self.cocoa_window.window, screen] },
        }
    }
    
}
 

impl Cx {
    pub(crate) fn macos_update_text_input(&mut self, area: Area, editor: u64, text: &str, start: usize, end: usize) {
        if !area.is_valid(self) || !self.has_key_focus(area) { return; }
        let Some(window_id) = self.area_window_id(area) else { return; };
        let Some((_, ime)) = self.os.text_inputs.iter().find(|(id, _)| *id == window_id) else { return; };
        let interruption = ime.borrow_mut().publish(area, editor, text, start, end);
        if interruption.cancel && !self.os.ime_cancel.contains(&window_id) { self.os.ime_cancel.push(window_id); }
        if let Some(event) = interruption.notify { self.os.ime_notify.push((window_id, area, event)); }
    }

    pub(crate) fn macos_clear_text_input(&mut self, area: Area) {
        for (window_id, ime) in &self.os.text_inputs {
            if ime.borrow_mut().clear(area) && !self.os.ime_cancel.contains(window_id) { self.os.ime_cancel.push(*window_id); }
        }
    }
    
    pub(crate) fn macos_spawner_requested(&self) {
        if !self.os.spawner_requested.replace(true) { post_ui_wake(); }
    }

    pub fn event_loop(cx: Rc<RefCell<Cx >>) {
        
        cx.borrow_mut().self_ref = Some(cx.clone());
        cx.borrow_mut().os_type = OsType::Macos;
        let metal_cx = Rc::new(RefCell::new(MetalCx::new(&mut cx.borrow_mut().gpu_info)));
        
        // store device object ID for double buffering
        cx.borrow_mut().os.metal_device = Some(metal_cx.borrow().device);
        
        //let cx = Rc::new(RefCell::new(self));
        if std::env::args().find( | v | v == "--stdin-loop").is_some() {
            let mut cx = cx.borrow_mut();
            cx.in_makepad_studio = true;
            let mut metal_cx = metal_cx.borrow_mut();
            return cx.stdin_event_loop(&mut metal_cx);
        }
        
        let metal_windows = Rc::new(RefCell::new(Vec::new()));
        init_macos_app_global(Box::new({
            let cx = cx.clone();
            move | event | {
                let mut cx_ref = cx.borrow_mut();
                let mut metal_cx = metal_cx.borrow_mut();
                let mut metal_windows = metal_windows.borrow_mut();
                let work = match &event {
                    MacosEvent::Wake(work) => *work,
                    _ => 0,
                };
                if cx_ref.cocoa_event_callback(event, &mut metal_cx, &mut metal_windows) == EventFlow::Exit {
                    return EventFlow::Exit;
                }
                if cx_ref.os.spawner_requested.get() {
                    with_macos_app(MacosApp::start_executor_timer);
                    let executor = cx_ref.executor.take().unwrap();
                    drop(cx_ref);
                    executor.run_until_stalled();
                    cx_ref = cx.borrow_mut();
                    cx_ref.executor = Some(executor);
                }
                if work != 0 {
                    if cx_ref.handle_platform_ops(&mut metal_windows) == EventFlow::Exit {
                        cx_ref.call_event_handler(&Event::Shutdown);
                        return EventFlow::Exit;
                    }
                    let tick = work & wake::DISPLAY != 0 && with_macos_app(|app| app.animation_active());
                    cx_ref.paint_macos(&mut metal_windows, &mut metal_cx, tick, None);
                }

                // Mutating AppKit during a responder callback can re-enter Cx.
                // Post one turn for its work, including ops queued during Draw.
                if !cx_ref.platform_ops.is_empty() || !cx_ref.os.ime_cancel.is_empty() || !cx_ref.os.ime_notify.is_empty()
                    || (work == 0 && (cx_ref.macos_needs_paint() || !cx_ref.new_next_frames.is_empty())
                        && (!with_macos_app(|app| app.paced_frame_pending())
                            || cx_ref.frame_pacer.delay(Instant::now()).is_zero()))
                {
                    EventFlow::Poll
                } else {
                    EventFlow::Wait
                }
            }
        }));
        
        cx.borrow_mut().call_event_handler(&Event::Startup);
        cx.borrow_mut().redraw_all();
        MacosApp::event_loop();
    }
    
    fn handle_repaint(
        &mut self, metal_windows: &mut [MetalWindow], metal_cx: &mut MetalCx,
        display_tick: bool, resize_window: Option<WindowId>,
    ) {
        let started = self.frame_trace.as_ref().map(|_| Instant::now());
        let mut rendered = 0;
        let mut passes_todo = std::mem::take(&mut self.os.passes_todo);
        self.compute_pass_repaint_order(&mut passes_todo);
        self.repaint_id += 1;
        let time_now = with_macos_app(|app| app.time_now() as f32);
        for pass_id in &passes_todo {
            match self.passes[*pass_id].parent.clone() {
                CxPassParent::Xr => {}
                CxPassParent::Window(window_id) => {
                    if let Some(metal_window) = metal_windows.iter_mut().find( | w | w.window_id == window_id) {
                        self.passes[*pass_id].set_time(time_now);
                        let key = metal_window.surface_key(metal_cx.device);
                        if key.size.iter().any(|&axis| axis <= 0) { continue; }
                        let visible = metal_window.visible();
                        // inLiveResize also covers animation, input and completion wakes
                        // between size changes. Only the window whose geometry is being
                        // committed by AppKit needs to publish before this paint returns.
                        let sync = resize_window == Some(window_id);
                        let surface = &mut metal_window.surface;
                        let slot = match surface.acquire(key, display_tick, visible, self.frame_trace.as_deref()) {
                            Ok(Some(slot)) => {
                                metal_window.retry_frame = false;
                                slot
                            }
                            Ok(None) => continue,
                            Err(reason) => {
                                metal_window.retry_frame = true;
                                surface.retry_frame(key, reason);
                                continue;
                            }
                        };
                        let result = self.draw_surface_pass(*pass_id, metal_cx, surface, slot, key.size, sync);
                        if result.is_ok() { rendered += 1; }
                        let result = result.and_then(|()| {
                            if sync {
                                surface.present(metal_window.cocoa_window.view, self.frame_trace.as_deref())?;
                            }
                            Ok(())
                        });
                        if let Err(reason) = result {
                            metal_window.retry_frame = true;
                            surface.retry_frame(key, reason);
                            self.passes[*pass_id].paint_dirty = true;
                        }
                    }
                }
                CxPassParent::Pass(_) | CxPassParent::None => {
                    self.passes[*pass_id].set_time(time_now);
                    self.draw_pass(*pass_id, metal_cx, DrawPassMode::Texture);
                    rendered += 1;
                }
            }
        }
        self.os.passes_todo = passes_todo;
        if let (Some(trace), Some(started)) = (self.frame_trace.as_ref(), started) {
            trace.render(rendered, started.elapsed());
        }
    }

    fn present_surface_windows(&mut self, windows: &mut [MetalWindow]) {
        for window in windows {
            if let Err(reason) = window.surface.present(window.cocoa_window.view, self.frame_trace.as_deref()) {
                window.retry_frame = true;
                window.surface.retry_present(reason);
                if let Some(pass) = self.windows[window.window_id].main_pass_id {
                    self.passes[pass].paint_dirty = true;
                }
            }
        }
    }
    
    pub (crate) fn handle_networking_events(&mut self) {
        let mut out = Vec::new();
        while let Ok(item) = self.os.network_response.receiver.try_recv() {
            // remove the request object on error or end
            self.os.http_requests.handle_response_item(&item);
            out.push(item);
        }
        if out.len()>0 {
            self.call_event_handler(&Event::NetworkResponses(out))
        }
    }
    
    fn cocoa_event_callback(
        &mut self,
        event: MacosEvent,
        metal_cx: &mut MetalCx,
        metal_windows: &mut Vec<MetalWindow>
    ) -> EventFlow {
        match event {
            MacosEvent::Wake(work) => {
                if work & wake::RESUME != 0 {
                    self.frame_pacer.reset();
                    with_macos_app(|app| app.set_animation_screen(None, None));
                    for window in metal_windows.iter_mut() {
                        window.surface.invalidate();
                        if let Some(pass) = self.windows[window.window_id].main_pass_id { self.repaint_pass(pass); }
                    }
                }
                if work & wake::UI != 0 {
                    // In particular create startup windows before delivering
                    // signals raised while the app was still launching.
                    if self.handle_platform_ops(metal_windows) == EventFlow::Exit {
                        self.call_event_handler(&Event::Shutdown);
                        return EventFlow::Exit;
                    }
                    if SignalToUI::check_and_clear_ui_signal() {
                        self.handle_media_signals();
                        self.call_event_handler(&Event::Signal);
                    }
                    if SignalToUI::check_and_clear_action_signal() {
                        self.handle_action_receiver();
                    }
                    if self.handle_live_edit() {
                        self.call_event_handler(&Event::LiveEdit);
                        self.redraw_all();
                    }
                    // Studio may have just queued a screenshot in handle_live_edit.
                    if !self.screenshot_requests.is_empty() { self.repaint_windows(); }
                    self.handle_networking_events();
                }
            }
            MacosEvent::AppGotFocus(window_id) => { // repaint all window passes. Metal sometimes doesnt flip buffers when hidden/no focus
                self.set_window_keyboard_focus(window_id, true);
                for window in metal_windows.iter_mut() {
                    if let Some(main_pass_id) = self.windows[window.window_id].main_pass_id {
                        self.repaint_pass(main_pass_id);
                    }
                }
                self.call_event_handler(&Event::AppGotFocus);
            }
            MacosEvent::AppLostFocus(window_id) => {
                self.set_window_keyboard_focus(window_id, false);
                self.call_event_handler(&Event::AppLostFocus);
            }
            MacosEvent::WindowGeomChange(mut re) => { // do this here because mac
                let mut resize_window = None;
                if let Some(window) = metal_windows.iter_mut().find( | w | w.window_id == re.window_id) {
                    self.windows[re.window_id].os_dpi_factor = Some(re.new_geom.dpi_factor);
                    if let Some(dpi_override) = self.windows[re.window_id].dpi_override {
                        re.new_geom.inner_size *= re.new_geom.dpi_factor / dpi_override;
                        re.new_geom.dpi_factor = dpi_override;
                    }
                    let size_changed = window.window_geom.dpi_factor != re.new_geom.dpi_factor
                        || window.window_geom.inner_size != re.new_geom.inner_size;
                    let mode_changed = window.window_geom.is_fullscreen != re.new_geom.is_fullscreen
                        || window.window_geom.is_fullscreen_transitioning != re.new_geom.is_fullscreen_transitioning;
                    let backing_changed = window.backing_generation != window.cocoa_window.backing_generation;
                    window.backing_generation = window.cocoa_window.backing_generation;
                    if size_changed || mode_changed || backing_changed {
                        window.surface.invalidate();
                        if let Some(pass) = self.windows[re.window_id].main_pass_id { self.repaint_pass(pass); }
                    }
                    window.window_geom = re.new_geom.clone();
                    self.windows[re.window_id].window_geom = re.new_geom.clone();
                    
                    // redraw just this windows root draw list
                    if size_changed {
                        if window.cocoa_window.in_live_resize() {
                            resize_window = Some(re.window_id);
                        }
                        if let Some(main_pass_id) = self.windows[re.window_id].main_pass_id {
                            self.redraw_pass_and_child_passes(main_pass_id);
                        }
                    }
                }
                // ok lets not redraw all, just this window
                self.call_event_handler(&Event::WindowGeomChange(re));
                if resize_window.is_some() {
                    self.paint_macos(metal_windows, metal_cx, false, resize_window);
                }
            }
            MacosEvent::WindowClosed(wc) => {
                // lets remove the window from the set
                let window_id = wc.window_id;
                self.call_event_handler(&Event::WindowClosed(wc));
                
                self.windows[window_id].is_created = false;
                self.os.text_inputs.retain(|(id, _)| *id != window_id);
                self.os.ime_cancel.retain(|id| *id != window_id);
                self.os.ime_notify.retain(|(window, _, _)| *window != window_id);
                if let Some(index) = metal_windows.iter().position( | w | w.window_id == window_id) {
                    metal_windows[index].surface.detach();
                    metal_windows.remove(index);
                    if metal_windows.len() == 0 {
                        self.call_event_handler(&Event::Shutdown);
                        return EventFlow::Exit
                    }
                }
            }
            MacosEvent::MouseDown(mut e) => {
                self.dpi_override_scale(&mut e.abs, e.window_id);
                self.fingers.process_tap_count(
                    e.abs,
                    e.time
                );
                self.fingers.mouse_down(e.button, e.window_id);
                self.call_event_handler(&Event::MouseDown(e.into()));
            }
            MacosEvent::MouseMove(mut e) => {
                self.dpi_override_scale(&mut e.abs, e.window_id);
                self.call_event_handler(&Event::MouseMove(e.into()));
                self.fingers.cycle_hover_area(live_id!(mouse).into());
                self.fingers.switch_captures();
            }
            MacosEvent::MouseUp(mut e) => {
                self.dpi_override_scale(&mut e.abs, e.window_id);
                let button = e.button;
                self.call_event_handler(&Event::MouseUp(e.into()));
                self.fingers.mouse_up(button);
                self.fingers.cycle_hover_area(live_id!(mouse).into());
            }
            MacosEvent::Scroll(mut e) => {
                self.dpi_override_scale(&mut e.abs, e.window_id);
                self.call_event_handler(&Event::Scroll(e.into()));
            }
            MacosEvent::WindowDragQuery(mut e) => {
                self.dpi_override_scale(&mut e.abs, e.window_id);
                self.call_event_handler(&Event::WindowDragQuery(e))
            }
            MacosEvent::WindowCloseRequested(e) => {
                self.call_event_handler(&Event::WindowCloseRequested(e))
            }
            MacosEvent::TextPasteShortcut(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextPasteShortcut(e))
            }
            MacosEvent::TextInput(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextInput(e))
            }
            MacosEvent::TextIme(window_id, area, e) => {
                if self.has_key_focus(area) && self.area_window_id(area) == Some(window_id) {
                    self.call_window_event_handler(window_id, &Event::TextIme(e));
                }
            }
            MacosEvent::Drag(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::Drag(e));
                self.drag_drop.cycle_drag();
            }
            MacosEvent::Drop(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::Drop(e));
                self.drag_drop.cycle_drag();
            }
            MacosEvent::DragEnd => {
                self.call_event_handler(&Event::DragEnd);
                self.drag_drop.cycle_drag();
            }
            MacosEvent::DragSourceEnd(window_id) => {
                // AppKit owns the source gesture's release. Destination exit/drop
                // only clears feedback and must not release an unrelated mouse capture.
                self.call_window_event_handler(window_id, &Event::MouseUp(MouseUpEvent {
                    abs: dvec2(-100000.0, -100000.0),
                    button: MouseButton::PRIMARY,
                    window_id,
                    modifiers: Default::default(),
                    time: 0.0
                }));
                self.fingers.mouse_up(MouseButton::PRIMARY);
                self.fingers.cycle_hover_area(live_id!(mouse).into());

                self.call_event_handler(&Event::DragEnd);
                self.drag_drop.cycle_drag();
            }
            MacosEvent::KeyDown(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::KeyDown(e))
            }
            MacosEvent::KeyUp(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::KeyUp(e))
            }
            MacosEvent::TextCopy(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextCopy(e))
            }
            MacosEvent::TextCut(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextCut(e))
            }
            MacosEvent::Timer(e) => self.call_event_handler(&Event::Timer(e)),
            MacosEvent::MacosMenuCommand(e) => {
                self.call_event_handler(&Event::MacosMenuCommand(e))
            }
        }
        
        EventFlow::Wait
    }

    pub(super) fn macos_needs_paint(&self) -> bool {
        self.need_redrawing() || self.demo_time_repaint || self.any_passes_dirty()
    }

    fn paint_macos(
        &mut self, windows: &mut [MetalWindow], metal_cx: &mut MetalCx,
        display_tick: bool, resize_window: Option<WindowId>,
    ) {
        // Publish completed surfaces even if the next draw is still gated.
        self.present_surface_windows(windows);
        let paced = self.frame_pacer.hz() != 0;
        if paced && (self.macos_needs_paint() || !self.new_next_frames.is_empty()) {
            let now = Instant::now();
            let delay = self.frame_pacer.delay(now);
            if !delay.is_zero() && with_macos_app(|app| app.paced_frame_pending()) { return; }
            let screen = Self::animation_screen(windows, true);
            if screen.is_none() || !delay.is_zero() {
                with_macos_app(|app| app.set_animation_screen(screen, Some(now + delay)));
                return;
            }
            self.frame_pacer.record(now);
        }
        // A UI wake or live resize may win the race with the one-shot timer.
        // Deliver the animation on that same frame rather than starving it.
        let display_tick = display_tick || paced;
        if display_tick && !self.new_next_frames.is_empty() {
            self.call_next_frame_event(with_macos_app(|app| app.time_now()));
        }
        if self.macos_needs_paint() {
            if self.need_redrawing() {
                self.call_draw_event();
                self.mtl_compile_shaders(metal_cx);
            }
            self.handle_repaint(windows, metal_cx, display_tick, resize_window);
        }
        // Damage behind an in-flight frame waits for its completion, not for
        // a timer. Only animation, a redraw from Draw, or a retry needs ticks.
        let animate = !self.new_next_frames.is_empty() || self.need_redrawing();
        let screen = Self::animation_screen(windows, animate);
        let deadline = (screen.is_some() && self.frame_pacer.hz() != 0).then(|| {
            let now = Instant::now();
            now + self.frame_pacer.delay(now)
        });
        with_macos_app(|app| app.set_animation_screen(screen, deadline));
    }

    fn animation_screen(windows: &[MetalWindow], animate: bool) -> Option<ObjcId> {
        unsafe {
            let mut first = None;
            for window in windows {
                if !animate && !window.retry_frame && !window.surface.needs_display_tick() { continue; }
                let size = window.window_geom.inner_size;
                if size.x <= 0.0 || size.y <= 0.0 || !window.visible() { continue; }
                let native = window.cocoa_window.window;
                let screen: ObjcId = msg_send![native, screen];
                if screen == nil { continue; }
                let is_key: BOOL = msg_send![native, isKeyWindow];
                if is_key == YES { return Some(screen); }
                first.get_or_insert(screen);
            }
            first
        }
    }

    fn dpi_override_scale(&self, pos:&mut DVec2, window_id:WindowId){
        *pos = self.windows[window_id].remap_dpi_override(*pos)
    }
    
    fn handle_platform_ops(&mut self, metal_windows: &mut Vec<MetalWindow>) -> EventFlow {
        for window_id in std::mem::take(&mut self.os.ime_cancel) {
            if let Some(window) = metal_windows.iter_mut().find(|w| w.window_id == window_id) {
                window.cocoa_window.discard_marked_text();
            }
        }
        for (window_id, area, event) in std::mem::take(&mut self.os.ime_notify) {
            if self.has_key_focus(area) && self.os.text_inputs.iter().any(|(id, ime)| *id == window_id && ime.borrow().area() == area) {
                self.call_window_event_handler(window_id, &Event::TextIme(event));
            }
        }
        while let Some(op) = self.platform_ops.pop() {
            match op {
                CxOsOp::CreateWindow(window_id) => {
                    let window = &mut self.windows[window_id];
                    let metal_window = MetalWindow::new(
                        window_id,
                        window.create_inner_size.unwrap_or(dvec2(800., 600.)),
                        window.create_position,
                        &window.create_title
                    );
                    window.window_geom = metal_window.window_geom.clone();
                    self.os.text_inputs.push((window_id, metal_window.cocoa_window.ime.clone()));
                    metal_windows.push(metal_window);
                    window.is_created = true;
                },
                CxOsOp::ResizeWindow(window_id, size) => {
                    if let Some(metal_window) = metal_windows.iter_mut().find( | w | w.window_id == window_id) {
                        metal_window.cocoa_window.set_outer_size(size);
                    }
                }
                CxOsOp::RepositionWindow(window_id, pos ) => {
                    if let Some(metal_window) = metal_windows.iter_mut().find( | w | w.window_id == window_id) {
                        metal_window.cocoa_window.set_position(pos);
                    }
                }
                CxOsOp::CloseWindow(window_id) => {
                    if let Some(metal_window) = metal_windows.iter_mut().find( | w | w.window_id == window_id) {
                        self.windows[window_id].is_created = false;
                        metal_window.cocoa_window.close_window();
                        break;
                    }
                },
                CxOsOp::Quit => {
                    return EventFlow::Exit;
                },
                CxOsOp::MinimizeWindow(window_id) => {
                    if let Some(metal_window) = metal_windows.iter_mut().find( | w | w.window_id == window_id) {
                        metal_window.cocoa_window.minimize();
                    }
                },
                CxOsOp::Deminiaturize(window_id) => {
                    if let Some(metal_window) = metal_windows.iter_mut().find( | w | w.window_id == window_id) {
                        metal_window.cocoa_window.deminiaturize();
                    }
                },
                CxOsOp::MaximizeWindow(window_id) => {
                    if let Some(metal_window) = metal_windows.iter_mut().find( | w | w.window_id == window_id) {
                        metal_window.cocoa_window.maximize();
                    }
                },
                CxOsOp::RestoreWindow(window_id) => {
                    if let Some(metal_window) = metal_windows.iter_mut().find( | w | w.window_id == window_id) {
                        metal_window.cocoa_window.restore();
                    }
                },
                CxOsOp::FullscreenWindow(window_id) => {
                    if let Some(metal_window) = metal_windows.iter_mut().find(|w| w.window_id == window_id) {
                        metal_window.cocoa_window.set_fullscreen(true);
                    }
                },
                CxOsOp::NormalizeWindow(window_id) => {
                    if let Some(metal_window) = metal_windows.iter_mut().find(|w| w.window_id == window_id) {
                        metal_window.cocoa_window.set_fullscreen(false);
                    }
                },
                CxOsOp::HideWindow(window_id) =>{
                    if let Some(metal_window) = metal_windows.iter_mut().find( | w | w.window_id == window_id) {
                        metal_window.cocoa_window.hide();
                    }
                }
                CxOsOp::ShowTextIME(area, pos) => {
                    let pos = area.clipped_rect(self).pos + pos;
                    metal_windows.iter_mut().for_each( | w | {
                        w.cocoa_window.set_ime_spot(pos);
                    });
                },
                CxOsOp::HideTextIME => {
                    metal_windows.iter_mut().for_each( | w | {
                        w.cocoa_window.set_ime_spot(dvec2(0.0,0.0));
                    });
                },
                CxOsOp::SetCursor(cursor) => {
                    with_macos_app(|app| app.set_mouse_cursor(cursor));
                },
                CxOsOp::StartTimer {timer_id, interval, repeats} => {
                    with_macos_app(|app| app.start_timer(timer_id, interval, repeats));
                },
                CxOsOp::StopTimer(timer_id) => {
                    // Ops are popped newest first. Cancel a not-yet-started
                    // interval here rather than installing an orphan timer.
                    if let Some(index) = self.platform_ops.iter().position(|op|
                        matches!(op, CxOsOp::StartTimer { timer_id: id, .. } if *id == timer_id)
                    ) {
                        self.platform_ops.remove(index);
                    } else {
                        with_macos_app(|app| app.stop_timer(timer_id));
                    }
                },
                CxOsOp::StartDragging(items) => {
                    //  lets start dragging on the right window
                    if let Some(metal_window) = metal_windows.iter_mut().next() {
                        metal_window.cocoa_window.start_dragging(items);
                        break;
                    }
                }
                CxOsOp::UpdateMacosMenu(menu) => {
                    with_macos_app(|app| app.update_macos_menu(&menu))
                },
                CxOsOp::HttpRequest {request_id, request} => {
                    self.os.http_requests.make_http_request(request_id, request, self.os.network_response.sender.clone());
                },
                CxOsOp::CancelHttpRequest {request_id} => {
                    self.os.http_requests.cancel_http_request(request_id);
                },
                CxOsOp::CopyToClipboard(content) => {
                    with_macos_app(|app| app.copy_to_clipboard(&content));
                },
                CxOsOp::SaveFileDialog(settings) => 
                {
                    with_macos_app(|app| app.open_save_file_dialog(settings));
                }
                
                CxOsOp::SelectFileDialog(settings) => 
                {
                    with_macos_app(|app| app.open_select_file_dialog(settings));
                }
                
                CxOsOp::SaveFolderDialog(settings) => 
                {
                    with_macos_app(|app| app.open_save_folder_dialog(settings));
                }
                
                CxOsOp::SelectFolderDialog(settings) => 
                {
                    with_macos_app(|app| app.open_select_folder_dialog(settings));
                }
                CxOsOp::ShowInDock(show) => {
                    with_macos_app(|app| app.show_in_dock(show));
                }
                e=>{
                    crate::error!("Not implemented on this platform: CxOsOp::{:?}", e);
                }
            }
        }
        EventFlow::Poll
    }
}

impl CxOsApi for Cx {
    fn pre_start() -> bool {
        init_apple_classes_global();
        for arg in std::env::args() {
            if arg == "--metal-xpc" {
                start_xpc_service();
                return true
            }
        }
        false
    }
    
    fn init_cx_os(&mut self) {
        self.os.start_time = Some(Instant::now());
        if let Some(item) = std::option_env!("MAKEPAD_PACKAGE_DIR"){
            self.live_registry.borrow_mut().package_root = Some(item.to_string());
        }
        self.live_expand();
        if !Self::has_studio_web_socket() {
            self.start_disk_live_file_watcher(100);
        }
        self.live_scan_dependencies();

        #[cfg(apple_bundle)]
        self.apple_bundle_load_dependencies();
        #[cfg(not(apple_bundle))]
        self.native_load_dependencies();
    }
    
    fn spawn_thread<F>(&mut self, f: F) where F: FnOnce() + Send + 'static {
        std::thread::spawn(f);
    }
    
    fn start_stdin_service(&mut self) {
        self.start_xpc_service()
    }
    
    fn seconds_since_app_start(&self)->f64{
        Instant::now().duration_since(self.os.start_time.unwrap()).as_secs_f64()
    }
    
    fn open_url(&mut self, _url:&str, _in_place:OpenUrlInPlace){
        crate::error!("open_url not implemented on this platform");
    }
    
    fn max_texture_width()->usize{16384}
    /*
    fn web_socket_open(&mut self, _url: String, _rec: WebSocketAutoReconnect) -> WebSocket {
        todo!()
    }
    
    fn web_socket_send(&mut self, _websocket: WebSocket, _data: Vec<u8>) {
        todo!()
    }*/
}


#[derive(Default)]
pub struct CxOs {
    spawner_requested: Cell<bool>,
    pub(crate) text_inputs: Vec<(WindowId, Rc<RefCell<crate::ime_composer::ImeComposer>>)>,
    pub(crate) ime_cancel: Vec<WindowId>,
    pub(crate) ime_notify: Vec<(WindowId, Area, TextImeEvent)>,
    passes_todo: Vec<PassId>,
    pub (crate) media: CxAppleMedia,
    pub (crate) bytes_written: usize,
    pub (crate) draw_calls_done: usize,
    pub (crate) network_response: NetworkResponseChannel,
    pub (crate) stdin_timers: PollTimers,
    pub (crate) start_time: Option<Instant>,
    pub (crate) http_requests: AppleHttpRequests,
    pub metal_device: Option<ObjcId>,
}
