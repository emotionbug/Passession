//! `crate::native` for Linux, macOS and Windows.

use super::os;
use crate::{
    NotificationRequest,
    action::*,
    image::sniff_image_mime,
    platform::{Capabilities, Completion, PickFilesOptions, Shared},
};
use makepad_widgets::Cx;
use makepad_widgets::makepad_platform::ClipboardContent;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) fn prepare_process(_cx: &mut Cx) -> anyhow::Result<()> {
    os::prepare_process()
}

pub(crate) fn capabilities() -> Capabilities {
    Capabilities {
        desktop_host: true,
        editors: true,
        updater: true,
        directory_picker: true,
        save_dialog: true,
        push: false,
        share: true,
        photo_library: false,
        idle: os::idle_supported(),
    }
}

pub(crate) fn report_error(shared: &Arc<Shared>, message: &str) {
    shared.desktop.report(message);
}

pub(crate) fn system_prefers_dark() -> bool {
    os::system_prefers_dark()
}

pub(crate) fn system_language() -> String {
    os::locale()
}
/// Desktop windows have no back stack; Back never reaches here.
pub(crate) fn background_app(_cx: &mut Cx) {}

/// Desktop audio needs no session/focus negotiation.
pub(crate) fn acquire_audio_session() -> anyhow::Result<()> {
    Ok(())
}
pub(crate) fn release_audio_session() {}

pub(crate) fn open_external(shared: &Arc<Shared>, url: String, done: Completion) {
    shared.complete_blocking(done, move || {
        os::open_uri(&url).map(|()| PlatformValue::None)
    });
}

pub(crate) fn open_path(shared: &Arc<Shared>, path: PathBuf, done: Completion) {
    shared.complete_blocking(done, move || {
        if !path.exists() {
            return Err(PlatformError::new(
                "io",
                format!("Path does not exist: {}", path.display()),
            ));
        }
        os::open_path(&path).map(|()| PlatformValue::None)
    });
}

pub(crate) fn reveal_path(shared: &Arc<Shared>, path: PathBuf, done: Completion) {
    shared.complete_blocking(done, move || {
        let (workspace, file) = if path.is_dir() {
            (path.clone(), None)
        } else {
            (
                path.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| path.clone()),
                Some(path.clone()),
            )
        };
        reveal_blocking(&workspace, file.as_deref()).map(|()| PlatformValue::None)
    });
}

/// Reveal in Finder/Explorer/FileManager1, else open the folder.
pub(crate) fn reveal_blocking(workspace: &Path, file: Option<&Path>) -> Result<(), PlatformError> {
    for path in std::iter::once(workspace).chain(file) {
        if !path.is_absolute() || !path.exists() {
            return Err(PlatformError::invalid(format!(
                "Not an existing absolute local path: {}",
                path.display()
            )));
        }
    }
    os::reveal(workspace, file)
}

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];

fn picked(path: PathBuf) -> PickedFile {
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mime_type = crate::paths::mime_for_name(&name);
    PickedFile {
        path,
        name,
        mime_type,
        size,
        temporary: false,
    }
}

pub(crate) fn pick_files(shared: &Arc<Shared>, options: PickFilesOptions, done: Completion) {
    shared.spawn(async move {
        let mut dialog = rfd::AsyncFileDialog::new();
        if let Some(title) = &options.title {
            dialog = dialog.set_title(title);
        }
        if options.images_only {
            dialog = dialog.add_filter("Images", IMAGE_EXTENSIONS);
        }
        let files: Vec<PathBuf> = if options.multiple {
            dialog
                .pick_files()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        } else {
            dialog
                .pick_file()
                .await
                .into_iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        };
        done.ok(PlatformValue::Files(
            files.into_iter().map(picked).collect(),
        ));
    });
}

pub(crate) fn pick_directory(shared: &Arc<Shared>, title: Option<String>, done: Completion) {
    shared.spawn(async move {
        let mut dialog = rfd::AsyncFileDialog::new();
        if let Some(title) = &title {
            dialog = dialog.set_title(title);
        }
        let folder = dialog.pick_folder().await.map(|f| f.path().to_path_buf());
        done.ok(PlatformValue::Directory(folder));
    });
}

pub(crate) fn save_location(shared: &Arc<Shared>, suggested_name: String, done: Completion) {
    shared.spawn(async move {
        let file = rfd::AsyncFileDialog::new()
            .set_file_name(&suggested_name)
            .save_file()
            .await;
        done.ok(PlatformValue::SaveLocation(
            file.map(|f| f.path().to_path_buf()),
        ));
    });
}

/// Desktop has no photo library; images save through [`save_file`]'s dialog.
pub(crate) fn save_image(
    _shared: &Arc<Shared>,
    _path: PathBuf,
    _mime_type: String,
    _name: String,
    done: Completion,
) {
    done.fail(PlatformError::unsupported(
        "Desktop saves images through the save dialog.",
    ));
}

