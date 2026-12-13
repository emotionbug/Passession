//! Per-install immutable desktop images. The helper alone mutates selection;
//! readers never interpret a corrupt selection as permission to run the base.
use anyhow::{Context, Result, bail, ensure};
use psess_protocol::components::{
    self, ComponentId, ComponentIdentity, ComponentRef, PackageRef, TargetInventory,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
};

pub(super) const REPOSITORY: &str = match option_env!("PSESS_UPDATE_REPOSITORY") {
    Some(v) => v,
    None => "emotionbug/Passession",
};
const MAX_JSON: u64 = 2 * 1024 * 1024;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct InstalledRef {
    pub component: ComponentRef,
    pub root: String,
}
pub(super) type Installed = BTreeMap<ComponentId, InstalledRef>;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Trial {
    pub operation_id: String,
    pub components: Installed,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Selection {
    pub schema_version: u32,
    pub installation_id: String,
    pub base_root: PathBuf,
    pub target: String,
    pub generation: u64,
    pub active: Installed,
    /// Wire compatibility only: the helper commits null and clears a value left
    /// by an older helper. It is never run, restored or validated.
    pub previous: Option<Installed>,
    pub trial: Option<Trial>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Bootstrap {
    schema_version: u32,
    target: String,
    components: BTreeMap<ComponentId, ComponentRef>,
    roots: BTreeMap<ComponentId, String>,
    packages: Vec<PackageRef>,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Receipt {
    schema_version: u32,
    components: BTreeMap<ComponentId, ComponentRef>,
    packages: Vec<PackageRef>,
    tree_sha512: String,
}
#[derive(Clone, Debug)]
pub(super) struct Store {
    pub directory: PathBuf,
    pub base_root: PathBuf,
    pub installation_id: String,
    pub target: String,
}

/// Held until the desktop durably records that the failed operation no longer
/// blocks admission. Neither the failed request nor its selection is replayed.
pub(super) struct InstalledRepair {
    _operation_lease: File,
    _store_lease: File,
    pub helper: PathBuf,
    pub expected: serde_json::Value,
}

pub(super) fn target() -> Result<String> {
    let os = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        bail!("Unsupported desktop component architecture")
    };
    Ok(format!("{os}-{arch}"))
}

pub(super) fn validate_mac_tailnet_cohort(
    app: &ComponentRef,
    tailnet: &ComponentRef,
) -> Result<()> {
    ensure!(
        app.artifact == tailnet.artifact
            && app.executable == tailnet.executable
            && app.executable_sha256 == tailnet.executable_sha256,
        "macOS Tailnet must be embedded in the same signed image as the selected app"
    );
    Ok(())
}
pub(super) fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}
/// Joins a `/`-separated store path one segment at a time. A string join keeps
/// `/` on Windows, and a mixed-separator path never compares equal to the
/// canonical path, so the selected image would be refused.
pub(super) fn join_relative(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .fold(root.to_owned(), |path, segment| path.join(segment))
}
fn canonical(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute() && same_path(&canonical_path(path)?, path),
        "Noncanonical component path: {}",
        path.display()
    );
    let metadata = std::fs::symlink_metadata(path)?;
    ensure!(
        !metadata.file_type().is_symlink(),
        "Component path is a symlink"
    );
    Ok(())
}
pub(super) fn private(path: &Path) -> Result<()> {
    canonical(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path)?;
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
            "Component store is not private to this user"
        );
    }
    #[cfg(windows)]
    {
        use psess_client::windows_security::{AllowedDirectoryUsers, verify_private_directory};
        verify_private_directory(path, AllowedDirectoryUsers::CurrentUserAndSystem)
            .context("Unsafe component store ACL")?;
    }
    Ok(())
}
pub(super) fn read_json<T: serde::de::DeserializeOwned>(
    path: &Path,
    is_private: bool,
) -> Result<T> {
    let bytes = metadata_bytes(path, is_private, MAX_JSON)?;
    Ok(serde_json::from_value(strict_json(&bytes)?)?)
}

pub(super) fn read_private_journal(path: &Path, limit: u64) -> Result<serde_json::Value> {
    strict_json(&metadata_bytes(path, true, limit)?)
}

fn metadata_bytes(path: &Path, is_private: bool, limit: u64) -> Result<Vec<u8>> {
    if is_private {
        private(path)?;
    } else {
        canonical(path)?;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= limit,
        "Invalid component metadata size/type"
    );
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "Component metadata grew beyond limit"
    );
    Ok(bytes)
}
fn base_directory(executable: &Path) -> Result<PathBuf> {
    if cfg!(target_os = "macos") {
        Ok(executable
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(Path::parent)
            .context("Missing signed application root")?
            .to_owned())
    } else {
        Ok(executable
            .parent()
            .context("Missing application root")?
            .to_owned())
    }
}
fn installation_key(base: &Path) -> Result<String> {
    let raw = base.to_str().context("Installation path must be UTF-8")?;
    let digest = if cfg!(windows) {
        Sha256::digest(raw.to_lowercase().as_bytes())
    } else {
        Sha256::digest(raw.as_bytes())
    };
    Ok(hex::encode(digest))
}

// The installed launcher, helper leases and journals all bind this exact path.
// An unrelated installation under the old profile does not own a new install.
fn store_directory(
    support: &Path,
    legacy: Option<&Path>,
    id: &str,
    hint: Option<&Path>,
) -> Result<PathBuf> {
    let mut directory = support.join("desktop-components").join(id);
    let mut exists = entry_exists(&directory)?;
    if let Some(previous) = legacy {
        let old = previous.join("desktop-components").join(id);
        if entry_exists(&old)? {
            ensure!(
                !exists,
                "Conflicting stores for this component installation"
            );
            directory = old;
            exists = true;
        }
    }
    if let Some(hint) = hint {
        ensure!(
            same_path(hint, &directory),
            "Component store environment does not match original installation"
        );
    }
    if exists {
        private(directory.parent().context("Missing store parent")?)?;
        private(&directory)?;
        ensure!(directory.is_dir(), "Invalid component store directory");
    }
    Ok(directory)
}

fn previous_daemon(components: &Installed) -> bool {
    components.get(&ComponentId::Daemon).is_some_and(|daemon| {
        daemon.component.executable == if cfg!(windows) { "paseo.exe" } else { "paseo" }
    })
}

pub(super) const DAEMON_IMAGE: &str = if cfg!(windows) { "psess.exe" } else { "psess" };
const INSTALL_REQUIRED: &str = "This desktop update needs the new psess runtime. Install the complete Passession desktop package for this PC before using in-app updates.";

