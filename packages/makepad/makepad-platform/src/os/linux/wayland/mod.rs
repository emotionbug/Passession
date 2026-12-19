//! Native Wayland shell. Winit owns xdg-shell, seats, fractional scaling,
//! decorations and text-input-v3. Makepad keeps its existing EGL renderer.
pub mod data;
mod input;
mod window;

use super::{
    select_timer::SelectTimers,
    x11::{opengl_x11::OpenglCx, xlib_event::XlibEvent as InputEvent},
};
use crate::{
    cursor::MouseCursor, cx::Cx, cx_api::CxOsOp, event::*, makepad_math::dvec2, window::WindowId,
};
use data::{Data, Transfer};
use std::{
    cell::{Cell, RefCell},
    env,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use window::View;
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    platform::{run_on_demand::EventLoopExtRunOnDemand, wayland::EventLoopBuilderExtWayland},
    raw_window_handle::{HasDisplayHandle, RawDisplayHandle},
    window::{ActivationToken, Fullscreen, UserAttentionType, WindowId as NativeId},
};

const EGL_PLATFORM_WAYLAND_KHR: u32 = 0x31D8;

enum Message {
    Wake,
    Activate(Option<String>),
}

// A process can create a Winit event loop only once. Coalesce worker posts,
// just like the eventfd used by X11. No worker ever touches a window.
static PROXY: OnceLock<EventLoopProxy<Message>> = OnceLock::new();
static POSTED: AtomicBool = AtomicBool::new(false);

pub fn active() -> bool {
    PROXY.get().is_some()
}

pub(super) fn wake() -> bool {
    let Some(proxy) = PROXY.get() else { return false };
    if !POSTED.swap(true, Ordering::AcqRel) {
        let _ = proxy.send_event(Message::Wake);
    }
    true
}

