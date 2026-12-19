//! The editor targets only the host's configured OMP profile. Recovery reads
//! session-specific layers separately; neither raw settings nor backups leave the host.
mod yaml;

use super::{
    AgentManager, BTreeMap, Context, Digest, Path, PathBuf, Result, Sha256, Value, bail, ensure,
    json, required, token,
};
use crate::{
    agent::{desk, library, memory},
    providers::pi_omp,
};
use serde::Deserialize;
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

impl AgentManager {
    /// Before creation there's no OMP session to query. Read just this scalar
    /// from the same profile, project and launch overlays as the role picker.
    pub(crate) async fn omp_draft_paste_threshold(&self, config: &Value) -> Result<Option<u64>> {
        let app = self.app()?;
        let entry = app.providers.entry(required(config, "provider")?)?;
        if entry.spec.family != "omp" || !pi_omp::allows_omp_account_bridge(&entry.spec) {
            return Ok(None);
        }
        let cwd = PathBuf::from(required(config, "cwd")?);
        let mut env = app.config.environment();
        env.extend(entry.spec.env.clone());
        let home = env
            .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| app.user_home.clone());
        ensure!(
            home.is_absolute() && cwd.is_absolute(),
            "Invalid OMP directory"
        );
        let command = &entry.spec.command;
        let files = Files {
            dir: library::agent_dir(&cwd, &home, &env, command, None)?,
            backups: app.home.join("agent-rules"),
        };
        tokio::task::spawn_blocking(move || {
            let layers = files.role_layers(&cwd, &home, &env, &entry.spec.command)?;
            Ok(Some(layers.paste_threshold()))
        })
        .await?
    }
}

pub(super) fn reviewed(roles: &Value) -> Option<impl Iterator<Item = (&'static str, &str)>> {
    let roles = roles.as_object()?;
    Some(CHAT_ROLES.iter().chain(KIND_ROLES).filter_map(move |&key| {
        let selector = roles.get(key)?.as_str()?;
        yaml::role(selector).then_some((key, selector))
    }))
}

/// For sessions without the OMP settings extension, use the same profile,
/// journal and launch inputs as the native command. Never use these paths for edits.
pub(super) async fn session_roles(
    manager: &AgentManager,
    agent: &Value,
    workspace: &Value,
) -> Result<BTreeMap<String, String>> {
    let app = manager.app()?;
    let entry = app.providers.entry(required(agent, "provider")?)?;
    if entry.spec.family != "omp" {
        return Ok(BTreeMap::new());
    }
    let cwd = required(agent, "cwd")?;
    ensure!(
        desk::in_directory(workspace, cwd).await,
        "Session directory changed"
    );
    let cwd = PathBuf::from(cwd);
    let live = manager
        .session(required(agent, "id")?)
        .await?
        .and_then(|s| s.usage_session());
    let (env, command) = if let Some(live) = &live {
        (
            BTreeMap::deserialize(&live["env"])?,
            Vec::deserialize(&live["command"])?,
        )
    } else {
        let mut env = app.config.environment();
        env.extend(entry.spec.env.clone());
        let overrides = &agent["config"]["env"];
        env.extend(memory::prompt::instruction_env(overrides));
        for key in [
            "PI_CONFIG_FILES",
            "PI_SMOL_MODEL",
            "PI_SLOW_MODEL",
            "PI_PLAN_MODEL",
        ] {
            if let Some(value) = overrides[key].as_str() {
                env.insert(key.to_owned(), value.to_owned());
            }
        }
        (env, entry.spec.command.clone())
    };
    let journal = agent["persistence"]["nativeHandle"]
        .as_str()
        .or_else(|| live.as_ref()?["sessionFile"].as_str());
    let home = env
        .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| app.user_home.clone());
    ensure!(
        home.is_absolute() && cwd.is_absolute(),
        "Invalid OMP directory"
    );
    let files = Files {
        dir: library::agent_dir(&cwd, &home, &env, &command, journal)?,
        backups: app.home.join("agent-rules"),
    };
    let journal = journal.map(PathBuf::from);
    let draft = agent["persistence"]["metadata"]["ompDraft"] == true;
    let (layers, file) = tokio::task::spawn_blocking(move || -> Result<_> {
        let layers = files.role_layers(&cwd, &home, &env, &command)?;
        let file = if layers.requested.is_none()
            && let Some(path) = journal
        {
            ensure!(
                path.extension().is_some_and(|s| s == "jsonl"),
                "Invalid OMP journal"
            );
            directory(path.parent().context("Invalid OMP journal")?, false)?;
            let file = open(&path, false)?.map(|(file, _)| file);
            ensure!(file.is_some() || draft, "OMP journal unavailable");
            file
        } else {
            None
        };
        Ok((layers, file))
    })
    .await??;
    let recorded = if let Some(file) = file {
        let id = required(&agent["persistence"], "sessionId")?;
        pi_omp::recorded_model_preset(tokio::fs::File::from_std(file), id).await?
    } else {
        None
    };
    Ok(layers.resolve(recorded.as_ref()))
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
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    fs::DirBuilder::new().mode(0o700).create(&path)?;
                }
                #[cfg(not(unix))]
                fs::create_dir(&path)?;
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

fn open(path: &Path, _backup: bool) -> Result<Option<(fs::File, u64)>> {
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
                && (!_backup || meta.mode() & 0o077 == 0),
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
    Ok(Some((file, meta.len())))
}

