//! Hold the containing directory across the compare and replacement. Do not
//! follow a final link, even if a worker changes the checkout during review.
use super::{Image, MAX_FILE, safe_text, validate_path};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

pub(super) fn read(cwd: &Path, path: &str) -> Result<Option<Image>> {
    validate_path(path)?;
    let full = cwd.join(path);
    let dir = match Directory::open(full.parent().context("Missing parent")?) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    dir.read(path.rsplit('/').next().unwrap())
}

pub(super) fn replace(
    cwd: &Path,
    path: &str,
    expected: &Option<Image>,
    next: &Option<Image>,
) -> Result<()> {
    validate_path(path)?;
    let full = cwd.join(path);
    let dir = Directory::open(full.parent().context("Missing parent")?)?;
    dir.replace(path.rsplit('/').next().unwrap(), expected, next)
}

impl Directory {
    fn read(&self, name: &str) -> Result<Option<Image>> {
        let file = match self.file(name) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= MAX_FILE as u64,
            "Expected a regular text file up to 128 KiB"
        );
        let mode = mode(&file, &meta)?;
        let mut text = String::with_capacity(meta.len() as usize);
        file.take(MAX_FILE as u64 + 1).read_to_string(&mut text)?;
        safe_text(&text)?;
        ensure!(
            text.len() as u64 == meta.len(),
            "File changed while reading"
        );
        Ok(Some(Image { text, mode }))
    }
}

#[cfg(unix)]
use nix::{
    fcntl::{AtFlags, OFlag, openat, renameat},
    sys::stat::Mode,
    unistd::{UnlinkatFlags, linkat, unlinkat},
};
#[cfg(unix)]
struct Directory(File);
#[cfg(unix)]
fn mode(_: &File, meta: &std::fs::Metadata) -> Result<u32> {
    use std::os::unix::fs::MetadataExt;
    ensure!(
        meta.nlink() == 1 && meta.mode() & 0o7000 == 0,
        "Hard links and special permissions are not supported"
    );
    Ok(meta.mode() & 0o777)
}
#[cfg(unix)]
impl Directory {
    fn open(path: &Path) -> io::Result<Self> {
        use std::path::Component;
        let mut parts = path.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut dir = File::open("/")?;
        for part in parts {
            let Component::Normal(name) = part else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            dir = openat(
                &dir,
                name,
                OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )?
            .into();
        }
        Ok(Self(dir))
    }
    fn file(&self, name: &str) -> io::Result<File> {
        Ok(openat(
            &self.0,
            name,
            OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
            Mode::empty(),
        )?
        .into())
    }
    fn replace(&self, name: &str, expected: &Option<Image>, next: &Option<Image>) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = format!(".passession-{}", uuid::Uuid::new_v4());
        let tmp = tmp.as_str();
        let cleanup = |file: &str| unlinkat(&self.0, file, UnlinkatFlags::NoRemoveDir);
        let install = |file: &str| linkat(&self.0, file, &self.0, name, AtFlags::empty());
        let mut out = if next.is_some() {
            Some(File::from(openat(
                &self.0,
                tmp,
                OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_CREAT | OFlag::O_EXCL,
                Mode::S_IRUSR | Mode::S_IWUSR,
            )?))
        } else {
            None
        };
        let result = (|| -> Result<()> {
            if let (Some(image), Some(file)) = (next, out.as_mut()) {
                file.write_all(image.text.as_bytes())?;
                file.set_permissions(std::fs::Permissions::from_mode(image.mode))?;
                file.sync_all()?;
            }
            ensure!(&self.read(name)? == expected, "File changed after preview");
            if expected.is_none() {
                install(tmp)?;
                return Ok(());
            }
            // Re-check the entry actually moved, not only the one observed
            // immediately before rename. Never clobber a concurrent creation.
            let backup = format!(".passession-{}", uuid::Uuid::new_v4());
            let backup = backup.as_str();
            renameat(&self.0, name, &self.0, backup)?;
            let publish = (|| -> Result<()> {
                ensure!(&self.read(backup)? == expected, "Concurrent edit detected");
                if next.is_some() {
                    install(tmp)?;
                }
                Ok(())
            })();
            if publish.is_err() {
                install(backup)
                    .with_context(|| format!("Concurrent edit; original preserved as {backup}"))?;
            }
            cleanup(backup)
                .with_context(|| format!("Inspect preserved file {backup} before continuing"))?;
            publish
        })();
        if out.is_some() {
            cleanup(tmp)?;
        }
        result
    }
}

#[cfg(windows)]
use std::{
    fs::OpenOptions,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, PathBuf},
};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
};
#[cfg(windows)]
struct Directory {
    path: PathBuf,
    _pins: Vec<File>,
}
#[cfg(windows)]
fn mode(file: &File, meta: &std::fs::Metadata) -> Result<u32> {
    use std::os::windows::io::AsRawHandle;
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the handle is live and success initializes all fields.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && unsafe { info.assume_init() }.nNumberOfLinks == 1
            && !meta.permissions().readonly(),
        "Unsupported file link or permissions"
    );
    Ok(0o644)
}
#[cfg(windows)]
impl Directory {
    fn open(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut prefix = PathBuf::new();
        let mut pins = Vec::new();
        for part in path.components() {
            prefix.push(part.as_os_str());
            match part {
                Component::RootDir | Component::Prefix(_) => continue,
                Component::Normal(_) => {}
                _ => return Err(io::ErrorKind::InvalidInput.into()),
            }
            let pin = OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&prefix)?;
            let meta = pin.metadata()?;
            if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            pins.push(pin);
        }
        Ok(Self {
            path: prefix,
            _pins: pins,
        })
    }
    fn file(&self, name: &str) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.path.join(name))
    }
    fn replace(&self, name: &str, expected: &Option<Image>, next: &Option<Image>) -> Result<()> {
        let dest = self.path.join(name);
        let mut temp = if let Some(image) = next {
            let mut file = tempfile::NamedTempFile::new_in(&self.path)?;
            file.write_all(image.text.as_bytes())?;
            file.as_file().sync_all()?;
            Some(file)
        } else {
            None
        };
        ensure!(&self.read(name)? == expected, "File changed after preview");
        let backup = format!(".passession-{}", uuid::Uuid::new_v4());
        let old = self.path.join(&backup);
        if expected.is_some() {
            std::fs::rename(&dest, &old)?;
        }
        let publish = (|| -> Result<()> {
            if expected.is_some() {
                ensure!(&self.read(&backup)? == expected, "Concurrent edit detected");
            }
            if let Some(file) = temp.take() {
                file.persist_noclobber(&dest)?;
            }
            Ok(())
        })();
        if expected.is_some() {
            if publish.is_err() {
                std::fs::hard_link(&old, &dest)
                    .with_context(|| format!("Concurrent edit; original preserved as {backup}"))?;
            }
            std::fs::remove_file(old)?;
        }
        publish
    }
}
