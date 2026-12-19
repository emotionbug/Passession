//! Flutter-compatible client state and layouts (JSON files on native, origin-local JSON
//! values in the browser).
pub(crate) mod prefs;

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};
#[cfg(not(target_arch = "wasm32"))]
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};

use crate::{CoreError, host_config, ids::encode_component};

pub(crate) const MAIN_WINDOW: &str = "main";

/// Native client data lives under this directory inside the application support root.
#[cfg(not(target_arch = "wasm32"))]
pub const NATIVE_DIR: &str = "psess-native";

#[derive(Clone)]
pub(crate) struct Paths {
    pub app: PathBuf,
    pub dir: PathBuf,
}

impl Paths {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            app: state_dir.to_path_buf(),
            #[cfg(not(target_arch = "wasm32"))]
            dir: state_dir.join(NATIVE_DIR),
            // Browser storage uses file names under the existing origin-local prefix.
            #[cfg(target_arch = "wasm32")]
            dir: PathBuf::new(),
        }
    }
    fn state(&self) -> PathBuf {
        self.dir.join("state.json")
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn lock(&self) -> PathBuf {
        self.dir.join("state.lock")
    }
    pub fn replica(&self, server_id: &str) -> PathBuf {
        self.dir.join(format!(
            "replica-{}.json",
            URL_SAFE_NO_PAD.encode(server_id.as_bytes())
        ))
    }
    pub fn layout(&self, window: &str) -> PathBuf {
        self.dir
            .join(format!("layout-{}.json", encode_component(window)))
    }
    pub fn prefs(&self) -> PathBuf {
        self.app.join("shared_preferences.json")
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn io_error(action: &str, path: &Path, error: std::io::Error) -> CoreError {
    CoreError::new(
        "STORAGE_IO",
        format!("{action} {}: {error}", path.display()),
        false,
    )
}

#[cfg(not(target_arch = "wasm32"))]
fn read_optional<T>(
    path: &Path,
    read: impl FnOnce(&Path) -> std::io::Result<T>,
) -> Result<Option<T>, CoreError> {
    match read(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error("Cannot read", path, error)),
    }
}

pub(crate) fn read_file(path: &Path) -> Result<Option<Vec<u8>>, CoreError> {
    #[cfg(not(target_arch = "wasm32"))]
    return read_optional(path, |path| fs::read(path));
    #[cfg(target_arch = "wasm32")]
    Ok(psess_browser::storage_get(storage_key(path)).map(String::into_bytes))
}

#[cfg(target_arch = "wasm32")]
fn storage_key(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .expect("storage paths have a UTF-8 file name")
}

pub(crate) struct Replica {
    pub projects: Vec<Value>,
    pub workspaces: Vec<Value>,
    pub agents: Vec<Value>,
    pub cached_at: Option<String>,
}

pub(crate) struct LoadedHost {
    pub server_id: String,
    pub origin_server_id: Option<String>,
    pub config: Value,
    pub connections: Vec<Value>,
    pub replica: Option<Replica>,
    pub replica_error: Option<CoreError>,
}

#[derive(Default)]
pub(crate) struct Loaded {
    pub retained: Map<String, Value>,
    pub preferences: Map<String, Value>,
    pub saved_hosts: Map<String, Value>,
    pub hosts: Vec<LoadedHost>,
    pub layouts: BTreeMap<String, Value>,
    pub suppressed_routes: Vec<String>,
    pub error: Option<CoreError>,
    pub writable: bool,
    pub directory_ready: bool,
    pub written_files: HashMap<PathBuf, String>,
}

#[cfg(not(target_arch = "wasm32"))]
/// Restricts private state to its owner (Flutter `_restrict`: Linux and macOS only; mobile
/// sandboxes and Windows profile ACLs already do).
pub(crate) fn restrict(path: &Path, directory: bool) -> Result<(), CoreError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if directory { 0o700 } else { 0o600 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|error| {
            CoreError::new(
                "STORAGE_PERMISSIONS",
                format!(
                    "Cannot protect private app state {}: {error}",
                    path.display()
                ),
                false,
            )
        })?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = (path, directory);
    Ok(())
}

