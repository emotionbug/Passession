use crate::action::PlatformError;
use objc2::{
    ClassType, msg_send,
    rc::{Retained, autoreleasepool},
};
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardTypeHTML,
    NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF,
};
use objc2_foundation::{NSData, NSDictionary, NSString};
use std::sync::Mutex;

// Don't interleave another worker's read or write between clearContents and setData.
fn with_pasteboard<T>(
    operation: impl FnOnce(&NSPasteboard) -> Result<T, PlatformError>,
) -> Result<T, PlatformError> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap();
    autoreleasepool(|_| {
        // Sessions without access to the pasteboard server can return nil
        // despite the nonnull annotation in AppKit.
        let board: Option<Retained<NSPasteboard>> =
            unsafe { msg_send![NSPasteboard::class(), generalPasteboard] };
        let board = board.ok_or_else(|| {
            PlatformError::native("Clipboard unavailable: no general pasteboard.")
        })?;
        operation(&board)
    })
}

pub(super) fn copy_text(content: super::ClipboardContent) -> Result<(), PlatformError> {
    with_pasteboard(|board| {
        let (text, html) = content.into_utf8(usize::MAX);
        let string = NSString::from_str(&text);
        board.clearContents();
        if let Some(html) = html {
            let data = NSData::with_bytes(&html);
            if !board.setData_forType(Some(&data), unsafe { NSPasteboardTypeHTML }) {
                return Err(PlatformError::native("Failed to write clipboard HTML."));
            }
        }
        if !board.setString_forType(&string, unsafe { NSPasteboardTypeString }) {
            return Err(PlatformError::native("Failed to write clipboard text."));
        }
        Ok(())
    })
}

pub(super) fn read_text() -> Result<Option<String>, PlatformError> {
    with_pasteboard(|board| {
        // NSPasteboard.stringForType concatenates strings from multiple items.
        let items = board
            .pasteboardItems()
            .ok_or_else(|| PlatformError::native("NSPasteboard#pasteboardItems errored"))?;
        for item in items {
            if let Some(text) = item.stringForType(unsafe { NSPasteboardTypeString }) {
                return Ok(Some(text.to_string()));
            }
        }
        Ok(None)
    })
}

pub(super) fn copy_png(bytes: Vec<u8>) -> Result<(), PlatformError> {
    with_pasteboard(|board| {
        let data = NSData::with_bytes(&bytes);
        let tiff = NSBitmapImageRep::imageRepWithData(&data)
            .and_then(|image| image.TIFFRepresentation())
            .ok_or_else(|| PlatformError::native("Failed to convert clipboard image to TIFF."))?;
        board.clearContents();
        if !board.setData_forType(Some(&data), unsafe { NSPasteboardTypePNG })
            || !board.setData_forType(Some(&tiff), unsafe { NSPasteboardTypeTIFF })
        {
            return Err(PlatformError::native("Failed to write clipboard image."));
        }
        Ok(())
    })
}

pub(super) fn read_png() -> Result<Option<Vec<u8>>, PlatformError> {
    with_pasteboard(|board| {
        if let Some(data) = board.dataForType(unsafe { NSPasteboardTypePNG }) {
            return Ok(Some(data.to_vec()));
        }
        let Some(tiff) = board.dataForType(unsafe { NSPasteboardTypeTIFF }) else {
            return Ok(None);
        };
        let png = NSBitmapImageRep::imageRepWithData(&tiff)
            .and_then(|image| {
                // The empty properties dictionary requests default PNG encoding.
                unsafe {
                    image.representationUsingType_properties(
                        NSBitmapImageFileType::PNG,
                        &NSDictionary::new(),
                    )
                }
            })
            .ok_or_else(|| PlatformError::native("Failed to convert clipboard image to PNG."))?;
        Ok(Some(png.to_vec()))
    })
}
