//! Bind one display's globals. Protocol callbacks never call into Makepad:
//! a callback can be dispatched in the middle of a batch of input/configures.
use super::{Signal, State};
use wayland_client::{
    delegate_noop,
    protocol::{
        wl_callback,
        wl_compositor::WlCompositor,
        wl_output::{self, WlOutput},
        wl_registry::WlRegistry,
        wl_shm::WlShm,
        wl_subcompositor::WlSubcompositor,
        wl_surface::{self, WlSurface},
    },
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::{
    wp::{
        cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
        fractional_scale::v1::client::{
            wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, wp_fractional_scale_v1,
        },
        text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3,
        viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
    xdg::{
        activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1::XdgActivationV1},
        decoration::zv1::client::{
            zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
            zxdg_toplevel_decoration_v1 as decoration,
        },
        shell::client::{
            xdg_surface, xdg_toplevel,
            xdg_wm_base::{self, XdgWmBase},
        },
    },
};

pub(super) const APP_ID: &str = "sh.paseo.Paseo";
#[derive(Default)]
pub(super) struct Shell {
    pub compositor: Option<WlCompositor>,
    pub shm: Option<WlShm>,
    pub subcompositor: Option<WlSubcompositor>,
    pub wm: Option<XdgWmBase>,
    pub decorations: Option<ZxdgDecorationManagerV1>,
    pub text_input: Option<ZwpTextInputManagerV3>,
    pub cursor_shape: Option<WpCursorShapeManagerV1>,
    pub viewporter: Option<WpViewporter>,
    pub fractional: Option<WpFractionalScaleManagerV1>,
    activation: Option<XdgActivationV1>,
    outputs: Vec<(u32, WlOutput, i32)>,
}

impl Shell {
    pub fn bind(
        &mut self,
        registry: &WlRegistry,
        name: u32,
        interface: &str,
        version: u32,
        qh: &QueueHandle<State>,
    ) {
        match interface {
            "wl_compositor" => self.compositor = Some(registry.bind(name, version.min(6), qh, ())),
            "wl_shm" => self.shm = Some(registry.bind(name, 1, qh, ())),
            "wl_subcompositor" => self.subcompositor = Some(registry.bind(name, 1, qh, ())),
            "xdg_wm_base" => self.wm = Some(registry.bind(name, version.min(6), qh, ())),
            "zxdg_decoration_manager_v1" => self.decorations = Some(registry.bind(name, 1, qh, ())),
            "zwp_text_input_manager_v3" => self.text_input = Some(registry.bind(name, 1, qh, ())),
            "wp_cursor_shape_manager_v1" => {
                self.cursor_shape = Some(registry.bind(name, 1, qh, ()))
            }
            "wp_viewporter" => self.viewporter = Some(registry.bind(name, 1, qh, ())),
            "wp_fractional_scale_manager_v1" => {
                self.fractional = Some(registry.bind(name, 1, qh, ()))
            }
            "xdg_activation_v1" => self.activation = Some(registry.bind(name, 1, qh, ())),
            "wl_output" => {
                self.outputs.push((name, registry.bind(name, version.min(4), qh, ()), 1))
            }
            _ => {}
        }
    }

    pub fn require_globals(&self) -> Result<(), String> {
        if self.compositor.is_none() || self.wm.is_none() || self.shm.is_none() {
            return Err("missing wl_compositor, xdg_wm_base or wl_shm".into());
        }
        Ok(())
    }

    pub fn remove(&mut self, name: u32) {
        if let Some(index) = self.outputs.iter().position(|o| o.0 == name) {
            let (_, output, _) = self.outputs.swap_remove(index);
            if output.version() >= 3 {
                output.release();
            }
        }
    }

    pub fn scale(&self, entered: &[WlOutput]) -> i32 {
        self.outputs
            .iter()
            .filter_map(|(_, o, scale)| entered.contains(o).then_some(*scale))
            .max()
            .unwrap_or(1)
    }

    pub fn activate(&self, surface: &WlSurface, token: Option<String>, qh: &QueueHandle<State>) {
        let Some(manager) = &self.activation else { return };
        if let Some(token) = token.filter(|t| !t.is_empty() && !t.contains('\0')) {
            manager.activate(token, surface);
        } else {
            // Without an external launch token the compositor can mark this
            // window as needing attention instead of stealing keyboard focus.
            let request = manager.get_activation_token(qh, surface.clone());
            request.set_surface(surface);
            request.set_app_id(APP_ID.into());
            request.commit();
        }
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: WlSubcompositor);
delegate_noop!(State: ZxdgDecorationManagerV1);
delegate_noop!(State: ZwpTextInputManagerV3);
delegate_noop!(State: WpCursorShapeManagerV1);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: WpFractionalScaleManagerV1);
delegate_noop!(State: XdgActivationV1);
// Cursor and frame subsurfaces don't own a window's output/scale state.
delegate_noop!(State: ignore WlSurface);

impl Dispatch<XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        wm: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}
impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, WlSurface> for State {
    fn event(
        state: &mut Self,
        req: &xdg_activation_token_v1::XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        surface: &WlSurface,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            req.destroy();
            if let Some(manager) = &state.shell.activation {
                if surface.is_alive() {
                    manager.activate(token, surface);
                }
            }
        }
    }
}
impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Scale { factor } = event {
            if let Some(entry) = state.shell.outputs.iter_mut().find(|o| o.1 == *output) {
                entry.2 = factor.max(1);
            }
        }
    }
}

