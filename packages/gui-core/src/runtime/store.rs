//! In-memory mirror of the Flutter client stores and the write scheduling of
//! `AppStore.savePreferences` / `_scheduleSave` and `SharedPreferences` writes.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use serde_json::{Map, Value, json};

use super::Core;
use crate::{
    CoreError, RequestId,
    storage::{self, MAIN_WINDOW, Paths, prefs},
};

pub(crate) struct Store {
    pub paths: Paths,
    /// False after an unreadable/corrupt/newer `state.json`: it is never overwritten.
    pub writable: bool,
    directory_ready: bool,
    pub error: Option<CoreError>,
    pub preferences: Map<String, Value>,
    /// What this store last merged into `state.json` (three-way merge base).
    pub saved_preferences: Map<String, Value>,
    pub saved_hosts: Map<String, Value>,
    pub suppressed: Vec<String>,
    pub layouts: BTreeMap<String, Value>,
    dirty_layouts: BTreeSet<String>,
    written_state: Option<String>,
    /// Contents last written or loaded, by file. Replicas drop out once their revision is
    /// known.
    written_files: HashMap<PathBuf, String>,
    /// Directory revision of the host each replica file was last written from.
    replica_revisions: HashMap<PathBuf, u64>,
    pub prefs: prefs::Prefs,
    pub prefs_revisions: Map<String, Value>,
    pub layouts_revision: u64,
    scheduled: bool,
}

impl Store {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            paths: Paths::new(state_dir),
            writable: false,
            directory_ready: false,
            error: None,
            preferences: Map::new(),
            saved_preferences: Map::new(),
            saved_hosts: Map::new(),
            suppressed: Vec::new(),
            layouts: BTreeMap::new(),
            dirty_layouts: BTreeSet::new(),
            written_state: None,
            written_files: HashMap::new(),
            replica_revisions: HashMap::new(),
            prefs: prefs::Prefs::default(),
            prefs_revisions: Map::new(),
            layouts_revision: 0,
            scheduled: false,
        }
    }

    pub fn bump_pref(&mut self, key: &str) {
        self.prefs_revisions
            .insert(key.to_owned(), super::directory::next_revision().into());
    }

    pub fn apply_loaded(&mut self, loaded: &mut storage::Loaded, prefs: prefs::Prefs) {
        self.writable = loaded.writable;
        self.directory_ready = loaded.directory_ready;
        self.error = loaded.error.take().or_else(|| prefs.error.clone());
        self.preferences = std::mem::take(&mut loaded.preferences);
        self.saved_preferences = self.preferences.clone();
        self.saved_hosts = std::mem::take(&mut loaded.saved_hosts);
        self.suppressed = std::mem::take(&mut loaded.suppressed_routes);
        self.layouts = std::mem::take(&mut loaded.layouts);
        self.written_files = std::mem::take(&mut loaded.written_files);
        self.prefs = prefs;
        self.prefs_revisions = self
            .prefs
            .values
            .keys()
            .map(|key| (key.clone(), super::directory::next_revision().into()))
            .collect();
        self.layouts_revision = super::directory::next_revision();
    }
}

fn storage_failed(core: &Rc<Core>, error: CoreError) {
    core.store.borrow_mut().error = Some(error.clone());
    core.error(None, error);
    core.touch();
}

/// Loads `state.json`, layouts, replicas and preferences.
pub(crate) async fn load(paths: Paths) -> (storage::Loaded, prefs::Prefs) {
    #[cfg(target_arch = "wasm32")]
    return (storage::load(&paths), prefs::load(&paths));
    #[cfg(not(target_arch = "wasm32"))]
    tokio::task::spawn_blocking(move || (storage::load(&paths), prefs::load(&paths)))
        .await
        .unwrap_or_else(|error| {
            let failed = CoreError::new("STORAGE_IO", format!("State load failed: {error}"), false);
            (
                storage::Loaded {
                    error: Some(failed.clone()),
                    writable: false,
                    ..storage::Loaded::default()
                },
                prefs::Prefs {
                    error: Some(failed),
                    ..prefs::Prefs::default()
                },
            )
        })
}

