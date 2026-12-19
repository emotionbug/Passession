//! X11 CLIPBOARD transfers (ICCCM §2.5, §2.7.2). An INCR property is a
//! handshake, not text: each deletion acknowledges exactly one property.

use {
    super::x11_sys as x,
    std::{
        ffi::CStr,
        mem,
        os::raw::{c_int, c_long, c_ulong},
        ptr,
        rc::Rc,
        sync::{mpsc::{self, Receiver, Sender, SyncSender}, Mutex},
        thread::{self, ThreadId},
        time::{Duration, Instant},
    },
};

const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const WORKER_TIMEOUT: Duration = Duration::from_secs(5);

struct TextTargets {
    utf8: x::Atom,
    mime: [x::Atom; 2],
    string: x::Atom,
    text: x::Atom,
    plain: x::Atom,
    compound: x::Atom,
}

impl TextTargets {
    fn next(&self, target: x::Atom) -> Option<x::Atom> {
        let targets = [self.utf8, self.mime[0], self.mime[1], self.string, self.text, self.plain];
        targets.windows(2).find(|pair| pair[0] == target).map(|pair| pair[1])
    }
}

enum Payload {
    Text(crate::ClipboardContent),
    Png(Vec<u8>),
}

enum Request {
    Copy(Payload, Sender<Result<(), String>>),
    Read(Destination),
}

enum Destination {
    Window(x::Window),
    Text(Sender<Result<Option<String>, String>>),
    Png(Sender<Result<Option<Vec<u8>>, String>>),
}

impl Destination {
    fn deliver(self, bytes: Option<Vec<u8>>, latin1: bool) -> Option<(x::Window, String)> {
        // UTF-8 code points may span property boundaries. Only STRING is Latin-1.
        let text = |bytes: Vec<u8>| {
            if latin1 {
                Ok(bytes.into_iter().map(char::from).collect())
            } else {
                String::from_utf8(bytes).map_err(|e| e.to_string())
            }
        };
        match self {
            Self::Window(window) => {
                let text = text(bytes?).ok()?;
                return (!text.is_empty()).then_some((window, text));
            }
            Self::Text(reply) => { let _ = reply.send(bytes.map(text).transpose()); }
            Self::Png(reply) => { let _ = reply.send(Ok(bytes)); }
        }
        None
    }
}

struct Endpoint {
    ui: ThreadId,
    tx: SyncSender<(Instant, Request)>,
}

static CLIPBOARD: Mutex<Option<Endpoint>> = Mutex::new(None);

pub fn active() -> bool {
    CLIPBOARD.lock().unwrap().is_some()
}

// Only the X11 event loop touches Xlib. A worker can wait even when this
// process owns the selection: the loop services both ends of the transfer.
fn request<T>(make: impl FnOnce(Sender<Result<T, String>>) -> Request) -> Result<T, String> {
    let (tx, rx) = mpsc::channel();
    let deadline = Instant::now() + WORKER_TIMEOUT;
    {
        let guard = CLIPBOARD.lock().unwrap();
        let endpoint = guard.as_ref().ok_or("Clipboard unavailable: X11 is not active")?;
        if thread::current().id() == endpoint.ui {
            return Err("Use asynchronous clipboard operations on the window thread".into());
        }
        endpoint.tx.try_send((deadline, make(tx)))
            .map_err(|_| "X11 clipboard busy")?;
    }
    super::ui_wake::wake_ui();
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|e| format!("X11 clipboard: {e}"))?
}

pub fn copy_text(content: crate::ClipboardContent) -> Result<(), String> {
    request(|reply| Request::Copy(Payload::Text(content), reply))
}

pub fn copy_png(bytes: Vec<u8>) -> Result<(), String> {
    request(|reply| Request::Copy(Payload::Png(bytes), reply))
}

pub fn read_text() -> Result<Option<String>, String> {
    request(|reply| Request::Read(Destination::Text(reply)))
}

pub fn read_png() -> Result<Option<Vec<u8>>, String> {
    request(|reply| Request::Read(Destination::Png(reply)))
}

