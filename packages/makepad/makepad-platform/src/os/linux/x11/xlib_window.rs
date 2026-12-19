use {
    std::{
        mem,
        cell::Cell,
        rc::Rc,
        os::raw::{c_ulong, c_long, c_char},
        ptr,
        ffi::{CStr, OsStr},
    },
    self::super::{
        x11_sys,
        xlib_event::XlibEvent,
        xlib_app::*,
    },
    crate::{
        area::Area,
        window::WindowId,
        makepad_math::DVec2,
        event::*,
        cursor::MouseCursor,
    },
};

// XResourceManagerString is the display's snapshot from XOpenDisplay. Parse
// it once, before the first window, rather than once per ConfigureNotify.
pub(super) unsafe fn display_dpi(resources: *const c_char) -> f64 {
    if resources.is_null() {
        return 1.0;
    }
    let db = x11_sys::XrmGetStringDatabase(resources);
    if db.is_null() {
        return 1.0;
    }
    let mut ty = ptr::null_mut();
    let mut value = x11_sys::XrmValue { size: 0, addr: ptr::null_mut() };
    let found = x11_sys::XrmGetResource(db, c"Xft.dpi".as_ptr(), c"Xft.Dpi".as_ptr(), &mut ty, &mut value);
    let scale = if found != 0 && !value.addr.is_null() {
        CStr::from_ptr(value.addr).to_str().ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .map(|dpi| dpi / 96.0)
            .filter(|factor| factor.is_finite() && *factor > 0.0)
    } else {
        None
    };
    x11_sys::XrmDestroyDatabase(db);
    scale.unwrap_or(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xft_scale_uses_only_valid_positive_resource_values() {
        unsafe {
            x11_sys::XrmInitialize();
            assert_eq!(display_dpi(ptr::null()), 1.0);
            for resource in [c"Xft.antialias: 1", c"Xft.dpi: invalid", c"Xft.dpi: \xff",
                             c"Xft.dpi: NaN", c"Xft.dpi: inf", c"Xft.dpi: 0", c"Xft.dpi: -72"] {
                assert_eq!(display_dpi(resource.as_ptr()), 1.0, "{resource:?}");
            }
            assert_eq!(display_dpi(c"Xft.dpi: 144 \n".as_ptr()), 1.5);
        }
    }
}
#[derive(Clone)]
pub struct XlibWindow {
    pub window: Option<c_ulong>,
    pub xic: Option<x11_sys::XIC>,
    pub(super) ime: super::xim::InputContext,
    pub attributes: Option<x11_sys::XSetWindowAttributes>,
    pub visual_info: Option<x11_sys::XVisualInfo>,
    //pub child_windows: Vec<XlibChildWindow>,
    
    pub last_nc_mode: Option<c_long>,
    pub window_id: WindowId,
    pub last_window_geom: WindowGeom,
    
    pub ime_spot: DVec2,
    pub current_cursor: MouseCursor,
    pub last_mouse_pos: DVec2,
}
/*
#[derive(Clone)]
pub struct XlibChildWindow {
    pub window: c_ulong,
    visible: bool,
    x: i32,
    y: i32,
    w: u32,
    h: u32
}*/

impl XlibWindow {
    
    pub fn new(window_id: WindowId) -> XlibWindow {
        
        XlibWindow {
            window: None,
            xic: None,
            ime: Default::default(),
            attributes: None,
            visual_info: None,
            //child_windows: Vec::new(),
            window_id,
            last_window_geom: WindowGeom::default(),
            last_nc_mode: None,
            ime_spot: DVec2::default(),
            current_cursor: MouseCursor::Default,
            last_mouse_pos: DVec2::default(),
        }
    }
    
    pub fn init(&mut self, title: &str, size: DVec2, position: Option<DVec2>, visual_info: x11_sys::XVisualInfo, custom_window_chrome: bool) {
        unsafe {
            let display = get_xlib_app_global().display;
            
            // The default screen of the display
            let default_screen = x11_sys::XDefaultScreen(display);
            
            // The root window of the default screen
            let root_window = x11_sys::XRootWindow(display, default_screen);
            
            let mut attributes = mem::zeroed::<x11_sys::XSetWindowAttributes>();
            
            attributes.border_pixel = 0;
            //attributes.override_redirect = 1;
            attributes.colormap =
            x11_sys::XCreateColormap(display, root_window, visual_info.visual, x11_sys::AllocNone as i32);
            attributes.event_mask = (
                x11_sys::ExposureMask
                    | x11_sys::StructureNotifyMask
                    | x11_sys::ButtonMotionMask
                    | x11_sys::PointerMotionMask
                    | x11_sys::ButtonPressMask
                    | x11_sys::ButtonReleaseMask
                    | x11_sys::KeyPressMask
                    | x11_sys::KeyReleaseMask
                    | x11_sys::VisibilityChangeMask
                    | x11_sys::FocusChangeMask
                    | x11_sys::EnterWindowMask
                    | x11_sys::LeaveWindowMask
            ) as c_long;
            
            let dpi_factor = self.get_dpi_factor();
            // Create a window
            let window = x11_sys::XCreateWindow(
                display,
                root_window,
                if position.is_some() {position.unwrap().x}else {150.0} as i32,
                if position.is_some() {position.unwrap().y}else {60.0} as i32,
                (size.x * dpi_factor).round().max(1.0) as u32,
                (size.y * dpi_factor).round().max(1.0) as u32,
                0,
                visual_info.depth,
                x11_sys::InputOutput as u32,
                visual_info.visual,
                (x11_sys::CWBorderPixel | x11_sys::CWColormap | x11_sys::CWEventMask) as c_ulong, // | X11_sys::CWOverrideRedirect,
                &mut attributes,
            );
            
            // Tell the window manager that we want to be notified when the window is closed
            x11_sys::XSetWMProtocols(display, window, &mut get_xlib_app_global().atoms.wm_delete_window, 1);
            
            if custom_window_chrome {
                let hints = MwmHints {
                    flags: MWM_HINTS_DECORATIONS,
                    functions: 0,
                    decorations: 0,
                    input_mode: 0,
                    status: 0,
                };
                
                let atom_motif_wm_hints = get_xlib_app_global().atoms.motif_wm_hints;
                
                x11_sys::XChangeProperty(
                    display,
                    window,
                    atom_motif_wm_hints,
                    atom_motif_wm_hints,
                    32,
                    x11_sys::PropModeReplace as i32,
                    &hints as *const _ as *const u8,
                    5
                );
            }
            
            get_xlib_app_global().dnd.enable_for_window(window);
            
            // The title should be set prior to mapping the window.
            let title_bytes = format!("{}\0", title);
            x11_sys::XStoreName(display, window, title_bytes.as_bytes().as_ptr() as *const c_char);
            super::xlib_app::apply_theme_variant(display, window);

            // Set the WM_CLASS before mapping the window.
            // Based on <https://www.x.org/releases/X11R7.5/doc/man/man3/XSetWMProperties.3.html>
            {
                // Use the binary name by default (the first arg).
                let class = std::env::args_os().next().as_ref()
                    .and_then(|arg0| std::path::Path::new(arg0).file_name())
                    .and_then(OsStr::to_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| String::from("Makepad"));
                let instance = std::env::var("RESOURCE_NAME").ok()
                    .unwrap_or_else(|| class.clone());
                let wm_class = format!("{instance}\0{class}\0");

                x11_sys::XChangeProperty(
                    display,
                    window,
                    get_xlib_app_global().atoms.wm_class,
                    get_xlib_app_global().atoms.string,
                    // the wm_class is passed in as a string of bytes
                    (core::mem::size_of::<u8>() * 8) as i32,
                    x11_sys::PropModeReplace as i32,
                    wm_class.as_ptr(),
                    wm_class.len() as i32
                );

            }

            // Map the window to the screen
            x11_sys::XMapWindow(display, window);
            x11_sys::XFlush(display);

            // Explicitly set the window position after mapping
            // This is necessary because some window managers might ignore the initial position
            // and override it with their own heuristics.
            if let Some(pos) = position {
                x11_sys::XMoveWindow(display, window, pos.x as i32, pos.y as i32);
                x11_sys::XFlush(display);
            }
            
            get_xlib_app_global().window_map.insert(window, self);
            
            self.attributes = Some(attributes);
            self.visual_info = Some(visual_info);
            self.window = Some(window);
            // PSESS: the next pointer motion defines the current shape on this window too.
            get_xlib_app_global().shown_cursor = None;
            let new_geom = self.get_window_geom();
            self.last_window_geom = new_geom.clone();
            self.do_callback(XlibEvent::WindowGeomChange(WindowGeomChangeEvent {
                    window_id: self.window_id,
                    old_geom: new_geom.clone(),
                    new_geom: new_geom
                })
            );
        }
    }
    
    fn restore_or_maximize(&self, add_remove: c_long) {
        unsafe {
            let default_screen = x11_sys::XDefaultScreen(get_xlib_app_global().display);
            let root_window = x11_sys::XRootWindow(get_xlib_app_global().display, default_screen);
            let mut xclient = x11_sys::XClientMessageEvent {
                type_: x11_sys::ClientMessage as i32,
                serial: 0,
                send_event: 0,
                display: get_xlib_app_global().display,
                window: self.window.unwrap(),
                message_type: get_xlib_app_global().atoms.net_wm_state,
                format: 32,
                data: {
                    let mut msg = mem::zeroed::<x11_sys::XClientMessageEvent__bindgen_ty_1>();
                    msg.l[0] = add_remove;
                    msg.l[1] = get_xlib_app_global().atoms.new_wm_state_maximized_horz as c_long;
                    msg.l[2] = get_xlib_app_global().atoms.new_wm_state_maximized_vert as c_long;
                    msg
                }
            };
            x11_sys::XSendEvent(
                get_xlib_app_global().display,
                root_window,
                0,
                (x11_sys::SubstructureNotifyMask | x11_sys::SubstructureRedirectMask) as c_long,
                &mut xclient as *mut _ as *mut x11_sys::XEvent
            );
        }
    }
    
    pub fn restore(&self) {
        self.restore_or_maximize(_NET_WM_STATE_REMOVE);
    }
    
    pub fn maximize(&self) {
        self.restore_or_maximize(_NET_WM_STATE_ADD);
    }
    
    pub fn close_window(&mut self) {
        self.release_ime();
        if let Some(window) = self.window.take() {
            let app = get_xlib_app_global();
            // A programmatic close drops the boxed window before DestroyNotify arrives.
            app.window_map.remove(&window);
            unsafe { x11_sys::XDestroyWindow(app.display, window); }
        }
    }
    
    pub fn minimize(&self) {
        unsafe {
            let default_screen = x11_sys::XDefaultScreen(get_xlib_app_global().display);
            x11_sys::XIconifyWindow(get_xlib_app_global().display, self.window.unwrap(), default_screen);
            x11_sys::XFlush(get_xlib_app_global().display);
        }
    }
    
    /// PSESS: withdraws the window (no taskbar entry) while keeping it and its GL context alive.
    pub fn hide(&self) {
        unsafe {
            let display = get_xlib_app_global().display;
            let default_screen = x11_sys::XDefaultScreen(display);
            x11_sys::XWithdrawWindow(display, self.window.unwrap(), default_screen);
            x11_sys::XFlush(display);
        }
    }
    
    /// PSESS: maps a withdrawn or iconified window again and asks the window manager to
    /// activate it (EWMH `_NET_ACTIVE_WINDOW`, source indication 2 = user action).
    pub fn show(&self) {
        unsafe {
            let display = get_xlib_app_global().display;
            let window = self.window.unwrap();
            x11_sys::XMapRaised(display, window);
            let default_screen = x11_sys::XDefaultScreen(display);
            let root_window = x11_sys::XRootWindow(display, default_screen);
            let mut xclient = x11_sys::XClientMessageEvent {
                type_: x11_sys::ClientMessage as i32,
                serial: 0,
                send_event: 1,
                display,
                window,
                message_type: x11_sys::XInternAtom(display, "_NET_ACTIVE_WINDOW\0".as_ptr() as *const _, 0),
                format: 32,
                data: {
                    let mut msg = mem::zeroed::<x11_sys::XClientMessageEvent__bindgen_ty_1>();
                    msg.l[0] = 2;
                    msg
                }
            };
            x11_sys::XSendEvent(
                display,
                root_window,
                0,
                (x11_sys::SubstructureNotifyMask | x11_sys::SubstructureRedirectMask) as c_long,
                &mut xclient as *mut _ as *mut x11_sys::XEvent
            );
            x11_sys::XFlush(display);
        }
    }
    
    pub fn set_topmost(&self, _topmost: bool) {
    }
    
    pub fn get_is_topmost(&self) -> bool {
        false
    }
    
    pub fn get_window_geom(&self) -> WindowGeom {
        let dpi_factor = self.get_dpi_factor();
        let outer_size = self.get_outer_size();
        let (is_maximized, is_fullscreen) = self.window_state();
        WindowGeom {
            xr_is_presenting: false,
            can_fullscreen: false,
            is_topmost: self.get_is_topmost(),
            is_fullscreen,
            is_maximized,
            inner_size: outer_size / dpi_factor,
            outer_size,
            dpi_factor,
            position: self.get_position(),
        }
    }

    // Xlib expands format-32 properties into native longs. Do not use the
    // count or interpret the returned storage before checking its format.
    fn property32<T>(&self, property: x11_sys::Atom, kind: x11_sys::Atom, read: impl FnOnce(&[c_ulong]) -> T) -> T {
        unsafe {
            let (mut actual, mut format, mut count, mut remaining) = (0, 0, 0, 0);
            let mut data = ptr::null_mut();
            let status = x11_sys::XGetWindowProperty(
                get_xlib_app_global().display, self.window.unwrap(), property, 0, 64, 0, kind,
                &mut actual, &mut format, &mut count, &mut remaining, &mut data,
            );
            let result = if status == 0 && actual == kind && format == 32 && !data.is_null() {
                read(std::slice::from_raw_parts(data.cast(), count as usize))
            } else {
                read(&[])
            };
            if !data.is_null() {
                x11_sys::XFree(data.cast());
            }
            result
        }
    }

    fn window_state(&self) -> (bool, bool) {
        let atoms = &get_xlib_app_global().atoms;
        let (state, horizontal, vertical, fullscreen) = (atoms.net_wm_state,
            atoms.new_wm_state_maximized_horz, atoms.new_wm_state_maximized_vert,
            atoms.net_wm_state_fullscreen);
        const XA_ATOM: x11_sys::Atom = 4;
        self.property32(state, XA_ATOM, |items| {
            (items.contains(&horizontal) && items.contains(&vertical), items.contains(&fullscreen))
        })
    }

    pub fn get_is_maximized(&self) -> bool {
        self.window_state().0
    }

    pub fn set_ime_spot(&mut self, spot: DVec2) {
        if self.ime_spot != spot {
            self.ime_spot = spot;
            self.apply_ime_spot();
        }
    }
    
    pub fn get_position(&self) -> DVec2 {
        // XMoveWindow requests the frame's root position (NorthWestGravity).
        // Translate the client origin out of any WM parents, then remove decorations.
        let (mut x, mut y, mut child) = (0, 0, 0);
        unsafe {
            let display = get_xlib_app_global().display;
            let root = x11_sys::XRootWindow(display, x11_sys::XDefaultScreen(display));
            if x11_sys::XTranslateCoordinates(display, self.window.unwrap(), root, 0, 0, &mut x, &mut y, &mut child) == 0 {
                return self.last_window_geom.position;
            }
        }
        const XA_CARDINAL: x11_sys::Atom = 6;
        let extents = get_xlib_app_global().atoms.net_frame_extents;
        self.property32(extents, XA_CARDINAL, |items| {
            let (left, top) = match items {
                &[left, _, top, _] => (left, top),
                _ => (0, 0),
            };
            DVec2 { x: x as f64 - left as f64, y: y as f64 - top as f64 }
        })
    }

    pub fn get_outer_size(&self) -> DVec2 {
        unsafe {
            let mut xwa = mem::MaybeUninit::uninit();
            let display = get_xlib_app_global().display;
            if x11_sys::XGetWindowAttributes(display, self.window.unwrap(), xwa.as_mut_ptr()) == 0 {
                return self.last_window_geom.outer_size;
            }
            let xwa = xwa.assume_init();
            DVec2 { x: xwa.width as f64, y: xwa.height as f64 }
        }
    }

    pub fn set_position(&mut self, pos: DVec2) {
        unsafe {
            let display = get_xlib_app_global().display;
            x11_sys::XMoveWindow(display, self.window.unwrap(), pos.x as i32, pos.y as i32);
            x11_sys::XFlush(display);
        }
    }
    
    pub fn set_outer_size(&self, _size: DVec2) {
    }
    
    pub fn set_inner_size(&self, size: DVec2) {
        let dpi_factor = self.get_dpi_factor();
        unsafe {
            let display = get_xlib_app_global().display;
            x11_sys::XResizeWindow(
                display,
                self.window.unwrap(),
                (size.x * dpi_factor).round().max(1.0) as u32,
                (size.y * dpi_factor).round().max(1.0) as u32,
            );
            x11_sys::XFlush(display);
        }
    }
    
    pub fn get_dpi_factor(&self) -> f64 {
        get_xlib_app_global().dpi_factor
    }

    pub fn time_now(&self) -> f64 {
         get_xlib_app_global().time_now()
    }

    pub fn do_callback(&mut self, event: XlibEvent) {
        get_xlib_app_global().do_callback(event);
    }
    
    pub fn send_change_event(&mut self) {
        
        let new_geom = self.get_window_geom();
        if new_geom == self.last_window_geom {
            return;
        }
        let old_geom = mem::replace(&mut self.last_window_geom, new_geom.clone());
        
        self.do_callback(XlibEvent::WindowGeomChange(WindowGeomChangeEvent {
            window_id: self.window_id,
            old_geom: old_geom,
            new_geom: new_geom
        }));
        self.do_callback(XlibEvent::Paint);
    }
    
    pub fn send_focus_event(&mut self) {
        self.do_callback(XlibEvent::AppGotFocus(self.window_id));
    }
    
    pub fn send_focus_lost_event(&mut self) {
        self.do_callback(XlibEvent::AppLostFocus(self.window_id));
    }
    
    pub fn send_mouse_down(&mut self, button: MouseButton, modifiers: KeyModifiers) {
        self.do_callback(XlibEvent::MouseDown(MouseDownEvent {
            button,
            modifiers,
            window_id: self.window_id,
            abs: self.last_mouse_pos,
            time: self.time_now(),
            handled: Cell::new(Area::Empty),
        }));
    }
    
    pub fn send_mouse_up(&mut self, button: MouseButton, modifiers: KeyModifiers) {
        self.do_callback(XlibEvent::MouseUp(MouseUpEvent {
            button,
            modifiers,
            window_id: self.window_id,
            abs: self.last_mouse_pos,
            time: self.time_now()
        }));
    }
    
    pub fn send_mouse_move(&mut self, pos: DVec2, modifiers: KeyModifiers) {
        self.last_mouse_pos = pos;
        self.do_callback(XlibEvent::MouseMove(MouseMoveEvent {
            window_id: self.window_id,
            abs: pos,
            modifiers,
            time: self.time_now(),
            handled: Cell::new(Area::Empty),
        }));
        
    }
    
    pub fn send_close_requested_event(&mut self) -> bool {
        let accept_close = Rc::new(Cell::new(true));
        self.do_callback(XlibEvent::WindowCloseRequested(WindowCloseRequestedEvent {
            window_id: self.window_id,
            accept_close: accept_close.clone()
        }));
        if !accept_close.get() {
            return false
        }
        true
    }
    
    pub fn send_text_input(&mut self, input: String, replace_last: bool) {
        self.do_callback(XlibEvent::TextInput(self.window_id, TextInputEvent {
            input,
            was_paste: false,
            replace_last,
        }))
    }
    
}


#[derive(Clone, Copy, PartialEq)]
#[repr(C)]
struct MwmHints {
    pub flags: c_ulong,
    pub functions: c_ulong,
    pub decorations: c_ulong,
    pub input_mode: c_long,
    pub status: c_ulong,
}

pub const MWM_HINTS_FUNCTIONS: c_ulong = 1 << 0;
pub const MWM_HINTS_DECORATIONS: c_ulong = 1 << 1;

pub const MWM_FUNC_ALL: c_ulong = 1 << 0;
pub const MWM_FUNC_RESIZE: c_ulong = 1 << 1;
pub const MWM_FUNC_MOVE: c_ulong = 1 << 2;
pub const MWM_FUNC_MINIMIZE: c_ulong = 1 << 3;
pub const MWM_FUNC_MAXIMIZE: c_ulong = 1 << 4;
pub const MWM_FUNC_CLOSE: c_ulong = 1 << 5;
pub const _NET_WM_MOVERESIZE_SIZE_TOPLEFT: c_long = 0;
pub const _NET_WM_MOVERESIZE_SIZE_TOP: c_long = 1;
pub const _NET_WM_MOVERESIZE_SIZE_TOPRIGHT: c_long = 2;
pub const _NET_WM_MOVERESIZE_SIZE_RIGHT: c_long = 3;
pub const _NET_WM_MOVERESIZE_SIZE_BOTTOMRIGHT: c_long = 4;
pub const _NET_WM_MOVERESIZE_SIZE_BOTTOM: c_long = 5;
pub const _NET_WM_MOVERESIZE_SIZE_BOTTOMLEFT: c_long = 6;
pub const _NET_WM_MOVERESIZE_SIZE_LEFT: c_long = 7;
pub const _NET_WM_MOVERESIZE_MOVE: c_long = 8;/* movement only */
pub const _NET_WM_MOVERESIZE_SIZE_KEYBOARD: c_long = 9;/* size via keyboard */
pub const _NET_WM_MOVERESIZE_MOVE_KEYBOARD: c_long = 10;

pub const _NET_WM_STATE_REMOVE: c_long = 0;/* remove/unset property */
pub const _NET_WM_STATE_ADD: c_long = 1;/* add/set property */
pub const _NET_WM_STATE_TOGGLE: c_long = 2;/* toggle property  */

/* move via keyboard */