async fn write_storage<T: Send + 'static>(
    write: impl FnOnce() -> T + Send + 'static,
) -> Result<T, CoreError> {
    #[cfg(target_arch = "wasm32")]
    return Ok(write());
    #[cfg(not(target_arch = "wasm32"))]
    tokio::task::spawn_blocking(write)
        .await
        .map_err(|error| CoreError::new("STORAGE_IO", error.to_string(), false))
}

/// `CoreHandle::save_state`.
pub(crate) async fn save_state(core: &Rc<Core>, key: String, value: Value, ack: Option<RequestId>) {
    if let Some(name) = key.strip_prefix("prefs:").filter(|name| !name.is_empty()) {
        let changed = {
            let mut store = core.store.borrow_mut();
            let value = prefs::stored_value(value);
            let changed = store.prefs.values.get(name) != value.as_ref();
            if changed {
                match value {
                    Some(value) => {
                        store.prefs.values.insert(name.to_owned(), value);
                    }
                    None => {
                        store.prefs.values.remove(name);
                    }
                }
                store.bump_pref(name);
            }
            changed
        };
        if changed {
            core.touch();
        }
        if !changed && ack.is_none() && core.store.borrow().prefs.writable {
            return;
        }
        match queue_prefs(core, ack.is_some()) {
            Ok(Some(completed)) => {
                let core = core.clone();
                tokio::task::spawn_local(async move {
                    let result = prefs_completed(completed).await.map(|()| Value::Null);
                    core.respond("", &ack.expect("flushed prefs acknowledgement"), result);
                });
            }
            Ok(None) => {}
            Err(error) => match ack {
                Some(ack) => core.respond("", &ack, Err(error)),
                None => core.error(None, error),
            },
        }
        return;
    }
    let result = apply(core, &key, value).await;
    match (result, ack) {
        (Ok(()), Some(ack)) => core.respond("", &ack, Ok(Value::Null)),
        (Err(error), Some(ack)) => core.respond("", &ack, Err(error)),
        (Err(error), None) => core.error(None, error),
        (Ok(()), None) => {}
    }
}

async fn apply(core: &Rc<Core>, key: &str, value: Value) -> Result<(), CoreError> {
    if key == "preferences" {
        let Value::Object(preferences) = value else {
            return Err(CoreError::new(
                "INVALID_STATE_KEY",
                "preferences must be an object",
                false,
            ));
        };
        core.store.borrow_mut().preferences = preferences;
        core.touch();
        if !core.store.borrow().writable {
            return Err(CoreError::new(
                "STORAGE_READ_ONLY",
                "Saved app state is unreadable; preference changes are kept only in memory.",
                false,
            ));
        }
        return save_now(core, None).await;
    }
    if let Some(window) = key
        .strip_prefix("layout:")
        .or((key == "layout").then_some(MAIN_WINDOW))
    {
        if window.is_empty() || !value.is_object() {
            return Err(CoreError::new(
                "INVALID_STATE_KEY",
                "A layout is a JSON object for a named window",
                false,
            ));
        }
        {
            let mut store = core.store.borrow_mut();
            if store.layouts.get(window) != Some(&value) {
                store.layouts.insert(window.to_owned(), value);
                store.layouts_revision = super::directory::next_revision();
                store.dirty_layouts.insert(window.to_owned());
            }
        }
        core.touch();
        return save_now(core, Some(window)).await;
    }
    Err(CoreError::new(
        "INVALID_STATE_KEY",
        format!("Unknown state key {key}"),
        false,
    ))
}

type PrefsCompletion = tokio::sync::oneshot::Receiver<Result<(), CoreError>>;