pub(super) struct Clipboard {
    display: *mut x::Display,
    selection: x::Atom,
    targets: x::Atom,
    text: TextTargets,
    html: x::Atom,
    png: x::Atom,
    incr: x::Atom,
    chunk_size: usize,
    requests: Receiver<(Instant, Request)>,
    owner_window: x::Window,
    owned: Option<Selection>,
    pastes: Vec<Paste>,
    sends: Vec<Transfer>,
}

struct Selection {
    owner: x::Window,
    target: x::Atom,
    bytes: Rc<Vec<u8>>,
    html: Option<Rc<Vec<u8>>>,
}

struct Paste {
    requestor: x::Window,
    destination: Destination,
    target: x::Atom,
    deadline: Instant,
    // None until SelectionNotify supplies an INCR marker.
    minimum_bytes: Option<usize>,
    bytes: Vec<u8>,
}

struct Transfer {
    requestor: x::Window,
    property: x::Atom,
    previous_mask: c_long,
    deadline: Instant,
    target: x::Atom,
    bytes: Rc<Vec<u8>>,
    offset: usize,
}

impl Transfer {
    // The deletion after the final data chunk still needs one empty reply.
    fn next_chunk(&mut self, limit: usize) -> &[u8] {
        let remaining = &self.bytes[self.offset..];
        let count = remaining.len().min(limit);
        self.offset += count;
        &remaining[..count]
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Progress {
    Waiting,
    Complete(Vec<u8>),
    Refused,
}

struct PropertyBuffer(*mut u8);

impl Drop for PropertyBuffer {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { x::XFree(self.0.cast()); }
        }
    }
}

impl Paste {
    fn append(&mut self, bytes: &[u8]) -> Progress {
        self.bytes.extend_from_slice(bytes);
        if let Some(minimum) = self.minimum_bytes {
            if !bytes.is_empty() {
                return Progress::Waiting;
            }
            if self.bytes.len() < minimum {
                return Progress::Refused;
            }
        }
        Progress::Complete(mem::take(&mut self.bytes))
    }

    fn accept_type(&mut self, kind: x::Atom, text: &TextTargets) -> bool {
        // TEXT requests negotiate the actual encoding with the first data property.
        // All following pages and INCR chunks must use the same encoding.
        if self.target == text.text {
            if ![text.string, text.utf8, text.compound].contains(&kind) {
                return false;
            }
            self.target = kind;
        }
        kind == self.target
    }

    unsafe fn read(&mut self, display: *mut x::Display, selection: x::Atom, incr: x::Atom, text: &TextTargets) -> Progress {
        let mut offset = 0;
        loop {
            if Instant::now() >= self.deadline {
                return Progress::Refused;
            }
            let (mut kind, mut format, mut count, mut after) = (0, 0, 0, 0);
            let mut data = PropertyBuffer(ptr::null_mut());
            // Offsets and lengths are in 32-bit words, but format-8 counts
            // are bytes. True deletes only when the last page has been read.
            let status = x::XGetWindowProperty(
                display, self.requestor, selection, offset, 65536,
                x::True as c_int, x::AnyPropertyType as x::Atom,
                &mut kind, &mut format, &mut count, &mut after, &mut data.0,
            );
            if status != 0 || (count != 0 && data.0.is_null()) {
                return Progress::Refused;
            }
            if kind == incr && self.minimum_bytes.is_none() && offset == 0 {
                if format != 32 || count > 1 || after != 0 {
                    return Progress::Refused;
                }
                // xclip sends an empty marker. Never allocate from a peer's
                // lower bound. Xlib expands format-32 elements to native longs.
                let hint = if count == 0 { 0 } else { *data.0.cast::<c_ulong>() as u32 };
                self.minimum_bytes = Some(hint as usize);
                return Progress::Waiting;
            }
            if format != 8 || !self.accept_type(kind, text) {
                return Progress::Refused;
            }
            if count == 0 {
                return if offset == 0 && after == 0 { self.append(&[]) } else { Progress::Refused };
            }
            let bytes = std::slice::from_raw_parts(data.0, count as usize);
            if after == 0 {
                return self.append(bytes);
            }
            if count % 4 != 0 {
                return Progress::Refused;
            }
            self.bytes.extend_from_slice(bytes);
            offset += (count / 4) as c_long;
        }
    }
}

