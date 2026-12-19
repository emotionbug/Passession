use super::{Drag, State};
use wayland_client::{
    protocol::{
        wl_data_device::WlDataDevice, wl_data_device_manager::WlDataDeviceManager,
        wl_data_offer::WlDataOffer, wl_data_source::WlDataSource, wl_keyboard, wl_pointer,
        wl_registry::WlRegistry, wl_seat, wl_touch,
    },
    Connection, Dispatch, Proxy, QueueHandle,
};

pub(super) struct Seat {
    pub name: u32,
    inner: wl_seat::WlSeat,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    touch: Option<wl_touch::WlTouch>,
    pub focused: bool,
    pub serial: Option<u32>,
    pub device: Option<WlDataDevice>,
    pub selection: Option<WlDataOffer>,
    pub source: Option<WlDataSource>,
    pub drag: Option<Drag>,
}

impl Seat {
    pub fn new(registry: &WlRegistry, name: u32, version: u32, qh: &QueueHandle<State>) -> Self {
        Self {
            name,
            inner: registry.bind(name, version, qh, name),
            keyboard: None,
            pointer: None,
            touch: None,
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

    fn capabilities(&mut self, caps: wl_seat::Capability, qh: &QueueHandle<State>) {
        use wl_seat::Capability;
        if caps.contains(Capability::Keyboard) {
            self.keyboard.get_or_insert_with(|| self.inner.get_keyboard(qh, self.name));
        } else if let Some(keyboard) = self.keyboard.take() {
            keyboard.release();
            self.focused = false;
        }
        if caps.contains(Capability::Pointer) {
            self.pointer.get_or_insert_with(|| self.inner.get_pointer(qh, self.name));
        } else if let Some(pointer) = self.pointer.take() {
            pointer.release();
        }
        if caps.contains(Capability::Touch) {
            self.touch.get_or_insert_with(|| self.inner.get_touch(qh, self.name));
        } else if let Some(touch) = self.touch.take() {
            touch.release();
        }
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
        if let Some(keyboard) = self.keyboard.take() {
            keyboard.release();
        }
        if let Some(pointer) = self.pointer.take() {
            pointer.release();
        }
        if let Some(touch) = self.touch.take() {
            touch.release();
        }
        if self.inner.version() >= 5 {
            self.inner.release();
        }
    }
}

impl State {
    // wl_data_device.set_selection requires a serial from the same seat.
    // Keep the most recently used seat first, even with multiple keyboards.
    fn input(&mut self, name: u32, serial: u32) {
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
                let mask = wl_seat::Capability::from_bits_truncate(capabilities.into());
                seat.capabilities(mask, qh);
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { serial, .. } => {
                state.input(*name, serial);
                if let Some(seat) = state.seats.iter_mut().find(|s| s.name == *name) {
                    seat.focused = true;
                }
            }
            wl_keyboard::Event::Leave { .. } => {
                // A switch between our surfaces need not re-announce the offer.
                if let Some(seat) = state.seats.iter_mut().find(|s| s.name == *name) {
                    seat.focused = false;
                }
            }
            wl_keyboard::Event::Key { serial, .. } => state.input(*name, serial),
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Button { serial, .. } = event {
            state.input(*name, serial);
        }
    }
}

impl Dispatch<wl_touch::WlTouch, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_touch::WlTouch,
        event: wl_touch::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_touch::Event::Down { serial, .. } = event {
            state.input(*name, serial);
        }
    }
}
