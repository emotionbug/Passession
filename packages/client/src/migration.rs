//! First-use snapshots. No marker in the destination is needed: a nonempty
//! profile is always authoritative, including after two concurrent imports.
mod records;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    path::{Component, Path},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Profile {
    Daemon,
    Desktop,
    Native,
}

pub const LEGACY_NATIVE_DIR: &str = "paseo-native";
pub const NATIVE_DIR: &str = "psess-native";

/// The encrypted node was copied, but its platform key still has the old namespace.
pub const TAILNET_IMPORT_MARKER: &str = ".psess-import-key";

/// Copy a legacy profile only into a missing or empty directory. The caller
/// chooses both roots; this never searches other homes or contacts a daemon.
pub fn import_once(source: &Path, destination: &Path, profile: Profile) -> Result<bool> {
    if occupied(destination)? {
        return Ok(false);
    }
    let Some(original) = root(source)? else {
        return Ok(false);
    };
    ensure!(
        !destination.starts_with(source),
        "Overlapping profile directories"
    );
    let handle = open_source(source, None, &original)?;
    if profile == Profile::Daemon {
        check_supervisors(source, &handle)?;
    }

    let parent = parent_of(destination);
    prepare_parent(parent, &fs::canonicalize(source)?)?;
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(0o700));
    let stage = builder.prefix(".psess-import-").tempdir_in(parent)?;
    #[cfg(windows)]
    crate::windows_security::restrict_directory_to_current_user(stage.path())?;

    let area = match profile {
        Profile::Daemon => Area::Daemon,
        Profile::Desktop => Area::Desktop,
        Profile::Native => Area::Native,
    };
    let mut leases = Vec::new();
    copy_tree(source, &handle, stage.path(), area, &mut leases)
        .with_context(|| format!("Cannot import {}", source.display()))?;
    match profile {
        Profile::Daemon => {
            records::relocate(source, destination, stage.path())?;
            check_supervisors(source, &handle)?;
        }
        Profile::Desktop => records::relocate_desktop(stage.path())?,
        Profile::Native => {}
    }
    unchanged(&original, &fs::symlink_metadata(source)?, source)?;
    if fs::read_dir(stage.path())?.next().transpose()?.is_none() {
        return Ok(false);
    }
    publish(stage, destination)
}

fn publish(stage: tempfile::TempDir, destination: &Path) -> Result<bool> {
    if occupied(destination)? {
        return Ok(false);
    }
    // POSIX rename replaces only an empty directory. Windows needs the empty
    // directory removed first; remove_dir itself fails if a writer won the race.
    #[cfg(windows)]
    match fs::remove_dir(destination) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) if occupied(destination)? => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    match fs::rename(stage.path(), destination) {
        Ok(()) => {
            let _ = stage.keep();
            Ok(true)
        }
        Err(_) if occupied(destination)? => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("Cannot publish {}", destination.display()))
        }
    }
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn root(path: &Path) -> Result<Option<Metadata>> {
    // A trailing slash would make lstat follow a directory symlink.
    let path = path.components().as_path();
    ensure!(
        path.file_name().is_some() && !path.components().any(|c| c == Component::ParentDir),
        "Invalid profile path: {}",
        path.display()
    );
    if let Some(parent) = metadata(parent_of(path))? {
        ensure!(
            parent.is_dir() && !link(&parent),
            "Invalid profile parent: {}",
            path.display()
        );
    }
    let meta = metadata(path)?;
    if let Some(meta) = &meta {
        ensure!(
            meta.is_dir() && !link(meta),
            "Invalid profile directory: {}",
            path.display()
        );
        require_owner(meta, path)?;
    }
    Ok(meta)
}

