use crate::transport::RequestContext;
use anyhow::{Result, anyhow, ensure};
use std::{
    fs::{self, File, Metadata},
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tempfile::{NamedTempFile, TempPath};

pub(super) const IDLE: Duration = Duration::from_secs(60);

pub(super) fn require_channel(context: &RequestContext, permission: &str) -> Result<()> {
    ensure!(
        context.is_routed() && context.is_host_channel(),
        "Peer file transfers require a connected host route"
    );
    ensure!(
        context.allows(permission),
        "Peer file transfer requires {permission}"
    );
    ensure!(context.is_live(), "Peer file transfer source disconnected");
    Ok(())
}

fn validate_path(path: &Path) -> Result<()> {
    for part in path.components() {
        ensure!(part != Component::ParentDir, "File paths cannot contain ..");
        #[cfg(windows)]
        match part {
            Component::Prefix(prefix) => {
                use std::path::Prefix;
                ensure!(
                    matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
                        && path.is_absolute(),
                    "Expected an absolute local drive path"
                );
            }
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                let stem = name
                    .split('.')
                    .next()
                    .unwrap()
                    .trim_end()
                    .to_ascii_uppercase();
                let device = matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                ) || stem
                    .strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT"))
                    .is_some_and(|n| {
                        matches!(
                            n,
                            "0" | "1"
                                | "2"
                                | "3"
                                | "4"
                                | "5"
                                | "6"
                                | "7"
                                | "8"
                                | "9"
                                | "¹"
                                | "²"
                                | "³"
                        )
                    });
                ensure!(
                    !device && !name.contains([':', '/']) && !name.ends_with(['.', ' ']),
                    "Invalid Windows file path"
                );
            }
            _ => {}
        }
    }
    Ok(())
}

fn canonical_name(path: &Path, canonical: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::projects::store::equivalent_paths(
            &path.to_string_lossy(),
            &canonical.to_string_lossy(),
        )
    }
    #[cfg(not(windows))]
    {
        path == canonical
    }
}

fn ensure_regular(metadata: &Metadata) -> Result<()> {
    ensure!(
        metadata.is_file(),
        "Expected a regular file, not a link or device"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        ensure!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "Expected a regular file"
        );
    }
    Ok(())
}

/// Unlike ordinary explorer requests, transfers cannot follow aliases out of a workspace.
/// Resolve the parent independently: the final component may not exist yet.
pub(crate) async fn resolve(root: Option<&Path>, path: &str) -> Result<PathBuf> {
    let input = Path::new(path);
    validate_path(input)?;
    let name = input
        .file_name()
        .ok_or_else(|| anyhow!("A file path is required"))?;
    ensure!(
        !path.contains('\0') && path.rsplit(std::path::is_separator).next() == name.to_str(),
        "Expected a file path"
    );
    let requested = match root {
        Some(root) => {
            validate_path(root)?;
            ensure!(root.is_absolute(), "File transfer cwd must be absolute");
            ensure!(
                input.is_absolute() || !input.has_root(),
                "Invalid relative file path"
            );
            root.join(input)
        }
        None => {
            ensure!(input.is_absolute(), "Local file path must be absolute");
            input.to_owned()
        }
    };
    let parent = requested.parent().unwrap();
    let directory = tokio::fs::canonicalize(parent).await?;
    ensure!(
        tokio::fs::metadata(&directory).await?.is_dir(),
        "File parent must be an existing directory"
    );
    if let Some(root) = root {
        let cwd = tokio::fs::canonicalize(root).await?;
        ensure!(
            canonical_name(root, &cwd),
            "File transfer cwd must be canonical"
        );
        ensure!(
            directory.starts_with(&cwd) && canonical_name(parent, &directory),
            "File path must stay inside cwd without symlinks or junctions"
        );
    }
    let resolved = directory.join(name);
    match tokio::fs::symlink_metadata(&resolved).await {
        Ok(metadata) => ensure_regular(&metadata)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(resolved)
}

#[cfg(target_os = "linux")]
fn descriptor_path(file: &File) -> PathBuf {
    use std::os::fd::AsRawFd;
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub(crate) fn open(path: &Path) -> Result<File> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        File::options()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?
    };
    #[cfg(not(windows))]
    let file = super::open_no_follow(path)?;
    ensure_regular(&file.metadata()?)?;
    #[cfg(target_os = "linux")]
    let current = fs::read_link(descriptor_path(&file))?;
    #[cfg(not(target_os = "linux"))]
    let current = fs::canonicalize(path)?;
    ensure!(current == path, "File path changed during transfer");
    Ok(file)
}

pub(crate) struct Destination {
    staging: TempPath,
    path: PathBuf,
    overwrite: bool,
    // Anchor both rename and TempPath's cleanup even if the parent is replaced.
    #[cfg(target_os = "linux")]
    directory: File,
}

fn check_target(path: &Path, overwrite: bool) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure_regular(&metadata)?;
            ensure!(overwrite, "Destination already exists: {}", path.display());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

