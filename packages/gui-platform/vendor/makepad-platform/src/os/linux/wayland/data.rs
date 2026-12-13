//! wl_data_device on winit's connection. All protocol objects and event
//! dispatch stay on the window thread. Desktop workers can request clipboard
//! service, but never borrow the display or keep it alive past shutdown.

mod drag;
mod pipes;
mod seat;

use crate::{event::DragItem, thread::SignalToUI, window::WindowId};
use drag::Drag;
use pipes::{Pump, MAX_BYTES, TIMEOUT};
use seat::Seat;
use std::{
    ffi::c_void,
    sync::{
        mpsc::{self, Receiver, Sender, SyncSender},
        Arc, Mutex,
    },
    thread::{self, ThreadId},
    time::Instant,
};
use wayland_client::{
    backend::{Backend, ObjectId, WaylandError},
    protocol::{
        wl_callback, wl_data_device_manager::WlDataDeviceManager, wl_data_offer, wl_data_source,
        wl_registry, wl_surface::WlSurface,
    },
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

pub enum Transfer {
    Drag { surface: usize, x: f64, y: f64, items: Arc<Vec<DragItem>> },
    Leave { surface: usize },
    Drop { surface: usize, x: f64, y: f64, items: Arc<Vec<DragItem>> },
    Paste { window: WindowId, focus: u64, text: String },
}

const TEXT: &[&str] = &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "TEXT"];
const PNG: &str = "image/png";
const URIS: &str = "text/uri-list";

#[derive(Clone, Copy)]
enum Format {
    Text,
    Png,
}

impl Format {
    fn types(self) -> &'static [&'static str] {
        match self {
            Self::Text => TEXT,
            Self::Png => &[PNG],
        }
    }
}

struct Payload {
    format: Format,
    bytes: Arc<Vec<u8>>,
}

type ReadReply = Box<dyn FnOnce(Result<Option<Vec<u8>>, String>) + Send>;

enum Request {
    Copy(Payload, Option<Sender<Result<(), String>>>),
    Read(Format, ReadReply),
}

#[derive(Clone)]
struct Endpoint {
    ui: ThreadId,
    tx: SyncSender<(Instant, Request)>,
}

static CLIPBOARD: Mutex<Option<Endpoint>> = Mutex::new(None);

pub fn active() -> bool {
    CLIPBOARD.lock().unwrap().is_some()
}

fn endpoint() -> Result<Endpoint, String> {
    CLIPBOARD.lock().unwrap().clone().ok_or_else(|| "Wayland clipboard unavailable".into())
}

impl Endpoint {
    fn post(&self, action: Request) -> Result<(), String> {
        self.tx
            .try_send((Instant::now() + TIMEOUT, action))
            .map_err(|_| "Wayland clipboard busy")?;
        SignalToUI::set_ui_signal();
        Ok(())
    }
}

// A menu action waits on its blocking worker; keyboard shortcuts must return
// immediately, since the selection owner may be this very event loop.
fn wait<T>(rx: Receiver<Result<T, String>>) -> Result<T, String> {
    rx.recv_timeout(TIMEOUT).map_err(|e| format!("Wayland clipboard: {e}"))?
}

fn copy(format: Format, bytes: Vec<u8>) -> Result<(), String> {
    if bytes.len() > MAX_BYTES {
        return Err("Wayland clipboard payload too large".into());
    }
    let payload = Payload { format, bytes: Arc::new(bytes) };
    let endpoint = endpoint()?;
    if thread::current().id() == endpoint.ui {
        return endpoint.post(Request::Copy(payload, None));
    }
    let (tx, rx) = mpsc::channel();
    endpoint.post(Request::Copy(payload, Some(tx)))?;
    wait(rx)
}

pub fn copy_text(text: String) -> Result<(), String> {
    copy(Format::Text, text.into_bytes())
}

pub fn copy_png(bytes: Vec<u8>) -> Result<(), String> {
    copy(Format::Png, bytes)
}

fn read(format: Format) -> Result<Option<Vec<u8>>, String> {
    let endpoint = endpoint()?;
    if thread::current().id() == endpoint.ui {
        return Err("Use asynchronous paste on the window thread".into());
    }
    let (tx, rx) = mpsc::channel();
    endpoint.post(Request::Read(
        format,
        Box::new(move |result| {
            let _ = tx.send(result);
        }),
    ))?;
    wait(rx)
}