unsafe fn compound_utf8(display: *mut x::Display, encoding: x::Atom, mut bytes: Vec<u8>) -> Option<Vec<u8>> {
    // Xlib text properties carry a trailing NUL outside the byte count.
    let nitems = bytes.len() as c_ulong;
    bytes.push(0);
    let property = x::XTextProperty { value: bytes.as_mut_ptr(), encoding, format: 8, nitems };
    let mut list = ptr::null_mut();
    let mut count = 0;
    if x::Xutf8TextPropertyToTextList(display, &property, &mut list, &mut count) < 0 {
        return None;
    }
    bytes.clear();
    if !list.is_null() {
        for i in 0..count {
            if i != 0 { bytes.push(0); }
            bytes.extend_from_slice(CStr::from_ptr(*list.add(i as usize)).to_bytes());
        }
        x::XFreeStringList(list);
    }
    Some(bytes)
}

unsafe fn clipboard_window(display: *mut x::Display) -> x::Window {
    let root = x::XRootWindow(display, x::XDefaultScreen(display));
    let mut attrs: x::XSetWindowAttributes = mem::zeroed();
    attrs.event_mask = x::PropertyChangeMask as c_long;
    x::XCreateWindow(
        display, root, 0, 0, 1, 1, 0, 0, x::InputOutput, ptr::null_mut(),
        x::CWEventMask as c_ulong, &mut attrs,
    )
}

impl Clipboard {
    pub(super) unsafe fn new(display: *mut x::Display) -> Self {
        // XMaxRequestSize counts words including ChangeProperty's six-word header.
        let chunk_size = (x::XMaxRequestSize(display) as usize - 6) * 4;
        let (tx, requests) = mpsc::sync_channel(16);
        *CLIPBOARD.lock().unwrap() = Some(Endpoint { ui: thread::current().id(), tx });
        let atom = |name: &CStr| x::XInternAtom(display, name.as_ptr(), 0);
        Self {
            display,
            selection: atom(c"CLIPBOARD"),
            targets: atom(c"TARGETS"),
            text: TextTargets {
                utf8: atom(c"UTF8_STRING"),
                mime: [atom(c"text/plain;charset=utf-8"), atom(c"text/plain;charset=UTF-8")],
                string: atom(c"STRING"),
                text: atom(c"TEXT"),
                plain: atom(c"text/plain"),
                compound: atom(c"COMPOUND_TEXT"),
            },
            html: atom(c"text/html"),
            png: atom(c"image/png"),
            incr: atom(c"INCR"),
            chunk_size,
            requests,
            owner_window: clipboard_window(display),
            owned: None,
            pastes: Vec::new(),
            sends: Vec::new(),
        }
    }

    pub(super) unsafe fn dispatch(&mut self) {
        while let Ok((deadline, request)) = self.requests.try_recv() {
            if deadline <= Instant::now() {
                continue;
            }
            let time = x::CurrentTime as x::Time;
            match request {
                Request::Copy(payload, reply) => {
                    let _ = reply.send(self.claim(payload, self.owner_window, time));
                }
                Request::Read(destination) => self.start_paste(destination, time, deadline),
            }
        }
    }

    pub(super) unsafe fn copy(&mut self, content: crate::ClipboardContent, window: x::Window, time: x::Time) {
        let _ = self.claim(Payload::Text(content), window, time);
    }