impl Store {
    pub fn discover() -> Result<Option<Self>> {
        let executable = canonical_path(std::env::current_exe()?)?;
        let support = &crate::paths::app_paths().support_dir;
        let legacy = crate::paths::legacy_support_dir();
        let (base_root, mounted) = match std::env::var_os("PASEO_COMPONENT_BASE_ROOT") {
            Some(root) => {
                let root = normalize_path(Path::new(&root));
                canonical(&root)?;
                (root, None)
            }
            None => match appimage_payload(&executable)? {
                Some((image, payload)) => (image, Some(payload)),
                None => {
                    let base = selected_object_base(&executable, support, legacy.as_deref())?
                        .unwrap_or(base_directory(&executable)?);
                    (base, None)
                }
            },
        };
        let installation_id = installation_key(&base_root)?;
        let hint = std::env::var_os("PASEO_COMPONENT_STORE");
        let directory = store_directory(
            support,
            legacy.as_deref(),
            &installation_id,
            hint.as_deref().map(Path::new),
        )?;
        let store = Self {
            directory,
            base_root,
            installation_id,
            target: target()?,
        };
        let has_selection = entry_exists(&store.directory.join("selection.json"))?;
        if !has_selection && entry_exists(&store.directory.join("established"))? {
            bail!(
                "Established component installation has lost its selection; refusing stale bootstrap fallback"
            );
        }
        if let Some(payload) = &mounted {
            let bootstrap = mounted_bootstrap(payload, &executable, &store.target)?;
            if !has_selection || previous_daemon(&store.read_selection()?.active) {
                store.import_appimage(payload, bootstrap)?;
            }
        } else if !has_selection && !entry_exists(&store.base_root.join("components.json"))? {
            ensure!(
                std::env::var_os("PASEO_COMPONENT_BASE_ROOT").is_none(),
                "Bound component installation is missing its selection"
            );
            return Ok(None);
        }
        let selection = store.selection()?;
        let selected = store.runnable(&selection)?;
        let selected_app = store.image(&selected[&ComponentId::App])?;
        if executable != selected_app && mounted.is_none() {
            ensure!(
                store
                    .bootstrap()
                    .and_then(|s| store.image(&s[&ComponentId::App]))
                    .is_ok_and(|base_app| executable == base_app),
                "Running GUI does not belong to this installation"
            );
        }
        Ok(Some(store))
    }
    fn bootstrap(&self) -> Result<Installed> {
        let bootstrap: Bootstrap = read_json(&self.base_root.join("components.json"), false)?;
        ensure!(
            bootstrap.schema_version == 1 && bootstrap.target == self.target,
            "Bootstrap component target mismatch"
        );
        ensure!(
            bootstrap.roots.len() == bootstrap.components.len(),
            "Incomplete bootstrap root map"
        );
        let mut installed = BTreeMap::new();
        for (id, component) in bootstrap.components {
            let root = bootstrap
                .roots
                .get(&id)
                .context("Missing bootstrap component root")?;
            let root = if root == "." {
                "base".to_owned()
            } else {
                components::validate_relative_image(root)?;
                format!("base/{root}")
            };
            installed.insert(id, InstalledRef { component, root });
        }
        self.validate_map(&installed)?;
        Ok(installed)
    }
    pub fn selection(&self) -> Result<Selection> {
        let path = self.directory.join("selection.json");
        if !entry_exists(&path)? {
            ensure!(
                !entry_exists(&self.directory.join("established"))?,
                "Established component selection is missing"
            );
            return Ok(Selection {
                schema_version: 1,
                installation_id: self.installation_id.clone(),
                base_root: self.base_root.clone(),
                target: self.target.clone(),
                generation: 0,
                active: self.bootstrap()?,
                previous: None,
                trial: None,
            });
        }
        private(&self.directory)?;
        let mut selection = self.read_selection()?;
        if self.base_replaced(&selection)
            && let Some(adopted) = self.adopt_installed_base()?
        {
            selection = adopted;
        }
        self.validate_map(&selection.active)?;
        // Orphan trials are ignored before touching their possibly interrupted
        // objects. Corrupt active state is never permission to run stale base.
        Ok(selection)
    }
    fn read_selection(&self) -> Result<Selection> {
        let selection: Selection = read_json(&self.directory.join("selection.json"), true)?;
        ensure!(
            selection.schema_version == 1
                && selection.installation_id == self.installation_id
                && selection.base_root == self.base_root
                && selection.target == self.target,
            "Component selection installation binding mismatch"
        );
        Ok(selection)
    }
    /// Whether the selection names a base component that the installed manifest
    /// no longer lists, as after a native installer upgraded the base in place.
    /// Reads only the manifest; images are verified once adoption is considered.
    fn base_replaced(&self, selection: &Selection) -> bool {
        let mut base = selection
            .active
            .iter()
            .filter(|(_, reference)| {
                reference.root == "base" || reference.root.starts_with("base/")
            })
            .peekable();
        if base.peek().is_none() && !previous_daemon(&selection.active) {
            return false;
        }
        let Ok(manifest) = read_json::<Bootstrap>(&self.base_root.join("components.json"), false)
        else {
            return false;
        };
        // An older helper could have moved every component into the object store.
        // The first complete psess install must still replace its bundled runtime.
        if previous_daemon(&selection.active)
            && manifest
                .components
                .get(&ComponentId::Daemon)
                .is_some_and(|daemon| daemon.executable == DAEMON_IMAGE)
        {
            return true;
        }
        base.any(|(id, reference)| {
            let listed = manifest.roots.get(id).map(|root| {
                if root == "." {
                    "base".to_owned()
                } else {
                    format!("base/{root}")
                }
            });
            manifest.components.get(id) != Some(&reference.component)
                || listed.as_deref() != Some(reference.root.as_str())
        })
    }
    /// A native installer replaces the base and leaves this store alone, so base
    /// references in the selection name files that are gone. When the installed
    /// package verifies as a complete set, it becomes the next generation. A base
    /// that fails its own manifest still fails closed, and a helper holding the
    /// store lease keeps ownership of the selection.
    fn adopt_installed_base(&self) -> Result<Option<Selection>> {
        let lease = open_private(&self.directory.join("lease"), false)?;
        match lease.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        let current = self.read_selection()?;
        if !self.base_replaced(&current) {
            return Ok(Some(current));
        }
        if current
            .active
            .values()
            .all(|item| item.root.starts_with("objects/"))
        {
            self.validate_map(&current.active)?;
        }
        let Ok(installed) = self.bootstrap() else {
            return Ok(None);
        };
        let adopted = Selection {
            schema_version: 1,
            installation_id: self.installation_id.clone(),
            base_root: self.base_root.clone(),
            target: self.target.clone(),
            generation: current
                .generation
                .checked_add(1)
                .context("Component selection generation overflow")?,
            active: installed,
            previous: None,
            trial: None,
        };
        atomic_sync(&self.directory.join("selection.json"), &adopted)?;
        Ok(Some(adopted))
    }

