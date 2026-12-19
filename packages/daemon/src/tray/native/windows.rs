use super::{Action, CONFIRM_LABEL, OPEN_LABEL, STOP_LABEL, icon};
use anyhow::Result;
use std::{cell::Cell, io, ptr, sync::LazyLock};
use windows_sys::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WAIT_FAILED, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, ChangeWindowMessageFilterEx, CreateIcon, CreatePopupMenu,
                CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow,
                DispatchMessageW, GetCursorPos, HICON, HMENU, MF_BYPOSITION, MF_GRAYED, MF_STRING,
                MSG, MSGFLT_ALLOW, MWMO_INPUTAVAILABLE, ModifyMenuW, MsgWaitForMultipleObjectsEx,
                PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT,
                RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TPM_BOTTOMALIGN,
                TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TrackPopupMenu, TranslateMessage,
                UnregisterClassW, WM_APP, WM_CLOSE, WM_LBUTTONUP, WM_NULL, WM_QUIT, WM_RBUTTONUP,
                WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
            },
        },
    },
    w,
};

const CLASS: *const u16 = w!("PassessionDaemonTray");
const ICON_MESSAGE: u32 = WM_APP + 1;
const OPEN: i32 = 1;
const STOP: i32 = 2;
const CONFIRM: i32 = 3;
static TASKBAR_CREATED: LazyLock<u32> =
    LazyLock::new(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) });

// The tray child has one window. Defer work to the pump, since Windows can
// call the window procedure reentrantly, including while tracking the menu.
thread_local! {
    static ADD_ICON: Cell<bool> = const { Cell::new(false) };
    static SHOW_MENU: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        ICON_MESSAGE => {
            if matches!(lparam as u32, WM_LBUTTONUP | WM_RBUTTONUP) {
                SHOW_MENU.set(true);
            }
        }
        WM_CLOSE => unsafe { PostQuitMessage(0) },
        _ if message == *TASKBAR_CREATED => ADD_ICON.set(true),
        _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
    0
}

fn create_icon() -> Result<HICON> {
    let (width, height, mut rgba) = icon()?;
    // CreateIcon takes BGRA pixels and a monochrome, word-aligned AND mask.
    let stride = width.div_ceil(16) as usize * 2;
    let mut mask = vec![0; stride * height as usize];
    for (y, row) in rgba.chunks_exact_mut(width as usize * 4).enumerate() {
        for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.swap(0, 2);
            if pixel[3] == 0 {
                mask[y * stride + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    let handle = unsafe {
        CreateIcon(
            ptr::null_mut(),
            width as i32,
            height as i32,
            1,
            32,
            mask.as_ptr(),
            rgba.as_ptr(),
        )
    };
    if handle.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    Ok(handle)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

pub(super) struct Tray {
    instance: HINSTANCE,
    data: NOTIFYICONDATAW,
    menu: HMENU,
}

impl Tray {
    pub(super) fn new(title: &str) -> Result<Self> {
        let instance = unsafe { GetModuleHandleW(ptr::null()) };
        if instance.is_null() || *TASKBAR_CREATED == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut tray = Self {
            instance,
            data: NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                uID: 1,
                uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                uCallbackMessage: ICON_MESSAGE,
                ..Default::default()
            },
            menu: ptr::null_mut(),
        };
        let mut tip = [0; 128];
        let mut remaining = &mut tip[..127]; // Reserve the trailing NUL.
        for ch in title.chars() {
            if ch.len_utf16() > remaining.len() {
                break;
            }
            ch.encode_utf16(remaining);
            remaining = &mut remaining[ch.len_utf16()..];
        }
        tray.data.szTip = tip;
        tray.data.hIcon = create_icon()?;
        unsafe {
            tray.menu = CreatePopupMenu();
            if tray.menu.is_null()
                || AppendMenuW(
                    tray.menu,
                    MF_GRAYED,
                    0,
                    wide(&title.replace('&', "&&")).as_ptr(),
                ) == 0
                || AppendMenuW(
                    tray.menu,
                    MF_STRING,
                    OPEN as usize,
                    wide(OPEN_LABEL).as_ptr(),
                ) == 0
                || AppendMenuW(
                    tray.menu,
                    MF_STRING,
                    STOP as usize,
                    wide(STOP_LABEL).as_ptr(),
                ) == 0
            {
                return Err(io::Error::last_os_error().into());
            }
            // A hidden top-level window receives Explorer's TaskbarCreated
            // broadcast; a message-only window would not.
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                CLASS,
                ptr::null(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                instance,
                ptr::null(),
            );
            if hwnd.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            tray.data.hWnd = hwnd;
            ChangeWindowMessageFilterEx(hwnd, *TASKBAR_CREATED, MSGFLT_ALLOW, ptr::null_mut());
            // Explorer may not have started yet. Keep listening for TaskbarCreated.
            Shell_NotifyIconW(NIM_ADD, &tray.data);
        }
        Ok(tray)
    }

    pub(super) fn set_armed(&self, armed: bool) -> Result<()> {
        let (id, label) = if armed {
            (CONFIRM, CONFIRM_LABEL)
        } else {
            (STOP, STOP_LABEL)
        };
        if unsafe {
            ModifyMenuW(
                self.menu,
                2,
                MF_BYPOSITION | MF_STRING,
                id as usize,
                wide(label).as_ptr(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn show_menu(&self) -> Option<Action> {
        let hwnd = self.data.hWnd;
        let mut point = POINT::default();
        let command = unsafe {
            if GetCursorPos(&mut point) == 0 {
                return None;
            }
            // Foreground ownership and the trailing message let outside clicks
            // dismiss the menu even on subsequent invocations.
            SetForegroundWindow(hwnd);
            let command = TrackPopupMenu(
                self.menu,
                TPM_BOTTOMALIGN | TPM_LEFTALIGN | TPM_NONOTIFY | TPM_RETURNCMD,
                point.x,
                point.y,
                0,
                hwnd,
                ptr::null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            command
        };
        match command {
            OPEN => Some(Action::Open),
            STOP => Some(Action::Stop),
            CONFIRM => Some(Action::Confirm),
            _ => None,
        }
    }

    pub(super) fn pump(&self) -> Result<Option<Action>> {
        unsafe {
            if MsgWaitForMultipleObjectsEx(0, ptr::null(), 200, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                == WAIT_FAILED
            {
                return Err(io::Error::last_os_error().into());
            }
            let mut message = MSG::default();
            // Limit each batch so a busy message queue cannot starve cancellation.
            for _ in 0..64 {
                if PeekMessageW(&mut message, ptr::null_mut(), 0, 0, PM_REMOVE) == 0 {
                    break;
                }
                if message.message == WM_QUIT {
                    return Ok(Some(Action::Quit));
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if ADD_ICON.take() {
                Shell_NotifyIconW(NIM_ADD, &self.data);
            }
        }
        Ok(if SHOW_MENU.take() {
            self.show_menu()
        } else {
            None
        })
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            if !self.data.hWnd.is_null() {
                Shell_NotifyIconW(NIM_DELETE, &self.data);
                DestroyWindow(self.data.hWnd);
            }
            if !self.menu.is_null() {
                DestroyMenu(self.menu);
            }
            if !self.data.hIcon.is_null() {
                DestroyIcon(self.data.hIcon);
            }
            UnregisterClassW(CLASS, self.instance);
        }
    }
}