fn occupied(path: &Path) -> Result<bool> {
    if root(path)?.is_none() {
        return Ok(false);
    }
    match fs::read_dir(path) {
        Ok(mut entries) => Ok(entries.next().transpose()?.is_some()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// On Windows the new company folder can be missing. Check for overlap before
// creating anything, including through an alias of the legacy directory.
fn prepare_parent(parent: &Path, source: &Path) -> Result<()> {
    if let Some(meta) = metadata(parent)? {
        ensure!(
            meta.is_dir() && !link(&meta),
            "Invalid profile parent: {}",
            parent.display()
        );
        ensure!(
            !fs::canonicalize(parent)?.starts_with(source),
            "Overlapping profile directories"
        );
        return Ok(());
    }
    prepare_parent(parent_of(parent), source)?;
    match private_dir(parent) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(parent)?;
            ensure!(
                meta.is_dir() && !link(&meta),
                "Invalid profile parent: {}",
                parent.display()
            );
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

fn link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn require_owner(_meta: &Metadata, _path: &Path) -> Result<()> {
    #[cfg(unix)]
    ensure!(
        _meta.uid() == unsafe { libc::geteuid() },
        "Another user owns {}",
        _path.display()
    );
    Ok(())
}

fn unchanged(before: &Metadata, after: &Metadata, path: &Path) -> Result<()> {
    #[cfg(unix)]
    let same = before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec();
    #[cfg(not(unix))]
    let same = before.created()? == after.created()?;
    ensure!(
        same && !link(after)
            && before.len() == after.len()
            && before.modified()? == after.modified()?,
        "Profile changed during import: {}",
        path.display()
    );
    Ok(())
}

// Anchor opens to the checked parent descriptor on Unix. On Windows open
// reparse points themselves and deny replacement while traversing a directory.
fn open_source(path: &Path, parent: Option<&File>, expected: &Metadata) -> Result<File> {
    ensure!(
        !link(expected) && (expected.is_dir() || expected.is_file()),
        "Unsafe profile entry: {}",
        path.display()
    );
    require_owner(expected, path)?;
    #[cfg(unix)]
    let file = {
        use std::{
            ffi::CString,
            os::fd::{AsRawFd, FromRawFd},
            os::unix::ffi::OsStrExt,
        };
        let (dir, name) = match parent {
            Some(dir) => (
                dir.as_raw_fd(),
                path.file_name().context("Missing entry name")?,
            ),
            None => (libc::AT_FDCWD, path.as_os_str()),
        };
        let name = CString::new(name.as_bytes())?;
        let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        if expected.is_dir() {
            flags |= libc::O_DIRECTORY;
        }
        // SAFETY: the directory and NUL-terminated name live through openat;
        // a successful call transfers one owned descriptor to File.
        let fd = unsafe { libc::openat(dir, name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("Cannot open {}", path.display()));
        }
        unsafe { File::from_raw_fd(fd) }
    };
    #[cfg(not(unix))]
    let file = {
        let _ = parent;
        let mut options = OpenOptions::new();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
                FILE_SHARE_WRITE,
            };
            options
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        }
        options.read(true).open(path)?
    };
    unchanged(expected, &file.metadata()?, path)?;
    Ok(file)
}

fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)
}