    /// Only a newer, fully verified native installation can supersede an
    /// unresolved helper failure here. An orphan trial still belongs to the
    /// helper; merely reopening the app is not evidence of a rollback.
    pub(super) fn installed_repair(
        &self,
        directory: &Path,
        operation: &serde_json::Value,
        executable: &Path,
    ) -> Result<Option<InstalledRepair>> {
        use serde_json::json;
        private(directory)?;
        let Some(operation_lease) = try_existing_lease(directory)? else {
            return Ok(None);
        };
        let Some(store_lease) = try_existing_lease(&self.directory)? else {
            return Ok(None);
        };
        let selection = self.read_selection()?;
        if selection.trial.is_some() || selection.generation == 0 {
            return Ok(None);
        }
        let raw = metadata_bytes(&directory.join("request.json"), true, 64 * 1024)?;
        let request = strict_json(&raw)?;
        let generation = request["currentGeneration"]
            .as_u64()
            .context("Missing request generation")?;
        let id = operation["operationId"]
            .as_str()
            .context("Missing failed operation ID")?;
        ensure!(
            request["schemaVersion"] == 2
                && request["mode"] == "componentTransaction"
                && directory.file_name().and_then(|n| n.to_str()) == Some(id)
                && request["operationId"] == id
                && request["operationDirectory"] == json!(directory)
                && request["storeDirectory"] == json!(self.directory)
                && request["installationId"] == self.installation_id
                && request["baseRoot"] == json!(self.base_root)
                && request["target"] == self.target
                && request["restartGroup"] == operation["restartGroup"],
            "Failed request is not bound to this installation"
        );
        if selection.generation <= generation {
            return Ok(None);
        }
        let journal: serde_json::Value = read_json(&directory.join("journal.json"), true)?;
        let status = &journal["status"];
        let target = Installed::deserialize(&request["targetComponents"])?;
        ensure!(
            journal["schemaVersion"] == 2
                && journal["requestDigest"] == hex::encode(Sha512::digest(&raw))
                && status["schemaVersion"] == 2
                && status["operationId"] == request["operationId"]
                && status["restartGroup"] == request["restartGroup"]
                && target.len() == 4
                && target.iter().all(|(id, r)| *id == r.component.id)
                && status["expectedComponents"] == json!(identities(&target))
                && status["expectedComponents"] == operation["targetComponents"],
            "Failed helper journal does not match its request"
        );
        // AppImage installations have no base references. Only replacing the
        // image can change the daemon; a helper transaction cannot do so.
        let replaced_appimage = self.base_root.is_file()
            && previous_daemon(&target)
            && selection
                .active
                .get(&ComponentId::Daemon)
                .is_some_and(|daemon| daemon.component.executable == DAEMON_IMAGE);
        if !replaced_appimage
            && !selection
                .active
                .values()
                .all(|r| r.root == "base" || r.root.starts_with("base/"))
        {
            return Ok(None);
        }
        if journal["launchPending"] != false
            || !process_exited(&status["helperProcess"])?
            || (journal["launched"] != json!({"pid":0,"birthToken":""})
                && !process_exited(&journal["launched"])?)
        {
            return Ok(None);
        }
        self.validate_map(&selection.active)?;
        if !same_path(
            executable,
            &self.image(&selection.active[&ComponentId::App])?,
        ) {
            return Ok(None);
        }
        Ok(Some(InstalledRepair {
            _operation_lease: operation_lease,
            _store_lease: store_lease,
            helper: self.image(&selection.active[&ComponentId::UpdateHelper])?,
            expected: json!(app_identities(&selection.active)),
        }))
    }
    pub fn runnable(&self, selection: &Selection) -> Result<Installed> {
        if let Some(trial) = &selection.trial
            && self.trial_authorized(selection, trial)?
        {
            self.validate_map(&trial.components)?;
            return Ok(trial.components.clone());
        }
        Ok(selection.active.clone())
    }
    fn trial_authorized(&self, selection: &Selection, trial: &Trial) -> Result<bool> {
        let lease_path = self.directory.join("lease");
        private(&lease_path)?;
        let lease = OpenOptions::new().read(true).write(true).open(lease_path)?;
        match lease.try_lock() {
            Ok(()) => {
                lease.unlock()?;
                return Ok(false);
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        let owner: serde_json::Value = read_json(&self.directory.join("lease-owner.json"), true)?;
        ensure!(
            owner["schemaVersion"] == 1
                && owner["operationId"] == trial.operation_id
                && owner["generation"] == selection.generation,
            "Invalid component trial lease owner"
        );
        let pid = owner["helperProcess"]["pid"]
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())
            .context("Missing trial helper PID")?;
        if process_identity(pid).ok().as_ref() != Some(&owner["helperProcess"]) {
            return Ok(false);
        }
        let operation = PathBuf::from(
            owner["operationDirectory"]
                .as_str()
                .context("Missing trial operation directory")?,
        );
        ensure!(
            operation
                .parent()
                .is_some_and(|parent| same_path(parent, &self.operations_root()))
                && operation.file_name().and_then(|id| id.to_str()) == Some(&trial.operation_id),
            "Component trial belongs to another operation directory"
        );
        private(&operation)?;
        let status: serde_json::Value = read_json(&operation.join("status.json"), true)?;
        ensure!(
            status["schemaVersion"] == 2
                && status["operationId"] == trial.operation_id
                && status["nonce"] == owner["nonce"]
                && status["helperProcess"] == owner["helperProcess"],
            "Component trial transaction identity mismatch"
        );
        if !matches!(status["phase"].as_str(), Some("starting" | "checking")) {
            return Ok(false);
        }
        let request_path = operation.join("request.json");
        let raw = metadata_bytes(&request_path, true, 64 * 1024)?;
        let request = strict_json(&raw)?;
        ensure!(
            request["schemaVersion"] == 2
                && request["mode"] == "componentTransaction"
                && request["operationId"] == trial.operation_id
                && request["operationDirectory"] == serde_json::to_value(&operation)?
                && request["installationId"] == self.installation_id
                && request["baseRoot"] == serde_json::to_value(&self.base_root)?
                && request["storeDirectory"] == serde_json::to_value(&self.directory)?
                && request["target"] == self.target
                && request["currentGeneration"] == selection.generation
                && request["current"] == serde_json::to_value(&selection.active)?
                && request["targetComponents"] == serde_json::to_value(&trial.components)?
                && status["expectedComponents"]
                    == serde_json::to_value(identities(&trial.components))?,
            "Component trial differs from its authenticated request"
        );
        let journal: serde_json::Value = read_json(&operation.join("journal.json"), true)?;
        ensure!(
            journal["schemaVersion"] == 2
                && journal["requestDigest"] == hex::encode(Sha512::digest(&raw))
                && journal["original"]["active"] == serde_json::to_value(&selection.active)?
                && journal["original"]["generation"] == selection.generation
                && journal["status"]["operationId"] == trial.operation_id
                && journal["status"]["helperProcess"] == owner["helperProcess"]
                && journal["status"]["nonce"] == owner["nonce"],
            "Component trial journal authority differs"
        );
        let helper = operation.join(if cfg!(windows) {
            "passession-update-helper.exe"
        } else {
            "passession-update-helper"
        });
        private(&helper)?;
        ensure!(
            same_path(&process_image(pid)?, &helper)
                && sha256_file(&helper)?
                    == selection.active[&ComponentId::UpdateHelper]
                        .component
                        .executable_sha256,
            "The trial lease holder is not the authenticated copied update helper"
        );
        Ok(true)
    }
    pub fn selected(&self) -> Result<Installed> {
        let selection = self.selection()?;
        self.runnable(&selection)
    }
    pub fn inventory(&self, installed: &Installed) -> Result<TargetInventory> {
        let mut packages = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for reference in installed.values() {
            if !seen.insert(reference.component.artifact.sha256.clone()) {
                continue;
            }
            let candidates = if reference.root.starts_with("base") {
                let bootstrap: Bootstrap =
                    read_json(&self.base_root.join("components.json"), false)?;
                bootstrap.packages
            } else {
                let receipt: Receipt = read_json(
                    &self
                        .directory
                        .join("receipts")
                        .join(format!("{}.json", reference.component.artifact.sha256)),
                    true,
                )?;
                receipt.packages
            };
            for package in candidates {
                if package.artifact == reference.component.artifact && !packages.contains(&package)
                {
                    packages.push(package);
                }
            }
        }
        Ok(TargetInventory {
            components: installed
                .iter()
                .map(|(id, r)| (*id, r.component.clone()))
                .collect(),
            packages,
            atomic_groups: components::required_atomic_groups(&self.target)?,
        })
    }
    pub fn image(&self, reference: &InstalledRef) -> Result<PathBuf> {
        components::validate_component(&reference.component, &self.target, REPOSITORY)?;
        let root = if reference.root == "base" {
            self.base_root.clone()
        } else if let Some(relative) = reference.root.strip_prefix("base/") {
            components::validate_relative_image(relative)?;
            join_relative(&self.base_root, relative)
        } else {
            ensure!(
                reference.root == format!("objects/{}", reference.component.artifact.sha256),
                "Invalid immutable object root"
            );
            join_relative(&self.directory, &reference.root)
        };
        canonical(&root)?;
        if reference.root.starts_with("objects/") {
            private(&self.directory)?;
            let digest = &reference.component.artifact.sha256;
            let receipt: Receipt = read_json(
                &self
                    .directory
                    .join("receipts")
                    .join(format!("{digest}.json")),
                true,
            )?;
            ensure!(
                receipt.schema_version == 1
                    && receipt.components.get(&reference.component.id)
                        == Some(&reference.component),
                "Immutable component receipt differs from selection"
            );
            let archive = self.directory.join("archives").join(digest);
            private(&archive)?;
            ensure!(
                archive.metadata()?.is_file() && sha256_file(&archive)? == *digest,
                "Retained component archive digest mismatch"
            );
            ensure!(
                tree_digest(&root)? == receipt.tree_sha512,
                "Immutable component resources/dependencies changed"
            );
        } else {
            let bootstrap: Bootstrap = read_json(&self.base_root.join("components.json"), false)?;
            let initial_root = bootstrap
                .roots
                .get(&reference.component.id)
                .context("Missing bootstrap component root")?;
            let expected_root = if initial_root == "." {
                "base".to_owned()
            } else {
                format!("base/{initial_root}")
            };
            ensure!(
                bootstrap.components.get(&reference.component.id) == Some(&reference.component)
                    && reference.root == expected_root,
                "Bootstrap reference differs from installed inventory"
            );
        }
        let image = join_relative(&root, &reference.component.executable);
        canonical(&image)?;
        ensure!(
            image.is_file() && sha256_file(&image)? == reference.component.executable_sha256,
            "Selected {} image hash mismatch",
            reference.component.id
        );
        Ok(image)
    }
    fn validate_map(&self, installed: &Installed) -> Result<()> {
        ensure!(
            installed.len() == 4,
            "Incomplete desktop component selection"
        );
        components::validate_target_inventory(
            &self.inventory(installed)?,
            &self.target,
            REPOSITORY,
        )?;
        if cfg!(target_os = "macos") {
            let app = &installed[&ComponentId::App];
            let tailnet = &installed[&ComponentId::Tailnet];
            validate_mac_tailnet_cohort(&app.component, &tailnet.component)?;
            ensure!(
                app.root == tailnet.root,
                "macOS app and Tailnet roots differ"
            );
        }
        for (id, reference) in installed {
            ensure!(
                *id == reference.component.id,
                "Component identity map mismatch"
            );
            self.image(reference)?;
        }
        Ok(())
    }
    pub(super) fn support_dir(&self) -> &Path {
        self.directory
            .parent()
            .and_then(Path::parent)
            .expect("Installation store is under desktop-components/<installation-id>")
    }

    pub(super) fn operations_root(&self) -> PathBuf {
        self.support_dir()
            .join("desktop-app-update")
            .join(&self.installation_id)
    }

    pub async fn ensure_directories(&self) -> Result<()> {
        let support = self.support_dir();
        std::fs::create_dir_all(support)?;
        let parent = support.join("desktop-components");
        super::app_update::private_dir(&parent)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        super::app_update::private_dir(&self.directory)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        Ok(())
    }

    fn import_appimage(&self, payload: &Path, bootstrap: Bootstrap) -> Result<()> {
        let inventory = TargetInventory {
            components: bootstrap.components.clone(),
            packages: bootstrap.packages.clone(),
            atomic_groups: components::required_atomic_groups(&self.target)?,
        };
        components::validate_target_inventory(&inventory, &self.target, REPOSITORY)?;
        let parent = self.directory.parent().context("Missing store parent")?;
        std::fs::create_dir_all(parent.parent().context("Missing support directory")?)?;
        create_private(parent)?;
        create_private(&self.directory)?;
        let lease = open_private(&self.directory.join("lease"), false)?;
        let selection_path = self.directory.join("selection.json");
        if entry_exists(&selection_path)? {
            lease
                .try_lock()
                .context("AppImage component store is busy")?;
        } else {
            lease.lock()?;
        }
        let generation = if entry_exists(&selection_path)? {
            let current = self.read_selection()?;
            if !previous_daemon(&current.active) {
                return Ok(());
            }
            ensure!(
                bootstrap
                    .components
                    .get(&ComponentId::Daemon)
                    .is_some_and(|daemon| daemon.executable == DAEMON_IMAGE),
                "{INSTALL_REQUIRED}"
            );
            self.validate_map(&current.active)?;
            current
                .generation
                .checked_add(1)
                .context("Component selection generation overflow")?
        } else {
            ensure!(
                !entry_exists(&self.directory.join("established"))?,
                "Interrupted component bootstrap requires recovery"
            );
            0
        };
        for name in ["archives", "receipts", "objects"] {
            create_private(&self.directory.join(name))?;
        }
        let mut installed = Installed::new();
        let mut seen = std::collections::BTreeSet::new();
        for (id, component) in &bootstrap.components {
            let digest = &component.artifact.sha256;
            if seen.insert(digest) {
                let source = payload
                    .join("component-bootstrap")
                    .join(format!("{digest}.{}", component.artifact.format));
                canonical(&source)?;
                ensure!(
                    source.metadata()?.len() == component.artifact.size
                        && sha256_file(&source)? == *digest,
                    "AppImage embedded component archive digest differs"
                );
                let object = self.directory.join("objects").join(digest);
                let archive = self.directory.join("archives").join(digest);
                let receipt_path = self
                    .directory
                    .join("receipts")
                    .join(format!("{digest}.json"));
                if !entry_exists(&object)? {
                    let temporary = self
                        .directory
                        .join("objects")
                        .join(format!(".import-{}", uuid::Uuid::new_v4()));
                    extract(&source, &component.artifact.format, &temporary)?;
                    #[cfg(unix)]
                    sync_tree(&temporary)?;
                    std::fs::rename(&temporary, &object)?;
                    #[cfg(unix)]
                    File::open(self.directory.join("objects"))?.sync_all()?;
                    let mut output = open_private(&archive, true)?;
                    std::io::copy(&mut File::open(&source)?, &mut output)?;
                    output.sync_all()?;
                    let receipt = Receipt {
                        schema_version: 1,
                        components: bootstrap
                            .components
                            .iter()
                            .filter(|(_, c)| c.artifact.sha256 == *digest)
                            .map(|(id, c)| (*id, c.clone()))
                            .collect(),
                        packages: bootstrap
                            .packages
                            .iter()
                            .filter(|p| p.artifact.sha256 == *digest)
                            .cloned()
                            .collect(),
                        tree_sha512: tree_digest(&object)?,
                    };
                    atomic_sync(&receipt_path, &receipt)?;
                }
            }
            installed.insert(
                *id,
                InstalledRef {
                    component: component.clone(),
                    root: format!("objects/{digest}"),
                },
            );
        }
        self.validate_map(&installed)?;
        let selection = Selection {
            schema_version: 1,
            installation_id: self.installation_id.clone(),
            base_root: self.base_root.clone(),
            target: self.target.clone(),
            generation,
            active: installed,
            previous: None,
            trial: None,
        };
        atomic_sync(
            &self.directory.join("established"),
            &serde_json::json!({"schemaVersion":1,"installationId":self.installation_id}),
        )?;
        atomic_sync(&selection_path, &selection)?;
        Ok(())
    }
}
pub(super) fn identities(installed: &Installed) -> BTreeMap<ComponentId, ComponentIdentity> {
    installed
        .iter()
        .map(|(id, r)| (*id, r.component.identity.clone()))
        .collect()
}

pub(super) fn app_identities(installed: &Installed) -> BTreeMap<ComponentId, ComponentIdentity> {
    installed
        .iter()
        .filter(|(id, _)| **id != ComponentId::Daemon)
        .map(|(id, r)| (*id, r.component.identity.clone()))
        .collect()
}

fn try_existing_lease(directory: &Path) -> Result<Option<File>> {
    let path = directory.join("lease");
    if !entry_exists(&path)? {
        return Ok(None);
    }
    private(&path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    ensure!(file.metadata()?.is_file(), "Invalid component lease");
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

pub(super) fn process_exited(process: &serde_json::Value) -> Result<bool> {
    let pid = process["pid"]
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
        .filter(|p| *p > 1 && *p <= i32::MAX as u32)
        .context("Invalid process PID")?;
    ensure!(
        process["birthToken"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "Missing process birth token"
    );
    Ok(live_identity(pid)?.is_none_or(|live| live["birthToken"] != process["birthToken"]))
}

pub(super) fn process_identity(pid: u32) -> Result<serde_json::Value> {
    live_identity(pid)?.context("Process has exited")
}

fn live_identity(pid: u32) -> Result<Option<serde_json::Value>> {
    #[cfg(target_os = "linux")]
    let birth = {
        let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        stat.rsplit_once(')')
            .and_then(|(_, s)| s.split_whitespace().nth(19))
            .context("Missing process birth token")?
            .to_owned()
    };
    #[cfg(target_os = "macos")]
    let birth = {
        let output = Command::new("/bin/ps")
            .env("LC_ALL", "C")
            .args(["-p", &pid.to_string(), "-o", "lstart="])
            .output()?;
        if !output.status.success() {
            // ps also fails for reasons other than process exit.
            if unsafe { libc::kill(i32::try_from(pid)?, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return Ok(None);
            }
        }
        ensure!(output.status.success(), "Cannot identify process");
        String::from_utf8(output.stdout)?.trim().to_owned()
    };
    #[cfg(windows)]
    let birth = unsafe {
        use windows::Win32::{
            Foundation::{CloseHandle, FILETIME},
            System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        };
        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => handle,
            Err(e) if e.code() == windows::Win32::Foundation::E_INVALIDARG => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let (mut c, mut e, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let result = GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u);
        let _ = CloseHandle(handle);
        result?;
        (((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64).to_string()
    };
    ensure!(!birth.is_empty(), "Empty process birth token");
    Ok(Some(serde_json::json!({"pid":pid,"birthToken":birth})))
}

fn check_probe_runtime(root: &Path, daemon: Option<&str>) -> Result<()> {
    // Installed helpers cannot change the daemon in an app transaction. Refuse
    // the old updater's staged probe before it closes the running app.
    let staged = root
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("validate-"))
        .is_some_and(|digest| components::validate_sha256(digest).is_ok());
    ensure!(
        !staged || daemon == Some(DAEMON_IMAGE),
        "{INSTALL_REQUIRED}"
    );
    Ok(())
}

/// Before application threads or dynamic library selection. The environment is
/// only a binding hint; selection, root, image digest and lease are checked.
pub fn bootstrap_process(argv: &[String]) -> Result<()> {
    if argv.get(1).map(String::as_str) == Some("--component-identity") {
        let root = base_directory(&canonical_path(std::env::current_exe()?)?)?;
        check_probe_runtime(&root, argv.get(2).map(String::as_str))?;
        println!(
            "{}",
            serde_json::json!({"schemaVersion":1,"id":"app","identity":app_identity()})
        );
        std::process::exit(0);
    }
    if argv.get(1).map(String::as_str) == Some("--component-tailnet-probe") {
        ensure!(argv.len() == 3, "Invalid component probe arguments");
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Probe {
            component: ComponentRef,
            archive: PathBuf,
            root: PathBuf,
        }
        let path = PathBuf::from(&argv[2]);
        let probe: Probe = read_json(&path, true)?;
        let directory = path.parent().context("Missing probe directory")?;
        private(directory)?;
        components::validate_component(&probe.component, &target()?, REPOSITORY)?;
        ensure!(
            probe.component.id == ComponentId::Tailnet
                && probe.archive.parent() == Some(directory)
                && probe.root.parent() == Some(directory),
            "Invalid tailnet probe scope"
        );
        ensure!(
            sha256_file(&probe.archive)? == probe.component.artifact.sha256,
            "Probe archive identity mismatch"
        );
        let image = join_relative(&probe.root, &probe.component.executable);
        canonical(&image)?;
        ensure!(
            sha256_file(&image)? == probe.component.executable_sha256,
            "Probe image identity mismatch"
        );
        #[cfg(target_os = "macos")]
        ensure!(
            canonical_path(std::env::current_exe()?)? == image,
            "macOS Tailnet probe must run the verified candidate app"
        );
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        unsafe {
            psess_tailnet::select_validated_library(image)?;
        }
        ensure!(
            psess_tailnet::native_identity()? == serde_json::to_value(&probe.component.identity)?,
            "Native tailnet identity/ABI differs from descriptor"
        );
        std::process::exit(0);
    }
    let Some(store) = Store::discover()? else {
        return Ok(());
    };
    let selected = store.selected()?;
    ensure!(
        selected[&ComponentId::Daemon].component.executable == DAEMON_IMAGE,
        "{INSTALL_REQUIRED}"
    );
    let app = store.image(&selected[&ComponentId::App])?;
    let current = canonical_path(std::env::current_exe()?)?;
    if app != current {
        ensure!(
            std::env::var_os("PASEO_COMPONENT_REEXEC").is_none(),
            "Component launcher re-exec loop refused"
        );
        let mut command = Command::new(&app);
        command
            .args(argv.iter().skip(1))
            .env("PASEO_COMPONENT_STORE", &store.directory)
            .env("PASEO_COMPONENT_BASE_ROOT", &store.base_root)
            .env("PASEO_COMPONENT_REEXEC", "1")
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("LD_PRELOAD")
            .env_remove("APPIMAGE")
            .env_remove("APPDIR");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            return Err(command.exec().into());
        }
        #[cfg(windows)]
        {
            command.spawn()?;
            std::process::exit(0);
        }
    }
    let tailnet = &selected[&ComponentId::Tailnet];
    ensure!(
        tailnet.component.identity.abi_version == 1,
        "Unsupported selected tailnet ABI"
    );
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        let library = store.image(tailnet)?;
        // SAFETY: store binding, immutable image digest, ABI declaration and path
        // were checked above, before application threads/native initialization.
        unsafe {
            psess_tailnet::select_validated_library(library)?;
        }
    }
    ensure!(
        app_identity() == serde_json::to_value(&selected[&ComponentId::App].component.identity)?,
        "Running GUI compiled identity differs from selection"
    );
    ensure!(
        psess_tailnet::native_identity()? == serde_json::to_value(&tailnet.component.identity)?,
        "Loaded tailnet compiled identity/ABI differs from selection"
    );
    Ok(())
}

/// Extract into a fresh private validation directory, never into live objects.
pub(super) fn extract(archive: &Path, format: &str, destination: &Path) -> Result<()> {
    ensure!(
        !entry_exists(destination)?,
        "Component extraction destination already exists"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(destination)?;
    }
    #[cfg(windows)]
    std::fs::create_dir(destination)?;
    let mut total = 0u64;
    let mut links: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut members = 0usize;
    match format {
        "tar.gz" => {
            let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(File::open(archive)?));
            for entry in tar.entries()? {
                let mut entry = entry?;
                let relative = entry.path()?.into_owned();
                safe_member(&relative)?;
                members += 1;
                ensure!(members <= 100_000, "Component archive has too many members");
                if entry.header().entry_type().is_symlink() {
                    let target = entry
                        .link_name()?
                        .context("Missing component link target")?
                        .into_owned();
                    links.push((destination.join(relative), target));
                    continue;
                }
                let kind = entry.header().entry_type();
                ensure!(
                    kind.is_file() || kind.is_dir(),
                    "Links/devices are not admitted in component archives"
                );
                total = total
                    .checked_add(entry.size())
                    .context("Component archive size overflow")?;
                ensure!(
                    total <= 16 * 1024 * 1024 * 1024,
                    "Expanded component exceeds limit"
                );
                let output = destination.join(relative);
                if kind.is_dir() {
                    std::fs::create_dir_all(&output)?;
                } else {
                    std::fs::create_dir_all(output.parent().context("Missing member parent")?)?;
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&output)?;
                    std::io::copy(&mut entry, &mut file)?;
                    file.sync_all()?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = entry.header().mode()?;
                        std::fs::set_permissions(
                            &output,
                            std::fs::Permissions::from_mode(if mode & 0o111 != 0 {
                                0o700
                            } else {
                                0o600
                            }),
                        )?;
                    }
                }
            }
        }
        "zip" => {
            let mut zip = zip::ZipArchive::new(File::open(archive)?)?;
            ensure!(
                zip.len() <= 100_000,
                "Component archive has too many members"
            );
            for n in 0..zip.len() {
                let mut entry = zip.by_index(n)?;
                let relative = entry.enclosed_name().context("Unsafe ZIP path")?;
                safe_member(&relative)?;
                let mode = entry.unix_mode().unwrap_or(0);
                ensure!(
                    mode & 0o170000 == 0
                        || matches!(mode & 0o170000, 0o100000 | 0o040000 | 0o120000),
                    "Special ZIP member rejected"
                );
                if mode & 0o170000 == 0o120000 {
                    ensure!(entry.size() <= 4096, "Component link target exceeds limit");
                    let mut target = String::new();
                    entry.read_to_string(&mut target)?;
                    links.push((destination.join(relative), PathBuf::from(target)));
                    continue;
                }
                total = total
                    .checked_add(entry.size())
                    .context("Component archive size overflow")?;
                ensure!(
                    total <= 16 * 1024 * 1024 * 1024,
                    "Expanded component exceeds limit"
                );
                let output = destination.join(relative);
                if entry.is_dir() {
                    std::fs::create_dir_all(&output)?;
                } else {
                    std::fs::create_dir_all(output.parent().context("Missing member parent")?)?;
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&output)?;
                    std::io::copy(&mut entry, &mut file)?;
                    file.sync_all()?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(
                            &output,
                            std::fs::Permissions::from_mode(if mode & 0o111 != 0 {
                                0o700
                            } else {
                                0o600
                            }),
                        )?;
                    }
                }
            }
        }
        _ => bail!("Unsupported component archive format"),
    }
    #[cfg(windows)]
    ensure!(
        links.is_empty(),
        "Windows component symlinks are not supported"
    );
    #[cfg(unix)]
    for (path, target) in &links {
        ensure!(
            target.is_relative() && !target.to_string_lossy().contains('\\'),
            "Absolute component link rejected"
        );
        let mut depth = path
            .parent()
            .context("Missing link parent")?
            .strip_prefix(destination)?
            .components()
            .count();
        for part in target.components() {
            match part {
                std::path::Component::Normal(_) => depth += 1,
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    ensure!(depth > 0, "Component link escapes root");
                    depth -= 1;
                }
                _ => bail!("Unsafe component link"),
            }
        }
        std::fs::create_dir_all(path.parent().context("Missing link parent")?)?;
        std::os::unix::fs::symlink(target, path)?;
    }
    #[cfg(unix)]
    for (path, _) in links {
        ensure!(
            canonical_path(&path)?.starts_with(destination),
            "Component link resolves outside object"
        );
    }
    Ok(())
}
fn safe_member(path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            && !path.to_string_lossy().contains('\\'),
        "Unsafe component archive path"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_traversal_and_absolute_members() {
        for path in ["../outside", "/absolute", "a/../b", "a\\b"] {
            assert!(safe_member(Path::new(path)).is_err());
        }
        assert!(safe_member(Path::new("resources/fonts/font.ttf")).is_ok());
    }
    #[test]
    fn archive_duplicate_does_not_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("a.tar.gz");
        let file = File::create(&archive).unwrap();
        let gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut tar = tar::Builder::new(gz);
        for data in [b"old", b"new"] {
            let mut h = tar::Header::new_gnu();
            h.set_size(3);
            h.set_mode(0o755);
            h.set_cksum();
            tar.append_data(&mut h, "image", &data[..]).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        let output = temp.path().join("unpacked");
        assert!(extract(&archive, "tar.gz", &output).is_err());
        assert_eq!(std::fs::read(output.join("image")).unwrap(), b"old");
    }
    #[cfg(windows)]
    #[test]
    fn windows_update_archive_rejects_even_internal_links() {
        use std::io::Write as _;
        use zip::write::SimpleFileOptions;

        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("component.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive).unwrap());
        zip.start_file("image", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"component").unwrap();
        zip.add_symlink("alias", "image", SimpleFileOptions::default())
            .unwrap();
        zip.finish().unwrap();

        let output = temp.path().join("unpacked");
        assert!(extract(&archive, "zip", &output).is_err());
        assert_eq!(std::fs::read(output.join("image")).unwrap(), b"component");
        assert_eq!(
            std::fs::symlink_metadata(output.join("alias"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn json_limit_and_symlink_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("metadata.json");
        std::fs::write(&file, b"{}").unwrap();
        assert!(read_json::<serde_json::Value>(&file, false).is_ok());
        #[cfg(unix)]
        {
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(read_json::<serde_json::Value>(&link, false).is_err());
        }
        File::create(&file).unwrap().set_len(MAX_JSON + 1).unwrap();
        assert!(read_json::<serde_json::Value>(&file, false).is_err());
    }
}

pub(super) fn app_identity() -> serde_json::Value {
    serde_json::json!({"version":option_env!("PSESS_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
        "sourceSha":option_env!("PSESS_BUILD_SOURCE_SHA").unwrap_or(""),
        "inputHash":option_env!("PSESS_COMPONENT_INPUT_HASH").unwrap_or(""),"abiVersion":1})
}

fn appimage_payload(executable: &Path) -> Result<Option<(PathBuf, PathBuf)>> {
    if !cfg!(target_os = "linux") {
        return Ok(None);
    }
    let Some(image) = std::env::var_os("APPIMAGE") else {
        return Ok(None);
    };
    let image = std::fs::canonicalize(image)?;
    ensure!(
        image.is_file(),
        "AppImage installation is not a regular file"
    );
    let mount = std::fs::canonicalize(
        std::env::var_os("APPDIR").context("Missing AppImage mount binding")?,
    )?;
    let payload = executable.parent().context("Missing AppImage payload")?;
    ensure!(
        payload == mount.join("usr/lib/psess-sessions")
            || payload == mount.join("usr/lib/paseo-sessions"),
        "AppImage executable/mount binding differs"
    );
    let mut header = [0u8; 11];
    File::open(&image)?.read_exact(&mut header)?;
    ensure!(
        &header[..4] == b"\x7fELF" && &header[8..11] == b"AI\x02",
        "Original installation is not a type-2 AppImage"
    );
    Ok(Some((image, payload.to_owned())))
}

// An in-app update changes the selected object, not the read-only AppImage.
// Authenticate the mounted launcher against its own manifest, never the new GUI.
fn mounted_bootstrap(payload: &Path, executable: &Path, target: &str) -> Result<Bootstrap> {
    let bootstrap: Bootstrap = read_json(&payload.join("components.json"), false)?;
    ensure!(
        bootstrap.schema_version == 1 && bootstrap.target == target,
        "AppImage bootstrap identity mismatch"
    );
    let app = bootstrap
        .components
        .get(&ComponentId::App)
        .context("Missing AppImage launcher")?;
    components::validate_component(app, target, REPOSITORY)?;
    ensure!(
        app.id == ComponentId::App
            && bootstrap
                .roots
                .get(&ComponentId::App)
                .is_some_and(|root| root == ".")
            && executable == payload.join(&app.executable)
            && sha256_file(executable)? == app.executable_sha256,
        "AppImage launcher differs from its installed inventory"
    );
    Ok(bootstrap)
}

fn open_private(path: &Path, create_new: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    if create_new {
        options.create_new(true);
    } else {
        options.create(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    private(path)?;
    Ok(file)
}
fn create_private(path: &Path) -> Result<()> {
    if !entry_exists(path)? {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(path)?;
        }
        #[cfg(windows)]
        {
            std::fs::create_dir(path)?;
            psess_client::windows_security::restrict_directory_to_current_user(path)
                .context("Cannot protect component directory")?;
        }
    }
    private(path)
}
fn atomic_sync(path: &Path, value: &impl Serialize) -> Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    // An elevated process would otherwise make Administrators the owner, and
    // the store then refuses its own file as not private to this user.
    #[cfg(windows)]
    let mut file = psess_client::windows_security::create_private_file(&temporary)?;
    #[cfg(not(windows))]
    let mut file = open_private(&temporary, true)?;
    serde_json::to_writer(&mut file, value)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)?;
    #[cfg(unix)]
    File::open(path.parent().context("Missing metadata directory")?)?.sync_all()?;
    Ok(())
}

/// Cross-language receipt digest; see component-helper-api.md. Links are only
/// followed for containment validation, never for entry enumeration or hashing.
fn tree_digest(root: &Path) -> Result<String> {
    fn walk(root: &Path, at: &Path, entries: &mut Vec<(String, PathBuf)>) -> Result<()> {
        for entry in std::fs::read_dir(at)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)?
                .to_str()
                .context("Component paths must be UTF-8")?
                .replace('\\', "/");
            let metadata = std::fs::symlink_metadata(&path)?;
            entries.push((relative, path.clone()));
            if metadata.is_dir() {
                walk(root, &path, entries)?;
            }
            ensure!(
                entries.len() <= 100_000,
                "Component tree exceeds entry limit"
            );
        }
        Ok(())
    }
    let mut entries = Vec::new();
    walk(root, root, &mut entries)?;
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut digest = Sha512::new();
    let mut buffer = [0u8; 128 * 1024];
    for (relative, path) in entries {
        let metadata = std::fs::symlink_metadata(&path)?;
        let (kind, size, link) = if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(&path)?;
            ensure!(
                target.is_relative() && canonical_path(&path)?.starts_with(root),
                "Component link escapes immutable object"
            );
            let bytes = target
                .to_str()
                .context("Component link is not UTF-8")?
                .as_bytes()
                .to_vec();
            ("l", bytes.len() as u64, Some(bytes))
        } else if metadata.is_dir() {
            ("d", 0, None)
        } else {
            ensure!(metadata.is_file(), "Special file in component object");
            ("f", metadata.len(), None)
        };
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            u8::from(metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        };
        #[cfg(windows)]
        let executable = 0u8;
        digest.update(
            format!("{kind} {}:{relative} {executable} {size}\n", relative.len()).as_bytes(),
        );
        if let Some(bytes) = link {
            digest.update(&bytes);
        } else if kind == "f" {
            let mut file = File::open(&path)?;
            loop {
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                digest.update(&buffer[..n]);
            }
        }
        digest.update(b"\n");
    }
    Ok(hex::encode(digest.finalize()))
}

fn selected_object_base(
    executable: &Path,
    support: &Path,
    legacy: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let Some((root, relative)) = std::iter::once(support).chain(legacy).find_map(|support| {
        let root = support.join("desktop-components");
        let relative = executable.strip_prefix(&root).ok()?;
        Some((root, relative))
    }) else {
        return Ok(None);
    };
    let mut parts = relative.components();
    let id = parts
        .next()
        .context("Missing component installation")?
        .as_os_str()
        .to_str()
        .context("Invalid installation path")?;
    components::validate_sha256(id)?;
    ensure!(
        parts.next().is_some_and(|p| p.as_os_str() == "objects"),
        "Invalid selected component path"
    );
    let digest = parts
        .next()
        .context("Missing component object")?
        .as_os_str()
        .to_str()
        .context("Invalid object path")?;
    components::validate_sha256(digest)?;
    let directory = root.join(id);
    private(&directory)?;
    let selection: Selection = read_json(&directory.join("selection.json"), true)?;
    canonical(&selection.base_root)?;
    ensure!(
        selection.installation_id == id && installation_key(&selection.base_root)? == id,
        "Selected object installation binding differs"
    );
    Ok(Some(selection.base_root))
}

#[cfg(all(test, target_os = "linux"))]
mod selection_tests {
    use super::*;
    use psess_protocol::components::ArtifactRef;

    fn fixture() -> (tempfile::TempDir, Store) {
        let temp = tempfile::tempdir().unwrap();
        let base_root = temp.path().join("base");
        let directory = temp.path().join("store");
        create_private(&base_root).unwrap();
        create_private(&directory).unwrap();
        let target = target().unwrap();
        let mut components = BTreeMap::new();
        let mut roots = BTreeMap::new();
        for id in [
            ComponentId::App,
            ComponentId::Daemon,
            ComponentId::Tailnet,
            ComponentId::UpdateHelper,
        ] {
            let image = base_root.join(id.as_str());
            std::fs::write(&image, id.as_str()).unwrap();
            let identity = ComponentIdentity {
                version: "1.0.0".into(),
                source_sha: "a".repeat(40),
                input_hash: "b".repeat(64),
                abi_version: id.initial_abi_version(),
            };
            components.insert(
                id,
                ComponentRef {
                    id,
                    target: target.clone(),
                    identity,
                    artifact: ArtifactRef {
                        url: format!(
                            "https://github.com/{REPOSITORY}/releases/download/v1.0.0/{id}.tar.gz"
                        ),
                        sha256: hex::encode(Sha256::digest(id.as_str().as_bytes())),
                        size: 10,
                        format: "tar.gz".into(),
                        origin_tag: "v1.0.0".into(),
                    },
                    executable: id.as_str().into(),
                    executable_sha256: sha256_file(&image).unwrap(),
                    requires: if id == ComponentId::App {
                        [
                            ComponentId::Daemon,
                            ComponentId::Tailnet,
                            ComponentId::UpdateHelper,
                        ]
                        .into_iter()
                        .map(|dependency| (dependency, dependency.initial_abi_version()))
                        .collect()
                    } else {
                        BTreeMap::new()
                    },
                },
            );
            roots.insert(id, ".");
        }
        atomic_sync(&base_root.join("components.json"),&serde_json::json!({"schemaVersion":1,"target":target,"components":components,"roots":roots,"packages":[]})).unwrap();
        let installation_id = hex::encode(Sha256::digest(base_root.to_str().unwrap().as_bytes()));
        (
            temp,
            Store {
                directory,
                base_root,
                installation_id,
                target,
            },
        )
    }

    #[test]
    fn only_the_matching_installation_keeps_the_previous_store_and_journals() {
        let (temp, mut store) = fixture();
        let support = temp.path().join("new");
        let previous = temp.path().join("previous");
        let id = &store.installation_id;
        let old = previous.join("desktop-components").join(id);
        let new = support.join("desktop-components").join(id);
        let resolve = |hint: Option<&Path>| store_directory(&support, Some(&previous), id, hint);
        create_private(&previous).unwrap();
        create_private(&previous.join("desktop-components")).unwrap();
        create_private(&previous.join("desktop-components").join("b".repeat(64))).unwrap();
        assert_eq!(resolve(None).unwrap(), new);
        assert!(resolve(Some(&old)).is_err());
        std::fs::rename(&store.directory, &old).unwrap();
        store.directory = resolve(Some(&old)).unwrap();
        assert_eq!(store.directory, old);
        assert_eq!(
            store.operations_root(),
            previous.join("desktop-app-update").join(id)
        );
        assert_eq!(store_directory(&support, None, id, None).unwrap(), new);
        assert!(resolve(Some(&new)).is_err());

        let mut selection = store.selection().unwrap();
        atomic_sync(&old.join("selection.json"), &selection).unwrap();
        let executable = old
            .join("objects")
            .join("a".repeat(64))
            .join("psess-sessions");
        let direct = || selected_object_base(&executable, &support, Some(&previous));
        assert_eq!(direct().unwrap().unwrap(), store.base_root);
        selection.base_root = previous.clone();
        atomic_sync(&old.join("selection.json"), &selection).unwrap();
        assert!(direct().is_err());

        create_private(&support).unwrap();
        create_private(&support.join("desktop-components")).unwrap();
        std::os::unix::fs::symlink(&old, &new).unwrap();
        assert!(resolve(None).is_err());
        assert!(store_directory(&support, None, id, None).is_err());
    }

    #[test]
    fn staged_app_requires_a_psess_runtime_before_shutdown() {
        let validation = PathBuf::from(format!("validate-{}", "a".repeat(64)));
        assert!(check_probe_runtime(&validation, None).is_err());
        assert!(check_probe_runtime(&validation, Some("paseo")).is_err());
        check_probe_runtime(&validation, Some("psess")).unwrap();
        check_probe_runtime(Path::new("installed"), None).unwrap();
    }

    #[test]
    fn replacing_an_appimage_upgrades_the_previous_runtime_under_the_store_lease() {
        use flate2::{Compression, write::GzEncoder};
        let (temp, mut store) = fixture();
        let payload = store.base_root.clone();
        store.base_root = temp.path().join("Passession.AppImage");
        std::fs::write(&store.base_root, b"image").unwrap();
        store.installation_id = installation_key(&store.base_root).unwrap();
        store.directory = store_directory(temp.path(), None, &store.installation_id, None).unwrap();
        let manifest = payload.join("components.json");
        let archives = payload.join("component-bootstrap");
        create_private(&archives).unwrap();
        let package = |app: &str, daemon: &str| {
            let mut data: serde_json::Value = read_json(&manifest, false).unwrap();
            for (id, entry) in data["components"].as_object_mut().unwrap() {
                let name = match id.as_str() {
                    "daemon" => daemon,
                    "app" => app,
                    other => other,
                };
                let file = payload.join(name);
                std::fs::write(&file, name).unwrap();
                let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
                tar.append_path_with_name(&file, name).unwrap();
                let archive = tar.into_inner().unwrap().finish().unwrap();
                let digest = hex::encode(Sha256::digest(&archive));
                std::fs::write(archives.join(format!("{digest}.tar.gz")), &archive).unwrap();
                entry["executable"] = serde_json::json!(name);
                entry["executableSha256"] = serde_json::json!(sha256_file(&file).unwrap());
                entry["artifact"]["sha256"] = serde_json::json!(digest);
                entry["artifact"]["size"] = serde_json::json!(archive.len());
            }
            atomic_sync(&manifest, &data).unwrap();
            mounted_bootstrap(&payload, &payload.join(app), &store.target).unwrap()
        };
        store
            .import_appimage(&payload, package("paseo_sessions", "paseo"))
            .unwrap();
        let lease = try_existing_lease(&store.directory).unwrap().unwrap();
        assert!(
            store
                .import_appimage(&payload, package("psess-sessions", "psess"))
                .is_err()
        );
        assert!(previous_daemon(&store.selection().unwrap().active));
        drop(lease);
        store
            .import_appimage(&payload, package("psess-sessions", "psess"))
            .unwrap();
        let selected = store.selection().unwrap();
        assert_eq!(selected.generation, 1);
        assert_eq!(
            selected.active[&ComponentId::Daemon].component.executable,
            "psess"
        );
        assert_eq!(
            selected.active[&ComponentId::App].component.executable,
            "psess-sessions"
        );
        let launcher = payload.join("psess-sessions");
        std::fs::write(&launcher, b"changed").unwrap();
        assert!(mounted_bootstrap(&payload, &launcher, &store.target).is_err());
    }

    #[test]
    fn mac_tailnet_cohort_requires_the_exact_app_image_and_archive() {
        let (_temp, store) = fixture();
        let current = store.selection().unwrap().active;
        let app = &current[&ComponentId::App].component;
        let mut tailnet = app.clone();
        tailnet.id = ComponentId::Tailnet;
        assert!(validate_mac_tailnet_cohort(app, &tailnet).is_ok());
        for candidate in [
            ComponentRef {
                executable: "different-image".into(),
                ..tailnet.clone()
            },
            ComponentRef {
                executable_sha256: "0".repeat(64),
                ..tailnet.clone()
            },
            ComponentRef {
                artifact: current[&ComponentId::Tailnet].component.artifact.clone(),
                ..tailnet
            },
        ] {
            assert!(validate_mac_tailnet_cohort(app, &candidate).is_err());
        }
    }
    #[test]
    fn missing_established_selection_never_reverts_to_base() {
        let (_temp, store) = fixture();
        assert_eq!(store.selection().unwrap().generation, 0);
        atomic_sync(
            &store.directory.join("established"),
            &serde_json::json!({"schemaVersion":1,"installationId":store.installation_id}),
        )
        .unwrap();
        assert!(store.selection().is_err());
    }
    #[test]
    fn orphan_trial_uses_complete_active_without_loading_candidate() {
        let (_temp, store) = fixture();
        let mut selection = store.selection().unwrap();
        let active = selection.active.clone();
        let mut broken = active.clone();
        broken.get_mut(&ComponentId::Daemon).unwrap().root = "objects/missing".into();
        selection.trial = Some(Trial {
            operation_id: uuid::Uuid::new_v4().to_string(),
            components: broken,
        });
        atomic_sync(&store.directory.join("selection.json"), &selection).unwrap();
        open_private(&store.directory.join("lease"), true).unwrap();
        let loaded = store.selection().unwrap();
        assert_eq!(store.runnable(&loaded).unwrap(), active);
    }
    #[test]
    fn corrupt_active_image_and_foreign_installation_are_rejected() {
        let (_temp, store) = fixture();
        let mut selection = store.selection().unwrap();
        atomic_sync(&store.directory.join("selection.json"), &selection).unwrap();
        selection.installation_id = "0".repeat(64);
        atomic_sync(&store.directory.join("selection.json"), &selection).unwrap();
        assert!(store.selection().is_err());
        selection.installation_id = store.installation_id.clone();
        atomic_sync(&store.directory.join("selection.json"), &selection).unwrap();
        std::fs::write(store.base_root.join("daemon"), b"corrupt").unwrap();
        assert!(store.selection().is_err());
    }
    #[test]
    fn installed_package_replacing_the_base_becomes_the_next_generation() {
        let (_temp, store) = fixture();
        let selection = store.selection().unwrap();
        atomic_sync(&store.directory.join("selection.json"), &selection).unwrap();
        atomic_sync(
            &store.directory.join("established"),
            &serde_json::json!({"schemaVersion":1,"installationId":store.installation_id}),
        )
        .unwrap();
        let manifest_path = store.base_root.join("components.json");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        let installed = hex::encode(Sha256::digest(b"upgraded app"));
        manifest["components"]["app"]["executableSha256"] = serde_json::json!(installed);
        atomic_sync(&manifest_path, &manifest).unwrap();
        // A manifest the installed images do not match is not a package to adopt.
        assert!(store.selection().is_err());
        std::fs::write(store.base_root.join("app"), b"upgraded app").unwrap();
        let adopted = store.selection().unwrap();
        assert_eq!(adopted.generation, 1);
        assert!(adopted.trial.is_none());
        assert_eq!(
            adopted.active[&ComponentId::App]
                .component
                .executable_sha256,
            installed
        );
        assert_eq!(store.selection().unwrap().generation, 1);
    }
    #[test]
    fn failed_operation_needs_an_idle_verified_new_installation() {
        use serde_json::json;
        let (temp, store) = fixture();
        let id = uuid::Uuid::new_v4().to_string();
        let directory = temp.path().join(&id);
        create_private(&directory).unwrap();
        open_private(&directory.join("lease"), true).unwrap();
        open_private(&store.directory.join("lease"), true).unwrap();
        let mut selection = store.selection().unwrap();
        let image = store.image(&selection.active[&ComponentId::App]).unwrap();
        let operation = json!({"operationId":id,"restartGroup":"gui","targetComponents":identities(&selection.active)});
        let request = directory.join("request.json");
        atomic_sync(&request, &json!({
            "schemaVersion":2,"mode":"componentTransaction","operationId":id,"restartGroup":"gui",
            "installationId":store.installation_id,"target":store.target,"storeDirectory":store.directory,
            "operationDirectory":directory,"baseRoot":store.base_root,"currentGeneration":0,
            "targetComponents":selection.active
        })).unwrap();
        let mut child = Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let child_identity = process_identity(child.id()).unwrap();
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        let journal_path = directory.join("journal.json");
        let mut journal = json!({"schemaVersion":2,"launchPending":false,"launched":child_identity,
            "requestDigest":hex::encode(Sha512::digest(std::fs::read(&request).unwrap())),
            "status":{"schemaVersion":2,"operationId":id,"restartGroup":"gui","helperProcess":child_identity,
                "expectedComponents":operation["targetComponents"]}
        });
        atomic_sync(&journal_path, &journal).unwrap();
        let selection_path = store.directory.join("selection.json");
        let proof = || store.installed_repair(&directory, &operation, &image);
        atomic_sync(&selection_path, &selection).unwrap();
        assert!(
            proof().unwrap().is_none(),
            "the old generation cannot clear its own failure"
        );
        selection.generation += 1;
        selection.trial = Some(Trial {
            operation_id: id.clone(),
            components: selection.active.clone(),
        });
        atomic_sync(&selection_path, &selection).unwrap();
        assert!(proof().unwrap().is_none());
        selection.trial = None;
        atomic_sync(&selection_path, &selection).unwrap();
        let lease = try_existing_lease(&store.directory).unwrap().unwrap();
        assert!(proof().unwrap().is_none());
        drop(lease);
        journal["launched"] = process_identity(std::process::id()).unwrap();
        atomic_sync(&journal_path, &journal).unwrap();
        assert!(proof().unwrap().is_none(), "do not retire a live trial");
        journal["launched"] = child_identity;
        journal["launchPending"] = json!(true);
        atomic_sync(&journal_path, &journal).unwrap();
        assert!(
            proof().unwrap().is_none(),
            "an unrecorded launch is ambiguous"
        );
        journal["launchPending"] = json!(false);
        atomic_sync(&journal_path, &journal).unwrap();
        let repair = proof().unwrap().unwrap();
        assert_eq!(repair.expected, json!(app_identities(&selection.active)));
        assert!(try_existing_lease(&directory).unwrap().is_none());
        assert!(try_existing_lease(&store.directory).unwrap().is_none());
        drop(repair);
        std::fs::write(&image, b"damaged installation").unwrap();
        assert!(proof().is_err());
    }
    #[test]
    fn unsafe_selected_root_cannot_choose_arbitrary_executable() {
        let (_temp, store) = fixture();
        let selection = store.selection().unwrap();
        let mut reference = selection.active[&ComponentId::Daemon].clone();
        reference.root = "../other".into();
        assert!(store.image(&reference).is_err());
        reference.root = "base/other".into();
        assert!(store.image(&reference).is_err());
    }
    #[test]
    fn resource_digest_detects_dependency_corruption() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("library.so"), b"trusted").unwrap();
        let before = tree_digest(temp.path()).unwrap();
        std::fs::write(temp.path().join("library.so"), b"corrupt").unwrap();
        assert_ne!(before, tree_digest(temp.path()).unwrap());
    }
}