pub fn activate(token: Option<String>) {
    if let Some(proxy) = PROXY.get() {
        let _ = proxy.send_event(Message::Activate(token));
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Backend {
    X11,
    Wayland,
    PreferWayland,
}

fn select_backend(preference: &str, session: &str, wayland: bool, x11: bool) -> Backend {
    match preference {
        "x11" => Backend::X11,
        "wayland" => Backend::Wayland,
        _ if x11 && session == "x11" => Backend::X11,
        _ if wayland || session == "wayland" => {
            if x11 {
                Backend::PreferWayland
            } else {
                Backend::Wayland
            }
        }
        _ => Backend::X11,
    }
}

/// Fall back only before Startup: a failed connection must never replay a
/// launch, dispatch a deep link twice or reinitialize the daemon.
pub(super) fn run(cx: &Rc<RefCell<Cx>>) -> bool {
    let present = |name| env::var_os(name).is_some_and(|v| !v.is_empty());
    let backend = select_backend(
        &env::var("PSESS_LINUX_BACKEND").unwrap_or_default(),
        &env::var("XDG_SESSION_TYPE").unwrap_or_default(),
        present("WAYLAND_DISPLAY") || present("WAYLAND_SOCKET"),
        present("DISPLAY"),
    );
    if backend == Backend::X11 {
        return false;
    }
    let (mut event_loop, gl, data) = match connect() {
        Ok(connected) => connected,
        Err(error) if backend == Backend::PreferWayland => {
            crate::warning!("Wayland unavailable ({error}); falling back to X11");
            return false;
        }
        Err(error) => panic!("Cannot start native Wayland client: {error}"),
    };
    let _ = PROXY.set(event_loop.create_proxy());
    cx.borrow_mut().os.opengl_cx = Some(gl);
    let mut app = App {
        cx,
        views: Vec::new(),
        hidden: Vec::new(),
        timers: SelectTimers::new(),
        due: Vec::new(),
        data,
        token: env::var("XDG_ACTIVATION_TOKEN").ok().map(ActivationToken::from_raw),
        idle_frame: None,
        frame_targets: FrameTargets::default(),
    };
    // Borrow the event loop so its wl_display outlives the data queue, EGL
    // display and every native surface, including on compositor disconnect.
    let result = event_loop.run_app_on_demand(&mut app);
    let mut cx = cx.borrow_mut();
    for view in app.views.drain(..) {
        view.release(&mut cx);
    }
    drop(app);
    cx.os.opengl_cx.take().unwrap().terminate();
    if let Err(error) = result {
        crate::error!("Wayland event loop: {error}");
    }
    true
}

fn connect() -> Result<(EventLoop<Message>, OpenglCx, Data), String> {
    if !wayland_egl::is_available() {
        return Err("libwayland-egl unavailable".into());
    }
    let event_loop = EventLoop::<Message>::with_user_event()
        .with_wayland()
        .build()
        .map_err(|e| e.to_string())?;
    let display = event_loop.display_handle().map_err(|e| e.to_string())?;
    let RawDisplayHandle::Wayland(handle) = display.as_raw() else {
        unreachable!("Wayland-only event loop")
    };
    // Both users borrow Winit's wl_display; no extra compositor connection.
    let display = handle.display.as_ptr();
    let data = unsafe { Data::new(display) }?;
    let gl = unsafe { OpenglCx::from_egl_platform_display(EGL_PLATFORM_WAYLAND_KHR, display) }?;
    Ok((event_loop, gl, data))
}

struct App<'a> {
    cx: &'a RefCell<Cx>,
    views: Vec<View>,
    hidden: Vec<WindowId>,
    timers: SelectTimers,
    due: Vec<u64>,
    data: Data,
    token: Option<ActivationToken>,
    idle_frame: Option<Instant>,
    frame_targets: FrameTargets,
}

#[derive(Default)]
struct FrameTargets {
    all: bool,
    windows: Vec<WindowId>,
}

impl FrameTargets {
    fn collect(&mut self, cx: &Cx) {
        self.windows.clear();
        let draw = &cx.new_draw_event;
        self.all = draw.redraw_all || cx.demo_time_repaint;
        if self.all { return; }

        // Resolve each requested root once, including nested texture passes.
        // A list not yet attached to a live window can be claimed during Draw;
        // in that case retain the full redraw wakeup.
        for &root in draw.draw_lists().iter().chain(draw.draw_lists_and_children()) {
            let Some(window) = cx.draw_lists.checked_index(root)
                .and_then(|list| list.pass_id)
                .and_then(|pass| cx.get_pass_window_id(pass))
                .filter(|&id| cx.windows.is_valid(id))
            else {
                self.all = true;
                return;
            };
            self.include(window);
        }
        // A repaint without Draw may still need its consumer's frame before
        // repaint_order has propagated the dirty texture to the window.
        for &pass in cx.passes.dirty_ids().iter() {
            if let Some(window) = cx.get_pass_window_id(pass) {
                self.include(window);
            }
        }
    }

    fn include(&mut self, id: WindowId) {
        if !self.windows.contains(&id) { self.windows.push(id); }
    }

    fn wants(&self, id: WindowId) -> bool {
        self.all || self.windows.contains(&id)
    }
}

impl ApplicationHandler<Message> for App<'_> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let mut cx = self.cx.borrow_mut();
        cx.call_event_handler(&Event::Startup);
        cx.redraw_all();
        cx.linux_input(InputEvent::Wake);
        self.platform_ops(&mut cx, event_loop);
    }

    fn user_event(&mut self, _: &ActiveEventLoop, message: Message) {
        match message {
            Message::Wake => {
                POSTED.store(false, Ordering::Release);
                self.cx.borrow_mut().linux_input(InputEvent::Wake);
            }
            Message::Activate(token) => {
                if let Some(&id) = self.hidden.first() {
                    self.token = token.map(ActivationToken::from_raw);
                    self.cx.borrow_mut().push_unique_platform_op(CxOsOp::Deminiaturize(id));
                } else if let Some(view) = self.views.first() {
                    if let Some(token) = token {
                        // The view is alive for this synchronous request.
                        if let Err(error) = unsafe { self.data.activate(view.surface, token) } {
                            crate::warning!("Wayland activation: {error}");
                        }
                    } else {
                        view.native.request_user_attention(Some(UserAttentionType::Informational));
                    }
                }
            }
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, native: NativeId, event: WindowEvent) {
        let Some(view) = self.views.iter_mut().find(|v| v.native.id() == native) else {
            return; // final events from a withdrawn surface
        };
        let mut cx = self.cx.borrow_mut();
        let id = view.id;
        if matches!(&event, WindowEvent::Focused(true) | WindowEvent::Occluded(false)
            | WindowEvent::MouseInput { .. } | WindowEvent::MouseWheel { .. } | WindowEvent::KeyboardInput { .. })
        {
            view.egl.retry.resume(&mut cx, id);
        }
        match event {
            WindowEvent::CloseRequested => {
                let accept_close = Rc::new(Cell::new(true));
                cx.call_event_handler(&Event::WindowCloseRequested(WindowCloseRequestedEvent {
                    window_id: id,
                    accept_close: accept_close.clone(),
                }));
                if accept_close.get() {
                    cx.push_unique_platform_op(CxOsOp::CloseWindow(id));
                }
            }
            WindowEvent::Focused(focused) => {
                cx.set_window_keyboard_focus(id, focused);
                if focused {
                    view.request_frame();
                    cx.call_event_handler(&Event::AppGotFocus);
                } else {
                    view.input = input::Input::default();
                    cx.call_event_handler(&Event::AppLostFocus);
                }
            }
            WindowEvent::Resized(size) => view.resize(&mut cx, size),
            WindowEvent::ScaleFactorChanged { .. } => {
                view.resize(&mut cx, view.native.inner_size())
            }
            WindowEvent::RedrawRequested => view.frame.granted(),
            // Input from the previous focus can still be queued in this
            // dispatch batch. Install the new target only at about_to_wait.
            WindowEvent::Ime(_) if !view.accepts_ime(&cx) => {}
            _ => view.input.handle(&mut cx, id, event, self.timers.time_now(), &self.data),
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if event_loop.exiting() {
            return;
        }
        let mut cx = self.cx.borrow_mut();
        for view in &mut self.views {
            view.input.flush(&mut cx, view.id);
        }
        for transfer in self.data.drain() {
            deliver(&mut cx, &self.views, transfer);
        }
        self.timers.update_timers(&mut self.due);
        let now = self.timers.time_now();
        for &timer_id in &self.due {
            cx.linux_input(InputEvent::Timer(TimerEvent { timer_id, time: Some(now) }));
        }
        self.platform_ops(&mut cx, event_loop);
        let frame = self.schedule_frame(&mut cx, event_loop);
        let deadline = match (self.timers.next_deadline(), frame) {
            (Some(timer), Some(frame)) => Some(timer.min(frame)),
            (timer, frame) => timer.or(frame),
        };
        event_loop.set_control_flow(deadline.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        self.cx.borrow_mut().call_event_handler(&Event::Shutdown);
    }
}

impl App<'_> {
    fn schedule_frame(&mut self, cx: &mut Cx, event_loop: &ActiveEventLoop) -> Option<Instant> {
        while !event_loop.exiting() && !self.views.is_empty() {
            let start = Instant::now();
            let redraw = cx.need_redrawing();
            let animation_floor = self.idle_frame.filter(|_| !redraw && !cx.any_passes_dirty());
            let Some(due) = cx.linux_frame_deadline(start, animation_floor) else {
                // An unsolicited notification for an idle surface must not
                // consume the next frame slot for an unrelated surface.
                for view in self.views.iter_mut().filter(|v| v.frame.ready) {
                    view.frame.ready = false;
                }
                return None;
            };
            if due > start {
                // Keep any RedrawRequested already delivered. A timer or
                // input wake before the deadline must not request it again.
                return Some(due);
            }
            if self.views.iter().any(|v| v.frame.ready) {
                cx.frame_pacer.record(start);
                self.draw(cx, start);
                self.platform_ops(cx, event_loop);
                // Draw consumed all ready views. Schedule only work left
                // over, using the post-swap clock and possibly a new cap.
                continue;
            }
            let single = self.views.len() == 1;
            if !single { self.frame_targets.collect(cx); }
            let mut scheduled = false;
            for view in self.views.iter_mut().filter(|v| !v.egl.retry.parked()) {
                if single || self.frame_targets.wants(view.id) {
                    view.request_frame();
                    scheduled = true;
                }
            }
            if !scheduled {
                let clock = self.views.iter_mut().filter(|v| !v.egl.retry.parked())
                    .min_by_key(|v| Some(v.id) != cx.keyboard_window)?;
                clock.request_frame();
            }
            // A retry can reuse this surface's uncommitted frame slot without
            // receiving another RedrawRequested from the compositor.
            if !self.views.iter().any(|v| v.frame.ready) {
                break;
            }
        }
        None
    }

    fn draw(&mut self, cx: &mut Cx, start: Instant) {
        let now = start.duration_since(self.timers.time_start).as_secs_f64();
        if !cx.new_next_frames.is_empty() {
            cx.call_next_frame_event(now);
        }
        let result = cx.linux_repaint(now, |cx, pass, id| {
            if let Some(view) = self.views.iter_mut().find(|view| view.id == id) {
                if view.egl.retry.parked() {
                    cx.passes.clear_dirty(pass);
                } else if view.frame.ready {
                    return view.draw(cx, pass);
                }
            } else {
                // A hidden logical window has no buffer. Reopening redraws it.
                cx.passes.clear_dirty(pass);
            }
            Ok(false)
        });
        for view in &mut self.views {
            view.frame.ready = false;
            if let Err(error) = result {
                view.egl.context_failed(error);
            }
        }
        // No swap means no wl_surface.frame to pace an animation-only tick.
        self.idle_frame = (result != Ok(true) && !cx.new_next_frames.is_empty())
            .then(|| start + Duration::from_secs_f64(1. / 60.));
    }

    fn withdraw(&mut self, cx: &mut Cx, id: WindowId) {
        if let Some(index) = self.views.iter().position(|v| v.id == id) {
            cx.set_window_keyboard_focus(id, false);
            self.views.remove(index).release(cx);
        }
    }

    fn platform_ops(&mut self, cx: &mut Cx, event_loop: &ActiveEventLoop) {
        let (target, reset) = cx.linux_ime_target();
        let theme = cx.os.dark_appearance.map(window::theme);
        for view in &mut self.views {
            view.set_ime(
                (target == Some(view.id)).then_some((cx.os.ime.purpose, cx.os.focus_generation)),
                reset,
            );
            if view.theme != theme {
                view.native.set_theme(theme);
                view.theme = theme;
            }
        }
        // Makepad queues newest first. A caret update from the previous editor
        // must not overwrite the new editor's position during a focus switch.
        let mut positioned = false;
        while let Some(op) = cx.platform_ops.pop() {
            match op {
                CxOsOp::CreateWindow(id) => {
                    self.views.push(View::create(cx, event_loop, id, self.token.take()));
                }
                CxOsOp::CloseWindow(id) => {
                    self.withdraw(cx, id);
                    self.hidden.retain(|&other| other != id);
                    cx.call_event_handler(&Event::WindowClosed(WindowClosedEvent {
                        window_id: id,
                    }));
                    if self.views.is_empty() && self.hidden.is_empty() {
                        event_loop.exit();
                        return;
                    }
                }
                CxOsOp::Quit => {
                    event_loop.exit();
                    return;
                }
                CxOsOp::HideWindow(id) => {
                    // xdg-shell cannot unminimize or show a hidden toplevel.
                    // Retain its Makepad model and recreate only the surface.
                    self.withdraw(cx, id);
                    if !self.hidden.contains(&id) {
                        self.hidden.push(id);
                    }
                }
                CxOsOp::Deminiaturize(id) => {
                    if let Some(index) = self.hidden.iter().position(|&other| other == id) {
                        self.hidden.remove(index);
                        self.views.push(View::create(cx, event_loop, id, self.token.take()));
                    } else if let Some(view) = self.views.iter().find(|v| v.id == id) {
                        view.native.request_user_attention(Some(UserAttentionType::Informational));
                    }
                }
                CxOsOp::MinimizeWindow(id)
                | CxOsOp::MaximizeWindow(id)
                | CxOsOp::RestoreWindow(id)
                | CxOsOp::FullscreenWindow(id)
                | CxOsOp::NormalizeWindow(id)
                | CxOsOp::ResizeWindow(id, _) => {
                    let Some(view) = self.views.iter_mut().find(|v| v.id == id) else { continue };
                    match op {
                        CxOsOp::MinimizeWindow(_) => view.native.set_minimized(true),
                        CxOsOp::MaximizeWindow(_) => view.native.set_maximized(true),
                        CxOsOp::RestoreWindow(_) => view.native.set_maximized(false),
                        CxOsOp::FullscreenWindow(_) => {
                            view.native.set_fullscreen(Some(Fullscreen::Borderless(None)))
                        }
                        CxOsOp::NormalizeWindow(_) => view.native.set_fullscreen(None),
                        CxOsOp::ResizeWindow(_, size) => {
                            // Winit returns the applied size instead of scheduling a
                            // Resized event when the client controls its own bounds.
                            if let Some(applied) =
                                view.native.request_inner_size(LogicalSize::new(size.x, size.y))
                            {
                                view.resize(cx, applied);
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                // Toplevel placement is exclusively compositor policy.
                CxOsOp::RepositionWindow(..) => {}
                CxOsOp::SetCursor(cursor) => {
                    for view in &self.views {
                        view.native.set_cursor_visible(cursor != MouseCursor::Hidden);
                        view.native.set_cursor(input::cursor_icon(cursor));
                    }
                }
                CxOsOp::CopyToClipboard(text) => {
                    if let Err(error) = data::copy_text(text) {
                        crate::warning!("Wayland copy: {error}");
                    }
                }
                CxOsOp::StartTimer { timer_id, interval, repeats } => {
                    self.timers.start_timer(timer_id, interval, repeats);
                }
                CxOsOp::StopTimer(id) => self.timers.stop_timer(id),
                CxOsOp::ShowTextIME(area, pos) => {
                    if !positioned && area.is_valid(cx) && cx.area_window_id(area) == target {
                        if let Some(view) = self.views.iter_mut().find(|v| Some(v.id) == target) {
                            view.set_caret(area.clipped_rect(cx).pos + pos, cx.ime_caret_height);
                            positioned = true;
                        }
                    }
                }
                CxOsOp::HideTextIME => positioned = true,
                other => crate::warning!("Unsupported Wayland window operation: {other:?}"),
            }
        }
    }
}

fn deliver(cx: &mut Cx, views: &[View], transfer: Transfer) {
    let window = |surface| views.iter().find(|v| v.surface == surface).map(|v| v.id);
    match transfer {
        Transfer::Paste { window, focus, text } => {
            if cx.keyboard_window == Some(window) && cx.os.focus_generation == focus {
                cx.linux_input(InputEvent::TextInput(
                    window,
                    TextInputEvent { input: text, replace_last: false, was_paste: true },
                ));
            }
        }
        Transfer::Drag { surface, x, y, items } => {
            if let Some(id) = window(surface) {
                cx.linux_input(InputEvent::Drag(
                    id,
                    DragEvent {
                        abs: dvec2(x, y),
                        items,
                        modifiers: cx.keyboard.modifiers(),
                        handled: Default::default(),
                        response: Arc::new(Mutex::new(DragResponse::None)),
                    },
                ));
            }
        }
        Transfer::Drop { surface, x, y, items } => {
            if let Some(id) = window(surface) {
                cx.linux_input(InputEvent::Drop(
                    id,
                    DropEvent {
                        abs: dvec2(x, y),
                        items,
                        modifiers: cx.keyboard.modifiers(),
                        handled: Default::default(),
                    },
                ));
            }
            cx.linux_input(InputEvent::DragEnd);
        }
        Transfer::Leave { surface } => {
            if window(surface).is_some() {
                cx.linux_input(InputEvent::DragEnd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{select_backend, Backend::*, Cx, FrameTargets};
    use crate::{draw_list::DrawList, live_traits::LiveNew, pass::Pass, window::WindowHandle};

    #[test]
    fn wayland_frame_targets_follow_redraw_roots_and_pending_textures() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let a = WindowHandle::new(&mut cx);
        let b = WindowHandle::new(&mut cx);
        let pa = Pass::new(&mut cx);
        let pb = Pass::new(&mut cx);
        let texture = Pass::new(&mut cx);
        a.set_pass(&mut cx, &pa);
        b.set_pass(&mut cx, &pb);
        texture.set_pass_parent(&mut cx, &pb);
        let direct = DrawList::new(&mut cx);
        let nested = DrawList::new(&mut cx);
        cx.draw_lists[direct.id()].pass_id = Some(pa.pass_id());
        cx.draw_lists[nested.id()].pass_id = Some(texture.pass_id());
        let mut targets = FrameTargets::default();
        cx.new_draw_event.clear();
        cx.new_draw_event.redraw_list_and_children(nested.id());
        targets.collect(&cx);
        assert!(targets.wants(b.window_id()) && !targets.wants(a.window_id()));
        cx.new_draw_event.clear();
        cx.new_draw_event.redraw_list(direct.id());
        targets.collect(&cx);
        assert!(targets.wants(a.window_id()) && !targets.wants(b.window_id()));
        cx.repaint_pass(texture.pass_id());
        targets.collect(&cx);
        assert!(targets.wants(a.window_id()) && targets.wants(b.window_id()));
        cx.new_draw_event.clear();
        targets.collect(&cx);
        assert!(targets.wants(b.window_id()) && !targets.wants(a.window_id()));
        drop(texture);
        cx.new_draw_event.redraw_list(nested.id());
        targets.collect(&cx);
        assert!(targets.wants(a.window_id()) && targets.wants(b.window_id()));
    }

    #[test]
    fn wayland_is_preferred_over_xwayland_but_x11_sessions_do_not_escape_to_the_host() {
        assert_eq!(select_backend("", "wayland", true, true), PreferWayland);
        assert_eq!(select_backend("", "", true, false), Wayland);
        assert_eq!(select_backend("", "x11", true, true), X11);
        assert_eq!(select_backend("", "", false, true), X11);
        assert_eq!(select_backend("x11", "wayland", true, true), X11);
        assert_eq!(select_backend("wayland", "x11", true, true), Wayland);
    }
}
