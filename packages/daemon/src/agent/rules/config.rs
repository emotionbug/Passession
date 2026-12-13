//! Read the host's configured OMP profile, never session/workspace variables.
//! Only validated projections cross the wire. Backup contents remain local.
mod yaml;

use super::{
    AgentManager, BTreeMap, Context, Digest, Path, PathBuf, Result, Sha256, Value, bail, ensure,
    json, required, token,
};
use crate::agent::library;
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::Component,
};
use tempfile::NamedTempFile;

pub(super) static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const LIMIT: usize = 256 * 1024;
pub(super) const CHAT_ROLES: &[&str] = &[
    "default", "smol", "slow", "vision", "plan", "commit", "tiny", "memory", "task", "advisor",
    "widget",
];
const KIND_ROLES: &[&str] = &["image", "web", "speech", "dictation", "judge"];
const CHANGED: &str = "OMP settings changed. Reload and preview again.";

pub(super) struct Files {
    dir: PathBuf,
    backups: PathBuf,
}

pub(super) fn files(manager: &AgentManager, agent: &Value) -> Result<Option<Files>> {
    let app = manager.app()?;
    let entry = app.providers.entry(required(agent, "provider")?)?;
    if entry.spec.family != "omp" {
        return Ok(None);
    }
    let mut env = app.config.environment();
    env.extend(entry.spec.env.clone());
    let home = &app.user_home;
    for key in [
        if cfg!(windows) { "USERPROFILE" } else { "HOME" },
        "PI_CODING_AGENT_DIR",
    ] {
        ensure!(
            env.get(key)
                .is_none_or(|v| v.is_empty() || Path::new(v).is_absolute()),
            "Configure an absolute OMP home on the host"
        );
    }
    let dir = library::agent_dir(home, home, &env, &entry.spec.command, None)
        .map_err(|_| anyhow::anyhow!("Invalid host OMP profile"))?;
    Ok(Some(Files {
        dir,
        backups: app.home.join("agent-rules"),
    }))
}

pub(super) struct Request {
    action: String,
    revision: String,
    changes: BTreeMap<String, String>,
    proof: String,
    confirmed: bool,
}

impl Request {
    pub(super) fn parse(input: &Value) -> Result<Self> {
        ensure!(
            input.as_object().is_some_and(|m| m.keys().all(|k| matches!(
                k.as_str(),
                "action"
                    | "projectId"
                    | "provider"
                    | "revision"
                    | "changes"
                    | "token"
                    | "confirmed"
            ))),
            "Unknown settings field"
        );
        let changes = match input.get("changes") {
            None => BTreeMap::new(),
            Some(value) => {
                ensure!(
                    value.as_object().is_some_and(|m| m.len() <= 32
                        && m.iter().all(|(key, val)| key.len() <= 64
                            && val.as_str().is_some_and(|s| s.len() <= 1024))),
                    "Invalid OMP settings patch"
                );
                serde::Deserialize::deserialize(value)?
            }
        };
        Ok(Self {
            action: required(input, "action")?.into(),
            revision: input["revision"].as_str().unwrap_or_default().into(),
            changes,
            proof: input["token"].as_str().unwrap_or_default().into(),
            confirmed: input["confirmed"] == true,
        })
    }
}

fn directory(dir: &Path, create: bool) -> Result<()> {
    ensure!(
        dir.is_absolute(),
        "OMP configuration directory is not absolute"
    );
    let mut path = PathBuf::new();
    for component in dir.components() {
        path.push(component);
        match component {
            Component::RootDir | Component::Prefix(_) => continue,
            Component::Normal(_) => (),
            _ => bail!("Unsafe configuration directory"),
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if !create {
                    return Ok(());
                }
                let mut builder = fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(&path)?;
                fs::symlink_metadata(&path)?
            }
            Err(e) => return Err(e.into()),
        };
        ensure!(
            meta.is_dir(),
            "OMP configuration directories cannot be links"
        );
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                meta.file_attributes() & 0x400 == 0,
                "OMP configuration directories cannot be junctions"
            );
        }
    }
    Ok(())
}

fn read(path: &Path, backup: bool) -> Result<Option<String>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "Expected a regular OMP configuration file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.nlink() == 1
                && meta.uid() == nix::unistd::geteuid().as_raw()
                && (!backup || meta.mode() & 0o077 == 0),
            "Expected an owner-controlled OMP file without extra links"
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "Expected a regular OMP configuration file"
        );
    }
    let limit = LIMIT + if backup { 128 } else { 0 };
    ensure!(meta.len() <= limit as u64, "OMP settings exceed 256 KiB");
    let mut raw = String::with_capacity(meta.len() as usize);
    file.take(limit as u64 + 1).read_to_string(&mut raw)?;
    ensure!(raw.len() <= limit, "OMP settings exceed 256 KiB");
    Ok(Some(raw))
}

