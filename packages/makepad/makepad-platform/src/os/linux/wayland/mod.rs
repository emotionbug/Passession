//! One UI thread owns the display, xdg surfaces, seat input and clipboard.
//! EGL shares this connection. Workers only post to the Linux wake eventfd.
pub mod data;
mod decoration;
mod input;
mod keyboard;
mod pointer;
mod shell;
mod window;
use super::{
    ime::ImePurpose,
    select_timer::SelectTimers,
    x11::{
        opengl_x11::OpenglCx,
        ui_wake::{ui_wake, wake_ui},
        xlib_event::XlibEvent as InputEvent,
    },
};
use crate::{
    cursor::MouseCursor, cx::Cx, cx_api::CxOsOp, event::*, makepad_math::dvec2, window::WindowId,
};
use data::{Data, State, Transfer};
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    io::Errno,
};
use std::{
    cell::{Cell, RefCell},
    env,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use wayland_client::{
    backend::WaylandError, protocol::wl_surface::WlSurface, Connection, QueueHandle,
};
use window::View;

const EGL_PLATFORM_WAYLAND_KHR: u32 = 0x31D8;

enum Signal {
    Window(WlSurface, shell::Event),
    Keyboard(WlSurface, keyboard::Event),
    Pointer(WlSurface, u32, pointer::Event),
}

// Activation is a request for foreground, not a count. Keep only the
// latest intent and its single-use token while the UI thread is busy.
static ACTIVATE: Mutex<Option<Option<String>>> = Mutex::new(None);
pub fn active() -> bool {
    data::active()
}
pub fn activate(token: Option<String>) {
    if active() {
        *ACTIVATE.lock().unwrap() = Some(token);
        wake_ui();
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
    let (data, gl) = match connect() {
        Ok(connected) => connected,
        Err(error) if backend == Backend::PreferWayland => {
            crate::warning!("Wayland unavailable ({error}); falling back to X11");
            return false;
        }
        Err(error) => panic!("Cannot start native Wayland client: {error}"),
    };
    cx.borrow_mut().os.opengl_cx = Some(gl);
    let mut app = App {
        cx,
        views: Vec::new(),
        hidden: Vec::new(),
        timers: SelectTimers::new(),
        due: Vec::new(),
        qh: data.queue.handle(),
        data,
        token: env::var("XDG_ACTIVATION_TOKEN").ok(),
        idle_frame: None,
        frame_targets: FrameTargets::default(),
        cursor: MouseCursor::Default,
        ime: None,
        caret: None,
        exiting: false,
    };
    if let Err(error) = app.run() {
        crate::error!("Wayland event loop: {error}");
    }
    let mut cx = cx.borrow_mut();
    cx.call_event_handler(&Event::Shutdown);
    for view in app.views.drain(..) {
        view.release(&mut cx);
    }
    // EGL borrows wl_display. Terminate before dropping the connection.
    cx.os.opengl_cx.take().unwrap().terminate();
    true
}

fn connect() -> Result<(Data, OpenglCx), String> {
    if !wayland_egl::is_available() {
        return Err("libwayland-egl unavailable".into());
    }
    if xkbcommon_dl::xkbcommon_option().is_none() {
        return Err("libxkbcommon unavailable".into());
    }
    let data = Data::new(Connection::connect_to_env().map_err(|e| e.to_string())?)?;
    let display = data.conn.backend().display_ptr();
    let gl = unsafe { OpenglCx::from_egl_platform_display(EGL_PLATFORM_WAYLAND_KHR, display) }?;
    Ok((data, gl))
}

// Follow prepare_read -> flush -> poll -> read/cancel. Never hold the guard
// while drawing: EGL can itself dispatch the connection during a swap.
fn wait(conn: &Connection, deadline: Option<Instant>) -> Result<(), String> {
    let Some(guard) = conn.prepare_read() else {
        return Ok(());
    };
    let flags = match conn.flush() {
        Ok(()) => PollFlags::IN,
        Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
            PollFlags::IN | PollFlags::OUT
        }
        Err(e) => return Err(e.to_string()),
    };
    let mut fds = [PollFd::new(conn, flags), PollFd::new(ui_wake(), PollFlags::IN)];
    let timeout = deadline
        .map(|due| Timespec::try_from(due.saturating_duration_since(Instant::now())).unwrap());
    match poll(&mut fds, timeout.as_ref()) {
        Err(Errno::INTR) => return Ok(()),
        Err(e) => return Err(e.to_string()),
        Ok(_) => {}
    }
    let events = fds[0].revents();
    if events.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) {
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

struct App<'a> {
    cx: &'a RefCell<Cx>,
    views: Vec<View>,
    hidden: Vec<WindowId>,
    timers: SelectTimers,
    due: Vec<u64>,
    data: Data,
    qh: QueueHandle<State>,
    token: Option<String>,
    idle_frame: Option<Instant>,
    frame_targets: FrameTargets,
    cursor: MouseCursor,
    ime: Option<(WindowId, ImePurpose, u64)>,
    caret: Option<(i32, i32, i32, i32)>,
    exiting: bool,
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
        if self.all {
            return;
        }

        // Resolve each requested root once, including nested texture passes.
        // A list not yet attached to a live window can be claimed during Draw;
        // in that case retain the full redraw wakeup.
        for &root in draw.draw_lists().iter().chain(draw.draw_lists_and_children()) {
            let Some(window) = cx
                .draw_lists
                .checked_index(root)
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
        if !self.windows.contains(&id) {
            self.windows.push(id);
        }
    }

    fn wants(&self, id: WindowId) -> bool {
        self.all || self.windows.contains(&id)
    }
}

impl App<'_> {
    fn run(&mut self) -> Result<(), String> {
        {
            let mut cx = self.cx.borrow_mut();
            cx.call_event_handler(&Event::Startup);
            cx.redraw_all();
            cx.linux_input(InputEvent::Wake);
            self.platform_ops(&mut cx);
        }
        while !self.exiting {
            self.dispatch()?;
            let repeat = self.events();
            if self.exiting {
                break;
            }
            let frame = self.schedule_frame();
            if self.exiting {
                break;
            }
            // EGL may have read and queued messages since the initial
            // dispatch. Don't sleep on an empty fd with queued callbacks.
            if self.dispatch()? != 0 {
                continue;
            }
            let deadline = [repeat, frame, self.timers.next_deadline()].into_iter().flatten().min();
            wait(&self.data.conn, deadline)?;
        }
        Ok(())
    }

    fn dispatch(&mut self) -> Result<usize, String> {
        self.data.queue.dispatch_pending(&mut self.data.state).map_err(|e| e.to_string())
    }

    fn events(&mut self) -> Option<Instant> {
        let mut cx = self.cx.borrow_mut();
        if ui_wake().drain() {
            cx.linux_input(InputEvent::Wake);
            let activation = ACTIVATE.lock().unwrap().take();
            if let Some(token) = activation {
                if let Some(&id) = self.hidden.first() {
                    self.token = token;
                    cx.push_unique_platform_op(CxOsOp::Deminiaturize(id));
                } else if let Some(view) = self.views.first() {
                    self.data.state.shell.activate(&view.surface, token, &self.qh);
                }
            }
        }
        let state = &mut self.data.state;
        let now = Instant::now();
        let repeat = state
            .seats
            .iter_mut()
            .filter_map(|seat| seat.keyboard.repeat(now, &mut state.signals))
            .min();
        let mut signals = std::mem::take(&mut state.signals);
        for signal in signals.drain(..) {
            self.signal(&mut cx, signal);
        }
        self.data.state.signals = signals;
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
        self.platform_ops(&mut cx);
        repeat
    }

    fn signal(&mut self, cx: &mut Cx, signal: Signal) {
        match signal {
            Signal::Window(surface, event) => {
                let Some(view) = self.views.iter_mut().find(|v| v.surface == surface) else {
                    return;
                };
                if matches!(event, shell::Event::Close) {
                    request_close(cx, view.id);
                } else {
                    view.event(event, &self.data.state.shell);
                }
            }
            Signal::Keyboard(surface, event) => {
                let Some(view) = self.views.iter_mut().find(|v| v.surface == surface) else {
                    return;
                };
                if matches!(event, keyboard::Event::Focus(true) | keyboard::Event::Key { .. }) {
                    view.egl.retry.resume(cx, view.id);
                }
                view.input.keyboard(cx, view.id, event, self.timers.time_now(), &self.data);
            }
            Signal::Pointer(surface, name, event) => {
                let seat = self.data.state.seats.iter().find(|seat| seat.name == name);
                if let Some(view) = self.views.iter_mut().find(|v| v.surface == surface) {
                    if matches!(
                        event,
                        pointer::Event::Button { .. }
                            | pointer::Event::Scroll { .. }
                            | pointer::Event::Touch { .. }
                    ) {
                        view.egl.retry.resume(cx, view.id);
                    }
                    let modifiers = seat.map(|s| s.keyboard.modifiers()).unwrap_or_default();
                    view.input.pointer(cx, view.id, event, self.timers.time_now(), modifiers);
                } else if let Some(seat) = seat {
                    for view in &mut self.views {
                        if view.chrome_input(&surface, &seat.inner, &event) {
                            request_close(cx, view.id);
                            break;
                        }
                    }
                }
            }
        }
    }

    fn next_frame(&mut self, cx: &Cx) -> Option<Instant> {
        let floor = self.idle_frame.filter(|_| !cx.need_redrawing() && !cx.any_passes_dirty());
        let due = cx.linux_frame_deadline(Instant::now(), floor)?;
        if self.views.len() > 1 {
            self.frame_targets.collect(cx);
            if !self.frame_targets.windows.is_empty() || self.frame_targets.all {
                return self
                    .views
                    .iter()
                    .any(|v| v.ready() && self.frame_targets.wants(v.id))
                    .then_some(due);
            }
        }
        self.views.iter().any(View::ready).then_some(due)
    }

    fn schedule_frame(&mut self) -> Option<Instant> {
        let mut cx = self.cx.borrow_mut();
        let due = self.next_frame(&cx)?;
        let start = Instant::now();
        if due > start {
            return Some(due);
        }
        cx.frame_pacer.record(start);
        self.draw(&mut cx, start);
        self.platform_ops(&mut cx);
        self.next_frame(&cx)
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
                } else if view.ready() {
                    return view.draw(cx, pass, &self.qh);
                }
            } else {
                // A hidden logical window has no buffer. Reopening redraws it.
                cx.passes.clear_dirty(pass);
            }
            Ok(false)
        });
        for view in &mut self.views {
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
            let view = self.views.remove(index);
            for seat in &mut self.data.state.seats {
                if seat.keyboard.forget(&view.surface) {
                    seat.focused = false;
                }
                seat.pointer.forget(&view.surface);
            }
            view.release(cx);
        }
    }

    fn platform_ops(&mut self, cx: &mut Cx) {
        let (target, reset) = cx.linux_ime_target();
        let ime = target.map(|id| (id, cx.os.ime.purpose, cx.os.focus_generation));
        if reset || ime != self.ime {
            self.ime = ime;
            self.caret = None;
            for view in &mut self.views {
                view.input.clear_mark();
            }
        }
        // Makepad queues newest first. A caret update from the previous editor
        // must not overwrite the new editor's position during a focus switch.
        let mut positioned = false;
        while let Some(op) = cx.platform_ops.pop() {
            match op {
                CxOsOp::CreateWindow(id) => {
                    self.views.push(View::create(
                        cx,
                        &self.data.state.shell,
                        &self.qh,
                        id,
                        self.token.take(),
                    ));
                }
                CxOsOp::CloseWindow(id) => {
                    self.withdraw(cx, id);
                    self.hidden.retain(|&other| other != id);
                    cx.call_event_handler(&Event::WindowClosed(WindowClosedEvent {
                        window_id: id,
                    }));
                    if self.views.is_empty() && self.hidden.is_empty() {
                        self.exiting = true;
                        return;
                    }
                }
                CxOsOp::Quit => {
                    self.exiting = true;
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
                        self.views.push(View::create(
                            cx,
                            &self.data.state.shell,
                            &self.qh,
                            id,
                            self.token.take(),
                        ));
                    } else if let Some(view) = self.views.iter().find(|v| v.id == id) {
                        self.data.state.shell.activate(&view.surface, None, &self.qh);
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
                        CxOsOp::MinimizeWindow(_) => view.top.set_minimized(),
                        CxOsOp::MaximizeWindow(_) => view.top.set_maximized(),
                        CxOsOp::RestoreWindow(_) => view.top.unset_maximized(),
                        CxOsOp::FullscreenWindow(_) => view.top.set_fullscreen(None),
                        CxOsOp::NormalizeWindow(_) => view.top.unset_fullscreen(),
                        CxOsOp::ResizeWindow(_, size) => view.resize(size),
                        _ => unreachable!(),
                    }
                }
                // Toplevel placement is exclusively compositor policy.
                CxOsOp::RepositionWindow(..) => {}
                CxOsOp::SetCursor(cursor) => self.cursor = cursor,
                CxOsOp::CopyToClipboard(content) => {
                    if let Err(error) = data::copy_text(content) {
                        crate::warning!("Wayland copy: {error}");
                    }
                }
                CxOsOp::StartTimer { timer_id, interval, repeats } => {
                    self.timers.start_timer(timer_id, interval, repeats);
                }
                CxOsOp::StopTimer(id) => self.timers.stop_timer(id),
                CxOsOp::ShowTextIME(area, pos) => {
                    if !positioned && area.is_valid(cx) && cx.area_window_id(area) == target {
                        let pos = area.clipped_rect(cx).pos + pos;
                        self.caret = Some((
                            pos.x.round() as i32,
                            pos.y.round() as i32,
                            1,
                            cx.ime_caret_height.max(1.).round() as i32,
                        ));
                        positioned = true;
                    }
                }
                CxOsOp::HideTextIME => {
                    if !positioned {
                        self.caret = None;
                    }
                    positioned = true;
                }
                other => crate::warning!("Unsupported Wayland window operation: {other:?}"),
            }
        }

        let state = &mut self.data.state;
        for view in &mut self.views {
            view.sync(cx, &state.shell, &self.qh);
        }
        let target = ime.and_then(|(id, purpose, generation)| {
            self.views.iter().find(|v| v.id == id).map(|v| (&v.surface, purpose, generation))
        });
        for seat in &mut state.seats {
            seat.keyboard.set_ime(target, reset, self.caret);
            if let Some((cursor, scale)) = seat
                .pointer
                .focus()
                .and_then(|surface| self.views.iter().find_map(|v| v.cursor(surface, self.cursor)))
            {
                seat.pointer.cursor(
                    cursor,
                    scale,
                    &self.data.conn,
                    state.shell.compositor.as_ref().unwrap(),
                    state.shell.shm.as_ref().unwrap(),
                    &self.qh,
                );
            }
        }
    }
}

fn request_close(cx: &mut Cx, id: WindowId) {
    let accept_close = Rc::new(Cell::new(true));
    cx.call_event_handler(&Event::WindowCloseRequested(WindowCloseRequestedEvent {
        window_id: id,
        accept_close: accept_close.clone(),
    }));
    if accept_close.get() {
        cx.push_unique_platform_op(CxOsOp::CloseWindow(id));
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
