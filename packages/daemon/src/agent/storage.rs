use super::state_publications::same_content;
use anyhow::{Context, Result, anyhow, bail};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, OnceCell, OwnedMutexGuard, RwLock};

/// Keyed locks are weakly retained so completed request identities do not accumulate.
#[derive(Default)]
pub(super) struct KeyLocks(StdMutex<HashMap<String, Weak<Mutex<()>>>>);
impl KeyLocks {
    pub(super) async fn lock(&self, key: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.0.lock().unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(key).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(Mutex::new(()));
                    locks.insert(key.to_owned(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }
}

/// Commit a private file in its own directory, then fsync the containing directory.
/// Durable field changes are published only after this succeeds; activity-only
/// stamps are explicitly cached until their bounded flush.
pub(crate) async fn atomic_json(path: &Path, value: &Value) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    atomic_bytes(path, &bytes).await
}
pub(super) async fn atomic_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("Persistent file has no parent")?;
    tokio::fs::create_dir_all(parent).await?;
    atomic_bytes_in_directory(path, bytes).await
}
pub(super) async fn atomic_bytes_in_directory(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("Persistent file has no parent")?;
    let temporary = parent.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let result = async {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary).await?;
        file.write_all(bytes).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&temporary, path).await?;
        sync_directory(parent).await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    result
}
pub(super) async fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || std::fs::File::open(path)?.sync_all()).await??;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
pub(super) async fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[derive(Default)]
struct Records {
    values: HashMap<String, Value>,
    order: Vec<String>,
    current_paths: HashMap<String, PathBuf>,
    paths: HashMap<String, HashSet<PathBuf>>,
    deleting: HashSet<String>,
    execution_owners: HashMap<(String, String), String>,
    owner_keys: HashMap<String, (String, String)>,
    dirty_activity: HashSet<String>,
    activity_timers: HashSet<String>,
    workspaces: HashMap<String, HashSet<String>>,
}
impl Records {
    fn insert(&mut self, id: String, value: Value, path: PathBuf) {
        if self
            .values
            .get(&id)
            .and_then(|record| record["workspaceId"].as_str())
            != value["workspaceId"].as_str()
        {
            self.remove_workspace_member(&id);
            if let Some(workspace) = value["workspaceId"].as_str() {
                self.workspaces
                    .entry(workspace.to_owned())
                    .or_default()
                    .insert(id.clone());
            }
        }
        self.remove_execution_owner(&id);
        if let Some(key) = execution_key(&value["owner"]) {
            self.execution_owners.insert(key.clone(), id.clone());
            self.owner_keys.insert(id.clone(), key);
        }
        if !self.values.contains_key(&id) {
            self.order.push(id.clone());
        }
        self.values.insert(id.clone(), value);
        self.paths
            .entry(id.clone())
            .or_default()
            .insert(path.clone());
        self.current_paths.insert(id, path);
    }
    fn remove_execution_owner(&mut self, id: &str) {
        if let Some(key) = self.owner_keys.remove(id)
            && self
                .execution_owners
                .get(&key)
                .is_some_and(|owner| owner == id)
        {
            self.execution_owners.remove(&key);
        }
    }
    fn remove_workspace_member(&mut self, id: &str) {
        if let Some(workspace) = self
            .values
            .get(id)
            .and_then(|record| record["workspaceId"].as_str())
            && let Some(members) = self.workspaces.get_mut(workspace)
        {
            members.remove(id);
            if members.is_empty() {
                self.workspaces.remove(workspace);
            }
        }
    }
}