fn stage(dir: &Path, parts: &[&str]) -> Result<NamedTempFile> {
    directory(dir, true)?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    for part in parts {
        tmp.write_all(part.as_bytes())?;
    }
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

fn sync(_dir: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(_dir)?.sync_all()?;
    Ok(())
}

struct Snapshot {
    file: &'static str,
    raw: Option<String>,
    identity: String,
}

impl Snapshot {
    fn revision(&self, raw: Option<&str>) -> String {
        token(
            &self.identity,
            if raw.is_some() { "present" } else { "absent" },
            raw.unwrap_or_default().as_bytes(),
        )
    }
}

impl Files {
    fn snapshot(&self) -> Result<Snapshot> {
        directory(&self.dir, false)?;
        let mut file = "config.yml";
        let mut raw = read(&self.dir.join(file), false)?;
        if raw.is_none() {
            raw = read(&self.dir.join("config.yaml"), false)?;
            if raw.is_some() {
                file = "config.yaml";
            } else {
                ensure!(
                    !self.dir.join("config.json").try_exists()?,
                    "Migrate the legacy config.json with OMP before editing"
                );
            }
        }
        let identity = hex::encode(Sha256::digest(
            self.dir.join(file).as_os_str().as_encoded_bytes(),
        ));
        Ok(Snapshot {
            file,
            raw,
            identity,
        })
    }

    pub(super) fn roles(&self) -> Result<BTreeMap<String, String>> {
        let current = self.snapshot()?;
        yaml::roles(current.raw.as_deref().unwrap_or_default())
    }

    pub(super) fn operate(
        &self,
        request: Request,
        owner: &str,
        live: impl Fn() -> bool,
    ) -> Result<Value> {
        let before = self.snapshot()?;
        let revision = before.revision(before.raw.as_deref());
        let action = request.action.as_str();
        ensure!(action == "config" || request.revision == revision, CHANGED);
        let backup_path = self.backups.join(format!("omp-{}.bak", before.identity));
        directory(&self.backups, false)?;
        let backup = read(&backup_path, true)?;
        // A backup belongs to exactly the bytes produced by the preceding apply.
        // Never restore old credentials on top of subsequent native edits.
        let previous = backup
            .as_deref()
            .and_then(|raw| raw.split_once('\n'))
            .filter(|(after, _)| *after == revision)
            .and_then(|(_, saved)| {
                if saved == "0" {
                    Some(None)
                } else {
                    saved.strip_prefix('1').map(Some)
                }
            });
        let original = before.raw.as_deref().unwrap_or_default();
        let view = |raw: Option<&str>, has_backup: bool| -> Result<Value> {
            Ok(
                json!({"fields":yaml::fields(raw.unwrap_or_default())?,"revision":before.revision(raw),"backup":has_backup,"file":before.file,"exists":raw.is_some()}),
            )
        };
        if action == "config" {
            return view(before.raw.as_deref(), previous.is_some());
        }
        let restore = matches!(action, "previewRestore" | "restore");
        let edited;
        let next = if restore {
            ensure!(
                request.changes.is_empty(),
                "Restoration cannot include edits"
            );
            previous.context("No matching private backup. Reload OMP settings.")?
        } else {
            edited = yaml::patch(original, &request.changes)?;
            Some(edited.as_str())
        };
        let after = before.revision(next);
        let proof = token(owner, &revision, format!("{restore}:{after}").as_bytes());
        let mut result = view(next, !restore)?;
        if matches!(action, "previewConfig" | "previewRestore") {
            result["token"] = json!(proof);
            return Ok(result);
        }
        ensure!(
            request.confirmed && request.proof == proof,
            "Review and confirm the current OMP settings first"
        );
        ensure!(live(), "OMP settings change canceled");
        let staged = next.map(|raw| stage(&self.dir, &[raw])).transpose()?;
        let current = || -> Result<()> {
            let fresh = self.snapshot()?;
            ensure!(fresh.revision(fresh.raw.as_deref()) == revision, CHANGED);
            ensure!(live(), "OMP settings change canceled");
            Ok(())
        };
        if !restore {
            let marker = if before.raw.is_some() { "\n1" } else { "\n0" };
            let private = stage(&self.backups, &[&after, marker, original])?;
            current()?;
            private.persist(&backup_path).map_err(|e| e.error)?;
            sync(&self.backups)?;
        }
        current()?;
        let path = self.dir.join(before.file);
        match staged {
            Some(tmp) if before.raw.is_none() => {
                tmp.persist_noclobber(&path).map_err(|e| e.error)?;
            }
            Some(tmp) => {
                tmp.persist(&path).map_err(|e| e.error)?;
            }
            None => fs::remove_file(path)?,
        }
        sync(&self.dir)?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn run(files: &Files, input: Value) -> Result<Value> {
        files.operate(Request::parse(&input)?, "owner", || true)
    }
    #[test]
    fn backup_restores_exact_bytes_only_at_reviewed_revision() -> Result<()> {
        let root = tempfile::tempdir()?;
        let files = Files {
            dir: root.path().canonicalize()?.join("agent"),
            backups: root.path().canonicalize()?.join("backups"),
        };
        fs::create_dir(&files.dir)?;
        let path = files.dir.join("config.yaml");
        let original =
            "# keep\nauth:\n  broker:\n    token: not-for-client\ndefaultThinkingLevel: low\n";
        fs::write(&path, original)?;
        let start = run(&files, json!({"action":"config"}))?;
        assert!(!start.to_string().contains("not-for-client"));
        let mut edit = json!({"action":"previewConfig","revision":start["revision"],"changes":{"defaultThinkingLevel":"high"}});
        let preview = run(&files, edit.clone())?;
        edit["action"] = json!("applyConfig");
        edit["confirmed"] = json!(true);
        edit["token"] = preview["token"].clone();
        assert!(
            files
                .operate(Request::parse(&edit)?, "other", || true)
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path)?, original);
        let changed = run(&files, edit.clone())?;
        assert!(run(&files, edit).is_err());
        let mut restore = json!({"action":"previewRestore","revision":changed["revision"]});
        let review = run(&files, restore.clone())?;
        restore["action"] = json!("restore");
        restore["confirmed"] = json!(true);
        restore["token"] = review["token"].clone();
        let saved = fs::read(&path)?;
        fs::write(&path, "# newer settings")?;
        assert!(run(&files, restore.clone()).is_err());
        assert_eq!(fs::read_to_string(&path)?, "# newer settings");
        fs::write(&path, saved)?;
        run(&files, restore)?;
        assert_eq!(fs::read_to_string(&path)?, original);
        Ok(())
    }
}
