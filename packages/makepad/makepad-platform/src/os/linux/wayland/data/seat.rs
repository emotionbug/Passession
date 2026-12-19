use super::super::{keyboard::Keyboard, pointer::Pointer, shell::Shell, Signal};
use super::{Drag, State};
use wayland_client::{
    protocol::{
        wl_data_device::WlDataDevice, wl_data_device_manager::WlDataDeviceManager,
        wl_data_offer::WlDataOffer, wl_data_source::WlDataSource, wl_registry::WlRegistry, wl_seat,
    },
    Connection, Dispatch, Proxy, QueueHandle,
};

pub(in crate::os::linux::wayland) struct Seat {
    pub name: u32,
    pub inner: wl_seat::WlSeat,
    pub keyboard: Keyboard,
    pub pointer: Pointer,
    caps: wl_seat::Capability,
    pub focused: bool,
    pub serial: Option<u32>,
    pub device: Option<WlDataDevice>,
    pub selection: Option<WlDataOffer>,
    pub source: Option<WlDataSource>,
    pub(super) drag: Option<Drag>,
}

impl Seat {
    pub fn new(registry: &WlRegistry, name: u32, version: u32, qh: &QueueHandle<State>) -> Self {
        Self {
            name,
            inner: registry.bind(name, version, qh, name),
            keyboard: Keyboard::default(),
            pointer: Pointer::default(),
            caps: wl_seat::Capability::empty(),
            focused: false,
            serial: None,
            device: None,
            selection: None,
            source: None,
            drag: None,
        }
    }

    pub fn bind(&mut self, manager: &WlDataDeviceManager, qh: &QueueHandle<State>) {
        self.device = Some(manager.get_data_device(&self.inner, qh, self.name));
    }

    pub fn update(&mut self, shell: &Shell, qh: &QueueHandle<State>, signals: &mut Vec<Signal>) {
        let available = self.caps.contains(wl_seat::Capability::Keyboard);
        if !available {
            self.focused = false;
        }
        self.keyboard.update(
            &self.inner,
            available,
            shell.text_input.as_ref(),
            self.name,
            qh,
            signals,
        );
        self.pointer.update(
            &self.inner,
            self.caps,
            shell.cursor_shape.as_ref(),
            self.name,
            qh,
            signals,
        );
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        if let Some(offer) = self.selection.take() {
            offer.destroy();
        }
        if let Some(source) = self.source.take() {
            source.destroy();
        }
        if let Some(device) = self.device.take() {
            if device.version() >= 2 {
                device.release();
            }
        }
        if self.inner.version() >= 5 {
            self.inner.release();
        }
    }
}

impl State {
    pub(in crate::os::linux::wayland) fn remove_seat(
        &mut self,
        name: u32,
        qh: &QueueHandle<State>,
    ) {
        if let Some(index) = self.seats.iter().position(|s| s.name == name) {
            let mut seat = self.seats.remove(index);
            seat.caps = wl_seat::Capability::empty();
            seat.update(&self.shell, qh, &mut self.signals);
        }
    }

    // set_selection needs a serial from the same seat. Keep the last active seat first.
    pub(in crate::os::linux::wayland) fn input(&mut self, name: u32, serial: u32) {
        if let Some(index) = self.seats.iter().position(|s| s.name == name) {
            self.seats.swap(0, index);
            self.seats[0].serial = Some(serial);
        }
    }
}

impl Dispatch<wl_seat::WlSeat, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_seat::WlSeat,
        event: wl_seat::Event,
        name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            if let Some(seat) = state.seats.iter_mut().find(|s| s.name == *name) {
                seat.caps = wl_seat::Capability::from_bits_truncate(capabilities.into());
                seat.update(&state.shell, qh, &mut state.signals);
            }
        }
    }
}
