//! Per-seat XKB state. Only wl_keyboard.modifiers changes the layout and masks;
//! feeding key transitions to XKB as well would apply locks and latches twice.
use crate::event::KeyModifiers;
use std::{
    ffi::{c_char, CString},
    fs::File,
    os::{fd::OwnedFd, unix::fs::FileExt},
};
use xkbcommon_dl::{
    self as xkb, xkb_compose_compile_flags::XKB_COMPOSE_COMPILE_NO_FLAGS,
    xkb_compose_state_flags::XKB_COMPOSE_STATE_NO_FLAGS, xkb_compose_status::*,
    xkb_context_flags::XKB_CONTEXT_NO_FLAGS, xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
    xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
};

pub(super) struct Keymap {
    api: &'static xkb::XkbCommon,
    map: *mut xkb::xkb_keymap,
    state: *mut xkb::xkb_state,
    compose: Option<Compose>,
}

struct Compose {
    api: &'static xkb::XkbCommonCompose,
    state: *mut xkb::xkb_compose_state,
}

impl Keymap {
    pub(super) fn load(fd: OwnedFd, size: u32) -> Option<Self> {
        let api = xkb::xkbcommon_option()?;
        // The compositor and client may share an open file description. Read
        // from offset zero without changing it or mapping a mutable file.
        let mut bytes = vec![0; size as usize];
        File::from(fd).read_exact_at(&mut bytes, 0).ok()?;
        let source = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
        unsafe {
            let context = (api.xkb_context_new)(XKB_CONTEXT_NO_FLAGS);
            if context.is_null() {
                return None;
            }
            let map = (api.xkb_keymap_new_from_buffer)(
                context,
                source.as_ptr().cast(),
                source.len(),
                XKB_KEYMAP_FORMAT_TEXT_V1,
                XKB_KEYMAP_COMPILE_NO_FLAGS,
            );
            if map.is_null() {
                (api.xkb_context_unref)(context);
                return None;
            }
            let state = (api.xkb_state_new)(map);
            if state.is_null() {
                (api.xkb_keymap_unref)(map);
                (api.xkb_context_unref)(context);
                return None;
            }
            let compose = Compose::new(context);
            (api.xkb_context_unref)(context);
            Some(Self { api, map, state, compose })
        }
    }

    pub(super) fn modifiers(&mut self, [down, latched, locked, group]: [u32; 4]) -> KeyModifiers {
        unsafe {
            (self.api.xkb_state_update_mask)(self.state, down, latched, locked, 0, 0, group);
            let active = |name: &[u8]| {
                (self.api.xkb_state_mod_name_is_active)(
                    self.state,
                    name.as_ptr().cast(),
                    xkb::xkb_state_component::XKB_STATE_MODS_EFFECTIVE,
                ) > 0
            };
            KeyModifiers {
                shift: active(xkb::XKB_MOD_NAME_SHIFT),
                control: active(xkb::XKB_MOD_NAME_CTRL),
                alt: active(xkb::XKB_MOD_NAME_ALT),
                logo: active(xkb::XKB_MOD_NAME_LOGO),
            }
        }
    }

    pub(super) fn reset_compose(&mut self) {
        if let Some(compose) = &self.compose {
            unsafe { (compose.api.xkb_compose_state_reset)(compose.state) };
        }
    }

    pub(super) fn repeats(&self, key: u32) -> bool {
        unsafe { (self.api.xkb_keymap_key_repeats)(self.map, key + 8) != 0 }
    }

    pub(super) fn text(&mut self, key: u32, repeat: bool) -> Option<String> {
        // The XKB keycode space reserves 0..8, unlike evdev.
        let code = key + 8;
        unsafe {
            if let Some(Compose { api, state }) = self.compose.as_ref() {
                if !repeat {
                    let sym = (self.api.xkb_state_key_get_one_sym)(self.state, code);
                    (api.xkb_compose_state_feed)(*state, sym);
                }
                match (api.xkb_compose_state_get_status)(*state) {
                    XKB_COMPOSE_COMPOSING => return None,
                    XKB_COMPOSE_COMPOSED => {
                        let text = utf8(|buf, len| (api.xkb_compose_state_get_utf8)(*state, buf, len));
                        (api.xkb_compose_state_reset)(*state);
                        return text;
                    }
                    XKB_COMPOSE_CANCELLED => {
                        (api.xkb_compose_state_reset)(*state);
                        return None;
                    }
                    XKB_COMPOSE_NOTHING => {}
                }
            }
            utf8(|buf, len| (self.api.xkb_state_key_get_utf8)(self.state, code, buf, len))
        }
    }
}

impl Compose {
    unsafe fn new(context: *mut xkb::xkb_context) -> Option<Self> {
        let api = xkb::xkbcommon_compose_option()?;
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .find_map(|name| std::env::var(name).ok().filter(|s| !s.is_empty()));
        let locale = CString::new(locale.as_deref().unwrap_or("C")).ok()?;
        let table = (api.xkb_compose_table_new_from_locale)(
            context,
            locale.as_ptr(),
            XKB_COMPOSE_COMPILE_NO_FLAGS,
        );
        if table.is_null() {
            return None;
        }
        let state = (api.xkb_compose_state_new)(table, XKB_COMPOSE_STATE_NO_FLAGS);
        (api.xkb_compose_table_unref)(table);
        (!state.is_null()).then(|| Self { api, state })
    }
}

impl Drop for Compose {
    fn drop(&mut self) {
        unsafe { (self.api.xkb_compose_state_unref)(self.state) }
    }
}

impl Drop for Keymap {
    fn drop(&mut self) {
        unsafe {
            (self.api.xkb_state_unref)(self.state);
            (self.api.xkb_keymap_unref)(self.map);
        }
    }
}

// Both APIs return the full byte count excluding the terminating NUL. Keep
// ordinary keys on the stack but don't truncate multi-character compose rules.
fn utf8(read: impl Fn(*mut c_char, usize) -> i32) -> Option<String> {
    let mut buf = [0u8; 32];
    let len = usize::try_from(read(buf.as_mut_ptr().cast(), buf.len())).ok()?;
    if len < buf.len() {
        if len == 0 || buf[0].is_ascii_control() {
            return None;
        }
        return std::str::from_utf8(&buf[..len]).ok().map(str::to_owned);
    }
    let mut full = vec![0u8; len + 1];
    read(full.as_mut_ptr().cast(), full.len());
    full.truncate(len);
    String::from_utf8(full).ok()
}
