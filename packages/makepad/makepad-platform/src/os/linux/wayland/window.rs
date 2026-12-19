use super::{
    decoration::{self, Action, Frame},
    input::Input,
    pointer,
    shell::{self, Shell, States},
    State,
};
use crate::{
    cursor::MouseCursor,
    cx::Cx,
    event::{Event, MouseButton, TouchState, WindowGeom, WindowGeomChangeEvent},
    makepad_math::{dvec2, DVec2},
    os::linux::{egl_sys::EGLint, x11::opengl_x11::WindowSurface},
    pass::PassId,
    window::WindowId,
};
use smallvec::SmallVec;
use std::time::{Duration, Instant};
use wayland_client::{
    protocol::{wl_output::WlOutput, wl_seat::WlSeat, wl_surface::WlSurface},
    Proxy, QueueHandle,
};
use wayland_egl::WlEglSurface;
use wayland_protocols::{
    wp::{
        fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1,
        viewporter::client::wp_viewport::WpViewport,
    },
    xdg::{
        decoration::zv1::client::zxdg_toplevel_decoration_v1::{Mode, ZxdgToplevelDecorationV1},
        shell::client::{xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel},
    },
};

pub(super) struct View {
    pub id: WindowId,
    pub surface: WlSurface,
    pub top: XdgToplevel,
    pub input: Input,
    pub egl: WindowSurface,
    buffer: WlEglSurface,
    role: XdgSurface,
    decoration: Option<ZxdgToplevelDecorationV1>,
    fractional: Option<(WpFractionalScaleV1, WpViewport)>,
    outputs: SmallVec<[WlOutput; 2]>,
    preferred: Option<i32>,
    units: Option<u32>,
    pub scale: i32,
    logical: [i32; 2],
    normal: [i32; 2],
    pixels: [i32; 2],
    pending: Option<([i32; 2], States)>,
    flags: States,
    server_decorated: bool,
    pending_decoration: Option<bool>,
    chrome: Option<Frame>,
    chrome_cursor: MouseCursor,
    last_click: Option<Instant>,
    style: Option<(bool, bool, i32)>,
    pub configured: bool,
    frame: FrameSlot,
}

// A failed swap may have queued a frame request without committing it. Never
// block a retry on this callback, or enqueue a second one before the retry.
#[derive(Default, Debug, PartialEq)]
enum FrameSlot {
    #[default]
    Available,
    Staged,
    Waiting,
}
impl FrameSlot {
    fn stage(&mut self) -> bool {
        if *self == Self::Staged {
            return false;
        }
        *self = Self::Staged;
        true
    }
    fn finish(&mut self, presented: bool) {
        if presented {
            *self = Self::Waiting;
        }
    }
}

fn logical_size(size: DVec2) -> [i32; 2] {
    [(size.x.round() as i32).max(1), (size.y.round() as i32).max(1)]
}
fn pixel_size(logical: [i32; 2], factor: f64) -> [i32; 2] {
    logical.map(|n| ((n as f64 * factor).round() as i32).max(1))
}
fn configured_size(bounds: [i32; 2], fallback: [i32; 2], caption: i32) -> [i32; 2] {
    [
        if bounds[0] > 0 { bounds[0] } else { fallback[0] },
        if bounds[1] > 0 { (bounds[1] - caption).max(1) } else { fallback[1] },
    ]
}
fn geometry(pixels: [i32; 2], dpi: f64, flags: States, caption: i32) -> WindowGeom {
    let inner_size = dvec2(pixels[0] as f64, pixels[1] as f64) / dpi;
    WindowGeom {
        dpi_factor: dpi,
        inner_size,
        outer_size: inner_size + dvec2(0., caption as f64),
        can_fullscreen: true,
        is_fullscreen: flags.fullscreen,
        is_maximized: flags.maximized,
        ..Default::default()
    }
}

