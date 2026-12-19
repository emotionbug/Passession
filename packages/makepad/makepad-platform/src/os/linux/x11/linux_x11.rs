use {
    std::cell::RefCell,
    std::time::{Duration, Instant},
    std::rc::Rc,
    self::super::opengl_x11::{
        OpenglWindow,
        OpenglCx
    },
    self::super::super::{
        egl_sys,
        gl_sys::LibGl,
        x11::xlib_event::*,
        x11::xlib_app::*,
        x11::x11_sys,
        linux_media::CxLinuxMedia
    },
    crate::{
        cx_api::{CxOsOp, CxOsApi, OpenUrlInPlace}, 
        makepad_math::dvec2,
        makepad_live_id::*,
        thread::SignalToUI,
        event::*,
        pass::CxPassParent,
        cx::{Cx, OsType,LinuxWindowParams}, 
        os::cx_stdin::PollTimers,
        gpu_info::GpuPerformance,
        os::cx_native::EventFlow,
    }
};

/// Failed EGL calls provide no swap backpressure. Allow two autonomous
/// retries, then keep the repaint parked until a native recovery event.
#[derive(Default)]
pub(in crate::os::linux) struct EglRetry(u8);

impl EglRetry {
    fn failed(&mut self) -> bool {
        self.0 += 1;
        !self.parked()
    }

    pub(in crate::os::linux) fn parked(&self) -> bool {
        self.0 >= 3
    }

    pub(in crate::os::linux) fn reset(&mut self) {
        self.0 = 0;
    }

    pub(super) fn window_failed(&mut self, cx: &mut Cx, pass: crate::pass::PassId, now: Instant) {
        if self.failed() {
            cx.passes.mark_dirty(Some(pass));
        } else {
            cx.passes.clear_dirty(pass);
        }
        cx.os.defer_egl_frame(now);
    }

    pub(in crate::os::linux) fn resume(&mut self, cx: &mut Cx, id: crate::window::WindowId) {
        cx.os.context_retry.reset();
        if self.parked() {
            cx.passes.repaint_bound(cx.windows[id].main_pass_id);
        }
        self.reset();
    }
}

#[cfg(test)]
mod linux_frame_tests {
    use super::{Cx, EglRetry};
    use crate::{draw_list::DrawList, live_traits::LiveNew, pass::Pass, window::WindowHandle};
    use std::time::{Duration, Instant};

    #[test]
    fn egl_repaints_only_the_failed_window_without_another_draw_or_input() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let first = WindowHandle::new(&mut cx);
        let second = WindowHandle::new(&mut cx);
        let one = Pass::new(&mut cx);
        let two = Pass::new(&mut cx);
        first.set_pass(&mut cx, &one);
        second.set_pass(&mut cx, &two);
        let list = DrawList::new(&mut cx);
        let id = two.pass_id();
        cx.passes[id].main_draw_list_id = Some(list.id());
        cx.new_draw_event = Default::default();
        let now = Instant::now();
        let mut retry = EglRetry::default();
        retry.window_failed(&mut cx, id, now);
        let due = cx.linux_frame_deadline(now, None).unwrap();
        assert!(due > now);
        assert_eq!(cx.linux_frame_deadline(due, None), Some(due));
        assert_eq!(cx.compute_pass_repaint_order().as_slice(), [id]);
        assert!(!cx.need_redrawing());
        cx.passes.clear_dirty(id);
        retry.reset();
        assert_eq!(cx.linux_frame_deadline(due, None), None);
    }

    #[test]
    fn egl_persistent_failure_parks_the_repaint_until_native_recovery() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let window = WindowHandle::new(&mut cx);
        let pass = Pass::new(&mut cx);
        window.set_pass(&mut cx, &pass);
        let list = DrawList::new(&mut cx);
        let id = pass.pass_id();
        cx.passes[id].main_draw_list_id = Some(list.id());
        cx.new_draw_event = Default::default();
        let mut now = Instant::now();
        let mut retry = EglRetry::default();
        for _ in 0..3 {
            retry.window_failed(&mut cx, id, now);
            let Some(next) = cx.linux_frame_deadline(now, None) else { break };
            assert!(next > now);
            now = next;
        }
        now += Duration::from_secs(5);
        assert_eq!(cx.linux_frame_deadline(now, None), None);
        retry.resume(&mut cx, window.window_id());
        assert_eq!(cx.linux_frame_deadline(now, None), Some(now));

        // A surfaceless make-current failure happens before any pass is
        // consumed. Keep that work, but do not spin even with an animation.
        let _ = cx.new_next_frame();
        for _ in 0..3 {
            cx.os.context_retry.failed();
        }
        assert_eq!(cx.linux_frame_deadline(now, None), None);
        retry.resume(&mut cx, window.window_id());
        assert!(cx.passes.is_dirty(id));
        assert_eq!(cx.linux_frame_deadline(now, None), Some(now));
    }

    #[test]
    fn idle_has_no_deadline_and_damage_does_not_wait_for_an_animation() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let start = Instant::now();
        cx.set_max_frame_rate(10);
        cx.frame_pacer.record(start);
        let fallback = Some(start + Duration::from_millis(150));
        let due = start + Duration::from_millis(100);
        assert_eq!(cx.linux_frame_deadline(start, fallback), Some(due));
        cx.new_draw_event = Default::default();
        assert_eq!(cx.linux_frame_deadline(start, fallback), None);
        cx.redraw_all();
        let after_swap = start + Duration::from_millis(120);
        assert_eq!(cx.linux_frame_deadline(after_swap, fallback), Some(after_swap));
    }

    #[test]
    fn early_wakes_preserve_the_frame_and_overlap_the_two_waits() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let start = Instant::now();
        cx.set_max_frame_rate(10);
        cx.new_draw_event = Default::default();
        cx.frame_pacer.record(start);
        let _ = cx.new_next_frame();
        let due = start + Duration::from_millis(100);
        for ms in [5, 16, 40, 90] {
            let now = start + Duration::from_millis(ms);
            let fallback = Some(start + Duration::from_millis(17));
            assert_eq!(cx.linux_frame_deadline(now, fallback), Some(due));
        }
        let slow_display = Some(start + Duration::from_millis(125));
        assert_eq!(cx.linux_frame_deadline(due, slow_display), slow_display);
        cx.set_max_frame_rate(30);
        let changed = start + Duration::from_millis(50);
        assert_eq!(cx.linux_frame_deadline(changed, None), Some(changed));
    }
}