#[derive(Clone)]
pub struct AgentStorage {
    directory: PathBuf,
    records: Arc<OnceCell<RwLock<Records>>>,
    mutations: Arc<KeyLocks>,
}
impl AgentStorage {
    pub fn new(home: PathBuf) -> Self {
        Self {
            directory: home.join("agents"),
            records: Arc::new(OnceCell::new()),
            mutations: Arc::new(KeyLocks::default()),
        }
    }
    async fn records(&self) -> Result<&RwLock<Records>> {
        self.records
            .get_or_try_init(|| async {
                let mut records = Records::default();
                let mut directories = Vec::new();
                let mut entries = match tokio::fs::read_dir(&self.directory).await {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(RwLock::new(records));
                    }
                    Err(error) => return Err(anyhow!(error)),
                };
                while let Some(entry) = entries.next_entry().await? {
                    let kind = entry.file_type().await?;
                    if kind.is_dir() {
                        directories.push(entry.path());
                    }
                }
                directories.sort();
                let mut files = Vec::new();
                for directory in directories {
                    let mut nested = match tokio::fs::read_dir(&directory).await {
                        Ok(entries) => entries,
                        Err(error) => {
                            tracing::warn!(
                                ?error,
                                ?directory,
                                "Skipping unreadable agent directory"
                            );
                            continue;
                        }
                    };
                    let mut paths = Vec::new();
                    while let Some(entry) = nested.next_entry().await? {
                        if entry.file_type().await?.is_file()
                            && entry.path().extension().is_some_and(|e| e == "json")
                        {
                            paths.push(entry.path());
                        }
                    }
                    paths.sort();
                    files.extend(paths);
                }
                // Buffered reads overlap I/O while yielding in sorted path order:
                // the last duplicate still wins, independent of completion order.
                let reads = stream::iter(files.into_iter().map(|path| async move {
                    let record = async {
                        let mut value: Value =
                            serde_json::from_slice(&tokio::fs::read(&path).await?)?;
                        validate_record(&mut value)?;
                        Ok::<_, anyhow::Error>(value)
                    }
                    .await;
                    (path, record)
                }))
                .buffered(8);
                tokio::pin!(reads);
                while let Some((path, record)) = reads.next().await {
                    match record {
                        Ok(value) => {
                            records.insert(value["id"].as_str().unwrap().to_owned(), value, path)
                        }
                        Err(error) => {
                            tracing::warn!(?error, ?path, "Skipping invalid agent record")
                        }
                    }
                }
                Ok(RwLock::new(records))
            })
            .await
    }
    pub async fn initialize(&self) -> Result<()> {
        self.records().await?;
        Ok(())
    }
    pub(super) async fn has_records(&self) -> Result<bool> {
        Ok(!self.records().await?.read().await.values.is_empty())
    }

    pub(super) async fn contains(&self, id: &str) -> Result<bool> {
        Ok(self.records().await?.read().await.values.contains_key(id))
    }

    pub async fn list(&self) -> Result<Vec<Value>> {
        let records = self.records().await?.read().await;
        Ok(records
            .order
            .iter()
            .filter_map(|id| records.values.get(id).cloned())
            .collect())
    }
    /// Membership is maintained at the same commit boundary as every stored record.
    pub async fn list_workspace(&self, workspace: &str) -> Result<Vec<Value>> {
        let records = self.records().await?.read().await;
        Ok(records
            .workspaces
            .get(workspace)
            .into_iter()
            .flatten()
            .filter_map(|id| records.values.get(id).cloned())
            .collect())
    }
    pub async fn get(&self, id: &str) -> Result<Option<Value>> {
        Ok(self.records().await?.read().await.values.get(id).cloned())
    }
    pub async fn list_by_provider_session(
        &self,
        provider: &str,
        handle: &str,
    ) -> Result<Vec<Value>> {
        let records = self.records().await?.read().await;
        Ok(records
            .order
            .iter()
            .filter_map(|id| records.values.get(id))
            .filter(|value| {
                let p = &value["persistence"];
                p["provider"].as_str() == Some(provider)
                    && (p["sessionId"].as_str() == Some(handle)
                        || p["nativeHandle"].as_str() == Some(handle))
            })
            .cloned()
            .collect())
    }
    pub async fn find_by_daemon_execution(&self, owner: &Value) -> Result<Option<Value>> {
        let records = self.records().await?.read().await;
        Ok(execution_key(owner)
            .and_then(|key| records.execution_owners.get(&key))
            .and_then(|id| records.values.get(id))
            .cloned())
    }
    pub async fn upsert(&self, record: Value) -> Result<()> {
        let id = record["id"]
            .as_str()
            .context("Agent record id must be a string")?
            .to_owned();
        self.mutate(&id, |_| Ok(record)).await
    }
    pub async fn mutate<F>(&self, id: &str, mutation: F) -> Result<()>
    where
        F: FnOnce(Option<&Value>) -> Result<Value> + Send,
    {
        self.mutate_record(id, mutation, false).await
    }
    async fn mutate_record<F>(&self, id: &str, mutation: F, defer_activity: bool) -> Result<()>
    where
        F: FnOnce(Option<&Value>) -> Result<Value> + Send,
    {
        let records = self.records().await?;
        let _guard = self.mutations.lock(id).await;
        let (mut record, previous) = {
            let records = records.read().await;
            if records.deleting.contains(id) {
                return Ok(());
            }
            (
                mutation(records.values.get(id))?,
                records.current_paths.get(id).cloned(),
            )
        };
        validate_record(&mut record)?;
        if record["id"].as_str() != Some(id) {
            bail!("Agent mutation changed its identity");
        }
        let path = self
            .directory
            .join(project_directory(record["cwd"].as_str().unwrap()))
            .join(format!("{id}.json"));
        {
            let mut records = records.write().await;
            if let Some(existing) = records.values.get(id) {
                if existing == &record
                    && !records.dirty_activity.contains(id)
                    && previous.as_ref() == Some(&path)
                {
                    return Ok(());
                }
                if defer_activity && same_content(existing, &record) {
                    records.values.insert(id.to_owned(), record);
                    records.dirty_activity.insert(id.to_owned());
                    if records.activity_timers.insert(id.to_owned()) {
                        self.schedule_activity_flush(id.to_owned());
                    }
                    return Ok(());
                }
            }
        }
        atomic_json(&path, &record).await?;
        let mut removed_previous = None;
        if let Some(previous) = previous.filter(|previous| previous != &path) {
            match tokio::fs::remove_file(&previous).await {
                Ok(()) => removed_previous = Some(previous),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    removed_previous = Some(previous)
                }
                Err(error) => {
                    tracing::warn!(?error, ?previous, "Failed to clean moved agent record")
                }
            }
        }
        let mut records = records.write().await;
        if let Some(previous) = removed_previous
            && let Some(paths) = records.paths.get_mut(id)
        {
            paths.remove(&previous);
        }
        records.insert(id.to_owned(), record, path);
        records.dirty_activity.remove(id);
        Ok(())
    }
    fn schedule_activity_flush(&self, id: String) {
        let storage = self.clone();
        let mut deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep_until(deadline).await;
                let result = storage.flush(&id).await;
                if let Err(error) = &result {
                    tracing::error!(agent_id=%id, %error, "Failed to flush agent activity");
                }
                let Ok(records) = storage.records().await else {
                    break;
                };
                let mut records = records.write().await;
                if result.is_err() || !records.dirty_activity.contains(&id) {
                    records.activity_timers.remove(&id);
                    break;
                }
                deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            }
        });
    }
    /// Only the two activity stamps may lag disk. Every other (including opaque
    /// future) record field remains write-through and includes pending activity.
    pub(super) async fn upsert_activity(&self, record: Value) -> Result<()> {
        let id = record["id"]
            .as_str()
            .context("Agent record id must be a string")?
            .to_owned();
        self.mutate_record(&id, |_| Ok(record), true).await
    }
    pub async fn flush(&self, id: &str) -> Result<()> {
        self.mutate(id, |record| {
            record
                .cloned()
                .with_context(|| format!("Agent {id} not found"))
        })
        .await
    }
    pub async fn flush_all(&self) -> Result<()> {
        let ids: Vec<_> = self
            .records()
            .await?
            .read()
            .await
            .dirty_activity
            .iter()
            .cloned()
            .collect();
        let mut failure = None;
        for id in ids {
            if let Err(error) = self.flush(&id).await {
                tracing::warn!(agent_id = id, %error, "Failed to flush agent activity");
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
    pub async fn set_title(&self, id: &str, title: &str) -> Result<()> {
        self.mutate(id, |existing| {
            let mut record = existing
                .cloned()
                .with_context(|| format!("Agent {id} not found"))?;
            record["title"] = Value::String(title.to_owned());
            Ok(record)
        })
        .await
    }
    pub async fn begin_delete(&self, id: &str) -> Result<()> {
        self.records()
            .await?
            .write()
            .await
            .deleting
            .insert(id.to_owned());
        Ok(())
    }
    pub async fn remove(&self, id: &str) -> Result<()> {
        self.begin_delete(id).await?;
        let _guard = self.mutations.lock(id).await;
        let records = self.records().await?;
        let paths = records
            .read()
            .await
            .paths
            .get(id)
            .cloned()
            .unwrap_or_default();
        let mut errors = Vec::new();
        for path in paths {
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {
                    if let Some(parent) = path.parent()
                        && let Err(error) = sync_directory(parent).await
                    {
                        errors.push(error.to_string());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => errors.push(format!("{}: {error}", path.display())),
            }
        }
        if !errors.is_empty() {
            bail!(
                "Failed to remove durable records for agent {id}: {}",
                errors.join("; ")
            );
        }
        let mut records = records.write().await;
        records.remove_workspace_member(id);
        records.values.remove(id);
        records.order.retain(|value| value != id);
        records.current_paths.remove(id);
        records.paths.remove(id);
        records.remove_execution_owner(id);
        records.dirty_activity.remove(id);
        Ok(())
    }
}

fn execution_key(owner: &Value) -> Option<(String, String)> {
    if owner["kind"].as_str()? != "daemon" {
        return None;
    }
    Some((
        owner["daemonId"].as_str()?.to_owned(),
        owner["executionId"].as_str()?.to_owned(),
    ))
}
fn validate_record(record: &mut Value) -> Result<()> {
    let object = record
        .as_object_mut()
        .context("Agent record must be an object")?;
    for key in ["id", "provider", "cwd", "createdAt", "updatedAt"] {
        if !object.get(key).is_some_and(Value::is_string) {
            bail!("Agent record {key} must be a string");
        }
    }
    let id = object["id"].as_str().unwrap();
    if id.is_empty() || id == "." || id == ".." || id.contains(['/', '\\', '\0']) {
        bail!("Invalid agent record id");
    }
    object.entry("labels").or_insert_with(|| json!({}));
    if !object["labels"]
        .as_object()
        .is_some_and(|labels| labels.values().all(Value::is_string))
    {
        bail!("Agent labels must be strings");
    }
    object
        .entry("lastStatus")
        .or_insert_with(|| json!("closed"));
    if !matches!(
        object["lastStatus"].as_str(),
        Some("initializing" | "idle" | "running" | "error" | "closed")
    ) {
        bail!("Invalid agent status");
    }
    for key in ["workspaceId", "lastActivityAt"] {
        if object.get(key).is_some_and(|v| !v.is_string()) {
            bail!("Agent {key} must be a string");
        }
    }
    for key in [
        "lastUserMessageAt",
        "title",
        "lastModeId",
        "lastError",
        "attentionTimestamp",
        "archivedAt",
    ] {
        if object
            .get(key)
            .is_some_and(|v| !v.is_null() && !v.is_string())
        {
            bail!("Agent {key} must be a string or null");
        }
    }
    for key in ["requiresAttention", "internal"] {
        if object.get(key).is_some_and(|v| !v.is_boolean()) {
            bail!("Agent {key} must be a boolean");
        }
    }
    if let Some(persistence) = object.get("persistence").filter(|v| !v.is_null()) {
        if !persistence.is_object()
            || !persistence["provider"].is_string()
            || !persistence["sessionId"].is_string()
        {
            bail!("Invalid agent persistence handle");
        }
        if persistence.get("metadata").is_some_and(|v| !v.is_object()) {
            bail!("Invalid persistence metadata");
        }
    }
    for key in ["config", "runtimeInfo"] {
        if object
            .get(key)
            .is_some_and(|v| !(v.is_object() || key == "config" && v.is_null()))
        {
            bail!("Invalid agent {key}");
        }
    }
    if object.get("attentionReason").is_some_and(|v| {
        !v.is_null() && !matches!(v.as_str(), Some("finished" | "error" | "permission"))
    }) {
        bail!("Invalid agent attention reason");
    }
    if let Some(config) = object.get("config").filter(|v| !v.is_null()) {
        for key in ["modeId", "model", "thinkingOptionId", "systemPrompt"] {
            if config
                .get(key)
                .is_some_and(|v| !v.is_null() && !v.is_string())
            {
                bail!("Invalid config {key}");
            }
        }
        for key in ["featureValues", "providerOptions", "mcpServers"] {
            if config
                .get(key)
                .is_some_and(|v| !v.is_null() && !v.is_object())
            {
                bail!("Invalid config {key}");
            }
        }
        if let Some(policy) = config.get("toolPolicy").filter(|v| !v.is_null()) {
            let policy = policy.as_object().context("Invalid tool policy")?;
            if policy.len() != 1 {
                bail!("Invalid tool policy fields");
            }
            let tools = policy
                .get("preapproved")
                .and_then(Value::as_array)
                .context("Invalid preapproved tools")?;
            for tool in tools {
                if tool.as_object().is_none_or(|o| o.len() != 3)
                    || tool["kind"] != "mcp"
                    || !tool["server"].is_string()
                    || !tool["tool"].is_string()
                {
                    bail!("Invalid preapproved tool");
                }
            }
        }
    }
    if let Some(runtime) = object.get("runtimeInfo") {
        if !runtime["provider"].is_string()
            || !runtime
                .get("sessionId")
                .is_some_and(|v| v.is_null() || v.is_string())
        {
            bail!("Invalid runtime identity");
        }
        for key in ["model", "thinkingOptionId", "modeId"] {
            if runtime
                .get(key)
                .is_some_and(|v| !v.is_null() && !v.is_string())
            {
                bail!("Invalid runtime {key}");
            }
        }
        if runtime.get("extra").is_some_and(|v| !v.is_object()) {
            bail!("Invalid runtime extra");
        }
    }
    if let Some(owner) = object.get("owner")
        && execution_key(owner).is_none()
    {
        bail!("Invalid daemon agent owner");
    }
    if let Some(features) = object.get("features") {
        for feature in features
            .as_array()
            .context("Agent features must be an array")?
        {
            if !feature["id"].is_string() || !feature["label"].is_string() {
                bail!("Invalid agent feature");
            }
            for key in ["description", "tooltip", "icon"] {
                if feature.get(key).is_some_and(|v| !v.is_string()) {
                    bail!("Invalid feature {key}");
                }
            }
            match feature["type"].as_str() {
                Some("toggle") if feature["value"].is_boolean() => (),
                Some("select") => {
                    if !feature
                        .get("value")
                        .is_some_and(|v| v.is_null() || v.is_string())
                    {
                        bail!("Invalid select feature value");
                    }
                    if feature
                        .get("desktopTrigger")
                        .is_some_and(|v| !matches!(v.as_str(), Some("icon" | "label")))
                    {
                        bail!("Invalid feature desktop trigger");
                    }
                    for option in feature["options"]
                        .as_array()
                        .context("Invalid feature options")?
                    {
                        if !option["id"].is_string() || !option["label"].is_string() {
                            bail!("Invalid feature option");
                        }
                        if option.get("description").is_some_and(|v| !v.is_string())
                            || option.get("isDefault").is_some_and(|v| !v.is_boolean())
                            || option.get("metadata").is_some_and(|v| !v.is_object())
                        {
                            bail!("Invalid feature option metadata");
                        }
                    }
                }
                _ => bail!("Invalid agent feature type or value"),
            }
        }
    }
    Ok(())
}

/// Match win32.parse on Unix too: drive roots and UNC shares retain their prefix.
fn project_directory(cwd: &str) -> String {
    let is_separator = |c: char| c == '/' || c == '\\';
    let bytes = cwd.as_bytes();
    let root_end = if bytes.len() > 2
        && is_separator(bytes[0] as char)
        && is_separator(bytes[1] as char)
        && !is_separator(bytes[2] as char)
    {
        let mut position = 2;
        while position < bytes.len() && !is_separator(bytes[position] as char) {
            position += 1;
        }
        while position < bytes.len() && is_separator(bytes[position] as char) {
            position += 1;
        }
        let share = position;
        while position < bytes.len() && !is_separator(bytes[position] as char) {
            position += 1;
        }
        if position > share {
            if position < bytes.len() {
                position + 1
            } else {
                position
            }
        } else {
            1
        }
    } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        if bytes.len() > 2 && is_separator(bytes[2] as char) {
            3
        } else {
            2
        }
    } else if cwd.starts_with(is_separator) {
        1
    } else {
        0
    };
    let mut root = collapse_separators(&cwd[..root_end], true);
    let leading = root.len() - root.trim_start_matches('-').len();
    root.drain(..leading);
    root.truncate(root.trim_end_matches('-').len());
    let rest = collapse_separators(cwd[root_end..].trim_end_matches(is_separator), false);
    match (root.is_empty(), rest.is_empty()) {
        (true, true) => "root".to_owned(),
        (true, false) => rest,
        (false, true) => root,
        (false, false) => format!("{root}-{rest}"),
    }
}
fn collapse_separators(value: &str, colons: bool) -> String {
    let mut output = String::with_capacity(value.len());
    let mut previous_separator = false;
    for character in value.chars() {
        let separator = character == '/' || character == '\\' || (colons && character == ':');
        if separator {
            if !previous_separator {
                output.push('-');
            }
        } else {
            output.push(character);
        }
        previous_separator = separator;
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record(id: &str) -> Value {
        json!({"id":id,"provider":"custom","cwd":"/project","createdAt":"old",
            "updatedAt":"original","lastActivityAt":"original","lastStatus":"running","title":"old","labels":{}})
    }
    async fn on_disk(home: &Path, id: &str) -> Result<Value> {
        Ok(serde_json::from_slice(
            &tokio::fs::read(home.join("agents/project").join(format!("{id}.json"))).await?,
        )?)
    }
    #[tokio::test]
    async fn activity_stays_in_memory_until_flush_and_durable_changes_write_through() -> Result<()>
    {
        let home = tempfile::tempdir()?;
        let storage = AgentStorage::new(home.path().to_owned());
        let original = record("agent");
        storage.upsert(original.clone()).await?;
        let mut latest = original.clone();
        latest["updatedAt"] = json!("activity");
        latest["lastActivityAt"] = json!("activity");
        storage.upsert_activity(latest.clone()).await?;
        assert_eq!(storage.get("agent").await?, Some(latest.clone()));
        assert_eq!(
            on_disk(home.path(), "agent").await?,
            storage_record(original.clone())
        );
        storage.flush("agent").await?;
        assert_eq!(
            on_disk(home.path(), "agent").await?["updatedAt"],
            "activity"
        );
        latest["updatedAt"] = json!("new activity");
        latest["lastActivityAt"] = json!("new activity");
        storage.upsert_activity(latest.clone()).await?;
        latest["title"] = json!("durable title");
        storage.upsert_activity(latest.clone()).await?;
        assert_eq!(
            on_disk(home.path(), "agent").await?["title"],
            "durable title"
        );
        assert_eq!(
            on_disk(home.path(), "agent").await?["updatedAt"],
            "new activity"
        );
        assert!(
            !storage
                .records()
                .await?
                .read()
                .await
                .dirty_activity
                .contains("agent")
        );
        Ok(())
    }
    #[tokio::test]
    async fn activity_flush_persists_healthy_records_after_a_failed_write() -> Result<()> {
        let home = tempfile::tempdir()?;
        let storage = AgentStorage::new(home.path().to_owned());
        for id in ["first", "second"] {
            storage.upsert(record(id)).await?;
        }
        let (blocked, healthy) = {
            // Stage dirty activity without starting the separate automatic flush timer.
            let mut records = storage.records().await?.write().await;
            for id in ["first", "second"] {
                records.values.get_mut(id).unwrap()["updatedAt"] = json!("latest");
                records.dirty_activity.insert(id.to_owned());
            }
            let mut ids = records.dirty_activity.iter().cloned();
            (ids.next().unwrap(), ids.next().unwrap())
        };
        let path = home
            .path()
            .join("agents/project")
            .join(format!("{blocked}.json"));
        let backup = path.with_extension("backup");
        tokio::fs::rename(&path, &backup).await?;
        tokio::fs::create_dir(&path).await?;

        assert!(storage.flush_all().await.is_err());
        assert_eq!(on_disk(home.path(), &healthy).await?["updatedAt"], "latest");
        let before: Value = serde_json::from_slice(&tokio::fs::read(backup).await?)?;
        assert_eq!(before["updatedAt"], "original");
        Ok(())
    }

    #[tokio::test]
    async fn activity_timer_flushes_at_five_seconds_without_more_events() -> Result<()> {
        let home = tempfile::tempdir()?;
        let storage = AgentStorage::new(home.path().to_owned());
        let mut latest = record("agent");
        storage.upsert(latest.clone()).await?;
        tokio::time::pause();
        latest["updatedAt"] = json!("latest");
        storage.upsert_activity(latest).await?;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(4_999)).await;
        assert!(
            storage
                .records()
                .await?
                .read()
                .await
                .dirty_activity
                .contains("agent")
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(2), async {
            while storage
                .records()
                .await?
                .read()
                .await
                .dirty_activity
                .contains("agent")
            {
                tokio::task::yield_now().await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert_eq!(on_disk(home.path(), "agent").await?["updatedAt"], "latest");
        Ok(())
    }
    fn storage_record(mut value: Value) -> Value {
        validate_record(&mut value).unwrap();
        value
    }
    #[test]
    fn record_indexes_preserve_duplicate_owner_and_moved_path_semantics() {
        let mut records = Records::default();
        for index in 0..1_000 {
            let id = format!("agent-{index}");
            let mut value = record(&id);
            value["owner"] = json!({"kind":"daemon","daemonId":"d","executionId":id});
            value["workspaceId"] = json!("original");
            records.insert(
                id.clone(),
                value,
                PathBuf::from(format!("original/{id}.json")),
            );
        }
        assert_eq!(records.values.len(), 1_000);
        assert_eq!(records.owner_keys.len(), 1_000);
        assert_eq!(records.execution_owners.len(), 1_000);
        let mut replacement = record("agent-0");
        replacement["owner"] = json!({"kind":"daemon","daemonId":"d","executionId":"new"});
        replacement["workspaceId"] = json!("moved");
        records.insert(
            "agent-0".to_owned(),
            replacement.clone(),
            PathBuf::from("moved/agent-0.json"),
        );
        assert_eq!(records.values.len(), 1_000);
        assert_eq!(records.order.len(), 1_000);
        assert_eq!(records.order[0], "agent-0");
        assert_eq!(records.values["agent-0"], replacement);
        assert_eq!(records.paths["agent-0"].len(), 2);
        assert_eq!(
            records.current_paths["agent-0"],
            PathBuf::from("moved/agent-0.json")
        );
        assert!(
            !records
                .execution_owners
                .contains_key(&("d".into(), "agent-0".into()))
        );
        assert_eq!(
            records.execution_owners[&("d".into(), "new".into())],
            "agent-0"
        );
        assert!(!records.workspaces["original"].contains("agent-0"));
        assert!(records.workspaces["moved"].contains("agent-0"));
        // A later record may take an execution key; updating its former owner
        // must not remove that later record's index entry.
        let mut shared = record("other");
        shared["owner"] = replacement["owner"].clone();
        records.insert("other".into(), shared, PathBuf::from("other.json"));
        replacement["owner"]["executionId"] = json!("newer");
        records.insert(
            "agent-0".into(),
            replacement,
            PathBuf::from("moved/agent-0.json"),
        );
        assert_eq!(
            records.execution_owners[&("d".into(), "new".into())],
            "other"
        );
    }
    #[tokio::test]
    async fn provider_session_lookup_preserves_first_match_across_handle_aliases() -> Result<()> {
        let home = tempfile::tempdir()?;
        let storage = AgentStorage::new(home.path().to_owned());
        for (id, provider, session, native) in [
            ("z", "custom", "other", "target"),
            ("b", "different", "target", "target"),
            ("a", "custom", "target", "target"),
        ] {
            let mut agent = record(id);
            agent["persistence"] =
                json!({"provider":provider,"sessionId":session,"nativeHandle":native});
            storage.upsert(agent).await?;
        }
        let matches = storage.list_by_provider_session("custom", "target").await?;
        let ids: Vec<_> = matches.iter().map(|v| v["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["z", "a"]);
        Ok(())
    }
    #[tokio::test]
    async fn concurrent_load_keeps_sorted_duplicate_winner_and_unchanged_files() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut first = record("same");
        first["title"] = json!("first");
        let mut last = first.clone();
        last["title"] = json!("last");
        let first_path = home.path().join("agents/a/same.json");
        let last_path = home.path().join("agents/z/same.json");
        atomic_json(&first_path, &first).await?;
        atomic_json(&last_path, &last).await?;
        let before = tokio::fs::metadata(&last_path).await?.modified()?;
        let storage = AgentStorage::new(home.path().to_owned());
        assert_eq!(storage.list().await?, vec![storage_record(last)]);
        assert_eq!(tokio::fs::metadata(&last_path).await?.modified()?, before);
        assert_eq!(storage.records().await?.read().await.paths["same"].len(), 2);
        storage.remove("same").await?;
        assert!(!first_path.exists() && !last_path.exists());
        Ok(())
    }
    #[test]
    fn portable_project_directory_names() {
        for (cwd, expected) in [
            ("/", "root"),
            ("/tmp/project/", "tmp-project"),
            ("C:\\work\\p", "C-work-p"),
            ("\\\\server\\share\\project", "server-share-project"),
        ] {
            assert_eq!(project_directory(cwd), expected);
        }
    }
    #[tokio::test]
    async fn moved_records_are_removed_and_opaque_fields_survive() -> Result<()> {
        let home = tempfile::tempdir()?;
        let original = json!({"id":"agent", "provider":"custom", "cwd":"/project", "createdAt":"2026-01-01", "updatedAt":"2026-01-01", "config":{"providerOptions":{"opaque":null}}, "persistence":{"provider":"custom","sessionId":"session","nativeHandle":{"nested":[null,1]},"metadata":{"opaque":null}}, "future": {"x":null}});
        atomic_json(&home.path().join("agents/previous/agent.json"), &original).await?;
        let storage = AgentStorage::new(home.path().to_owned());
        storage.set_title("agent", "new").await?;
        assert!(!home.path().join("agents/previous/agent.json").exists());
        assert!(home.path().join("agents/project/agent.json").exists());
        let record = storage.get("agent").await?.unwrap();
        assert_eq!(record["persistence"], original["persistence"]);
        assert_eq!(record["future"], original["future"]);
        storage.remove("agent").await?;
        assert!(
            AgentStorage::new(home.path().to_owned())
                .list()
                .await?
                .is_empty()
        );
        Ok(())
    }
    #[tokio::test]
    async fn failed_record_write_does_not_publish_and_delete_fences_late_writes() -> Result<()> {
        let home = tempfile::tempdir()?;
        let storage = AgentStorage::new(home.path().to_owned());
        let original = json!({"id":"agent","provider":"custom","cwd":"/project","createdAt":"old","updatedAt":"now","title":"old"});
        storage.upsert(original.clone()).await?;
        let before = storage.get("agent").await?.unwrap();
        tokio::fs::write(home.path().join("agents/blocked"), b"not a directory").await?;
        let mut changed = original.clone();
        changed["cwd"] = json!("/blocked");
        changed["title"] = json!("uncommitted");
        assert!(storage.upsert(changed).await.is_err());
        assert_eq!(storage.get("agent").await?.unwrap(), before);
        storage.begin_delete("agent").await?;
        storage.upsert(original).await?;
        storage.remove("agent").await?;
        assert!(storage.get("agent").await?.is_none());
        assert!(
            AgentStorage::new(home.path().to_owned())
                .list()
                .await?
                .is_empty()
        );
        Ok(())
    }
    #[tokio::test]
    async fn workspace_index_tracks_committed_membership_and_restart() -> Result<()> {
        let home = tempfile::tempdir()?;
        let storage = AgentStorage::new(home.path().to_owned());
        let mut record = json!({"id":"agent","provider":"custom","cwd":"/project",
            "createdAt":"old","updatedAt":"now","workspaceId":"one"});
        storage.upsert(record.clone()).await?;
        record = storage.get("agent").await?.unwrap();
        assert_eq!(storage.list_workspace("one").await?.len(), 1);
        for (archived, internal, background) in [
            (Value::Null, false, false),
            (json!("archived"), false, false),
            (Value::Null, true, true),
        ] {
            record["archivedAt"] = archived;
            record["internal"] = json!(internal);
            record["background"] = json!(background);
            storage.upsert(record.clone()).await?;
            assert_eq!(storage.list_workspace("one").await?, vec![record.clone()]);
        }
        record["workspaceId"] = json!("two");
        storage.upsert(record.clone()).await?;
        assert!(storage.list_workspace("one").await?.is_empty());
        assert_eq!(storage.list_workspace("two").await?, vec![record.clone()]);
        let restarted = AgentStorage::new(home.path().to_owned());
        assert!(restarted.list_workspace("one").await?.is_empty());
        assert_eq!(restarted.list_workspace("two").await?, vec![record.clone()]);
        record.as_object_mut().unwrap().remove("workspaceId");
        storage.upsert(record.clone()).await?;
        assert!(storage.list_workspace("two").await?.is_empty());
        record["workspaceId"] = json!("three");
        storage.upsert(record).await?;
        storage.remove("agent").await?;
        assert!(storage.list_workspace("three").await?.is_empty());
        Ok(())
    }
}