fn text(mut bytes: Vec<u8>) -> Result<String, String> {
    // XWayland selections can include the terminating NUL.
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

pub fn read_text() -> Result<Option<String>, String> {
    read(Format::Text)?.map(text).transpose()
}

pub fn read_png() -> Result<Option<Vec<u8>>, String> {
    read(Format::Png)
}

enum Completion {
    Paste { window: WindowId, focus: u64, text: String },
    Files { offer: ObjectId, items: Vec<DragItem> },
}

struct State {
    pump: Pump,
    manager: Option<WlDataDeviceManager>,
    activation: Option<XdgActivationV1>,
    seats: Vec<Seat>,
    dropped: Vec<Drag>,
    events: Vec<Transfer>,
    done: Sender<Completion>,
}

pub struct Data {
    state: State,
    queue: EventQueue<State>,
    conn: Connection,
    requests: Receiver<(Instant, Request)>,
    completed: Receiver<Completion>,
}

impl Data {
    /// # Safety
    /// `display` must be winit's live wl_display. Create, use and drop this
    /// value on the window thread, before winit releases the display.
    pub unsafe fn new(display: *mut c_void) -> Result<Self, String> {
        let mut endpoint = CLIPBOARD.lock().unwrap();
        if endpoint.is_some() {
            return Err("Wayland clipboard already initialized".into());
        }
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let conn = Connection::from_backend(backend);
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        flush(&conn)?;
        let pump = Pump::new(conn.clone()).map_err(|e| e.to_string())?;
        let (tx, requests) = mpsc::sync_channel(16);
        let (done, completed) = mpsc::channel();
        let state = State {
            pump,
            manager: None,
            activation: None,
            seats: Vec::new(),
            dropped: Vec::new(),
            events: Vec::new(),
            done,
        };
        *endpoint = Some(Endpoint { ui: thread::current().id(), tx });
        Ok(Self { state, queue, conn, requests, completed })
    }

    /// # Safety
    /// `surface` is a live wl_surface on this display, held by the caller
    /// throughout this call. Never queue a bare surface pointer for later.
    pub unsafe fn activate(&self, surface: usize, token: String) -> Result<(), String> {
        let activation = self.state.activation.as_ref().ok_or("xdg_activation_v1 unavailable")?;
        if token.is_empty() || token.contains('\0') {
            return Err("Invalid Wayland activation token".into());
        }
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface as *mut _) }
            .map_err(|e| e.to_string())?;
        let target = WlSurface::from_id(&self.conn, id).map_err(|e| e.to_string())?;
        activation.activate(token, &target);
        flush(&self.conn)
    }

    pub fn paste(&self, window: WindowId, focus: u64) -> Result<(), String> {
        let done = self.state.done.clone();
        let reply: ReadReply =
            Box::new(move |result| match result.and_then(|bytes| bytes.map(text).transpose()) {
                Ok(Some(text)) => {
                    let _ = done.send(Completion::Paste { window, focus, text });
                    SignalToUI::set_ui_signal();
                }
                Ok(None) => {}
                Err(e) => eprintln!("Wayland paste: {e}"),
            });
        endpoint()?.post(Request::Read(Format::Text, reply))
    }

    pub fn drain(&mut self) -> impl Iterator<Item = Transfer> + '_ {
        match self.queue.dispatch_pending(&mut self.state) {
            Ok(0) => {}
            Ok(_) => self.state.pump.wake(),
            Err(e) => eprintln!("Wayland data dispatch: {e}"),
        }
        for (deadline, request) in self.requests.try_iter() {
            if deadline <= Instant::now() {
                continue;
            }
            match request {
                Request::Copy(payload, ack) => {
                    let result = self.state.publish(payload, &self.queue.handle());
                    if let Some(tx) = ack {
                        let _ = tx.send(result.and_then(|()| flush(&self.conn)));
                    } else if let Err(e) = result {
                        eprintln!("Wayland clipboard: {e}");
                    }
                }
                Request::Read(format, reply) => {
                    // A preceding set_selection may still be in the outgoing
                    // buffer. Wait for its offer without a blocking roundtrip.
                    self.conn.display().sync(
                        &self.queue.handle(),
                        PendingRead { format, reply: Mutex::new(Some(reply)) },
                    );
                }
            }
        }
        for event in self.completed.try_iter() {
            match event {
                Completion::Paste { window, focus, text } => {
                    self.state.events.push(Transfer::Paste { window, focus, text });
                }
                Completion::Files { offer, items } => self.state.files(offer, items),
            }
        }
        if let Err(e) = flush(&self.conn) {
            eprintln!("Wayland data flush: {e}");
        }
        self.state.events.drain(..)
    }
}

fn flush(conn: &Connection) -> Result<(), String> {
    match conn.flush() {
        Ok(()) => Ok(()),
        // winit also flushes this display before blocking.
        Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        CLIPBOARD.lock().unwrap().take();
        self.state.seats.clear();
        self.state.dropped.clear();
        if let Some(activation) = self.state.activation.take() {
            activation.destroy();
        }
        let _ = flush(&self.conn);
        // The pump joins before the last Connection and its private queue drop.
    }
}