impl Cx {
    pub fn event_loop(cx:Rc<RefCell<Cx>>) {
        cx.borrow_mut().self_ref = Some(cx.clone());
        cx.borrow_mut().os_type = OsType::LinuxWindow(LinuxWindowParams{
            custom_window_chrome: false
        });
        cx.borrow_mut().gpu_info.performance = GpuPerformance::Tier1;

        let is_stdin_loop = std::env::args().any(|v| v == "--stdin-loop");
        if is_stdin_loop {
            cx.borrow_mut().in_makepad_studio = true;
        } else if super::super::wayland::run(&cx) {
            return;
        }
        let opengl_windows = Rc::new(RefCell::new(Vec::new()));
        init_xlib_app_global(Box::new({
            let cx = cx.clone();
            move | xlib_app,
            events | {
                if is_stdin_loop{
                    return EventFlow::Wait
                }
                let mut cx = cx.borrow_mut();
                let mut opengl_windows = opengl_windows.borrow_mut();
                let flow = cx.xlib_event_callback(xlib_app, events, &mut opengl_windows);
                // XFilterEvent runs before the next callback. Activate or retire
                // its XIC here, including after a focus change in Draw.
                if !matches!(flow, EventFlow::Exit) {
                    let (target, reset) = cx.linux_ime_target();
                    for window in opengl_windows.iter_mut() {
                        window.xlib_window.set_ime_target(target == Some(window.window_id), reset);
                    }
                }
                flow
            }
        }));
        
        cx.borrow_mut().os.opengl_cx = Some(unsafe {
            OpenglCx::from_egl_platform_display(
                egl_sys::EGL_PLATFORM_X11_EXT,
                get_xlib_app_global().display,
            ).expect("initializing EGL for X11")
        });
        
        if is_stdin_loop {
            // Studio pumps stdin, not the Xlib loop that services clipboard requests.
            get_xlib_app_global().clipboard.disconnect();
            let mut cx = cx.borrow_mut();
            let cx = &mut *cx;
            let gl = cx.os.opengl_cx.as_ref().unwrap();
            if !gl.make_current() { return; }
            gl.record_renderer(&mut cx.gpu_info);
            cx.in_makepad_studio = true;
            return cx.stdin_event_loop();
        }
        
        cx.borrow_mut().call_event_handler(&Event::Startup);
        cx.borrow_mut().redraw_all();
        get_xlib_app_global().event_loop();
    }
    