    unsafe fn claim(&mut self, payload: Payload, window: x::Window, time: x::Time) -> Result<(), String> {
        // An older keyboard timestamp can lose to a worker's CurrentTime claim.
        // Keep serving the previous selection until the server confirms the new owner.
        x::XSetSelectionOwner(self.display, self.selection, window, time);
        if x::XGetSelectionOwner(self.display, self.selection) != window {
            return Err("Failed to acquire the X11 clipboard".into());
        }
        let (target, (bytes, html)) = match payload {
            Payload::Text(content) => {
                let (text, html) = content.into_utf8(usize::MAX);
                (self.text.utf8, (text.into_bytes(), html))
            }
            Payload::Png(bytes) => (self.png, (bytes, None)),
        };
        self.owned = Some(Selection { owner: window, target, bytes: Rc::new(bytes), html: html.map(Rc::new) });
        Ok(())
    }

    pub(super) unsafe fn clear(&mut self, event: x::XSelectionClearEvent) {
        // Ownership may already have returned to the same window. Accepted
        // transfers retain their original value even after losing ownership.
        if event.selection == self.selection
            && self.owned.as_ref().is_some_and(|s| s.owner == event.window)
            && x::XGetSelectionOwner(self.display, self.selection) != event.window
        {
            self.owned = None;
        }
    }

    pub(super) unsafe fn paste(&mut self, destination: x::Window, time: x::Time) {
        self.start_paste(Destination::Window(destination), time, Instant::now() + IDLE_TIMEOUT);
    }

    unsafe fn start_paste(&mut self, destination: Destination, time: x::Time, deadline: Instant) {
        // One unmapped requestor per conversion keeps overlapping pastes
        // independent, including refusals (property None) and late chunks.
        let requestor = clipboard_window(self.display);
        let target = if matches!(destination, Destination::Png(_)) { self.png } else { self.text.utf8 };
        self.pastes.push(Paste {
            requestor, destination, target, deadline,
            minimum_bytes: None, bytes: Vec::new(),
        });
        x::XConvertSelection(self.display, self.selection, target, self.selection, requestor, time);
    }

    pub(super) unsafe fn notify(&mut self, event: x::XSelectionEvent) -> Option<(x::Window, String)> {
        if event.selection != self.selection {
            return None;
        }
        let index = self.pastes.iter().position(|p| {
            p.requestor == event.requestor && p.target == event.target && p.minimum_bytes.is_none()
        })?;
        if self.pastes[index].deadline <= Instant::now() {
            self.remove_paste(index);
            return None;
        }
        if event.property != self.selection {
            // None is a refusal. Older owners may only export STRING or a MIME target.
            if let Some(next) = self.text.next(event.target) {
                self.pastes[index].target = next;
                x::XConvertSelection(self.display, self.selection, next, self.selection, event.requestor, event.time);
                return None;
            }
            return self.finish(index, None);
        }
        self.receive(index)
    }

    pub(super) unsafe fn property(&mut self, event: x::XPropertyEvent) -> Option<(x::Window, String)> {
        match event.state {
            x::PropertyNewValue if event.atom == self.selection => {
                // Ignore the initial NewValue that precedes SelectionNotify.
                let index = self.pastes.iter().position(|p| p.requestor == event.window && p.minimum_bytes.is_some())?;
                self.receive(index)
            }
            x::PropertyDelete => {
                if let Some(index) = self.send_index(event.window, event.atom) {
                    self.send_chunk(index);
                }
                None
            }
            _ => None,
        }
    }

    unsafe fn receive(&mut self, index: usize) -> Option<(x::Window, String)> {
        let paste = &mut self.pastes[index];
        match paste.read(self.display, self.selection, self.incr, &self.text) {
            Progress::Waiting => {
                // Only keyboard pastes use an idle timeout. Worker deadlines
                // are absolute even if the owner continually sends more data.
                if matches!(paste.destination, Destination::Window(_)) {
                    paste.deadline = Instant::now() + IDLE_TIMEOUT;
                }
                None
            }
            Progress::Complete(bytes) => self.finish(index, Some(bytes)),
            Progress::Refused => self.finish(index, None),
        }
    }

