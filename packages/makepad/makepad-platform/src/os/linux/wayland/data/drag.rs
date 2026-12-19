use super::{formats, Completion, Formats, Pump, State, Transfer, URIS};
use crate::{event::DragItem, os::linux::x11::xdnd::file_paths_from_uri_list, thread::SignalToUI};
use std::sync::{mpsc::Sender, Arc, Mutex};
use wayland_client::{
    backend::ObjectId,
    protocol::{
        wl_data_device, wl_data_device_manager::DndAction, wl_data_offer::WlDataOffer,
        wl_surface::WlSurface,
    },
    Connection, Dispatch, Proxy, QueueHandle,
};

pub(super) struct Drag {
    offer: WlDataOffer,
    surface: WlSurface,
    x: f64,
    y: f64,
    // None while reading; an empty list after a failed pre-drop request.
    items: Option<Arc<Vec<DragItem>>>,
}

impl Drop for Drag {
    fn drop(&mut self) {
        self.offer.destroy();
    }
}

impl Drag {
    fn receive(&self, pump: &Pump, done: Sender<Completion>) {
        let offer = self.offer.id();
        pump.receive(
            &self.offer,
            URIS.into(),
            1024 * 1024,
            Box::new(move |result| {
                let items = match result {
                    Ok(bytes) => file_paths_from_uri_list(&bytes)
                        .into_iter()
                        .filter(|path| !path.contains('\0'))
                        .map(|path| DragItem::FilePath { path, internal_id: None })
                        .collect(),
                    Err(_) => Vec::new(),
                };
                let _ = done.send(Completion::Files { offer, items });
                SignalToUI::set_ui_signal();
            }),
        );
    }

    fn motion(&self, events: &mut Vec<Transfer>) {
        let Some(items) = &self.items else { return };
        let surface = &self.surface;
        if surface.is_alive() && !items.is_empty() {
            events.push(Transfer::Drag {
                surface: surface.clone(),
                x: self.x,
                y: self.y,
                items: items.clone(),
            });
        }
    }

    fn leave(&self, events: &mut Vec<Transfer>) {
        let surface = &self.surface;
        if surface.is_alive() {
            events.push(Transfer::Leave { surface: surface.clone() });
        }
    }

    fn finish(&self, items: Arc<Vec<DragItem>>, events: &mut Vec<Transfer>) {
        let surface = &self.surface;
        if !surface.is_alive() || items.is_empty() {
            return self.leave(events);
        }
        if self.offer.version() >= 3 {
            self.offer.finish();
        }
        events.push(Transfer::Drop { surface: surface.clone(), x: self.x, y: self.y, items });
    }
}

impl State {
    // An offer, not a raw surface address, identifies the read. A delayed
    // response after leave must never populate the next drag on that window.
    pub(super) fn files(&mut self, offer: ObjectId, items: Vec<DragItem>) {
        if let Some(index) = self.dropped.iter().position(|d| d.offer.id() == offer) {
            let drag = &mut self.dropped[index];
            if items.is_empty() && drag.items.is_none() {
                drag.items = Some(Arc::new(items));
                drag.receive(&self.pump, self.done.clone());
            } else {
                self.dropped.swap_remove(index).finish(Arc::new(items), &mut self.events);
            }
            return;
        }
        let mut active = self.seats.iter_mut().filter_map(|s| s.drag.as_mut());
        if let Some(drag) = active.find(|d| d.offer.id() == offer) {
            drag.items = Some(Arc::new(items));
            drag.motion(&mut self.events);
        }
    }

    fn drop_files(&mut self, drag: Drag) {
        // A destination must not finish a v3 offer with no selected action,
        // and importing an attachment must never authorize deleting the file.
        if drag.offer.version() >= 3 && !formats(&drag.offer).copy_action {
            return drag.leave(&mut self.events);
        }
        if let Some(items) = &drag.items {
            if !items.is_empty() {
                return drag.finish(items.clone(), &mut self.events);
            }
            // Some sources do not provide their data until the actual drop.
            drag.receive(&self.pump, self.done.clone());
        }
        self.dropped.push(drag);
    }
}

impl Dispatch<wl_data_device::WlDataDevice, u32> for State {
    wayland_client::event_created_child!(State, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, Mutex::new(Formats::default())),
    ]);

    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_data_device::Event;
        let Some(seat) = state.seats.iter_mut().find(|s| s.name == *name) else { return };
        match event {
            Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut seat.selection, id) {
                    old.destroy();
                }
            }
            Event::Enter { serial, surface, x, y, id: Some(offer) } => {
                if !formats(&offer).files || !surface.is_alive() {
                    offer.accept(serial, None);
                    offer.destroy();
                    return;
                }
                if offer.version() >= 3 {
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                }
                offer.accept(serial, Some(URIS.into()));
                let drag = Drag { offer, surface, x, y, items: None };
                drag.receive(&state.pump, state.done.clone());
                seat.drag = Some(drag);
            }
            Event::Motion { x, y, .. } => {
                if let Some(drag) = &mut seat.drag {
                    drag.x = x;
                    drag.y = y;
                    drag.motion(&mut state.events);
                }
            }
            Event::Leave => {
                if let Some(drag) = seat.drag.take() {
                    drag.leave(&mut state.events);
                }
            }
            Event::Drop => {
                if let Some(drag) = seat.drag.take() {
                    state.drop_files(drag);
                }
            }
            _ => {}
        }
    }
}