    fn xlib_event_callback(
        &mut self,
        xlib_app: &mut XlibApp, 
        event: XlibEvent,
        opengl_windows: &mut Vec<OpenglWindow>
    ) -> EventFlow {
        if let EventFlow::Exit = self.handle_platform_ops(opengl_windows, xlib_app) {
            return EventFlow::Exit
        }
        
        //let mut paint_dirty = false;
        
        //self.process_desktop_pre_event(&mut event);
        match event {
            XlibEvent::AppGotFocus(window_id) => {
                self.set_window_keyboard_focus(window_id, true);
                for window in opengl_windows.iter_mut().filter(|w| !w.hidden) {
                    if window.window_id == window_id {
                        window.surface.retry.resume(self, window_id);
                    }
                    if let Some(main_pass_id) = self.windows[window.window_id].main_pass_id {
                        self.repaint_pass(main_pass_id);
                    }
                }
                //paint_dirty = true;
                self.call_event_handler(&Event::AppGotFocus);
            }
            XlibEvent::AppLostFocus(window_id) => {
                self.set_window_keyboard_focus(window_id, false);
                self.call_event_handler(&Event::AppLostFocus);
            }
            XlibEvent::WindowGeomChange(mut re) => { // do this here because mac
                if let Some(window) = opengl_windows.iter_mut().find( | w | w.window_id == re.window_id) {
                    if let Some(dpi_override) = self.windows[re.window_id].dpi_override {
                        re.new_geom.inner_size *= re.new_geom.dpi_factor / dpi_override;
                        re.new_geom.dpi_factor = dpi_override;
                    }
                    
                    window.surface.damage.invalidate();
                    window.window_geom = re.new_geom.clone();
                    self.windows[re.window_id].window_geom = re.new_geom.clone();
                    // redraw just this windows root draw list
                    if re.old_geom.inner_size != re.new_geom.inner_size || re.old_geom.dpi_factor != re.new_geom.dpi_factor {
                        window.surface.retry.resume(self, re.window_id);
                        if let Some(main_pass_id) = self.windows[re.window_id].main_pass_id {
                            self.redraw_pass_and_child_passes(main_pass_id);
                        }
                    }
                }
                // ok lets not redraw all, just this window
                self.call_event_handler(&Event::WindowGeomChange(re));
            }
            XlibEvent::Expose(window_id) => {
                if let Some(window) = opengl_windows.iter_mut().find(|w| w.window_id == window_id && !w.hidden) {
                    window.expose(self);
                }
            }
            XlibEvent::WindowClosed(wc) => {
                let window_id = wc.window_id;
                self.call_event_handler(&Event::WindowClosed(wc));
                // lets remove the window from the set
                self.windows[window_id].is_created = false;
                if let Some(index) = opengl_windows.iter().position( | w | w.window_id == window_id) {
                    opengl_windows[index].surface.release(self);
                    opengl_windows.remove(index);
                    if opengl_windows.len() == 0 {
                        xlib_app.terminate_event_loop();
                        self.call_event_handler(&Event::Shutdown);
                        return EventFlow::Exit
                    }
                }
            }
            XlibEvent::Paint => {
                let start = Instant::now();
                if !xlib_app.frame_due(self, start) {
                    return EventFlow::Wait;
                }
                if !opengl_windows.is_empty() && opengl_windows.iter().all(|w| w.hidden || w.surface.retry.parked()) {
                    return EventFlow::Wait;
                }
                // Count draw and swap time towards the interval. A cap change
                // inside a callback must be able to reset this deadline.
                self.frame_pacer.record(start);
                let animation = !self.new_next_frames.is_empty();
                if animation {
                    self.call_next_frame_event(xlib_app.time_now());
                }
                let result = self.linux_repaint(xlib_app.time_now(), |cx, pass_id, window_id| {
                    let Some(window) = opengl_windows.iter_mut().find(|w| w.window_id == window_id && !w.hidden) else {
                        cx.passes.clear_dirty(pass_id);
                        return Ok(false);
                    };
                    window.resize_buffers();
                    let presented = cx.draw_pass_to_window(pass_id, window);
                    if window.surface.swap_interval == Some(false)
                        || cx.gpu_info.native_renderer.as_ref().is_some_and(|gpu| gpu.software)
                    {
                        xlib_app.enable_frame_rate_fallback();
                    }
                    presented
                });
                if let Err(error) = result {
                    for window in opengl_windows.iter_mut() {
                        window.surface.context_failed(error);
                    }
                }
                if animation {
                    xlib_app.record_animation_frame(start, result == Ok(true));
                }
                // Process ops queued by Draw immediately. Otherwise select on
                // the X connection, worker wake, timers and any pending frame.
                if self.platform_ops.is_empty() && !xlib_app.frame_due(self, Instant::now()) {
                    return EventFlow::Wait;
                }
            }
            input => {
                let target = match &input {
                    XlibEvent::MouseDown(e) => Some(e.window_id),
                    XlibEvent::Scroll(e) => Some(e.window_id),
                    XlibEvent::KeyDown(id, _) => Some(*id),
                    _ => None,
                };
                if let Some(id) = target {
                    if let Some(window) = opengl_windows.iter_mut().find(|w| w.window_id == id && !w.hidden) {
                        window.surface.retry.resume(self, id);
                    }
                }
                self.linux_input(input);
            }
        }
        EventFlow::Poll
    }

