//! Application storage locations, with mobile paths supplied by the OS.

use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::LazyLock;

/// Desktop application identity used by OS integrations and existing update feeds.
pub const DESKTOP_APP_ID: &str = "sh.paseo.sessions.desktop";
/// Android package / iOS bundle identifier.
pub const MOBILE_APP_ID: &str = "sh.paseo.sessions";

#[derive(Debug, Clone)]
pub struct AppPaths {
    /// Private application data (mobile keeps its OS-assigned support root).
    pub support_dir: PathBuf,
    /// path_provider `getTemporaryDirectory()`.
    pub temp_dir: PathBuf,
    /// Private cache (Android `getCacheDir()`, iOS `Library/Caches`, desktop temp).
    pub cache_dir: PathBuf,
}

#[cfg(not(target_arch = "wasm32"))]
static STATE_OVERRIDE: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    std::env::var_os("PSESS_GUI_STATE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        // Packaged launchers change the working directory after bootstrap.
        .map(|path| std::path::absolute(&path).unwrap_or(path))
});

#[cfg(not(target_arch = "wasm32"))]
static PATHS: LazyLock<AppPaths> = LazyLock::new(|| {
    let mut paths = resolve();
    if let Some(dir) = STATE_OVERRIDE.as_ref() {
        paths.support_dir.clone_from(dir);
    }
    paths
});

/// Native application directories (mobile values come from the OS).
#[cfg(not(target_arch = "wasm32"))]
pub fn app_paths() -> &'static AppPaths {
    &PATHS
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const SUPPORT: &str = "sh.psess.sessions.desktop";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const LEGACY_SUPPORT: &str = DESKTOP_APP_ID;
#[cfg(windows)]
const SUPPORT: &str = r"PSESS\PSESS Sessions";
#[cfg(windows)]
const LEGACY_SUPPORT: &str = r"Paseo\Paseo Sessions";

#[cfg(target_os = "linux")]
static SUPPORT_ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home_dir().join(".local").join("share"))
});

#[cfg(target_os = "macos")]
static SUPPORT_ROOT: LazyLock<PathBuf> =
    LazyLock::new(|| home_dir().join("Library").join("Application Support"));

#[cfg(windows)]
static SUPPORT_ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
    crate::desktop::windows_util::roaming_app_data()
        .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
        .unwrap_or_else(|| home_dir().join("AppData").join("Roaming"))
});

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn resolve() -> AppPaths {
    let temp_dir = std::env::temp_dir();
    #[cfg(target_os = "macos")]
    let cache_dir = home_dir().join("Library").join("Caches").join(SUPPORT);
    #[cfg(not(target_os = "macos"))]
    let cache_dir = temp_dir.clone();
    AppPaths {
        support_dir: SUPPORT_ROOT.join(SUPPORT),
        cache_dir,
        temp_dir,
    }
}

/// Only installations bound to the old desktop component store still use this path.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn legacy_support_dir() -> Option<PathBuf> {
    STATE_OVERRIDE
        .is_none()
        .then(|| SUPPORT_ROOT.join(LEGACY_SUPPORT))
}

#[cfg(any(target_os = "android", target_os = "ios"))]
fn resolve() -> AppPaths {
    crate::native::os_app_paths()
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn home_dir() -> PathBuf {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// original native_file_actions.dart `_temporaryFile`: a unique
/// `psess-files/transfer-*` directory holding the sanitized name.
#[cfg(not(target_arch = "wasm32"))]
pub fn transfer_staging_file(name: &str) -> std::io::Result<PathBuf> {
    let root = app_paths().temp_dir.join("psess-files");
    std::fs::create_dir_all(&root)?;
    let directory = loop {
        let candidate = root.join(format!("transfer-{}", uuid::Uuid::new_v4().simple()));
        match std::fs::create_dir(&candidate) {
            Ok(()) => break candidate,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let base = remote_basename(name);
    let safe: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    Ok(directory.join(if safe.is_empty() {
        "download".to_owned()
    } else {
        safe
    }))
}

/// The browser has no transfer staging directory. Use
/// [`crate::PlatformHandle::download_file`] for generated or downloaded bytes.
#[cfg(target_arch = "wasm32")]
pub fn transfer_staging_file(_name: &str) -> std::io::Result<PathBuf> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Removes a staging directory created by [`transfer_staging_file`].
#[cfg(not(target_arch = "wasm32"))]
pub fn remove_transfer_staging(file: &Path) -> std::io::Result<()> {
    match file.parent() {
        Some(parent)
            if parent
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("transfer-")) =>
        {
            std::fs::remove_dir_all(parent)
        }
        _ => Ok(()),
    }
}

#[cfg(target_arch = "wasm32")]
pub fn remove_transfer_staging(_file: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn remote_basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed)
}
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn mime_for_name(name: &str) -> Option<String> {
    let extension = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(
        match extension.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "svg" => "image/svg+xml",
            "pdf" => "application/pdf",
            "txt" | "log" => "text/plain",
            "md" => "text/markdown",
            "json" => "application/json",
            "html" | "htm" => "text/html",
            "csv" => "text/csv",
            "zip" => "application/zip",
            _ => return None,
        }
        .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn remote_basename_uses_last_segment() {
        assert_eq!(super::remote_basename("a/b/c.txt"), "c.txt");
        assert_eq!(super::remote_basename("a\\b\\"), "b");
    }
}
