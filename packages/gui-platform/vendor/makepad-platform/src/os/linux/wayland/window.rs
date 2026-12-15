use super::input::Input;
use crate::{
    cx::Cx,
    event::{Event, WindowGeom, WindowGeomChangeEvent},
    makepad_math::{dvec2, DVec2},
    os::linux::{egl_damage::EglWindowDamage, egl_sys::EGLSurface},
    pass::PassId,
    window::WindowId,
};
use wayland_egl::WlEglSurface;
use winit::{
    dpi::{LogicalPosition, LogicalSize, PhysicalSize},
    event_loop::ActiveEventLoop,
    platform::{
        startup_notify::WindowAttributesExtStartupNotify, wayland::WindowAttributesExtWayland,
    },
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::{ActivationToken, ImePurpose, Theme, Window},
};

pub(super) struct View {
    pub id: WindowId,
    pub surface: usize,
    pub input: Input,
    pub ready: bool,
    pub requested: bool,
    pub theme: Option<Theme>,
    egl: EGLSurface,
    buffer: WlEglSurface,
    pub native: Window,
    size: PhysicalSize<u32>,
    damage: EglWindowDamage,
    ime: Option<(ImePurpose, u64)>,
    caret: Option<(DVec2, f64)>,
}

fn geometry(window: &Window, size: PhysicalSize<u32>, dpi: Option<f64>) -> WindowGeom {
    let dpi_factor = dpi.unwrap_or_else(|| window.scale_factor());
    let logical = |s: PhysicalSize<u32>| dvec2(s.width as f64, s.height as f64) / dpi_factor;
    WindowGeom {
        dpi_factor,
        inner_size: logical(size),
        outer_size: logical(window.outer_size()),
        can_fullscreen: true,
        is_fullscreen: window.fullscreen().is_some(),
        ..Default::default()
    }
}

pub(super) fn theme(dark: bool) -> Theme {
    if dark {
        Theme::Dark
    } else {
        Theme::Light
    }
}

impl View {
    pub fn create(
        cx: &mut Cx,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        token: Option<ActivationToken>,
    ) -> Self {
        let model = &mut cx.windows[id];
        let size = if model.is_created {
            model.window_geom.inner_size
        } else {
            model.create_inner_size.unwrap_or(dvec2(800., 600.))
        };
        let theme = cx.os.dark_appearance.map(theme);
        let mut attributes = Window::default_attributes()
            .with_name("sh.paseo.Paseo", "psess-sessions")
            .with_title(&model.create_title)
            .with_theme(theme)
            .with_inner_size(LogicalSize::new(size.x, size.y));
        if let Some(token) = token {
            attributes = attributes.with_activation_token(token);
        }
        let native = event_loop.create_window(attributes).expect("creating Wayland window");
        let RawWindowHandle::Wayland(handle) = native.window_handle().unwrap().as_raw() else {
            unreachable!("Wayland-only event loop")
        };
        let size = native.inner_size();
        // The Winit window owns wl_surface. Always release EGL, then wl_egl_window,
        // before destroying that surface (including when hiding a dormant window).
        let buffer = unsafe {
            WlEglSurface::new_from_raw(
                handle.surface.as_ptr().cast(),
                size.width.max(1) as i32,
                size.height.max(1) as i32,
            )
        }
        .expect("creating wl_egl_window");
        let gl = cx.os.opengl_cx.as_ref().unwrap();
        let egl = gl.wayland_surface(&buffer);
        gl.record_renderer(&mut cx.gpu_info);
        model.window_geom = geometry(&native, size, model.dpi_override);
        model.is_created = true;
        cx.redraw_all();
        native.request_redraw();
        Self {
            id,
            surface: handle.surface.as_ptr() as usize,
            input: Input::default(),
            native,
            size,
            buffer,
            egl,
            damage: EglWindowDamage::default(),
            ready: false,
            requested: true,
            theme,
            ime: None,
            caret: None,
        }
    }

    pub fn resize(&mut self, cx: &mut Cx, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        let model = &mut cx.windows[self.id];
        let new_geom = geometry(&self.native, size, model.dpi_override);
        if new_geom == model.window_geom {
            return;
        }
        self.size = size;
        self.buffer.resize(size.width as i32, size.height as i32, 0, 0);
        self.damage.invalidate();
        self.caret = None;
        let old_geom = std::mem::replace(&mut model.window_geom, new_geom.clone());
        if let Some(pass) = model.main_pass_id {
            cx.redraw_pass_and_child_passes(pass);
        }
        cx.call_event_handler(&Event::WindowGeomChange(WindowGeomChangeEvent {
            window_id: self.id,
            old_geom,
            new_geom,
        }));
        self.request_frame();
    }

    pub fn set_ime(&mut self, target: Option<(ImePurpose, u64)>, reset: bool) {
        if !reset && self.ime == target {
            return;
        }
        if self.ime.is_some() {
            self.native.set_ime_allowed(false);
        }
        self.ime = target;
        self.input.clear_mark();
        self.caret = None;
        if let Some((purpose, _)) = target {
            self.native.set_ime_purpose(purpose);
            self.native.set_ime_allowed(true);
        }
    }

    pub fn accepts_ime(&self, cx: &Cx) -> bool {
        self.ime.is_some_and(|(_, generation)| generation == cx.os.focus_generation)
    }

    pub fn set_caret(&mut self, pos: DVec2, height: f64) {
        if self.ime.is_some() && self.caret != Some((pos, height)) {
            self.native.set_ime_cursor_area(
                LogicalPosition::new(pos.x, pos.y),
                LogicalSize::new(1., height.max(1.)),
            );
            self.caret = Some((pos, height));
        }
    }

    pub fn request_frame(&mut self) {
        if !self.ready && !self.requested {
            self.native.request_redraw();
            self.requested = true;
        }
    }

    pub fn draw(&mut self, cx: &mut Cx, pass: PassId) {
        let size = [self.size.width as i32, self.size.height as i32];
        cx.draw_egl_pass(pass, self.egl, &mut self.damage, size, || {
            self.native.pre_present_notify();
        });
    }

    pub fn release(mut self, cx: &mut Cx) {
        cx.os.opengl_cx.as_ref().unwrap().destroy_surface(self.egl);
        self.damage.release_oracle(cx.os.gl());
        drop(self.buffer);
    }
}
