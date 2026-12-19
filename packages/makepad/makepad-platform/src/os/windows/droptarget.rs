#![allow(dead_code)]
#![allow(non_snake_case)]
#![allow(non_camel_case_types)]
use {
    std::sync::{Arc, Mutex},
    crate::{
        event::DragItem,
        windows::{
            core::{implement_decl, Ref, Result},
            Win32::{
                System::{
                    Ole::{
                        IDropTarget,
                        DROPEFFECT,
                        DROPEFFECT_NONE,
                        IDropTarget_Impl,
                    },
                    Com::IDataObject,
                    SystemServices::MODIFIERKEYS_FLAGS,
                },
                Foundation::{
                    WPARAM,
                    LPARAM,
                    HWND,
                    POINTL,
                },
                UI::WindowsAndMessaging::{
                    WM_USER,
                    SendMessageW,
                },
            },
        },
        os::windows::{
            dropfiles::*,
        },
    },
};

// PSESS: upstream carried exactly one file (a multi-file drop was discarded in DragEnter,
// so nothing was ever delivered for it) and never wrote the drop effect back: the source
// kept showing "allowed" wherever the pointer was, and received its own allowed effects
// (possibly "move") as the result of the drop. Every message now carries all files, and
// the window procedure's result is the effect the widgets chose.

/// The `DROPEFFECT` in each message is what the drag source allows.
#[derive(Clone)]
pub enum DropTargetMessage {
    Enter(MODIFIERKEYS_FLAGS,POINTL,DROPEFFECT,Arc<Vec<DragItem>>),
    Leave,
    Over(MODIFIERKEYS_FLAGS,POINTL,DROPEFFECT,Arc<Vec<DragItem>>),
    Drop(MODIFIERKEYS_FLAGS,POINTL,DROPEFFECT,Vec<DragItem>),
}

// This uses WM_USER to send user messages back to the message queue of the window; careful when using WM_USER elsewhere
pub const WM_DROPTARGET: u32 = WM_USER + 0;

struct Drag {
    items: Arc<Vec<DragItem>>,
    effect: DROPEFFECT,
}

pub struct DropTarget {
    // Opaque window handle for SendMessageW, never dereferenced by the COM callback.
    hwnd: usize,
    drag: Mutex<Option<Drag>>,
}
implement_decl! { impl DropTarget as pub DropTarget_Impl: [IDropTarget] }

/// The files of a drag (`CF_HDROP`); empty when it carries none.
fn drag_items_from_data_object(data_object: &IDataObject) -> Vec<DragItem> {
    match unsafe { data_object.GetData(&FILE_DROP_FORMAT) } {
        Ok(medium) => convert_medium_to_dragitems(medium),
        Err(_) => Vec::new(),
    }
}

impl DropTarget {
    pub(super) fn new(hwnd: HWND) -> Self {
        Self { hwnd: hwnd.0 as usize, drag: Mutex::new(None) }
    }

    /// Hands the message to the window and returns its answer: the drop effect the
    /// widgets chose for Enter/Over, nonzero for a Drop a widget took.
    fn send(&self, message: DropTargetMessage) -> isize {
        let param = Box::new(message);
        let result = unsafe { SendMessageW(
            HWND(self.hwnd as *mut _),
            WM_DROPTARGET,
            Some(WPARAM(0)),
            Some(LPARAM(Box::into_raw(param) as isize))
        ) };
        result.0
    }

    fn answer(pdweffect: *mut DROPEFFECT, effect: DROPEFFECT) {
        if !pdweffect.is_null() {
            unsafe { *pdweffect = effect };
        }
    }

    fn allowed(pdweffect: *mut DROPEFFECT) -> DROPEFFECT {
        if pdweffect.is_null() { DROPEFFECT_NONE } else { unsafe { *pdweffect } }
    }
}

// IDropTarget implementation for DropTarget, which sends WM_DROPTARGET messages to the window as they appear

impl IDropTarget_Impl for DropTarget_Impl {

    fn DragEnter(&self, data: Ref<'_, IDataObject>, flags: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let items = data.as_ref().map(drag_items_from_data_object).unwrap_or_default();
        let answer = if items.is_empty() {
            *self.drag.lock().unwrap() = None;
            DROPEFFECT_NONE
        } else {
            let items = Arc::new(items);
            let result = self.send(DropTargetMessage::Enter(flags, *pt, DropTarget::allowed(effect), items.clone()));
            let effect = DROPEFFECT(result as u32);
            *self.drag.lock().unwrap() = Some(Drag { items, effect });
            effect
        };
        DropTarget::answer(effect, answer);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        *self.drag.lock().unwrap() = None;
        self.send(DropTargetMessage::Leave);
        Ok(())
    }

    fn DragOver(&self, flags: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        // Do not hold the lock across SendMessageW: it can re-enter the window procedure.
        let items = self.drag.lock().unwrap().as_ref().map(|drag| drag.items.clone());
        let mut answer = DROPEFFECT_NONE;
        if let Some(items) = items {
            let result = self.send(DropTargetMessage::Over(flags, *pt, DropTarget::allowed(effect), items));
            if let Some(drag) = self.drag.lock().unwrap().as_mut() {
                answer = DROPEFFECT(result as u32);
                drag.effect = answer;
            }
        }
        DropTarget::answer(effect, answer);
        Ok(())
    }

    fn Drop(&self, data: Ref<'_, IDataObject>, flags: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let items = data.as_ref().map(drag_items_from_data_object).unwrap_or_default();
        let last = self.drag.lock().unwrap().take().map_or(DROPEFFECT_NONE, |drag| drag.effect);
        let taken = if items.is_empty() {
            self.send(DropTargetMessage::Leave);
            false
        } else {
            self.send(DropTargetMessage::Drop(flags, *pt, DropTarget::allowed(effect), items)) != 0
        };
        DropTarget::answer(effect, if taken { last } else { DROPEFFECT_NONE });
        Ok(())
    }
}
