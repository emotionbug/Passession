//! Only immutable snapshots leave the checkout. In particular, neither the package
//! inspector nor the installer ever resolves a user-controlled pathname.
use super::{Build, Device, MAX_PNG, PACKAGE, Picture, digest, tools, unsafe_char};
use crate::files;
use anyhow::{Context, Result, ensure};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

const MAX_BUILD: u64 = 512 << 20;
const RELEASES: &str = "artifacts/native";

fn safe(path: &str) -> bool {
    path.len() <= 512
        && !path.contains([':', '\\'])
        && !path.chars().any(unsafe_char)
        && path.split('/').all(|part| {
            !part.is_empty()
                && part.len() <= 255
                && part.trim() == part
                && !part.starts_with('.')
                && !part.ends_with('.')
                && part != "~"
        })
}

fn resolve(root: &Path, relative: &str) -> Result<PathBuf> {
    ensure!(safe(relative), "devices.invalidPath");
    let mut path = root.to_owned();
    for part in relative.split('/') {
        path.push(part);
        let metadata = path.symlink_metadata().context("devices.invalidPath")?;
        ensure!(!metadata.is_symlink(), "devices.invalidPath");
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                metadata.file_attributes() & 0x400 == 0,
                "devices.invalidPath"
            );
        }
    }
    ensure!(
        path.canonicalize()?.starts_with(root),
        "devices.invalidPath"
    );
    Ok(path)
}

fn open(root: &Path, relative: &str, max: u64) -> Result<fs::File> {
    let path = resolve(root, relative)?;
    ensure!(path.symlink_metadata()?.is_file(), "devices.invalidPath");
    // A directory checked by resolve can be replaced before the final open.
    // Pin each component instead of following a swapped parent into another tree.
    #[cfg(unix)]
    let file = {
        use nix::{
            fcntl::{OFlag, openat},
            sys::stat::Mode,
        };
        use std::os::unix::fs::MetadataExt;
        let mut file = files::open_no_follow(root)?;
        for part in relative.split('/') {
            file = fs::File::from(openat(
                &file,
                part,
                OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
                Mode::empty(),
            )?);
        }
        ensure!(file.metadata()?.nlink() == 1, "devices.invalidPath");
        file
    };
    #[cfg(windows)]
    let file = open_windows(&path)?;
    #[cfg(not(any(unix, windows)))]
    let file = files::open_no_follow(&path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && (1..=max).contains(&meta.len()),
        "devices.invalidPath"
    );
    Ok(file)
}

#[cfg(windows)]
fn open_windows(path: &Path) -> Result<fs::File> {
    use std::os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFileInformationByHandle,
    };
    // Deny directory replacement until the regular file handle has been opened.
    let mut pins = Vec::new();
    let mut prefix = PathBuf::new();
    for component in path.parent().context("devices.invalidPath")?.components() {
        prefix.push(component.as_os_str());
        if !matches!(component, std::path::Component::Normal(_)) {
            continue;
        }
        let pin = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(&prefix)?;
        let meta = pin.metadata()?;
        ensure!(
            meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "devices.invalidPath"
        );
        pins.push(pin);
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the handle is live and a successful call initializes the structure.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let info = unsafe { info.assume_init() };
    ensure!(
        info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 && info.nNumberOfLinks == 1,
        "devices.invalidPath"
    );
    Ok(file)
}

pub(super) fn candidates(root: &Path) -> Vec<String> {
    let mut result = Vec::new();
    if let Ok(dir) = resolve(root, RELEASES).and_then(|p| Ok(p.read_dir()?)) {
        for entry in dir.take(512).flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with("Passession-")
                && (name.ends_with(".apk") || name.ends_with(".ipa"))
                && safe(&name)
                && entry.file_type().is_ok_and(|t| t.is_file())
            {
                result.push(format!("{RELEASES}/{name}"));
                if result.len() == 32 {
                    break;
                }
            }
        }
    }
    result.sort_unstable();
    result
}

pub(super) struct Staged {
    _directory: tempfile::TempDir,
    pub(super) path: PathBuf,
    pub(super) build: Build,
}

impl Staged {
    pub(super) async fn inspect(
        root: &Path,
        device: &Device,
        path: &str,
        tools: &tools::Tools,
        cancel: CancellationToken,
    ) -> Result<Self> {
        let android = device.platform == "android";
        let suffix = if android { ".apk" } else { ".ipa" };
        ensure!(safe(path) && path.ends_with(suffix), "devices.invalidPath");
        let root = root.to_owned();
        let relative = path.to_owned();
        let (dir, staged, sha256, bytes) = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut file = open(&root, &relative, MAX_BUILD)?;
            let dir = tempfile::tempdir()?;
            let private = dir.path().join(format!("Passession{suffix}"));
            let mut output = fs::File::create_new(&private)?;
            let mut hash = Sha256::new();
            let mut bytes = 0;
            let mut chunk = [0u8; 64 * 1024];
            loop {
                ensure!(!cancel.is_cancelled(), "devices.cancelled");
                let n = file.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                bytes += n as u64;
                ensure!(bytes <= MAX_BUILD, "devices.invalidPath");
                hash.update(&chunk[..n]);
                output.write_all(&chunk[..n])?;
            }
            drop(output);
            ensure!(bytes == file.metadata()?.len(), "devices.buildChanged");
            let staged = if android {
                private
            } else {
                let app = dir.path().join("Passession.app");
                extract(&private, &app, &cancel).context("devices.invalidIpa")?;
                app
            };
            Ok((dir, staged, hex::encode(hash.finalize()), bytes))
        })
        .await??;
        let (version, code) = if android {
            tools.apk(&staged).await?
        } else {
            tools::ios_fields(&staged).await?
        };
        ensure!(
            [&version, &code].iter().all(|s| !s.is_empty()
                && s.len() <= 80
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".-+_".contains(&c))),
            "devices.wrongPackage"
        );
        Ok(Self {
            _directory: dir,
            path: staged,
            build: Build {
                package: PACKAGE.into(),
                path: path.into(),
                version,
                code,
                sha256,
                bytes,
            },
        })
    }
}

