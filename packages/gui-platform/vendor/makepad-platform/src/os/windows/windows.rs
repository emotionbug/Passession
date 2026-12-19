use {
    std::{
        time::{Duration, Instant},
        rc::Rc,
        cell::RefCell,
    },
    crate::{
        makepad_live_id::*,
        area::Area,
        cx::*,
        event::*,
        ime_composer::ImeComposer,
        thread::SignalToUI,
        os::{
            windows::{
                windows_media::CxWindowsMedia,
                win32_event::*,
                d3d11::{D3d11Window, D3d11Cx},
                win32_app::*,
                win32_window::Win32Window,
            },
            cx_native::EventFlow,
        },
        makepad_math::*,
        pass::{CxPassParent, PassId},
        cx_api::{CxOsApi, CxOsOp, OpenUrlInPlace},
        window::CxWindowPool,
        windows::Win32::Graphics::Direct3D11::ID3D11Device,
    }
};

impl Cx {
    
    pub fn event_loop(cx: Rc<RefCell<Cx >>) {
        
        cx.borrow_mut().self_ref = Some(cx.clone());
        cx.borrow_mut().os_type = OsType::Windows;
        
        let d3d11_cx = match D3d11Cx::new(&mut cx.borrow_mut().gpu_info) {
            Ok(device) => Rc::new(RefCell::new(device)),
            Err(error) => {
                crate::error!("Could not initialize D3D11 (including WARP): {error}");
                return;
            }
        };

        // hack: store ID3D11Device in CxOs, so texture-related operations become possible on the makepad/studio side, yet don't completely destroy the code there
        cx.borrow_mut().os.d3d11_device = Some(d3d11_cx.borrow().device.clone());

        for arg in std::env::args() {
            if arg == "--stdin-loop" {
                let mut cx = cx.borrow_mut();
                cx.in_makepad_studio = true;
                let mut d3d11_cx = d3d11_cx.borrow_mut();
                return cx.stdin_event_loop(&mut d3d11_cx);
            }
        }
        
        let d3d11_windows = Rc::new(RefCell::new(Vec::new()));
        let factory = d3d11_cx.borrow().factory.clone();
        
        init_win32_app_global(Box::new({
            let cx = cx.clone();
            move | event | {
                let mut cx = cx.borrow_mut();
                let mut d3d11_cx = d3d11_cx.borrow_mut();
                let mut d3d11_windows = d3d11_windows.borrow_mut();
                cx.win32_event_callback(event, &mut d3d11_cx, &mut d3d11_windows)
            }
        }));
        cx.borrow_mut().call_event_handler(&Event::Startup);
        cx.borrow_mut().redraw_all();
        Win32App::event_loop(factory);
    }
    