/// Ordinary saves only mark the latest in-memory values dirty. Flushed saves seal a
/// barrier: subsequent commands may overwrite a key, but cannot skip that durable value.
fn queue_prefs(core: &Rc<Core>, flushed: bool) -> Result<Option<PrefsCompletion>, CoreError> {
    let (completed, start) = {
        let mut store = core.store.borrow_mut();
        if !store.prefs.writable {
            return Err(CoreError::new(
                "STORAGE_READ_ONLY",
                "Saved client preferences are unreadable; changes are kept only in memory.",
                false,
            ));
        }
        let completed = if flushed {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            let write = prefs::Write {
                values: store.prefs.values.clone(),
                foreign: store.prefs.foreign.clone(),
                report_error: std::mem::take(&mut store.prefs.writer.dirty),
                completed: Some(sender),
            };
            store.prefs.writer.barriers.push_back(write);
            Some(receiver)
        } else {
            store.prefs.writer.dirty = true;
            None
        };
        let start = !store.prefs.writer.running;
        store.prefs.writer.running = true;
        (completed, start)
    };
    if start {
        let core = core.clone();
        tokio::task::spawn_local(async move {
            loop {
                let next = {
                    let mut store = core.store.borrow_mut();
                    let write = store.prefs.writer.barriers.pop_front().or_else(|| {
                        if !std::mem::take(&mut store.prefs.writer.dirty) {
                            return None;
                        }
                        Some(prefs::Write {
                            values: store.prefs.values.clone(),
                            foreign: store.prefs.foreign.clone(),
                            report_error: true,
                            completed: None,
                        })
                    });
                    match write {
                        Some(write) => Some((store.paths.clone(), write)),
                        None => {
                            store.prefs.writer.running = false;
                            None
                        }
                    }
                };
                let Some((paths, write)) = next else { break };
                let prefs::Write {
                    values,
                    foreign,
                    report_error,
                    completed,
                } = write;
                let result = write_storage(move || prefs::save(&paths, &values, &foreign))
                    .await
                    .and_then(|result| result);
                if report_error && let Err(error) = &result {
                    core.error(None, error.clone());
                }
                if let Some(completed) = completed {
                    let _ = completed.send(result);
                }
            }
        });
    }
    Ok(completed)
}

async fn prefs_completed(completed: PrefsCompletion) -> Result<(), CoreError> {
    completed.await.map_err(|error| {
        CoreError::new(
            "STORAGE_IO",
            format!("Preferences writer stopped: {error}"),
            false,
        )
    })?
}

/// A durable barrier for internal workflows and shutdown; shares the same ordered writer
/// as `save_state`, never races a separate atomic replacement against it.
pub(crate) async fn write_prefs(core: &Rc<Core>) -> Result<(), CoreError> {
    let completed = queue_prefs(core, true)?.expect("flushed prefs completion");
    prefs_completed(completed).await
}

/// Flutter `_scheduleSave`: one save 350 ms after the first change of a burst.
pub(crate) fn schedule_save(core: &Rc<Core>) {
    if core.store.borrow().scheduled {
        return;
    }
    core.store.borrow_mut().scheduled = true;
    let core = core.clone();
    tokio::task::spawn_local(async move {
        tokio::time::sleep(Duration::from_millis(350)).await;
        core.store.borrow_mut().scheduled = false;
        if let Err(error) = save_now(&core, None).await {
            storage_failed(&core, error);
        }
    });
}