fn structure_error() -> CoreError {
    CoreError::new(
        "STORAGE_INVALID",
        "App state has an invalid structure",
        false,
    )
}

/// Flutter `_readStateFile`: absent is empty; an invalid document is an error, never defaults.
fn read_state(path: &Path) -> Result<Map<String, Value>, CoreError> {
    let Some(bytes) = read_file(path)? else {
        return Ok(Map::new());
    };
    let decoded: Value = serde_json::from_slice(&bytes).map_err(|error| {
        CoreError::new(
            "STORAGE_INVALID",
            format!("App state is not valid JSON: {error}"),
            false,
        )
    })?;
    let Value::Object(map) = decoded else {
        return Err(structure_error());
    };
    let wrong = |key: &str, ok: fn(&Value) -> bool| map.get(key).is_some_and(|v| !ok(v));
    if wrong("preferences", Value::is_object) || wrong("hosts", Value::is_array) {
        return Err(structure_error());
    }
    Ok(map)
}

fn version(map: &Map<String, Value>) -> i64 {
    map.get("version")
        .and_then(Value::as_f64)
        .map(|v| v as i64)
        .unwrap_or(0)
}

fn object(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn array(value: Option<&Value>) -> Vec<Value> {
    value.and_then(Value::as_array).cloned().unwrap_or_default()
}

/// Host rows keyed by their active config id.
pub(crate) fn host_records(rows: &[Value]) -> Map<String, Value> {
    let mut records = Map::new();
    for row in rows {
        let id = row["config"]["id"].as_str().unwrap_or_default();
        records.insert(id.to_owned(), row.clone());
    }
    records
}

/// Flutter `HostConfig.fromJson` requires string `id`, `label` and `endpoint`.
pub(crate) fn valid_config(config: &Value) -> bool {
    config["id"].is_string() && config["label"].is_string() && config["endpoint"].is_string()
}

/// Only validated alternatives may reach the connection selector. The caller has already
/// admitted the selected config; never promote an alternative in its place.
pub(crate) fn connections(config: &Value, extra: Option<&Value>) -> Vec<Value> {
    let mut connections = vec![config.clone()];
    for candidate in extra.and_then(Value::as_array).into_iter().flatten() {
        if valid_config(candidate)
            && !connections.iter().any(|c| c["id"] == candidate["id"])
            && host_config::resolve(candidate).is_ok()
        {
            connections.push(candidate.clone());
        }
    }
    connections
}

pub(crate) fn read_replica(
    paths: &Paths,
    server_id: &str,
    written: &mut HashMap<PathBuf, String>,
) -> Result<Option<Replica>, CoreError> {
    let path = paths.replica(server_id);
    #[cfg(not(target_arch = "wasm32"))]
    let contents = read_optional(&path, |path| fs::read_to_string(path))?;
    #[cfg(target_arch = "wasm32")]
    let contents = psess_browser::storage_get(storage_key(&path));
    let Some(contents) = contents else {
        return Ok(None);
    };
    let data: Value = serde_json::from_str(&contents).map_err(|error| {
        CoreError::new(
            "STORAGE_INVALID",
            format!("Host cache is not valid JSON: {error}"),
            false,
        )
    })?;
    if data["serverId"] != server_id {
        return Ok(None);
    }
    let rows = |key: &str| {
        array(data.get(key))
            .into_iter()
            .filter(Value::is_object)
            .collect()
    };
    let replica = Replica {
        projects: rows("projects"),
        workspaces: rows("workspaces"),
        agents: rows("agents"),
        cached_at: data["cachedAt"]
            .as_str()
            .filter(|at| {
                chrono::DateTime::parse_from_rfc3339(at).is_ok()
                    || chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%dT%H:%M:%S%.f").is_ok()
            })
            .map(str::to_owned),
    };
    written.insert(path, contents);
    Ok(Some(replica))
}

#[cfg(not(target_arch = "wasm32"))]
fn load_layouts(paths: &Paths, loaded: &mut Loaded) {
    let Ok(entries) = fs::read_dir(&paths.dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        load_layout(entry.path(), name, loaded);
    }
}

#[cfg(target_arch = "wasm32")]
fn load_layouts(paths: &Paths, loaded: &mut Loaded) {
    for name in psess_browser::storage_keys() {
        load_layout(paths.dir.join(&name), &name, loaded);
    }
}

fn load_layout(path: PathBuf, name: &str, loaded: &mut Loaded) {
    let Some(encoded) = name
        .strip_prefix("layout-")
        .and_then(|rest| rest.strip_suffix(".json"))
    else {
        return;
    };
    let Ok(window) = percent_encoding::percent_decode_str(encoded).decode_utf8() else {
        return;
    };
    #[cfg(not(target_arch = "wasm32"))]
    let contents = fs::read_to_string(&path).ok();
    #[cfg(target_arch = "wasm32")]
    let contents = psess_browser::storage_get(name);
    let Some(contents) = contents else { return };
    if let Ok(layout @ Value::Object(_)) = serde_json::from_str::<Value>(&contents) {
        loaded.written_files.insert(path, contents);
        loaded.layouts.insert(window.into_owned(), layout);
    }
}

pub(crate) fn load(paths: &Paths) -> Loaded {
    let mut loaded = Loaded {
        writable: true,
        ..Loaded::default()
    };
    let result = (|| -> Result<(), CoreError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            fs::create_dir_all(&paths.dir).map_err(|e| io_error("Cannot create", &paths.dir, e))?;
            restrict(&paths.dir, true)?;
        }
        loaded.directory_ready = true;
        load_layouts(paths, &mut loaded);
        let retained = read_state(&paths.state())?;
        if version(&retained) > 1 {
            return Err(CoreError::new(
                "STORAGE_NEWER",
                "App state belongs to a newer PSESS version; it will not be overwritten.",
                false,
            ));
        }
        loaded.retained = retained;
        loaded.preferences = object(loaded.retained.get("preferences"));
        let rows = loaded.retained.get("hosts").and_then(Value::as_array);
        let mut invalid_rows = Vec::new();
        for (index, row) in rows.into_iter().flatten().enumerate() {
            let config = &row["config"];
            if !valid_config(config) {
                invalid_rows.push(index);
                continue;
            }
            // Keep unsupported profiles out of both auto-connect and the merge base. A save
            // must not treat skipping one as an instruction to delete its other connections.
            if host_config::resolve(config).is_err() {
                continue;
            }
            let server_id = row["serverId"]
                .as_str()
                .or_else(|| config["expectedServerId"].as_str())
                .or_else(|| config["id"].as_str())
                .unwrap_or_default()
                .to_owned();
            let connections = connections(config, row.get("connections"));
            let (replica, replica_error) =
                match read_replica(paths, &server_id, &mut loaded.written_files) {
                    Ok(replica) => (replica, None),
                    Err(error) => (None, Some(error)),
                };
            loaded.hosts.push(LoadedHost {
                server_id,
                origin_server_id: row["originServerId"].as_str().map(str::to_owned),
                config: config.clone(),
                connections,
                replica,
                replica_error,
            });
            let id = config["id"].as_str().unwrap_or_default().to_owned();
            loaded.saved_hosts.insert(id, row.clone());
        }
        if !invalid_rows.is_empty() {
            loaded.writable = false;
            loaded.error = Some(CoreError::new(
                "STORAGE_INVALID",
                format!(
                    "Invalid saved host rows at indices {invalid_rows:?} in state.json; the file will not be overwritten."
                ),
                false,
            ));
        }
        loaded.suppressed_routes = array(loaded.retained.get("suppressedRoutes"))
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        Ok(())
    })();
    if let Err(error) = result {
        // Preserve corrupt/unreadable state for recovery instead of replacing it.
        loaded.error = Some(error);
        loaded.writable = false;
    }
    loaded
}

