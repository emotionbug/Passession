mod cursor;

use super::{Signal, State};
use crate::{
    cursor::MouseCursor,
    event::{MouseButton, TouchState},
    makepad_math::{dvec2, DVec2},
};
use wayland_client::{
    protocol::{
        wl_compositor::WlCompositor, wl_pointer, wl_seat, wl_shm::WlShm, wl_surface::WlSurface,
        wl_touch,
    },
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;

pub(super) enum Event {
    Motion(DVec2),
    Leave,
    Button {
        button: MouseButton,
        pressed: bool,
        serial: u32,
        pos: DVec2,
    },
    Scroll {
        delta: DVec2,
        is_mouse: bool,
    },
    Touch {
        state: TouchState,
        uid: u64,
        pos: DVec2,
        cancelled: bool,
        serial: Option<u32>,
    },
}

#[derive(Default)]
pub(super) struct Pointer {
    mouse: Option<wl_pointer::WlPointer>,
    focus: Option<Focus>,
    cursor: cursor::Cursor,
    touch: Option<wl_touch::WlTouch>,
    contacts: Vec<Contact>,
}

struct Focus {
    surface: WlSurface,
    serial: u32,
    pos: DVec2,
    scroll: Scroll,
}

struct Contact {
    surface: WlSurface,
    id: i32,
    pos: DVec2,
}

impl Pointer {
    pub(super) fn update(
        &mut self,
        seat: &wl_seat::WlSeat,
        caps: wl_seat::Capability,
        manager: Option<&WpCursorShapeManagerV1>,
        name: u32,
        qh: &QueueHandle<State>,
        signals: &mut Vec<Signal>,
    ) {
        if caps.contains(wl_seat::Capability::Pointer) {
            let mouse = self.mouse.get_or_insert_with(|| seat.get_pointer(qh, name));
            self.cursor.bind(mouse, manager, qh);
        } else {
            if let Some(focus) = self.focus.take() {
                signals.push(Signal::Pointer(focus.surface, name, Event::Leave));
            }
            self.release_mouse();
        }
        if caps.contains(wl_seat::Capability::Touch) {
            self.touch.get_or_insert_with(|| seat.get_touch(qh, name));
        } else if let Some(touch) = self.touch.take() {
            self.cancel(name, signals);
            touch.release();
        }
    }

    fn release_mouse(&mut self) {
        if let Some(mouse) = self.mouse.take() {
            self.cursor.release();
            mouse.release();
        }
    }

    pub(super) fn focus(&self) -> Option<&WlSurface> {
        self.focus.as_ref().map(|focus| &focus.surface)
    }

    pub(super) fn forget(&mut self, surface: &WlSurface) {
        if self.focus() == Some(surface) {
            self.focus = None;
        }
        self.contacts.retain(|contact| &contact.surface != surface);
    }

    pub(super) fn cursor(
        &mut self,
        cursor: MouseCursor,
        scale: i32,
        conn: &Connection,
        compositor: &WlCompositor,
        shm: &WlShm,
        qh: &QueueHandle<State>,
    ) {
        if let (Some(mouse), Some(focus)) = (&self.mouse, &self.focus) {
            self.cursor.set(mouse, focus.serial, cursor, scale, conn, compositor, shm, qh);
        }
    }

    fn cancel(&mut self, name: u32, signals: &mut Vec<Signal>) {
        for contact in self.contacts.drain(..) {
            signals.push(contact.signal(name, TouchState::Stop, true, None));
        }
    }
}

impl Drop for Pointer {
    fn drop(&mut self) {
        self.release_mouse();
        if let Some(touch) = self.touch.take() {
            touch.release();
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, u32> for State {
    fn event(
        state: &mut Self,
        mouse: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        &name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_pointer::Event::*;
        let Some(seat) = state.seats.iter_mut().find(|seat| seat.name == name) else { return };
        let pointer = &mut seat.pointer;
        if pointer.mouse.as_ref() != Some(mouse) {
            return;
        }
        let event = match event {
            Enter { surface, serial, surface_x, surface_y } => {
                let pos = dvec2(surface_x, surface_y);
                pointer.focus = Some(Focus { surface, serial, pos, scroll: Scroll::default() });
                Event::Motion(pos)
            }
            Leave { surface, .. } => {
                if pointer.focus() == Some(&surface) {
                    pointer.focus = None;
                    state.signals.push(Signal::Pointer(surface, name, Event::Leave));
                }
                return;
            }
            Motion { surface_x, surface_y, .. } => {
                let Some(focus) = &mut pointer.focus else { return };
                focus.pos = dvec2(surface_x, surface_y);
                Event::Motion(focus.pos)
            }
            Button { serial, button, state: button_state, .. } => {
                if let (Some(focus), Some(button), WEnum::Value(button_state)) =
                    (&pointer.focus, mouse_button(button), button_state)
                {
                    let event = Event::Button {
                        button,
                        pressed: button_state == wl_pointer::ButtonState::Pressed,
                        serial,
                        pos: focus.pos,
                    };
                    state.signals.push(Signal::Pointer(focus.surface.clone(), name, event));
                }
                state.input(name, serial);
                return;
            }
            other => {
                let Some(focus) = &mut pointer.focus else { return };
                let Some(event) = focus.scroll.handle(other, mouse.version()) else { return };
                event
            }
        };
        if let Some(surface) = pointer.focus() {
            state.signals.push(Signal::Pointer(surface.clone(), name, event));
        }
    }
}

fn mouse_button(code: u32) -> Option<MouseButton> {
    // Linux input-event-codes: SIDE/EXTRA and BACK/FORWARD are distinct pairs.
    Some(match code {
        0x110 => MouseButton::PRIMARY,
        0x111 => MouseButton::SECONDARY,
        0x112 => MouseButton::MIDDLE,
        0x113 | 0x116 => MouseButton::BACK,
        0x114 | 0x115 => MouseButton::FORWARD,
        _ => return None,
    })
}

// Each axis can have several representations of the same movement. Prefer
// fine wheel units over detents, then fall back to surface-local distances.
#[derive(Default)]
struct Distance {
    pixels: f64,
    discrete: i32,
    value120: Option<f64>,
}

impl Distance {
    fn pixels(&self) -> f64 {
        match self.value120 {
            Some(value) => value * 40. / 120.,
            None if self.discrete != 0 => self.discrete as f64 * 40.,
            None => self.pixels,
        }
    }

    fn wheel(&self) -> bool {
        self.value120.is_some() || self.discrete != 0
    }
}

#[derive(Default)]
struct Scroll {
    x: Distance,
    y: Distance,
    wheel: bool,
}

impl Scroll {
    fn axis(&mut self, axis: WEnum<wl_pointer::Axis>) -> Option<&mut Distance> {
        match axis {
            WEnum::Value(wl_pointer::Axis::HorizontalScroll) => Some(&mut self.x),
            WEnum::Value(wl_pointer::Axis::VerticalScroll) => Some(&mut self.y),
            _ => None,
        }
    }

    fn handle(&mut self, event: wl_pointer::Event, version: u32) -> Option<Event> {
        use wl_pointer::{AxisSource as Source, Event::*};
        match event {
            AxisSource { axis_source } => {
                self.wheel = matches!(axis_source, WEnum::Value(Source::Wheel | Source::WheelTilt));
            }
            AxisDiscrete { axis, discrete } => self.axis(axis)?.discrete = discrete,
            AxisValue120 { axis, value120 } => {
                *self.axis(axis)?.value120.get_or_insert(0.) += value120 as f64;
            }
            Axis { axis, value, .. } => {
                self.axis(axis)?.pixels += value;
                if version < 5 {
                    return self.finish();
                }
            }
            Frame => return self.finish(),
            _ => {}
        }
        None
    }

    fn finish(&mut self) -> Option<Event> {
        let scroll = std::mem::take(self);
        let delta = dvec2(scroll.x.pixels(), scroll.y.pixels());
        (delta.x != 0. || delta.y != 0.).then_some(Event::Scroll {
            delta,
            is_mouse: scroll.wheel || scroll.x.wheel() || scroll.y.wheel(),
        })
    }
}

impl Contact {
    fn signal(&self, name: u32, state: TouchState, cancelled: bool, serial: Option<u32>) -> Signal {
        let event = Event::Touch {
            state,
            // IDs are local to wl_touch; Makepad's finger captures span seats.
            uid: (u64::from(name) << 32) | u64::from(self.id as u32),
            pos: self.pos,
            cancelled,
            serial,
        };
        Signal::Pointer(self.surface.clone(), name, event)
    }
}

impl Dispatch<wl_touch::WlTouch, u32> for State {
    fn event(
        state: &mut Self,
        touch: &wl_touch::WlTouch,
        event: wl_touch::Event,
        &name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_touch::Event::*;
        let Some(seat) = state.seats.iter_mut().find(|seat| seat.name == name) else { return };
        let pointer = &mut seat.pointer;
        if pointer.touch.as_ref() != Some(touch) {
            return;
        }
        match event {
            Down { serial, surface, id, x, y, .. } => {
                let contact = Contact { surface, id, pos: dvec2(x, y) };
                state.signals.push(contact.signal(name, TouchState::Start, false, Some(serial)));
                pointer.contacts.push(contact);
                state.input(name, serial);
            }
            Motion { id, x, y, .. } => {
                if let Some(contact) = pointer.contacts.iter_mut().find(|point| point.id == id) {
                    contact.pos = dvec2(x, y);
                    state.signals.push(contact.signal(name, TouchState::Move, false, None));
                }
            }
            Up { id, .. } => {
                if let Some(index) = pointer.contacts.iter().position(|point| point.id == id) {
                    let contact = pointer.contacts.swap_remove(index);
                    state.signals.push(contact.signal(name, TouchState::Stop, false, None));
                }
            }
            Cancel => pointer.cancel(name, &mut state.signals),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wl_pointer::{Axis::*, Event::*};

    #[test]
    fn wheel_frame_uses_the_finest_units_per_axis_once() {
        let mut scroll = Scroll::default();
        let x = WEnum::Value(HorizontalScroll);
        let y = WEnum::Value(VerticalScroll);
        for event in [
            AxisDiscrete { axis: y, discrete: -1 },
            AxisValue120 { axis: y, value120: -30 },
            Axis { time: 0, axis: y, value: -2.5 },
            AxisDiscrete { axis: x, discrete: 2 },
            Axis { time: 0, axis: x, value: 20. },
        ] {
            assert!(scroll.handle(event, 8).is_none());
        }
        let Some(Event::Scroll { delta, is_mouse }) = scroll.handle(Frame, 8) else { panic!() };
        assert!(is_mouse);
        assert_eq!(delta, dvec2(80., -10.));
        assert!(scroll.handle(Frame, 8).is_none());
    }

    #[test]
    fn smooth_scroll_preserves_subpixels_with_and_without_frames() {
        let mut scroll = Scroll::default();
        let axis = WEnum::Value(VerticalScroll);
        let motion = || Axis { time: 0, axis, value: 0.25 };
        let Some(Event::Scroll { delta, is_mouse }) = scroll.handle(motion(), 4) else { panic!() };
        assert!(!is_mouse);
        assert_eq!(delta.y, 0.25);
        assert!(scroll.handle(motion(), 5).is_none());
        assert!(scroll.handle(motion(), 5).is_none());
        let Some(Event::Scroll { delta, is_mouse }) = scroll.handle(Frame, 5) else { panic!() };
        assert!(!is_mouse);
        assert_eq!(delta.y, 0.5);
    }
}