/// Reject duplicate keys before converting security-sensitive maps to DTOs.
/// serde_json's recursion limit also rejects excessively nested input.
pub(super) fn strict_json(bytes: &[u8]) -> Result<serde_json::Value> {
    struct Unique(serde_json::Value);
    impl<'de> Deserialize<'de> for Unique {
        fn deserialize<D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Self, D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = Unique;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("JSON without duplicate keys")
                }
                fn visit_bool<E: serde::de::Error>(
                    self,
                    v: bool,
                ) -> std::result::Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<Unique, E> {
                    Ok(Unique(
                        serde_json::Number::from_f64(v)
                            .ok_or_else(|| E::custom("Invalid JSON number"))?
                            .into(),
                    ))
                }
                fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_string<E: serde::de::Error>(
                    self,
                    v: String,
                ) -> std::result::Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Unique, E> {
                    Ok(Unique(serde_json::Value::Null))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> std::result::Result<Unique, A::Error> {
                    let mut values = Vec::new();
                    while let Some(Unique(value)) = seq.next_element::<Unique>()? {
                        if values.len() >= 100_000 {
                            return Err(serde::de::Error::custom("JSON array exceeds limit"));
                        }
                        values.push(value);
                    }
                    Ok(Unique(values.into()))
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> std::result::Result<Unique, A::Error> {
                    let mut values = serde_json::Map::new();
                    while let Some((key, Unique(value))) = map.next_entry::<String, Unique>()? {
                        if values.len() >= 100_000 || values.insert(key, value).is_some() {
                            return Err(serde::de::Error::custom(
                                "Duplicate or excessive JSON keys",
                            ));
                        }
                    }
                    Ok(Unique(values.into()))
                }
            }
            deserializer.deserialize_any(Visitor)
        }
    }
    ensure!(
        bytes.len() as u64 <= MAX_JSON,
        "Component JSON exceeds limit"
    );
    Ok(serde_json::from_slice::<Unique>(bytes)?.0)
}

