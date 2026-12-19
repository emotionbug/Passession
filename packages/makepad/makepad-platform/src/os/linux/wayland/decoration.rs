//! Synchronized subsurfaces: a caption above the content and three transparent
//! resize strips outside the window geometry. The parent commits them together.
use super::State;
use crate::{cursor::MouseCursor, makepad_math::DVec2};
use rustix::fs::{memfd_create, MemfdFlags};
use std::{
    fs::File,
    io::{self, Write},
    os::fd::AsFd,
};
use wayland_client::{
    delegate_noop,
    protocol::{
        wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_shm::WlShm, wl_shm::Format,
        wl_shm_pool::WlShmPool, wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface,
        wl_surface::WlSurface,
    },
    Proxy, QueueHandle,
};
use wayland_protocols::xdg::shell::client::xdg_toplevel::ResizeEdge;

pub(super) const HEIGHT: i32 = 36;
const BORDER: i32 = 6;
const CORNER: i32 = 14;
const BUTTON: i32 = HEIGHT - BORDER;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Move,
    Resize(ResizeEdge),
    Close,
    Maximize,
    Minimize,
    None,
}

impl Action {
    pub(super) fn cursor(&self) -> MouseCursor {
        use ResizeEdge::*;
        match self {
            Self::Resize(TopLeft) => MouseCursor::NwResize,
            Self::Resize(Top) => MouseCursor::NResize,
            Self::Resize(TopRight) => MouseCursor::NeResize,
            Self::Resize(Left) => MouseCursor::WResize,
            Self::Resize(Right) => MouseCursor::EResize,
            Self::Resize(BottomLeft) => MouseCursor::SwResize,
            Self::Resize(Bottom) => MouseCursor::SResize,
            Self::Resize(BottomRight) => MouseCursor::SeResize,
            Self::Close | Self::Maximize | Self::Minimize => MouseCursor::Hand,
            _ => MouseCursor::Default,
        }
    }
}

// Drop controls from the left rather than clipping one or losing the drag area.
fn buttons(width: i32) -> i32 {
    ((width - BORDER) / BUTTON).clamp(0, 3)
}