/// Serialize app state writes. Each caller checks the latest state after the previous pass,
/// so a flushed layout or preference save never acknowledges another file's write.
pub(crate) async fn save_now(
    core: &Rc<Core>,
    requested_layout: Option<&str>,
) -> Result<(), CoreError> {
    let _write = core.store_write.lock().await;
    if !core.store.borrow().directory_ready {
        return if requested_layout.is_some() {
            Err(CoreError::new(
                "STORAGE_READ_ONLY",
                "The layout directory is unavailable; changes are kept only in memory.",
                false,
            ))
        } else {
            Ok(())
        };
    }
    let (rows, replicas) = {
        let hosts = core.hosts.borrow();
        let store = core.store.borrow();
        let rows = store.writable.then(|| {
            hosts
                .iter()
                .map(|host| host.record_json())
                .collect::<Vec<_>>()
        });
        // Only a host whose directory revision moved since its replica was written is
        // serialized again.
        let replicas = hosts
            .iter()
            .filter_map(|host| {
                let server_id = host.server_id();
                let path = store.paths.replica(&server_id);
                let revision = host.dir.borrow().revision();
                (store.replica_revisions.get(&path) != Some(&revision))
                    .then(|| (server_id, path, revision, host.replica_contents()))
            })
            .collect::<Vec<_>>();
        (rows, replicas)
    };
    let (job, encoded, replica_writes, layout_writes) = {
        let mut store = core.store.borrow_mut();
        let (state, encoded) = rows.map_or((None, None), |hosts| {
            let encoded = json!({
                "preferences": store.preferences,
                "hosts": hosts,
                "suppressedRoutes": store.suppressed,
            })
            .to_string();
            if store.written_state.as_deref() == Some(encoded.as_str()) {
                return (None, None);
            }
            let state = storage::StateSnapshot {
                preferences: store.preferences.clone(),
                hosts,
                suppressed_routes: store.suppressed.clone(),
            };
            (Some(state), Some(encoded))
        });
        let mut files = Vec::new();
        let mut replica_writes = Vec::new();
        for (server_id, path, revision, contents) in replicas {
            // Content loaded from disk is only needed until its revision is known.
            if store.written_files.get(&path) == Some(&contents) {
                store.written_files.remove(&path);
                store.replica_revisions.insert(path, revision);
            } else {
                replica_writes.push((server_id, path.clone(), revision));
                files.push((path, contents));
            }
        }
        let mut layout_writes = Vec::new();
        for window in std::mem::take(&mut store.dirty_layouts) {
            if let Some(layout) = store.layouts.get(&window) {
                let path = store.paths.layout(&window);
                let contents = layout.to_string();
                if store.written_files.get(&path) != Some(&contents) {
                    layout_writes.push((window, path.clone(), contents.clone()));
                    files.push((path, contents));
                }
            }
        }
        if state.is_none() && files.is_empty() {
            return Ok(());
        }
        let job = storage::SaveJob {
            state,
            saved_preferences: store.saved_preferences.clone(),
            saved_hosts: store.saved_hosts.clone(),
            files,
        };
        (job, encoded, replica_writes, layout_writes)
    };
    let paths = core.store.borrow().paths.clone();
    let outcome = write_storage(move || storage::save(&paths, job))
        .await
        .and_then(|result| result);
    let storage::SaveOutcome {
        state,
        mut file_errors,
    } = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            core.store
                .borrow_mut()
                .dirty_layouts
                .extend(layout_writes.into_iter().map(|(window, _, _)| window));
            return Err(error);
        }
    };
    let state_error = match state {
        Ok(saved) => {
            let mut store = core.store.borrow_mut();
            if let Some(saved) = saved {
                store.saved_preferences = saved.preferences;
                store.saved_hosts = saved.hosts;
            }
            if let Some(encoded) = encoded {
                store.written_state = Some(encoded);
            }
            None
        }
        Err(error) => Some(error),
    };
    for (server_id, path, revision) in replica_writes {
        if let Some(error) = file_errors.remove(&path) {
            core.error(Some(&server_id), error);
        } else {
            let mut store = core.store.borrow_mut();
            store.written_files.remove(&path);
            store.replica_revisions.insert(path, revision);
        }
    }
    let mut layout_error = None;
    for (window, path, contents) in layout_writes {
        if let Some(error) = file_errors.remove(&path) {
            let requested = requested_layout == Some(window.as_str());
            core.store.borrow_mut().dirty_layouts.insert(window);
            if requested {
                layout_error = Some(error);
            } else {
                storage_failed(core, error);
            }
        } else {
            core.store.borrow_mut().written_files.insert(path, contents);
        }
    }
    if requested_layout.is_some() {
        if let Some(error) = state_error {
            storage_failed(core, error);
        }
        layout_error.map_or(Ok(()), Err)
    } else {
        state_error.map_or(Ok(()), Err)
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// Flutter `_reloadSharedHosts`: rows another window/process added to `state.json`.
pub(crate) async fn shared_hosts(core: &Rc<Core>) -> Result<Vec<storage::LoadedHost>, CoreError> {
    let paths = core.store.borrow().paths.clone();
    let loaded = tokio::task::spawn_blocking(move || storage::load(&paths))
        .await
        .map_err(|error| CoreError::new("STORAGE_IO", error.to_string(), false))?;
    if let Some(error) = loaded.error {
        storage_failed(core, error);
    }
    Ok(loaded.hosts)
}

#[cfg(not(target_arch = "wasm32"))]
/// Reads the cached directory of a host that joined after startup.
pub(crate) async fn read_replica(
    core: &Rc<Core>,
    server_id: String,
) -> Result<Option<storage::Replica>, CoreError> {
    let paths = core.store.borrow().paths.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut written = HashMap::new();
        storage::read_replica(&paths, &server_id, &mut written).map(|replica| (replica, written))
    })
    .await
    .map_err(|error| CoreError::new("STORAGE_IO", error.to_string(), false))?;
    let (replica, written) = result?;
    core.store.borrow_mut().written_files.extend(written);
    Ok(replica)
}