    // Both desktop transports share Makepad's capture, keyboard and drag routing.
    pub(in crate::os::linux) fn linux_input(&mut self, event: XlibEvent) {
        match event {
            XlibEvent::AppGotFocus(_) | XlibEvent::AppLostFocus(_)
            | XlibEvent::WindowGeomChange(_) | XlibEvent::Expose(_)
            | XlibEvent::WindowClosed(_) | XlibEvent::Paint => unreachable!("native window event"),
            XlibEvent::MouseDown(e) => {
                self.fingers.process_tap_count(
                    e.abs,
                    e.time
                );
                self.fingers.mouse_down(e.button, e.window_id);
                self.call_event_handler(&Event::MouseDown(e.into()))
            }
            XlibEvent::MouseMove(e) => {
                self.call_event_handler(&Event::MouseMove(e.into()));
                self.fingers.cycle_hover_area(live_id!(mouse).into());
                self.fingers.switch_captures();
            }
            XlibEvent::MouseUp(e) => {
                let button = e.button;
                self.call_event_handler(&Event::MouseUp(e.into()));
                self.fingers.mouse_up(button);
                self.fingers.cycle_hover_area(live_id!(mouse).into());
            }
            XlibEvent::Scroll(e) => {
                self.call_event_handler(&Event::Scroll(e.into()))
            }
            #[cfg(debug_assertions)]
            XlibEvent::DamageOracleTouch(mut e) => {
                let dpi = self.windows[e.window_id].window_geom.dpi_factor;
                for touch in &mut e.touches { touch.abs /= dpi; }
                self.fingers.process_touch_update_start(e.time, &e.touches);
                let event = Event::TouchUpdate(e);
                self.call_event_handler(&event);
                if let Event::TouchUpdate(e) = event {
                    self.fingers.process_touch_update_end(&e.touches);
                }
            }
            XlibEvent::WindowDragQuery(e) => {
                self.call_event_handler(&Event::WindowDragQuery(e))
            }
            XlibEvent::WindowCloseRequested(e) => {
                self.call_event_handler(&Event::WindowCloseRequested(e))
            }
            XlibEvent::TextPasteShortcut(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextPasteShortcut(e))
            }
            XlibEvent::TextInput(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextInput(e))
            }
            XlibEvent::TextComposition(window_id, update) => {
                self.linux_compose(window_id, update);
            }
            // PSESS: a drag has one target window and its position is in that window's
            // space; `drag_hits` state cycles after every drag event as on macOS/Windows.
            XlibEvent::Drag(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::Drag(e));
                self.drag_drop.cycle_drag();
            }
            XlibEvent::Drop(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::Drop(e));
                self.drag_drop.cycle_drag();
            }
            XlibEvent::DragEnd => {
                self.call_event_handler(&Event::DragEnd);
                self.drag_drop.cycle_drag();
            }
            XlibEvent::KeyDown(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::KeyDown(e))
            }
            XlibEvent::KeyUp(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::KeyUp(e))
            }
            XlibEvent::TextCopy(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextCopy(e))
            }
            XlibEvent::TextCut(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextCut(e))
            }
            XlibEvent::Timer(e) => {
                self.call_event_handler(&Event::Timer(e));
            }
            XlibEvent::Wake => {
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
            }
        }
        
    }

    pub(crate) fn handle_networking_events(&mut self) {
    }
    
    // No work means no deadline. A display fallback and the user's cap
    // constrain the same frame, so their waits overlap rather than stack.
    pub(in crate::os::linux) fn linux_frame_deadline(
        &self,
        now: Instant,
        animation_floor: Option<Instant>,
    ) -> Option<Instant> {
        if self.os.context_retry.parked() || (self.new_next_frames.is_empty()
            && !self.need_redrawing()
            && !self.demo_time_repaint
            && !self.any_passes_dirty())
        {
            return None;
        }
        let due = now + self.frame_pacer.delay(now);
        let due = self.os.egl_retry_at.map_or(due, |retry| due.max(retry));
        Some(match animation_floor {
            Some(floor) if !self.new_next_frames.is_empty() => due.max(floor),
            _ => due,
        })
    }

    // Ok(true) means at least one swap succeeded. Only display-wide errors
    // escape; a bad window must not prevent its siblings from presenting.
    pub(in crate::os::linux) fn linux_repaint(
        &mut self,
        now: f64,
        mut draw_window: impl FnMut(&mut Self, crate::pass::PassId, crate::window::WindowId) -> Result<bool, egl_sys::EGLint>,
    ) -> Result<bool, egl_sys::EGLint> {
        self.os.egl_retry_at = None;
        if self.need_redrawing() {
            self.call_draw_event();
        }
        if !self.demo_time_repaint && !self.any_passes_dirty() {
            return Ok(false);
        }
        let trace_start = self.frame_trace.as_ref().map(|_| Instant::now());
        let gl = self.os.opengl_cx.as_mut().unwrap();
        if let Err(error) = gl.begin_frame() {
            return self.linux_context_failed(error);
        }
        gl.record_renderer(&mut self.gpu_info);
        // Draw may already have run before a failed bind. Compile the pending
        // shaders with the recovered context even on a repaint without Draw.
        if !self.draw_shaders.compile_set.is_empty() {
            self.opengl_compile_shaders();
        }
        let mut presented = false;
        let passes_todo = self.compute_pass_repaint_order();
        self.repaint_id += 1;
        for &pass_id in passes_todo.iter() {
            self.passes[pass_id].set_time(now as f32);
            match self.passes[pass_id].parent {
                CxPassParent::Xr => {}
                CxPassParent::Window(window_id) => match draw_window(self, pass_id, window_id) {
                    Ok(swapped) => presented |= swapped,
                    Err(egl_sys::EGL_CONTEXT_LOST) => return self.linux_context_failed(egl_sys::EGL_CONTEXT_LOST),
                    Err(error) => {
                        crate::warning!("EGL window presentation failed: {error:#x}");
                    }
                },
                CxPassParent::Pass(_) | CxPassParent::None => {
                    self.draw_pass_to_texture(pass_id, None);
                }
            }
        }
        if presented {
            self.os.context_retry.reset();
        }
        if let (Some(trace), Some(start)) = (&self.frame_trace, trace_start) {
            trace.render(passes_todo.len(), start.elapsed());
        }
        Ok(presented)
    }

    fn linux_context_failed(&mut self, error: egl_sys::EGLint) -> Result<bool, egl_sys::EGLint> {
        crate::warning!("EGL context unavailable: {error:#x}");
        if error == egl_sys::EGL_CONTEXT_LOST {
            self.os.opengl_cx.as_mut().unwrap().destroy_context();
            self.invalidate_gl_resources();
            self.call_event_handler(&Event::ClearAtlasses);
        }
        self.os.context_retry.failed();
        self.os.defer_egl_frame(Instant::now());
        Err(error)
    }
    
    fn handle_platform_ops(&mut self, opengl_windows: &mut Vec<OpenglWindow>, xlib_app: &mut XlibApp) -> EventFlow {
        let mut ret = EventFlow::Poll;
        let mut ime_positioned = false;
        while let Some(op) = self.platform_ops.pop() {
            match op {
                CxOsOp::CreateWindow(window_id) => {
                    let window = &mut self.windows[window_id];
                    let opengl_window = OpenglWindow::new(
                        window_id,
                        self.os.opengl_cx.as_ref().unwrap(),
                        window.create_inner_size.unwrap_or(dvec2(800., 600.)),
                        window.create_position,
                        &window.create_title,
                    );
                    self.os.context_retry.reset();
                    window.window_geom = opengl_window.window_geom.clone();
                    opengl_windows.push(opengl_window);
                    window.is_created = true;
                    // A dynamically created window has no main draw list yet.
                    // Mapping/focus can request a GPU repaint before anything else
                    // schedules its first Draw event. Build its draw lists first;
                    // redraw_pass_and_child_passes cannot target an absent root.
                    self.redraw_all();
                },
                CxOsOp::CloseWindow(window_id) => {
                    self.call_event_handler(&Event::WindowClosed(WindowClosedEvent { window_id }));
                    if let Some(index) = opengl_windows.iter().position( | w | w.window_id == window_id) {
                        self.windows[window_id].is_created = false;
                        opengl_windows[index].surface.release(self);
                        opengl_windows[index].xlib_window.close_window();
                        opengl_windows.remove(index);
                        if opengl_windows.len() == 0 {
                            ret = EventFlow::Exit
                        }
                    }
                },
                CxOsOp::Quit=>{
                    ret = EventFlow::Exit
                }
                CxOsOp::MinimizeWindow(window_id) => {
                    if let Some(window) = opengl_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.xlib_window.minimize();
                    }
                },
                // PSESS: upstream `todo!()`; Deminiaturize maps a hidden or iconified window.
                CxOsOp::Deminiaturize(window_id) => {
                    if let Some(window) = opengl_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.hidden = false;
                        window.expose(self);
                        window.xlib_window.show();
                    }
                },
                CxOsOp::HideWindow(window_id) => {
                    if let Some(window) = opengl_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.hidden = true;
                        window.xlib_window.hide();
                    }
                },
                CxOsOp::MaximizeWindow(window_id) => {
                    if let Some(window) = opengl_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.xlib_window.maximize();
                    }
                },
                CxOsOp::RestoreWindow(window_id) => {
                    if let Some(window) = opengl_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.xlib_window.restore();
                    }
                },
                CxOsOp::ResizeWindow(window_id, size) => {
                    if let Some(window) = opengl_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.xlib_window.set_inner_size(size);
                    }
                },
                CxOsOp::RepositionWindow(window_id, size) => {
                    if let Some(window) = opengl_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.xlib_window.set_position(size);
                    }
                },
                CxOsOp::CopyToClipboard(content) => {
                    if let Some(window) = opengl_windows.get(0) {
                        unsafe {
                            xlib_app.clipboard.copy(content, window.xlib_window.window.unwrap(), x11_sys::CurrentTime as x11_sys::Time)
                        }
                    }
                }
                CxOsOp::SetCursor(cursor) => {
                    xlib_app.set_mouse_cursor(cursor);
                },
                CxOsOp::StartTimer {timer_id, interval, repeats} => {
                    xlib_app.start_timer(timer_id, interval, repeats);
                },
                CxOsOp::StopTimer(timer_id) => {
                    xlib_app.stop_timer(timer_id);
                },
                CxOsOp::ShowTextIME(area, pos) => {
                    let target = self.linux_ime_window();
                    if !ime_positioned && area.is_valid(self) && self.area_window_id(area) == target {
                        if let Some(window) = opengl_windows.iter_mut().find(|w| Some(w.window_id) == target) {
                            window.xlib_window.set_ime_spot(area.clipped_rect(self).pos + pos);
                            ime_positioned = true;
                        }
                    }
                }
                CxOsOp::HideTextIME => ime_positioned = true,
                e=>{
                    crate::error!("Not implemented on this platform: CxOsOp::{:?}", e);
                }
            }
        }
        ret
    }
}

