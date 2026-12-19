#![allow(dead_code)]
#![allow(non_snake_case)]
#![allow(non_camel_case_types)]
use {
    crate::{
        windows::{
            core::{implement_decl, BOOL, HRESULT, Ref, Result},
            Win32::{
                UI::Shell::SHCreateStdEnumFmtEtc,
                System::{
                    Com::{
                        IDataObject_Impl,
                        IEnumFORMATETC,
                        IDataObject,
                        FORMATETC,
                        STGMEDIUM,
                        STGMEDIUM_0,
                        IAdviseSink,
                        IEnumSTATDATA,
                        DATADIR_GET,
                    },
                },
                Foundation::{
                    S_OK,
                    E_NOTIMPL,
                    OLE_E_ADVISENOTSUPPORTED,
                    DATA_S_SAMEFORMATETC,
                    DV_E_FORMATETC,
                    DV_E_DVASPECT,
                    DV_E_LINDEX,
                    DV_E_TYMED,
                    E_UNEXPECTED,
                },
            },
        },
        os::windows::dropfiles::*,
        event::DragItem,
    },
};

pub struct DragItemWindows(pub DragItem);
implement_decl! { impl DragItemWindows as pub DragItemWindows_Impl: [IDataObject] }

impl IDataObject_Impl for DragItemWindows_Impl {

    fn GetData(&self, pformatetc: *const FORMATETC) -> Result<STGMEDIUM> {
        self.QueryGetData(pformatetc).ok()?;
        let hglobal = create_hglobal_for_dragitem(&self.0).ok_or(E_UNEXPECTED)?;
        Ok(STGMEDIUM {
            tymed: FILE_DROP_FORMAT.tymed,
            u: STGMEDIUM_0 { hGlobal: hglobal },
            pUnkForRelease: std::mem::ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        let Some(format) = (unsafe { pformatetc.as_ref() }) else {
            return DV_E_FORMATETC;
        };
        if format.cfFormat != FILE_DROP_FORMAT.cfFormat {
            DV_E_FORMATETC
        } else if format.dwAspect != FILE_DROP_FORMAT.dwAspect {
            DV_E_DVASPECT
        } else if format.lindex != FILE_DROP_FORMAT.lindex {
            DV_E_LINDEX
        } else if format.tymed & FILE_DROP_FORMAT.tymed == 0 {
            DV_E_TYMED
        } else {
            S_OK
        }
    }

    fn GetCanonicalFormatEtc(&self, pformatetcin: *const FORMATETC, pformatetcout: *mut FORMATETC) -> HRESULT {

        // if no format was supplied, return DV_E_FORMATETC
        if pformatetcin.is_null() || pformatetcout.is_null() {
            return DV_E_FORMATETC
        }

        // just copy the format and zero the device pointer
        unsafe { 
            *pformatetcout = *pformatetcin;
            (*pformatetcout).ptd = std::ptr::null_mut();
        }

        DATA_S_SAMEFORMATETC
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        unsafe { SHCreateStdEnumFmtEtc(&[FILE_DROP_FORMAT]) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<'_, IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}