pub(super) struct Content;
pub(super) enum Event {
    Enter(WlOutput),
    Leave(WlOutput),
    Scale(i32),
    Fractional(u32),
    Bounds { size: [i32; 2], flags: States },
    ServerDecoration(bool),
    Configure,
    Frame,
    Close,
}
#[derive(Clone, Copy, Default)]
pub(super) struct States {
    pub maximized: bool,
    pub fullscreen: bool,
    pub active: bool,
    pub tiled: bool,
}
impl Dispatch<WlSurface, Content> for State {
    fn event(
        state: &mut Self,
        surface: &WlSurface,
        event: wl_surface::Event,
        _: &Content,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let event = match event {
            wl_surface::Event::Enter { output } => Event::Enter(output),
            wl_surface::Event::Leave { output } => Event::Leave(output),
            wl_surface::Event::PreferredBufferScale { factor } => Event::Scale(factor),
            _ => return,
        };
        state.signals.push(Signal::Window(surface.clone(), event));
    }
}
impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, WlSurface> for State {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        surface: &WlSurface,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.signals.push(Signal::Window(surface.clone(), Event::Fractional(scale)));
        }
    }
}
impl Dispatch<decoration::ZxdgToplevelDecorationV1, WlSurface> for State {
    fn event(
        state: &mut Self,
        _: &decoration::ZxdgToplevelDecorationV1,
        event: decoration::Event,
        surface: &WlSurface,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let decoration::Event::Configure { mode } = event {
            state.signals.push(Signal::Window(
                surface.clone(),
                Event::ServerDecoration(mode == WEnum::Value(decoration::Mode::ServerSide)),
            ));
        }
    }
}
impl Dispatch<xdg_toplevel::XdgToplevel, WlSurface> for State {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        surface: &WlSurface,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let event = match event {
            xdg_toplevel::Event::Close => Event::Close,
            xdg_toplevel::Event::Configure { width, height, states } => {
                use xdg_toplevel::State::*;
                let mut flags = States::default();
                for bytes in states.chunks_exact(4) {
                    match xdg_toplevel::State::try_from(u32::from_ne_bytes(
                        bytes.try_into().unwrap(),
                    )) {
                        Ok(Maximized) => flags.maximized = true,
                        Ok(Fullscreen) => flags.fullscreen = true,
                        Ok(Activated) => flags.active = true,
                        Ok(TiledLeft | TiledRight | TiledTop | TiledBottom) => flags.tiled = true,
                        _ => {}
                    }
                }
                Event::Bounds { size: [width, height], flags }
            }
            _ => return,
        };
        state.signals.push(Signal::Window(surface.clone(), event));
    }
}
impl Dispatch<xdg_surface::XdgSurface, WlSurface> for State {
    fn event(
        state: &mut Self,
        role: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        surface: &WlSurface,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            role.ack_configure(serial);
            state.signals.push(Signal::Window(surface.clone(), Event::Configure));
        }
    }
}
impl Dispatch<wl_callback::WlCallback, WlSurface> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        surface: &WlSurface,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.signals.push(Signal::Window(surface.clone(), Event::Frame));
    }
}
