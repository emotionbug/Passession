//! Commit through Git (including hooks and signing) with two private indexes.
//! One starts at HEAD. The other starts at the user's index. Only the latter
//! is published, under Git's index.lock, after verifying the resulting tree.
use super::{Image, MAX_FILE, Tracked, blocks, files, safe_text, validate_path};
use crate::git::command;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Repo {
    pub root: PathBuf,
    directory: PathBuf,
    pub branch: String,
    pub head: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    mode: String,
    oid: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct State {
    head: Option<Entry>,
    index: Option<Entry>,
}

fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}
fn entry(row: &str, path: &str, index: bool) -> Result<Option<Entry>> {
    if row.is_empty() {
        return Ok(None);
    }
    let (info, name) = row.split_once('\t').context("Invalid Git entry")?;
    ensure!(
        name.strip_suffix('\0') == Some(path),
        "Select only regular files without index conflicts"
    );
    let fields: Vec<_> = info.split_ascii_whitespace().collect();
    let (mode, oid) = match fields.as_slice() {
        ["H", mode, oid, "0"] if index => (*mode, *oid),
        [mode, "blob", oid] if !index => (*mode, *oid),
        _ => bail!("Unsupported Git entry, sparse path or unresolved conflict"),
    };
    ensure!(
        matches!(mode, "100644" | "100755") && valid_oid(oid),
        "Symlinks and submodules cannot be selected"
    );
    Ok(Some(Entry {
        mode: mode.into(),
        oid: oid.into(),
    }))
}

struct Git<'a> {
    cwd: &'a Path,
    index: Option<&'a Path>,
    cancel: &'a CancellationToken,
}
impl<'a> Git<'a> {
    fn new(cwd: &'a Path, cancel: &'a CancellationToken) -> Self {
        Self {
            cwd,
            index: None,
            cancel,
        }
    }
    fn isolated(&self, index: &'a Path) -> Self {
        Self {
            index: Some(index),
            ..*self
        }
    }
    async fn run(&self, args: &[&str], allow_one: bool) -> Result<Option<String>> {
        let mut env: BTreeMap<String, String> = BTreeMap::from([
            ("GIT_NO_LAZY_FETCH".into(), "1".into()),
            ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
        ]);
        if let Some(index) = self.index {
            env.insert(
                "GIT_INDEX_FILE".into(),
                index.to_str().context("Invalid Git index path")?.into(),
            );
        }
        let mut cmd = Vec::new();
        if self.index.is_none() {
            cmd.extend(["-c".to_owned(), "core.fsmonitor=false".to_owned()]);
        }
        cmd.extend(args.iter().map(|s| s.to_string()));
        let timeout = if args[0] == "commit" {
            command::MUTATION_TIMEOUT
        } else {
            Duration::from_secs(5)
        };
        let out = command::run(
            self.cwd,
            &cmd,
            &env,
            self.cancel.clone(),
            MAX_FILE + 4096,
            timeout,
        )
        .await?;
        if allow_one && out.status == 1 {
            return Ok(None);
        }
        ensure!(
            out.status == 0,
            "Git {} failed; inspect the checkout and repository settings",
            args[0]
        );
        Ok(Some(String::from_utf8(out.stdout)?))
    }
    async fn get(&self, args: &[&str]) -> Result<String> {
        self.run(args, false).await?.context("Missing Git result")
    }
    async fn line(&self, args: &[&str]) -> Result<String> {
        Ok(self.get(args).await?.trim_end_matches(['\n', '\r']).into())
    }
    async fn blob(&self, entry: &Option<Entry>) -> Result<Option<Image>> {
        let Some(entry) = entry else {
            return Ok(None);
        };
        ensure!(valid_oid(&entry.oid), "Invalid Git object");
        let text = self.get(&["cat-file", "blob", &entry.oid]).await?;
        safe_text(&text)?;
        Ok(Some(Image {
            text,
            mode: if entry.mode == "100755" { 0o755 } else { 0o644 },
        }))
    }
    async fn update(
        &self,
        path: &str,
        image: &Option<Image>,
        scratch: &Path,
    ) -> Result<Option<Entry>> {
        let Some(image) = image else {
            self.get(&[
                "--literal-pathspecs",
                "update-index",
                "--force-remove",
                "--",
                path,
            ])
            .await?;
            return Ok(None);
        };
        let file = scratch.join("contents");
        tokio::fs::write(&file, &image.text).await?;
        let name = file.to_str().context("Invalid scratch path")?;
        let raw = self
            .line(&["hash-object", "--no-filters", "--", name])
            .await?;
        let oid = self
            .line(&["hash-object", "-w", &format!("--path={path}"), "--", name])
            .await?;
        ensure!(
            valid_oid(&oid) && oid == raw,
            "Git filters or line-ending settings change the selection; commit manually"
        );
        let mode = if image.mode & 0o100 != 0 {
            "100755"
        } else {
            "100644"
        };
        self.get(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("{mode},{oid},{path}"),
        ])
        .await?;
        Ok(Some(Entry {
            mode: mode.into(),
            oid,
        }))
    }
}

