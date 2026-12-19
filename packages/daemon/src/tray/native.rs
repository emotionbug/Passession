use super::{CONFIRM_LABEL, Confirmation, OPEN_LABEL, STOP_LABEL, icon, open_app, request_stop};
use anyhow::Result;
use std::path::Path;
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
use macos::Tray;
#[cfg(windows)]
use windows::Tray;

#[derive(Clone, Copy)]
enum Action {
    Open,
    Stop,
    Confirm,
    #[cfg(windows)]
    Quit,
}

#[cfg(target_os = "macos")]
pub(super) fn interactive_session() -> bool {
    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SessionGetInfo(session: u32, id: *mut u32, attributes: *mut u32) -> i32;
    }

    const CALLER_SECURITY_SESSION: u32 = u32::MAX;
    const SESSION_HAS_GRAPHIC_ACCESS: u32 = 0x0010;
    let mut attributes = 0;
    // A service's login context cannot be changed by a GUI login elsewhere.
    let found = unsafe {
        SessionGetInfo(
            CALLER_SECURITY_SESSION,
            std::ptr::null_mut(),
            &mut attributes,
        ) == 0
    };
    found && attributes & SESSION_HAS_GRAPHIC_ACCESS != 0
}

#[cfg(windows)]
pub(super) fn interactive_session() -> bool {
    use windows_sys::Win32::{
        System::{
            RemoteDesktop::ProcessIdToSessionId,
            StationsAndDesktops::{
                GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
            },
        },
        UI::WindowsAndMessaging::WSF_VISIBLE,
    };

    let mut session = 0;
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 || session == 0 {
        return false;
    }
    let station = unsafe { GetProcessWindowStation() };
    let mut flags = USEROBJECTFLAGS::default();
    let visible = unsafe {
        !station.is_null()
            && GetUserObjectInformationW(
                station,
                UOI_FLAGS,
                (&mut flags as *mut USEROBJECTFLAGS).cast(),
                std::mem::size_of::<USEROBJECTFLAGS>() as u32,
                &mut 0,
            ) != 0
    };
    visible && flags.dwFlags & WSF_VISIBLE as u32 != 0
}

pub(super) fn run(home: &Path, title: &str, cancel: CancellationToken) -> Result<()> {
    #[cfg(target_os = "macos")]
    return objc2::rc::autoreleasepool(|_| event_loop(home, title, cancel));
    #[cfg(windows)]
    event_loop(home, title, cancel)
}

fn event_loop(home: &Path, title: &str, cancel: CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let tray = Tray::new(title)?;
    let mut confirmation = Confirmation::default();
    while !cancel.is_cancelled() {
        let action = tray.pump()?;
        if cancel.is_cancelled() {
            break;
        }
        if confirmation.expire() {
            tray.set_armed(false)?;
        }
        match action {
            Some(Action::Open) => runtime.block_on(open_app(home)),
            Some(Action::Stop) if confirmation.0.is_none() => {
                confirmation.arm();
                tray.set_armed(true)?;
            }
            Some(Action::Confirm) if confirmation.confirmed() => {
                request_stop()?;
                break;
            }
            #[cfg(windows)]
            Some(Action::Quit) => break,
            _ => {}
        }
    }
    Ok(())
}
