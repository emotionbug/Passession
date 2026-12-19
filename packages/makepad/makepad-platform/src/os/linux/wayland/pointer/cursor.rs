use super::{
    Connection, MouseCursor, QueueHandle, State, WlCompositor, WlShm, WlSurface,
    WpCursorShapeManagerV1,
};
use wayland_client::{delegate_noop, protocol::wl_pointer::WlPointer, Proxy};
use wayland_cursor::CursorTheme;
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};

delegate_noop!(State: ignore WpCursorShapeDeviceV1);

#[derive(Default)]
pub(super) struct Cursor {
    device: Option<WpCursorShapeDeviceV1>,
    surface: Option<WlSurface>,
    themes: Vec<(i32, CursorTheme)>,
    applied: Option<(u32, MouseCursor, i32)>,
}

impl Cursor {
    pub(super) fn bind(
        &mut self,
        mouse: &WlPointer,
        manager: Option<&WpCursorShapeManagerV1>,
        qh: &QueueHandle<State>,
    ) {
        if self.device.is_some() != manager.is_some() {
            self.release();
            self.device = manager.map(|manager| manager.get_pointer(mouse, qh, ()));
        }
    }

    pub(super) fn release(&mut self) {
        self.applied = None;
        if let Some(device) = self.device.take() {
            device.destroy();
        }
        if let Some(surface) = self.surface.take() {
            surface.destroy();
        }
    }

    pub(super) fn set(
        &mut self,
        mouse: &WlPointer,
        serial: u32,
        cursor: MouseCursor,
        scale: i32,
        conn: &Connection,
        compositor: &WlCompositor,
        shm: &WlShm,
        qh: &QueueHandle<State>,
    ) {
        // A new enter invalidates the cursor even if the desired shape is unchanged.
        let key = (serial, cursor, scale);
        if self.applied == Some(key) {
            return;
        }
        self.applied = Some(key);
        let Some((shape, names)) = shape(cursor) else {
            mouse.set_cursor(serial, None, 0, 0);
            return;
        };
        if let Some(device) = &self.device {
            device.set_shape(serial, shape);
            return;
        }

        let scale = if compositor.version() >= 3 { scale.max(1) } else { 1 };
        let theme = match self.themes.iter().position(|(s, _)| *s == scale) {
            Some(index) => &mut self.themes[index].1,
            None => {
                // CursorTheme::load would let XCURSOR_SIZE override the scaled size.
                let name = std::env::var("XCURSOR_THEME");
                let size = std::env::var("XCURSOR_SIZE")
                    .ok()
                    .and_then(|size| size.parse::<u32>().ok())
                    .unwrap_or(24);
                let Ok(theme) = CursorTheme::load_from_name(
                    conn,
                    shm.clone(),
                    name.as_deref().unwrap_or("default"),
                    size.saturating_mul(scale as u32),
                ) else {
                    return;
                };
                self.themes.push((scale, theme));
                &mut self.themes.last_mut().unwrap().1
            }
        };
        for name in names.iter().chain(&["left_ptr", "default"]) {
            let Some(icon) = theme.get_cursor(name) else { continue };
            let image = &icon[0];
            let (width, height) = image.dimensions();
            let (x, y) = image.hotspot();
            let surface = self.surface.get_or_insert_with(|| compositor.create_surface(qh, ()));
            // Themes provide the nearest size, not necessarily an integral
            // multiple of the requested scale as required by wl_surface.
            let mut scale = scale.min(width.min(height) as i32);
            while width % scale as u32 != 0 || height % scale as u32 != 0 {
                scale -= 1;
            }
            if surface.version() >= 3 {
                surface.set_buffer_scale(scale);
            }
            mouse.set_cursor(serial, Some(surface), x as i32 / scale, y as i32 / scale);
            surface.attach(Some(image), 0, 0);
            surface.damage(0, 0, width as i32 / scale, height as i32 / scale);
            surface.commit();
            break;
        }
    }
}

// CSS names first, followed by traditional Xcursor aliases for older themes.
fn shape(cursor: MouseCursor) -> Option<(Shape, &'static [&'static str])> {
    use MouseCursor::*;
    Some(match cursor {
        Hidden => return None,
        Default | Arrow => (Shape::Default, &[]),
        Crosshair => (Shape::Crosshair, &["crosshair", "cross"]),
        Hand => (Shape::Pointer, &["pointer", "hand2", "hand1"]),
        Move => (Shape::Move, &["move", "fleur"]),
        Text => (Shape::Text, &["text", "xterm"]),
        Wait => (Shape::Wait, &["wait", "watch"]),
        Help => (Shape::Help, &["help", "question_arrow"]),
        NotAllowed => (Shape::NotAllowed, &["not-allowed", "crossed_circle"]),
        Grab => (Shape::Grab, &["grab", "openhand"]),
        Grabbing => (Shape::Grabbing, &["grabbing", "closedhand"]),
        NResize => (Shape::NResize, &["n-resize", "top_side"]),
        NeResize => (Shape::NeResize, &["ne-resize", "top_right_corner"]),
        EResize => (Shape::EResize, &["e-resize", "right_side"]),
        SeResize => (Shape::SeResize, &["se-resize", "bottom_right_corner"]),
        SResize => (Shape::SResize, &["s-resize", "bottom_side"]),
        SwResize => (Shape::SwResize, &["sw-resize", "bottom_left_corner"]),
        WResize => (Shape::WResize, &["w-resize", "left_side"]),
        NwResize => (Shape::NwResize, &["nw-resize", "top_left_corner"]),
        NsResize => (Shape::NsResize, &["ns-resize", "sb_v_double_arrow"]),
        NeswResize => (Shape::NeswResize, &["nesw-resize", "fd_double_arrow"]),
        EwResize => (Shape::EwResize, &["ew-resize", "sb_h_double_arrow"]),
        NwseResize => (Shape::NwseResize, &["nwse-resize", "bd_double_arrow"]),
        ColResize => (Shape::ColResize, &["col-resize", "split_h", "sb_h_double_arrow"]),
        RowResize => (Shape::RowResize, &["row-resize", "split_v", "sb_v_double_arrow"]),
    })
}