impl State {
    fn publish(&mut self, payload: Payload, qh: &QueueHandle<Self>) -> Result<(), String> {
        let manager = self.manager.as_ref().ok_or("No Wayland data-device manager")?;
        let seat = self.seats.first_mut().ok_or("No Wayland seat")?;
        let device = seat.device.as_ref().ok_or("No Wayland data device")?;
        let serial = seat.serial.ok_or("No Wayland input serial")?;
        let types = payload.format.types();
        let source = manager.create_data_source(qh, payload);
        for &mime in types {
            source.offer(mime.to_owned());
        }
        device.set_selection(Some(&source), serial);
        if let Some(old) = seat.source.replace(source) {
            old.destroy();
        }
        Ok(())
    }
}

struct PendingRead {
    format: Format,
    reply: Mutex<Option<ReadReply>>,
}

impl Dispatch<wl_callback::WlCallback, PendingRead> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        pending: &PendingRead,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let reply = pending.reply.lock().unwrap().take().unwrap();
        let selection =
            state.seats.first().filter(|s| s.focused).and_then(|s| s.selection.as_ref());
        let Some(offer) = selection else { return reply(Ok(None)) };
        let Some(mime) = formats(offer).mime(pending.format) else { return reply(Ok(None)) };
        state.pump.receive(offer, mime, MAX_BYTES, Box::new(move |r| reply(r.map(Some))));
    }
}

impl Dispatch<wl_data_source::WlDataSource, Payload> for State {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        payload: &Payload,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                if payload.format.types().contains(&mime_type.as_str()) {
                    state.pump.send(fd, payload.bytes.clone());
                }
            }
            wl_data_source::Event::Cancelled => {
                for seat in &mut state.seats {
                    if seat.source.as_ref() == Some(source) {
                        seat.source.take();
                        source.destroy();
                    }
                }
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct Formats {
    text: Option<(usize, String)>,
    png: bool,
    files: bool,
    copy_action: bool,
}

impl Formats {
    fn add(&mut self, mime: String) {
        match mime.as_str() {
            PNG => self.png = true,
            URIS => self.files = true,
            _ => {
                if let Some(rank) = TEXT.iter().position(|m| mime.eq_ignore_ascii_case(m)) {
                    if self.text.as_ref().is_none_or(|(old, _)| rank < *old) {
                        self.text = Some((rank, mime));
                    }
                }
            }
        }
    }

    fn mime(&self, format: Format) -> Option<String> {
        match format {
            Format::Text => self.text.as_ref().map(|(_, mime)| mime.clone()),
            Format::Png => self.png.then(|| PNG.to_owned()),
        }
    }
}

fn formats(offer: &wl_data_offer::WlDataOffer) -> std::sync::MutexGuard<'_, Formats> {
    offer.data::<Mutex<Formats>>().unwrap().lock().unwrap()
}

impl Dispatch<wl_data_offer::WlDataOffer, Mutex<Formats>> for State {
    fn event(
        _: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        data: &Mutex<Formats>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_client::{protocol::wl_data_device_manager::DndAction, WEnum};
        match event {
            wl_data_offer::Event::Offer { mime_type } => data.lock().unwrap().add(mime_type),
            wl_data_offer::Event::Action { dnd_action } => {
                data.lock().unwrap().copy_action = dnd_action == WEnum::Value(DndAction::Copy);
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(State: WlDataDeviceManager);
wayland_client::delegate_noop!(State: XdgActivationV1);

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } => match interface.as_str() {
                "xdg_activation_v1" => state.activation = Some(registry.bind(name, 1, qh, ())),
                "wl_data_device_manager" => {
                    let manager =
                        registry.bind::<WlDataDeviceManager, _, _>(name, version.min(3), qh, ());
                    for seat in &mut state.seats {
                        seat.bind(&manager, qh);
                    }
                    state.manager = Some(manager);
                }
                "wl_seat" if version >= 3 => {
                    let mut seat = Seat::new(registry, name, version.min(5), qh);
                    if let Some(manager) = &state.manager {
                        seat.bind(manager, qh);
                    }
                    state.seats.push(seat);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                state.seats.retain(|seat| seat.name != name);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_offer_keeps_preferred_utf8_spelling_and_png_independent() {
        let mut formats = Formats::default();
        for mime in ["TEXT", PNG, "text/plain;charset=UTF-8", "text/plain", "UTF8_STRING"] {
            formats.add(mime.into());
        }
        assert_eq!(formats.mime(Format::Text).as_deref(), Some("text/plain;charset=UTF-8"));
        assert_eq!(formats.mime(Format::Png).as_deref(), Some(PNG));
    }

    #[test]
    fn clipboard_does_not_paste_invalid_utf8_or_a_terminal_nul() {
        assert_eq!(text("한글\n\0".into()).unwrap(), "한글\n");
        assert!(text(vec![0xed, 0x95]).is_err());
    }
}
