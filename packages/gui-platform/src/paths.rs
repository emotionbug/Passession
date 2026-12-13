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

/// Run before component discovery: an AppImage can create its store inside the
/// destination, which would make a fresh profile indistinguishable from an existing one.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub fn prepare_desktop_support() -> anyhow::Result<()> {
    use psess_client::migration::{Profile, import_once};

    let destination = &app_paths().support_dir;
    anyhow::ensure!(
        destination.is_absolute(),
        "Cannot resolve the application support directory: {}",
        destination.display()
    );
    if let Some(source) = legacy_support_dir() {
        import_once(&source, destination, Profile::Desktop)?;
    } else {
        psess_gui_core::import_native_profile(destination)?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub fn report_migration_error(error: &anyhow::Error) {
    let message = format!(
        "Cannot import saved Passession data. The previous profile was not changed. Resolve the error and reopen Passession.\n\n{error:#}"
    );
    eprintln!("{message}");
    rfd::MessageDialog::new()
        .set_title("Passession could not start")
        .set_description(message)
        .set_level(rfd::MessageLevel::Error)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// Reconstruct the original canonical key namespace without consulting any
/// paths in the imported files or requiring the old tree to still be present.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn legacy_tailnet_dir(namespace: &Path) -> anyhow::Result<PathBuf> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if STATE_OVERRIDE.is_none() {
        let root = SUPPORT_ROOT.canonicalize()?;
        return tailnet_source(namespace, &root.join(SUPPORT), &root.join(LEGACY_SUPPORT));
    }
    let support = app_paths().support_dir.canonicalize()?;
    tailnet_source(namespace, &support, &support)
}

#[cfg(not(target_arch = "wasm32"))]
fn tailnet_source(namespace: &Path, current: &Path, previous: &Path) -> anyhow::Result<PathBuf> {
    use psess_client::migration::{LEGACY_NATIVE_DIR, NATIVE_DIR};

    anyhow::ensure!(
        namespace == current.join(NATIVE_DIR).join("tailnet"),
        "Tailnet key import is restricted to the current application profile"
    );
    Ok(previous.join(LEGACY_NATIVE_DIR).join("tailnet"))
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
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn desktop_import_is_separate_from_the_update_store_and_retains_settings() {
        use super::{LEGACY_SUPPORT, SUPPORT, tailnet_source};
        use psess_client::migration::{Profile, import_once};
        use std::fs;

        let root = tempfile::tempdir().unwrap();
        let previous = root.path().join(LEGACY_SUPPORT);
        let current = root.path().join(SUPPORT);
        fs::create_dir_all(previous.join("desktop-components")).unwrap();
        fs::create_dir_all(previous.join("paseo-native/tailnet")).unwrap();
        fs::write(previous.join("desktop-components/selection.json"), b"bound").unwrap();
        let settings = br#"{"settings":{"releaseChannel":"beta"}}"#;
        let preferences = br#"{"flutter.paseo.clientId":"original"}"#;
        fs::write(previous.join("desktop-settings.json"), settings).unwrap();
        fs::write(previous.join("shared_preferences.json"), preferences).unwrap();
        fs::write(
            previous.join("paseo-native/tailnet/tailscaled.enc"),
            b"ciphertext",
        )
        .unwrap();

        assert!(import_once(&previous, &current, Profile::Desktop).unwrap());
        assert_eq!(
            fs::read(current.join("desktop-settings.json")).unwrap(),
            settings
        );
        assert_eq!(
            fs::read(current.join("shared_preferences.json")).unwrap(),
            preferences
        );
        assert!(!current.join("desktop-components").exists());
        assert_eq!(
            fs::read(previous.join("desktop-components/selection.json")).unwrap(),
            b"bound"
        );
        let namespace = current.join("psess-native/tailnet");
        assert_eq!(
            fs::read(namespace.join("tailscaled.enc")).unwrap(),
            b"ciphertext"
        );
        assert!(
            namespace
                .join(psess_client::migration::TAILNET_IMPORT_MARKER)
                .is_file()
        );
        assert_eq!(
            tailnet_source(&namespace, &current, &previous).unwrap(),
            previous.join("paseo-native/tailnet")
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn explicit_profile_can_only_import_its_own_tailnet_key() {
        let root = tempfile::tempdir().unwrap();
        let support = root.path().join("custom");
        let node = support.join("psess-native/tailnet");
        assert_eq!(
            super::tailnet_source(&node, &support, &support).unwrap(),
            support.join("paseo-native/tailnet")
        );
        let other = root.path().join("another/psess-native/tailnet");
        assert!(super::tailnet_source(&other, &support, &support).is_err());
    }

    #[test]
    fn remote_basename_uses_last_segment() {
        assert_eq!(super::remote_basename("a/b/c.txt"), "c.txt");
        assert_eq!(super::remote_basename("a\\b\\"), "b");
    }
}