#[cfg(not(target_arch = "wasm32"))]
/// Records a host's saved row as the merge base after loading it from disk.
pub(crate) fn remember_saved_host(core: &Rc<Core>, config_id: &str, row: Value) {
    core.store
        .borrow_mut()
        .saved_hosts
        .insert(config_id.to_owned(), row);
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn failed_replica_write_does_not_block_other_hosts_or_layout() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let queue = Arc::new(crate::events::EventQueue::new(Arc::new(|| {})));
                let core = Core::new(
                    crate::CoreConfig {
                        state_dir: dir.path().to_owned(),
                        daemon_home: None,
                        default_endpoint: None,
                        tailnet_key_store: None,
                    },
                    queue.clone(),
                );
                let paths = core.store.borrow().paths.clone();
                let mut loaded = storage::load(&paths);
                core.store
                    .borrow_mut()
                    .apply_loaded(&mut loaded, prefs::load(&paths));
                for (key, id) in ["bad", "good"].into_iter().enumerate() {
                    let config = json!({"id":id,"label":id,"endpoint":"localhost:6767"});
                    core.hosts.borrow_mut().push(super::super::Host::new(
                        key as u64 + 1,
                        config.clone(),
                        id.into(),
                        None,
                        vec![config],
                        Some(storage::Replica {
                            projects: vec![json!({"projectId":id})],
                            workspaces: Vec::new(),
                            agents: Vec::new(),
                            cached_at: None,
                        }),
                    ));
                }
                std::fs::create_dir(paths.replica("bad")).unwrap();

                let layout = json!({"version":2});
                save_state(
                    &core,
                    "layout".into(),
                    layout.clone(),
                    Some("layout-write".into()),
                )
                .await;

                let loaded = storage::load(&paths);
                assert_eq!(loaded.layouts[MAIN_WINDOW], layout);
                let good = loaded
                    .hosts
                    .iter()
                    .find(|host| host.server_id == "good")
                    .unwrap();
                assert_eq!(
                    good.replica.as_ref().unwrap().projects,
                    vec![json!({"projectId":"good"})],
                );
                let mut events = Vec::new();
                while queue.stage(&mut events).needs_wake() {}
                assert!(events.iter().any(|event| matches!(
                    event, crate::CoreEvent::Error { host_id: Some(id), error }
                    if id == "bad" && error.code == "STORAGE_IO"
                )));
                assert!(events.iter().any(|event| matches!(
                    event, crate::CoreEvent::Response { request_id, result: Ok(_), .. }
                    if request_id == "layout-write"
                )));
            })
            .await;
    }

    #[tokio::test]
    async fn flushed_prefs_seal_exact_values_and_complete_after_write() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let core = Core::new(
                    crate::CoreConfig {
                        state_dir: dir.path().to_owned(),
                        daemon_home: None,
                        default_endpoint: None,
                        tailnet_key_store: None,
                    },
                    Arc::new(crate::events::EventQueue::new(Arc::new(|| {}))),
                );
                core.store.borrow_mut().prefs.writable = true;
                save_state(&core, "prefs:draft".into(), json!("first"), None).await;
                let mut first = queue_prefs(&core, true).unwrap().unwrap();
                assert!(matches!(
                    first.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ));
                assert!(!core.store.borrow().paths.prefs().exists());
                save_state(&core, "prefs:draft".into(), json!("final"), None).await;
                let final_write = queue_prefs(&core, true).unwrap().unwrap();
                {
                    let store = core.store.borrow();
                    assert_eq!(store.prefs.writer.barriers[0].values["draft"], "first");
                    assert_eq!(store.prefs.writer.barriers[1].values["draft"], "final");
                }
                prefs_completed(first).await.unwrap();
                prefs_completed(final_write).await.unwrap();
                let saved = prefs::load(&core.store.borrow().paths);
                assert_eq!(saved.values["draft"], "final");
                assert!(!core.store.borrow().prefs.writer.running);
            })
            .await;
    }
}