    unsafe fn finish(&mut self, index: usize, bytes: Option<Vec<u8>>) -> Option<(x::Window, String)> {
        let paste = self.remove_paste(index);
        let bytes = if paste.target == self.text.compound {
            bytes.and_then(|bytes| compound_utf8(self.display, paste.target, bytes))
        } else {
            bytes
        };
        paste.destination.deliver(bytes, paste.target == self.text.string)
    }

    unsafe fn remove_paste(&mut self, index: usize) -> Paste {
        let paste = self.pastes.swap_remove(index);
        self.sends.retain(|s| s.requestor != paste.requestor);
        x::XDestroyWindow(self.display, paste.requestor);
        paste
    }

    pub(super) unsafe fn request(&mut self, request: x::XSelectionRequestEvent) {
        let window = request.requestor;
        let property = if request.property == 0 { request.target } else { request.property };
        if let Some(index) = self.send_index(window, property) {
            self.stop_send(index);
        }
        let accepted = self.convert(request, property);
        let mut reply = x::XEvent {
            xselection: x::XSelectionEvent {
                type_: x::SelectionNotify as c_int, serial: 0, send_event: 0, display: self.display,
                requestor: window, selection: request.selection, target: request.target,
                property: if accepted { property } else { 0 }, time: request.time,
            },
        };
        if !checked(self.display, || {
            x::XSendEvent(self.display, window, 0, 0, &mut reply);
        }) {
            self.sends.retain(|s| s.requestor != window);
        }
    }

    unsafe fn convert(&mut self, request: x::XSelectionRequestEvent, property: x::Atom) -> bool {
        let Some(selection) = &self.owned else { return false };
        if request.selection != self.selection || request.owner != selection.owner {
            return false;
        }
        let display = self.display;
        let window = request.requestor;
        let targets = [
            self.targets, selection.target, self.text.mime[0], self.text.mime[1],
            self.text.plain, self.text.text, self.text.string, self.html,
        ];
        let targets = if selection.target == self.png {
            &targets[..2]
        } else if selection.html.is_some() {
            &targets[..]
        } else {
            &targets[..4]
        };
        if request.target == self.targets {
            return checked(display, || {
                x::XChangeProperty(
                    display, window, property, x::XA_ATOM, 32, x::PropModeReplace as c_int,
                    targets.as_ptr().cast(), targets.len() as c_int,
                );
            });
        }
        if !targets[1..].contains(&request.target) {
            return false;
        }
        // TEXT negotiates an encoding; STRING specifically requests Latin-1.
        // Encode the legacy representation only if a client actually asks.
        let target = if request.target == self.text.text { self.text.utf8 } else { request.target };
        let latin1;
        let bytes = if target == self.html {
            selection.html.as_ref().unwrap()
        } else if target == self.text.string && !selection.bytes.is_ascii() {
            let text = std::str::from_utf8(&selection.bytes).unwrap();
            latin1 = Rc::new(text.chars().map(|ch| u8::try_from(ch).unwrap_or(b'?')).collect());
            &latin1
        } else {
            &selection.bytes
        };
        if bytes.len() <= self.chunk_size {
            return write_bytes(display, window, property, target, bytes);
        }

        // XSelectInput replaces this client's whole mask. Preserve it across
        // concurrent conversions on different properties of the same window.
        let previous = self.sends.iter().find(|s| s.requestor == window).map(|s| s.previous_mask);
        let mut mask = previous;
        let size = bytes.len().min(u32::MAX as usize) as c_ulong;
        let success = checked(display, || {
            if previous.is_none() {
                let mut attrs = mem::MaybeUninit::uninit();
                if x::XGetWindowAttributes(display, window, attrs.as_mut_ptr()) == 0 {
                    return;
                }
                let original = attrs.assume_init().your_event_mask;
                mask = Some(original);
                x::XSelectInput(display, window, original | (x::PropertyChangeMask | x::StructureNotifyMask) as c_long);
            }
            // Xlib reads format-32 items from native longs, also on LP64.
            x::XChangeProperty(
                display, window, property, self.incr, 32, x::PropModeReplace as c_int,
                ptr::from_ref(&size).cast(), 1,
            );
        });
        let Some(previous_mask) = mask else { return false };
        if !success {
            if previous.is_none() {
                self.restore_mask(window, previous_mask);
            }
            return false;
        }
        self.sends.push(Transfer {
            requestor: window, property, previous_mask, target, bytes: Rc::clone(bytes),
            deadline: Instant::now() + IDLE_TIMEOUT, offset: 0,
        });
        true
    }

