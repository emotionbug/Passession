//! X11 CLIPBOARD transfers (ICCCM §2.5, §2.7.2). An INCR property is a
//! handshake, not text: each deletion acknowledges exactly one property.

use {
    super::x11_sys as x,
    std::{
        mem,
        os::raw::{c_int, c_long, c_ulong},
        ptr,
        rc::Rc,
        sync::Mutex,
        time::{Duration, Instant},
    },
};

const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Clipboard {
    display: *mut x::Display,
    selection: x::Atom,
    targets: x::Atom,
    utf8: x::Atom,
    incr: x::Atom,
    chunk_size: usize,
    owned: Option<(x::Window, Rc<String>)>,
    pastes: Vec<Paste>,
    sends: Vec<Transfer>,
}

struct Paste {
    requestor: x::Window,
    destination: x::Window,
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
    text: Rc<String>,
    offset: usize,
}

impl Transfer {
    // The deletion after the final data chunk still needs one empty reply.
    fn next_chunk(&mut self, limit: usize) -> &[u8] {
        let remaining = &self.text.as_bytes()[self.offset..];
        let count = remaining.len().min(limit);
        self.offset += count;
        &remaining[..count]
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Progress {
    Waiting,
    Complete(String),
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
        // UTF-8 code points may span property boundaries.
        match String::from_utf8(mem::take(&mut self.bytes)) {
            Ok(text) if !text.is_empty() => Progress::Complete(text),
            _ => Progress::Refused,
        }
    }

    unsafe fn read(&mut self, display: *mut x::Display, selection: x::Atom, utf8: x::Atom, incr: x::Atom) -> Progress {
        let mut offset = 0;
        loop {
            let (mut kind, mut format, mut count, mut after) = (0, 0, 0, 0);
            let mut data = PropertyBuffer(ptr::null_mut());
            // Offsets and lengths are in 32-bit words, but UTF8_STRING counts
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
            if kind != utf8 || format != 8 {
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

impl Clipboard {
    pub(super) unsafe fn new(display: *mut x::Display) -> Self {
        // XMaxRequestSize counts words including ChangeProperty's six-word header.
        let chunk_size = (x::XMaxRequestSize(display) as usize - 6) * 4;
        Self {
            display,
            selection: x::XInternAtom(display, c"CLIPBOARD".as_ptr(), 0),
            targets: x::XInternAtom(display, c"TARGETS".as_ptr(), 0),
            utf8: x::XInternAtom(display, c"UTF8_STRING".as_ptr(), 0),
            incr: x::XInternAtom(display, c"INCR".as_ptr(), 0),
            chunk_size,
            owned: None,
            pastes: Vec::new(),
            sends: Vec::new(),
        }
    }

    pub(super) unsafe fn copy(&mut self, text: String, window: x::Window, time: x::Time) {
        self.owned = Some((window, Rc::new(text)));
        x::XSetSelectionOwner(self.display, self.selection, window, time);
        x::XFlush(self.display);
    }

    pub(super) unsafe fn clear(&mut self, event: x::XSelectionClearEvent) {
        // Ownership may already have returned to the same window. Accepted
        // transfers retain their original value even after losing ownership.
        if event.selection == self.selection
            && self.owned.as_ref().is_some_and(|(owner, _)| *owner == event.window)
            && x::XGetSelectionOwner(self.display, self.selection) != event.window
        {
            self.owned = None;
        }
    }

    pub(super) unsafe fn paste(&mut self, destination: x::Window, time: x::Time) {
        // One unmapped requestor per conversion keeps overlapping pastes
        // independent, including refusals (property None) and late chunks.
        let root = x::XRootWindow(self.display, x::XDefaultScreen(self.display));
        let mut attrs: x::XSetWindowAttributes = mem::zeroed();
        attrs.event_mask = x::PropertyChangeMask as c_long;
        let requestor = x::XCreateWindow(
            self.display, root, 0, 0, 1, 1, 0, 0, x::InputOutput, ptr::null_mut(),
            x::CWEventMask as c_ulong, &mut attrs,
        );
        self.pastes.push(Paste {
            requestor, destination, deadline: Instant::now() + IDLE_TIMEOUT,
            minimum_bytes: None, bytes: Vec::new(),
        });
        x::XConvertSelection(self.display, self.selection, self.utf8, self.selection, requestor, time);
    }

    pub(super) unsafe fn notify(&mut self, event: x::XSelectionEvent) -> Option<(x::Window, String)> {
        if event.selection != self.selection || event.target != self.utf8 {
            return None;
        }
        let index = self.pastes.iter().position(|p| p.requestor == event.requestor && p.minimum_bytes.is_none())?;
        if event.property != self.selection {
            // None is a refusal, not a property we can pass to XGetWindowProperty.
            self.cancel_paste(index);
            return None;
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
        match paste.read(self.display, self.selection, self.utf8, self.incr) {
            Progress::Waiting => {
                paste.deadline = Instant::now() + IDLE_TIMEOUT;
                None
            }
            Progress::Complete(text) => {
                let destination = paste.destination;
                self.cancel_paste(index);
                Some((destination, text))
            }
            Progress::Refused => {
                self.cancel_paste(index);
                None
            }
        }
    }

    unsafe fn cancel_paste(&mut self, index: usize) {
        let paste = self.pastes.swap_remove(index);
        self.sends.retain(|s| s.requestor != paste.requestor);
        x::XDestroyWindow(self.display, paste.requestor);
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
        let Some((owner, text)) = &self.owned else { return false };
        if request.selection != self.selection || request.owner != *owner {
            return false;
        }
        let display = self.display;
        let window = request.requestor;
        if request.target == self.targets {
            let targets = [self.targets, self.utf8];
            return checked(display, || {
                x::XChangeProperty(
                    display, window, property, x::XA_ATOM, 32, x::PropModeReplace as c_int,
                    targets.as_ptr().cast(), targets.len() as c_int,
                );
            });
        }
        if request.target != self.utf8 {
            return false;
        }
        if text.len() <= self.chunk_size {
            return write_text(display, window, property, self.utf8, text.as_bytes());
        }

        // XSelectInput replaces this client's whole mask. Preserve it across
        // concurrent conversions on different properties of the same window.
        let previous = self.sends.iter().find(|s| s.requestor == window).map(|s| s.previous_mask);
        let mut mask = previous;
        let size = text.len().min(u32::MAX as usize) as c_ulong;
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
            requestor: window, property, previous_mask, text: Rc::clone(text),
            deadline: Instant::now() + IDLE_TIMEOUT, offset: 0,
        });
        true
    }

    fn send_index(&self, window: x::Window, property: x::Atom) -> Option<usize> {
        self.sends.iter().position(|s| s.requestor == window && s.property == property)
    }

    unsafe fn send_chunk(&mut self, index: usize) {
        let send = &mut self.sends[index];
        let (window, property) = (send.requestor, send.property);
        let chunk = send.next_chunk(self.chunk_size);
        if !write_text(self.display, window, property, self.utf8, chunk) || chunk.is_empty() {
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
        if self.owned.as_ref().is_some_and(|(owner, _)| *owner == window) {
            self.owned = None;
        }
        for index in (0..self.pastes.len()).rev() {
            if self.pastes[index].destination == window {
                self.cancel_paste(index);
            }
        }
    }

    pub(super) fn disconnect(&mut self) {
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
                self.cancel_paste(index);
            }
        }
        for index in (0..self.sends.len()).rev() {
            if self.sends[index].deadline <= now {
                self.stop_send(index);
            }
        }
    }
}

unsafe fn write_text(display: *mut x::Display, window: x::Window, property: x::Atom, utf8: x::Atom, bytes: &[u8]) -> bool {
    checked(display, || {
        x::XChangeProperty(
            display, window, property, utf8, 8, x::PropModeReplace as c_int,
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
            requestor: 1, destination: 2, deadline: Instant::now(),
            minimum_bytes, bytes: Vec::new(),
        }
    }

    #[test]
    fn normal_paste_preserves_nuls_and_rejects_incomplete_utf8() {
        let mut receiver = paste(None);
        assert_eq!(receiver.append(b"a\0b"), Progress::Complete("a\0b".into()));
        assert_eq!(receiver.append(b"bad\xe2"), Progress::Refused);
        assert_eq!(receiver.append(b""), Progress::Refused);
    }

    #[test]
    fn incremental_paste_waits_for_terminator_even_after_size_hint() {
        let mut receiver = paste(Some(2));
        let text = "a한字";
        let bytes = text.as_bytes();
        assert_eq!(receiver.append(&bytes[..2]), Progress::Waiting);
        assert_eq!(receiver.append(&bytes[2..]), Progress::Waiting);
        assert_eq!(receiver.append(&[]), Progress::Complete(text.into()));
    }

    #[test]
    fn incomplete_transfers_never_paste_a_valid_prefix() {
        let mut short = paste(Some(9));
        assert_eq!(short.append(b"prefix"), Progress::Waiting);
        assert_eq!(short.append(&[]), Progress::Refused);

        let mut invalid = paste(Some(0));
        assert_eq!(invalid.append(b"prefix\xf0"), Progress::Waiting);
        assert_eq!(invalid.append(&[]), Progress::Refused);
    }

    #[test]
    fn simultaneous_requests_have_independent_offsets_and_empty_final_chunks() {
        let text = Rc::new(String::from("a한b"));
        let transfer = |property| Transfer {
            requestor: 1, property, previous_mask: 0, deadline: Instant::now(),
            text: Rc::clone(&text), offset: 0,
        };
        let (mut first, mut second) = (transfer(2), transfer(3));
        assert_eq!(first.next_chunk(2), b"a\xed");
        assert_eq!(second.next_chunk(5), text.as_bytes());
        assert_eq!(first.next_chunk(2), b"\x95\x9c");
        assert!(second.next_chunk(5).is_empty());
        assert_eq!(first.next_chunk(2), b"b");
        assert!(first.next_chunk(2).is_empty());
    }
}