impl CxOsApi for Cx {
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
        self.native_load_dependencies();
    }
    
    fn spawn_thread<F>(&mut self, f: F) where F: FnOnce() + Send + 'static {
        std::thread::spawn(f);
    }
    
    fn seconds_since_app_start(&self)->f64{
        Instant::now().duration_since(self.os.start_time.unwrap()).as_secs_f64()
    }
    
    fn open_url(&mut self, _url:&str, _in_place:OpenUrlInPlace){
        crate::error!("open_url not implemented on this platform");
    }
}

#[derive(Default)]
pub struct CxOs {
    pub(crate) media: CxLinuxMedia,
    pub (crate) stdin_timers: PollTimers,
    pub (crate) start_time: Option<Instant>,
    pub(in crate::os::linux) opengl_cx: Option<OpenglCx>,
    pub(in crate::os::linux) context_retry: EglRetry,
    egl_retry_at: Option<Instant>,
    pub(in crate::os::linux) ime: super::super::ime::LinuxIme,
    pub(crate) focus_generation: u64,
    pub(crate) dark_appearance: Option<bool>,
}

impl CxOs{
    fn defer_egl_frame(&mut self, now: Instant) {
        self.egl_retry_at = Some(now + Duration::from_secs_f64(1. / 60.));
    }

    pub(crate) fn gl(&self)->&LibGl{
        &self.opengl_cx.as_ref().unwrap().libgl
    }
}