impl View {
    pub fn create(
        cx: &mut Cx,
        shell: &Shell,
        qh: &QueueHandle<State>,
        id: WindowId,
        token: Option<String>,
    ) -> Self {
        let model = &mut cx.windows[id];
        let logical = logical_size(if model.is_created {
            model.window_geom.inner_size
        } else {
            model.create_inner_size.unwrap_or(dvec2(800., 600.))
        });
        let surface = shell.compositor.as_ref().unwrap().create_surface(qh, shell::Content);
        let role = shell.wm.as_ref().unwrap().get_xdg_surface(&surface, qh, surface.clone());
        let top = role.get_toplevel(qh, surface.clone());
        top.set_title(model.create_title.replace('\0', ""));
        top.set_app_id(shell::APP_ID.into());
        if model.is_created && model.window_geom.is_maximized {
            top.set_maximized();
        }
        let decoration = shell.decorations.as_ref().map(|manager| {
            let d = manager.get_toplevel_decoration(&top, qh, surface.clone());
            d.set_mode(Mode::ServerSide);
            d
        });
        let fractional = shell.fractional.as_ref().zip(shell.viewporter.as_ref()).map(|(m, v)| {
            (
                m.get_fractional_scale(&surface, qh, surface.clone()),
                v.get_viewport(&surface, qh, ()),
            )
        });
        // The initial commit has no buffer. Only xdg_surface.configure may
        // make this view eligible for the first EGL swap.
        surface.commit();
        if token.is_some() {
            shell.activate(&surface, token, qh);
        }
        let buffer = WlEglSurface::new(surface.id(), logical[0], logical[1])
            .expect("creating wl_egl_window");
        let egl = WindowSurface::new(buffer.ptr() as _);
        if !model.is_created {
            model.window_geom =
                geometry(logical, model.dpi_override.unwrap_or(1.), States::default(), 0);
            model.is_created = true;
        }
        cx.os.context_retry.reset();
        cx.redraw_all();
        Self {
            id,
            surface,
            top,
            input: Input::default(),
            egl,
            buffer,
            role,
            decoration,
            fractional,
            outputs: SmallVec::new(),
            preferred: None,
            units: None,
            scale: 1,
            logical,
            normal: logical,
            pixels: logical,
            pending: None,
            flags: States::default(),
            server_decorated: false,
            pending_decoration: None,
            chrome: None,
            chrome_cursor: MouseCursor::Default,
            last_click: None,
            style: None,
            configured: false,
            frame: FrameSlot::Available,
        }
    }

    fn caption(&self, shell: &Shell) -> i32 {
        if !self.server_decorated && !self.flags.fullscreen && shell.subcompositor.is_some() {
            decoration::HEIGHT
        } else {
            0
        }
    }
    fn constrained(&self) -> bool {
        self.flags.maximized || self.flags.fullscreen || self.flags.tiled
    }

    pub fn event(&mut self, event: shell::Event, shell: &Shell) {
        use shell::Event::*;
        match event {
            Enter(output) => {
                if !self.outputs.contains(&output) {
                    self.outputs.push(output);
                }
            }
            Leave(output) => self.outputs.retain(|o| *o != output),
            Scale(factor) => self.preferred = Some(factor.max(1)),
            Fractional(scale) => self.units = Some(scale.max(1)),
            Bounds { size, flags } => self.pending = Some((size, flags)),
            ServerDecoration(ssd) => self.pending_decoration = Some(ssd),
            Configure => {
                if let Some(mode) = self.pending_decoration.take() {
                    self.server_decorated = mode;
                }
                if let Some((bounds, flags)) = self.pending.take() {
                    let was_constrained = self.constrained();
                    self.flags = flags;
                    let fallback = if was_constrained && !self.constrained() {
                        self.normal
                    } else {
                        self.logical
                    };
                    self.logical = configured_size(bounds, fallback, self.caption(shell));
                    if !self.constrained() {
                        self.normal = self.logical;
                    }
                }
                self.configured = true;
            }
            Frame => self.frame = FrameSlot::Available,
            Close => unreachable!("close requires an application response"),
        }
    }

    pub fn resize(&mut self, size: DVec2) {
        self.normal = logical_size(size);
        if !self.constrained() {
            self.logical = self.normal;
        }
    }

    // Apply a batch atomically: one buffer resize and one geometry notification
    // even if the compositor sent several configure/scale events together.
    pub fn sync(&mut self, cx: &mut Cx, shell: &Shell, qh: &QueueHandle<State>) {
        if !self.configured {
            return;
        }
        let preferred = self.preferred.unwrap_or_else(|| shell.scale(&self.outputs));
        let factor = if let Some(units) = self.units {
            units as f64 / 120.
        } else if self.surface.version() >= 3 || self.fractional.is_some() {
            preferred as f64
        } else {
            1.
        };
        let scale = factor.ceil() as i32;
        let pixels = pixel_size(self.logical, factor);
        let caption = self.caption(shell);
        let model = &mut cx.windows[self.id];
        let geom = geometry(pixels, model.dpi_override.unwrap_or(factor), self.flags, caption);
        let style = (cx.os.dark_appearance.unwrap_or(false), self.flags.active, scale);
        let changed = self.style.is_none() || model.window_geom != geom || self.pixels != pixels;
        if !changed && self.style == Some(style) {
            return;
        }
        self.style = Some(style);
        if caption != 0 {
            let chrome = self.chrome.get_or_insert_with(|| {
                Frame::new(
                    &self.surface,
                    shell.compositor.as_ref().unwrap(),
                    shell.subcompositor.as_ref().unwrap(),
                    qh,
                )
            });
            chrome.update(
                shell.shm.as_ref().unwrap(),
                qh,
                self.logical,
                scale,
                self.flags.maximized,
                style.0,
                style.1,
            );
        } else {
            self.chrome = None;
        }
        if !changed {
            if self.chrome.is_some() {
                self.surface.commit();
            }
            return;
        }
        self.role.set_window_geometry(0, -caption, self.logical[0], self.logical[1] + caption);
        if let Some((_, viewport)) = &self.fractional {
            viewport.set_destination(self.logical[0], self.logical[1]);
        } else if self.scale != scale && self.surface.version() >= 3 {
            self.surface.set_buffer_scale(scale);
        }
        self.scale = scale;
        self.pixels = pixels;
        self.buffer.resize(pixels[0], pixels[1], 0, 0);
        self.egl.damage.invalidate();
        let old_geom = std::mem::replace(&mut model.window_geom, geom.clone());
        if let Some(pass) = model.main_pass_id {
            cx.redraw_pass_and_child_passes(pass);
        } else {
            cx.redraw_all();
        }
        self.egl.retry.resume(cx, self.id);
        if old_geom != geom {
            cx.call_event_handler(&Event::WindowGeomChange(WindowGeomChangeEvent {
                window_id: self.id,
                old_geom,
                new_geom: geom,
            }));
        }
    }