fn private_file(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    return crate::windows_security::create_private_file(path);
    #[cfg(not(windows))]
    {
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        options.mode(0o600);
        options.write(true).create_new(true).open(path)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Area {
    Daemon,
    Desktop,
    Native,
    Tailnet,
    Records,
    Plugins,
    Other,
}

// Scope exclusions to the owning directory. A plugin's Cargo.lock and uploads
// named daemon.log or local-credential are user files, not lifecycle artifacts.
impl Area {
    fn volatile(self, name: &str) -> bool {
        match self {
            Self::Daemon => {
                matches!(
                    name,
                    "runtime"
                        // Linked checkouts are registered in Git by absolute path.
                        // A second copy would still share the original index.
                        | "worktrees"
                        | ".app-ipc"
                        | "local-credential"
                        | "native-migration-credential"
                        | "native-installation.json"
                        | "daemon.log"
                        | "logs"
                ) || name.starts_with("daemon.log.")
                    || name.starts_with("native-update-")
                    || name.ends_with(".lock")
                    || name.ends_with(".pid")
                    || name.ends_with(".sock")
            }
            Self::Desktop => {
                matches!(
                    name,
                    "desktop-components"
                        | "desktop-app-update"
                        | "desktop-release-check"
                        | "desktop-main.log"
                        | "WebView2"
                ) || name.starts_with("desktop-main.log.")
                    || name.ends_with(".lock")
            }
            Self::Native => name == "state.lock",
            Self::Tailnet => name == "runtime.lock",
            Self::Records | Self::Plugins | Self::Other => false,
        }
    }

    fn child(self, name: &str) -> Option<Self> {
        match (self, name) {
            (Self::Desktop, LEGACY_NATIVE_DIR | NATIVE_DIR) => Some(Self::Native),
            (Self::Native, "tailnet") => Some(Self::Tailnet),
            (Self::Native, "composer-blobs") => Some(Self::Other),
            (
                Self::Daemon,
                "agents" | "agent-timelines" | "agent-subagents" | "projects" | "schedules"
                | "workflows" | "upload-references" | "plugin-settings",
            ) => Some(Self::Records),
            (Self::Daemon, "plugins") => Some(Self::Plugins),
            (Self::Daemon, "uploads") => Some(Self::Other),
            _ => None,
        }
    }

    fn critical_file(self, name: &str) -> bool {
        match self {
            Self::Daemon => {
                matches!(name, "server-id" | "cli-client-id") || name.ends_with(".json")
            }
            Self::Desktop | Self::Native | Self::Records => {
                name.ends_with(".json") || name.ends_with(".jsonl")
            }
            Self::Tailnet => name == "tailscaled.enc",
            Self::Plugins => name == "sources.json",
            Self::Other => false,
        }
    }
}

fn copy_tree(
    source: &Path,
    handle: &File,
    stage: &Path,
    area: Area,
    leases: &mut Vec<File>,
) -> Result<()> {
    let before = handle.metadata()?;
    let lease = match area {
        Area::Native => shared_lease(&source.join("state.lock"), handle)?,
        Area::Tailnet => shared_lease(&source.join("runtime.lock"), handle)?,
        _ => None,
    };
    leases.extend(lease);
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let filename = entry.file_name();
        ensure!(
            matches!(Path::new(&filename).components().next(), Some(Component::Normal(name)) if name == filename),
            "Invalid profile entry name"
        );
        #[cfg(windows)]
        {
            let bytes = filename.as_encoded_bytes();
            ensure!(
                !bytes.contains(&b':') && !matches!(bytes.last(), Some(b' ' | b'.')),
                "Invalid Windows profile entry"
            );
        }
        let name = filename.to_str().unwrap_or_default();
        if area.volatile(name) {
            continue;
        }
        let path = entry.path();
        ensure!(
            area != Area::Tailnet || name != TAILNET_IMPORT_MARKER,
            "Conflicting key import marker: {}",
            path.display()
        );
        let meta = entry.metadata()?;
        let child = area.child(name);
        if child.is_some() {
            ensure!(
                meta.is_dir() && !link(&meta),
                "Unsafe profile directory: {}",
                path.display()
            );
        } else if area.critical_file(name) && !(area == Area::Records && meta.is_dir()) {
            ensure!(
                meta.is_file() && !link(&meta),
                "Unsafe profile file: {}",
                path.display()
            );
        } else if link(&meta) || !(meta.is_dir() || meta.is_file()) {
            continue;
        }
        let mut input = open_source(&path, Some(handle), &meta)?;
        let target = if area == Area::Desktop && name == LEGACY_NATIVE_DIR {
            stage.join(NATIVE_DIR)
        } else {
            stage.join(&filename)
        };
        if meta.is_dir() {
            private_dir(&target)?;
            let nested = child.unwrap_or(if area == Area::Records {
                Area::Records
            } else {
                Area::Other
            });
            copy_tree(&path, &input, &target, nested, leases)?;
        } else {
            let mut output = private_file(&target)?;
            let copied = io::copy(&mut input, &mut output)?;
            ensure!(
                copied == meta.len(),
                "File changed during import: {}",
                path.display()
            );
            unchanged(&meta, &input.metadata()?, &path)?;
            #[cfg(unix)]
            output.set_permissions(fs::Permissions::from_mode(0o600 | (meta.mode() & 0o100)))?;
            output.set_modified(meta.modified()?)?;
            output.sync_all()?;
            if area == Area::Tailnet && name == "tailscaled.enc" {
                private_file(&stage.join(TAILNET_IMPORT_MARKER))?.sync_all()?;
            }
        }
    }
    unchanged(&before, &fs::symlink_metadata(source)?, source)?;
    #[cfg(unix)]
    File::open(stage)?.sync_all()?;
    Ok(())
}

fn shared_lease(path: &Path, parent: &File) -> Result<Option<File>> {
    let Some(meta) = metadata(path)? else {
        return Ok(None);
    };
    let file = open_source(path, Some(parent), &meta)?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // File::try_lock_shared is unsupported on Android. Match the native
        // store's flock without creating or writing any legacy files.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("Cannot lock {} for import", path.display()));
        }
    }
    #[cfg(not(unix))]
    file.try_lock_shared()
        .with_context(|| format!("Cannot lock {} for import", path.display()))?;
    Ok(Some(file))
}

