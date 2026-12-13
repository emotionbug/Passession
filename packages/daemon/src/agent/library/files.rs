//! Only the directory entry SKILL.md is mutable. Pin its parents while operating:
//! a workspace can be changed by a checkout or a running agent at any time.
use super::{FILE, LIMIT};
use anyhow::{Result, ensure};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Component, Path},
};

pub(super) use platform::Directory;

impl Directory {
    pub(super) fn read(&self) -> Result<String> {
        self.read_document(false)
    }

    pub(super) fn read_document(&self, for_change: bool) -> Result<String> {
        let file = self.document()?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && platform::single_link(&file, &meta)?,
            "Expected a regular SKILL.md without extra links"
        );
        if for_change {
            ensure!(!meta.permissions().readonly(), "SKILL.md is read-only");
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(
                    meta.uid() == nix::unistd::geteuid().as_raw(),
                    "SKILL.md is owned by another user"
                );
            }
        }
        ensure!(meta.len() <= LIMIT as u64, "SKILL.md exceeds 64 KiB");
        let mut content = String::with_capacity(meta.len() as usize);
        file.take(LIMIT as u64 + 1).read_to_string(&mut content)?;
        ensure!(content.len() <= LIMIT, "SKILL.md exceeds 64 KiB");
        Ok(content)
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use nix::{
        fcntl::{AtFlags, OFlag, openat, renameat},
        sys::stat::{Mode, mkdirat},
        unistd::{UnlinkatFlags, linkat, unlinkat},
    };
    use std::{ffi::OsStr, os::unix::fs::MetadataExt};

    pub(in super::super) struct Directory(File);

    pub(super) fn single_link(_: &File, meta: &std::fs::Metadata) -> io::Result<bool> {
        Ok(meta.nlink() == 1)
    }

    impl Directory {
        pub(in super::super) fn open(path: &Path, create: bool) -> io::Result<Self> {
            let mut parts = path.components();
            if parts.next() != Some(Component::RootDir) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let mut dir = Self(File::open("/")?);
            for part in parts {
                let Component::Normal(name) = part else {
                    return Err(io::ErrorKind::InvalidInput.into());
                };
                dir = match dir.child(name) {
                    Err(err) if create && err.kind() == io::ErrorKind::NotFound => {
                        dir.mkdir(name)?;
                        dir.child(name)?
                    }
                    result => result?,
                };
            }
            Ok(dir)
        }

        pub(in super::super) fn child(&self, name: &OsStr) -> io::Result<Self> {
            let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
            Ok(Self(openat(&self.0, name, flags, Mode::empty())?.into()))
        }

        pub(in super::super) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
            Ok(mkdirat(&self.0, name, Mode::S_IRWXU)?)
        }

        pub(in super::super) fn remove_empty(&self, name: &OsStr) {
            let _ = unlinkat(&self.0, name, UnlinkatFlags::RemoveDir);
        }

        pub(super) fn document(&self) -> io::Result<File> {
            let flags = OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
            Ok(openat(&self.0, FILE, flags, Mode::empty())?.into())
        }

        pub(in super::super) fn delete(&self) -> io::Result<()> {
            Ok(unlinkat(&self.0, FILE, UnlinkatFlags::NoRemoveDir)?)
        }

        pub(in super::super) fn write(&self, content: &str, install: bool) -> Result<()> {
            let tmp = format!(".skill-{}", uuid::Uuid::new_v4());
            let flags = OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_CREAT | OFlag::O_EXCL;
            let mut file = File::from(openat(
                &self.0,
                tmp.as_str(),
                flags,
                Mode::S_IRUSR | Mode::S_IWUSR,
            )?);
            let result = (|| -> Result<()> {
                file.write_all(content.as_bytes())?;
                file.sync_all()?;
                if install {
                    linkat(&self.0, tmp.as_str(), &self.0, FILE, AtFlags::empty())?;
                } else {
                    renameat(&self.0, tmp.as_str(), &self.0, FILE)?;
                }
                Ok(())
            })();
            if install || result.is_err() {
                let _ = unlinkat(&self.0, tmp.as_str(), UnlinkatFlags::NoRemoveDir);
            }
            result
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        ffi::OsStr,
        fs::{self, Metadata, OpenOptions},
        os::windows::{
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        },
        path::PathBuf,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFileInformationByHandle,
    };

    pub(in super::super) struct Directory {
        path: PathBuf,
        // No FILE_SHARE_DELETE: keep each ancestor from being replaced with a junction.
        _pins: Vec<File>,
    }

    pub(super) fn single_link(file: &File, meta: &Metadata) -> io::Result<bool> {
        let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        // SAFETY: the handle is live and success initializes all fields of info.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && unsafe { info.assume_init() }.nNumberOfLinks == 1)
    }

    impl Directory {
        pub(in super::super) fn open(path: &Path, create: bool) -> io::Result<Self> {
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
                let pin = || {
                    OpenOptions::new()
                        .read(true)
                        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                        .open(&prefix)
                };
                let file = match pin() {
                    Err(err) if create && err.kind() == io::ErrorKind::NotFound => {
                        fs::create_dir(&prefix)?;
                        pin()?
                    }
                    result => result?,
                };
                let meta = file.metadata()?;
                if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                pins.push(file);
            }
            Ok(Self {
                path: prefix,
                _pins: pins,
            })
        }

        pub(in super::super) fn child(&self, name: &OsStr) -> io::Result<Self> {
            Self::open(&self.path.join(name), false)
        }

        pub(in super::super) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
            fs::create_dir(self.path.join(name))
        }

        pub(in super::super) fn remove_empty(&self, name: &OsStr) {
            let _ = fs::remove_dir(self.path.join(name));
        }

        pub(super) fn document(&self) -> io::Result<File> {
            OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.path.join(FILE))
        }

        pub(in super::super) fn delete(&self) -> io::Result<()> {
            fs::remove_file(self.path.join(FILE))
        }

        pub(in super::super) fn write(&self, content: &str, install: bool) -> Result<()> {
            let mut tmp = tempfile::NamedTempFile::new_in(&self.path)?;
            tmp.write_all(content.as_bytes())?;
            tmp.as_file().sync_all()?;
            let path = self.path.join(FILE);
            if install {
                tmp.persist_noclobber(path)?;
            } else {
                tmp.persist(path)?;
            }
            Ok(())
        }
    }
}
