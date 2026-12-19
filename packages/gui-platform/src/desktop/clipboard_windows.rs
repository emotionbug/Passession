use super::clipboard_dib as dib;
use crate::{
    action::PlatformError,
    image::{decode_png_rgba, encode_rgba_png, sniff_image_mime},
};
use std::{
    slice,
    sync::{Mutex, MutexGuard},
    thread,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
                OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
            },
            Memory::{
                GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
            },
            Ole::{CF_DIB, CF_DIBV5, CF_UNICODETEXT},
        },
        UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE, WS_OVERLAPPED},
    },
    core::{Error, PCWSTR, w},
};

fn native(error: Error) -> PlatformError {
    PlatformError::native(error.to_string())
}

fn registered_format(name: PCWSTR) -> Result<u32, PlatformError> {
    let format = unsafe { RegisterClipboardFormatW(name) };
    if format == 0 {
        return Err(native(Error::from_thread()));
    }
    Ok(format)
}

struct Clipboard {
    owner: Option<HWND>,
    _guard: MutexGuard<'static, ()>,
}

impl Clipboard {
    fn open(write: bool) -> Result<Self, PlatformError> {
        // EmptyClipboard needs an owner. A blocking worker has no active window;
        // a message-only window suffices since we publish all data immediately.
        let owner = if write {
            Some(
                unsafe {
                    CreateWindowExW(
                        Default::default(),
                        w!("STATIC"),
                        PCWSTR::null(),
                        WS_OVERLAPPED,
                        0,
                        0,
                        0,
                        0,
                        Some(HWND_MESSAGE),
                        None,
                        None,
                        None,
                    )
                }
                .map_err(native)?,
            )
        } else {
            None
        };
        static LOCK: Mutex<()> = Mutex::new(());
        let guard = LOCK.lock().unwrap();
        for attempt in 0..=5 {
            if unsafe { OpenClipboard(owner) }.is_ok() {
                let clipboard = Self {
                    owner,
                    _guard: guard,
                };
                if write {
                    unsafe { EmptyClipboard() }.map_err(native)?;
                }
                return Ok(clipboard);
            }
            // A clipboard monitor may briefly hold the system-wide lock.
            if attempt < 5 {
                thread::sleep(Duration::from_millis(5));
            }
        }
        if let Some(hwnd) = owner {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        Err(PlatformError::native(
            "The native clipboard is not accessible due to being held by another party.",
        ))
    }

    fn read<T>(
        &self,
        format: u32,
        decode: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>, PlatformError> {
        unsafe {
            if IsClipboardFormatAvailable(format).is_err() {
                return Ok(None);
            }
            let memory = HGLOBAL(GetClipboardData(format).map_err(native)?.0);
            let len = GlobalSize(memory);
            let ptr = GlobalLock(memory).cast::<u8>();
            if ptr.is_null() {
                return Err(native(Error::from_thread()));
            }
            let _lock = Locked(memory);
            // The system owns this block. Borrow only while locked and open.
            Ok(Some(decode(slice::from_raw_parts(ptr, len))))
        }
    }

    fn publish(&self, format: u32, data: Block) -> Result<(), PlatformError> {
        unsafe { SetClipboardData(format, Some(HANDLE(data.0.0))) }.map_err(native)?;
        std::mem::forget(data); // Windows owns the allocation on success.
        Ok(())
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
            if let Some(hwnd) = self.owner {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

struct Locked(HGLOBAL);

impl Drop for Locked {
    fn drop(&mut self) {
        // The final successful unlock returns zero too.
        unsafe {
            let _ = GlobalUnlock(self.0);
        }
    }
}

struct Block(HGLOBAL);

impl Block {
    fn new(size: usize, fill: impl FnOnce(&mut [u8])) -> Result<Self, PlatformError> {
        unsafe {
            let block = Self(GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size).map_err(native)?);
            let ptr = GlobalLock(block.0).cast::<u8>();
            if ptr.is_null() {
                return Err(native(Error::from_thread()));
            }
            let _lock = Locked(block.0);
            fill(slice::from_raw_parts_mut(ptr, size));
            Ok(block)
        }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalFree(Some(self.0));
        }
    }
}

pub(super) fn copy_text(content: super::ClipboardContent) -> Result<(), PlatformError> {
    let text = &content.text;
    let data = Block::new((text.encode_utf16().count() + 1) * 2, |bytes| {
        for (dst, unit) in bytes
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(text.encode_utf16())
        {
            *dst = unit.to_le_bytes();
        }
    })?;
    let html = if let Some(payload) = content.cf_html() {
        let format = registered_format(w!("HTML Format"))?;
        let block = Block::new(payload.len(), |bytes| {
            bytes.copy_from_slice(payload.as_bytes())
        })?;
        Some((format, block))
    } else {
        None
    };
    let clipboard = Clipboard::open(true)?;
    if let Some((format, block)) = html {
        clipboard.publish(format, block)?;
    }
    clipboard.publish(CF_UNICODETEXT.0.into(), data)
}

pub(super) fn read_text() -> Result<Option<String>, PlatformError> {
    Clipboard::open(false)?.read(CF_UNICODETEXT.0.into(), |bytes| {
        let units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .take_while(|&c| c != 0);
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    })
}

pub(super) fn copy_png(bytes: Vec<u8>) -> Result<(), PlatformError> {
    let format = registered_format(w!("PNG"))?;
    let (width, height, rgba) = decode_png_rgba(&bytes)?;
    let png = Block::new(bytes.len(), |out| out.copy_from_slice(&bytes))?;
    let bitmap = Block::new(dib::size(&rgba), |out| {
        dib::write(out, width, height, &rgba)
    })?;
    let clipboard = Clipboard::open(true)?;
    clipboard.publish(format, png)?;
    clipboard.publish(CF_DIBV5.0.into(), bitmap)
}

// GlobalSize includes allocator padding, which is not part of the PNG stream.
fn png_stream(bytes: &[u8]) -> Option<&[u8]> {
    let mut chunks = bytes.get(8..)?;
    loop {
        let size = u32::from_be_bytes(chunks.get(..4)?.try_into().ok()?) as usize;
        let next = chunks.get(size.checked_add(12)?..)?;
        if &chunks[4..8] == b"IEND" {
            let png = &bytes[..bytes.len() - next.len()];
            return (sniff_image_mime(png) == Some("image/png")).then_some(png);
        }
        chunks = next;
    }
}

pub(super) fn read_png() -> Result<Option<Vec<u8>>, PlatformError> {
    let clipboard = Clipboard::open(false)?;
    let png = clipboard.read(registered_format(w!("PNG"))?, |bytes| {
        png_stream(bytes).map(<[u8]>::to_vec)
    })?;
    if let Some(Some(bytes)) = png {
        return Ok(Some(bytes));
    }
    let mut invalid = png.is_some();
    for format in [CF_DIBV5, CF_DIB] {
        if let Some(image) = clipboard.read(format.0.into(), dib::decode)? {
            if let Some((width, height, rgba)) = image {
                drop(clipboard);
                return Ok(Some(encode_rgba_png(width, height, &rgba)?));
            }
            invalid = true;
        }
    }
    if invalid {
        return Err(PlatformError::invalid("Invalid PNG in the clipboard."));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_memory_padding_is_not_png_data() {
        let mut bytes = encode_rgba_png(1, 1, &[0, 1, 2, 3]).unwrap();
        let len = bytes.len();
        bytes.extend_from_slice(b"\0\xff\0");
        assert_eq!(png_stream(&bytes), Some(&bytes[..len]));
        assert_eq!(png_stream(&bytes[..len - 1]), None);
    }
}