// Decode only the one Passession bundle produced by xtask, never blindly unzip
// an IPA. No links, traversal, duplicate file replacement or restored special bits.
fn extract(ipa: &Path, app: &Path, cancel: &CancellationToken) -> Result<()> {
    let mut archive = zip::ZipArchive::new(fs::File::open(ipa)?)?;
    ensure!(archive.len() <= 8192, "Too many IPA members");
    let mut remaining = 768u64 << 20;
    for index in 0..archive.len() {
        ensure!(!cancel.is_cancelled(), "devices.cancelled");
        let mut entry = archive.by_index(index)?;
        let name = entry.name()?;
        let Some(relative) = name.strip_prefix("Payload/Passession.app/") else {
            continue;
        };
        let relative = relative.trim_end_matches('/');
        if relative.is_empty() {
            continue;
        }
        ensure!(safe(relative), "Invalid IPA path");
        let destination = app.join(relative);
        let mode = entry.unix_mode().unwrap_or(0o644);
        ensure!(
            matches!(mode & 0o170000, 0 | 0o100000 | 0o040000),
            "Unsupported IPA entry"
        );
        if entry.is_dir() {
            fs::create_dir_all(destination)?;
            continue;
        }
        let size = entry.size();
        remaining = remaining
            .checked_sub(size)
            .context("Expanded IPA too large")?;
        fs::create_dir_all(destination.parent().context("Invalid IPA path")?)?;
        let mut file = fs::File::create_new(&destination)?;
        let copied = std::io::copy(&mut (&mut entry).take(size + 1), &mut file)?;
        ensure!(copied == size, "Invalid IPA size");
        #[cfg(unix)]
        if mode & 0o111 != 0 {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
    }
    ensure!(
        app.join("Info.plist").is_file() && app.join("embedded.mobileprovision").is_file(),
        "Missing device provisioning"
    );
    Ok(())
}

pub(in crate::agent) fn read_png(root: &Path, relative: &str) -> Result<Vec<u8>> {
    ensure!(
        relative
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("png")),
        "devices.invalidPath"
    );
    let file = open(root, relative, MAX_PNG).context("devices.invalidPath")?;
    let meta = file.metadata()?;
    let revision = files::revision(&file, &meta)?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&file).take(meta.len() + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == meta.len() && files::revision(&file, &file.metadata()?)? == revision,
        "devices.buildChanged"
    );
    Ok(bytes)
}

impl Picture {
    pub(super) async fn read(root: &Path, relative: &str) -> Result<Self> {
        let root = root.to_owned();
        let path = relative.to_owned();
        tokio::task::spawn_blocking(move || Self::new(read_png(&root, &path)?)).await?
    }

    pub(super) fn new(bytes: Vec<u8>) -> Result<Self> {
        ensure!(bytes.len() as u64 <= MAX_PNG, "devices.invalidImage");
        let (width, height) = image_size(&bytes).context("devices.invalidImage")?;
        let metadata =
            json!({"sha256":digest(&bytes),"width":width,"height":height,"bytes":bytes.len()});
        Ok(Self { bytes, metadata })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(in crate::agent) fn png_reader(bytes: &[u8]) -> Result<png::Reader<std::io::Cursor<&[u8]>>> {
    ensure!(bytes.len() as u64 <= MAX_PNG, "devices.invalidImage");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_limits(png::Limits { bytes: 8 << 20 });
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let png = decoder.read_info()?;
    let (width, height) = png.info().size();
    ensure!(
        (1..=8192).contains(&width)
            && (1..=8192).contains(&height)
            && width as u64 * height as u64 <= 24_000_000
            && png.info().animation_control.is_none(),
        "Invalid dimensions"
    );
    Ok(png)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn image_size(bytes: &[u8]) -> Result<(u32, u32)> {
    let mut png = png_reader(bytes)?;
    let (width, height) = png.info().size();
    while png.next_row()?.is_some() {}
    png.finish()?;
    Ok((width, height))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn image_size(_: &[u8]) -> Result<(u32, u32)> {
    anyhow::bail!("devices.invalidImage")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_and_ipa_members_reject_paths_outside_checkout() {
        assert!(safe("artifacts/native/Passession-1.0-ios-arm64.ipa"));
        for path in [
            "/tmp/a.apk",
            "../a.apk",
            "private/.env/a.png",
            "C:\\path\\a.apk",
            "foo/../a.png",
            "file:stream.png",
            "screen\u{202e}.png",
            "a\n.apk",
        ] {
            assert!(!safe(path));
        }
    }

    #[cfg(unix)]
    #[test]
    fn linked_parent_does_not_expand_capture_scope() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), root.path().join("link")).unwrap();
        fs::write(other.path().join("image.png"), [0]).unwrap();
        assert!(open(root.path(), "link/image.png", MAX_PNG).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn hardlinks_cannot_import_another_directorys_evidence() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("image.png"), [1]).unwrap();
        fs::hard_link(
            other.path().join("image.png"),
            root.path().join("screen.png"),
        )
        .unwrap();
        assert!(read_png(root.path(), "screen.png").is_err());
    }

    #[test]
    fn header_alone_is_not_evidence() {
        assert!(Picture::new(b"\x89PNG\r\n\x1a\n".to_vec()).is_err());
    }
}