    fn send_index(&self, window: x::Window, property: x::Atom) -> Option<usize> {
        self.sends.iter().position(|s| s.requestor == window && s.property == property)
    }

    unsafe fn send_chunk(&mut self, index: usize) {
        let send = &mut self.sends[index];
        let (window, property, target) = (send.requestor, send.property, send.target);
        let chunk = send.next_chunk(self.chunk_size);
        if !write_bytes(self.display, window, property, target, chunk) || chunk.is_empty() {
            self.stop_send(index);
        } else {
            send.deadline = Instant::now() + IDLE_TIMEOUT;
        }
    }

    unsafe fn stop_send(&mut self, index: usize) {
        let send = self.sends.swap_remove(index);
        if !self.sends.iter().any(|s| s.requestor == send.requestor) {
            self.restore_mask(send.requestor, send.previous_mask);
        }
    }

    unsafe fn restore_mask(&self, window: x::Window, mask: c_long) {
        checked(self.display, || { x::XSelectInput(self.display, window, mask); });
    }

    pub(super) unsafe fn destroyed(&mut self, window: x::Window) {
        self.sends.retain(|s| s.requestor != window);
        if self.owned.as_ref().is_some_and(|s| s.owner == window) {
            self.owned = None;
        }
        for index in (0..self.pastes.len()).rev() {
            if matches!(self.pastes[index].destination, Destination::Window(w) if w == window) {
                self.remove_paste(index);
            }
        }
    }

    pub(super) fn disconnect(&mut self) {
        *CLIPBOARD.lock().unwrap() = None;
        while self.requests.try_recv().is_ok() {}
        self.owned = None;
        self.pastes.clear();
        self.sends.clear();
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pastes.iter().map(|p| p.deadline).chain(self.sends.iter().map(|s| s.deadline)).min()
    }

    pub(super) unsafe fn expire(&mut self, now: Instant) {
        for index in (0..self.pastes.len()).rev() {
            if self.pastes[index].deadline <= now {
                self.remove_paste(index);
            }
        }
        for index in (0..self.sends.len()).rev() {
            if self.sends[index].deadline <= now {
                self.stop_send(index);
            }
        }
    }
}

unsafe fn write_bytes(display: *mut x::Display, window: x::Window, property: x::Atom, target: x::Atom, bytes: &[u8]) -> bool {
    checked(display, || {
        x::XChangeProperty(
            display, window, property, target, 8, x::PropModeReplace as c_int,
            bytes.as_ptr(), bytes.len() as c_int,
        );
    })
}

// A foreign window can disappear between any two requests, even before we
// subscribe to DestroyNotify. Xlib's default handler exits on BadWindow.
// Trap only our requests and confirm storage before sending SelectionNotify.
struct ErrorTrap {
    display: usize,
    first: c_ulong,
    previous: x::XErrorHandler,
    failed: bool,
}

static TRAP: Mutex<Option<ErrorTrap>> = Mutex::new(None);

unsafe extern "C" fn clipboard_error(display: *mut x::Display, event: *mut x::XErrorEvent) -> c_int {
    let previous = {
        let mut trap = TRAP.lock().unwrap();
        let trap = trap.as_mut().unwrap();
        if trap.display == display as usize && (*event).serial >= trap.first {
            trap.failed = true;
            return 0;
        }
        trap.previous
    };
    previous(display, event)
}