/// Flutter `_mergeChanges`: applies this store's edits (`before` → `next`) onto `latest`.
pub(crate) fn merge_changes(
    latest: &Map<String, Value>,
    before: &Map<String, Value>,
    next: &Map<String, Value>,
) -> Map<String, Value> {
    let mut result = latest.clone();
    let keys: Vec<&String> = before
        .keys()
        .chain(next.keys().filter(|key| !before.contains_key(*key)))
        .collect();
    for key in keys {
        if before.get(key) == next.get(key) {
            continue;
        }
        match (next.get(key), before.get(key), result.get(key)) {
            (None, _, _) => {
                result.remove(key);
            }
            (Some(Value::Object(n)), Some(Value::Object(b)), Some(Value::Object(r))) => {
                let merged = merge_changes(r, b, n);
                result.insert(key.clone(), Value::Object(merged));
            }
            (Some(value), _, _) => {
                result.insert(key.clone(), value.clone());
            }
        }
    }
    result
}

#[cfg(not(target_arch = "wasm32"))]
/// Writes through a same-directory temporary file and rename.
pub(crate) fn atomic_write(path: &Path, contents: &str) -> Result<(), CoreError> {
    let temporary = PathBuf::from(format!("{}.{}.tmp", path.display(), uuid::Uuid::new_v4()));
    let result = (|| -> Result<(), CoreError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|e| io_error("Cannot create", &temporary, e))?;
        restrict(&temporary, false)?;
        file.write_all(contents.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|e| io_error("Cannot write", &temporary, e))?;
        drop(file);
        fs::rename(&temporary, path).map_err(|e| io_error("Cannot replace", path, e))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn atomic_write(path: &Path, contents: &str) -> Result<(), CoreError> {
    let key = storage_key(path);
    if !psess_browser::storage_set(key, contents) {
        return Err(CoreError::new(
            "STORAGE_IO",
            format!("Browser storage refused to save {key}"),
            false,
        ));
    }
    Ok(())
}

pub(crate) struct StateSnapshot {
    pub preferences: Map<String, Value>,
    pub hosts: Vec<Value>,
    pub suppressed_routes: Vec<String>,
}

pub(crate) struct SaveJob {
    pub state: Option<StateSnapshot>,
    pub saved_preferences: Map<String, Value>,
    pub saved_hosts: Map<String, Value>,
    pub files: Vec<(PathBuf, String)>,
}

pub(crate) struct Saved {
    pub preferences: Map<String, Value>,
    pub hosts: Map<String, Value>,
}

pub(crate) struct SaveOutcome {
    pub state: Result<Option<Saved>, CoreError>,
    pub file_errors: HashMap<PathBuf, CoreError>,
}

#[cfg(not(target_arch = "wasm32"))]
/// The save transaction's lock file. Windows' `LockFileEx` (behind `File::lock`) needs a
/// handle with read or write access; an append-only handle has neither and fails with
/// ERROR_ACCESS_DENIED (os error 5), so the lock is opened for reading and writing.
fn open_lock(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

#[cfg(not(target_arch = "wasm32"))]
/// Rust 1.93's File::lock is unsupported on Android. Use the same flock primitive on
/// Unix, holding the descriptor through the transaction; close releases it even on errors.
fn lock_exclusive(file: &File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        loop {
            // SAFETY: the borrowed File keeps this descriptor open for the call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
    #[cfg(not(unix))]
    file.lock()
}

/// One locked save (Flutter `savePreferences` after change detection). Each replacement
/// is atomic; the state, layouts and host replicas are independent files.
pub(crate) fn save(paths: &Paths, job: SaveJob) -> Result<SaveOutcome, CoreError> {
    #[cfg(not(target_arch = "wasm32"))]
    let _lock = {
        let path = paths.lock();
        let lock = open_lock(&path).map_err(|e| io_error("Cannot open", &path, e))?;
        restrict(&path, false)?;
        lock_exclusive(&lock).map_err(|e| io_error("Cannot lock", &path, e))?;
        lock
    };
    let state = job
        .state
        .map(|snapshot| merge_state(paths, snapshot, &job.saved_preferences, &job.saved_hosts))
        .transpose();
    let file_errors = job
        .files
        .into_iter()
        .filter_map(|(path, contents)| {
            atomic_write(&path, &contents)
                .err()
                .map(|error| (path, error))
        })
        .collect();
    Ok(SaveOutcome { state, file_errors })
}

fn merge_state(
    paths: &Paths,
    snapshot: StateSnapshot,
    saved_preferences: &Map<String, Value>,
    saved_hosts: &Map<String, Value>,
) -> Result<Saved, CoreError> {
    let mut latest = read_state(&paths.state())?;
    if version(&latest) > 1 {
        return Err(CoreError::new(
            "STORAGE_NEWER",
            "A newer client owns the saved state.",
            false,
        ));
    }
    // An unsupported profile can share an id with a valid one. Preserve it verbatim,
    // but never let it replace a direct row in the id-keyed three-way merge.
    let mut latest_hosts = Map::new();
    let mut skipped = Vec::new();
    if let Some(Value::Array(rows)) = latest.remove("hosts") {
        for row in rows {
            let config = &row["config"];
            if !valid_config(config) {
                return Err(structure_error());
            }
            let id = config["id"].as_str().unwrap_or_default();
            if saved_hosts
                .get(id)
                .is_some_and(|saved| saved["config"] == *config)
                || host_config::resolve(config).is_ok()
            {
                latest_hosts.insert(id.to_owned(), row);
            } else {
                skipped.push(row);
            }
        }
    }
    let next_hosts = host_records(&snapshot.hosts);
    let merged_preferences = merge_changes(
        &object(latest.get("preferences")),
        saved_preferences,
        &snapshot.preferences,
    );
    let merged_hosts = merge_changes(&latest_hosts, saved_hosts, &next_hosts);
    let mut routes: Vec<String> = array(latest.get("suppressedRoutes"))
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    for route in snapshot.suppressed_routes {
        if !routes.contains(&route) {
            routes.push(route);
        }
    }
    let mut merged = latest;
    merged.insert("version".into(), json!(1));
    merged.insert("preferences".into(), Value::Object(merged_preferences));
    merged.insert(
        "hosts".into(),
        Value::Array(
            merged_hosts
                .into_iter()
                .map(|(_, row)| row)
                .chain(skipped)
                .collect(),
        ),
    );
    merged.insert("suppressedRoutes".into(), json!(routes));
    let encoded = serde_json::to_string(&Value::Object(merged))
        .map_err(|e| CoreError::new("STORAGE_ENCODE", e.to_string(), false))?;
    atomic_write(&paths.state(), &encoded)?;
    Ok(Saved {
        preferences: snapshot.preferences,
        hosts: next_hosts,
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn native_startup_ignores_an_old_only_profile_and_saves_separately() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("paseo-native");
        fs::create_dir(&old).unwrap();
        let original = br#"{"version":1,"preferences":{"theme":"dark"}}"#;
        fs::write(old.join("state.json"), original).unwrap();
        fs::write(old.join("layout-main.json"), br#"{"tabs":["old"]}"#).unwrap();

        let core = crate::GuiCore::start(
            crate::CoreConfig {
                state_dir: dir.path().to_owned(),
                daemon_home: Some(dir.path().join("daemon")),
                default_endpoint: None,
                tailnet_key_store: None,
            },
            std::sync::Arc::new(|| {}),
        )
        .unwrap();
        core.handle().save_state("layout", json!({"tabs":["new"]}));
        drop(core);

        let loaded = load(&Paths::new(dir.path()));
        assert!(loaded.writable);
        assert!(!loaded.preferences.contains_key("theme"));
        assert_eq!(loaded.layouts[MAIN_WINDOW]["tabs"], json!(["new"]));
        assert_eq!(fs::read(old.join("state.json")).unwrap(), original);
        assert_eq!(
            fs::read(old.join("layout-main.json")).unwrap(),
            br#"{"tabs":["old"]}"#
        );
    }

    #[test]
    fn native_profile_reads_existing_hosts_layout_and_shared_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("psess-native");
        fs::create_dir(&current).unwrap();
        let state = br#"{"version":1,"preferences":{"theme":"dark"},"hosts":[{"serverId":"box","config":{"id":"c","label":"Box","endpoint":"example.test:6767"}}]}"#;
        fs::write(current.join("state.json"), state).unwrap();
        fs::write(current.join("layout-main.json"), br#"{"tabs":["chat"]}"#).unwrap();
        let paths = Paths::new(dir.path());
        fs::write(paths.prefs(), br#"{"flutter.paseo.clientId":"saved"}"#).unwrap();

        let loaded = load(&paths);
        assert!(loaded.writable);
        assert_eq!(loaded.hosts[0].server_id, "box");
        assert_eq!(loaded.preferences["theme"], "dark");
        assert_eq!(loaded.layouts[MAIN_WINDOW]["tabs"], json!(["chat"]));
        assert_eq!(prefs::load(&paths).values["paseo.clientId"], "saved");
    }

    #[cfg(unix)]
    fn try_lock_exclusive(file: &File) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: the borrowed File owns a live descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    #[cfg(unix)]
    #[test]
    fn state_lock_excludes_other_handles_until_owner_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.lock");
        let owner = open_lock(&path).unwrap();
        let other = open_lock(&path).unwrap();
        lock_exclusive(&owner).unwrap();
        assert_eq!(
            try_lock_exclusive(&other).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(owner);
        try_lock_exclusive(&other).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn failed_save_releases_lock_without_overwriting_state() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        fs::create_dir_all(&paths.dir).unwrap();
        let original = br#"{"version":2,"preferences":{"future":true}}"#;
        fs::write(paths.state(), original).unwrap();
        let layout = paths.layout(MAIN_WINDOW);
        let saved = save(
            &paths,
            SaveJob {
                state: Some(StateSnapshot {
                    preferences: Map::new(),
                    hosts: Vec::new(),
                    suppressed_routes: Vec::new(),
                }),
                saved_preferences: Map::new(),
                saved_hosts: Map::new(),
                files: vec![(layout.clone(), r#"{"version":2}"#.into())],
            },
        )
        .unwrap();
        assert_eq!(saved.state.err().unwrap().code, "STORAGE_NEWER");
        assert_eq!(fs::read(paths.state()).unwrap(), original);
        assert_eq!(fs::read_to_string(layout).unwrap(), r#"{"version":2}"#);
        let next = open_lock(&paths.lock()).unwrap();
        try_lock_exclusive(&next).unwrap();
    }

    #[test]
    fn merge_keeps_concurrent_edits_and_applies_ours() {
        let latest = json!({"a":1,"b":{"x":1,"y":2},"other":true});
        let before = json!({"a":1,"b":{"x":1,"y":1}});
        let next = json!({"b":{"x":1,"y":3},"c":4});
        let merged = merge_changes(
            latest.as_object().unwrap(),
            before.as_object().unwrap(),
            next.as_object().unwrap(),
        );
        assert_eq!(
            Value::Object(merged),
            json!({"b":{"x":1,"y":3},"other":true,"c":4})
        );
    }

    #[test]
    fn corrupt_or_newer_state_is_reported_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        fs::create_dir_all(&paths.dir).unwrap();
        fs::write(paths.state(), b"{partial").unwrap();
        fs::write(paths.layout(MAIN_WINDOW), br#"{"version":2}"#).unwrap();
        let loaded = load(&paths);
        assert!(loaded.error.is_some() && !loaded.writable);
        assert_eq!(loaded.layouts[MAIN_WINDOW], json!({"version":2}));
        assert_eq!(fs::read(paths.state()).unwrap(), b"{partial");
        fs::write(paths.state(), br#"{"version":2}"#).unwrap();
        let loaded = load(&paths);
        assert_eq!(loaded.error.unwrap().code, "STORAGE_NEWER");
    }

    #[test]
    fn invalid_saved_host_keeps_other_hosts_and_layout_readable() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        fs::create_dir_all(&paths.dir).unwrap();
        let original = br#"{"version":1,"hosts":[{},{"serverId":"good","config":{"id":"c","label":"Box","endpoint":"localhost:6767"}}]}"#;
        fs::write(paths.state(), original).unwrap();
        fs::write(paths.layout(MAIN_WINDOW), br#"{"version":2}"#).unwrap();
        fs::write(
            paths.replica("good"),
            br#"{"serverId":"good","projects":[{"projectId":"p"}]}"#,
        )
        .unwrap();

        let loaded = load(&paths);
        assert_eq!(loaded.error.unwrap().code, "STORAGE_INVALID");
        assert!(!loaded.writable);
        assert_eq!(loaded.layouts[MAIN_WINDOW], json!({"version":2}));
        assert_eq!(loaded.hosts.len(), 1);
        let host = &loaded.hosts[0];
        assert_eq!(host.server_id, "good");
        assert_eq!(
            host.replica.as_ref().unwrap().projects,
            vec![json!({"projectId":"p"})],
        );
        assert_eq!(fs::read(paths.state()).unwrap(), original);
    }

    #[test]
    fn unsupported_profiles_never_promote_alternatives_or_hide_direct_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        fs::create_dir_all(&paths.dir).unwrap();
        let old = json!({"id":"old","label":"Old","endpoint":"relay://host/srv?key=old"});
        let other = json!({"id":"other","label":"Other","endpoint":"ws://other.test/ws"});
        let ignored = json!({"serverId":"srv","config":old,"connections":[old,other]});
        let active = json!({
            "id":"active","label":"Box","endpoint":"wss://box.test/ws","expectedServerId":"box"
        });
        let ssh = json!({"id":"ssh","label":"SSH","endpoint":"ssh://user@box.test"});
        let stale = json!({"id":"ssh","label":"Old","endpoint":"wss://host/ws?r%6fle=clie%6et"});
        let collision = json!({
            "config":{"id":"active","label":"Old","endpoint":"ws://host/ws?serverId=srv"}
        });
        let state = json!({"version":1,"hosts":[
            ignored,
            {"serverId":"box","config":active,"connections":[active,stale,ssh,old]},
            collision
        ]});
        fs::write(paths.state(), state.to_string()).unwrap();

        let loaded = load(&paths);
        assert!(loaded.writable && loaded.error.is_none());
        assert_eq!(loaded.hosts.len(), 1);
        let host = &loaded.hosts[0];
        assert_eq!(host.config, active);
        assert_eq!(host.connections, [active, ssh]);
        let snapshot = StateSnapshot {
            preferences: Map::new(),
            hosts: vec![json!({
                "serverId":"box","config":host.config,"connections":host.connections
            })],
            suppressed_routes: Vec::new(),
        };
        merge_state(&paths, snapshot, &loaded.preferences, &loaded.saved_hosts).unwrap();
        let reloaded = load(&paths);
        assert_eq!(reloaded.hosts.len(), 1);
        assert_eq!(reloaded.hosts[0].connections, host.connections);
        assert_eq!(reloaded.hosts[0].config, host.config);
        let retained = reloaded.retained["hosts"].as_array().unwrap();
        assert!(retained.contains(&ignored));
        assert!(retained.contains(&collision));
    }

    #[test]
    fn saved_state_round_trips_through_the_merge() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        fs::create_dir_all(&paths.dir).unwrap();
        fs::write(
            paths.state(),
            br#"{"version":1,"preferences":{"theme":"dark","future":{"k":1}},"hosts":[],"unknownRoot":7}"#,
        )
        .unwrap();
        let loaded = load(&paths);
        assert!(loaded.error.is_none());
        let mut preferences = loaded.preferences.clone();
        preferences.insert("language".into(), json!("ko"));
        let config = json!({"id":"c1","label":"Box","endpoint":"localhost:6767","extra":"kept"});
        save(
            &paths,
            SaveJob {
                state: Some(StateSnapshot {
                    preferences,
                    hosts: vec![json!({"serverId":"srv","originServerId":null,"config":config,"connections":[config]})],
                    suppressed_routes: vec!["a/b".into()],
                }),
                saved_preferences: loaded.preferences.clone(),
                saved_hosts: loaded.saved_hosts.clone(),
                files: vec![(paths.layout(MAIN_WINDOW), "{\"version\":2}".into())],
            },
        )
        .unwrap()
        .state
        .unwrap();
        let reloaded = load(&paths);
        assert_eq!(reloaded.preferences["future"], json!({"k":1}));
        assert_eq!(reloaded.preferences["language"], "ko");
        assert_eq!(reloaded.retained["unknownRoot"], 7);
        assert_eq!(reloaded.hosts[0].config["extra"], "kept");
        assert_eq!(reloaded.layouts[MAIN_WINDOW], json!({"version":2}));
        assert_eq!(reloaded.suppressed_routes, vec!["a/b".to_owned()]);
    }
}