pub(super) fn normalize_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let value = path.to_string_lossy();
        if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = value.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path.to_owned()
}
pub(super) fn canonical_path(path: impl AsRef<Path>) -> Result<PathBuf> {
    Ok(normalize_path(&std::fs::canonicalize(path)?))
}
pub(super) fn same_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        return normalize_path(left)
            .to_string_lossy()
            .eq_ignore_ascii_case(&normalize_path(right).to_string_lossy());
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

pub fn report_startup_error(error: &anyhow::Error) {
    eprintln!("Desktop component startup refused: {error:#}");
    rfd::MessageDialog::new()
        .set_title("Passession component recovery required")
        .set_description(format!("The selected desktop components could not be verified. No older bundled runtime was started.\n\n{error:#}"))
        .set_level(rfd::MessageLevel::Error)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

#[cfg(test)]
mod metadata_tests {
    #[test]
    fn duplicate_keys_and_trailing_json_cannot_change_selection_meaning() {
        assert!(super::strict_json(br#"{"active":{"daemon":1,"daemon":2}}"#).is_err());
        assert!(super::strict_json(br#"{"schemaVersion":1,"schemaVersion":2}"#).is_err());
        assert!(super::strict_json(br#"{} {}"#).is_err());
        assert!(super::strict_json(br#"{"active":{"daemon":1},"trial":null}"#).is_ok());
    }
    #[cfg(windows)]
    #[test]
    fn windows_extended_paths_have_one_installation_binding() {
        use std::path::Path;
        assert_eq!(
            super::normalize_path(Path::new(r"\\?\C:\App")),
            Path::new(r"C:\App")
        );
        assert_eq!(
            super::normalize_path(Path::new(r"\\?\UNC\host\share\App")),
            Path::new(r"\\host\share\App")
        );
        assert!(super::same_path(
            Path::new(r"\\?\C:\App"),
            Path::new(r"c:\app")
        ));
    }
}

#[cfg(unix)]
fn sync_tree(root: &Path) -> Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else if kind.is_file() {
            File::open(entry.path())?.sync_all()?;
        }
    }
    File::open(root)?.sync_all()?;
    Ok(())
}

fn process_image(pid: u32) -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        canonical_path(std::fs::read_link(format!("/proc/{pid}/exe"))?)
    }
    #[cfg(target_os = "macos")]
    {
        #[link(name = "proc")]
        unsafe extern "C" {
            fn proc_pidpath(pid: i32, buffer: *mut libc::c_void, capacity: u32) -> i32;
        }
        let mut buffer = [0u8; 4096];
        let count = unsafe {
            proc_pidpath(
                i32::try_from(pid)?,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
            )
        };
        ensure!(count > 0, "Cannot identify component helper executable");
        let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
        canonical_path(Path::new(std::str::from_utf8(&buffer[..end])?))
    }
    #[cfg(windows)]
    unsafe {
        use windows::{
            Win32::{
                Foundation::CloseHandle,
                System::Threading::{
                    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
                    QueryFullProcessImageNameW,
                },
            },
            core::PWSTR,
        };
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let mut buffer = [0u16; 32768];
        let mut length = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(handle);
        result?;
        canonical_path(String::from_utf16(&buffer[..length as usize])?)
    }
}

fn entry_exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}