fn read(path: &Path, backup: bool) -> Result<Option<String>> {
    let Some((file, len)) = open(path, backup)? else {
        return Ok(None);
    };
    let limit = LIMIT + if backup { 128 } else { 0 };
    ensure!(len <= limit as u64, "OMP settings exceed 256 KiB");
    let mut raw = String::with_capacity(len as usize);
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

    fn role_layers(
        &self,
        cwd: &Path,
        home: &Path,
        env: &BTreeMap<String, String>,
        command: &[String],
    ) -> Result<yaml::RoleLayers> {
        let mut layers = yaml::RoleLayers::default();
        if let Some(raw) = self.snapshot()?.raw {
            layers.global.add(&raw)?;
        }
        let project = cwd.join(".omp");
        directory(&project, false)?;
        for name in ["settings.json", "config.yml"] {
            if let Some(raw) = read(&project.join(name), false)? {
                layers.project.add(&raw)?;
            }
        }
        let mut overlays = env
            .get("PI_CONFIG_FILES")
            .into_iter()
            .flat_map(std::env::split_paths)
            .filter(|p| !p.as_os_str().is_empty())
            .collect::<Vec<_>>();
        for (role, key) in [
            ("smol", "PI_SMOL_MODEL"),
            ("slow", "PI_SLOW_MODEL"),
            ("plan", "PI_PLAN_MODEL"),
        ] {
            if let Some(value) = env.get(key).filter(|s| !s.is_empty()) {
                layers.overrides.insert(role, value.clone());
            }
        }
        let mut args = command.iter().skip(1).map(String::as_str);
        while let Some(arg) = args.next() {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(k, v)| (k, Some(v)));
            let mut next = || {
                inline
                    .or_else(|| args.next())
                    .context("Missing OMP option value")
            };
            match flag {
                "--" => break,
                "--preset" => layers.requested = Some(next()?.to_owned()),
                "--config" => overlays.push(PathBuf::from(next()?)),
                "--smol" => {
                    layers.overrides.insert("smol", next()?.to_owned());
                }
                "--slow" => {
                    layers.overrides.insert("slow", next()?.to_owned());
                }
                "--plan" => {
                    layers.overrides.insert("plan", next()?.to_owned());
                }
                "--system-prompt"
                | "--append-system-prompt"
                | "--system-prompt-template"
                | "--session-dir"
                | "--profile"
                | "--api-key" => {
                    next()?;
                }
                _ => {}
            }
        }
        ensure!(overlays.len() <= 32, "Too many OMP config overlays");
        for overlay in overlays {
            let path = match overlay.strip_prefix("~") {
                Ok(relative) => home.join(relative),
                Err(_) => cwd.join(overlay),
            };
            let path = pi_omp::lexical_path(&path);
            directory(path.parent().context("Invalid OMP config overlay")?, false)?;
            let raw = read(&path, false)?.context("OMP config overlay unavailable")?;
            layers.overlay.add(&raw)?;
        }
        Ok(layers)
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
    fn launch_overlays_override_session_edits_without_changing_host_settings() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?;
        let cwd = home.join("workspace");
        let files = Files {
            dir: home.join("agent"),
            backups: home.join("backups"),
        };
        fs::create_dir(&files.dir)?;
        fs::create_dir_all(cwd.join(".omp"))?;
        let raw = "modelRoles: {default: p/global, task: p/worker}\n";
        fs::write(files.dir.join("config.yml"), raw)?;
        fs::write(cwd.join(".omp/config.yml"), "modelRoles: {task: p/project}")?;
        fs::write(
            home.join("user.yml"),
            "modelRoles: {plan: p/env, smol: p/small}",
        )?;
        fs::write(
            cwd.join("override.yml"),
            "modelRoles: {plan: p/overlay, default: null}",
        )?;
        let env = BTreeMap::from([("PI_CONFIG_FILES".into(), "~/user.yml".into())]);
        let command = [
            "omp",
            "--config=override.yml",
            "--slow",
            "p/large",
            "--",
            "--config",
            "missing",
        ]
        .map(str::to_owned);
        let layers = files.role_layers(&cwd, &home, &env, &command)?;
        let recorded =
            json!({"preset":"removed","roles":{"default":"p/main","plan":"p/session","smol":null}});
        let roles = layers.resolve(Some(&recorded));
        assert_eq!(roles["task"], "p/project");
        assert_eq!(roles["plan"], "p/overlay");
        assert_eq!(roles["smol"], "p/small");
        assert_eq!(roles["slow"], "p/large");
        assert!(!roles.contains_key("default"));
        assert_eq!(files.snapshot()?.raw.as_deref(), Some(raw));
        let missing = ["omp", "--config", "missing"].map(str::to_owned);
        assert!(files.role_layers(&cwd, &home, &env, &missing).is_err());
        Ok(())
    }

    #[test]
    fn omp_paste_threshold_uses_launch_layers_and_keeps_zero() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?;
        let cwd = home.join("workspace");
        let files = Files {
            dir: home.join("agent"),
            backups: home.join("backups"),
        };
        fs::create_dir(&files.dir)?;
        fs::create_dir_all(cwd.join(".omp"))?;
        let env = BTreeMap::new();
        let read = |args: &[String]| {
            files
                .role_layers(&cwd, &home, &env, args)
                .map(|l| l.paste_threshold())
        };
        assert_eq!(read(&[])?, 2000);
        fs::write(
            files.dir.join("config.yml"),
            "paste: {autoFileThreshold: 400}",
        )?;
        assert_eq!(read(&[])?, 400);
        fs::write(cwd.join(".omp/config.yml"), "paste.autoFileThreshold: 100")?;
        assert_eq!(read(&[])?, 100);
        fs::write(cwd.join("override.yml"), "paste: {autoFileThreshold: 0}")?;
        assert_eq!(read(&["omp".into(), "--config=override.yml".into()])?, 0);
        Ok(())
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