impl Destination {
    pub(crate) async fn prepare(path: PathBuf, overwrite: bool) -> Result<(tokio::fs::File, Self)> {
        tokio::task::spawn_blocking(move || {
            let parent = path
                .parent()
                .ok_or_else(|| anyhow!("Missing destination parent"))?;
            ensure!(
                fs::canonicalize(parent)? == parent,
                "Destination parent changed"
            );
            check_target(&path, overwrite)?;
            #[cfg(target_os = "linux")]
            let directory = {
                use std::os::unix::fs::OpenOptionsExt;
                File::options()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_PATH)
                    .open(parent)?
            };
            #[cfg(target_os = "linux")]
            let parent = {
                let anchor = descriptor_path(&directory);
                ensure!(
                    fs::read_link(&anchor)? == parent,
                    "Destination parent changed"
                );
                anchor
            };
            let (file, staging) = NamedTempFile::new_in(parent)?.into_parts();
            let destination = Self {
                staging,
                path,
                overwrite,
                #[cfg(target_os = "linux")]
                directory,
            };
            Ok((tokio::fs::File::from_std(file), destination))
        })
        .await?
    }

    pub(crate) async fn persist(self) -> Result<()> {
        // Move the whole guard into the worker so staging always drops before
        // the directory handle, including when the parent check fails.
        tokio::task::spawn_blocking(move || self.publish()).await?
    }

    fn publish(self) -> Result<()> {
        let parent = self.path.parent().unwrap();
        #[cfg(target_os = "linux")]
        let current = fs::read_link(descriptor_path(&self.directory))?;
        #[cfg(not(target_os = "linux"))]
        let current = fs::canonicalize(parent)?;
        ensure!(
            current == parent,
            "Destination parent changed during transfer"
        );
        let target = self.staging.with_file_name(self.path.file_name().unwrap());
        ensure_regular(&fs::symlink_metadata(&self.staging)?)?;
        check_target(&target, self.overwrite)?;
        let result = if self.overwrite {
            self.staging.persist(target)
        } else {
            self.staging.persist_noclobber(target)
        };
        // PathPersistError owns the rejected TempPath. Drop it while the
        // directory descriptor still anchors cleanup.
        result.map_err(|failure| failure.error.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn transfer_paths_require_containment_and_an_existing_parent() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let output = root.join("two words 한글");
        let absolute = output.to_str().unwrap();
        assert_eq!(
            resolve(Some(&root), "two words 한글").await.unwrap(),
            output
        );
        assert_eq!(resolve(Some(&root), absolute).await.unwrap(), output);
        assert_eq!(resolve(None, absolute).await.unwrap(), output);
        assert!(resolve(None, "relative").await.is_err());
        for invalid in [
            "",
            ".",
            "sub/../file",
            "missing/file",
            "file/",
            "file/.",
            "file\0",
        ] {
            assert!(resolve(Some(&root), invalid).await.is_err(), "{invalid:?}");
        }
        let sibling = root.with_file_name("outside");
        assert!(
            resolve(Some(&root), sibling.to_str().unwrap())
                .await
                .is_err()
        );
        fs::create_dir(&output).unwrap();
        assert!(resolve(Some(&root), absolute).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transfer_paths_reject_devices_and_linked_parents_and_leaves() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        symlink(root.parent().unwrap(), root.join("dir")).unwrap();
        symlink("missing", root.join("dangling")).unwrap();
        assert!(resolve(Some(&root), "dir/output").await.is_err());
        assert!(resolve(Some(&root), "dangling").await.is_err());
        assert!(resolve(None, "/dev/null").await.is_err());
    }

    #[tokio::test]
    async fn destination_publishes_atomically_and_no_clobber_survives_a_race() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap().join("out");
        let (mut file, destination) = Destination::prepare(path.clone(), false).await.unwrap();
        file.write_all(b"partial").await.unwrap();
        drop(file.into_std().await);
        assert!(!path.exists());
        fs::write(&path, b"concurrent").unwrap();
        assert!(destination.persist().await.is_err());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
        let (mut file, destination) = Destination::prepare(path.clone(), true).await.unwrap();
        file.write_all(b"replacement").await.unwrap();
        file.flush().await.unwrap();
        drop(file);
        assert_eq!(fs::read(&path).unwrap(), b"concurrent");
        destination.persist().await.unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn parent_replacement_cannot_redirect_publication_or_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let parent = root.join("parent");
        let moved = root.join("moved");
        fs::create_dir(&parent).unwrap();
        let (file, destination) = Destination::prepare(parent.join("target"), true)
            .await
            .unwrap();
        drop(file);
        let unrelated = root.join(destination.staging.file_name().unwrap());
        fs::write(&unrelated, b"keep").unwrap();
        fs::rename(&parent, &moved).unwrap();
        std::os::unix::fs::symlink(&root, parent).unwrap();
        assert!(destination.persist().await.is_err());
        assert!(!root.join("target").exists());
        assert_eq!(fs::read(&unrelated).unwrap(), b"keep");
        assert_eq!(fs::read_dir(moved).unwrap().count(), 0);
    }
}
