//! Read only Git metadata. `status` and worktree diffs can invoke project clean
//! filters. Compare blobs ourselves; transformations other than CRLF can make
//! a file look changed. Both sides of a rename remain individual change roots.
use crate::git::command;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{ErrorKind, Read},
    path::Path,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const MAX_FILES: usize = 12_000;
const MAX_BYTES: usize = 96 << 20;
const MAX_FILE: usize = 4 << 20;
const GIT_ERROR: &str = "Test selection requires a readable Git checkout";

#[derive(Default)]
pub(in crate::agent) struct Checkout {
    pub revision: String,
    pub changed: BTreeSet<String>,
    pub partial: bool,
    pub digests: BTreeMap<String, String>,
    pub(super) sources: BTreeMap<String, String>,
}

fn visible(path: &str) -> bool {
    path.len() <= 384
        && path.split('/').all(|s| {
            !s.is_empty()
                && !s.starts_with('.')
                && !s.ends_with('.')
                && s.trim() == s
                && !s.contains([':', '\\'])
                && !s.chars().any(|c| {
                    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
                && !matches!(
                    s,
                    "target"
                        | "node_modules"
                        | "vendor"
                        | "dist"
                        | "build"
                        | "coverage"
                        | "__pycache__"
                        | "venv"
                        | "id_rsa"
                        | "id_dsa"
                        | "id_ecdsa"
                        | "id_ed25519"
                )
                && !s.split(['.', '-', '_']).any(|part| {
                    [
                        "secret",
                        "secrets",
                        "credentials",
                        "password",
                        "passwords",
                        "keychain",
                        "apikey",
                        "pem",
                        "key",
                        "p12",
                        "pfx",
                        "token",
                        "tokens",
                    ]
                    .iter()
                    .any(|x| part.eq_ignore_ascii_case(x))
                })
        })
}

async fn git(root: &Path, args: &[&str], cancel: &CancellationToken) -> Result<Vec<u8>> {
    let head = args.first() == Some(&"rev-parse");
    let args: Vec<_> = ["-c", "core.fsmonitor=false", "--no-pager"]
        .into_iter()
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    let env = BTreeMap::from([
        ("GIT_NO_LAZY_FETCH".into(), "1".into()),
        ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
    ]);
    let out = command::run(
        root,
        &args,
        &env,
        cancel.clone(),
        4 << 20,
        Duration::from_secs(6),
    )
    .await
    .context(GIT_ERROR)?;
    // An unborn branch has no HEAD but may already have staged additions.
    if head && out.status == 1 {
        return Ok(Vec::new());
    }
    ensure!(out.status == 0, GIT_ERROR);
    Ok(out.stdout)
}

fn matches_index(bytes: &[u8], oid: &str) -> bool {
    let same = |bytes: &[u8]| {
        let header = format!("blob {}\0", bytes.len());
        if oid.len() == 64 {
            hex::encode(
                Sha256::new()
                    .chain_update(header)
                    .chain_update(bytes)
                    .finalize(),
            ) == oid
        } else {
            hex::encode(
                sha1::Sha1::new()
                    .chain_update(header)
                    .chain_update(bytes)
                    .finalize(),
            ) == oid
        }
    };
    if same(bytes) {
        return true;
    }
    if !bytes.contains(&b'\r') || bytes.contains(&0) {
        return false;
    }
    let normalized: Vec<_> = bytes
        .iter()
        .enumerate()
        .filter_map(|(i, &byte)| {
            (byte != b'\r' || bytes.get(i + 1) != Some(&b'\n')).then_some(byte)
        })
        .collect();
    same(&normalized)
}

// Keep the root descriptor pinned and resolve each component relative to its
// already-open parent, even if another process swaps a directory for a link.
#[cfg(unix)]
type Root = fs::File;
#[cfg(not(unix))]
type Root = Path;

#[cfg(unix)]
fn open_at(root: &fs::File, path: &Path, directory: bool) -> std::io::Result<fs::File> {
    use nix::{
        fcntl::{OFlag, openat},
        sys::stat::Mode,
    };
    let mut dir = None;
    let mut components = path.components().peekable();
    while let Some(part) = components.next() {
        let std::path::Component::Normal(name) = part else {
            return Err(ErrorKind::InvalidInput.into());
        };
        let mut flags = OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
        if directory || components.peek().is_some() {
            flags |= OFlag::O_DIRECTORY;
        }
        dir = Some(openat(dir.as_ref().unwrap_or(root), name, flags, Mode::empty())?.into());
    }
    dir.ok_or_else(|| ErrorKind::InvalidInput.into())
}

fn read_file(root: &Root, path: &str, limit: usize) -> Result<Option<(Vec<u8>, bool)>> {
    #[cfg(unix)]
    let opened = open_at(root, Path::new(path), false);
    #[cfg(not(unix))]
    let opened = {
        let full = root.join(path);
        full.canonicalize().and_then(|resolved| {
            if resolved != full {
                return Err(ErrorKind::InvalidInput.into());
            }
            fs::File::open(full)
        })
    };
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    #[cfg(unix)]
    ensure!(
        std::os::unix::fs::MetadataExt::nlink(&metadata) == 1,
        "Hard-linked file"
    );
    ensure!(
        metadata.is_file() && metadata.len() <= limit as u64,
        "File changed"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 == metadata.len(), "File changed");
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o100 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    Ok(Some((bytes, executable)))
}

fn paths<'a>(bytes: &'a [u8], partial: &mut bool) -> impl Iterator<Item = &'a str> {
    bytes
        .split(|b| *b == 0)
        .filter(|row| !row.is_empty())
        .filter_map(move |row| {
            let path = std::str::from_utf8(row).ok();
            *partial |= path.is_none();
            path
        })
}

