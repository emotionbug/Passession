#![allow(dead_code)]
#![allow(non_snake_case)]
#![allow(non_camel_case_types)]
use crate::{
    windows::{
        core::{implement, BOOL, HRESULT},
        Win32::{
            System::{
                Ole::{
                    IDropSource,
                    IDropSource_Impl,
                    DROPEFFECT,
                },
                SystemServices::{
                    MODIFIERKEYS_FLAGS,
                    MK_LBUTTON,
                },
            },
            Foundation::{
                S_OK,
                DRAGDROP_S_DROP,
                DRAGDROP_S_USEDEFAULTCURSORS,
            },
        },
    },
};

#[implement(IDropSource)]
pub struct DropSource { }

// IDropSource implementation for DropSource, which validates a drop on left mouse button up

impl IDropSource_Impl for DropSource_Impl {

    fn QueryContinueDrag(&self, _: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {

        // if the left mousebutton is not pressed anymore, drop that item
        if (grfkeystate & MK_LBUTTON) == MODIFIERKEYS_FLAGS(0) {
            DRAGDROP_S_DROP
        }

        else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {

        DRAGDROP_S_USEDEFAULTCURSORS
    }
}