impl Repo {
    pub async fn open(cwd: &Path, cancel: &CancellationToken) -> Result<Self> {
        ensure!(cwd.is_absolute(), "Use an absolute session directory");
        let canonical = tokio::fs::canonicalize(cwd).await?;
        #[cfg(unix)]
        ensure!(
            canonical == cwd,
            "Use a canonical session directory without links"
        );
        for key in [
            "GIT_INDEX_FILE",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
        ] {
            ensure!(
                std::env::var_os(key).is_none(),
                "Custom Git paths are not supported"
            );
        }
        let git = Git::new(cwd, cancel);
        let top = git
            .line(&["rev-parse", "--show-toplevel"])
            .await
            .context("Open a session inside a Git checkout")?;
        let root = tokio::fs::canonicalize(&top).await?;
        let directory = PathBuf::from(git.line(&["rev-parse", "--absolute-git-dir"]).await?);
        ensure!(
            canonical.starts_with(&root) && directory.is_absolute(),
            "Invalid checkout directory"
        );
        let directory = tokio::fs::canonicalize(directory).await?;
        let git = Git::new(&root, cancel);
        let head = git
            .run(&["rev-parse", "--verify", "--quiet", "HEAD"], true)
            .await?
            .map(|s| s.trim().to_string());
        let branch = git
            .run(&["symbolic-ref", "-q", "HEAD"], true)
            .await?
            .unwrap_or_default()
            .trim()
            .to_string();
        ensure!(
            head.as_ref().is_none_or(|h| valid_oid(h)) && (head.is_some() || !branch.is_empty()),
            "Invalid HEAD"
        );
        Ok(Self {
            root,
            directory,
            head,
            branch,
        })
    }
    fn relative(&self, cwd: &Path, path: &str) -> Result<String> {
        validate_path(path)?;
        #[cfg(windows)]
        let cwd = cwd.canonicalize()?;
        let name = cwd.strip_prefix(&self.root)?.join(path);
        let name = name.to_str().context("Invalid path")?.replace('\\', "/");
        command::safe_path(&name)?;
        Ok(name)
    }
    pub async fn state(&self, cwd: &Path, path: &str, cancel: &CancellationToken) -> Result<State> {
        let name = self.relative(cwd, path)?;
        let mut parent = cwd.to_owned();
        for component in path.split('/').take(path.split('/').count() - 1) {
            parent.push(component);
            ensure!(
                !tokio::fs::try_exists(parent.join(".git")).await?,
                "Nested checkouts require their own session"
            );
        }
        let git = Git::new(&self.root, cancel);
        let index = git
            .get(&[
                "--literal-pathspecs",
                "ls-files",
                "-v",
                "--stage",
                "-z",
                "--",
                &name,
            ])
            .await?;
        let index = entry(&index, &name, true)?;
        let head = if let Some(id) = &self.head {
            let tree = git
                .get(&["--literal-pathspecs", "ls-tree", "-z", id, "--", &name])
                .await?;
            entry(&tree, &name, false)?
        } else {
            None
        };
        if index.is_none() && head.is_none() {
            ensure!(
                git.run(&["check-ignore", "-q", "--", &name], true)
                    .await?
                    .is_none(),
                "Ignored files cannot be captured"
            );
        }
        Ok(State { head, index })
    }
    pub async fn fence(
        &self,
        cwd: &Path,
        file: &Tracked,
        expected: &Option<Image>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        ensure!(
            Self::open(cwd, cancel).await? == *self
                && self.state(cwd, &file.path, cancel).await? == file.current
                && &files::read(cwd, &file.path)? == expected,
            "Conflict: checkout, index or file changed after capture"
        );
        ensure!(!cancel.is_cancelled(), "Request cancelled");
        Ok(())
    }
    pub async fn commit(
        &self,
        cwd: &Path,
        file: &Tracked,
        selected: &BTreeSet<usize>,
        message: &str,
        cancel: &CancellationToken,
    ) -> Result<(String, State)> {
        ensure!(
            !message.trim().is_empty() && message.len() <= 2048 && !message.contains('\0'),
            "Enter a commit message up to 2 KiB"
        );
        let path = self.relative(cwd, &file.path)?;
        let dir = &self.directory;
        for state in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
            "sequencer",
            "BISECT_LOG",
        ] {
            ensure!(
                !tokio::fs::try_exists(dir.join(state)).await?,
                "Finish the in-progress Git operation first"
            );
        }
        let index = dir.join("index");
        let lock = dir.join("index.lock");
        let handle = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .context("Git index is locked")?;
        let lock = tempfile::TempPath::try_from_path(lock)?;
        drop(handle);
        let git = Git::new(&self.root, cancel);
        ensure!(
            git.get(&["ls-files", "-u", "-z"]).await?.is_empty(),
            "Resolve index conflicts first"
        );
        let scratch = tempfile::Builder::new()
            .prefix("passession-blocks-")
            .tempdir_in(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o700))?;
        }
        let staged = scratch.path().join("staged");
        let preserved = scratch.path().join("preserved");
        let isolated = git.isolated(&staged);
        let user = git.isolated(&preserved);
        match tokio::fs::symlink_metadata(&index).await {
            Ok(meta) => {
                ensure!(
                    meta.is_file() && meta.len() <= 64 * 1024 * 1024,
                    "Unsupported or oversized Git index"
                );
                tokio::fs::copy(&index, &preserved).await?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                user.get(&["read-tree", "--empty"]).await?;
            }
            Err(e) => return Err(e.into()),
        }
        isolated
            .get(&["read-tree", self.head.as_deref().unwrap_or("--empty")])
            .await?;
        let blocks = blocks::diff(&file.before, &file.after);
        let combined = selected.union(&file.committed).copied().collect();
        let project = |base: &Option<Image>| {
            blocks::project(&file.before, &file.after, base, &blocks, &combined)
        };
        let base = git.blob(&file.original.head).await?;
        let proposed = project(&base)?;
        let next = if file.original.head == file.original.index {
            proposed.clone()
        } else {
            project(&git.blob(&file.original.index).await?)?
        };
        let head = isolated.update(&path, &proposed, scratch.path()).await?;
        ensure!(head != file.current.head, "Selection does not change HEAD");
        let entry = user.update(&path, &next, scratch.path()).await?;
        let tree = isolated.line(&["write-tree"]).await?;
        tokio::fs::copy(&preserved, &lock).await?;
        let expected = file.render(&blocks)?;
        self.fence(cwd, file, &expected, cancel).await?;
        // Once submitted, losing the connection must not strand a successful
        // commit with the old index. Do not retry an uncertain Git outcome.
        let settle = CancellationToken::new();
        let isolated = Git::new(&self.root, &settle).isolated(&staged);
        let status = isolated.get(&["commit", "-m", message]).await;
        let after = Self::open(cwd, &settle)
            .await
            .context("Commit outcome unknown; inspect Git before retrying")?;
        if after.head == self.head {
            status?;
            bail!("Git did not advance HEAD");
        }
        let sha = after
            .head
            .context("Commit outcome unknown; HEAD is missing")?;
        let result = async {
            let actual = isolated
                .line(&["show", "-s", "--format=%T %P", "--no-show-signature", &sha])
                .await?;
            let intended = match &self.head {
                Some(id) => format!("{tree} {id}"),
                None => tree,
            };
            ensure!(
                actual == intended && after.branch == self.branch,
                "Commit tree, parent or branch changed"
            );
            tokio::fs::rename(&lock, &index).await?;
            status?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        result.with_context(|| {
            format!("Commit {sha} exists; inspect hooks, branch and index before continuing")
        })?;
        Ok((sha, State { head, index: entry }))
    }
}
impl State {
    pub fn staged(&self) -> bool {
        self.index != self.head
    }
    pub fn tracked(&self) -> bool {
        self.index.is_some() || self.head.is_some()
    }
    pub fn unstaged(&self, before: &Option<Image>) -> bool {
        use sha1::Digest;
        let (Some(entry), Some(image)) = (&self.index, before) else {
            return self.index.is_some() != before.is_some();
        };
        let header = format!("blob {}\0", image.text.len());
        let oid = if entry.oid.len() == 40 {
            hex::encode(
                sha1::Sha1::new()
                    .chain_update(header)
                    .chain_update(&image.text)
                    .finalize(),
            )
        } else {
            hex::encode(
                sha2::Sha256::new()
                    .chain_update(header)
                    .chain_update(&image.text)
                    .finalize(),
            )
        };
        oid != entry.oid || (entry.mode == "100755") != (image.mode & 0o100 != 0)
    }
}