fn inspect(
    root: &Path,
    records: [Vec<u8>; 4],
    sources: bool,
    cancel: &CancellationToken,
) -> Result<Checkout> {
    #[cfg(unix)]
    let pinned = {
        let base = fs::File::open("/")?;
        if root == Path::new("/") {
            base
        } else {
            open_at(&base, root.strip_prefix("/")?, true)?
        }
    };
    #[cfg(unix)]
    let root = &pinned;
    let mut snapshot = Checkout::default();
    let mut hash = Sha256::new();
    for record in &records {
        hash.update((record.len() as u64).to_be_bytes());
        hash.update(record);
    }
    let [_, staged, tracked, untracked] = &records;
    let mut entries = BTreeMap::new();
    let mut partial = [tracked, untracked, staged]
        .iter()
        .any(|bytes| memchr::memchr_iter(0, bytes).take(MAX_FILES + 1).count() > MAX_FILES);
    for row in paths(tracked, &mut partial).take(MAX_FILES + 1) {
        let (info, path) = row.split_once('\t').context(GIT_ERROR)?;
        let mut fields = info.split_ascii_whitespace();
        let mode = fields.next().context(GIT_ERROR)?;
        let oid = fields.next().context(GIT_ERROR)?;
        if fields.next() != Some("0") || !matches!(mode, "100644" | "100755") {
            snapshot.partial = true;
            continue;
        }
        entries.insert(path, Some((mode, oid)));
    }
    for path in paths(untracked, &mut partial).take(MAX_FILES + 1) {
        entries.insert(path, None);
    }
    for path in paths(staged, &mut partial).take(MAX_FILES + 1) {
        if visible(path) {
            snapshot.changed.insert(path.to_owned());
        } else {
            snapshot.partial = true;
        }
    }
    snapshot.partial |= partial || entries.len() > MAX_FILES || snapshot.changed.len() > MAX_FILES;
    let mut remaining = MAX_BYTES;
    for (path, index) in entries.into_iter().take(MAX_FILES) {
        ensure!(!cancel.is_cancelled(), "Canceled");
        if !visible(path) {
            snapshot.partial |= index.is_none();
            continue;
        }
        hash.update((path.len() as u64).to_be_bytes());
        hash.update(path);
        let (bytes, executable) = match read_file(root, path, remaining.min(MAX_FILE)) {
            Ok(Some(file)) => file,
            Ok(None) => {
                hash.update([0]);
                snapshot.changed.insert(path.to_owned());
                continue;
            }
            Err(_) => {
                hash.update([1]);
                snapshot.partial = true;
                continue;
            }
        };
        remaining -= bytes.len();
        let digest = Sha256::digest(&bytes);
        hash.update([2, u8::from(executable)]);
        hash.update(digest);
        snapshot
            .digests
            .insert(path.to_owned(), hex::encode(digest));
        if index.is_none_or(|(mode, oid)| {
            (cfg!(unix) && executable != (mode == "100755")) || !matches_index(&bytes, oid)
        }) {
            snapshot.changed.insert(path.to_owned());
        }
        if sources && super::graph::source(path) {
            if bytes.len() <= 512 << 10
                && !bytes.contains(&0)
                && let Ok(code) = String::from_utf8(bytes)
            {
                snapshot.sources.insert(path.to_owned(), code);
            } else {
                snapshot.partial = true;
            }
        }
    }
    snapshot.revision = hex::encode(hash.finalize());
    Ok(snapshot)
}

pub(super) async fn capture(
    root: &Path,
    cancel: &CancellationToken,
    sources: bool,
) -> Result<Checkout> {
    ensure!(
        [
            "GIT_INDEX_FILE",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR"
        ]
        .iter()
        .all(|key| std::env::var_os(key).is_none()),
        GIT_ERROR
    );
    let head = git(root, &["rev-parse", "--verify", "--quiet", "HEAD"], cancel).await?;
    let staged = git(
        root,
        &[
            "diff",
            "--cached",
            "--relative",
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=all",
            "-z",
            "--",
            ".",
        ],
        cancel,
    )
    .await?;
    let tracked = git(root, &["ls-files", "--stage", "-z", "--", "."], cancel).await?;
    let untracked = git(
        root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ],
        cancel,
    )
    .await?;
    let cancel = cancel.clone();
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        inspect(&root, [head, staged, tracked, untracked], sources, &cancel)
    })
    .await?
}

pub(in crate::agent) async fn checkout(
    root: &Path,
    cancel: &CancellationToken,
) -> Result<Checkout> {
    capture(root, cancel, false).await
}