    fn win32_event_callback(
        &mut self,
        event: Win32Event,
        d3d11_cx: &mut D3d11Cx,
        d3d11_windows: &mut Vec<D3d11Window>
    ) -> EventFlow {
        if let EventFlow::Exit = self.handle_platform_ops(d3d11_windows, d3d11_cx) {
            return EventFlow::Exit
        }
        
        match event {
            Win32Event::AppGotFocus(window_id) => { // repaint all window passes. Metal sometimes doesnt flip buffers when hidden/no focus
                self.set_window_keyboard_focus(window_id, true);
                for window in d3d11_windows.iter_mut() {
                    if let Some(main_pass_id) = self.windows[window.window_id].main_pass_id {
                        self.repaint_pass(main_pass_id);
                    }
                }
                self.call_event_handler(&Event::AppGotFocus);
            }
            Win32Event::AppLostFocus(window_id) => {
                self.set_window_keyboard_focus(window_id, false);
                self.call_event_handler(&Event::AppLostFocus);
            }
            Win32Event::WindowResizeLoopStart(window_id) => {
                if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == window_id) {
                    window.start_resize();
                }
            }
            Win32Event::WindowResizeLoopStop(window_id) => {
                if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == window_id) {
                    window.stop_resize();
                }
            }
            Win32Event::WindowGeomChange(mut re) => { // do this here because mac
               
                if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == re.window_id) {
                    if let Some(dpi_override) = self.windows[re.window_id].dpi_override {
                        re.new_geom.inner_size *= re.new_geom.dpi_factor / dpi_override;
                        re.new_geom.dpi_factor = dpi_override;
                    }
                                        
                    window.window_geom = re.new_geom.clone();
                    self.windows[re.window_id].window_geom = re.new_geom.clone();
                    // redraw just this windows root draw list
                    if re.old_geom.inner_size != re.new_geom.inner_size {
                        
                        if let Some(main_pass_id) = self.windows[re.window_id].main_pass_id {
                            self.redraw_pass_and_child_passes(main_pass_id);
                        }
                    }
                }
                // ok lets not redraw all, just this window
                self.redraw_all();
                self.call_event_handler(&Event::WindowGeomChange(re));
            }
            Win32Event::WindowClosed(wc) => {
                let window_id = wc.window_id;
                self.call_event_handler(&Event::WindowClosed(wc));
                // lets remove the window from the set
                self.windows[window_id].is_created = false;
                if let Some(index) = d3d11_windows.iter().position( | w | w.window_id == window_id) {
                    d3d11_windows.remove(index);
                    if d3d11_windows.len() == 0 {
                        self.call_event_handler(&Event::Shutdown);
                        return EventFlow::Exit
                    }
                }
            }
            Win32Event::Paint | Win32Event::Signal => {
                if matches!(event, Win32Event::Signal) {
                    self.handle_windows_signals();
                    // A signal may open a window or start a timer. Apply those
                    // ops before painting, even inside a native modal loop.
                    if let EventFlow::Exit = self.handle_platform_ops(d3d11_windows, d3d11_cx) {
                        return EventFlow::Exit;
                    }
                }
                let occlusion_changed = OCCLUSION_CHANGED.replace(false);
                for window in d3d11_windows.iter_mut() {
                    let was_drawable = window.drawable;
                    window.update_drawable(occlusion_changed);
                    if window.drawable && !was_drawable {
                        if let Some(pass) = self.windows[window.window_id].main_pass_id {
                            self.repaint_pass_and_child_passes(pass);
                        }
                    }
                }
                if !d3d11_windows.iter().any(|window| window.drawable) {
                    self.frame_pacer.reset();
                    return self.windows_idle_flow(None);
                }
                if !self.windows_paint_pending(d3d11_windows) {
                    return self.windows_idle_flow(None);
                }

                // WM_SIZE, modal timers and UI wakes all enter here. Don't take
                // the next-frame set, draw event or pass damage until admitted.
                let now = Instant::now();
                let delay = self.frame_pacer.delay(now);
                if !delay.is_zero() {
                    return self.windows_idle_flow(Some(now + delay));
                }
                if self.frame_pacer.hz() == 0 && !self.new_next_frames.is_empty() {
                    // With no cap, a tick that never presented has no vsync
                    // backpressure. If DWM is unavailable, wait interruptibly.
                    if let Some(until) = self.os.unsynced_until {
                        if now < until && unsafe { crate::windows::Win32::Graphics::Dwm::DwmFlush() }.is_err() {
                            return self.windows_idle_flow(Some(until));
                        }
                    }
                }
                self.frame_pacer.record(now);
                if !self.new_next_frames.is_empty() {
                    self.call_next_frame_event(with_win32_app(|app| app.time_now()));
                }
                if self.need_redrawing() {
                    self.call_draw_event();
                    self.hlsl_compile_shaders(&d3d11_cx);
                }
                let presented = self.handle_repaint(d3d11_windows, d3d11_cx);
                self.os.unsynced_until = (!presented && self.frame_pacer.hz() == 0)
                    .then(|| now + Duration::from_millis(17));
                if !self.windows_paint_pending(d3d11_windows) {
                    return self.windows_idle_flow(None);
                }
                let now = Instant::now();
                let delay = self.frame_pacer.delay(now);
                if !delay.is_zero() {
                    return self.windows_idle_flow(Some(now + delay));
                }
            }
            Win32Event::MouseDown(e) => {
                self.fingers.process_tap_count(
                    e.abs,
                    e.time
                );
                self.fingers.mouse_down(e.button, e.window_id);
                self.call_event_handler(&Event::MouseDown(e.into()))
            }
            Win32Event::MouseMove(e) => {
                self.call_event_handler(&Event::MouseMove(e.into()));
                self.fingers.cycle_hover_area(live_id!(mouse).into());
                self.fingers.switch_captures();
            }
            Win32Event::MouseUp(e) => {
                
                let button = e.button;
                self.call_event_handler(&Event::MouseUp(e.into()));
                self.fingers.mouse_up(button);
                self.fingers.cycle_hover_area(live_id!(mouse).into());
            }
            Win32Event::MouseLeave(e) => {
                self.call_event_handler(&Event::MouseLeave(e.into()));
                self.fingers.cycle_hover_area(live_id!(mouse).into());
                self.fingers.switch_captures();
            }
            Win32Event::Scroll(e) => {
                self.call_event_handler(&Event::Scroll(e.into()))
            }
            Win32Event::WindowDragQuery(e) => {
                self.call_event_handler(&Event::WindowDragQuery(e))
            }
            Win32Event::WindowCloseRequested(e) => {
                self.call_event_handler(&Event::WindowCloseRequested(e))
            }
            Win32Event::TextPasteShortcut(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextPasteShortcut(e))
            }
            Win32Event::TextInput(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextInput(e))
            }
            Win32Event::TextComposition(window_id, update) => {
                // Snapshots are built from the published editor's mirror: only that
                // editor, while it has key focus, may receive them.
                if self.has_key_focus(self.os.ime.area()) {
                    for event in self.os.ime.compose(update) {
                        self.call_window_event_handler(window_id, &Event::TextIme(event));
                    }
                }
            }
            // PSESS: a drag has one target window and its position is in that window's
            // space; other windows must not hit-test it.
            Win32Event::Drag(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::Drag(e));
                self.drag_drop.cycle_drag();
            },
            Win32Event::Drop(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::Drop(e));
                self.drag_drop.cycle_drag();
            },
            Win32Event::DragEnd => {
                // send MouseUp
                self.call_event_handler(&Event::MouseUp(MouseUpEvent {
                    abs: dvec2(-100000.0, -100000.0),
                    button: MouseButton::PRIMARY,
                    window_id: CxWindowPool::id_zero(),
                    modifiers: Default::default(),
                    time: 0.0
                }));
                self.fingers.mouse_up(MouseButton::PRIMARY);
                self.fingers.cycle_hover_area(live_id!(mouse).into());

                // PSESS: upstream never told the application that a drag ended here.
                self.call_event_handler(&Event::DragEnd);
                self.drag_drop.cycle_drag();
            }
            Win32Event::KeyDown(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::KeyDown(e))
            }
            Win32Event::KeyUp(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::KeyUp(e))
            }
            Win32Event::TextCopy(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextCopy(e))
            }
            Win32Event::TextCut(window_id, e) => {
                self.call_window_event_handler(window_id, &Event::TextCut(e))
            }
            Win32Event::Timer(e) => {
                self.call_event_handler(&Event::Timer(e))
            }
        }
        
        EventFlow::Poll
    }

    fn windows_pass_drawable(&self, pass: PassId, windows: &[D3d11Window]) -> bool {
        match self.get_pass_window_id(pass) {
            Some(id) => windows.iter().any(|window| window.window_id == id && window.drawable),
            None => !matches!(self.passes[pass].parent, CxPassParent::Xr),
        }
    }

    fn windows_paint_pending(&self, windows: &[D3d11Window]) -> bool {
        !self.new_next_frames.is_empty() || self.need_redrawing() || self.demo_time_repaint
            || self.passes.id_iter().any(|pass| {
                self.passes[pass].paint_dirty && self.windows_pass_drawable(pass, windows)
            })
    }

    fn windows_idle_flow(&self, deadline: Option<Instant>) -> EventFlow {
        with_win32_app(|app| app.frame_deadline = deadline);
        if self.platform_ops.is_empty() && !self.os.ime_cancel && self.os.ime_notify.is_empty() {
            EventFlow::Wait
        } else {
            EventFlow::Poll
        }
    }

    pub(super) fn handle_windows_signals(&mut self) {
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
        self.handle_networking_events();
    }
    
    fn handle_repaint(&mut self, d3d11_windows: &mut [D3d11Window], d3d11_cx: &mut D3d11Cx) -> bool {
        let trace_start = self.frame_trace.as_ref().map(|_| std::time::Instant::now());
        let mut rendered = 0;
        let mut presented = false;
        let mut passes_todo = Vec::new();
        self.compute_pass_repaint_order(&mut passes_todo);
        self.repaint_id += 1;
        for pass_id in &passes_todo {
            self.passes[*pass_id].set_time(with_win32_app(|app| app.time_now() as f32));
            match self.passes[*pass_id].parent.clone() {
                CxPassParent::Xr => {}
                CxPassParent::Window(window_id) => {
                    if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == window_id) {
                        if !window.drawable {
                            continue;
                        }
                        //let dpi_factor = window.window_geom.dpi_factor;                        
                        window.resize_buffers(&d3d11_cx);
                        self.draw_pass_to_window(*pass_id, true, window, d3d11_cx);
                        rendered += 1;
                        presented |= window.drawable;
                    }
                }
                CxPassParent::Pass(_) | CxPassParent::None => {
                    if self.windows_pass_drawable(*pass_id, d3d11_windows) {
                        self.draw_pass_to_texture(*pass_id, d3d11_cx, None);
                        rendered += 1;
                    }
                }
            }
        }
        if let (Some(trace), Some(start)) = (&self.frame_trace, trace_start) {
            trace.render(rendered, start.elapsed());
        }
        presented
    }
    
    pub(crate) fn handle_networking_events(&mut self) {
        let mut out = Vec::new();
        while let Ok(event) = self.os.network_response.receiver.try_recv(){
            out.push(event);
        }
        if out.len()>0{
            self.call_event_handler(& Event::NetworkResponses(out))
        }
    }
    
    fn handle_platform_ops(&mut self, d3d11_windows: &mut Vec<D3d11Window>, d3d11_cx: &D3d11Cx) -> EventFlow {
        let mut ret = EventFlow::Poll;
        let mut geom_changes = Vec::new();
        // Ops pop newest first: only the latest IME request reflects the current caret.
        let mut ime_applied = false;
        // Inline composition is on while an editor is mirrored. An interrupted composition
        // is discarded in the input method (its notifications re-enter while this callback
        // runs and are dropped) and a still-focused editor learns that it ended.
        let ime_inline = self.os.ime.has_editor();
        let ime_cancel = std::mem::take(&mut self.os.ime_cancel);
        for window in d3d11_windows.iter_mut() {
            window.win32_window.ime_inline = ime_inline;
            if ime_cancel {
                window.win32_window.cancel_ime_composition();
            }
        }
        for event in std::mem::take(&mut self.os.ime_notify) {
            if self.has_key_focus(self.os.ime.area()) {
                self.call_event_handler(&Event::TextIme(event));
            }
        }
        while let Some(op) = self.platform_ops.pop() {
            match op {
                CxOsOp::CreateWindow(window_id) => {
                    let window = &mut self.windows[window_id];
                    let d3d11_window = D3d11Window::new(
                        window_id,
                        &d3d11_cx,
                        window.create_inner_size.unwrap_or(dvec2(800., 600.)),
                        window.create_position,
                        &window.create_title
                    );
                    
                    window.window_geom = d3d11_window.window_geom.clone();
                    d3d11_windows.push(d3d11_window);
                    window.is_created = true;
                    geom_changes.push(WindowGeomChangeEvent{
                        window_id,
                        old_geom: window.window_geom.clone(),
                        new_geom: window.window_geom.clone()
                    });
                },
                CxOsOp::CloseWindow(window_id) => {
                    self.call_event_handler(&Event::WindowClosed(WindowClosedEvent { window_id }));
                    if let Some(index) = d3d11_windows.iter().position( | w | w.window_id == window_id) {
                        self.windows[window_id].is_created = false;
                        d3d11_windows[index].win32_window.close_window();
                        d3d11_windows.remove(index);
                        if d3d11_windows.len() == 0 {
                            ret = EventFlow::Exit
                        }
                    }
                },
                CxOsOp::MinimizeWindow(window_id) => {
                    if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.win32_window.minimize();
                    }
                },
                // PSESS: upstream `todo!()`; Deminiaturize shows a hidden or minimized window.
                CxOsOp::Deminiaturize(window_id) => {
                    if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.win32_window.show_again();
                    }
                },
                CxOsOp::HideWindow(window_id) => {
                    if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.win32_window.hide();
                    }
                },
                CxOsOp::MaximizeWindow(window_id) => {
                    if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.win32_window.maximize();
                    }
                },
                CxOsOp::ResizeWindow(window_id, size) => {
                    if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.win32_window.set_inner_size(size);
                    }
                }
                CxOsOp::RepositionWindow(window_id, pos) => {
                    if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.win32_window.set_position(pos);
                    }
                }
                CxOsOp::RestoreWindow(window_id) => {
                    if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.win32_window.restore();
                    }
                },
                CxOsOp::Quit=>{
                    ret = EventFlow::Exit
                }
                CxOsOp::SetTopmost(window_id, is_topmost) => {
                    if d3d11_windows.len() == 0 {
                        self.platform_ops.insert(0, CxOsOp::SetTopmost(window_id, is_topmost));
                        continue;
                    }
                    if let Some(window) = d3d11_windows.iter_mut().find( | w | w.window_id == window_id) {
                        window.win32_window.set_topmost(is_topmost);
                    }
                }
                CxOsOp::CopyToClipboard(content) => {
                    unsafe {
                        Win32Window::copy_to_clipboard(&content);
                    }
                },
                CxOsOp::SetCursor(cursor) => {
                    with_win32_app(|app| app.set_mouse_cursor(cursor));
                },
                CxOsOp::StartTimer {timer_id, interval, repeats} => {
                    with_win32_app(|app| app.start_timer(timer_id, interval, repeats));
                },
                CxOsOp::StopTimer(timer_id) => {
                    with_win32_app(|app| app.stop_timer(timer_id));
                },
                CxOsOp::StartDragging(dragged_item) => {
                    with_win32_app(|app| app.start_dragging(dragged_item));
                },
                CxOsOp::HttpRequest {request_id, request} => {
                    use crate::os::windows::http::WindowsHttpSocket;
                    WindowsHttpSocket::open(request_id, request, self.os.network_response.sender.clone());
                },
                CxOsOp::ShowTextIME(area, pos) => {
                    if !std::mem::replace(&mut ime_applied, true) {
                        let pos = area.clipped_rect(self).pos + pos;
                        let caret_height = self.ime_caret_height;
                        for window in d3d11_windows.iter_mut() {
                            window.win32_window.set_ime_spot(pos, caret_height);
                        }
                    }
                }
                CxOsOp::HideTextIME => {
                    if !std::mem::replace(&mut ime_applied, true) {
                        for window in d3d11_windows.iter_mut() {
                            window.win32_window.clear_ime_spot();
                        }
                    }
                }
                e=>{
                    crate::error!("Not implemented on this platform: CxOsOp::{:?}", e);
                }
            }
        }
        if geom_changes.len()>0{
            self.redraw_all();
            for geom_change in geom_changes{
                self.call_event_handler(&Event::WindowGeomChange(geom_change));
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
        if std::env::args().find( | v | v == "--stdin-loop").is_none() {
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

impl Cx {
    /// Mirrors the focused editor for inline composition (`ImeComposer`).
    pub(crate) fn windows_update_text_input(&mut self, area: Area, editor: u64, text: &str, start: usize, end: usize) {
        if !area.is_valid(self) || !self.has_key_focus(area) {
            return;
        }
        let interruption = self.os.ime.publish(area, editor, text, start, end);
        self.os.ime_cancel |= interruption.cancel;
        self.os.ime_notify.extend(interruption.notify);
    }

    pub(crate) fn windows_clear_text_input(&mut self, area: Area) {
        if self.os.ime.clear(area) {
            self.os.ime_cancel = true;
        }
    }
}

#[derive(Default)]
pub struct CxOs {
    pub (crate) start_time: Option<Instant>,
    pub (crate) media: CxWindowsMedia,
    pub (crate) d3d11_device: Option<ID3D11Device>,
    unsynced_until: Option<Instant>,
    pub (crate) network_response: NetworkResponseChannel,
    /// The focused editor mirrored for inline input-method composition.
    pub (crate) ime: ImeComposer,
    /// Discard the input method's composition at the next platform-op pass.
    pub (crate) ime_cancel: bool,
    /// Snapshots telling a still-focused editor its composition ended.
    pub (crate) ime_notify: Vec<TextImeEvent>,
    //pub (crate) new_frame_being_rendered: Option<crate::cx_stdin::PresentableDraw>,
}