unsafe fn checked(display: *mut x::Display, request: impl FnOnce()) -> bool {
    let first = x::XNextRequest(display);
    {
        let mut trap = TRAP.lock().unwrap();
        let previous = x::XSetErrorHandler(clipboard_error);
        *trap = Some(ErrorTrap { display: display as usize, first, previous, failed: false });
    }
    request();
    x::XSync(display, 0);
    let mut trap = TRAP.lock().unwrap();
    let trap = trap.as_mut().unwrap();
    x::XSetErrorHandler(trap.previous);
    trap.display = 0;
    !trap.failed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paste(minimum_bytes: Option<usize>) -> Paste {
        Paste {
            requestor: 1, destination: Destination::Window(2), target: 3, deadline: Instant::now(),
            minimum_bytes, bytes: Vec::new(),
        }
    }

    #[test]
    fn incremental_text_keeps_the_first_property_encoding() {
        let text = TextTargets { utf8: 1, mime: [2, 3], string: 4, text: 5, plain: 6, compound: 7 };
        let mut receiver = paste(Some(0));
        receiver.target = text.text;
        assert!(receiver.accept_type(text.string, &text));
        assert_eq!(receiver.append(b"caf\xe9"), Progress::Waiting);
        assert!(!receiver.accept_type(text.utf8, &text));
        assert!(receiver.accept_type(text.string, &text));
        let Progress::Complete(bytes) = receiver.append(&[]) else { panic!() };
        assert_eq!(receiver.destination.deliver(Some(bytes), receiver.target == text.string), Some((2, "café".into())));
    }

    #[test]
    fn normal_paste_preserves_nuls_and_rejects_incomplete_utf8() {
        let paste = |bytes: &[u8]| Destination::Window(2).deliver(Some(bytes.to_vec()), false);
        assert_eq!(paste(b"a\0b"), Some((2, "a\0b".into())));
        assert_eq!(paste(b"bad\xe2"), None);
        assert_eq!(paste(b""), None);
    }

    #[test]
    fn normal_paste_preserves_binary_data() {
        let mut receiver = paste(None);
        let bytes = b"\x89PNG\r\n\x1a\n\0\xff";
        assert_eq!(receiver.append(bytes), Progress::Complete(bytes.to_vec()));
    }

    #[test]
    fn incremental_paste_waits_for_terminator_even_after_size_hint() {
        let mut receiver = paste(Some(2));
        let text = "a한字";
        let bytes = text.as_bytes();
        assert_eq!(receiver.append(&bytes[..2]), Progress::Waiting);
        assert_eq!(receiver.append(&bytes[2..]), Progress::Waiting);
        assert_eq!(receiver.append(&[]), Progress::Complete(bytes.to_vec()));
    }

    #[test]
    fn incomplete_transfers_never_paste_a_valid_prefix() {
        let mut short = paste(Some(9));
        assert_eq!(short.append(b"prefix"), Progress::Waiting);
        assert_eq!(short.append(&[]), Progress::Refused);

        let mut invalid = paste(Some(0));
        assert_eq!(invalid.append(b"prefix\xf0"), Progress::Waiting);
        let Progress::Complete(bytes) = invalid.append(&[]) else { panic!() };
        assert_eq!(invalid.destination.deliver(Some(bytes), false), None);
    }

    #[test]
    fn simultaneous_requests_have_independent_offsets_and_empty_final_chunks() {
        let bytes = Rc::new("a한b".as_bytes().to_vec());
        let transfer = |property| Transfer {
            requestor: 1, property, previous_mask: 0, deadline: Instant::now(),
            target: 4, bytes: Rc::clone(&bytes), offset: 0,
        };
        let (mut first, mut second) = (transfer(2), transfer(3));
        assert_eq!(first.next_chunk(2), b"a\xed");
        assert_eq!(second.next_chunk(5), bytes.as_slice());
        assert_eq!(first.next_chunk(2), b"\x95\x9c");
        assert!(second.next_chunk(5).is_empty());
        assert_eq!(first.next_chunk(2), b"b");
        assert!(first.next_chunk(2).is_empty());
    }
}