/// Read a server identity without repairing permissions or generating a new ID.
pub fn stored_server_id(home: &Path) -> Result<Option<String>> {
    let Some(meta) = root(home)? else {
        return Ok(None);
    };
    let handle = open_source(home, None, &meta)?;
    let path = home.join("server-id");
    let Some(text) = read_record(&path, &handle)? else {
        return Ok(None);
    };
    let id = text.trim();
    ensure!(!id.is_empty(), "Empty server identity: {}", path.display());
    Ok(Some(id.to_owned()))
}

fn read_record(path: &Path, parent: &File) -> Result<Option<String>> {
    const MAX: u64 = 64 * 1024;
    let Some(meta) = metadata(path)? else {
        return Ok(None);
    };
    ensure!(
        meta.is_file() && meta.len() <= MAX,
        "Invalid profile record: {}",
        path.display()
    );
    let file = open_source(path, Some(parent), &meta)?;
    let mut text = String::with_capacity(meta.len() as usize);
    (&file).take(MAX + 1).read_to_string(&mut text)?;
    unchanged(&meta, &file.metadata()?, path)?;
    ensure!(
        text.len() as u64 == meta.len(),
        "Profile changed during read: {}",
        path.display()
    );
    Ok(Some(text))
}

/// Check only the previous supervisor's lifecycle record. An explicit home
/// may already have a current supervisor; that is normal daemon discovery.
pub fn require_stopped(home: &Path) -> Result<()> {
    if let Some(meta) = root(home)? {
        let handle = open_source(home, None, &meta)?;
        check_pid(&home.join("paseo.pid"), &handle)?;
    }
    Ok(())
}

fn check_supervisors(home: &Path, handle: &File) -> Result<()> {
    for name in ["paseo.pid", "psess.pid", "daemon.pid"] {
        check_pid(&home.join(name), handle)?;
    }
    Ok(())
}

fn check_pid(path: &Path, parent: &File) -> Result<()> {
    let Some(text) = read_record(path, parent)? else {
        return Ok(());
    };
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Supervisor {
        Record { pid: u32 },
        Number(u32),
    }
    // A supervisor creates the file before writing its JSON and truncates it
    // when publishing its listener. Empty or partial is not proof of shutdown.
    let pid = match serde_json::from_str(&text)
        .with_context(|| format!("Cannot verify supervisor at {}", path.display()))?
    {
        Supervisor::Record { pid } | Supervisor::Number(pid) => pid,
    };
    ensure!(
        (1..=i32::MAX as u32).contains(&pid),
        "Invalid PID in {}",
        path.display()
    );
    ensure!(
        !running(pid)?,
        "Stop the previous daemon (PID {pid}, {}) first, then retry. Your old profile has not been changed.",
        path.display()
    );
    Ok(())
}

// Never signal a process or unlink its lock. A reused live PID is ambiguous;
// fail closed rather than activating two copies of the same server identity.
#[cfg(unix)]
fn running(pid: u32) -> Result<bool> {
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err(error.into()),
    }
}

#[cfg(windows)]
fn running(pid: u32) -> Result<bool> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER},
        System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(false);
        }
        return Err(error.into());
    }
    unsafe { CloseHandle(handle) };
    Ok(true)
}