pub(crate) fn save_file(
    shared: &Arc<Shared>,
    path: PathBuf,
    _mime_type: String,
    name: String,
    done: Completion,
) {
    shared.spawn(async move {
        let result: Result<PlatformValue, PlatformError> = async {
            let source = tokio::fs::canonicalize(path).await?;
            if !tokio::fs::metadata(&source).await?.is_file() {
                return Err(PlatformError::new(
                    "io",
                    "Export source is not a regular file.",
                ));
            }
            let Some(destination) = rfd::AsyncFileDialog::new()
                .set_file_name(&name)
                .save_file()
                .await
            else {
                return Ok(PlatformValue::Bool(false));
            };
            if tokio::fs::canonicalize(destination.path())
                .await
                .ok()
                .as_ref()
                != Some(&source)
            {
                tokio::fs::copy(&source, destination.path()).await?;
            }
            Ok(PlatformValue::Bool(true))
        }
        .await;
        match result {
            Ok(value) => done.ok(value),
            Err(error) => done.fail(error),
        }
    });
}

pub(crate) fn share_file(
    shared: &Arc<Shared>,
    path: PathBuf,
    mime_type: String,
    name: String,
    done: Completion,
) {
    os::share_file(shared, path, mime_type, name, done);
}

// ----- clipboard -----

#[cfg(target_os = "windows")]
#[path = "clipboard_windows.rs"]
mod clipboard;
#[cfg(target_os = "macos")]
#[path = "clipboard_macos.rs"]
mod clipboard;
#[cfg(windows)]
#[path = "clipboard_dib.rs"]
mod clipboard_dib;

#[cfg(target_os = "linux")]
mod clipboard {
    use crate::action::PlatformError;
    use makepad_widgets::makepad_platform::os::linux::{
        wayland::data as wayland, x11::clipboard as x11,
    };

    pub(super) fn copy_text(content: super::ClipboardContent) -> Result<(), PlatformError> {
        let copy = if wayland::active() {
            wayland::copy_text
        } else {
            x11::copy_text
        };
        copy(content).map_err(PlatformError::native)
    }

    pub(super) fn copy_png(bytes: Vec<u8>) -> Result<(), PlatformError> {
        let copy = if wayland::active() {
            wayland::copy_png
        } else {
            x11::copy_png
        };
        copy(bytes).map_err(PlatformError::native)
    }

    pub(super) fn read_text() -> Result<Option<String>, PlatformError> {
        let read = if wayland::active() {
            wayland::read_text
        } else {
            x11::read_text
        };
        read().map_err(PlatformError::native)
    }

    pub(super) fn read_png() -> Result<Option<Vec<u8>>, PlatformError> {
        let read = if wayland::active() {
            wayland::read_png
        } else {
            x11::read_png
        };
        read().map_err(PlatformError::native)
    }
}

pub(crate) fn copy_text(shared: &Arc<Shared>, content: ClipboardContent, done: Completion) {
    shared.complete_blocking(done, move || {
        clipboard::copy_text(content).map(|()| PlatformValue::None)
    });
}

pub(crate) fn read_clipboard_text(shared: &Arc<Shared>, done: Completion) {
    shared.complete_blocking(done, || clipboard::read_text().map(PlatformValue::Text));
}

pub(crate) fn read_clipboard_images(shared: &Arc<Shared>, done: Completion) {
    shared.complete_blocking(done, || {
        let bytes = clipboard::read_png()?
            .ok_or_else(|| PlatformError::new("no_image", "No image in the current clipboard."))?;
        if sniff_image_mime(&bytes) != Some("image/png") {
            return Err(PlatformError::invalid("Invalid PNG in the clipboard."));
        }
        Ok(PlatformValue::ClipboardImages(vec![ClipboardImage {
            bytes: Arc::new(bytes),
            mime_type: "image/png".to_owned(),
        }]))
    });
}

pub(crate) fn copy_image(
    shared: &Arc<Shared>,
    bytes: Vec<u8>,
    mime_type: String,
    done: Completion,
) {
    shared.complete_blocking(done, move || {
        if sniff_image_mime(&bytes) != Some("image/png") {
            return Err(PlatformError::invalid(format!(
                "Only PNG images can be copied (got {mime_type})."
            )));
        }
        clipboard::copy_png(bytes).map(|()| PlatformValue::None)
    });
}

// ----- notifications, badge, idle -----

pub(crate) fn notify(shared: &Arc<Shared>, request: NotificationRequest, done: Completion) {
    super::notify(shared, request, done);
}

pub(crate) fn request_notification_permission(shared: &Arc<Shared>, done: Completion) {
    os::request_notification_permission(shared, done);
}

pub(crate) fn notification_permission_status(shared: &Arc<Shared>, done: Completion) {
    os::notification_permission_status(shared, done);
}

pub(crate) fn open_permission_settings(
    shared: &Arc<Shared>,
    target: PermissionSettings,
    done: Completion,
) {
    shared.complete_blocking(done, move || {
        os::open_permission_settings(&target).map(|()| PlatformValue::Bool(true))
    });
}

pub(crate) fn background_restrictions(_shared: &Arc<Shared>, done: Completion) {
    done.fail(PlatformError::unsupported(
        "Background restrictions are an Android setting.",
    ));
}

pub(crate) fn set_badge_count(shared: &Arc<Shared>, count: u32, done: Completion) {
    os::set_badge_count(shared, count, done);
}

pub(crate) fn idle_milliseconds(shared: &Arc<Shared>, done: Completion) {
    shared.complete_blocking(done, || {
        os::idle_milliseconds().map(PlatformValue::IdleMilliseconds)
    });
}