fn caption(width: i32, maximized: bool, x: i32, y: i32) -> Action {
    if !(0..width).contains(&x) || !(0..HEIGHT).contains(&y) {
        return Action::None;
    }
    if !maximized && y < BORDER {
        let corner = CORNER.min(width / 3);
        return Action::Resize(if x < corner {
            ResizeEdge::TopLeft
        } else if x >= width - corner {
            ResizeEdge::TopRight
        } else {
            ResizeEdge::Top
        });
    }
    let index = (width - 1 - x) / BUTTON;
    if index >= buttons(width) {
        return Action::Move;
    }
    match index {
        0 => Action::Close,
        1 => Action::Maximize,
        _ => Action::Minimize,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Style {
    scale: i32,
    buttons: i32,
    maximized: bool,
    dark: bool,
    active: bool,
}

impl Style {
    fn paint(self, file: &mut File, pixels: i32) -> io::Result<()> {
        let (bg, disc, ink, rule): (u32, u32, u32, u32) = match (self.dark, self.active) {
            (true, true) => (0xff292b30, 0xff41444b, 0xfff1f2f4, 0xff16181c),
            (true, false) => (0xff24262a, 0xff33353a, 0xffa4a6ad, 0xff191b1f),
            (false, true) => (0xfff3f4f6, 0xffdee0e5, 0xff25282e, 0xffc7c9ce),
            (false, false) => (0xfff7f7f8, 0xffe9eaed, 0xff80838a, 0xffd8d9dc),
        };
        let mut row = vec![bg.to_le_bytes(); pixels as usize];
        let button = BUTTON * self.scale;
        let scale = self.scale as f32;
        for py in 0..HEIGHT * self.scale {
            if py >= (HEIGHT - 1) * self.scale {
                row.fill(rule.to_le_bytes());
            } else if py >= BORDER * self.scale {
                let y = (py as f32 + 0.5) / scale - (BORDER + BUTTON / 2) as f32;
                for i in 0..self.buttons * button {
                    let x = (BUTTON / 2) as f32 - ((i % button) as f32 + 0.5) / scale;
                    let square = |offset: f32| (x - offset).abs().max((y + offset).abs());
                    let mark = match i / button {
                        0 => square(0.0) < 5.0 && (x.abs() - y.abs()).abs() < 0.9,
                        1 if self.maximized => {
                            (3.0..4.0).contains(&square(-1.0))
                                || (square(-1.0) >= 4.0 && (3.0..4.0).contains(&square(1.0)))
                        }
                        1 => (4.0..5.0).contains(&square(0.0)),
                        _ => x.abs() < 5.0 && (2.0..3.5).contains(&y),
                    };
                    let color = if mark {
                        ink
                    } else if x * x + y * y < 121.0 {
                        disc
                    } else {
                        bg
                    };
                    row[(pixels - 1 - i) as usize] = color.to_le_bytes();
                }
            }
            file.write_all(row.as_flattened())?;
        }
        Ok(())
    }
}

// Immutable backing: resize by cropping from the left, keeping the controls
// right-aligned. All transparent strips can alias the same sparse zero tail.
struct Sheet {
    pool: WlShmPool,
    style: Style,
    stride: i32,
    blank: i32,
    span: i32,
}

impl Sheet {
    fn new(
        shm: &WlShm,
        qh: &QueueHandle<State>,
        [width, height]: [i32; 2],
        style: Style,
    ) -> io::Result<Self> {
        let invalid = io::ErrorKind::InvalidInput;
        let capacity = width.checked_add(255).ok_or(invalid)? & !255;
        let span = height.checked_add(HEIGHT + 511).ok_or(invalid)? & !511;
        let span = span.max(capacity + 2 * BORDER);
        let stride = capacity
            .checked_mul(style.scale)
            .and_then(|n| n.checked_mul(4))
            .ok_or(invalid)?;
        // Leave one extra stride for the horizontal offset into the first row.
        let blank = stride
            .checked_mul(HEIGHT)
            .and_then(|n| n.checked_mul(style.scale))
            .and_then(|n| n.checked_add(stride))
            .ok_or(invalid)?;
        let length = span
            .checked_mul(4 * BORDER)
            .and_then(|n| n.checked_add(blank))
            .ok_or(invalid)?;
        let mut file = File::from(memfd_create("makepad-frame", MemfdFlags::CLOEXEC)?);
        file.set_len(length as u64)?;
        style.paint(&mut file, stride / 4)?;
        let pool = shm.create_pool(file.as_fd(), length, qh, ());
        Ok(Self { pool, style, stride, blank, span })
    }

    fn transparent(&self, qh: &QueueHandle<State>, w: i32, h: i32) -> WlBuffer {
        self.pool.create_buffer(self.blank, w, h, 4 * w, Format::Argb8888, qh, ())
    }
}

impl Drop for Sheet {
    fn drop(&mut self) {
        self.pool.destroy();
    }
}

struct Strip {
    surface: WlSurface,
    role: WlSubsurface,
    buffer: Option<WlBuffer>,
}

impl Strip {
    fn attach(&mut self, buffer: Option<WlBuffer>) {
        self.surface.attach(buffer.as_ref(), 0, 0);
        self.surface.damage(0, 0, i32::MAX, i32::MAX);
        self.surface.commit();
        // No writes or recycling, so even if release is delayed we can retire
        // the previous proxy now. At most one buffer per strip stays live.
        if let Some(old) = std::mem::replace(&mut self.buffer, buffer) {
            old.destroy();
        }
    }
}

impl Drop for Strip {
    fn drop(&mut self) {
        self.role.destroy();
        self.surface.destroy();
        if let Some(buffer) = self.buffer.take() {
            buffer.destroy();
        }
    }
}

delegate_noop!(State: WlSubsurface);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlBuffer);

pub(super) struct Frame {
    top: Strip,
    left: Strip,
    right: Strip,
    bottom: Strip,
    sheet: Option<Sheet>,
    size: [i32; 2],
}

impl Frame {
    pub(super) fn new(
        parent: &WlSurface,
        compositor: &WlCompositor,
        subcompositor: &WlSubcompositor,
        qh: &QueueHandle<State>,
    ) -> Self {
        let strip = |x, y| {
            let surface = compositor.create_surface(qh, ());
            let role = subcompositor.get_subsurface(&surface, parent, qh, ());
            role.set_position(x, y);
            Strip { surface, role, buffer: None }
        };
        Self {
            top: strip(0, -HEIGHT),
            left: strip(-BORDER, -HEIGHT),
            right: strip(0, -HEIGHT),
            bottom: strip(-BORDER, 0),
            sheet: None,
            size: [0, 0],
        }
    }

    pub(super) fn update(
        &mut self,
        shm: &WlShm,
        qh: &QueueHandle<State>,
        size: [i32; 2],
        scale: i32,
        maximized: bool,
        dark: bool,
        active: bool,
    ) {
        let [w, h] = size;
        let scale = if self.top.surface.version() >= 3 { scale.max(1) } else { 1 };
        let style = Style { scale, buttons: buttons(w), maximized, dark, active };
        let repaint = self.sheet.as_ref().is_none_or(|s| {
            style != s.style || w > s.stride / 4 / scale || h > s.span - HEIGHT
        });
        if repaint {
            match Sheet::new(shm, qh, size, style) {
                Ok(sheet) => self.sheet = Some(sheet),
                Err(err) => {
                    crate::warning!("Wayland decoration: {err}");
                    return;
                }
            }
        }
        let sheet = self.sheet.as_ref().unwrap();
        if repaint || w != self.size[0] {
            let width = w * scale;
            let buffer = sheet.pool.create_buffer(
                sheet.stride - 4 * width,
                width,
                HEIGHT * scale,
                sheet.stride,
                Format::Argb8888,
                qh,
                (),
            );
            if self.top.surface.version() >= 3 {
                self.top.surface.set_buffer_scale(scale);
            }
            self.top.attach(Some(buffer));
        }
        if maximized {
            if self.left.buffer.is_some() {
                self.left.attach(None);
                self.right.attach(None);
                self.bottom.attach(None);
            }
        } else {
            if repaint || h != self.size[1] {
                self.left.attach(Some(sheet.transparent(qh, BORDER, h + HEIGHT)));
                self.right.attach(Some(sheet.transparent(qh, BORDER, h + HEIGHT)));
                self.bottom.role.set_position(-BORDER, h);
            }
            if repaint || w != self.size[0] {
                self.bottom.attach(Some(sheet.transparent(qh, w + 2 * BORDER, BORDER)));
                self.right.role.set_position(w, -HEIGHT);
            }
        }
        self.size = size;
    }

    pub(super) fn owns(&self, surface: &WlSurface) -> bool {
        [&self.top, &self.left, &self.right, &self.bottom]
            .iter()
            .any(|strip| &strip.surface == surface)
    }

    pub(super) fn hit(&self, surface: &WlSurface, pos: DVec2) -> Action {
        let Some(sheet) = &self.sheet else { return Action::None };
        let [w, h] = self.size;
        let x = pos.x.floor() as i32;
        let y = pos.y.floor() as i32;
        if surface == &self.top.surface {
            return caption(w, sheet.style.maximized, x, y);
        }
        if sheet.style.maximized {
            return Action::None;
        }
        if surface == &self.bottom.surface {
            let corner = BORDER + CORNER.min(w / 3);
            return Action::Resize(if x < corner {
                ResizeEdge::BottomLeft
            } else if x >= w + 2 * BORDER - corner {
                ResizeEdge::BottomRight
            } else {
                ResizeEdge::Bottom
            });
        }
        let left = surface == &self.left.surface;
        if !left && surface != &self.right.surface {
            return Action::None;
        }
        Action::Resize(match (left, y < CORNER, y >= h + HEIGHT - CORNER) {
            (true, true, _) => ResizeEdge::TopLeft,
            (false, true, _) => ResizeEdge::TopRight,
            (true, _, true) => ResizeEdge::BottomLeft,
            (false, _, true) => ResizeEdge::BottomRight,
            (true, _, _) => ResizeEdge::Left,
            (false, _, _) => ResizeEdge::Right,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_caption_keeps_only_complete_controls_and_a_drag_target() {
        assert_eq!(caption(20, false, 19, 20), Action::Move);
        assert_eq!(caption(50, false, 19, 20), Action::Move);
        assert_eq!(caption(50, false, 20, 20), Action::Close);
        assert_eq!(caption(80, false, 20, 20), Action::Maximize);
        assert_eq!(caption(110, false, 20, 20), Action::Minimize);
    }

    #[test]
    fn top_corner_yields_to_close_only_when_maximized() {
        assert_eq!(caption(200, false, 199, 0), Action::Resize(ResizeEdge::TopRight));
        assert_eq!(caption(200, true, 199, 0), Action::Close);
        assert_eq!(caption(200, true, 200, 0), Action::None);
        assert_eq!(caption(200, false, 199, HEIGHT), Action::None);
    }
}