    pub fn cursor(&self, surface: &WlSurface, cursor: MouseCursor) -> Option<(MouseCursor, i32)> {
        if self.surface == *surface {
            Some((cursor, self.scale))
        } else if self.chrome.as_ref().is_some_and(|frame| frame.owns(surface)) {
            Some((self.chrome_cursor, self.scale))
        } else {
            None
        }
    }

    pub fn chrome_input(
        &mut self,
        surface: &WlSurface,
        seat: &WlSeat,
        event: &pointer::Event,
    ) -> bool {
        let Some(frame) = self.chrome.as_ref().filter(|frame| frame.owns(surface)) else {
            return false;
        };
        use pointer::Event::*;
        let (pos, serial) = match *event {
            Motion(pos) => {
                self.chrome_cursor = frame.hit(surface, pos).cursor();
                return false;
            }
            Button { button: MouseButton::PRIMARY, pressed: true, serial, pos }
            | Touch { state: TouchState::Start, serial: Some(serial), pos, .. } => (pos, serial),
            Button { button: MouseButton::SECONDARY, pressed: true, serial, pos } => {
                self.top.show_window_menu(
                    seat,
                    serial,
                    pos.x as i32,
                    pos.y as i32 - decoration::HEIGHT,
                );
                return false;
            }
            _ => return false,
        };
        let last = self.last_click.take();
        match frame.hit(surface, pos) {
            Action::Move if last.is_some_and(|t| t.elapsed() < Duration::from_millis(350)) => {
                self.toggle_maximized()
            }
            Action::Move => {
                self.last_click = Some(Instant::now());
                self.top._move(seat, serial);
            }
            Action::Resize(edge) => self.top.resize(seat, serial, edge),
            Action::Close => return true,
            Action::Maximize => self.toggle_maximized(),
            Action::Minimize => self.top.set_minimized(),
            Action::None => {}
        }
        false
    }

    fn toggle_maximized(&self) {
        if self.flags.maximized {
            self.top.unset_maximized();
        } else {
            self.top.set_maximized();
        }
    }
    pub fn ready(&self) -> bool {
        self.configured && self.frame != FrameSlot::Waiting && !self.egl.retry.parked()
    }
    pub fn draw(
        &mut self,
        cx: &mut Cx,
        pass: PassId,
        qh: &QueueHandle<State>,
    ) -> Result<bool, EGLint> {
        let result = cx.draw_egl_pass(pass, &mut self.egl, self.pixels, || {
            if self.frame.stage() {
                self.surface.frame(qh, self.surface.clone());
            }
        });
        self.frame.finish(result == Ok(true));
        result
    }

    pub fn release(mut self, cx: &mut Cx) {
        self.egl.release(cx);
        drop(self.buffer);
        drop(self.chrome);
        if let Some((fractional, viewport)) = self.fractional {
            fractional.destroy();
            viewport.destroy();
        }
        if let Some(decoration) = self.decoration {
            decoration.destroy();
        }
        self.top.destroy();
        self.role.destroy();
        self.surface.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn egl_rejected_swap_reuses_only_its_own_uncommitted_callback() {
        let mut slot = FrameSlot::Available;
        let mut other = FrameSlot::Available;
        assert!(slot.stage());
        slot.finish(false);
        assert!(other.stage());
        other.finish(true);
        assert_eq!(other, FrameSlot::Waiting);
        assert_ne!(slot, FrameSlot::Waiting);
        assert!(!slot.stage());
        slot.finish(true);
        assert_eq!(slot, FrameSlot::Waiting);
    }
    #[test]
    fn configure_bounds_include_caption_but_client_size_and_fractional_buffer_do_not() {
        let normal = [801, 601];
        assert_eq!(configured_size([0, 0], normal, 32), normal);
        assert_eq!(configured_size([0, 632], normal, 32), [801, 600]);
        assert_eq!(configured_size([1200, 900], normal, 0), [1200, 900]);
        assert_eq!(configured_size([200, 6], normal, 32), [200, 1]);
        assert_eq!(pixel_size(normal, 150. / 120.), [1001, 751]);
    }
}
